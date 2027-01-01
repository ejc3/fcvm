//! The coordinator over real WebSockets: snapshots on connect, monotonic versions,
//! receipts, repeated intent ids, two viewers agreeing, the text check over the whole sky,
//! Turnstile, per-address limits, a borrowed GPU told to its viewer alone, the poster
//! frame, and an agent connection driven by browser intents.

use fcvm::fleet::aggregate::codec::Raw;
use fcvm::fleet::aggregate::frame::Frame;
use fcvm::fleet::coord::text_check::{FakeCheck, NoCheck, TextChecker, CHECK_FAILED, WORDS_OFF};
use fcvm::fleet::coord::turnstile::{self, Verifier};
use fcvm::fleet::coord::{access_jwt, admission, agents, ec2, live, poster, start, store, Handle};
use fcvm::fleet::lines::{spawn_writer, LineReader};
use fcvm::fleet::now_ms;
use fleet_core::protocol::{AgentMsg, CoordMsg, SlotReport};
use fleet_core::state::Gpu;
use fleet_core::{Config, Event, State};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

// Shared with access_jwt's unit tests, which use parts of it this file does not.
#[allow(dead_code)]
#[path = "../src/fleet/coord/access_jwt_testing.rs"]
mod access_testing;

// The library's `cfg(test)` module, by path: an address that refuses while the test holds
// it, and a port for a program that binds it itself.
#[path = "../src/test_ports.rs"]
mod test_ports;

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct Opts {
    config: Config,
    checker: Arc<dyn TextChecker>,
    verifier: Arc<dyn Verifier>,
    /// What counts as verified without a token.
    proof: Arc<dyn turnstile::RequestProof>,
    trust_cf: bool,
    access_viewer: bool,
    /// The EC2 aggregator as the coordinator reaches it.
    ec2_local: Option<String>,
    site_key: Option<String>,
    /// The launch names' subzone: tiles' and claims' frame URLs are then the published names.
    dns: Option<fcvm::fleet::coord::Names>,
    /// Seats and tokens; everyone seated when absent.
    gate: Option<Arc<admission::Gate>>,
    /// Caps on open `/live` sockets.
    sockets: live::SocketCaps,
    /// The state store; none when absent.
    store: Option<store::StoreTx>,
    /// Access tokens checked by the coordinator; trusted at the edge when absent.
    access: Option<Arc<access_jwt::AccessCheck>>,
    /// The check on a dialed agent's host; any host when absent.
    agent_identity: Option<Arc<dyn agents::AgentIdentity>>,
    /// The commit the coordinator reports at /version.
    commit: Option<String>,
}

impl Default for Opts {
    fn default() -> Self {
        Opts {
            config: Config {
                light_interval_ms: 0,
                ..Config::default()
            },
            checker: allow_all(),
            verifier: Arc::new(turnstile::Off),
            proof: Arc::new(turnstile::NoProof),
            trust_cf: true,
            access_viewer: false,
            ec2_local: None,
            dns: None,
            site_key: None,
            gate: None,
            sockets: live::SocketCaps::default(),
            store: None,
            access: None,
            agent_identity: None,
            commit: None,
        }
    }
}

struct Coord {
    url: String,
    handle: Handle,
}

/// Takes one from `n` unless it is zero, and says whether it did. A compare-exchange loop, because
/// `fetch_update` is deprecated in Rust 1.100 and its replacement `try_update` is newer than the crate's
/// rust-version.
fn take_one(n: &std::sync::atomic::AtomicU32) -> bool {
    use std::sync::atomic::Ordering::SeqCst;
    let mut cur = n.load(SeqCst);
    while cur > 0 {
        match n.compare_exchange_weak(cur, cur - 1, SeqCst, SeqCst) {
            Ok(_) => return true,
            Err(now) => cur = now,
        }
    }
    false
}

async fn coordinator_with(o: Opts) -> Coord {
    let (handle, _actor) = start(
        State::new(o.config, now_ms()),
        o.store,
        None,
        o.ec2_local,
        None,
        o.dns,
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cfg = live::LiveConfig {
        checker: o.checker,
        allowed_origins: vec!["https://wall.example".into()],
        verifier: o.verifier,
        trust_cf_connecting_ip: o.trust_cf,
        access_viewer_address: o.access_viewer,
        proof: o.proof,
        turnstile_site_key: o.site_key,
        poster: Arc::new(poster::Poster::default()),
        gate: o.gate.unwrap_or_else(|| Arc::new(admission::Gate::open())),
        sockets: o.sockets,
        access: o.access,
        agent_identity: o.agent_identity,
        commit: o.commit,
    };
    let h = handle.clone();
    tokio::spawn(async move { live::serve(listener, h, cfg).await.unwrap() });
    Coord {
        url: format!("ws://{addr}/live"),
        handle,
    }
}

async fn coordinator(checker: Arc<dyn TextChecker>) -> (String, Handle) {
    let c = coordinator_with(Opts {
        checker,
        ..Opts::default()
    })
    .await;
    (c.url, c.handle)
}

/// A `claim_gpu`'s args: the token the page makes for each claim.
fn claim_args() -> Value {
    json!({"token": uuid::Uuid::new_v4().simple().to_string()})
}

fn allow_all() -> Arc<dyn TextChecker> {
    Arc::new(FakeCheck {
        refuse: vec![],
        fail: false,
        delay: Duration::ZERO,
    })
}

fn light(x: f64) -> Value {
    json!({"pos": [x, 2.0, -90.0], "color": [1.0, 0.5, 0.0]})
}

/// Stops a coordinator started with `start` and returns the version its last publish
/// carries, which is the version of the state it stored.
///
/// `start` runs a 1 s ticker, and a tick that changes the fleet moves the version without
/// a receipt. A stored or published version therefore cannot be compared to the last
/// receipt's: it equals it when no tick landed and is larger when one did. This applies a
/// viewer join first, which moves the version the same way on every run, so a test that
/// compares against the last receipt fails every time instead of one run in a while. The
/// join also makes the returned version greater than `last_receipt`, which is asserted.
async fn shutdown_at_final_version(
    handle: &Handle,
    actor: tokio::task::JoinHandle<()>,
    last_receipt: u64,
) -> u64 {
    let join = handle
        .apply(Event::ViewerJoined {
            at: 0,
            viewer: "v-final".into(),
            client: None,
            returning: false,
        })
        .await;
    assert!(join.is_none(), "a join carries no receipt");
    handle.shutdown().await;
    tokio::time::timeout(Duration::from_secs(5), actor)
        .await
        .unwrap()
        .unwrap();
    let published = handle.snapshot.borrow().version;
    assert!(
        published > last_receipt,
        "the join moved the version past the last receipt: {published} after {last_receipt}"
    );
    published
}

/// A browser: every message it receives, snapshots kept by version.
struct Viewer {
    ws: Ws,
    snapshots: BTreeMap<u64, Value>,
    order: Vec<u64>,
    /// Messages that carried state, by kind ("snapshot", "patch").
    kinds: Vec<&'static str>,
    receipts: Vec<Value>,
    other: Vec<Value>,
}

impl Viewer {
    async fn connect(url: &str) -> Viewer {
        Viewer::connect_from(url, None).await
    }

    /// Connect as a client behind Cloudflare at `ip` (the `CF-Connecting-IP` header).
    async fn connect_from(url: &str, ip: Option<&str>) -> Viewer {
        Viewer::connect_as(url, ip, None).await
    }

    /// Connect as a page that kept `ticket` from an earlier connection.
    async fn connect_with_seat(url: &str, ticket: &str) -> Viewer {
        Viewer::connect_as(url, None, Some(ticket)).await
    }

    /// Connect sending nothing first: admitted once `SEAT_WAIT` has passed, or at its first
    /// message.
    async fn connect_silent(url: &str) -> Viewer {
        Viewer::connect_raw(url, None).await
    }

    /// As the page does: the seat message first (with a kept ticket, or none).
    async fn connect_as(url: &str, ip: Option<&str>, ticket: Option<&str>) -> Viewer {
        let mut v = Viewer::connect_raw(url, ip).await;
        v.send(json!({"type": "seat", "ticket": ticket})).await;
        v
    }

    /// A tab of `browser` (the id its storage holds) behind the address `ip`. `waits`: a page of a
    /// mode with no broadcast.
    async fn connect_tab(url: &str, ip: &str, browser: &str, waits: bool) -> Viewer {
        let mut v = Viewer::connect_raw(url, Some(ip)).await;
        v.send(json!({"type": "seat", "ticket": null, "browser": browser, "waits": waits}))
            .await;
        v
    }

    async fn visible(&mut self, visible: bool) {
        self.send(json!({"type": "visibility", "visible": visible}))
            .await;
    }

    async fn connect_raw(url: &str, ip: Option<&str>) -> Viewer {
        let headers: Vec<(&str, &str)> =
            ip.map(|ip| ("cf-connecting-ip", ip)).into_iter().collect();
        Viewer::connect_with_headers(url, &headers).await
    }

    /// Connect sending these request headers, then the seat message.
    async fn connect_seated_with_headers(url: &str, headers: &[(&str, &str)]) -> Viewer {
        let mut v = Viewer::connect_with_headers(url, headers).await;
        v.send(json!({"type": "seat", "ticket": null})).await;
        v
    }

    async fn connect_with_headers(url: &str, headers: &[(&str, &str)]) -> Viewer {
        let mut req = url.into_client_request().unwrap();
        for (name, value) in headers {
            let name =
                tokio_tungstenite::tungstenite::http::HeaderName::from_bytes(name.as_bytes())
                    .unwrap();
            req.headers_mut().insert(name, value.parse().unwrap());
        }
        let (ws, _) = fcvm::tls_provider::ws_connect(req).await.unwrap();
        Viewer {
            ws,
            snapshots: BTreeMap::new(),
            order: Vec::new(),
            kinds: Vec::new(),
            receipts: Vec::new(),
            other: Vec::new(),
        }
    }

    async fn send(&mut self, v: Value) {
        self.ws
            .send(Message::Text(v.to_string().into()))
            .await
            .unwrap();
    }

    async fn intent(&mut self, id: &str, name: &str, args: Value) {
        self.send(json!({"type": "intent", "id": id, "name": name, "args": args}))
            .await;
    }

    async fn recv(&mut self) -> Value {
        loop {
            let m = tokio::time::timeout(Duration::from_secs(10), self.ws.next())
                .await
                .expect("a message within 10 s")
                .unwrap()
                .unwrap();
            if let Message::Text(t) = m {
                let v: Value = serde_json::from_str(&t).unwrap();
                match v["type"].as_str().unwrap() {
                    "snapshot" => {
                        let version = v["version"].as_u64().unwrap();
                        self.order.push(version);
                        self.kinds.push("snapshot");
                        self.snapshots.insert(version, v["state"].clone());
                    }
                    "patch" => {
                        let version = v["version"].as_u64().unwrap();
                        let mut state = self.snapshots[&v["since"].as_u64().unwrap()].clone();
                        for set in v["set"].as_array().unwrap() {
                            let mut at = &mut state;
                            for step in set[0].as_array().unwrap() {
                                at = match step.as_u64() {
                                    Some(i) => at.get_mut(i as usize),
                                    None => at.get_mut(step.as_str().unwrap()),
                                }
                                .expect("a patch's path is in the state");
                            }
                            *at = set[1].clone();
                        }
                        self.order.push(version);
                        self.kinds.push("patch");
                        self.snapshots.insert(version, state);
                    }
                    "receipt" => self.receipts.push(v.clone()),
                    _ => self.other.push(v.clone()),
                }
                return v;
            }
        }
    }

    async fn receipt(&mut self, id: &str) -> Value {
        loop {
            if let Some(r) = self.receipts.iter().find(|r| r["id"] == id) {
                return r.clone();
            }
            self.recv().await;
        }
    }

    /// The `n`th receipt for `id` (a refusal that was not recorded can be followed by one
    /// that was).
    async fn nth_receipt(&mut self, id: &str, n: usize) -> Value {
        loop {
            if let Some(r) = self.receipts.iter().filter(|r| r["id"] == id).nth(n) {
                return r.clone();
            }
            self.recv().await;
        }
    }

    async fn message(&mut self, kind: &str) -> Value {
        self.message_where(kind, |_| true).await
    }

    async fn message_where(&mut self, kind: &str, f: impl Fn(&Value) -> bool) -> Value {
        loop {
            if let Some(m) = self.other.iter().find(|m| m["type"] == kind && f(m)) {
                return m.clone();
            }
            self.recv().await;
        }
    }

    /// The next admission `f` accepts that arrives from here on, within 10 s.
    async fn next_admission(&mut self, f: impl Fn(&Value) -> bool) -> Value {
        let read = self.other.len();
        let next = async {
            loop {
                let new = self.other[read..]
                    .iter()
                    .find(|m| m["type"] == "admission" && f(m));
                if let Some(m) = new {
                    return m.clone();
                }
                self.recv().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), next)
            .await
            .expect("the admission within 10 s")
    }

    /// Read until a snapshot at or past `version` arrives; returns its state.
    async fn at_least(&mut self, version: u64) -> Value {
        loop {
            if let Some((_, s)) = self.snapshots.range(version..).next_back() {
                return s.clone();
            }
            self.recv().await;
        }
    }

    /// Read until the latest snapshot satisfies `f`.
    /// `until`, failing after 15 s: `until` alone waits for as long as snapshots come.
    async fn until_within(&mut self, f: impl Fn(&Value) -> bool) -> Value {
        tokio::time::timeout(Duration::from_secs(15), self.until(f))
            .await
            .expect("the snapshot within 15 s")
    }

    async fn until(&mut self, f: impl Fn(&Value) -> bool) -> Value {
        loop {
            if let Some((_, s)) = self.snapshots.iter().next_back() {
                if f(s) {
                    return s.clone();
                }
            }
            self.recv().await;
        }
    }

    fn latest(&self) -> (u64, &Value) {
        let (v, s) = self.snapshots.iter().next_back().unwrap();
        (*v, s)
    }
}

#[tokio::test]
async fn a_viewer_gets_a_snapshot_on_connect_and_receipts_with_rising_versions() {
    let (url, _h) = coordinator(allow_all()).await;
    let mut a = Viewer::connect(&url).await;
    let hello = a.recv().await;
    assert_eq!(hello["type"], "hello", "the first message names the viewer");
    assert!(hello["viewer"].as_str().unwrap().starts_with("v-"));
    assert_eq!(hello["turnstile"], Value::Null, "no Turnstile configured");
    let admission = a.recv().await;
    assert_eq!(
        admission["type"], "admission",
        "the second says how it receives the image"
    );
    assert_eq!(
        admission["locked"], false,
        "everyone is seated without a broadcast"
    );
    let first = a.recv().await;
    assert_eq!(first["type"], "snapshot");
    for key in [
        "tiles",
        "aggregates",
        "fleet",
        "scene",
        "next_race_at",
        "cooldown_until",
        "relaunch_all",
        "scoreboard",
        "races",
        "nudges",
        "borrow",
        "failures",
        "claims",
        "viewers",
        "actions",
    ] {
        assert!(first["state"].get(key).is_some(), "snapshot lacks {key}");
    }
    let mut last = 0;
    for i in 0..3 {
        let id = format!("l-{i}");
        a.intent(&id, "light", light(i as f64)).await;
        let r = a.receipt(&id).await;
        assert_eq!(r["outcome"], "committed", "{r}");
        let version = r["version"].as_u64().unwrap();
        assert!(
            version > last,
            "receipt versions must rise: {version} after {last}"
        );
        last = version;
        let s = a.at_least(version).await;
        assert_eq!(s["scene"]["lights"][i]["pos"][0], i as f64);
        let mine = s["actions"].as_array().unwrap().last().unwrap().clone();
        assert_eq!(
            mine["viewer"], hello["viewer"],
            "the action names this viewer"
        );
        assert_eq!(mine["id"], id.as_str());
    }
    assert!(
        a.order.windows(2).all(|w| w[0] < w[1]),
        "snapshot versions went back: {:?}",
        a.order
    );
    a.intent(
        "bad-1",
        "light",
        json!({"pos": [1.0e9, 0.0, 0.0], "color": [1, 1, 1]}),
    )
    .await;
    let r = a.receipt("bad-1").await;
    assert_eq!(r["outcome"], "refused");
    assert_eq!(r["reason"], "pos must be within 1000000");
    // The camera is the director's: viewers cannot steer the wall or set its time of day.
    for name in ["camera", "time_of_day", "relaunch_all", "set_auto_relaunch"] {
        a.intent(name, name, json!({})).await;
        let r = a.receipt(name).await;
        assert_eq!(r["reason"], format!("unknown intent {name:?}"), "{r}");
    }
}

#[tokio::test]
async fn a_repeated_intent_id_returns_its_first_receipt_and_applies_once() {
    let (url, _h) = coordinator(allow_all()).await;
    let mut a = Viewer::connect(&url).await;
    a.recv().await;
    a.intent("same", "light", light(1.0)).await;
    let first = a.receipt("same").await;
    // The retry carries a different value; it must change nothing.
    a.intent("same", "light", light(2.0)).await;
    a.intent("marker", "light", light(3.0)).await;
    let marker = a.receipt("marker").await;
    let repeats: Vec<&Value> = a.receipts.iter().filter(|r| r["id"] == "same").collect();
    assert_eq!(repeats.len(), 2);
    assert_eq!(
        repeats[0], repeats[1],
        "a repeated id must get the first receipt"
    );
    // The ticker can move the version between the two receipts, so only the order is
    // fixed; that the repeat applied nothing is the action count below.
    assert!(first["version"].as_u64().unwrap() < marker["version"].as_u64().unwrap());
    let s = a.at_least(marker["version"].as_u64().unwrap()).await;
    let named: Vec<&Value> = s["actions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|x| x["name"] == "light")
        .collect();
    assert_eq!(named.len(), 2, "the repeat must not be applied: {named:?}");
    // A word retried with the same id also gets its first receipt, without a second check.
    a.intent("w", "word", json!({"text": "hello"})).await;
    let w1 = a.receipt("w").await;
    a.intent("w", "word", json!({"text": "hello"})).await;
    a.intent("marker2", "light", light(4.0)).await;
    a.receipt("marker2").await;
    let ws: Vec<&Value> = a.receipts.iter().filter(|r| r["id"] == "w").collect();
    assert_eq!(ws.len(), 2);
    assert_eq!(ws[0], &w1);
    assert_eq!(ws[1], &w1);
}

#[tokio::test]
async fn two_viewers_see_the_same_state_at_every_version_both_saw() {
    let (url, _h) = coordinator(allow_all()).await;
    let mut a = Viewer::connect_from(&url, Some("198.51.100.1")).await;
    let mut b = Viewer::connect_from(&url, Some("198.51.100.2")).await;
    a.recv().await;
    b.recv().await;
    for i in 0..20 {
        let (who, id) = if i % 2 == 0 {
            (&mut a, format!("a-{i}"))
        } else {
            (&mut b, format!("b-{i}"))
        };
        who.intent(&id, "light", light(i as f64)).await;
        // The two viewers' sockets are read by separate tasks, so without this wait the
        // next viewer's light can be committed first and the scene's order below is the
        // order of arrival, not of sending.
        who.receipt(&id).await;
        who.intent(&format!("{id}-n"), "nudge", json!({"target": "coast"}))
            .await;
    }
    let ra = a.receipt("a-18-n").await["version"].as_u64().unwrap();
    let rb = b.receipt("b-19-n").await["version"].as_u64().unwrap();
    let end = ra.max(rb);
    a.at_least(end).await;
    b.at_least(end).await;
    let mut common = 0;
    for (v, sa) in &a.snapshots {
        if let Some(sb) = b.snapshots.get(v) {
            assert_eq!(sa, sb, "viewers disagree at version {v}");
            common += 1;
        }
    }
    assert!(common >= 1);
    let (va, sa) = a.latest();
    let (vb, sb) = b.latest();
    assert_eq!(va, vb);
    assert_eq!(sa, sb);
    assert_eq!(sa["viewers"]["count"], 2);
    // Three lights per address: the newest three of each.
    let xs: Vec<f64> = sa["scene"]["lights"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["pos"][0].as_f64().unwrap())
        .collect();
    assert_eq!(xs, vec![14.0, 15.0, 16.0, 17.0, 18.0, 19.0]);
    for v in [&a, &b] {
        assert!(v.order.windows(2).all(|w| w[0] < w[1]), "{:?}", v.order);
    }
}

/// A page that asks for patches holds what one that does not is sent, at every version both
/// saw, and starts from a whole snapshot on every connection. One that never asks gets
/// snapshots alone, as a page built before patches does.
#[tokio::test]
async fn a_page_that_asks_for_patches_holds_the_state_a_page_of_snapshots_is_sent() {
    let (url, _h) = coordinator(allow_all()).await;
    let ask = json!({"type": "seat", "ticket": null, "patches": true});
    let mut whole = Viewer::connect_from(&url, Some("198.51.100.1")).await;
    let mut patched = Viewer::connect_raw(&url, Some("198.51.100.2")).await;
    patched.send(ask.clone()).await;
    whole.until(|s| s["viewers"]["count"] == 2).await;
    for i in 0..12 {
        // A light grows a list, a word a list of its own, a nudge changes values in place.
        whole
            .intent(&format!("l-{i}"), "light", light(i as f64))
            .await;
        whole
            .intent(&format!("n-{i}"), "nudge", json!({"target": "coast"}))
            .await;
        whole.receipt(&format!("n-{i}")).await;
    }
    let end = whole.receipt("n-11").await["version"].as_u64().unwrap();
    whole.at_least(end).await;
    patched.at_least(end).await;
    let mut by_patch = 0;
    for (v, kind) in patched.order.iter().zip(&patched.kinds) {
        if let Some(s) = whole.snapshots.get(v) {
            assert_eq!(&patched.snapshots[v], s, "version {v}");
            by_patch += usize::from(*kind == "patch");
        }
    }
    assert!(by_patch >= 1, "{:?}", patched.kinds);
    assert!(
        whole.kinds.iter().all(|k| *k == "snapshot"),
        "{:?}",
        whole.kinds
    );
    assert_eq!(patched.kinds[0], "snapshot");

    drop(patched);
    let mut again = Viewer::connect_raw(&url, Some("198.51.100.2")).await;
    again.send(ask).await;
    let s = again.until(|_| true).await;
    assert_eq!(again.kinds, ["snapshot"]);
    assert_eq!(s["scene"]["lights"], whole.latest().1["scene"]["lights"]);
}

#[tokio::test]
async fn words_need_an_allow_from_the_text_check() {
    let checker: Arc<dyn TextChecker> = Arc::new(FakeCheck {
        refuse: vec!["nasty".into()],
        fail: false,
        delay: Duration::from_millis(50),
    });
    let (url, _h) = coordinator(checker).await;
    let mut a = Viewer::connect_from(&url, Some("198.51.100.1")).await;
    let mut b = Viewer::connect_from(&url, Some("198.51.100.2")).await;
    a.recv().await;
    a.intent("w1", "word", json!({"text": "hello"})).await;
    let r = a.receipt("w1").await;
    assert_eq!(r["outcome"], "committed", "{r}");
    assert_eq!(r["check"]["verdict"], "allow");
    b.intent("w2", "word", json!({"text": "so nasty"})).await;
    let r = b.receipt("w2").await;
    assert_eq!(r["outcome"], "refused");
    assert_eq!(r["check"]["verdict"], "refuse");
    // Rate limited before the check: no verdict.
    a.intent("w3", "word", json!({"text": "again"})).await;
    let r = a.receipt("w3").await;
    assert_eq!(r["reason"], "one word per 5 s per client");
    assert!(r.get("check").is_none());
    a.intent("w4", "word", json!({"text": "x".repeat(30)}))
        .await;
    assert_eq!(a.receipt("w4").await["outcome"], "refused");
    let s = a.at_least(r["version"].as_u64().unwrap()).await;
    let text = s.to_string();
    assert!(text.contains("hello"));
    assert!(
        !text.contains("nasty"),
        "a refused word reached the snapshot"
    );
}

/// A word is judged together with the words already in the sky, so two harmless words
/// cannot make an unacceptable phrase.
#[tokio::test]
async fn a_word_is_checked_with_every_word_in_the_sky() {
    let checker: Arc<dyn TextChecker> = Arc::new(FakeCheck {
        refuse: vec!["bad word".into()],
        fail: false,
        delay: Duration::ZERO,
    });
    let (url, _h) = coordinator(checker).await;
    let mut a = Viewer::connect_from(&url, Some("198.51.100.1")).await;
    let mut b = Viewer::connect_from(&url, Some("198.51.100.2")).await;
    a.intent("w1", "word", json!({"text": "bad"})).await;
    assert_eq!(a.receipt("w1").await["outcome"], "committed");
    b.intent("w2", "word", json!({"text": "word"})).await;
    let r = b.receipt("w2").await;
    assert_eq!(r["outcome"], "refused", "{r}");
    assert_eq!(r["check"]["verdict"], "refuse");
    assert_eq!(r["check"]["sky"], json!(["bad"]));
}

/// A text check that cannot run refuses the word and marks the coordinator degraded, so
/// the page can say why words are not appearing.
#[tokio::test]
async fn a_failing_text_check_degrades_the_coordinator() {
    let down: Arc<dyn TextChecker> = Arc::new(FakeCheck {
        refuse: vec![],
        fail: true,
        delay: Duration::ZERO,
    });
    let (url, _h) = coordinator(down).await;
    let mut c = Viewer::connect(&url).await;
    c.intent("w", "word", json!({"text": "hello"})).await;
    let r = c.receipt("w").await;
    assert_eq!(r["outcome"], "refused");
    assert_eq!(r["check"]["verdict"], "error");
    let s = c
        .until(|s| {
            s["failures"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["kind"] == "coordinator_degraded")
        })
        .await;
    let f = s["failures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["kind"] == "coordinator_degraded")
        .unwrap()
        .clone();
    assert_eq!(f["component"], "text_check");
    // The receipt, its check and the failures list are public: they carry a fixed
    // sentence, and the checker's own error ("fake text check is down") stays in the log.
    assert_eq!(f["reason"], CHECK_FAILED, "{f}");
    assert_eq!(r["reason"], CHECK_FAILED, "{r}");
    assert_eq!(r["check"]["reason"], CHECK_FAILED, "{r}");
}

/// A coordinator started with `--text-check none` tells the viewer words are off, not
/// that a check failed.
#[tokio::test]
async fn without_a_text_check_viewers_read_that_words_are_off() {
    let (url, _h) = coordinator(Arc::new(NoCheck)).await;
    let mut c = Viewer::connect(&url).await;
    c.intent("w", "word", json!({"text": "Hi!"})).await;
    let r = c.receipt("w").await;
    assert_eq!(r["outcome"], "refused");
    assert_eq!(r["reason"], WORDS_OFF, "{r}");
}

/// Limits are per client address: `CF-Connecting-IP` when the coordinator trusts it (it
/// sits behind Cloudflare), else the peer address.
#[tokio::test]
async fn limits_are_keyed_by_the_client_address() {
    let c = coordinator_with(Opts::default()).await;
    let mut a = Viewer::connect_from(&c.url, Some("198.51.100.1")).await;
    let mut b = Viewer::connect_from(&c.url, Some("198.51.100.2")).await;
    let mut a2 = Viewer::connect_from(&c.url, Some("198.51.100.1")).await;
    a.intent("w1", "word", json!({"text": "one"})).await;
    assert_eq!(a.receipt("w1").await["outcome"], "committed");
    b.intent("w2", "word", json!({"text": "two"})).await;
    assert_eq!(b.receipt("w2").await["outcome"], "committed");
    // A second connection from the first address shares its limit.
    a2.intent("w3", "word", json!({"text": "three"})).await;
    assert_eq!(
        a2.receipt("w3").await["reason"],
        "one word per 5 s per client"
    );

    // Not trusted: the header is ignored and both connections are 127.0.0.1.
    let c = coordinator_with(Opts {
        trust_cf: false,
        ..Opts::default()
    })
    .await;
    let mut a = Viewer::connect_from(&c.url, Some("198.51.100.1")).await;
    let mut b = Viewer::connect_from(&c.url, Some("198.51.100.2")).await;
    a.intent("w1", "word", json!({"text": "one"})).await;
    assert_eq!(a.receipt("w1").await["outcome"], "committed");
    b.intent("w2", "word", json!({"text": "two"})).await;
    assert_eq!(
        b.receipt("w2").await["reason"],
        "one word per 5 s per client"
    );
}

/// An IPv6 client is counted by its /64: a second address in the same /64 shares the first
/// one's limits, an address in another /64 does not.
#[tokio::test]
async fn ipv6_limits_are_keyed_by_the_slash_64() {
    let c = coordinator_with(Opts::default()).await;
    let mut a = Viewer::connect_from(&c.url, Some("2001:db8:1:2::1")).await;
    let mut a2 = Viewer::connect_from(&c.url, Some("2001:db8:1:2:abcd::7")).await;
    let mut b = Viewer::connect_from(&c.url, Some("2001:db8:1:3::1")).await;
    a.intent("w1", "word", json!({"text": "one"})).await;
    assert_eq!(a.receipt("w1").await["outcome"], "committed");
    a2.intent("w2", "word", json!({"text": "two"})).await;
    assert_eq!(
        a2.receipt("w2").await["reason"],
        "one word per 5 s per client",
        "another address in the same /64 is the same client"
    );
    b.intent("w3", "word", json!({"text": "three"})).await;
    assert_eq!(b.receipt("w3").await["outcome"], "committed");
}

/// Open a `/live` socket as a client at `ip`, or the HTTP status it was refused with.
async fn try_live(url: &str, ip: &str) -> Result<Ws, (u16, Option<String>)> {
    let mut req = url.into_client_request().unwrap();
    req.headers_mut()
        .insert("cf-connecting-ip", ip.parse().unwrap());
    match fcvm::tls_provider::ws_connect(req).await {
        Ok((ws, _)) => Ok(ws),
        Err(tokio_tungstenite::tungstenite::Error::Http(r)) => Err((
            r.status().as_u16(),
            r.headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string),
        )),
        Err(e) => panic!("connecting to {url}: {e}"),
    }
}

/// One IPv6 /64 holds at most `per_ipv6_64` `/live` sockets, one IPv4 address (carrier NAT
/// puts many people behind one) the larger `per_ipv4`, and the coordinator `total`; a socket
/// past any of them is refused with 503 and a `Retry-After`, and a closed socket gives its
/// place back.
#[tokio::test]
async fn live_sockets_are_capped_per_client_and_in_all() {
    let c = coordinator_with(Opts {
        sockets: live::SocketCaps {
            per_ipv6_64: 2,
            per_ipv4: 4,
            total: 7,
        },
        ..Opts::default()
    })
    .await;
    let full = Some((503, Some(live::FULL_RETRY_AFTER_SECS.to_string())));
    // One subscriber's /64, from two of its addresses.
    let _v1 = try_live(&c.url, "2001:db8:1:2::1")
        .await
        .expect("first IPv6 socket");
    let _v2 = try_live(&c.url, "2001:db8:1:2::2")
        .await
        .expect("second IPv6 socket");
    assert_eq!(
        try_live(&c.url, "2001:db8:1:2::3").await.err(),
        full,
        "a third socket from one /64"
    );
    // One IPv4 address holds more than a /64 may.
    let mut v4 = Vec::new();
    for i in 0..4 {
        v4.push(
            try_live(&c.url, "198.51.100.1")
                .await
                .unwrap_or_else(|e| panic!("IPv4 socket {}: {e:?}", i + 1)),
        );
    }
    assert_eq!(
        try_live(&c.url, "198.51.100.1").await.err(),
        full,
        "a fifth socket from one IPv4 address"
    );
    let _b1 = try_live(&c.url, "198.51.100.2")
        .await
        .expect("another client");
    let a1 = v4.pop().unwrap();
    assert_eq!(
        try_live(&c.url, "198.51.100.3").await.err().map(|e| e.0),
        Some(503),
        "past the total"
    );
    // A closed socket frees its place.
    drop(a1);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match try_live(&c.url, "198.51.100.3").await {
            Ok(_) => break,
            Err(_) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await
            }
            Err(e) => panic!("a closed socket's place was never given back: {e:?}"),
        }
    }
}

/// An Access JWT as Cloudflare forwards it: only the payload is read, so the signature is
/// a placeholder.
fn unsigned_access_jwt(claims: Value) -> String {
    format!(
        "{}.{}.sig",
        admission::b64url(br#"{"alg":"RS256"}"#),
        admission::b64url(claims.to_string().as_bytes())
    )
}

/// Through the staging page's Worker every viewer arrives with the Worker's
/// `CF-Connecting-IP`; the viewer's own address is in `x-fleet-viewer-ip`, which counts only
/// with `--access-viewer-address` and only on a request Access admitted with a service token.
/// Without the switch (a coordinator no connector verifies Access for), a forged service-token
/// payload must not let a caller choose its address.
#[tokio::test]
async fn a_forwarded_viewer_address_counts_only_with_a_service_token() {
    let worker = "2001:db8::103";
    let service = unsigned_access_jwt(
        json!({"type": "app", "common_name": "example-client.access", "email": ""}),
    );
    let person = unsigned_access_jwt(json!({"type": "app", "email": "viewer@example.test"}));
    for (access_viewer, jwt, separate) in [
        (true, Some(service.as_str()), true),
        (true, Some(person.as_str()), false),
        (true, None, false),
        (false, Some(service.as_str()), false),
    ] {
        let c = coordinator_with(Opts {
            access_viewer,
            ..Opts::default()
        })
        .await;
        let headers = |viewer: &'static str| {
            let mut h = vec![("cf-connecting-ip", worker), ("x-fleet-viewer-ip", viewer)];
            if let Some(j) = jwt {
                h.push(("cf-access-jwt-assertion", j));
            }
            h
        };
        let mut a = Viewer::connect_seated_with_headers(&c.url, &headers("198.51.100.1")).await;
        let mut b = Viewer::connect_seated_with_headers(&c.url, &headers("198.51.100.2")).await;
        a.intent("w1", "word", json!({"text": "one"})).await;
        assert_eq!(a.receipt("w1").await["outcome"], "committed");
        b.intent("w2", "word", json!({"text": "two"})).await;
        let r = b.receipt("w2").await;
        if separate {
            assert_eq!(
                r["outcome"], "committed",
                "service token: each viewer has its own limit: {r}"
            );
        } else {
            assert_eq!(
                r["reason"], "one word per 5 s per client",
                "switch {access_viewer}, jwt {jwt:?}: the header must not count: {r}"
            );
        }
    }
}

/// With Turnstile on, a connection's intents are refused (and not recorded) until it has
/// sent a token the verifier accepts.
#[tokio::test]
async fn intents_wait_for_turnstile() {
    let c = coordinator_with(Opts {
        verifier: Arc::new(turnstile::Fake {
            accept: ["good".to_string()].into_iter().collect(),
        }),
        site_key: Some("site-key-for-tests".into()),
        ..Opts::default()
    })
    .await;
    let mut a = Viewer::connect(&c.url).await;
    let hello = a.recv().await;
    assert_eq!(hello["turnstile"], "site-key-for-tests", "{hello}");
    a.intent("l", "light", light(1.0)).await;
    let r = a.nth_receipt("l", 0).await;
    assert_eq!(r["outcome"], "refused");
    assert_eq!(r["reason"], "verify first");
    a.send(json!({"type": "verify", "token": "bad"})).await;
    let v = a.message("verified").await;
    assert_eq!(v["ok"], false);
    a.other.clear();
    a.send(json!({"type": "verify", "token": "good"})).await;
    let v = a.message("verified").await;
    assert_eq!(v["ok"], true, "{v}");
    // The refusal was not recorded, so the same id now goes through.
    a.intent("l", "light", light(1.0)).await;
    let r = a.nth_receipt("l", 1).await;
    assert_eq!(r["outcome"], "committed", "{r}");
}

/// A Turnstile verifier for tests that accepts the token `good`.
fn turnstile_fake() -> Arc<dyn Verifier> {
    Arc::new(turnstile::Fake {
        accept: ["good".to_string()].into_iter().collect(),
    })
}

/// The latest published state, as a page would read it.
fn published(handle: &Handle) -> Value {
    let text = handle.snapshot.borrow().text().clone();
    serde_json::from_str::<Value>(&text).unwrap()["state"].clone()
}

/// With Turnstile on, a connection that has not verified is not a viewer: it holds no seat and
/// no direct token (it watches the broadcast), and it is neither counted nor active. Once
/// siteverify accepts its token it joins and is seated.
#[tokio::test]
async fn an_unverified_connection_neither_joins_nor_takes_a_seat_until_it_verifies() {
    let gate = test_gate(10, Duration::from_secs(60));
    let c = coordinator_with(Opts {
        verifier: turnstile_fake(),
        site_key: Some("site-key-for-tests".into()),
        gate: Some(gate.clone()),
        ..Opts::default()
    })
    .await;
    let mut a = Viewer::connect(&c.url).await;
    let mut b = Viewer::connect(&c.url).await;
    for v in [&mut a, &mut b] {
        let adm = v.message("admission").await;
        assert_eq!(adm["verify"], true, "{adm}");
        assert_eq!(adm["seat"], Value::Null, "{adm}");
        assert_eq!(
            adm["direct"],
            Value::Null,
            "no direct token before verify: {adm}"
        );
        assert_eq!(adm["locked"], true, "{adm}");
        assert_eq!(
            adm["broadcast"]["value"], "https://playback.example/channel.m3u8",
            "an unverified connection watches the broadcast: {adm}"
        );
    }
    b.send(json!({"type": "visibility", "visible": true})).await;
    assert_eq!(gate.seats.held(Instant::now()), 0, "no seat before verify");
    // One of them verifies: it joins and is seated; the other is still nobody.
    a.send(json!({"type": "verify", "token": "good"})).await;
    assert_eq!(a.message("verified").await["ok"], true);
    let seated = a
        .message_where("admission", |m| m["seat"].is_string())
        .await;
    assert_eq!(seated["verify"], false, "{seated}");
    assert!(seated["direct"]["value"].is_string(), "{seated}");
    let s = a.until(|s| s["viewers"]["count"] == 1).await;
    assert_eq!(s["viewers"]["active"], 1, "{s}");
    assert_eq!(gate.seats.held(Instant::now()), 1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let s = published(&c.handle);
    assert_eq!(
        s["viewers"]["count"], 1,
        "the unverified connection is not a viewer: {}",
        s["viewers"]
    );
    // The other verifies too.
    b.send(json!({"type": "verify", "token": "good"})).await;
    assert!(b
        .message_where("admission", |m| m["seat"].is_string())
        .await["direct"]["value"]
        .is_string());
    b.until(|s| s["viewers"]["active"] == 2).await;
}

/// A page hidden before it verifies (a background tab whose check passes on its own) is
/// hidden once it joins: the `visibility: false` it sent while unverified is kept, not lost,
/// so it does not count as active and hold the fleet awake.
#[tokio::test]
async fn a_page_hidden_before_it_verifies_joins_hidden() {
    let c = coordinator_with(Opts {
        verifier: turnstile_fake(),
        site_key: Some("site-key-for-tests".into()),
        ..Opts::default()
    })
    .await;
    let mut v = Viewer::connect(&c.url).await;
    assert_eq!(v.message("admission").await["verify"], true);
    v.send(json!({"type": "visibility", "visible": false}))
        .await;
    v.send(json!({"type": "verify", "token": "good"})).await;
    assert_eq!(v.message("verified").await["ok"], true);
    let s = v.until(|s| s["viewers"]["count"] == 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let s = if s["viewers"]["active"] == 0 {
        s
    } else {
        published(&c.handle)
    };
    assert_eq!(s["viewers"]["active"], 0, "{}", s["viewers"]);
    // And it turns active when it becomes visible.
    v.send(json!({"type": "visibility", "visible": true})).await;
    v.until(|s| s["viewers"]["active"] == 1).await;
}

/// A page that shows Starts mode reaches the state as such, whether it said so before its check
/// passed or after, and while it is unverified it asks for nothing.
#[tokio::test]
async fn a_starts_page_asks_for_its_host_once_it_is_verified() {
    let shows = json!({"type": "visibility", "visible": true, "starts": true});
    let verify = json!({"type": "verify", "token": "good"});
    for messages in [[&shows, &verify], [&verify, &shows]] {
        let (store, mut stored) = tokio::sync::mpsc::unbounded_channel::<store::StoreCmd>();
        let c = coordinator_with(Opts {
            verifier: turnstile_fake(),
            site_key: Some("site-key-for-tests".into()),
            store: Some(store),
            ..Opts::default()
        })
        .await;
        let mut v = Viewer::connect(&c.url).await;
        for m in messages {
            v.send(m.clone()).await;
        }
        let wanted = async {
            loop {
                let cmd = stored.recv().await.expect("the coordinator runs");
                if let Some(ack) = cmd.ack {
                    let _ = ack.send(true);
                }
                let Some(bytes) = cmd.bytes else { continue };
                let fleet = serde_json::from_slice::<Value>(&bytes).unwrap()["fleet"].take();
                if fleet["starts_demand"]["wanted"] == true {
                    return fleet;
                }
            }
        };
        let fleet = tokio::time::timeout(Duration::from_secs(120), wanted)
            .await
            .unwrap_or_else(|_| panic!("no Starts host is wanted after {messages:?}"));
        assert_eq!(fleet["viewers"].as_object().unwrap().len(), 1, "{fleet}");
    }
}

/// An unverified connection is no arrival: it does not wake a sleeping fleet, and its Wake
/// button is refused until it verifies. Verifying is its arrival, and the fleet wakes.
#[tokio::test]
async fn an_unverified_connection_does_not_wake_the_fleet_and_a_verified_one_does() {
    let c = coordinator_with(Opts {
        config: Config {
            light_interval_ms: 0,
            power_managed: true,
            idle_scale_down_secs: 600,
            sleep_without_new_viewer_secs: 1,
            ..Config::default()
        },
        verifier: turnstile_fake(),
        site_key: Some("site-key-for-tests".into()),
        ..Opts::default()
    })
    .await;
    let mut v = Viewer::connect(&c.url).await;
    assert_eq!(v.message("admission").await["verify"], true);
    let asleep = v.until(|s| s["fleet"]["power"]["state"] == "asleep").await;
    let arrived = asleep["fleet"]["power"]["last_arrival_at"].clone();
    // The Wake button before verifying: refused and not recorded.
    v.intent("w", "wake", json!({})).await;
    assert_eq!(v.nth_receipt("w", 0).await["reason"], "verify first");
    // Another new page that has not verified: no arrival either.
    let mut other = Viewer::connect(&c.url).await;
    assert_eq!(other.message("admission").await["verify"], true);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let s = published(&c.handle);
    assert_eq!(
        s["fleet"]["power"]["state"], "asleep",
        "{}",
        s["fleet"]["power"]
    );
    assert_eq!(s["fleet"]["power"]["last_arrival_at"], arrived);
    assert_eq!(s["viewers"]["count"], 0, "{}", s["viewers"]);
    // Verified: an arrival, and the fleet wakes.
    v.send(json!({"type": "verify", "token": "good"})).await;
    assert_eq!(v.message("verified").await["ok"], true);
    let s = v.until(|s| s["fleet"]["power"]["state"] != "asleep").await;
    assert!(
        s["fleet"]["power"]["last_arrival_at"].as_u64() > arrived.as_u64(),
        "{}",
        s["fleet"]["power"]
    );
    assert_eq!(s["viewers"]["active"], 1, "{}", s["viewers"]);
}

/// A siteverify that answers an error, never answers, or cannot be reached fails closed: the
/// connection is told it is not verified, stays unseated with no direct token, and its intents
/// are still refused.
#[tokio::test]
async fn a_siteverify_outage_leaves_the_connection_unverified() {
    use axum::routing::post;
    let serve = |app: axum::Router| async move {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/siteverify", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        url
    };
    let error = serve(axum::Router::new().route(
        "/siteverify",
        post(|| async { (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "down") }),
    ))
    .await;
    let hangs = serve(axum::Router::new().route(
        "/siteverify",
        post(|| async {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            "never"
        }),
    ))
    .await;
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}/siteverify", l.local_addr().unwrap())
    };
    for url in [error, hangs, closed] {
        let gate = test_gate(10, Duration::from_secs(60));
        let verifier = turnstile::Siteverify::with_timeout(
            "secret-for-tests".into(),
            Some(url.clone()),
            Duration::from_millis(300),
        )
        .unwrap();
        let c = coordinator_with(Opts {
            verifier: Arc::new(verifier),
            site_key: Some("site-key-for-tests".into()),
            gate: Some(gate.clone()),
            ..Opts::default()
        })
        .await;
        let mut v = Viewer::connect(&c.url).await;
        assert_eq!(v.message("admission").await["verify"], true);
        v.send(json!({"type": "verify", "token": "good"})).await;
        let answer = v.message("verified").await;
        assert_eq!(answer["ok"], false, "{url}: {answer}");
        v.intent("l", "light", light(1.0)).await;
        assert_eq!(
            v.nth_receipt("l", 0).await["reason"],
            "verify first",
            "{url}"
        );
        assert!(
            v.other
                .iter()
                .filter(|m| m["type"] == "admission")
                .all(|m| m["seat"].is_null() && m["direct"].is_null()),
            "{url}: {:?}",
            v.other
        );
        assert_eq!(gate.seats.held(Instant::now()), 0, "{url}");
        assert_eq!(published(&c.handle)["viewers"]["count"], 0, "{url}");
    }
}

/// A seat ticket this coordinator still holds was given to a verified connection, so a page
/// that reconnects with it is seated at once, without a new check, and returns (no arrival).
/// A ticket the coordinator does not hold proves nothing.
#[tokio::test]
async fn a_held_seat_ticket_counts_as_verified_and_a_forged_one_does_not() {
    let gate = test_gate(10, Duration::from_secs(60));
    let c = coordinator_with(Opts {
        verifier: turnstile_fake(),
        site_key: Some("site-key-for-tests".into()),
        gate: Some(gate.clone()),
        ..Opts::default()
    })
    .await;
    let mut a = Viewer::connect(&c.url).await;
    a.send(json!({"type": "verify", "token": "good"})).await;
    let ticket = a
        .message_where("admission", |m| m["seat"].is_string())
        .await["seat"]
        .as_str()
        .unwrap()
        .to_string();
    a.until(|s| s["viewers"]["count"] == 1).await;
    drop(a);
    let mut back = Viewer::connect_with_seat(&c.url, &ticket).await;
    let adm = back.message("admission").await;
    assert_eq!(adm["seat"], ticket.as_str(), "{adm}");
    assert_eq!(adm["verify"], false, "{adm}");
    assert!(adm["direct"]["value"].is_string(), "{adm}");
    back.until(|s| s["viewers"]["count"] == 1).await;
    // Intents go through without a verify.
    back.intent("l", "light", light(1.0)).await;
    assert_eq!(back.receipt("l").await["outcome"], "committed");
    let mut forged = Viewer::connect_with_seat(&c.url, "not-a-ticket").await;
    let adm = forged.message("admission").await;
    assert_eq!(adm["verify"], true, "{adm}");
    assert_eq!(adm["seat"], Value::Null, "{adm}");
    assert_eq!(adm["direct"], Value::Null, "{adm}");
    assert_eq!(gate.seats.held(Instant::now()), 1);
}

/// What the request proves ([`turnstile::RequestProof`], a valid Access JWT in production)
/// counts as verified before any token; a request it does not accept waits for `verify`.
#[tokio::test]
async fn a_request_the_proof_accepts_is_verified_from_the_start() {
    struct HeaderProof;
    #[async_trait::async_trait]
    impl turnstile::RequestProof for HeaderProof {
        async fn verified(&self, headers: &axum::http::HeaderMap) -> bool {
            headers.get("x-test-proof").is_some_and(|v| v == "yes")
        }
    }
    let gate = test_gate(10, Duration::from_secs(60));
    let c = coordinator_with(Opts {
        verifier: turnstile_fake(),
        proof: Arc::new(HeaderProof),
        site_key: Some("site-key-for-tests".into()),
        gate: Some(gate.clone()),
        ..Opts::default()
    })
    .await;
    let mut proven = Viewer::connect_seated_with_headers(&c.url, &[("x-test-proof", "yes")]).await;
    let adm = proven.message("admission").await;
    assert_eq!(adm["verify"], false, "{adm}");
    assert!(adm["direct"]["value"].is_string(), "{adm}");
    proven.until(|s| s["viewers"]["count"] == 1).await;
    proven.intent("l", "light", light(1.0)).await;
    assert_eq!(proven.receipt("l").await["outcome"], "committed");
    let mut not = Viewer::connect_seated_with_headers(&c.url, &[("x-test-proof", "no")]).await;
    let adm = not.message("admission").await;
    assert_eq!(adm["verify"], true, "{adm}");
    assert_eq!(adm["direct"], Value::Null, "{adm}");
}

const ACCESS_ISS: &str = "https://team.example.cloudflareaccess.com";
const LIVE_AUD: &str = "aud-live-for-tests";
const AGENT_AUD: &str = "aud-agent-for-tests";

/// An Access check over a JWKS served by the test, and the signer whose key it publishes.
async fn access_check(agent: bool) -> (Arc<access_jwt::AccessCheck>, access_testing::TestSigner) {
    let signer = access_testing::TestSigner::new(false, "kid-1");
    let (url, _) = access_testing::serve_keys(vec![signer.jwk()]).await;
    let check = access_jwt::AccessCheck {
        jwt: access_jwt::AccessJwt::with_certs_url(ACCESS_ISS, &url).unwrap(),
        live: vec![LIVE_AUD.into()],
        agent: if agent {
            vec![AGENT_AUD.into()]
        } else {
            vec![]
        },
    };
    (Arc::new(check), signer)
}

/// Access token claims: a service token for `aud`, valid for ten minutes.
fn access_claims(aud: &str, over: Value) -> Value {
    let now = now_ms() / 1000;
    let mut c = json!({"iss": ACCESS_ISS, "aud": [aud], "exp": now + 600, "iat": now,
        "type": "app", "common_name": "client-id.access", "email": ""});
    for (k, v) in over.as_object().unwrap() {
        c[k] = v.clone();
    }
    c
}

/// With Access checked by the coordinator, a `/live` request is verified for Turnstile only
/// by a token that verifies: a forged one (another key), one for another application, and an
/// expired one are not.
#[tokio::test]
async fn live_counts_only_a_valid_access_token_as_verified() {
    let (access, signer) = access_check(false).await;
    let forger = access_testing::TestSigner::new(true, "kid-1");
    let c = coordinator_with(Opts {
        verifier: turnstile_fake(),
        proof: access.clone(),
        access: Some(access),
        site_key: Some("site-key-for-tests".into()),
        gate: Some(test_gate(10, Duration::from_secs(60))),
        ..Opts::default()
    })
    .await;
    let valid = signer.token(&access_claims(LIVE_AUD, json!({})));
    let mut v =
        Viewer::connect_seated_with_headers(&c.url, &[("cf-access-jwt-assertion", &valid)]).await;
    let adm = v.message("admission").await;
    assert_eq!(adm["verify"], false, "a valid token is verified: {adm}");
    assert!(adm["direct"]["value"].is_string(), "{adm}");
    let past = now_ms() / 1000 - 10;
    for (what, token) in [
        ("forged", forger.token(&access_claims(LIVE_AUD, json!({})))),
        (
            "another application",
            signer.token(&access_claims("aud-other", json!({}))),
        ),
        (
            "expired",
            signer.token(&access_claims(LIVE_AUD, json!({"exp": past}))),
        ),
        (
            "unsigned",
            unsigned_access_jwt(access_claims(LIVE_AUD, json!({}))),
        ),
    ] {
        let mut v =
            Viewer::connect_seated_with_headers(&c.url, &[("cf-access-jwt-assertion", &token)])
                .await;
        let adm = v.message("admission").await;
        assert_eq!(adm["verify"], true, "{what}: {adm}");
        assert_eq!(adm["direct"], Value::Null, "{what}: {adm}");
    }
}

/// With `--access-viewer-address` and Access checked by the coordinator, only a service token
/// that verifies sets the address a request is limited by: a forged one does not.
#[tokio::test]
async fn a_forwarded_viewer_address_needs_a_verified_service_token() {
    let (access, signer) = access_check(false).await;
    let forger = access_testing::TestSigner::new(true, "kid-1");
    let worker = "2001:db8::103";
    for (token, separate) in [
        (signer.token(&access_claims(LIVE_AUD, json!({}))), true),
        (forger.token(&access_claims(LIVE_AUD, json!({}))), false),
        (
            signer.token(&access_claims(
                LIVE_AUD,
                json!({"common_name": "", "email": "viewer@example.test"}),
            )),
            false,
        ),
    ] {
        let c = coordinator_with(Opts {
            access_viewer: true,
            access: Some(access.clone()),
            ..Opts::default()
        })
        .await;
        let headers = |viewer: &'static str| {
            vec![
                ("cf-connecting-ip", worker),
                ("x-fleet-viewer-ip", viewer),
                ("cf-access-jwt-assertion", token.as_str()),
            ]
        };
        let mut a = Viewer::connect_seated_with_headers(&c.url, &headers("198.51.100.1")).await;
        let mut b = Viewer::connect_seated_with_headers(&c.url, &headers("198.51.100.2")).await;
        a.intent("w1", "word", json!({"text": "one"})).await;
        assert_eq!(a.receipt("w1").await["outcome"], "committed");
        b.intent("w2", "word", json!({"text": "two"})).await;
        let r = b.receipt("w2").await;
        if separate {
            assert_eq!(r["outcome"], "committed", "{r}");
        } else {
            assert_eq!(r["reason"], "one word per 5 s per client", "{r}");
        }
    }
}

/// An agent's hello naming `host`, with nothing to offer.
fn bare_hello(host: &str) -> AgentMsg {
    AgentMsg::Hello {
        host: host.into(),
        arch: "x86_64".into(),
        gpus: vec![],
        capacity: 0,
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
    }
}

/// The handshake status of `/agent` with these headers: 101 when it upgrades.
async fn agent_status(url: &str, headers: &[(&str, &str)]) -> u16 {
    let mut req = url.into_client_request().unwrap();
    for (name, value) in headers {
        let name =
            tokio_tungstenite::tungstenite::http::HeaderName::from_bytes(name.as_bytes()).unwrap();
        req.headers_mut().insert(name, value.parse().unwrap());
    }
    match fcvm::tls_provider::ws_connect(req).await {
        Ok(_) => 101,
        Err(tokio_tungstenite::tungstenite::Error::Http(r)) => r.status().as_u16(),
        Err(e) => panic!("{e}"),
    }
}

/// With agent audiences configured, `/agent` takes only a service token that verifies for one
/// of them: none, a forged one, one for another application, an expired one and a person's
/// are refused before the socket opens.
#[tokio::test]
async fn the_agent_socket_needs_a_verified_agent_service_token() {
    let (access, signer) = access_check(true).await;
    let forger = access_testing::TestSigner::new(true, "kid-1");
    let c = coordinator_with(Opts {
        access: Some(access),
        ..Opts::default()
    })
    .await;
    let url = c.url.replace("/live", "/agent");
    let past = now_ms() / 1000 - 10;
    assert_eq!(agent_status(&url, &[]).await, 403);
    for (what, token) in [
        ("forged", forger.token(&access_claims(AGENT_AUD, json!({})))),
        (
            "a /live token",
            signer.token(&access_claims(LIVE_AUD, json!({}))),
        ),
        (
            "expired",
            signer.token(&access_claims(AGENT_AUD, json!({"exp": past}))),
        ),
        (
            "a person",
            signer.token(&access_claims(
                AGENT_AUD,
                json!({"common_name": "", "email": "owner@example.test"}),
            )),
        ),
    ] {
        assert_eq!(
            agent_status(&url, &[("cf-access-jwt-assertion", &token)]).await,
            403,
            "{what}"
        );
    }
    let valid = signer.token(&access_claims(AGENT_AUD, json!({})));
    assert_eq!(
        agent_status(&url, &[("cf-access-jwt-assertion", &valid)]).await,
        101
    );
}

/// A dialed agent's hello must name one of this fleet's GPU hosts, pending or running: an
/// instance the host driver does not list (another fleet's, or no instance at all), one that
/// is terminated, and any while the listing fails are refused and never register.
#[tokio::test]
async fn an_agent_on_a_host_that_is_not_this_fleets_is_refused() {
    use fcvm::fleet::coord::hosts::{FakeHosts, Host, Market};
    let fake = Arc::new(FakeHosts::default());
    // Reached through Cloudflare: the source is CF-Connecting-IP (here the peer, 127.0.0.1,
    // for the hosts that dial without the header).
    let host = |id: &str, state: &str| Host {
        id: id.into(),
        state: state.into(),
        market: Market::Spot,
        sources: vec!["127.0.0.1".into(), "2001:db8:7:7::/80".into()],
        zone: None,
    };
    fake.hosts.lock().unwrap().insert(
        "us-east-1".into(),
        vec![
            host("i-0aaaaaaaaaaaaaaa1", "running"),
            host("i-0aaaaaaaaaaaaaaa2", "terminated"),
        ],
    );
    // Pages mode's host is an instance of the other group, in another region.
    let renders = renders_fake();
    renders.hosts.lock().unwrap().insert(
        "us-east-2".into(),
        vec![host("i-0ccccccccccccccc1", "running")],
    );
    let identity = agents::FleetHosts {
        groups: vec![
            agents::FleetGroup {
                class: fcvm::fleet::coord::hosts::HostClass::Gpu,
                driver: fake.clone(),
                regions: vec!["us-east-1".into()],
                failures: None,
            },
            agents::FleetGroup {
                class: fcvm::fleet::coord::hosts::HostClass::Renders,
                driver: renders.clone(),
                regions: vec!["us-east-2".into()],
                failures: None,
            },
        ],
        fixed: Vec::new(),
        fleet: "prod".into(),
    };
    let c = coordinator_with(Opts {
        agent_identity: Some(Arc::new(identity)),
        ..Opts::default()
    })
    .await;
    let url = c.url.replace("/live", "/agent");
    // The socket of a refused agent closes after its hello.
    let dial = |host: &'static str| {
        let url = url.clone();
        async move {
            let (mut ws, _) = fcvm::tls_provider::ws_connect(url).await.unwrap();
            ws.send(Message::Text(
                serde_json::to_string(&bare_hello(host)).unwrap().into(),
            ))
            .await
            .unwrap();
            ws
        }
    };
    let closes = |mut ws: Ws| async move {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match ws.next().await {
                    None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return,
                    Some(Ok(_)) => continue,
                }
            }
        })
        .await
        .expect("the coordinator closes a refused agent's socket");
    };
    closes(dial("i-0bbbbbbbbbbbbbbb1").await).await;
    closes(dial("i-0aaaaaaaaaaaaaaa2").await).await;
    // A listed, running instance named from somewhere else: an agent token is not a host, so
    // naming another fleet host (whose id any snapshot shows) does not make the caller it.
    for elsewhere in ["198.51.100.9", "2001:db8:7:8::1"] {
        let mut req = url.as_str().into_client_request().unwrap();
        req.headers_mut()
            .insert("cf-connecting-ip", elsewhere.parse().unwrap());
        let (mut ws, _) = fcvm::tls_provider::ws_connect(req).await.unwrap();
        ws.send(Message::Text(
            serde_json::to_string(&bare_hello("i-0aaaaaaaaaaaaaaa1"))
                .unwrap()
                .into(),
        ))
        .await
        .unwrap();
        closes(ws).await;
    }
    *fake.fail_lists.lock().unwrap() = [("us-east-1".to_string(), 1)].into_iter().collect();
    closes(dial("i-0aaaaaaaaaaaaaaa1").await).await;
    // The instance's class decides what its hello may say: pages mode's host says it runs the
    // mode and has no GPU, and a GPU host does not say it runs the mode. Each hello that does
    // not fit is refused before it reaches the state.
    let dial_msg = |msg: AgentMsg| {
        let url = url.clone();
        async move {
            let (mut ws, _) = fcvm::tls_provider::ws_connect(url).await.unwrap();
            ws.send(Message::Text(serde_json::to_string(&msg).unwrap().into()))
                .await
                .unwrap();
            ws
        }
    };
    let pages_hello = |host: &str, gpus: serde_json::Value| -> AgentMsg {
        serde_json::from_value(json!({"type": "hello", "host": host, "arch": "aarch64",
            "capacity": 1, "gpus": gpus, "renders": {"cpus": 40,
            "pages": [{"id": "example", "url": "https://example.com/"}]}}))
        .unwrap()
    };
    let t4 = json!([{"sbdf": "0000:01:00.0", "name": "Tesla T4"}]);
    closes(dial_msg(bare_hello("i-0ccccccccccccccc1")).await).await;
    closes(dial_msg(pages_hello("i-0ccccccccccccccc1", t4.clone())).await).await;
    closes(dial_msg(pages_hello("i-0aaaaaaaaaaaaaaa1", json!([]))).await).await;
    let mut before = Viewer::connect(&c.url).await;
    let s = before.until(|s| !s["scene"].is_null()).await;
    assert_eq!(s["fleet"]["agents"]["hosts"], json!([]), "{}", s["fleet"]);
    assert_eq!(s["fleet"]["hosts"], json!([]), "{}", s["fleet"]);
    assert!(s["renders"].is_null(), "{}", s["renders"]);
    // This fleet's running host registers, over IPv4 or from its IPv6 prefix.
    let mut req = url.as_str().into_client_request().unwrap();
    req.headers_mut()
        .insert("cf-connecting-ip", "2001:db8:7:7::42".parse().unwrap());
    let (mut ok6, _) = fcvm::tls_provider::ws_connect(req).await.unwrap();
    ok6.send(Message::Text(
        serde_json::to_string(&bare_hello("i-0aaaaaaaaaaaaaaa1"))
            .unwrap()
            .into(),
    ))
    .await
    .unwrap();
    let _ok = dial("i-0aaaaaaaaaaaaaaa1").await;
    let _pages = dial_msg(pages_hello("i-0ccccccccccccccc1", json!([]))).await;
    let mut v = Viewer::connect(&c.url).await;
    let s = tokio::time::timeout(
        Duration::from_secs(10),
        v.until(|s| {
            s["fleet"]["agents"]["hosts"]
                .as_array()
                .is_some_and(|h| h.len() == 2)
        }),
    )
    .await
    .expect("both groups' hosts register");
    let names: Vec<&str> = s["fleet"]["agents"]["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec!["i-0aaaaaaaaaaaaaaa1", "i-0ccccccccccccccc1"],
        "{}",
        s["fleet"]["agents"]
    );
}

/// Each source a host may register from is checked on a coordinator that knows only that
/// source: the IPv4 address, and the IPv6 prefix. With both on one coordinator, a refused
/// source the other one covers would still show the host registered (#1968).
#[tokio::test]
async fn an_agent_registers_from_each_of_its_hosts_sources_on_its_own() {
    use fcvm::fleet::coord::hosts::{FakeHosts, Host, Market};
    for (source, via_header, refused) in [
        ("127.0.0.1", None, "2001:db8:7:7::42"),
        (
            "2001:db8:7:7::/80",
            Some("2001:db8:7:7::42"),
            "2001:db8:7:8::1",
        ),
    ] {
        let fake = Arc::new(FakeHosts::default());
        fake.hosts.lock().unwrap().insert(
            "us-east-1".into(),
            vec![Host {
                id: "i-0aaaaaaaaaaaaaaa1".into(),
                state: "running".into(),
                market: Market::Spot,
                sources: vec![source.into()],
                zone: None,
            }],
        );
        let identity = agents::FleetHosts {
            groups: vec![agents::FleetGroup {
                class: fcvm::fleet::coord::hosts::HostClass::Gpu,
                driver: fake.clone(),
                regions: vec!["us-east-1".into()],
                failures: None,
            }],
            fixed: Vec::new(),
            fleet: "prod".into(),
        };
        let c = coordinator_with(Opts {
            agent_identity: Some(Arc::new(identity)),
            ..Opts::default()
        })
        .await;
        let url = c.url.replace("/live", "/agent");
        let dial = |from: Option<&str>| {
            let url = url.clone();
            let from = from.map(str::to_string);
            async move {
                let mut req = url.as_str().into_client_request().unwrap();
                if let Some(ip) = from {
                    req.headers_mut()
                        .insert("cf-connecting-ip", ip.parse().unwrap());
                }
                let (mut ws, _) = fcvm::tls_provider::ws_connect(req).await.unwrap();
                ws.send(Message::Text(
                    serde_json::to_string(&bare_hello("i-0aaaaaaaaaaaaaaa1"))
                        .unwrap()
                        .into(),
                ))
                .await
                .unwrap();
                ws
            }
        };
        // A source of another family or prefix is refused: its socket closes.
        let mut ws = dial(Some(refused)).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match ws.next().await {
                    None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return,
                    Some(Ok(_)) => continue,
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{refused} is refused on a coordinator that knows {source}"));
        let _ok = dial(via_header).await;
        let mut v = Viewer::connect(&c.url).await;
        let s = tokio::time::timeout(
            Duration::from_secs(10),
            v.until(|s| {
                s["fleet"]["agents"]["hosts"]
                    .as_array()
                    .is_some_and(|h| h.len() == 1)
            }),
        )
        .await
        .unwrap_or_else(|_| panic!("the host registers from {source} alone"));
        assert_eq!(
            s["fleet"]["agents"]["hosts"][0]["name"], "i-0aaaaaaaaaaaaaaa1",
            "{}",
            s["fleet"]["agents"]
        );
    }
}

#[tokio::test]
async fn pings_get_the_server_clock_and_garbage_gets_an_error() {
    let (url, _h) = coordinator(allow_all()).await;
    let mut a = Viewer::connect(&url).await;
    a.send(json!({"type": "ping", "client_unix_ms": 123.5}))
        .await;
    a.send(json!({"type": "nonsense"})).await;
    // hello, admission, clock, error
    while a.other.len() < 4 {
        a.recv().await;
    }
    let clock = a.other.iter().find(|m| m["type"] == "clock").unwrap();
    assert_eq!(clock["client_unix_ms"], 123.5);
    assert!(clock["server_unix_ms"].as_u64().unwrap() > 1_700_000_000_000);
    assert!(a.other.iter().any(|m| m["type"] == "error"));
}

/// A stopping coordinator closes its agent commands' input and waits for them: an agent then
/// removes what it loaded on its host, which one that is killed leaves behind (#2940). Both an
/// agent whose hello was taken and one that has said nothing yet.
#[tokio::test]
async fn a_stopping_coordinator_lets_its_agent_commands_exit() {
    let (_, handle) = coordinator(allow_all()).await;
    let dir = tempfile::tempdir().unwrap();
    let hello = serde_json::to_string(&bare_hello("local")).unwrap();
    let mut commands = agents::Commands::default();
    let agents = [("quiet", ""), ("joined", hello.as_str())];
    for (name, says) in agents {
        // It ends only at the end of its input, and says so.
        let script = r#"echo "$1"; : > "$2.up"; cat > /dev/null; : > "$2.cleaned""#;
        let path = dir.path().join(name).display().to_string();
        let argv = ["sh", "-c", script, "agent", says, &path];
        commands.start(argv.map(String::from).to_vec(), handle.clone());
    }
    let mut snapshot = handle.snapshot.clone();
    let ready = async {
        while agents
            .iter()
            .any(|(name, _)| !dir.path().join(format!("{name}.up")).exists())
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        snapshot
            .wait_for(|s| s.text().contains(r#""local""#))
            .await
            .unwrap();
    };
    tokio::time::timeout(Duration::from_secs(120), ready)
        .await
        .expect("both agents run and the second one's host is in the state");
    tokio::time::timeout(Duration::from_secs(120), commands.stop())
        .await
        .expect("the agents exited");
    for (name, _) in agents {
        let cleaned = dir.path().join(format!("{name}.cleaned"));
        assert!(cleaned.exists(), "the {name} agent was killed");
    }
}

/// The agent drops a connection that delivers nothing for 15 s and pings it every 5 s, so
/// the coordinator's agent socket must answer a ping while it has nothing else to send.
#[tokio::test]
async fn the_agent_socket_answers_pings() {
    let c = coordinator_with(Opts::default()).await;
    let url = c.url.replace("/live", "/agent");
    let (mut ws, _) = fcvm::tls_provider::ws_connect(url).await.unwrap();
    let hello = AgentMsg::Hello {
        host: "gpu-a".into(),
        arch: "x86_64".into(),
        gpus: vec![],
        capacity: 0,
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
    };
    ws.send(Message::Text(serde_json::to_string(&hello).unwrap().into()))
        .await
        .unwrap();
    ws.send(Message::Ping(b"are you there".to_vec().into()))
        .await
        .unwrap();
    let pong = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Pong(p))) => return p,
                Some(Ok(_)) => continue,
                other => panic!("the agent socket ended: {other:?}"),
            }
        }
    })
    .await
    .expect("a pong within 5 s");
    assert_eq!(&pong[..], b"are you there");
}

/// The coordinator's side of an agent connection, with the test playing the agent.
struct FakeAgent {
    to_coord: tokio::sync::mpsc::UnboundedSender<AgentMsg>,
    from_coord: LineReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    conn: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl FakeAgent {
    fn connect(handle: &Handle, host: &str, gpus: usize) -> FakeAgent {
        FakeAgent::connect_hello(
            handle,
            AgentMsg::Hello {
                host: host.into(),
                arch: "x86_64".into(),
                gpus: (0..gpus)
                    .map(|i| Gpu {
                        sbdf: format!("0000:{:02x}:00.0", i + 1),
                        name: "Tesla T4".into(),
                    })
                    .collect(),
                capacity: gpus,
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
        )
    }

    /// Connect and send `hello` as the first message.
    fn connect_hello(handle: &Handle, hello: AgentMsg) -> FakeAgent {
        let (coord_side, agent_side) = tokio::io::duplex(1 << 20);
        let (ci, co) = tokio::io::split(coord_side);
        let (ai, ao) = tokio::io::split(agent_side);
        let h = handle.clone();
        let conn = tokio::spawn(async move { agents::serve_connection(ci, co, &h).await });
        let (to_coord, _w) = spawn_writer::<AgentMsg, _>(ao, "coordinator");
        to_coord.send(hello).unwrap();
        FakeAgent {
            to_coord,
            from_coord: LineReader::new(ai, "coordinator"),
            conn,
        }
    }

    async fn next(&mut self) -> CoordMsg {
        tokio::time::timeout(Duration::from_secs(10), self.from_coord.next::<CoordMsg>())
            .await
            .expect("coordinator message within 10 s")
            .unwrap()
            .expect("connection open")
    }

    async fn assign(&mut self) -> Vec<fleet_core::protocol::AssignSlot> {
        loop {
            if let CoordMsg::Assign { slots, .. } = self.next().await {
                return slots;
            }
        }
    }

    fn report(&self, id: &str, phase: &str, generation: u64) {
        self.to_coord
            .send(AgentMsg::Slot(SlotReport {
                id: id.into(),
                phase: phase.into(),
                generation,
                vm: Some(format!("fleet-{id}")),
                frame_url: Some(format!("ws://gpu-host.example:2000{}/frames", &id[5..])),
                timings: [("gpu_ms".to_string(), 3000u64)].into_iter().collect(),
                error: None,
                retry_in_ms: None,
                ipv6: None,
                ipv4: None,
                v4_port: None,
                place: None,
                desktop_at: None,
                first_chunk_at: None,
            }))
            .unwrap();
    }
}

#[tokio::test]
async fn browser_intents_reach_the_agent_as_assignments() {
    let (url, handle) = coordinator(allow_all()).await;
    let mut agent = FakeAgent::connect(&handle, "gpu-a", 2);
    // Scene first, then the assignment.
    assert!(matches!(agent.next().await, CoordMsg::Scene(_)));
    let slots = agent.assign().await;
    assert_eq!(slots.len(), 2);
    assert_eq!(slots[0].id, "slot-1");
    assert_eq!(slots[0].generation, 1);
    assert!(slots[0].rect.is_some());
    agent.report("slot-1", "running", 1);
    agent.report("slot-2", "running", 1);

    let mut v = Viewer::connect(&url).await;
    v.intent("r", "relaunch", json!({"tile": "fcvm:1"})).await;
    let r = v.receipt("r").await;
    assert_eq!(r["outcome"], "committed", "{r}");
    let slots = agent.assign().await;
    assert_eq!(slots[0].generation, 2);
    assert_eq!(slots[1].generation, 1);
    agent.report("slot-1", "running", 2);
    let s = loop {
        let s = v.at_least(r["version"].as_u64().unwrap()).await;
        if s["tiles"][0]["last_relaunch"]["first_frame_at"].is_u64() {
            break s;
        }
        v.recv().await;
    };
    assert_eq!(s["tiles"][0]["phase"], "running");
    assert_eq!(s["tiles"][0]["last_relaunch"]["phases"]["gpu_ms"], 3000);
    assert_eq!(
        s["tiles"][0]["frame_url"],
        "ws://gpu-host.example:20001/frames"
    );

    // restart_now races every tile; a light sends a new scene.
    v.intent("rn", "restart_now", json!({})).await;
    assert_eq!(v.receipt("rn").await["outcome"], "committed");
    let slots = agent.assign().await;
    assert_eq!((slots[0].generation, slots[1].generation), (3, 2));
    v.intent("l", "light", light(5.0)).await;
    v.receipt("l").await;
    loop {
        if let CoordMsg::Scene(s) = agent.next().await {
            if !s.lights.is_empty() {
                break;
            }
        }
    }

    // A second connection naming the same host (an agent that dialed again while the old
    // connection is still held) replaces the first: the host keeps its slots at their
    // generations, so no VM is relaunched.
    let mut again = FakeAgent::connect(&handle, "gpu-a", 2);
    let slots = again.assign().await;
    assert_eq!((slots[0].generation, slots[1].generation), (3, 2));
    // The old connection closing afterwards takes nothing away.
    drop(agent.to_coord);
    agent.conn.await.unwrap().unwrap();
    v.intent("l2", "light", light(6.0)).await;
    let r = v.receipt("l2").await;
    let s = v.at_least(r["version"].as_u64().unwrap()).await;
    assert_eq!(
        s["fleet"]["n"], 2,
        "the replaced connection's close left the host"
    );

    // The agent going away takes its slots out of the tiling.
    drop(again.to_coord);
    again.conn.await.unwrap().unwrap();
    loop {
        let (_, s) = v.latest();
        if s["fleet"]["n"] == 0 {
            assert_eq!(s["tiles"], json!([]));
            break;
        }
        v.recv().await;
    }
}

/// With published names, a claim's frame URLs are its launch's published names, like a
/// tile's: the agent's own URL names a host that has no record.
#[tokio::test]
async fn a_claims_frame_urls_are_its_launchs_published_names() {
    let (names, zone) = subzone_names();
    let c = coordinator_with(Opts {
        dns: Some(names),
        ..Opts::default()
    })
    .await;
    let mut agent = FakeAgent::connect(&c.handle, "gpu-a", 1);
    agent.assign().await;
    let report = |generation: u64, v6: &str| {
        AgentMsg::Slot(SlotReport {
            id: "slot-1".into(),
            phase: "running".into(),
            generation,
            frame_url: Some("wss://slot-1.fcvm.example/frames".into()),
            ipv6: Some(v6.into()),
            ipv4: Some("192.0.2.10".into()),
            v4_port: Some(20200),
            ..Default::default()
        })
    };
    agent.to_coord.send(report(1, "2001:db8::1")).unwrap();
    let mut a = Viewer::connect_from(&c.url, Some("198.51.100.1")).await;
    a.until(|s| !s["tiles"][0]["frame_url"].is_null()).await;
    a.intent("c1", "claim_gpu", claim_args()).await;
    assert_eq!(a.receipt("c1").await["outcome"], "committed");
    agent.assign().await;
    agent.to_coord.send(report(2, "2001:db8::1")).unwrap();
    let claim = a
        .message_where("claim", |m| {
            m["claim"]["phase"] == "running" && !m["claim"]["frame_url"].is_null()
        })
        .await["claim"]
        .clone();
    let url = claim["frame_url"].as_str().unwrap();
    let host = url
        .strip_prefix("wss://")
        .and_then(|u| u.strip_suffix("/frames"))
        .unwrap();
    assert!(
        host.starts_with("slot-1-") && host.ends_with(".tiles.fcvm.example"),
        "{claim}"
    );
    assert!(
        zone.borrow().aaaa.contains_key(host),
        "the claim's URL names no record: {claim}"
    );
    assert_eq!(
        claim["frame_url_v4"],
        format!(
            "wss://{}-v4.tiles.fcvm.example:20200/frames",
            host.strip_suffix(".tiles.fcvm.example").unwrap()
        )
    );
}

/// A Minecraft host's hello: no GPU, `n` servers.
fn minecraft_hello(host: &str, n: u32) -> AgentMsg {
    AgentMsg::Hello {
        host: host.into(),
        arch: "aarch64".into(),
        gpus: vec![],
        capacity: 0,
        store_ready_at: None,
        boot: Default::default(),
        phones: vec![],
        phone_actions: vec![],
        potato_players: 0,
        potato_cpus: 0,
        potato_confined: false,
        windows: 0,
        windows_actions: Vec::new(),
        minecraft: n,
        minecraft_server: Some("Pumpkin 3ea7d281 (Java Edition 26.3)".into()),
        renders: None,
        starts_only: false,
    }
}

/// A server's `running` report, its bots' first chunk 100 ms before it is sent.
fn minecraft_running(id: &str, generation: u64, timings: &[(&str, u64)]) -> AgentMsg {
    let n: u32 = id.strip_prefix("mc-").unwrap().parse().unwrap();
    AgentMsg::Slot(SlotReport {
        id: id.into(),
        phase: "running".into(),
        generation,
        vm: Some(format!("fleet-{id}")),
        frame_url: Some(format!("ws://mc-host.example:{}/view", 25600 + n)),
        timings: timings.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
        first_chunk_at: Some(now_ms() - 100),
        ..Default::default()
    })
}

/// The Minecraft assignments, by slot.
fn minecraft_assigned(
    slots: &[fleet_core::protocol::AssignSlot],
) -> BTreeMap<String, (u64, fleet_core::protocol::AssignMinecraft)> {
    slots
        .iter()
        .filter_map(|s| Some((s.id.clone(), (s.generation, s.minecraft.clone()?))))
        .collect()
}

/// Minecraft mode through the coordinator: an agent whose hello runs two servers gets them in
/// its assignment and the page gets them in `state.minecraft`; a borrow names its viewer as
/// the server's driver, a fork asks the next server on the host to copy a running one and is
/// the last fork once the copy runs, and giving the server back resets it.
#[tokio::test]
async fn a_minecraft_hosts_servers_reach_the_snapshot_and_its_assignment() {
    let (url, handle) = coordinator(allow_all()).await;
    let mut agent = FakeAgent::connect_hello(&handle, minecraft_hello("mc-host", 2));
    let mc = minecraft_assigned(&agent.assign().await);
    assert_eq!(mc.keys().collect::<Vec<_>>(), ["mc-1", "mc-2"]);
    assert_eq!((mc["mc-1"].1.index, mc["mc-2"].1.index), (0, 1));
    assert_eq!(mc["mc-1"].1.driver, None);
    assert_eq!(mc["mc-1"].1.fork, None);
    let up = [
        ("restore_ms", 410),
        ("first_chunk_ms", 1900),
        ("total_ms", 1900),
    ];
    agent
        .to_coord
        .send(minecraft_running("mc-1", 1, &up))
        .unwrap();
    agent
        .to_coord
        .send(minecraft_running("mc-2", 1, &up))
        .unwrap();

    let mut v = Viewer::connect_from(&url, Some("198.51.100.1")).await;
    let me = v.message("hello").await["viewer"]
        .as_str()
        .unwrap()
        .to_string();
    let s = v
        .until(|s| s["minecraft"]["tiles"][1]["phase"] == "running")
        .await;
    let m = &s["minecraft"];
    assert_eq!(m["server"], "Pumpkin 3ea7d281 (Java Edition 26.3)");
    assert_eq!(m["image_aspect"], 2.0);
    assert_eq!(m["claim_secs"], 120);
    assert_eq!(m["borrow"]["cap"], 1);
    assert_eq!(m["tiles"][0]["id"], "mc:1");
    assert_eq!(m["tiles"][0]["slot"], "mc-1");
    assert_eq!(
        m["tiles"][0]["frame_url"],
        "ws://mc-host.example:25601/view"
    );
    assert_eq!(
        m["tiles"][0]["join"],
        Value::Null,
        "a ws:// URL names nothing to join"
    );
    assert_eq!(m["tiles"][0]["forked_from"], Value::Null);
    assert_eq!(
        m["tiles"][0]["last_relaunch"]["phases"]["first_chunk_ms"],
        1900
    );
    assert!(
        m["tiles"][0]["last_relaunch"]["first_frame_at"].is_u64(),
        "{m}"
    );
    assert_eq!(s["tiles"], json!([]), "a server is never a wall tile");

    v.intent("c", "claim_minecraft", json!({"slot": "mc-1"}))
        .await;
    assert_eq!(v.receipt("c").await["outcome"], "committed");
    let mc = loop {
        let mc = minecraft_assigned(&agent.assign().await);
        if mc["mc-1"].1.driver.is_some() {
            break mc;
        }
    };
    assert_eq!(mc["mc-1"].1.driver.as_deref(), Some(me.as_str()));
    assert!(mc["mc-1"].1.driver_until.is_some());
    assert_eq!(mc["mc-1"].0, 1, "a borrow keeps the server's launch");

    // The only other server on the host is lent, so a fork from mc-2 has nowhere to go; a
    // fork from the lent mc-1 copies it into mc-2.
    v.intent("f1", "minecraft_fork", json!({"slot": "mc-2"}))
        .await;
    assert_eq!(
        v.receipt("f1").await["reason"],
        "no server on mc-2's host can take a copy"
    );
    v.intent("f2", "minecraft_fork", json!({"slot": "mc-1"}))
        .await;
    assert_eq!(v.receipt("f2").await["outcome"], "committed");
    let mc = loop {
        let mc = minecraft_assigned(&agent.assign().await);
        if mc["mc-2"].1.fork.is_some() {
            break mc;
        }
    };
    assert_eq!(mc["mc-2"].0, 2);
    let fork = mc["mc-2"].1.fork.clone().unwrap();
    assert_eq!((fork.slot.as_str(), fork.index), ("mc-1", 0));
    assert_eq!(mc["mc-1"].0, 1, "the source keeps running");
    agent
        .to_coord
        .send(minecraft_running(
            "mc-2",
            2,
            &[
                ("snapshot_ms", 640),
                ("restore_ms", 1100),
                ("first_chunk_ms", 2300),
                ("total_ms", 2800),
            ],
        ))
        .unwrap();
    let s = v.until(|s| !s["minecraft"]["last_fork"].is_null()).await;
    let f = &s["minecraft"]["last_fork"];
    assert_eq!((&f["from"], &f["to"]), (&json!("mc-1"), &json!("mc-2")));
    assert_eq!(f["by"], format!("viewer:{me}"));
    assert_eq!(
        (&f["snapshot_ms"], &f["restore_ms"], &f["total_ms"]),
        (&json!(640), &json!(1100), &json!(2800))
    );
    assert_eq!(s["minecraft"]["tiles"][1]["forked_from"], "mc-1");
    assert_eq!(
        s["minecraft"]["tiles"][1]["last_relaunch"]["by"],
        "fork:mc-1"
    );
    let mc = loop {
        let mc = minecraft_assigned(&agent.assign().await);
        if mc["mc-2"].1.fork.is_none() {
            break mc;
        }
    };
    assert_eq!(mc["mc-2"].0, 2, "the copy that runs is not asked for again");

    v.intent("x", "release_minecraft", json!({})).await;
    assert_eq!(v.receipt("x").await["outcome"], "committed");
    let mc = loop {
        let mc = minecraft_assigned(&agent.assign().await);
        if mc["mc-1"].1.driver.is_none() {
            break mc;
        }
    };
    assert_eq!(mc["mc-1"].0, 2, "a server given back is reset");
}

// A host's machine report (PROTOCOL.md, "Machine reports") reaches a visible page at once,
// under a key that does not name the host, and the host leaves the page when its agent goes.
/// The next `machines` message `f` accepts. A page goes on receiving other messages, so the
/// wait has its own guard.
async fn machines(page: &mut Viewer, f: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(Duration::from_secs(120), page.message_where("machines", f))
        .await
        .expect("a machines message within 120 s")
}

/// A hidden page is sent no machines message; shown again, it is sent what there is then, not
/// left with the hosts it last heard of.
#[tokio::test]
async fn a_page_hidden_while_a_host_goes_is_told_when_it_is_shown() {
    let (url, handle) = coordinator(allow_all()).await;
    let agent = FakeAgent::connect_hello(&handle, bare_hello("host-a"));
    let mut hidden = Viewer::connect(&url).await;
    let mut shown = Viewer::connect(&url).await;
    agent
        .to_coord
        .send(AgentMsg::Health(fleet_core::protocol::HealthReport {
            id: fleet_core::machine::REPORT_ID.into(),
            fps: 0.0,
            gpu: Value::Null,
            budget_fit: None,
            t: None,
            render_ms_max: None,
            budget_every_pixel: None,
            boot_id: None,
            minecraft: None,
            machine: Some(fleet_core::machine::MachineReport {
                cpus: Some(64),
                ..Default::default()
            }),
            vm_stats: None,
        }))
        .unwrap();
    let there = |m: &Value| m["hosts"] != json!([]);
    machines(&mut hidden, there).await;
    machines(&mut shown, there).await;
    hidden
        .send(json!({"type": "visibility", "visible": false}))
        .await;
    hidden
        .intent("after-hide", "no_such_intent", json!({}))
        .await;
    hidden.receipt("after-hide").await;
    drop(agent);
    machines(&mut shown, |m| m["hosts"] == json!([])).await;
    // Two round trips, in which the hidden page's writer takes the change it does not send.
    for id in ["first", "second"] {
        hidden.intent(id, "no_such_intent", json!({})).await;
        hidden.receipt(id).await;
    }
    hidden
        .send(json!({"type": "visibility", "visible": true}))
        .await;
    machines(&mut hidden, |m| m["hosts"] == json!([])).await;
}

#[tokio::test]
async fn a_machine_report_reaches_a_page_and_leaves_with_its_agent() {
    let (url, handle) = coordinator(allow_all()).await;
    let agent = FakeAgent::connect_hello(&handle, bare_hello("secret-host"));
    let report = AgentMsg::Health(fleet_core::protocol::HealthReport {
        id: fleet_core::machine::REPORT_ID.into(),
        fps: 0.0,
        gpu: Value::Null,
        budget_fit: None,
        t: None,
        render_ms_max: None,
        budget_every_pixel: None,
        boot_id: None,
        minecraft: None,
        machine: Some(fleet_core::machine::MachineReport {
            cpus: Some(64),
            kernel: Some("secret-host".into()),
            cpu_pct: Some(12.5),
            ..Default::default()
        }),
        vm_stats: None,
    });
    let mut page = Viewer::connect(&url).await;
    agent.to_coord.send(report).unwrap();
    let got = machines(&mut page, |_| true).await;
    assert_eq!(
        got["hosts"][0]["key"],
        fleet_core::minecraft::host_key("secret-host")
    );
    assert_eq!(got["hosts"][0]["cpus"], 64);
    assert_eq!(got["hosts"][0]["reading"]["cpu_pct"], 12.5);
    assert!(!got.to_string().contains("secret-host"), "{got}");
    // A page that opens later is sent what there is, without waiting for the next report.
    let mut late = Viewer::connect(&url).await;
    assert_eq!(machines(&mut late, |_| true).await["hosts"][0]["cpus"], 64);
    drop(agent);
    machines(&mut page, |m| m["hosts"] == json!([])).await;
}

/// With published names, a server's frame URL is its launch's view socket under the subzone,
/// and players join that name.
/// A host's status rows reach only the pages that asked for them (`visibility` with
/// `minecraft`), each host's latest and under a key that is not the host's name, and they move
/// no version: they are not part of the state.
#[tokio::test]
async fn minecraft_status_rows_reach_the_pages_that_asked_and_move_no_version() {
    let (url, handle) = coordinator(allow_all()).await;
    let mut agent = FakeAgent::connect_hello(&handle, minecraft_hello("mc-host", 2));
    agent.assign().await;
    let rows = |t: u64| {
        AgentMsg::Health(fleet_core::protocol::HealthReport {
            id: fleet_core::minecraft::STATUS_ID.into(),
            fps: 0.0,
            gpu: Value::Null,
            budget_fit: None,
            t: None,
            render_ms_max: None,
            budget_every_pixel: None,
            boot_id: None,
            minecraft: Some(fleet_core::minecraft::MinecraftStatus {
                t,
                rows: fleet_core::minecraft::base64(&[
                    3, 200, 3, 0, 9, 0, 156, 1, 1, 255, 255, 0, 255, 255, 255, 255,
                ]),
                cpus: Some(192),
                busy: Some(1.5),
                mem_total_mib: Some(385_024),
                mem_used_mib: Some(20_480),
            }),
            machine: None,
            vm_stats: None,
        })
    };
    let mut asked = Viewer::connect(&url).await;
    let mut other = Viewer::connect(&url).await;
    asked
        .send(json!({"type": "visibility", "visible": true, "minecraft": true}))
        .await;
    other
        .send(json!({"type": "visibility", "visible": true}))
        .await;
    // both pages' visibility is applied before the rows come: an intent after it has its receipt
    for v in [&mut asked, &mut other] {
        v.intent("after-visibility", "no_such_intent", json!({}))
            .await;
        v.receipt("after-visibility").await;
    }
    // A receipt comes before the snapshot that holds its intent is published: wait for the one
    // with both pages' arrival and the refused intent, after which nothing sent so far is still
    // to come. (Read at once, the version was still to move by three when the whole binary ran.)
    let settled = |text: &str| {
        let v: Value = serde_json::from_str(text).unwrap();
        v["state"]["viewers"]["count"] == 2
            && v["state"]["actions"]
                .as_array()
                .is_some_and(|a| a.iter().any(|x| x["id"] == "after-visibility"))
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        while !settled(handle.snapshot.borrow().text()) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the snapshot with both pages' arrival and the intent within 10 s");
    let before = handle.snapshot.borrow().version;
    agent.to_coord.send(rows(1000)).unwrap();
    let got = asked.message("minecraft_status").await;
    assert_eq!(got["host"], fleet_core::minecraft::host_key("mc-host"));
    assert!(!got.to_string().contains("mc-host"), "{got}");
    assert_eq!(got["t"], 1000);
    assert_eq!(got["rows"], "A8gDAAkAnAEB//8A/////w==");
    // stamped with the coordinator's clock when it came, for the rows' age
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let at = got["received_at"].as_u64().unwrap();
    assert!(at <= now && now - at < 10_000, "{at} {now}");
    assert_eq!((&got["cpus"], &got["busy"]), (&json!(192), &json!(1.5)));
    assert_eq!(
        (&got["mem_total_mib"], &got["mem_used_mib"]),
        (&json!(385_024), &json!(20_480))
    );
    // the page that did not ask was sent none, though its socket is live
    other
        .send(json!({"type": "ping", "client_unix_ms": 2.0}))
        .await;
    other
        .message_where("clock", |m| m["client_unix_ms"] == 2.0)
        .await;
    assert!(
        other.other.iter().all(|m| m["type"] != "minecraft_status"),
        "{:?}",
        other.other
    );
    // and nothing in the state moved
    assert_eq!(handle.snapshot.borrow().version, before);
    // A later report replaces it. It comes at once, inside the gap the coordinator keeps between
    // a host's reports, so it is kept and reaches the page when the gap ends: the test waits
    // for the message, not for a time.
    agent.to_coord.send(rows(2000)).unwrap();
    asked
        .message_where("minecraft_status", |m| m["t"] == 2000)
        .await;
    // a page that asks later gets the host's latest at the next report, not every one before it
    other
        .send(json!({"type": "visibility", "visible": true, "minecraft": true}))
        .await;
    other
        .send(json!({"type": "ping", "client_unix_ms": 3.0}))
        .await;
    other
        .message_where("clock", |m| m["client_unix_ms"] == 3.0)
        .await;
    agent.to_coord.send(rows(3000)).unwrap();
    let late = other.message("minecraft_status").await;
    assert_eq!(late["t"], 3000);
    assert_eq!(
        other
            .other
            .iter()
            .filter(|m| m["type"] == "minecraft_status")
            .count(),
        1
    );
}

#[tokio::test]
async fn a_minecraft_servers_published_name_is_its_view_socket_and_join_address() {
    let (names, zone) = subzone_names();
    let c = coordinator_with(Opts {
        dns: Some(names),
        ..Opts::default()
    })
    .await;
    let mut agent = FakeAgent::connect_hello(&c.handle, minecraft_hello("mc-host", 1));
    agent.assign().await;
    agent
        .to_coord
        .send(AgentMsg::Slot(SlotReport {
            id: "mc-1".into(),
            phase: "running".into(),
            generation: 1,
            frame_url: Some("ws://[2001:db8::21]:8080/view".into()),
            ipv6: Some("2001:db8::21".into()),
            ..Default::default()
        }))
        .unwrap();
    let mut v = Viewer::connect(&c.url).await;
    let s = v
        .until(|s| !s["minecraft"]["tiles"][0]["frame_url"].is_null())
        .await;
    let t = &s["minecraft"]["tiles"][0];
    let url = t["frame_url"].as_str().unwrap();
    let host = url
        .strip_prefix("wss://")
        .and_then(|u| u.strip_suffix("/view"))
        .unwrap();
    assert!(
        host.starts_with("mc-1-") && host.ends_with(".tiles.fcvm.example"),
        "{t}"
    );
    assert_eq!(t["join"], host);
    assert!(
        zone.borrow().aaaa.contains_key(host),
        "the join name has no record: {t}"
    );
}

/// With every GPU drawing the wall, `claim_gpu` borrows a running tile's GPU. Only the
/// claiming viewer learns its frame URL and session token; everyone sees the tile as
/// borrowed; the cap refuses a second claim; the viewer leaving returns the GPU.
#[tokio::test]
async fn a_claim_borrows_a_tile_and_only_its_viewer_gets_the_frames() {
    let (url, handle) = coordinator(allow_all()).await;
    let mut agent = FakeAgent::connect(&handle, "gpu-a", 2);
    agent.assign().await;
    agent.report("slot-1", "running", 1);
    agent.report("slot-2", "running", 1);
    let mut a = Viewer::connect_from(&url, Some("198.51.100.1")).await;
    let mut b = Viewer::connect_from(&url, Some("198.51.100.2")).await;
    b.until(|s| s["tiles"][1]["phase"] == "running").await;

    a.intent("c1", "claim_gpu", claim_args()).await;
    let r = a.receipt("c1").await;
    assert_eq!(r["outcome"], "committed", "{r}");
    let slots = loop {
        let slots = agent.assign().await;
        if slots[1].private_camera.is_some() {
            break slots;
        }
    };
    assert_eq!(slots[1].generation, 2);
    assert_eq!(
        slots[1].rect, None,
        "a borrowed tile leaves its host's band"
    );
    assert!(slots[0].private_camera.is_none());

    b.intent("c2", "claim_gpu", claim_args()).await;
    assert_eq!(
        b.receipt("c2").await["reason"],
        "1 of 1 wall tiles are already lent to visitors; try again when one returns"
    );
    a.intent("c3", "claim_gpu", claim_args()).await;
    assert_eq!(
        a.receipt("c3").await["reason"],
        "one GPU per client at a time"
    );

    let first = a.message("claim").await["claim"].clone();
    assert_eq!(first["phase"], "restoring", "{first}");
    assert_eq!(first["frame_url"], Value::Null);
    assert_eq!(first["tile"], "fcvm:2");
    agent.report("slot-2", "running", 2);
    let claim = a
        .message_where("claim", |m| m["claim"]["phase"] == "running")
        .await["claim"]
        .clone();
    assert_eq!(claim["id"], "claim-1");
    assert_eq!(claim["frame_url"], "ws://gpu-host.example:20002/frames");
    assert_eq!(claim["gpu"], "Tesla T4");
    assert_eq!(claim["phases"]["gpu_ms"], 3000);
    let token = claim["token"].as_str().unwrap().to_string();
    assert!(token.len() >= 16);
    assert!(
        claim["first_frame_at"].as_u64().unwrap() >= claim["clicked_at"].as_u64().unwrap(),
        "{claim}"
    );

    let s = b.until(|s| s["claims"][0]["first_frame_at"].is_u64()).await;
    assert_eq!(s["tiles"][1]["phase"], "borrowed");
    assert_eq!(s["tiles"][1]["frame_url"], Value::Null);
    assert_eq!(s["tiles"][1]["borrowed"]["session"], claim["id"]);
    assert_eq!(s["borrow"]["lent"], 1);
    assert_eq!(s["claims"][0]["borrowed"], "fcvm:2");
    let all_b = format!("{:?}{:?}{:?}", b.snapshots, b.other, b.receipts);
    assert!(
        !all_b.contains(&token),
        "another viewer saw the session token"
    );
    assert!(
        !b.other.iter().any(|m| m["type"] == "claim"),
        "another viewer got the claim message"
    );

    // Releasing ends the session for its viewer, and the GPU returns to the wall.
    a.intent("rel", "release_gpu", json!({"claim": "claim-1"}))
        .await;
    assert_eq!(a.receipt("rel").await["outcome"], "committed");
    let ended = a
        .message_where("claim", |m| m["claim"]["phase"] == "ended")
        .await["claim"]
        .clone();
    assert_eq!(ended["ended"], "released");
    let slots = loop {
        let slots = agent.assign().await;
        if slots[1].private_camera.is_none() {
            break slots;
        }
    };
    assert_eq!(slots[1].generation, 3);
    assert!(slots[1].rect.is_some());
    let s = b.until(|s| s["claims"] == json!([])).await;
    assert_eq!(s["tiles"][1]["last_relaunch"]["by"], "return:claim-1");
}

/// A fake aggregator: the given picture, as raw FCVF frames on the scene clock.
async fn fake_aggregate(epoch: u64, x0: u32, yuv: [u8; 3]) -> String {
    fake_region(epoch, x0, 4, yuv).await
}

/// [`fake_aggregate`] for a region `width` pixels wide of the 8.
async fn fake_region(epoch: u64, x0: u32, width: u16, yuv: [u8; 3]) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/frames", l.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = l.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                    return;
                };
                let h = json!({"codec": "raw", "width": width, "height": 2, "full_width": 8,
                    "full_height": 2, "x0": x0, "y0": 0, "fps": 30});
                if ws.send(Message::Text(h.to_string().into())).await.is_err() {
                    return;
                }
                let mut au = Vec::new();
                for v in yuv {
                    au.extend(std::iter::repeat_n(v, width as usize * 2));
                }
                for number in 0u32.. {
                    let t = (now_ms() - epoch) as f64 / 1000.0;
                    let f = Frame {
                        key: true,
                        width,
                        height: 2,
                        t,
                        number,
                        au: au.clone(),
                    };
                    if ws.send(Message::Binary(f.encode().into())).await.is_err() {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(33)).await;
                }
            });
        }
    });
    url
}

/// A header bound for tests of what is read, not of how long it may take.
const PATIENCE: Duration = Duration::from_secs(120);

/// The poster reads an aggregator that holds admission keys as a holder of a direct token,
/// sent as each stream's first message: the URL carries none, and without the token the
/// region is missing.
#[tokio::test]
async fn the_poster_sends_its_token_as_the_first_message() {
    use fcvm::fleet::coord::admission::{direct_token_valid, AdmitKey};
    let key = AdmitKey([6; 32]);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/frames", l.local_addr().unwrap());
    let k2 = key.clone();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = l.accept().await else {
                return;
            };
            let key = k2.clone();
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                    return;
                };
                let first = tokio::time::timeout(Duration::from_millis(500), ws.next()).await;
                let ok = match first {
                    Ok(Some(Ok(Message::Text(t)))) => fcvm::fleet::aggregate::admit_message(&t)
                        .is_some_and(|tok| {
                            direct_token_valid(std::slice::from_ref(&key), &tok, now_ms() / 1000)
                        }),
                    _ => false,
                };
                if !ok {
                    let _ = ws.close(None).await;
                    return;
                }
                let h = json!({"codec": "raw", "width": 4, "height": 2, "full_width": 4,
                    "full_height": 2, "x0": 0, "y0": 0, "fps": 30});
                if ws.send(Message::Text(h.to_string().into())).await.is_err() {
                    return;
                }
                let f = Frame {
                    key: true,
                    width: 4,
                    height: 2,
                    t: 1.0,
                    number: 30,
                    au: vec![80; 24],
                };
                let _ = ws.send(Message::Binary(f.encode().into())).await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            });
        }
    });
    let token = key.direct_token("poster", now_ms() / 1000 + 600);
    assert!(
        poster::compose(
            std::slice::from_ref(&url),
            Some(&token),
            &Raw,
            1.0,
            PATIENCE
        )
        .await
        .is_ok(),
        "the poster with its token"
    );
    assert!(
        poster::compose(std::slice::from_ref(&url), None, &Raw, 1.0, PATIENCE)
            .await
            .is_err(),
        "a poster without a token got a frame"
    );
    // The plan carries the token beside the URLs, not in them.
    let config = Config {
        max_tiles: 1,
        fcvm_tiles: 1,
        ..Config::default()
    };
    let (handle, _actor) = start_with_keys(State::new(config, now_ms()), &key.hex());
    let mut agent = FakeAgent::connect(&handle, "gpu-a", 1);
    agent.assign().await;
    agent
        .to_coord
        .send(AgentMsg::Aggregate {
            frame_url: "ws://gpu-host.example:20200/frames".into(),
            ipv6: None,
            ipv4: None,
            v4_port: None,
        })
        .unwrap();
    agent.report("slot-1", "running", 1);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let plan = loop {
        if let Some(p) = handle.poster_plan().await.filter(|p| !p.sources.is_empty()) {
            break p;
        }
        assert!(std::time::Instant::now() < deadline, "no plan");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(
        plan.sources.iter().all(|u| !u.contains("admit")),
        "{:?}",
        plan.sources
    );
    assert!(direct_token_valid(
        std::slice::from_ref(&key),
        plan.admit.as_deref().expect("a token"),
        now_ms() / 1000
    ));
}

/// The answer says when the coordinator had the request, between `asked` and now, and how long
/// it took over it: the page's Worker tells the way here from the coordinator with these.
fn assert_says_when(headers: &reqwest::header::HeaderMap, asked: u64) {
    let at: u64 = headers
        .get(live::RECEIVED_AT_HEADER)
        .expect("the answer says when the request arrived")
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((asked..=now_ms()).contains(&at), "arrived at {at}");
    let timing = headers["server-timing"].to_str().unwrap();
    assert!(timing.starts_with("coord;dur="), "{timing}");
}

/// At a camera hold the coordinator takes the whole image from every aggregator (a host's
/// band and the EC2 half), places each region and serves it at `/poster.jpg`, briefly
/// cacheable. Before the first hold has converged there is no poster.
#[tokio::test]
async fn the_poster_is_the_whole_image_at_a_hold() {
    let epoch = now_ms();
    let red = [63, 102, 240];
    let blue = [32, 240, 118];
    let host_agg = fake_aggregate(epoch, 0, red).await;
    let ec2_agg = fake_aggregate(epoch, 4, blue).await;
    // One EC2 tile, so the EC2 side has its half of the image and its aggregator a region,
    // and one fcvm place, so the layout has no dark place.
    let config = Config {
        fcvm_tiles: 1,
        ec2_max: 1,
        ..Config::default()
    };
    let ec2: Arc<dyn ec2::Ec2Driver> = Arc::new(ec2::FakeEc2::new(
        Duration::from_millis(10),
        Duration::from_millis(10),
    ));
    let (handle, _actor) = start(
        State::new(config, epoch),
        None,
        Some(ec2),
        Some(ec2_agg),
        None,
        None,
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let poster = Arc::new(poster::Poster::default());
    tokio::spawn(poster::run(
        handle.clone(),
        poster.clone(),
        Arc::new(Raw),
        poster::StillEncoder::Ppm,
        None,
    ));
    let cfg = live::LiveConfig {
        checker: allow_all(),
        allowed_origins: vec![],
        verifier: Arc::new(turnstile::Off),
        trust_cf_connecting_ip: false,
        access_viewer_address: false,
        proof: Arc::new(turnstile::NoProof),
        turnstile_site_key: None,
        poster,
        gate: Arc::new(admission::Gate::open()),
        sockets: live::SocketCaps::default(),
        access: None,
        agent_identity: None,
        commit: None,
    };
    let h = handle.clone();
    tokio::spawn(async move { live::serve(listener, h, cfg).await.unwrap() });
    let agent = FakeAgent::connect(&handle, "gpu-a", 1);
    agent
        .to_coord
        .send(AgentMsg::Aggregate {
            frame_url: host_agg,
            ipv6: None,
            ipv4: None,
            v4_port: None,
        })
        .unwrap();
    agent.report("slot-1", "running", 1);

    let http = fcvm::tls_provider::client_builder()
        .build()
        .expect("http client");
    let asked = now_ms();
    let r = http.get(format!("{base}/poster.jpg")).send().await.unwrap();
    assert_eq!(r.status(), 404, "no poster before the first hold converged");
    assert_eq!(r.headers()["cache-control"], "no-store");
    assert_says_when(r.headers(), asked);
    let asked = now_ms();
    let live = format!("ws{}/live", base.strip_prefix("http").unwrap());
    let (_socket, upgrade) = fcvm::tls_provider::ws_connect(live).await.unwrap();
    assert_eq!(upgrade.status(), 101);
    assert_says_when(upgrade.headers(), asked);
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let r = loop {
        let asked = now_ms();
        let r = http.get(format!("{base}/poster.jpg")).send().await.unwrap();
        if r.status() == 200 {
            assert_says_when(r.headers(), asked);
            break r;
        }
        assert!(std::time::Instant::now() < deadline, "no poster after 15 s");
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let taken_t = (now_ms() - epoch) as f64 / 1000.0;
    assert!(
        taken_t >= poster::CONVERGE_SECS,
        "the poster was taken before the hold converged (t={taken_t})"
    );
    assert_eq!(r.headers()["cache-control"], "public, max-age=10");
    assert_eq!(
        r.headers()["access-control-allow-origin"],
        "*",
        "the page reads the poster from its own origin"
    );
    assert_eq!(r.headers()["content-type"], "image/x-portable-pixmap");
    let body = r.bytes().await.unwrap();
    let header = b"P6\n8 2\n255\n";
    assert!(
        body.starts_with(header),
        "{:?}",
        &body[..12.min(body.len())]
    );
    let px = |x: usize, y: usize| {
        let i = header.len() + (y * 8 + x) * 3;
        [body[i], body[i + 1], body[i + 2]]
    };
    let near = |got: [u8; 3], want: [u8; 3]| got.iter().zip(want).all(|(g, w)| g.abs_diff(w) <= 3);
    for y in 0..2 {
        assert!(near(px(0, y), [255, 0, 0]), "left {:?}", px(0, y));
        assert!(near(px(3, y), [255, 0, 0]), "left {:?}", px(3, y));
        assert!(near(px(4, y), [0, 0, 255]), "right {:?}", px(4, y));
        assert!(near(px(7, y), [0, 0, 255]), "right {:?}", px(7, y));
    }
    drop(agent);
}

/// A tile's renderer, read directly: a raw stream whose header places the tile at `x0` in
/// an 8 x 2 whole image. Records each request's path and query, and sends frames only while
/// `sending` is set (the header at once).
async fn fake_renderer(
    epoch: u64,
    x0: u32,
    yuv: [u8; 3],
    asked: Arc<std::sync::Mutex<Vec<String>>>,
    sending: Arc<std::sync::atomic::AtomicBool>,
) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/frames", l.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = l.accept().await else {
                return;
            };
            let asked = asked.clone();
            let sending = sending.clone();
            tokio::spawn(async move {
                let record = |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                              resp| {
                    asked.lock().unwrap().push(req.uri().to_string());
                    Ok(resp)
                };
                let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(tcp, record).await else {
                    return;
                };
                let h = json!({"codec": "raw", "width": 4, "height": 2, "full_width": 8,
                    "full_height": 2, "x0": x0, "y0": 0, "fps": 30});
                if ws.send(Message::Text(h.to_string().into())).await.is_err() {
                    return;
                }
                let mut au = Vec::new();
                for v in yuv {
                    au.extend(std::iter::repeat_n(v, 8));
                }
                for number in 0u32.. {
                    tokio::time::sleep(Duration::from_millis(33)).await;
                    if !sending.load(std::sync::atomic::Ordering::SeqCst) {
                        continue;
                    }
                    let t = (now_ms() - epoch) as f64 / 1000.0;
                    let f = Frame {
                        key: true,
                        width: 4,
                        height: 2,
                        t,
                        number,
                        au: au.clone(),
                    };
                    if ws.send(Message::Binary(f.encode().into())).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    url
}

/// Without region aggregators (the deployed fleets run direct streams only: no host
/// aggregator and no EC2 aggregator) the poster reads every placed tile's renderer and
/// places each at its spot. Before this it had no source at all, skipped every stop without
/// a word, and `/poster.jpg` answered "no poster yet" for as long as the fleet ran (#2449).
#[tokio::test]
async fn the_poster_reads_the_tiles_when_no_aggregator_runs() {
    let epoch = now_ms();
    let red = [63, 102, 240];
    let blue = [32, 240, 118];
    let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let on = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let left = fake_renderer(epoch, 0, red, asked.clone(), on.clone()).await;
    let right = fake_renderer(epoch, 4, blue, asked.clone(), on).await;
    let config = Config {
        max_tiles: 2,
        fcvm_tiles: 2,
        ..Config::default()
    };
    let (handle, _actor) = start(State::new(config, epoch), None, None, None, None, None);
    let poster = Arc::new(poster::Poster::default());
    tokio::spawn(poster::run(
        handle.clone(),
        poster.clone(),
        Arc::new(Raw),
        poster::StillEncoder::Ppm,
        None,
    ));
    let mut agent = FakeAgent::connect(&handle, "gpu-a", 2);
    agent.assign().await;
    // No AgentMsg::Aggregate: this host runs no aggregator.
    for (id, url) in [("slot-1", &left), ("slot-2", &right)] {
        agent
            .to_coord
            .send(AgentMsg::Slot(SlotReport {
                id: id.into(),
                phase: "running".into(),
                generation: 1,
                vm: Some(format!("fleet-{id}")),
                frame_url: Some(url.clone()),
                timings: BTreeMap::new(),
                error: None,
                retry_in_ms: None,
                ipv6: None,
                ipv4: None,
                v4_port: None,
                place: None,
                desktop_at: None,
                first_chunk_at: None,
            }))
            .unwrap();
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let still = loop {
        if let Some(s) = poster.latest() {
            break s;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no poster after 20 s with every tile running and no aggregator"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let header = b"P6\n8 2\n255\n";
    let body = &still.bytes;
    assert!(
        body.starts_with(header),
        "{:?}",
        &body[..12.min(body.len())]
    );
    let px = |x: usize, y: usize| {
        let i = header.len() + (y * 8 + x) * 3;
        [body[i], body[i + 1], body[i + 2]]
    };
    let near = |got: [u8; 3], want: [u8; 3]| got.iter().zip(want).all(|(g, w)| g.abs_diff(w) <= 3);
    let (l, r) = (px(0, 0), px(7, 1));
    let colors = [l, r];
    assert!(
        colors.iter().any(|c| near(*c, [255, 0, 0]))
            && colors.iter().any(|c| near(*c, [0, 0, 255])),
        "both tiles are in the poster: left {l:?}, right {r:?}"
    );
    // Each tile is asked for its height in the poster's image and the standard stream.
    let asked = asked.lock().unwrap().clone();
    assert!(!asked.is_empty());
    for q in &asked {
        assert!(q.contains("h=") && q.contains("q=std"), "{q}");
    }
    drop(agent);
}

/// A tile lent to a visitor during a capture draws that visitor's private camera, which
/// must not reach the public poster: the capture is thrown away. Later stops get none while
/// the tile is lent (it would be black), and the first stop after it is back does. The
/// renderers hold their frames until the claim has committed, so the claim
/// lands between the poster's subscription and its frame.
#[tokio::test]
async fn a_tile_lent_during_the_capture_keeps_its_frames_out_of_the_poster() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let epoch = now_ms();
    let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sending = Arc::new(AtomicBool::new(false));
    let left = fake_renderer(epoch, 0, [63, 102, 240], asked.clone(), sending.clone()).await;
    let right = fake_renderer(epoch, 4, [32, 240, 118], asked.clone(), sending.clone()).await;
    // The claim outlasts the test unless it is released.
    let config = Config {
        max_tiles: 2,
        fcvm_tiles: 2,
        claim_secs: 600,
        ..Config::default()
    };
    let (handle, _actor) = start(State::new(config, epoch), None, None, None, None, None);
    let poster = Arc::new(poster::Poster::default());
    tokio::spawn(poster::run(
        handle.clone(),
        poster.clone(),
        Arc::new(Raw),
        poster::StillEncoder::Ppm,
        None,
    ));
    let mut agent = FakeAgent::connect(&handle, "gpu-a", 2);
    agent.assign().await;
    for (id, url) in [("slot-1", &left), ("slot-2", &right)] {
        agent
            .to_coord
            .send(AgentMsg::Slot(SlotReport {
                id: id.into(),
                phase: "running".into(),
                generation: 1,
                vm: Some(format!("fleet-{id}")),
                frame_url: Some(url.clone()),
                timings: BTreeMap::new(),
                error: None,
                retry_in_ms: None,
                ipv6: None,
                ipv4: None,
                v4_port: None,
                place: None,
                desktop_at: None,
                first_chunk_at: None,
            }))
            .unwrap();
    }
    // The poster has subscribed to both tiles for the first stop's capture.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while asked.lock().unwrap().len() < 2 {
        assert!(
            std::time::Instant::now() < deadline,
            "the poster never subscribed"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let first = handle
        .poster_plan()
        .await
        .expect("a plan at the first stop");
    let first_at = first.arrive_t + poster::CONVERGE_SECS;
    handle
        .apply(Event::ViewerJoined {
            at: now_ms(),
            viewer: "v-1".into(),
            client: Some("198.51.100.7".into()),
            returning: false,
        })
        .await;
    let r = handle
        .apply(Event::Intent {
            at: now_ms(),
            viewer: "v-1".into(),
            client: Some("198.51.100.7".into()),
            id: "c1".into(),
            name: "claim_gpu".into(),
            args: claim_args(),
            check: None,
            secret: Some("session-token".into()),
        })
        .await
        .expect("a receipt");
    assert_eq!(r.outcome, fleet_core::state::Outcome::Committed, "{r:?}");
    sending.store(true, Ordering::SeqCst);
    // Once the director is two stops on, a whole stop has passed with the tile lent.
    past_stop(&handle, first.step + 1).await;
    assert!(
        poster.latest().is_none(),
        "a poster was published with a tile lent: it has a hole"
    );
    let released = handle
        .apply(Event::Intent {
            at: now_ms(),
            viewer: "v-1".into(),
            client: Some("198.51.100.7".into()),
            id: "r1".into(),
            name: "release_gpu".into(),
            args: json!({}),
            check: None,
            secret: None,
        })
        .await
        .expect("a receipt");
    assert_eq!(
        released.outcome,
        fleet_core::state::Outcome::Committed,
        "{released:?}"
    );
    // The claim and the return each relaunched the lent tile, so it reports its third
    // generation; the other tile's report changes nothing.
    for (id, url) in [("slot-1", &left), ("slot-2", &right)] {
        agent
            .to_coord
            .send(AgentMsg::Slot(SlotReport {
                id: id.into(),
                phase: "running".into(),
                generation: 3,
                vm: Some(format!("fleet-{id}")),
                frame_url: Some(url.clone()),
                timings: BTreeMap::new(),
                error: None,
                retry_in_ms: None,
                ipv6: None,
                ipv4: None,
                v4_port: None,
                place: None,
                desktop_at: None,
                first_chunk_at: None,
            }))
            .unwrap();
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    let still = loop {
        if let Some(s) = poster.latest() {
            break s;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no poster once the tile was back"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert!(
        still.t > first_at,
        "t={}, first capture {first_at}",
        still.t
    );
    drop(agent);
}

/// The first poster of a fleet whose two halves are red and blue, with a broadcast at
/// `broadcast`: its two pixels at the ends of the first row.
async fn poster_beside_a_broadcast(epoch: u64, broadcast: String) -> [[u8; 3]; 2] {
    let host_agg = fake_aggregate(epoch, 0, RED).await;
    let ec2_agg = fake_aggregate(epoch, 4, BLUE).await;
    let config = Config {
        fcvm_tiles: 1,
        ec2_max: 1,
        ..Config::default()
    };
    let ec2: Arc<dyn ec2::Ec2Driver> = Arc::new(ec2::FakeEc2::new(
        Duration::from_millis(10),
        Duration::from_millis(10),
    ));
    let (handle, _actor) = start(
        State::new(config, epoch),
        None,
        Some(ec2),
        Some(ec2_agg),
        None,
        None,
    );
    let poster = Arc::new(poster::Poster::default());
    tokio::spawn(poster::run(
        handle.clone(),
        poster.clone(),
        Arc::new(Raw),
        poster::StillEncoder::Ppm,
        Some(broadcast),
    ));
    let agent = FakeAgent::connect(&handle, "gpu-a", 1);
    agent
        .to_coord
        .send(AgentMsg::Aggregate {
            frame_url: host_agg,
            ipv6: None,
            ipv4: None,
            v4_port: None,
        })
        .unwrap();
    agent.report("slot-1", "running", 1);
    let still = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            if let Some(s) = poster.latest() {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("no poster");
    drop(agent);
    let body = &still.bytes[still.bytes.len() - 8 * 2 * 3..];
    [0, 7].map(|x| [body[x * 3], body[x * 3 + 1], body[x * 3 + 2]])
}

const RED: [u8; 3] = [63, 102, 240];
const BLUE: [u8; 3] = [32, 240, 118];

fn rgb([y, u, v]: [u8; 3]) -> [u8; 3] {
    poster::rgb_of(y, u, v)
}

/// The broadcast's aggregator has the whole image composed already: the poster reads that one
/// stream, not a decoder for every tile on the CPUs the broadcast is encoded on (#3155).
#[tokio::test]
async fn a_poster_reads_the_whole_image_from_the_running_broadcast() {
    let epoch = now_ms();
    let green = [173, 42, 26];
    let broadcast = fake_region(epoch, 0, 8, green).await;
    let ends = poster_beside_a_broadcast(epoch, broadcast).await;
    assert_eq!(ends, [rgb(green), rgb(green)]);
}

/// A broadcast that gives no picture costs one stop its poster: the next reads the regions.
#[tokio::test]
async fn a_poster_is_read_from_the_regions_after_the_broadcast_failed() {
    // Keeps its port, so nothing else can answer there, and closes every connection at once.
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead = format!("ws://{}/frames", l.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            drop(l.accept().await);
        }
    });
    let ends = poster_beside_a_broadcast(now_ms(), dead).await;
    assert_eq!(ends, [rgb(RED), rgb(BLUE)]);
}

/// Waits until the director is past stop `step`.
async fn past_stop(handle: &Handle, step: u64) {
    tokio::time::timeout(Duration::from_secs(120), async {
        while handle.poster_plan().await.is_none_or(|p| p.step <= step) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the director did not move on");
}

/// Forwards to the stream at `url`, closing the first `refuse` connections.
async fn refusing(url: &str, refuse: usize) -> String {
    let upstream = url
        .trim_start_matches("ws://")
        .trim_end_matches("/frames")
        .to_string();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/frames", l.local_addr().unwrap());
    tokio::spawn(async move {
        for n in 0usize.. {
            let Ok((mut tcp, _)) = l.accept().await else {
                return;
            };
            if n < refuse {
                continue;
            }
            let upstream = upstream.clone();
            tokio::spawn(async move {
                let Ok(mut to) = tokio::net::TcpStream::connect(upstream).await else {
                    return;
                };
                let _ = tokio::io::copy_bidirectional(&mut tcp, &mut to).await;
            });
        }
    });
    url
}

/// A renderer's stream of one frame at scene time `t`, then silence: what `compose` reads
/// from it does not depend on the machine's speed.
async fn still_renderer(x0: u32, yuv: [u8; 3], t: f64) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/frames", l.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = l.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                    return;
                };
                let h = json!({"codec": "raw", "width": 4, "height": 2, "full_width": 8,
                    "full_height": 2, "x0": x0, "y0": 0, "fps": 30});
                if ws.send(Message::Text(h.to_string().into())).await.is_err() {
                    return;
                }
                let mut au = Vec::new();
                for v in yuv {
                    au.extend(std::iter::repeat_n(v, 8));
                }
                let f = Frame {
                    key: true,
                    width: 4,
                    height: 2,
                    t,
                    number: 0,
                    au,
                };
                if ws.send(Message::Binary(f.encode().into())).await.is_err() {
                    return;
                }
                while ws.next().await.is_some() {}
            });
        }
    });
    url
}

/// Two renderers, the two halves of an 8 x 2 image, each with its frame at scene time 1.
async fn two_halves() -> (String, String) {
    let left = still_renderer(0, [63, 102, 240], 1.0).await;
    let right = still_renderer(4, [32, 240, 118], 1.0).await;
    (left, right)
}

/// Accepts the first connection and says nothing on it, and forwards the later ones to the
/// stream at `url`.
async fn hanging_once(url: &str) -> String {
    let upstream = url
        .trim_start_matches("ws://")
        .trim_end_matches("/frames")
        .to_string();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/frames", l.local_addr().unwrap());
    tokio::spawn(async move {
        let mut held = Vec::new();
        loop {
            let Ok((mut tcp, _)) = l.accept().await else {
                return;
            };
            if held.is_empty() {
                held.push(tcp);
                continue;
            }
            let upstream = upstream.clone();
            tokio::spawn(async move {
                let Ok(mut to) = tokio::net::TcpStream::connect(upstream).await else {
                    return;
                };
                let _ = tokio::io::copy_bidirectional(&mut tcp, &mut to).await;
            });
        }
    });
    url
}

/// A source that fails twice is a region missing, so the capture is no poster.
#[tokio::test]
async fn a_capture_with_a_failed_source_is_no_poster() {
    let (left, right) = two_halves().await;
    let dead = refusing(&right, usize::MAX).await;
    let got = tokio::time::timeout(
        Duration::from_secs(120),
        poster::compose(&[left, dead], None, &Raw, 1.0, PATIENCE),
    )
    .await
    .expect("compose");
    let e = format!("{:#}", got.expect_err("a poster with a region missing"));
    assert!(e.contains("1 of 2 regions are missing"), "{e}");
}

/// One failed stream does not cost the stop: it is read once more.
#[tokio::test]
async fn a_source_that_fails_once_is_read_again() {
    let (left, right) = two_halves().await;
    let flaky = refusing(&right, 1).await;
    let pic = tokio::time::timeout(
        Duration::from_secs(120),
        poster::compose(&[left, flaky], None, &Raw, 1.0, PATIENCE),
    )
    .await
    .expect("compose")
    .expect("a whole picture");
    assert_eq!((pic.width, pic.height), (8, 2));
    assert_eq!((pic.data[0], pic.data[7]), (63, 32), "both halves");
}

/// A first read that connects and then says nothing leaves time for the second to join
/// before the capture time: a direct renderer replays nothing, so a later join has no
/// frame of that time.
#[tokio::test]
async fn a_source_that_hangs_once_is_read_again() {
    let epoch = now_ms();
    // The stop ends a few seconds after this, as a real one does.
    let at = 5.5;
    let left = still_renderer(0, [63, 102, 240], at).await;
    // Live frames from the join on.
    let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let on = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let right = fake_renderer(epoch, 4, [32, 240, 118], asked, on).await;
    let stuck = hanging_once(&right).await;
    // As `poster::run` gives it: half the time to the capture time.
    let header_within = Duration::from_secs_f64(at / 2.0);
    let pic = tokio::time::timeout(
        Duration::from_secs(120),
        poster::compose(&[left, stuck], None, &Raw, at, header_within),
    )
    .await
    .expect("compose")
    .expect("a whole picture");
    assert_eq!((pic.data[0], pic.data[7]), (63, 32), "both halves");
}

/// A frame well after the capture time is another picture than the other parts'.
#[tokio::test]
async fn a_part_from_well_after_the_capture_time_is_no_poster() {
    let left = still_renderer(0, [63, 102, 240], 1.0).await;
    let late = still_renderer(4, [32, 240, 118], 4.0).await;
    let got = tokio::time::timeout(
        Duration::from_secs(120),
        poster::compose(&[left, late], None, &Raw, 1.0, PATIENCE),
    )
    .await
    .expect("compose");
    assert!(got.is_err(), "parts of two different frames made a poster");
}

/// The parts are read from the sources of the plan made before the capture. A wall that
/// reads other streams once the capture is done may have re-tiled under it, so the capture
/// is thrown away.
#[tokio::test]
async fn a_source_that_changes_during_the_capture_is_no_poster() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let epoch = now_ms();
    let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sending = Arc::new(AtomicBool::new(false));
    let left = fake_renderer(epoch, 0, [63, 102, 240], asked.clone(), sending.clone()).await;
    // Another colour, so a published poster says which of the two it read.
    let moved = fake_renderer(epoch, 0, [200, 102, 240], asked.clone(), sending.clone()).await;
    let right = fake_renderer(epoch, 4, [32, 240, 118], asked.clone(), sending.clone()).await;
    let config = Config {
        fcvm_tiles: 2,
        ec2_max: 1,
        ..Config::default()
    };
    let ec2: Arc<dyn ec2::Ec2Driver> = Arc::new(ec2::FakeEc2::new(
        Duration::from_millis(10),
        Duration::from_millis(10),
    ));
    let (handle, _actor) = start(
        State::new(config, epoch),
        None,
        Some(ec2),
        Some(right),
        None,
        None,
    );
    let poster = Arc::new(poster::Poster::default());
    tokio::spawn(poster::run(
        handle.clone(),
        poster.clone(),
        Arc::new(Raw),
        poster::StillEncoder::Ppm,
        None,
    ));
    let mut agent = FakeAgent::connect(&handle, "gpu-a", 2);
    agent.assign().await;
    let aggregate = |frame_url: String| AgentMsg::Aggregate {
        frame_url,
        ipv6: None,
        ipv4: None,
        v4_port: None,
    };
    agent.to_coord.send(aggregate(left)).unwrap();
    agent.report("slot-1", "running", 1);
    agent.report("slot-2", "running", 1);
    tokio::time::timeout(Duration::from_secs(120), async {
        while asked.lock().unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the poster never subscribed");
    agent.to_coord.send(aggregate(moved.clone())).unwrap();
    tokio::time::timeout(Duration::from_secs(120), async {
        while !handle
            .poster_plan()
            .await
            .is_some_and(|p| p.sources.contains(&moved))
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the new source");
    sending.store(true, Ordering::SeqCst);
    let still = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            if let Some(s) = poster.latest() {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("no poster at a later stop");
    // The first pixel of the 8 x 2 PPM, after its header.
    let body = &still.bytes[still.bytes.len() - 8 * 2 * 3..];
    assert_eq!(
        body[..3],
        poster::rgb_of(200, 102, 240),
        "the capture that read the old source was published"
    );
    drop(agent);
}

/// A host's aggregator draws a lent tile black inside its own region, so what the parts
/// cover does not show the hole: the stop gets no poster for the tile being lent.
#[tokio::test]
async fn a_lent_tile_behind_an_aggregator_keeps_the_previous_poster() {
    let epoch = now_ms();
    let host_agg = fake_aggregate(epoch, 0, [63, 102, 240]).await;
    let ec2_agg = fake_aggregate(epoch, 4, [32, 240, 118]).await;
    let config = Config {
        fcvm_tiles: 2,
        ec2_max: 1,
        claim_secs: 600,
        ..Config::default()
    };
    let ec2: Arc<dyn ec2::Ec2Driver> = Arc::new(ec2::FakeEc2::new(
        Duration::from_millis(10),
        Duration::from_millis(10),
    ));
    let (handle, _actor) = start(
        State::new(config, epoch),
        None,
        Some(ec2),
        Some(ec2_agg),
        None,
        None,
    );
    let mut agent = FakeAgent::connect(&handle, "gpu-a", 2);
    agent.assign().await;
    agent
        .to_coord
        .send(AgentMsg::Aggregate {
            frame_url: host_agg,
            ipv6: None,
            ipv4: None,
            v4_port: None,
        })
        .unwrap();
    agent.report("slot-1", "running", 1);
    agent.report("slot-2", "running", 1);
    let first = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            match handle.poster_plan().await {
                Some(p) if p.sources.len() == 2 && p.missing == 0 => return p,
                _ => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    })
    .await
    .expect("a plan with both aggregators and every place filled");
    handle
        .apply(Event::ViewerJoined {
            at: now_ms(),
            viewer: "v-1".into(),
            client: Some("198.51.100.7".into()),
            returning: false,
        })
        .await;
    let r = handle
        .apply(Event::Intent {
            at: now_ms(),
            viewer: "v-1".into(),
            client: Some("198.51.100.7".into()),
            id: "c1".into(),
            name: "claim_gpu".into(),
            args: claim_args(),
            check: None,
            secret: Some("session-token".into()),
        })
        .await
        .expect("a receipt");
    assert_eq!(r.outcome, fleet_core::state::Outcome::Committed, "{r:?}");
    let poster = Arc::new(poster::Poster::default());
    tokio::spawn(poster::run(
        handle.clone(),
        poster.clone(),
        Arc::new(Raw),
        poster::StillEncoder::Ppm,
        None,
    ));
    past_stop(&handle, first.step).await;
    assert!(
        poster.latest().is_none(),
        "a poster was published with a tile lent: it has a hole"
    );
    // With the tile back the same wall gives a poster, so the claim is what kept it away.
    let released = handle
        .apply(Event::Intent {
            at: now_ms(),
            viewer: "v-1".into(),
            client: Some("198.51.100.7".into()),
            id: "r1".into(),
            name: "release_gpu".into(),
            args: json!({}),
            check: None,
            secret: None,
        })
        .await
        .expect("a receipt");
    assert_eq!(
        released.outcome,
        fleet_core::state::Outcome::Committed,
        "{released:?}"
    );
    // The claim and the return each relaunched the lent tile; the other's report changes
    // nothing.
    agent.report("slot-1", "running", 3);
    agent.report("slot-2", "running", 3);
    tokio::time::timeout(Duration::from_secs(120), async {
        while poster.latest().is_none() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("no poster once the tile was back");
}

/// A cross-origin browser is refused unless its origin is configured; same-origin pages
/// and clients that send no Origin (not browsers) are served.
#[tokio::test]
async fn live_refuses_origins_it_was_not_given() {
    let (url, _h) = coordinator(allow_all()).await;
    let host = url
        .trim_start_matches("ws://")
        .trim_end_matches("/live")
        .to_string();
    let with_origin = |o: &str| {
        let mut r = url.as_str().into_client_request().unwrap();
        r.headers_mut().insert("origin", o.parse().unwrap());
        r
    };
    match fcvm::tls_provider::ws_connect(with_origin("https://evil.example")).await {
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => {
            assert_eq!(resp.status(), 403)
        }
        Err(e) => panic!("a foreign origin must get 403, got {e}"),
        Ok(_) => panic!("a foreign origin must get 403, got a socket"),
    }
    let tricky =
        fcvm::tls_provider::ws_connect(with_origin(&format!("http://{host}.evil.example"))).await;
    assert!(tricky.is_err(), "a look-alike origin must be refused");
    for ok in ["https://wall.example".to_string(), format!("http://{host}")] {
        let (mut ws, _) = fcvm::tls_provider::ws_connect(with_origin(&ok))
            .await
            .unwrap_or_else(|e| panic!("{ok} must be allowed: {e}"));
        let first = ws.next().await.unwrap().unwrap();
        assert!(first.to_text().unwrap().contains("hello"));
    }
    let (mut ws, _) = fcvm::tls_provider::ws_connect(url.as_str()).await.unwrap();
    assert!(ws.next().await.unwrap().is_ok());
}

/// Stopping the coordinator writes the newest state, even when it changed less than a
/// write interval (1 s) ago.
#[tokio::test]
async fn shutdown_writes_the_last_state_to_the_state_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fleet.json");
    let (handle, actor) = start(
        State::new(
            Config {
                light_interval_ms: 0,
                ..Config::default()
            },
            1_000,
        ),
        Some(store::spawn_writer(path.clone())),
        None,
        None,
        None,
        None,
    );
    let mut last = 0;
    for i in 0..5 {
        let r = handle
            .apply(Event::Intent {
                at: 0,
                viewer: "v-1".into(),
                client: Some("198.51.100.9".into()),
                id: format!("l-{i}"),
                name: "light".into(),
                args: light(i as f64),
                check: None,
                secret: None,
            })
            .await
            .unwrap();
        last = r.version;
    }
    let final_version = shutdown_at_final_version(&handle, actor, last).await;
    let saved = store::load(&path).unwrap().expect("a state file");
    assert_eq!(
        saved.version, final_version,
        "the state file misses the last changes"
    );
    assert!(saved.receipts.contains_key("l-4"));
}

/// A tile's instance that goes away after it was ready (a spot reclaim) is reported
/// failed and launched again; without that the tile stays "running" on a dead instance
/// until someone relaunches it.
struct ReclaimedEc2 {
    launches: std::sync::atomic::AtomicU64,
    terminated: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl ec2::Ec2Driver for ReclaimedEc2 {
    async fn launch(&self, _tile: &str) -> Result<ec2::Launched, ec2::LaunchError> {
        let n = self
            .launches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(ec2::Launched {
            instance: format!("i-test-{n}"),
            frame_url: None,
            ipv6: None,
            ipv4: None,
        })
    }
    async fn ready(&self, _tile: &str, l: &ec2::Launched) -> anyhow::Result<ec2::Launched> {
        Ok(l.clone())
    }
    async fn terminate(&self, instance: &str) -> anyhow::Result<()> {
        self.terminated.lock().unwrap().push(instance.to_string());
        Ok(())
    }
    async fn post_scene(
        &self,
        _tile: &str,
        _l: &ec2::Launched,
        _body: &fleet_core::protocol::RendererScene,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn post_budget(
        &self,
        _tile: &str,
        _l: &ec2::Launched,
        _body: &fleet_core::protocol::BudgetBody,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn health(&self, _tile: &str, _l: &ec2::Launched) -> anyhow::Result<serde_json::Value> {
        anyhow::bail!("no renderer")
    }
    async fn alive(&self, _tile: &str, l: &ec2::Launched) -> anyhow::Result<ec2::Liveness> {
        // The first instance is reclaimed once it has run.
        Ok(if l.instance == "i-test-0" {
            ec2::Liveness::Dead("instance i-test-0 is terminated".into())
        } else {
            ec2::Liveness::Alive
        })
    }
    fn liveness_every(&self) -> Duration {
        Duration::from_millis(100)
    }
}

#[tokio::test]
async fn an_ec2_tile_whose_instance_is_reclaimed_is_launched_again() {
    let config = Config {
        ec2_max: 1,
        max_tiles: 1,
        ..Config::default()
    };
    let terminated = Arc::new(std::sync::Mutex::new(Vec::new()));
    let driver: Arc<dyn ec2::Ec2Driver> = Arc::new(ReclaimedEc2 {
        launches: Default::default(),
        terminated: terminated.clone(),
    });
    // The coordinator's log, which must say why the tile was launched again (#2606: only
    // /live carried the reason, and only until the next launch).
    #[derive(Clone, Default)]
    struct Buf(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let log = Buf::default();
    let w = log.clone();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(move || w.clone())
            .with_ansi(false)
            .finish(),
    );
    let (handle, _actor) = start(
        State::new(config, now_ms()),
        None,
        Some(driver),
        None,
        None,
        None,
    );
    let mut agent = FakeAgent::connect(&handle, "gpu-a", 1);
    agent.assign().await;
    agent.report("slot-1", "running", 1);
    let mut snaps = handle.snapshot.clone();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let v: Value = serde_json::from_str(snaps.borrow_and_update().text()).unwrap();
            let t = &v["state"]["tiles"][1];
            if t["phase"] == "running" && t["vm"] == "i-test-1" {
                return;
            }
            snaps.changed().await.unwrap();
        }
    })
    .await
    .expect("the tile runs on a new instance after its first was reclaimed");
    assert_eq!(terminated.lock().unwrap()[0], "i-test-0");
    let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(
        log.lines()
            .any(|l| l.contains("a running tile stopped serving")
                && l.contains("instance=i-test-0")
                && l.contains("reason=instance i-test-0 is terminated")),
        "{log}"
    );
}

/// The first instance has a spot interruption notice in its `/health`; `reclaimed` then says
/// that EC2 took it. The second is ready when `gate` opens.
#[derive(Default)]
struct InterruptedEc2 {
    launches: std::sync::atomic::AtomicU64,
    reclaimed: std::sync::atomic::AtomicBool,
    replacing: tokio::sync::Notify,
    gate: tokio::sync::Notify,
    terminated: std::sync::Mutex<Vec<String>>,
    /// The first instance is in the pool, stopped: the next resume starts it, without the notice.
    pooled: std::sync::atomic::AtomicBool,
    started_again: std::sync::atomic::AtomicBool,
    /// The liveness checks of the first instance since then.
    checks: std::sync::atomic::AtomicU64,
    /// The instances given a scene.
    scenes: std::sync::Mutex<Vec<String>>,
    /// EC2 does not answer the termination of the first instance.
    termination_hangs: std::sync::atomic::AtomicBool,
    /// EC2 does not know the second instance yet when it is first asked to terminate it.
    known: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl ec2::Ec2Driver for InterruptedEc2 {
    async fn launch(&self, _tile: &str) -> Result<ec2::Launched, ec2::LaunchError> {
        let n = self
            .launches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(ec2::Launched {
            instance: format!("i-test-{n}"),
            frame_url: None,
            ipv6: None,
            ipv4: None,
        })
    }
    async fn resume(&self, _tile: &str) -> Option<ec2::Launched> {
        use std::sync::atomic::Ordering::SeqCst;
        self.pooled.swap(false, SeqCst).then(|| {
            self.started_again.store(true, SeqCst);
            ec2::Launched {
                instance: "i-test-0".into(),
                frame_url: None,
                ipv6: None,
                ipv4: None,
            }
        })
    }
    async fn ready(&self, _tile: &str, l: &ec2::Launched) -> anyhow::Result<ec2::Launched> {
        if l.instance != "i-test-0" {
            self.replacing.notify_one();
            self.gate.notified().await;
        }
        Ok(l.clone())
    }
    async fn terminate(&self, instance: &str) -> anyhow::Result<()> {
        let known = &self.known;
        if instance == "i-test-1" && !known.swap(true, std::sync::atomic::Ordering::SeqCst) {
            anyhow::bail!("InvalidInstanceID.NotFound");
        }
        self.terminated.lock().unwrap().push(instance.to_string());
        let hangs = &self.termination_hangs;
        if instance == "i-test-0" && hangs.load(std::sync::atomic::Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        Ok(())
    }
    async fn post_scene(
        &self,
        _tile: &str,
        l: &ec2::Launched,
        _body: &fleet_core::protocol::RendererScene,
    ) -> anyhow::Result<()> {
        self.scenes.lock().unwrap().push(l.instance.clone());
        Ok(())
    }
    async fn post_budget(
        &self,
        _tile: &str,
        _l: &ec2::Launched,
        _body: &fleet_core::protocol::BudgetBody,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn health(&self, _tile: &str, l: &ec2::Launched) -> anyhow::Result<serde_json::Value> {
        let again = self.started_again.load(std::sync::atomic::Ordering::SeqCst);
        Ok(if l.instance == "i-test-0" && !again {
            json!({"ready": true, "boot_id": "b-0", "spot_interruption": true})
        } else {
            json!({"ready": true, "boot_id": "b-1"})
        })
    }
    async fn alive(&self, _tile: &str, l: &ec2::Launched) -> anyhow::Result<ec2::Liveness> {
        use std::sync::atomic::Ordering::SeqCst;
        if self.started_again.load(SeqCst) && l.instance == "i-test-0" {
            self.checks.fetch_add(1, SeqCst);
        }
        Ok(if self.reclaimed.load(SeqCst) && l.instance == "i-test-0" {
            ec2::Liveness::Dead("instance i-test-0 is stopping".into())
        } else {
            ec2::Liveness::Alive
        })
    }
    fn liveness_every(&self) -> Duration {
        Duration::from_millis(20)
    }
    fn capacity_retry(&self) -> Duration {
        Duration::from_millis(20)
    }
    fn handover(&self) -> Duration {
        Duration::ZERO
    }
}

fn interrupted_slot() -> fleet_core::protocol::AssignSlot {
    serde_json::from_value(json!({
        "id": "ec2-1", "sbdf": "", "generation": 1,
        "rect": {"x": 0.5, "y": 0.0, "w": 0.5, "h": 1.0}
    }))
    .unwrap()
}

/// One tile on an [`InterruptedEc2`], once the replacement its notice asks for is launched.
async fn interrupted_tile() -> (
    Arc<InterruptedEc2>,
    Arc<std::sync::Mutex<Vec<SlotReport>>>,
    tokio::sync::watch::Sender<Vec<fleet_core::protocol::AssignSlot>>,
    tracing::subscriber::DefaultGuard,
) {
    // A log line first met on a thread without a subscriber can be switched off for the whole
    // process, and `an_ec2_tile_whose_instance_is_reclaimed_is_launched_again` reads one of these.
    let log = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(std::io::sink)
            .finish(),
    );
    let driver = Arc::new(InterruptedEc2::default());
    let (handle, reports) = recording_handle();
    let scene =
        fleet_core::protocol::SharedScene::new(&fleet_core::scene::Scene::new(1_000), 16.0 / 9.0);
    let (assign, assign_rx) = tokio::sync::watch::channel(vec![interrupted_slot()]);
    let (scene, scene_rx) = tokio::sync::watch::channel(Some(scene));
    let (budget, budget_rx) = tokio::sync::watch::channel(None);
    let d = driver.clone();
    tokio::spawn(async move {
        // The tiles' posters, which read `/health`, end with either sender.
        let _open = (scene, budget);
        ec2::run(d, assign_rx, scene_rx, budget_rx, handle).await;
    });
    tokio::time::timeout(Duration::from_secs(20), driver.replacing.notified())
        .await
        .expect("an instance with an interruption notice gets a replacement");
    (driver, reports, assign, log)
}

async fn eventually(what: &str, done: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("waited for {what}"));
}

/// The phases and instances of the reports from the first `running` one on.
fn since_running(reports: &std::sync::Mutex<Vec<SlotReport>>) -> Vec<(String, String)> {
    let reports = reports.lock().unwrap();
    reports
        .iter()
        .skip_while(|r| r.phase != "running")
        .map(|r| (r.phase.clone(), r.vm.clone().unwrap_or_default()))
        .collect()
}

fn pairs(of: &[(&str, &str)]) -> Vec<(String, String)> {
    of.iter()
        .map(|(p, i)| (p.to_string(), i.to_string()))
        .collect()
}

/// #3189: a spot stop left a tile dark until the next 15 s check and a relaunch. With EC2's
/// notice the tile runs on its old instance until its replacement does.
#[tokio::test]
async fn an_interrupted_ec2_tile_runs_until_its_replacement_does() {
    let (driver, reports, _assign, _log) = interrupted_tile().await;
    assert_eq!(since_running(&reports), pairs(&[("running", "i-test-0")]));
    assert!(driver.terminated.lock().unwrap().is_empty());
    driver.gate.notify_one();
    let moved = pairs(&[("running", "i-test-0"), ("running", "i-test-1")]);
    eventually("the tile on its replacement", || {
        since_running(&reports) == moved
    })
    .await;
    assert!(driver.scenes.lock().unwrap().contains(&"i-test-1".into()));
    eventually("the old instance terminated", || {
        *driver.terminated.lock().unwrap() == ["i-test-0"]
    })
    .await;
}

/// The instance can stop before its replacement serves: that replacement is waited for, no other
/// is launched, and a termination that EC2 is slow to answer holds nothing up.
#[tokio::test]
async fn an_interrupted_ec2_tile_that_stops_early_takes_the_replacement_under_way() {
    let (driver, reports, _assign, _log) = interrupted_tile().await;
    driver
        .termination_hangs
        .store(true, std::sync::atomic::Ordering::SeqCst);
    driver
        .reclaimed
        .store(true, std::sync::atomic::Ordering::SeqCst);
    eventually("the old instance terminated", || {
        *driver.terminated.lock().unwrap() == ["i-test-0"]
    })
    .await;
    driver.gate.notify_one();
    let moved = pairs(&[
        ("running", "i-test-0"),
        ("failed", "i-test-0"),
        ("running", "i-test-1"),
    ]);
    eventually("the tile on its replacement", || {
        since_running(&reports) == moved
    })
    .await;
    assert_eq!(driver.launches.load(std::sync::atomic::Ordering::SeqCst), 2);
}

/// A tile that leaves the wall (the fleet sleeps) while its replacement starts leaves neither
/// instance running, and does not wait for the replacement to serve.
#[tokio::test]
async fn a_tile_that_leaves_while_it_is_replaced_leaves_no_instance() {
    let (driver, reports, assign, _log) = interrupted_tile().await;
    assign.send(Vec::new()).unwrap();
    eventually("both instances terminated", || {
        let mut gone = driver.terminated.lock().unwrap().clone();
        gone.sort();
        gone == ["i-test-0", "i-test-1"]
    })
    .await;
    assert_eq!(since_running(&reports), pairs(&[("running", "i-test-0")]));
}

/// An instance interrupted once can be stopped, pooled and started again under its id: the
/// notice of its earlier run launches nothing then.
#[tokio::test]
async fn a_pooled_ec2_tile_started_again_is_not_replaced_for_its_old_notice() {
    use std::sync::atomic::Ordering::SeqCst;
    let (driver, _reports, assign, _log) = interrupted_tile().await;
    assign.send(Vec::new()).unwrap();
    eventually("both instances given up", || {
        driver.terminated.lock().unwrap().len() == 2
    })
    .await;
    driver.pooled.store(true, SeqCst);
    assign.send(vec![interrupted_slot()]).unwrap();
    // A notice is acted on before the first check.
    eventually("checks of the instance started again", || {
        driver.checks.load(SeqCst) >= 3 || driver.launches.load(SeqCst) > 2
    })
    .await;
    assert_eq!(driver.launches.load(SeqCst), 2);
}

/// A tile that leaves the assignment and comes back gets a new task while the old one can
/// still be waiting for its instance to be ready. The old task must neither overwrite nor
/// remove the new task's running instance: without that the new instance gets no scene,
/// and the tile stays black until its next relaunch.
struct RetiredEc2 {
    launches: std::sync::atomic::AtomicU64,
    // Opened to let the first instance become ready, and told when its wait began.
    gate: Arc<tokio::sync::Notify>,
    waiting: Arc<tokio::sync::Notify>,
    scenes: Arc<std::sync::Mutex<Vec<(String, i64)>>>,
    terminated: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl ec2::Ec2Driver for RetiredEc2 {
    async fn launch(&self, _tile: &str) -> Result<ec2::Launched, ec2::LaunchError> {
        let n = self
            .launches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(ec2::Launched {
            instance: format!("i-test-{n}"),
            frame_url: None,
            ipv6: None,
            ipv4: None,
        })
    }
    async fn ready(&self, _tile: &str, l: &ec2::Launched) -> anyhow::Result<ec2::Launched> {
        if l.instance == "i-test-0" {
            self.waiting.notify_one();
            self.gate.notified().await;
        }
        Ok(l.clone())
    }
    async fn terminate(&self, instance: &str) -> anyhow::Result<()> {
        self.terminated.lock().unwrap().push(instance.to_string());
        Ok(())
    }
    async fn post_scene(
        &self,
        _tile: &str,
        l: &ec2::Launched,
        body: &fleet_core::protocol::RendererScene,
    ) -> anyhow::Result<()> {
        let epoch = serde_json::to_value(body).unwrap()["epoch_unix_ms"]
            .as_i64()
            .unwrap_or(-1);
        self.scenes
            .lock()
            .unwrap()
            .push((l.instance.clone(), epoch));
        Ok(())
    }
    async fn post_budget(
        &self,
        _tile: &str,
        _l: &ec2::Launched,
        _body: &fleet_core::protocol::BudgetBody,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn health(&self, _tile: &str, _l: &ec2::Launched) -> anyhow::Result<serde_json::Value> {
        anyhow::bail!("no renderer")
    }
}

#[tokio::test]
async fn a_retired_tile_task_leaves_its_replacement_running() {
    let (handle, _actor) = start(
        State::new(Config::default(), now_ms()),
        None,
        None,
        None,
        None,
        None,
    );
    let gate = Arc::new(tokio::sync::Notify::new());
    let waiting = Arc::new(tokio::sync::Notify::new());
    let scenes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let terminated = Arc::new(std::sync::Mutex::new(Vec::new()));
    let driver: Arc<dyn ec2::Ec2Driver> = Arc::new(RetiredEc2 {
        launches: Default::default(),
        gate: gate.clone(),
        waiting: waiting.clone(),
        scenes: scenes.clone(),
        terminated: terminated.clone(),
    });
    let slot: fleet_core::protocol::AssignSlot = serde_json::from_value(json!({
        "id": "ec2-1", "sbdf": "", "generation": 1,
        "rect": {"x": 0.5, "y": 0.0, "w": 0.5, "h": 1.0}
    }))
    .unwrap();
    let scene = |epoch: u64| {
        Some(fleet_core::protocol::SharedScene::new(
            &fleet_core::scene::Scene::new(epoch),
            16.0 / 9.0,
        ))
    };
    let (assign_tx, assign_rx) = tokio::sync::watch::channel(vec![slot.clone()]);
    let (scene_tx, scene_rx) = tokio::sync::watch::channel(scene(1_000));
    let (_budget_tx, budget_rx) = tokio::sync::watch::channel(None);
    tokio::spawn(ec2::run(
        driver,
        assign_rx,
        scene_rx,
        budget_rx,
        handle.clone(),
    ));
    // The first task waits for its instance (i-test-0); the tile leaves and comes back.
    tokio::time::timeout(Duration::from_secs(5), waiting.notified())
        .await
        .expect("the first instance is waited for");
    assign_tx.send(Vec::new()).unwrap();
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assign_tx.send(vec![slot]).unwrap();
    let posted = |instance: &str, epoch: i64| {
        let scenes = scenes.clone();
        let instance = instance.to_string();
        async move {
            loop {
                if scenes
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(i, e)| *i == instance && *e == epoch)
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(5), posted("i-test-1", 1_000))
        .await
        .expect("the returning tile's instance gets the scene");
    // Now the first instance becomes ready, after its task was retired.
    gate.notify_one();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !terminated.lock().unwrap().contains(&"i-test-0".to_string()) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the retired task terminates its instance");
    // A new scene still reaches the running instance, and never the retired one.
    scene_tx.send(scene(2_000)).unwrap();
    tokio::time::timeout(Duration::from_secs(5), posted("i-test-1", 2_000))
        .await
        .expect("the replacement is still the tile's running instance");
    assert!(
        !scenes.lock().unwrap().iter().any(|(i, _)| i == "i-test-0"),
        "{:?}",
        scenes.lock().unwrap()
    );
}

/// A handle whose actor only records the EC2 tiles' reports, in order.
fn recording_handle() -> (Handle, Arc<std::sync::Mutex<Vec<SlotReport>>>) {
    let (handle, reports, _) = recorder();
    (handle, reports)
}

/// A handle whose actor only records: the EC2 tiles' reports, and every event, in order.
#[allow(clippy::type_complexity)]
fn recorder() -> (
    Handle,
    Arc<std::sync::Mutex<Vec<SlotReport>>>,
    Arc<std::sync::Mutex<Vec<Event>>>,
) {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<fcvm::fleet::coord::Cmd>(256);
    let reports = Arc::new(std::sync::Mutex::new(Vec::new()));
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let r2 = reports.clone();
    let e2 = events.clone();
    tokio::spawn(async move {
        while let Some(cmd) = rx.recv().await {
            if let fcvm::fleet::coord::Cmd::Apply { event, reply } = cmd {
                e2.lock().unwrap().push(event.clone());
                if let Event::Ec2 { report, .. } = event {
                    r2.lock().unwrap().push(report);
                }
                if let Some(reply) = reply {
                    let _ = reply.send(None);
                }
            }
        }
    });
    let snapshot = tokio::sync::watch::channel(Arc::new(fcvm::fleet::coord::Snapshot::none())).1;
    let ec2_layout = tokio::sync::watch::channel(None).1;
    (
        Handle {
            cmds: tx,
            snapshot,
            lambda: tokio::sync::watch::channel(Vec::new()).1,
            ec2_layout,
            broadcast_layout: tokio::sync::watch::channel(None).1,
            minecraft_status: Default::default(),
            machines: Default::default(),
        },
        reports,
        events,
    )
}

/// The first instance of a tile that left and came back fails its readiness check after
/// the replacement runs. The retired task terminates it and reports nothing: a `failed`
/// report on the slot would replace the replacement's `running` and clear its addresses
/// until the next relaunch.
struct RetiredFailsEc2 {
    launches: std::sync::atomic::AtomicU64,
    gate: Arc<tokio::sync::Notify>,
    waiting: Arc<tokio::sync::Notify>,
    terminated: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl ec2::Ec2Driver for RetiredFailsEc2 {
    async fn launch(&self, _tile: &str) -> Result<ec2::Launched, ec2::LaunchError> {
        let n = self
            .launches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(ec2::Launched {
            instance: format!("i-test-{n}"),
            frame_url: None,
            ipv6: None,
            ipv4: None,
        })
    }
    async fn ready(&self, _tile: &str, l: &ec2::Launched) -> anyhow::Result<ec2::Launched> {
        if l.instance == "i-test-0" {
            self.waiting.notify_one();
            self.gate.notified().await;
            anyhow::bail!("i-test-0 did not serve /health");
        }
        Ok(ec2::Launched {
            ipv4: Some("192.0.2.10".into()),
            ..l.clone()
        })
    }
    async fn terminate(&self, instance: &str) -> anyhow::Result<()> {
        self.terminated.lock().unwrap().push(instance.to_string());
        Ok(())
    }
    async fn post_scene(
        &self,
        _tile: &str,
        _l: &ec2::Launched,
        _body: &fleet_core::protocol::RendererScene,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn post_budget(
        &self,
        _tile: &str,
        _l: &ec2::Launched,
        _body: &fleet_core::protocol::BudgetBody,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn health(&self, _tile: &str, _l: &ec2::Launched) -> anyhow::Result<serde_json::Value> {
        anyhow::bail!("no renderer")
    }
}

#[tokio::test]
async fn a_retired_tile_task_whose_instance_fails_reports_nothing_on_the_replacement() {
    let (handle, reports) = recording_handle();
    let gate = Arc::new(tokio::sync::Notify::new());
    let waiting = Arc::new(tokio::sync::Notify::new());
    let terminated = Arc::new(std::sync::Mutex::new(Vec::new()));
    let driver: Arc<dyn ec2::Ec2Driver> = Arc::new(RetiredFailsEc2 {
        launches: Default::default(),
        gate: gate.clone(),
        waiting: waiting.clone(),
        terminated: terminated.clone(),
    });
    let slot: fleet_core::protocol::AssignSlot = serde_json::from_value(json!({
        "id": "ec2-1", "sbdf": "", "generation": 1,
        "rect": {"x": 0.5, "y": 0.0, "w": 0.5, "h": 1.0}
    }))
    .unwrap();
    let (assign_tx, assign_rx) = tokio::sync::watch::channel(vec![slot.clone()]);
    let (_scene_tx, scene_rx) = tokio::sync::watch::channel(None);
    let (_budget_tx, budget_rx) = tokio::sync::watch::channel(None);
    tokio::spawn(ec2::run(driver, assign_rx, scene_rx, budget_rx, handle));
    tokio::time::timeout(Duration::from_secs(5), waiting.notified())
        .await
        .expect("the first instance is waited for");
    assign_tx.send(Vec::new()).unwrap();
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assign_tx.send(vec![slot]).unwrap();
    let running = |reports: &[SlotReport]| {
        reports
            .iter()
            .any(|r| r.phase == "running" && r.vm.as_deref() == Some("i-test-1"))
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        while !running(&reports.lock().unwrap()) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the replacement runs");
    gate.notify_one();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !terminated.lock().unwrap().contains(&"i-test-0".to_string()) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the retired task terminates its instance");
    // The retired task reports before it terminates, so its report is in by now.
    let reports = reports.lock().unwrap();
    let last = reports.last().unwrap();
    assert!(
        last.phase == "running" && last.vm.as_deref() == Some("i-test-1"),
        "the slot's last report is not the replacement's: {reports:#?}"
    );
    assert!(!reports.iter().any(|r| r.phase == "failed"), "{reports:#?}");
}

/// A tile whose renderer restarts on the same instance (its service has `Restart=always`)
/// comes back answering `/health` without its scene. Its `boot_id` changes, and the
/// coordinator posts the scene and the budget to it again.
struct RestartingRendererEc2 {
    boot: Arc<std::sync::Mutex<String>>,
    scenes: Arc<std::sync::Mutex<Vec<String>>>,
    budgets: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl ec2::Ec2Driver for RestartingRendererEc2 {
    async fn launch(&self, _tile: &str) -> Result<ec2::Launched, ec2::LaunchError> {
        Ok(ec2::Launched {
            instance: "i-test-0".into(),
            frame_url: None,
            ipv6: None,
            ipv4: None,
        })
    }
    async fn ready(&self, _tile: &str, l: &ec2::Launched) -> anyhow::Result<ec2::Launched> {
        Ok(l.clone())
    }
    async fn terminate(&self, _instance: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn post_scene(
        &self,
        _tile: &str,
        l: &ec2::Launched,
        _body: &fleet_core::protocol::RendererScene,
    ) -> anyhow::Result<()> {
        self.scenes.lock().unwrap().push(l.instance.clone());
        Ok(())
    }
    async fn post_budget(
        &self,
        _tile: &str,
        _l: &ec2::Launched,
        _body: &fleet_core::protocol::BudgetBody,
    ) -> anyhow::Result<()> {
        self.budgets
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    async fn health(&self, _tile: &str, _l: &ec2::Launched) -> anyhow::Result<serde_json::Value> {
        Ok(json!({"ready": true, "fps": 30.0, "boot_id": *self.boot.lock().unwrap()}))
    }
}

#[tokio::test]
async fn an_ec2_renderer_restarted_on_its_instance_gets_its_scene_again() {
    use fleet_core::protocol::{AssignSlot, BudgetPlan, SharedScene};
    let boot = Arc::new(std::sync::Mutex::new("boot-1".to_string()));
    let scenes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let budgets = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let driver: Arc<dyn ec2::Ec2Driver> = Arc::new(RestartingRendererEc2 {
        boot: boot.clone(),
        scenes: scenes.clone(),
        budgets: budgets.clone(),
    });
    let (handle, _reports) = recording_handle();
    let tile = AssignSlot {
        id: "ec2-1".into(),
        sbdf: String::new(),
        generation: 1,
        rect: Some(fleet_core::tiling::Rect {
            x: 0.5,
            y: 0.0,
            w: 0.25,
            h: 1.0,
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
    };
    let (_assign, assign) = tokio::sync::watch::channel(vec![tile]);
    let (_scene, scene) = tokio::sync::watch::channel(Some(SharedScene::new(
        &fleet_core::scene::Scene::new(1_000),
        32.0 / 9.0,
    )));
    let (_budget, budget) = tokio::sync::watch::channel(Some(BudgetPlan {
        budget: 500_000,
        t: 1.0,
        every_pixel: Default::default(),
    }));
    tokio::spawn(ec2::run(driver, assign, scene, budget, handle));
    let count = |s: &Arc<std::sync::Mutex<Vec<String>>>| s.lock().unwrap().len();
    tokio::time::timeout(Duration::from_secs(10), async {
        while count(&scenes) < 1 || budgets.load(std::sync::atomic::Ordering::SeqCst) < 1 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the running tile gets its scene and budget");
    // Health is read once a second; the same boot id posts nothing again.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(
        count(&scenes),
        1,
        "an unchanged renderer gets no second scene"
    );
    *boot.lock().unwrap() = "boot-2".into();
    tokio::time::timeout(Duration::from_secs(5), async {
        while count(&scenes) < 2 || budgets.load(std::sync::atomic::Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("a renderer with a new boot id gets the scene and the budget again");
    assert_eq!(scenes.lock().unwrap()[1], "i-test-0", "the same instance");
}

/// A viewer streams an EC2 tile as soon as it is `running`, and a renderer that has not
/// been given its scene draws against its default one, whose epoch is 0: every frame is
/// stamped about 1.8e9 s past the wall's scene time and the page cannot place the tile.
/// On staging after a wake, six of eight EC2 tiles were reported running while the scene
/// poster had not yet reached them, and their frames carried that epoch. The tile must be
/// reported running only once its renderer has taken the scene. This driver holds the
/// first scene post until the test lets it go.
struct SceneGateEc2 {
    gate: Arc<tokio::sync::Notify>,
    called: Arc<tokio::sync::Notify>,
    scenes: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl ec2::Ec2Driver for SceneGateEc2 {
    async fn launch(&self, _tile: &str) -> Result<ec2::Launched, ec2::LaunchError> {
        Ok(ec2::Launched {
            instance: "i-test-0".into(),
            frame_url: Some("wss://ec2-1.example/frames".into()),
            ipv6: None,
            ipv4: None,
        })
    }
    async fn ready(&self, _tile: &str, l: &ec2::Launched) -> anyhow::Result<ec2::Launched> {
        Ok(l.clone())
    }
    async fn terminate(&self, _instance: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn post_scene(
        &self,
        _tile: &str,
        l: &ec2::Launched,
        _body: &fleet_core::protocol::RendererScene,
    ) -> anyhow::Result<()> {
        if self.scenes.lock().unwrap().is_empty() {
            self.called.notify_one();
            self.gate.notified().await;
        }
        self.scenes.lock().unwrap().push(l.instance.clone());
        Ok(())
    }
    async fn post_budget(
        &self,
        _tile: &str,
        _l: &ec2::Launched,
        _body: &fleet_core::protocol::BudgetBody,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn health(&self, _tile: &str, _l: &ec2::Launched) -> anyhow::Result<serde_json::Value> {
        Ok(json!({"ready": true, "fps": 30.0, "boot_id": "boot-1"}))
    }
}

#[tokio::test]
async fn an_ec2_tile_is_reported_running_only_after_its_renderer_has_its_scene() {
    use fleet_core::protocol::{AssignSlot, BudgetPlan, SharedScene};
    let gate = Arc::new(tokio::sync::Notify::new());
    let called = Arc::new(tokio::sync::Notify::new());
    let scenes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let driver: Arc<dyn ec2::Ec2Driver> = Arc::new(SceneGateEc2 {
        gate: gate.clone(),
        called: called.clone(),
        scenes: scenes.clone(),
    });
    let (handle, reports) = recording_handle();
    let tile = AssignSlot {
        id: "ec2-1".into(),
        sbdf: String::new(),
        generation: 1,
        rect: Some(fleet_core::tiling::Rect {
            x: 0.5,
            y: 0.0,
            w: 0.25,
            h: 1.0,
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
    };
    let (_assign, assign) = tokio::sync::watch::channel(vec![tile]);
    let (_scene, scene) = tokio::sync::watch::channel(Some(SharedScene::new(
        &fleet_core::scene::Scene::new(1_000),
        32.0 / 9.0,
    )));
    let (_budget, budget) = tokio::sync::watch::channel(Some(BudgetPlan {
        budget: 500_000,
        t: 1.0,
        every_pixel: Default::default(),
    }));
    tokio::spawn(ec2::run(driver, assign, scene, budget, handle));
    tokio::time::timeout(Duration::from_secs(10), called.notified())
        .await
        .expect("the instance's renderer is sent its scene");
    let running = |r: &Arc<std::sync::Mutex<Vec<SlotReport>>>| {
        r.lock().unwrap().iter().any(|r| r.phase == "running")
    };
    // While the scene post is held, the tile must not be reported running.
    let early = tokio::time::timeout(Duration::from_secs(2), async {
        while !running(&reports) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        early.is_err(),
        "the tile was reported running before its renderer had its scene: {:#?}",
        reports.lock().unwrap()
    );
    gate.notify_one();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !running(&reports) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the tile runs once its renderer has its scene");
    assert_eq!(*scenes.lock().unwrap(), vec!["i-test-0".to_string()]);
    // The scene poster starts from what the tile task gave: no second post of the same scene.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(
        scenes.lock().unwrap().len(),
        1,
        "the same scene was posted again"
    );
}

/// An instance the driver names `<region>/<id>`, as the AWS driver does.
struct RegionNamedEc2;

#[async_trait::async_trait]
impl ec2::Ec2Driver for RegionNamedEc2 {
    async fn launch(&self, _tile: &str) -> Result<ec2::Launched, ec2::LaunchError> {
        Ok(ec2::Launched {
            instance: "us-east-1/i-example".into(),
            frame_url: None,
            ipv6: None,
            ipv4: None,
        })
    }
    async fn ready(&self, _tile: &str, l: &ec2::Launched) -> anyhow::Result<ec2::Launched> {
        Ok(l.clone())
    }
    async fn terminate(&self, _instance: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn post_scene(
        &self,
        _tile: &str,
        _l: &ec2::Launched,
        _body: &fleet_core::protocol::RendererScene,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn post_budget(
        &self,
        _tile: &str,
        _l: &ec2::Launched,
        _body: &fleet_core::protocol::BudgetBody,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn health(&self, _tile: &str, _l: &ec2::Launched) -> anyhow::Result<serde_json::Value> {
        anyhow::bail!("no renderer")
    }
}

/// A viewer is told the region a tile runs in, never its instance id.
#[tokio::test]
async fn a_running_ec2_tile_reports_its_region_as_its_place_and_not_its_instance() {
    use fleet_core::protocol::{AssignSlot, BudgetPlan, SharedScene};
    let (handle, reports) = recording_handle();
    let tile = AssignSlot {
        id: "ec2-1".into(),
        sbdf: String::new(),
        generation: 1,
        rect: Some(fleet_core::tiling::Rect {
            x: 0.5,
            y: 0.0,
            w: 0.25,
            h: 1.0,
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
    };
    let (_assign, assign) = tokio::sync::watch::channel(vec![tile]);
    let (_scene, scene) = tokio::sync::watch::channel(Some(SharedScene::new(
        &fleet_core::scene::Scene::new(1_000),
        32.0 / 9.0,
    )));
    let (_budget, budget) = tokio::sync::watch::channel(Some(BudgetPlan {
        budget: 500_000,
        t: 1.0,
        every_pixel: Default::default(),
    }));
    tokio::spawn(ec2::run(
        Arc::new(RegionNamedEc2),
        assign,
        scene,
        budget,
        handle,
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while !reports.lock().unwrap().iter().any(|r| r.phase == "running") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the tile runs");
    let reports = reports.lock().unwrap();
    let running = reports.iter().find(|r| r.phase == "running").unwrap();
    assert_eq!(running.place.as_deref(), Some("EC2 in us-east-1"));
    assert!(reports
        .iter()
        .all(|r| r.place.as_deref().is_none_or(|p| !p.contains("i-example"))));
}

/// A running tile whose renderer stops answering on an instance that keeps running is
/// launched again after three silent checks in a row; a check it answers starts the count
/// again. Before, only the instance's state was checked and the tile stayed `running`.
struct SilentRendererEc2 {
    launches: std::sync::atomic::AtomicU64,
    /// The first instance's renderer: what each check finds, then silence from then on.
    first: std::sync::Mutex<std::collections::VecDeque<ec2::Liveness>>,
    checks: Arc<std::sync::atomic::AtomicUsize>,
    terminated: Arc<std::sync::Mutex<Vec<(String, usize)>>>,
}

#[async_trait::async_trait]
impl ec2::Ec2Driver for SilentRendererEc2 {
    async fn launch(&self, _tile: &str) -> Result<ec2::Launched, ec2::LaunchError> {
        let n = self
            .launches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(ec2::Launched {
            instance: format!("i-test-{n}"),
            frame_url: None,
            ipv6: None,
            ipv4: None,
        })
    }
    async fn ready(&self, _tile: &str, l: &ec2::Launched) -> anyhow::Result<ec2::Launched> {
        Ok(l.clone())
    }
    async fn terminate(&self, instance: &str) -> anyhow::Result<()> {
        let checks = self.checks.load(std::sync::atomic::Ordering::SeqCst);
        self.terminated
            .lock()
            .unwrap()
            .push((instance.to_string(), checks));
        Ok(())
    }
    async fn post_scene(
        &self,
        _tile: &str,
        _l: &ec2::Launched,
        _body: &fleet_core::protocol::RendererScene,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn post_budget(
        &self,
        _tile: &str,
        _l: &ec2::Launched,
        _body: &fleet_core::protocol::BudgetBody,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn health(&self, _tile: &str, _l: &ec2::Launched) -> anyhow::Result<serde_json::Value> {
        anyhow::bail!("no renderer")
    }
    async fn alive(&self, _tile: &str, l: &ec2::Launched) -> anyhow::Result<ec2::Liveness> {
        if l.instance != "i-test-0" {
            return Ok(ec2::Liveness::Alive);
        }
        self.checks
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(self
            .first
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| ec2::Liveness::Silent("connection refused".into())))
    }
    fn liveness_every(&self) -> Duration {
        Duration::from_millis(50)
    }
}

#[tokio::test]
async fn an_ec2_tile_whose_renderer_stops_answering_is_launched_again() {
    use ec2::Liveness::{Alive, Silent};
    let (handle, reports) = recording_handle();
    let checks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let terminated = Arc::new(std::sync::Mutex::new(Vec::new()));
    let silent = || Silent("connection refused".into());
    let driver: Arc<dyn ec2::Ec2Driver> = Arc::new(SilentRendererEc2 {
        launches: Default::default(),
        // Silent, answered, silent twice, answered, then silent from the sixth check on:
        // the third silent check in a row is the eighth.
        first: std::sync::Mutex::new(
            [silent(), Alive, silent(), silent(), Alive]
                .into_iter()
                .collect(),
        ),
        checks: checks.clone(),
        terminated: terminated.clone(),
    });
    let slot: fleet_core::protocol::AssignSlot = serde_json::from_value(json!({
        "id": "ec2-1", "sbdf": "", "generation": 1,
        "rect": {"x": 0.5, "y": 0.0, "w": 0.5, "h": 1.0}
    }))
    .unwrap();
    let (_assign_tx, assign_rx) = tokio::sync::watch::channel(vec![slot]);
    let (_scene_tx, scene_rx) = tokio::sync::watch::channel(None);
    let (_budget_tx, budget_rx) = tokio::sync::watch::channel(None);
    tokio::spawn(ec2::run(driver, assign_rx, scene_rx, budget_rx, handle));
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if reports
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.phase == "running" && r.vm.as_deref() == Some("i-test-1"))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the tile runs on a new instance after its renderer stopped answering");
    assert_eq!(
        terminated.lock().unwrap()[0],
        ("i-test-0".to_string(), 8),
        "relaunched after the third silent check in a row"
    );
    let reports = reports.lock().unwrap();
    let failed = reports
        .iter()
        .find(|r| r.phase == "failed")
        .expect("a failed report");
    assert!(
        failed
            .error
            .as_deref()
            .is_some_and(|e| e.contains("did not answer 3 checks") && e.contains("i-test-0")),
        "{failed:?}"
    );
}

/// The periodic store has queued the newest state and its write is still running when
/// the coordinator is stopped: shutdown must wait for that write, not report the state
/// written while it is not.
#[tokio::test]
async fn shutdown_waits_for_a_state_write_already_in_flight() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<store::StoreCmd>();
    let written = Arc::new(std::sync::Mutex::new(Vec::<usize>::new()));
    let w2 = written.clone();
    // A slow writer: each write takes 2 s, then it is recorded and acknowledged.
    tokio::spawn(async move {
        while let Some(cmd) = rx.recv().await {
            if let Some(b) = &cmd.bytes {
                tokio::time::sleep(Duration::from_secs(2)).await;
                w2.lock().unwrap().push(b.len());
            }
            if let Some(a) = cmd.ack {
                let _ = a.send(true);
            }
        }
    });
    let (handle, actor) = start(
        State::new(
            Config {
                light_interval_ms: 0,
                ..Config::default()
            },
            1_000,
        ),
        Some(tx),
        None,
        None,
        None,
        None,
    );
    // Let the first store tick (at start, an unchanged state) pass, then change the state.
    tokio::time::sleep(Duration::from_millis(100)).await;
    // Submitted, not applied: a receipt waits for the store, whose write is what is timed.
    handle
        .submit(Event::Intent {
            at: 0,
            viewer: "v-1".into(),
            client: Some("198.51.100.9".into()),
            id: "l-0".into(),
            name: "light".into(),
            args: light(0.0),
            check: None,
            secret: None,
        })
        .await
        .unwrap();
    // The next store tick (1 s) queues the write; stop while it is running.
    tokio::time::sleep(Duration::from_millis(1400)).await;
    assert!(
        written.lock().unwrap().is_empty(),
        "the write is still running"
    );
    handle.shutdown().await;
    // The queued write has finished. The directed camera moves the time of day every tick
    // while it flies, so the state may have changed since and shutdown writes it after.
    assert!(
        !written.lock().unwrap().is_empty(),
        "shutdown returned before the queued write finished"
    );
    tokio::time::timeout(Duration::from_secs(5), actor)
        .await
        .unwrap()
        .unwrap();
}

/// A state write that fails (here: its directory does not exist yet) is kept, and the next
/// command to the writer, a shutdown barrier that carries no state of its own, writes it.
/// Before, the writer dropped it and acknowledged the barrier with nothing written.
#[tokio::test]
async fn a_failed_state_write_is_kept_and_written_by_the_next_barrier() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("later").join("fleet.json");
    let tx = store::spawn_writer(path.clone());
    let mut s = State::new(Config::default(), 1_000);
    s.version = 7;
    let (ack, done) = tokio::sync::oneshot::channel();
    tx.send(store::StoreCmd {
        bytes: Some(Arc::new(serde_json::to_vec(&s).unwrap())),
        ack: Some(ack),
    })
    .unwrap();
    let first = done.await.unwrap();
    assert!(!first, "a failed write is acknowledged as not stored");
    assert!(store::load(&path).unwrap().is_none());
    std::fs::create_dir(dir.path().join("later")).unwrap();
    let (ack, done) = tokio::sync::oneshot::channel();
    tx.send(store::StoreCmd {
        bytes: None,
        ack: Some(ack),
    })
    .unwrap();
    let second = done.await.unwrap();
    let saved = store::load(&path)
        .unwrap()
        .expect("the barrier wrote the state that failed before");
    assert_eq!(saved.version, 7);
    assert!(second, "the retried write is acknowledged as stored");
}

/// A writer whose writes fail: shutdown asks again, and reports that the last state is not
/// stored rather than counting it stored. A write that succeeds on a later attempt is
/// reported stored.
///
/// The periodic store also writes a changed state, at start and once a second after, so the
/// writer counts shutdown's attempts plus any periodic write that lands between the intent
/// and the shutdown. Which store tick lands there used to depend on the scheduler (CI saw
/// `(false, 4)`). The clock is paused here, so it moves only when the test advances it:
/// the store tick at start is waited for before the intent, and between the intent and the
/// shutdown runs exactly the one store tick the test places, or none.
#[tokio::test(start_paused = true)]
async fn shutdown_reports_a_last_state_that_was_not_stored() {
    async fn run(fail_first: usize, store_tick_before_shutdown: bool) -> (bool, usize) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<store::StoreCmd>();
        // One message per command the writer has handled: whether it carried a state.
        let (seen_tx, mut seen) = tokio::sync::mpsc::unbounded_channel::<bool>();
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let a2 = attempts.clone();
        tokio::spawn(async move {
            let mut pending = false;
            let mut started = false;
            while let Some(cmd) = rx.recv().await {
                // The coordinator's own first write at start (it confirms that it owns the state)
                // is stored and not counted: this test is about the writes after it.
                if !started && cmd.bytes.is_some() {
                    started = true;
                    if let Some(a) = cmd.ack {
                        let _ = a.send(true);
                    }
                    continue;
                }
                let bytes = cmd.bytes.is_some();
                pending |= bytes;
                if pending {
                    let n = a2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    pending = n < fail_first;
                }
                if let Some(a) = cmd.ack {
                    let _ = a.send(!pending);
                }
                let _ = seen_tx.send(bytes);
            }
        });
        let (handle, actor) = start(
            State::new(
                Config {
                    light_interval_ms: 0,
                    ..Config::default()
                },
                1_000,
            ),
            Some(tx),
            None,
            None,
            None,
            None,
        );
        // The store tick at start finds the state unchanged and writes nothing.
        assert_eq!(seen.recv().await, Some(false));
        // Submitted, not applied: a receipt waits for a stored state, and these writes fail.
        handle
            .submit(Event::Intent {
                at: 0,
                viewer: "v-1".into(),
                client: Some("198.51.100.9".into()),
                id: "l-0".into(),
                name: "light".into(),
                args: light(0.0),
                check: None,
                secret: None,
            })
            .await
            .unwrap();
        if store_tick_before_shutdown {
            tokio::time::advance(Duration::from_secs(1)).await;
            assert_eq!(
                seen.recv().await,
                Some(true),
                "the store tick wrote the intent"
            );
        }
        let stored = handle.shutdown().await;
        tokio::time::timeout(Duration::from_secs(10), actor)
            .await
            .unwrap()
            .unwrap();
        (stored, attempts.load(std::sync::atomic::Ordering::SeqCst))
    }
    assert_eq!(run(usize::MAX, false).await, (false, 3));
    // The periodic store's failed write, then shutdown's three.
    assert_eq!(run(usize::MAX, true).await, (false, 4));
    assert_eq!(run(1, false).await, (true, 2));
    // The periodic store's write fails, and shutdown's first attempt stores it.
    assert_eq!(run(1, true).await, (true, 2));
}

/// A state write fails and the state then stays unchanged: the periodic store asks the
/// writer again on its next tick instead of leaving the state unwritten until the next
/// change or shutdown.
#[tokio::test]
async fn a_failed_state_write_is_retried_while_the_state_is_unchanged() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<store::StoreCmd>();
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let a2 = attempts.clone();
    // Fails its first write and stores every later one.
    tokio::spawn(async move {
        let mut pending = false;
        let mut started = false;
        while let Some(cmd) = rx.recv().await {
            // The coordinator's own first write at start (it confirms that it owns the state)
            // is stored and not counted: this test is about the writes after it.
            if !started && cmd.bytes.is_some() {
                started = true;
                if let Some(a) = cmd.ack {
                    let _ = a.send(true);
                }
                continue;
            }
            pending |= cmd.bytes.is_some();
            if pending {
                let n = a2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                pending = n == 0;
            }
            if let Some(a) = cmd.ack {
                let _ = a.send(!pending);
            }
        }
    });
    // The actor alone, on a clock that stands still and with no tick task, so nothing
    // changes the state after the intent below.
    let (snapshot, snapshot_rx) =
        tokio::sync::watch::channel(Arc::new(fcvm::fleet::coord::Snapshot::none()));
    let (ec2_layout, ec2_layout_rx) = tokio::sync::watch::channel(None);
    let state = State::new(
        Config {
            light_interval_ms: 0,
            ..Config::default()
        },
        1_000,
    );
    let outputs = fcvm::fleet::coord::Outputs {
        machines: Default::default(),
        minecraft_status: Default::default(),
        snapshot,
        ec2: tokio::sync::watch::channel(Vec::new()).0,
        lambda: tokio::sync::watch::channel(Vec::new()).0,
        ec2_layout,
        broadcast_layout: tokio::sync::watch::channel(None).0,
        power: tokio::sync::watch::channel(String::new()).0,
        starts_power: tokio::sync::watch::channel(String::new()).0,
        draining: Default::default(),
        hellos: Default::default(),
        scene: tokio::sync::watch::channel(None).0,
        budget: tokio::sync::watch::channel(None).0,
        zone: None,
        store: Some(tx),
        owned: tokio::sync::watch::channel(false).0,
    };
    let (cmds, cmds_rx) = tokio::sync::mpsc::channel(64);
    let actor = tokio::spawn(
        fcvm::fleet::coord::Actor::new(state, Default::default(), outputs, Box::new(|| 2_000))
            .run(cmds_rx),
    );
    let handle = Handle {
        cmds,
        snapshot: snapshot_rx,
        lambda: tokio::sync::watch::channel(Vec::new()).1,
        ec2_layout: ec2_layout_rx,
        broadcast_layout: tokio::sync::watch::channel(None).1,
        minecraft_status: Default::default(),
        machines: Default::default(),
    };
    let before = handle.snapshot.borrow().version;
    handle
        .submit(Event::Intent {
            at: 0,
            viewer: "v-1".into(),
            client: Some("198.51.100.9".into()),
            id: "l-0".into(),
            name: "light".into(),
            args: light(0.0),
            check: None,
            secret: None,
        })
        .await
        .unwrap();
    // The store ticks once a second: the first queues the state (and fails), a later one
    // retries it while the state stays as it is.
    tokio::time::timeout(Duration::from_secs(5), async {
        while attempts.load(std::sync::atomic::Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the failed write is retried before any change or shutdown");
    assert_eq!(
        handle.snapshot.borrow().version,
        before + 1,
        "only the intent changed the state"
    );
    assert!(handle.shutdown().await);
    tokio::time::timeout(Duration::from_secs(10), actor)
        .await
        .unwrap()
        .unwrap();
}

/// A tile whose instance never serves its renderer is terminated and launched again,
/// instead of staying failed until someone relaunches it.
struct NotReadyOnceEc2 {
    launches: std::sync::atomic::AtomicU64,
    terminated: Arc<std::sync::Mutex<Vec<String>>>,
    calls: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl ec2::Ec2Driver for NotReadyOnceEc2 {
    async fn launch(&self, _tile: &str) -> Result<ec2::Launched, ec2::LaunchError> {
        let n = self
            .launches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.calls.lock().unwrap().push("launch".into());
        Ok(ec2::Launched {
            instance: format!("i-test-{n}"),
            frame_url: None,
            ipv6: None,
            ipv4: None,
        })
    }
    async fn ready(&self, _tile: &str, l: &ec2::Launched) -> anyhow::Result<ec2::Launched> {
        if l.instance == "i-test-0" {
            anyhow::bail!("i-test-0 did not serve /health");
        }
        Ok(l.clone())
    }
    async fn terminate(&self, instance: &str) -> anyhow::Result<()> {
        self.terminated.lock().unwrap().push(instance.to_string());
        Ok(())
    }
    async fn post_scene(
        &self,
        _tile: &str,
        _l: &ec2::Launched,
        _body: &fleet_core::protocol::RendererScene,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn post_budget(
        &self,
        _tile: &str,
        _l: &ec2::Launched,
        _body: &fleet_core::protocol::BudgetBody,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn health(&self, _tile: &str, _l: &ec2::Launched) -> anyhow::Result<serde_json::Value> {
        anyhow::bail!("no renderer")
    }
    async fn sweep(&self) -> anyhow::Result<usize> {
        self.calls.lock().unwrap().push("sweep".into());
        Ok(0)
    }
}

#[tokio::test]
async fn an_ec2_tile_that_never_gets_ready_is_terminated_and_launched_again() {
    let config = Config {
        ec2_max: 1,
        max_tiles: 1,
        ..Config::default()
    };
    let terminated = Arc::new(std::sync::Mutex::new(Vec::new()));
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let driver: Arc<dyn ec2::Ec2Driver> = Arc::new(NotReadyOnceEc2 {
        launches: Default::default(),
        terminated: terminated.clone(),
        calls: calls.clone(),
    });
    let (handle, _actor) = start(
        State::new(config, now_ms()),
        None,
        Some(driver),
        None,
        None,
        None,
    );
    let mut agent = FakeAgent::connect(&handle, "gpu-a", 1);
    agent.assign().await;
    agent.report("slot-1", "running", 1);
    let mut snaps = handle.snapshot.clone();
    let s = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let v: Value = serde_json::from_str(snaps.borrow_and_update().text()).unwrap();
            let s = v["state"].clone();
            if s["tiles"][1]["phase"] == "running" {
                return s;
            }
            snaps.changed().await.unwrap();
        }
    })
    .await
    .expect("the tile runs after its first instance failed readiness");
    assert_eq!(s["tiles"][1]["vm"], "i-test-1");
    assert_eq!(*terminated.lock().unwrap(), vec!["i-test-0".to_string()]);
    // The EC2 side swept for instances an earlier coordinator left before it launched any.
    assert_eq!(
        calls.lock().unwrap()[..2],
        ["sweep".to_string(), "launch".to_string()]
    );
}

/// EC2 refuses capacity for the race's first three launches; the tile records how long it
/// waited, and the EC2 half's race time leaves that wait out.
struct ScarceEc2 {
    calls: std::sync::atomic::AtomicU64,
}

#[async_trait::async_trait]
impl ec2::Ec2Driver for ScarceEc2 {
    async fn launch(&self, _tile: &str) -> Result<ec2::Launched, ec2::LaunchError> {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if (1..=3).contains(&n) {
            return Err(ec2::LaunchError::NoCapacity("no spot capacity".into()));
        }
        Ok(ec2::Launched {
            instance: format!("i-test-{n}"),
            frame_url: None,
            ipv6: None,
            ipv4: None,
        })
    }
    async fn ready(&self, _tile: &str, l: &ec2::Launched) -> anyhow::Result<ec2::Launched> {
        Ok(l.clone())
    }
    async fn terminate(&self, _instance: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn post_scene(
        &self,
        _tile: &str,
        _l: &ec2::Launched,
        _body: &fleet_core::protocol::RendererScene,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn post_budget(
        &self,
        _tile: &str,
        _l: &ec2::Launched,
        _body: &fleet_core::protocol::BudgetBody,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn health(&self, _tile: &str, _l: &ec2::Launched) -> anyhow::Result<serde_json::Value> {
        anyhow::bail!("no renderer")
    }
    fn capacity_retry(&self) -> Duration {
        Duration::from_millis(300)
    }
}

#[tokio::test]
async fn an_ec2_capacity_wait_is_kept_out_of_the_race_time() {
    let config = Config {
        ec2_max: 1,
        max_tiles: 1,
        restart_cooldown_secs: 0,
        ..Config::default()
    };
    let driver: Arc<dyn ec2::Ec2Driver> = Arc::new(ScarceEc2 {
        calls: Default::default(),
    });
    let (handle, _actor) = start(
        State::new(config, now_ms()),
        None,
        Some(driver),
        None,
        None,
        None,
    );
    let mut agent = FakeAgent::connect(&handle, "gpu-a", 1);
    agent.assign().await;
    agent.report("slot-1", "running", 1);
    let snaps = handle.snapshot.clone();
    let state = |s: &Arc<fcvm::fleet::coord::Snapshot>| -> Value {
        serde_json::from_str::<Value>(s.text()).unwrap()["state"].clone()
    };
    let wait = |f: Box<dyn Fn(&Value) -> bool>| {
        let mut snaps = snaps.clone();
        async move {
            tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    let s = state(&snaps.borrow_and_update());
                    if f(&s) {
                        return s;
                    }
                    snaps.changed().await.unwrap();
                }
            })
            .await
            .expect("condition within 20 s")
        }
    };
    wait(Box::new(|s| s["tiles"][1]["phase"] == "running")).await;
    let r = handle
        .apply(Event::Intent {
            at: 0,
            viewer: "v-1".into(),
            client: Some("198.51.100.9".into()),
            id: "race".into(),
            name: "restart_now".into(),
            args: json!({}),
            check: None,
            secret: None,
        })
        .await
        .unwrap();
    assert_eq!(r.outcome, fleet_core::state::Outcome::Committed);
    agent.report("slot-1", "running", 2);
    let s = wait(Box::new(|s| s["races"][0]["ec2"]["done_at"].is_u64())).await;
    let race = &s["races"][0];
    let h = &race["ec2"];
    let wait_ms = h["capacity_wait_ms"].as_u64().unwrap();
    assert!(
        wait_ms >= 900,
        "three 300 ms capacity retries, got {wait_ms} ms"
    );
    let wall = h["done_at"].as_u64().unwrap() - race["started_at"].as_u64().unwrap();
    let time = h["time_ms"].as_u64().unwrap();
    assert!(
        time + wait_ms <= wall + 5 && time < 900,
        "the race time {time} ms must leave out the {wait_ms} ms wait (click to frame {wall} ms)"
    );
    assert_eq!(s["scoreboard"]["ec2"]["last_capacity_wait_ms"], wait_ms);
}

/// An agent's quarantine report is acknowledged (`quarantine_stored`) only once a state write
/// that holds the quarantine is stored: while writes fail the agent hears nothing and keeps
/// replaying it, so a coordinator that crashes before its write cannot forget the GPU.
#[tokio::test]
async fn a_quarantine_is_acknowledged_once_a_stored_state_holds_it() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<store::StoreCmd>();
    let failing = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let stored = Arc::new(std::sync::Mutex::new(None::<Arc<Vec<u8>>>));
    let (f2, s2) = (failing.clone(), stored.clone());
    // A store that keeps an unwritten state, as the real writers do, and fails while told to.
    tokio::spawn(async move {
        let mut pending: Option<Arc<Vec<u8>>> = None;
        while let Some(cmd) = rx.recv().await {
            if cmd.bytes.is_some() {
                pending = cmd.bytes;
            }
            if pending.is_some() && !f2.load(std::sync::atomic::Ordering::SeqCst) {
                *s2.lock().unwrap() = pending.take();
            }
            if let Some(a) = cmd.ack {
                let _ = a.send(pending.is_none());
            }
        }
    });
    let (handle, _actor) = start(
        State::new(Config::default(), now_ms()),
        Some(tx),
        None,
        None,
        None,
        None,
    );
    let mut agent = FakeAgent::connect(&handle, "gpu-a", 2);
    agent.assign().await;
    agent
        .to_coord
        .send(AgentMsg::Quarantine {
            slot: "slot-1".into(),
            sbdf: "0000:01:00.0".into(),
            error: "GPU 0000:01:00.0 did not reset".into(),
            report: Some("report-1".into()),
            gone: false,
        })
        .unwrap();
    // The next acknowledgement within `secs`, if any.
    async fn ack(agent: &mut FakeAgent, secs: u64) -> Option<(String, Option<String>)> {
        tokio::time::timeout(Duration::from_secs(secs), async {
            loop {
                if let CoordMsg::QuarantineStored { sbdf, report } = agent.next().await {
                    return (sbdf, report);
                }
            }
        })
        .await
        .ok()
    }
    // The store ticks once a second: three ticks pass with every write failing.
    assert_eq!(
        ack(&mut agent, 3).await,
        None,
        "a quarantine no stored state holds was acknowledged"
    );
    failing.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        ack(&mut agent, 5).await,
        Some(("0000:01:00.0".to_string(), Some("report-1".to_string()))),
        "the quarantine is acknowledged once a write holding it is stored"
    );
    let bytes = stored.lock().unwrap().clone().expect("a stored state");
    let state: State = serde_json::from_slice(&bytes).unwrap();
    assert!(
        state
            .fleet
            .quarantined
            .contains_key(&fleet_core::state::gpu_key("gpu-a", "0000:01:00.0")),
        "the stored state holds the quarantine"
    );
}

/// A GPU the agent quarantines leaves the wall (a standby GPU takes its place) and comes
/// back only when an operator releases it through the admin endpoint. Restores count in
/// the snapshot.
#[tokio::test]
async fn a_quarantined_gpu_returns_only_by_the_operator() {
    let config = Config {
        max_tiles: 1,
        ..Config::default()
    };
    let (handle, _actor) = start(State::new(config, now_ms()), None, None, None, None, None);
    let admin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_url = format!("http://{}", admin.local_addr().unwrap());
    let h = handle.clone();
    tokio::spawn(async move {
        axum::serve(admin, fcvm::fleet::coord::admin_router(h))
            .await
            .unwrap()
    });
    let mut agent = FakeAgent::connect(&handle, "gpu-a", 2);
    let slots = agent.assign().await;
    assert!(slots[1].standby && slots[1].rect.is_none(), "{slots:?}");
    assert!(!slots[0].standby && slots[0].rect.is_some());
    agent.report("slot-1", "running", 1);
    agent
        .to_coord
        .send(AgentMsg::Quarantine {
            slot: "slot-1".into(),
            sbdf: "0000:01:00.0".into(),
            error: "GPU 0000:01:00.0 did not reset".into(),
            report: Some("report-1".into()),
            gone: false,
        })
        .unwrap();
    let slots = loop {
        let slots = agent.assign().await;
        if slots.len() == 1 {
            break slots;
        }
    };
    assert_eq!(slots[0].id, "slot-2");
    assert!(!slots[0].standby && slots[0].rect.is_some(), "{slots:?}");
    let snap = |h: &Handle| -> Value {
        serde_json::from_str::<Value>(h.snapshot.borrow().text()).unwrap()["state"].clone()
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while snap(&handle)["failures"][0]["kind"] != "gpu_quarantined" {
        assert!(std::time::Instant::now() < deadline, "{}", snap(&handle));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(snap(&handle)["counters"]["restores"], 1);
    let r = fcvm::tls_provider::client_builder()
        .build()
        .expect("http client")
        .post(format!("{admin_url}/quarantine/release"))
        .json(&json!({"host": "gpu-a", "sbdf": "0000:01:00.0"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let slots = loop {
        let slots = agent.assign().await;
        if slots.len() == 2 {
            break slots;
        }
    };
    assert_eq!(slots[0].id, "slot-1");
    assert!(slots[0].rect.is_some() && slots[1].standby, "{slots:?}");
}

/// An agent that did not hear its quarantine was stored replays it on its next connection.
/// When an operator released the GPU meanwhile, the replay of that same report is
/// acknowledged and changes nothing: the release stands. A new report for the GPU (it failed
/// again) quarantines it.
#[tokio::test]
async fn a_replayed_quarantine_does_not_undo_an_operators_release() {
    let config = Config {
        max_tiles: 1,
        ..Config::default()
    };
    let (handle, _actor) = start(State::new(config, now_ms()), None, None, None, None, None);
    let mut agent = FakeAgent::connect(&handle, "gpu-a", 2);
    agent.assign().await;
    let quarantine = |report: &str| AgentMsg::Quarantine {
        slot: "slot-1".into(),
        sbdf: "0000:01:00.0".into(),
        error: "GPU 0000:01:00.0 did not reset".into(),
        report: Some(report.into()),
        gone: false,
    };
    // Read until the acknowledgement of `report`, returning the last assignment seen.
    async fn acked(agent: &mut FakeAgent, report: &str, mut slots: usize) -> usize {
        loop {
            match agent.next().await {
                CoordMsg::Assign { slots: s, .. } => slots = s.len(),
                CoordMsg::QuarantineStored {
                    report: Some(r), ..
                } if r == report => return slots,
                _ => {}
            }
        }
    }
    agent.to_coord.send(quarantine("report-1")).unwrap();
    assert_eq!(acked(&mut agent, "report-1", 2).await, 1, "quarantined");
    handle
        .send(Event::ReleaseQuarantine {
            at: 0,
            host: "gpu-a".into(),
            sbdf: "0000:01:00.0".into(),
        })
        .await;
    loop {
        if agent.assign().await.len() == 2 {
            break;
        }
    }
    let quarantined = |h: &Handle| -> bool {
        let v: Value = serde_json::from_str(h.snapshot.borrow().text()).unwrap();
        v["state"]["failures"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["kind"] == "gpu_quarantined")
    };
    // The replay of the released report.
    agent.to_coord.send(quarantine("report-1")).unwrap();
    assert_eq!(
        acked(&mut agent, "report-1", 2).await,
        2,
        "the replay of a released report took the GPU out again"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!quarantined(&handle), "the release stands");
    // The GPU fails again: a new report quarantines it.
    agent.to_coord.send(quarantine("report-2")).unwrap();
    assert_eq!(acked(&mut agent, "report-2", 2).await, 1, "a new failure");
}

/// The coordinator's host launcher over `fake` in `regions`, polling every 50 ms.
fn host_config(
    fake: &Arc<fcvm::fleet::coord::hosts::FakeHosts>,
    regions: &[&str],
    awake_hosts: u32,
    on_demand_max: u32,
) -> fcvm::fleet::coord::hosts::HostConfig {
    fcvm::fleet::coord::hosts::HostConfig {
        class: fcvm::fleet::coord::hosts::HostClass::Gpu,
        driver: fake.clone(),
        regions: regions.iter().map(|r| r.to_string()).collect(),
        awake_hosts,
        spread: fcvm::fleet::coord::hosts::HostSpread::None,
        on_demand_max,
        poll: Duration::from_millis(50),
        liveness: Duration::from_millis(100),
        capacity_retry: Duration::from_millis(300),
        lost_launch_ttl: Duration::from_secs(60),
        agent_deadline: Some(Duration::from_secs(300)),
        console_probe: None,
        hello_failures: Default::default(),
    }
}

/// Pages mode's host group over `fake` in `region`, polling every 50 ms: one host while the
/// fleet is awake, at most one of it on demand (as `fleet coord` builds it).
fn renders_config(
    fake: &Arc<fcvm::fleet::coord::hosts::FakeHosts>,
    region: &str,
) -> fcvm::fleet::coord::hosts::HostConfig {
    fcvm::fleet::coord::hosts::HostConfig {
        class: fcvm::fleet::coord::hosts::HostClass::Renders,
        agent_deadline: None,
        ..host_config(fake, &[region], 1, 1)
    }
}

/// Pages mode's hosts in memory, as a second group's driver lists them. Its instance ids
/// (`i-0f...`) are none of the GPU hosts' fake's (`i-00...`), so a test sees whose instance a
/// notice or an agent names.
fn renders_fake() -> Arc<fcvm::fleet::coord::hosts::FakeHosts> {
    Arc::new(fcvm::fleet::coord::hosts::FakeHosts::numbered_from(
        0xf << 60,
    ))
}

/// A coordinator with the GPU hosts' group over `gpu` and pages mode's host group over
/// `renders`.
fn start_two_groups(
    state: State,
    store: Option<store::StoreTx>,
    gpu: fcvm::fleet::coord::hosts::HostConfig,
    renders: fcvm::fleet::coord::hosts::HostConfig,
) -> (Handle, tokio::task::JoinHandle<()>) {
    fcvm::fleet::coord::start_with_groups(
        state,
        store,
        None,
        None,
        None,
        vec![gpu, renders],
        None,
        Default::default(),
    )
}

/// Serves the page for `handle` and connects one viewer to it.
async fn page_viewer(handle: &Handle) -> Viewer {
    Viewer::connect(&page_url(handle).await).await
}

/// A `/live` listener on `handle` with the page's settings, by its URL.
async fn page_url(handle: &Handle) -> String {
    page_url_with(handle, Arc::new(admission::Gate::open())).await
}

async fn page_url_with(handle: &Handle, gate: Arc<admission::Gate>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/live", listener.local_addr().unwrap());
    let cfg = live::LiveConfig {
        checker: allow_all(),
        allowed_origins: vec![],
        verifier: Arc::new(turnstile::Off),
        trust_cf_connecting_ip: false,
        access_viewer_address: false,
        proof: Arc::new(turnstile::NoProof),
        turnstile_site_key: None,
        poster: Arc::new(poster::Poster::default()),
        gate,
        sockets: live::SocketCaps::default(),
        access: None,
        agent_identity: None,
        commit: None,
    };
    let h = handle.clone();
    tokio::spawn(async move { live::serve(listener, h, cfg).await.unwrap() });
    url
}

/// A join with `?unless_asleep` wakes nothing: a sleeping fleet refuses it and closes the
/// socket with 4000, keeping no seat for it; an awake one takes it. A plain join still wakes
/// the fleet.
#[tokio::test]
async fn a_join_that_asks_not_to_wake_is_refused_by_a_sleeping_fleet() {
    let config = Config {
        power_managed: true,
        idle_scale_down_secs: 600,
        sleep_without_new_viewer_secs: 1,
        ..Config::default()
    };
    let (handle, _actor) = start(State::new(config, now_ms()), None, None, None, None, None);
    let mut gate = admission::Gate::open();
    gate.seats = admission::Seats::new(Some(500));
    let gate = Arc::new(gate);
    let url = page_url_with(&handle, gate.clone()).await;
    let unless_asleep = format!("{url}?unless_asleep=1");
    // Awake: joined like any viewer.
    let mut awake = Viewer::connect(&unless_asleep).await;
    awake.message("admission").await;
    awake.until(|s| s["viewers"]["active"] == 1).await;
    let asleep = awake
        .until(|s| s["fleet"]["power"]["state"] == "asleep")
        .await;
    let arrived = asleep["fleet"]["power"]["last_arrival_at"].clone();
    // Asleep: refused before any admission, and the refusal wakes nothing.
    let (mut ws, _) = fcvm::tls_provider::ws_connect(&unless_asleep)
        .await
        .unwrap();
    ws.send(Message::Text(
        json!({"type": "seat", "ticket": null}).to_string().into(),
    ))
    .await
    .unwrap();
    let code = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Close(frame))) => {
                    break frame.map(|f| u16::from(f.code));
                }
                Some(Ok(Message::Text(t))) => {
                    let m: Value = serde_json::from_str(&t).unwrap();
                    assert_ne!(m["type"], "admission", "a sleeping fleet admitted it");
                }
                other => panic!("no close frame: {other:?}"),
            }
        }
    })
    .await
    .expect("the refused connection was not closed");
    assert_eq!(code, Some(4000));
    // The awake viewer's seat alone: the refused one's is not held for a reconnect.
    assert_eq!(gate.seats.held(std::time::Instant::now()), 1);
    let s = published(&handle);
    assert_eq!(s["fleet"]["power"]["state"], "asleep", "{s}");
    assert_eq!(s["fleet"]["power"]["last_arrival_at"], arrived);
    assert_eq!(s["viewers"]["active"], 1, "{}", s["viewers"]);
    // A plain join is an arrival, and the fleet wakes.
    let mut plain = Viewer::connect(&url).await;
    plain.message("admission").await;
    plain
        .until(|s| s["fleet"]["power"]["state"] != "asleep")
        .await;
}

/// The code `ws` is closed with, having been sent no seat.
async fn close_code_without_a_seat(ws: &mut Ws) -> Option<u16> {
    tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Close(frame))) => break frame.map(|f| u16::from(f.code)),
                Some(Ok(Message::Text(t))) => {
                    let m: Value = serde_json::from_str(&t).unwrap();
                    assert!(
                        m["type"] != "admission" || !m["seat"].is_string(),
                        "a sleeping fleet seated it: {m}"
                    );
                }
                other => panic!("no close frame: {other:?}"),
            }
        }
    })
    .await
    .expect("the refused connection was not closed")
}

/// A coordinator whose fleet sleeps a second after its last arrival.
async fn sleepy_coordinator(o: Opts) -> Coord {
    coordinator_with(Opts {
        config: Config {
            power_managed: true,
            idle_scale_down_secs: 600,
            sleep_without_new_viewer_secs: 1,
            ..Config::default()
        },
        ..o
    })
    .await
}

/// A refused join changes no seat: not the one a hidden or closed tab of the same browser
/// is keeping, which admitting the new connection to a full room would have evicted.
#[tokio::test]
async fn a_refused_join_leaves_the_browsers_idle_seat_held() {
    let gate = test_gate(2, Duration::from_secs(600));
    let c = sleepy_coordinator(Opts {
        gate: Some(gate.clone()),
        ..Opts::default()
    })
    .await;
    let ip = "203.0.113.7";
    let mut watcher = Viewer::connect_tab(&c.url, ip, "watcher-browser-0001", false).await;
    watcher.message("admission").await;
    let mut tab = Viewer::connect_tab(&c.url, ip, "tester-browser-0001", false).await;
    let ticket = tab.message("admission").await["seat"]
        .as_str()
        .expect("a seat")
        .to_string();
    watcher.until(|s| s["viewers"]["active"] == 2).await;
    drop(tab);
    watcher
        .until(|s| s["viewers"]["active"] == 1 && s["fleet"]["power"]["state"] == "asleep")
        .await;
    assert_eq!(gate.seats.held(Instant::now()), 2, "the room is full");

    let mut next = Viewer::connect_raw(&format!("{}?unless_asleep=1", c.url), Some(ip)).await;
    next.send(json!({"type": "seat", "ticket": null, "browser": "tester-browser-0001"}))
        .await;
    assert_eq!(close_code_without_a_seat(&mut next.ws).await, Some(4000));
    assert!(
        gate.seats.holds(&ticket, Instant::now()),
        "the refused connection took the idle tab's seat"
    );
    assert_eq!(gate.seats.held(Instant::now()), 2);
}

/// A connection that joins through `verify` is refused like any other: closed with 4000.
#[tokio::test]
async fn a_join_refused_after_verify_closes_with_the_asleep_code() {
    let c = sleepy_coordinator(Opts {
        verifier: turnstile_fake(),
        site_key: Some("site-key-for-tests".into()),
        ..Opts::default()
    })
    .await;
    let mut a = Viewer::connect(&format!("{}?unless_asleep=1", c.url)).await;
    a.until(|s| s["fleet"]["power"]["state"] == "asleep").await;
    a.send(json!({"type": "verify", "token": "good"})).await;
    assert_eq!(close_code_without_a_seat(&mut a.ws).await, Some(4000));
    let s = published(&c.handle);
    assert_eq!(s["fleet"]["power"]["state"], "asleep", "{s}");
    assert_eq!(s["viewers"]["active"], 0, "{}", s["viewers"]);
}

/// Connected pages alone do not keep the fleet awake: with no new viewer for
/// `sleep_without_new_viewer_secs` it sleeps under them. A page that reconnects with its
/// seat ticket, or says it is returning, joins without waking it; a connected page's `wake`
/// wakes it and starts the limit again, and so does a new page.
#[tokio::test]
async fn connected_pages_with_no_new_viewer_let_the_fleet_sleep() {
    let config = Config {
        power_managed: true,
        idle_scale_down_secs: 600,
        sleep_without_new_viewer_secs: 1,
        ..Config::default()
    };
    let (handle, _actor) = start(State::new(config, now_ms()), None, None, None, None, None);
    let url = page_url(&handle).await;
    let mut v = Viewer::connect(&url).await;
    let ticket = v.message("admission").await["seat"]
        .as_str()
        .expect("a seat ticket")
        .to_string();
    let joined = v.until(|s| s["viewers"]["active"] == 1).await;
    let arrived = joined["fleet"]["power"]["last_arrival_at"]
        .as_u64()
        .unwrap();
    assert_eq!(
        joined["fleet"]["power"]["sleep_without_arrival_at"],
        arrived + 1000
    );
    let asleep = v.until(|s| s["fleet"]["power"]["state"] == "asleep").await;
    assert_eq!(
        asleep["viewers"]["active"], 1,
        "asleep under a visible page"
    );
    // The same page back with its ticket: joined, still asleep, no arrival.
    let _back = Viewer::connect_with_seat(&url, &ticket).await;
    let s = v.until(|s| s["viewers"]["active"] == 2).await;
    assert_eq!(s["fleet"]["power"]["state"], "asleep", "{s}");
    assert_eq!(s["fleet"]["power"]["last_arrival_at"], arrived);
    // A page with no ticket that says it connected before: the same.
    let mut returning = Viewer::connect_raw(&url, None).await;
    returning
        .send(json!({"type": "seat", "ticket": null, "returning": true}))
        .await;
    let s = v.until(|s| s["viewers"]["active"] == 3).await;
    assert_eq!(s["fleet"]["power"]["state"], "asleep", "{s}");
    assert_eq!(s["fleet"]["power"]["last_arrival_at"], arrived);
    // The Wake button: an arrival, and the fleet wakes.
    v.intent("w1", "wake", json!({})).await;
    assert_eq!(v.receipt("w1").await["outcome"], "committed");
    let s = v.until(|s| s["fleet"]["power"]["state"] != "asleep").await;
    let woke = s["fleet"]["power"]["last_arrival_at"].as_u64().unwrap();
    assert!(woke > arrived, "{s}");
    assert_eq!(s["fleet"]["power"]["woke_at"].as_u64(), Some(woke));
    // Asleep again after the limit; a new page wakes it.
    v.until(|s| s["fleet"]["power"]["state"] == "asleep").await;
    let _new = Viewer::connect(&url).await;
    let s = v.until(|s| s["fleet"]["power"]["state"] != "asleep").await;
    assert_eq!(s["viewers"]["active"], 4, "{s}");
    assert!(s["fleet"]["power"]["last_arrival_at"].as_u64().unwrap() > woke);
}

/// Waits until `cond` holds for `fake`, or fails with its calls.
async fn until_hosts(
    fake: &Arc<fcvm::fleet::coord::hosts::FakeHosts>,
    what: &str,
    cond: impl Fn(&fcvm::fleet::coord::hosts::FakeHosts) -> bool,
) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !cond(fake) {
        assert!(
            std::time::Instant::now() < deadline,
            "{what}: calls {:?}",
            fake.calls()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The launch calls `fake` received, in order.
fn launches(fake: &fcvm::fleet::coord::hosts::FakeHosts) -> Vec<String> {
    fake.calls()
        .into_iter()
        .filter(|c| c.starts_with("launch "))
        .collect()
}

/// The coordinator launches the GPU hosts itself, spot first: awake at start it launches
/// the awake capacity, with no active viewer it terminates every host, and a viewer's
/// visible page launches them again. While it wakes, the hosts show in the snapshot.
/// Pages mode's host is a second group on the same power state: one while awake, launched
/// with the GPU hosts, none asleep, and never in the wake's record of GPU hosts.
#[tokio::test]
async fn no_active_viewer_terminates_the_gpu_hosts_and_one_launches_them() {
    use fcvm::fleet::coord::hosts::FakeHosts;
    let config = Config {
        power_managed: true,
        idle_scale_down_secs: 1,
        ..Config::default()
    };
    let fake = Arc::new(FakeHosts::default());
    let renders = renders_fake();
    let (handle, _actor) = start_two_groups(
        State::new(config, now_ms()),
        None,
        host_config(&fake, &["us-east-1"], 2, 8),
        renders_config(&renders, "us-east-2"),
    );
    let mut v = page_viewer(&handle).await;
    v.until(|s| s["viewers"]["active"] == 1).await;
    until_hosts(&fake, "awake at start", |f| {
        f.present("us-east-1").len() == 2
    })
    .await;
    until_hosts(&renders, "the renders host awake at start", |f| {
        f.present("us-east-2").len() == 1
    })
    .await;
    assert_eq!(launches(&fake), vec!["launch us-east-1 spot 2"]);
    assert_eq!(launches(&renders), vec!["launch us-east-2 spot 1"]);
    v.send(json!({"type": "visibility", "visible": false}))
        .await;
    v.until(|s| s["fleet"]["power"]["state"] == "asleep").await;
    // Sleep leaves nothing of either group running.
    until_hosts(&fake, "asleep", |f| f.present("us-east-1").is_empty()).await;
    until_hosts(&renders, "the renders host asleep", |f| {
        f.present("us-east-2").is_empty()
    })
    .await;
    v.send(json!({"type": "visibility", "visible": true})).await;
    let s = v
        .until(|s| {
            s["fleet"]["power"]["state"] == "waking"
                && s["fleet"]["power"]["hosts"]
                    .as_array()
                    .is_some_and(|h| h.len() == 2)
        })
        .await;
    for h in s["fleet"]["power"]["hosts"].as_array().unwrap() {
        assert!(h["host"].as_str().unwrap().starts_with("i-"), "{s}");
        assert_eq!(h["phases"][0]["phase"], "instance_pending", "{s}");
    }
    assert_eq!(
        launches(&fake),
        vec!["launch us-east-1 spot 2", "launch us-east-1 spot 2"]
    );
    until_hosts(&renders, "the renders host woken", |f| {
        f.present("us-east-2").len() == 1
    })
    .await;
    assert_eq!(
        launches(&renders),
        vec!["launch us-east-2 spot 1", "launch us-east-2 spot 1"]
    );
    // Its instance is not one of the wake's GPU hosts, while the wake runs or after.
    let renders_id = renders.present("us-east-2")[0].id.clone();
    let end = tokio::time::Instant::now() + Duration::from_millis(500);
    while tokio::time::timeout_at(end, v.recv()).await.is_ok() {}
    for (version, s) in &v.snapshots {
        let hosts = s["fleet"]["power"]["hosts"].as_array();
        assert!(
            hosts.is_none_or(|h| h.iter().all(|h| h["host"] != renders_id.as_str())),
            "snapshot {version} records the renders host in the wake: {}",
            s["fleet"]["power"]
        );
    }
}

/// A spot request EC2 refuses for capacity is followed by the on-demand request in the
/// same pass: no list or wait comes between them (the Auto Scaling path waited for a failed
/// activity, then for the next poll). The next wake asks spot first again.
#[tokio::test]
async fn a_refused_spot_launch_launches_on_demand_in_the_same_pass() {
    use fcvm::fleet::coord::hosts::{FakeHosts, Market};
    let config = Config {
        power_managed: true,
        idle_scale_down_secs: 1,
        ..Config::default()
    };
    let fake = Arc::new(FakeHosts::default());
    fake.capacity
        .lock()
        .unwrap()
        .insert(("us-east-1".into(), Market::Spot), 0);
    let (handle, _actor) = start(
        State::new(config, now_ms()),
        None,
        None,
        None,
        Some(host_config(&fake, &["us-east-1"], 1, 8)),
        None,
    );
    let mut v = page_viewer(&handle).await;
    v.until(|s| s["viewers"]["active"] == 1).await;
    until_hosts(&fake, "on-demand host", |f| {
        f.present("us-east-1").len() == 1
    })
    .await;
    let calls = fake.calls();
    let spot = calls
        .iter()
        .position(|c| c == "launch us-east-1 spot 1")
        .expect("spot asked first");
    assert_eq!(
        calls[spot + 1],
        "launch us-east-1 on-demand 1",
        "the on-demand launch did not follow the refusal at once: {calls:?}"
    );
    assert_eq!(fake.present("us-east-1")[0].market, Market::OnDemand);
    // Running: nothing more is launched.
    fake.set_state("us-east-1", "pending", "running");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(launches(&fake).len(), 2, "{:?}", fake.calls());
    // Sleep, then wake with spot capacity: spot first again, no on-demand.
    v.send(json!({"type": "visibility", "visible": false}))
        .await;
    v.until(|s| s["fleet"]["power"]["state"] == "asleep").await;
    until_hosts(&fake, "asleep", |f| f.present("us-east-1").is_empty()).await;
    fake.capacity.lock().unwrap().clear();
    v.send(json!({"type": "visibility", "visible": true})).await;
    until_hosts(&fake, "spot host", |f| f.present("us-east-1").len() == 1).await;
    assert_eq!(
        launches(&fake)[2..],
        ["launch us-east-1 spot 1".to_string()]
    );
}

/// A launch the account's quota refuses keeps the coordinator's `scale` failure up for as
/// long as the region stays short, through the polls between launch attempts (every 50 ms
/// here, against a 300 ms capacity retry; 2 s against 10 s in production). A poll that asks
/// EC2 nothing must not report the region healthy. Once the quota allows the launch, the
/// failure clears.
#[tokio::test]
async fn a_quota_refused_launch_stays_degraded_between_attempts() {
    use fcvm::fleet::coord::hosts::{FakeHosts, Market};
    let config = Config {
        power_managed: true,
        idle_scale_down_secs: 600,
        ..Config::default()
    };
    let fake = Arc::new(FakeHosts::default());
    for m in [Market::Spot, Market::OnDemand] {
        fake.capacity
            .lock()
            .unwrap()
            .insert(("us-east-1".into(), m), 0);
    }
    fake.refusal.lock().unwrap().insert(
        Market::OnDemand,
        "VcpuLimitExceeded: your current vCPU limit of 384".into(),
    );
    let (handle, _actor) = start(
        State::new(config, now_ms()),
        None,
        None,
        None,
        Some(host_config(&fake, &["us-east-1"], 1, 8)),
        None,
    );
    let scale = |s: &Value| {
        s["failures"].as_array().is_some_and(|f| {
            f.iter()
                .any(|f| f["kind"] == "coordinator_degraded" && f["component"] == "scale")
        })
    };
    let mut v = page_viewer(&handle).await;
    let first = v.until(scale).await;
    let reason = first["failures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["component"] == "scale")
        .unwrap()["reason"]
        .clone();
    assert!(
        reason.as_str().unwrap().contains("VcpuLimitExceeded"),
        "{reason}"
    );
    let since = v.latest().0;
    let asked = launches(&fake).len();
    // Five capacity retries, with about thirty polls between them.
    let end = tokio::time::Instant::now() + Duration::from_millis(1500);
    while tokio::time::timeout_at(end, v.recv()).await.is_ok() {}
    assert!(
        launches(&fake).len() >= asked + 4,
        "the launch was not asked again: {:?}",
        fake.calls()
    );
    for (version, s) in v.snapshots.range(since..) {
        assert!(
            scale(s),
            "snapshot {version} dropped the quota failure while the region was short: {}",
            s["failures"]
        );
    }
    // The quota allows the launch: the host comes and the failure goes.
    fake.capacity.lock().unwrap().clear();
    fake.refusal.lock().unwrap().clear();
    until_hosts(&fake, "the launch the quota allows", |f| {
        f.present("us-east-1").len() == 1
    })
    .await;
    v.until(|s| !scale(s)).await;
}

/// The fleet never runs more on-demand hosts than the cap, all regions together: with
/// spot refused in two regions, two hosts wanted and a cap of 1, the first region gets one
/// on-demand host and the other host waits for capacity (spot asked again in both regions,
/// never on demand).
#[tokio::test]
async fn on_demand_hosts_stay_within_the_cap_across_regions() {
    use fcvm::fleet::coord::hosts::{FakeHosts, Market};
    let fake = Arc::new(FakeHosts::default());
    for r in ["us-east-1", "us-east-2"] {
        fake.capacity
            .lock()
            .unwrap()
            .insert((r.into(), Market::Spot), 0);
    }
    let (_handle, _actor) = start(
        State::new(Config::default(), now_ms()),
        None,
        None,
        None,
        Some(host_config(&fake, &["us-east-1", "us-east-2"], 2, 1)),
        None,
    );
    until_hosts(&fake, "one on-demand host", |f| {
        f.present("us-east-1").len() + f.present("us-east-2").len() == 1
    })
    .await;
    // Past several capacity retries.
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let od: Vec<String> = launches(&fake)
        .into_iter()
        .filter(|c| c.contains("on-demand"))
        .collect();
    assert_eq!(od, ["launch us-east-1 on-demand 1"], "{:?}", fake.calls());
    assert_eq!(fake.present("us-east-1").len(), 1);
    assert!(fake.present("us-east-2").is_empty());
    for r in ["us-east-1", "us-east-2"] {
        assert!(
            launches(&fake)
                .iter()
                .filter(|c| c.starts_with(&format!("launch {r} spot")))
                .count()
                >= 2,
            "{r} was not asked for spot again: {:?}",
            fake.calls()
        );
    }
}

/// A region that cannot be listed leaves the fleet's on-demand hosts uncounted, so no region
/// falls back to on demand until it can be: the cap fails closed.
#[tokio::test]
async fn an_uncounted_region_holds_back_the_on_demand_fallback() {
    use fcvm::fleet::coord::hosts::{FakeHosts, Market};
    let fake = Arc::new(FakeHosts::default());
    for r in ["us-east-1", "us-east-2"] {
        fake.capacity
            .lock()
            .unwrap()
            .insert((r.into(), Market::Spot), 0);
    }
    fake.fail_lists
        .lock()
        .unwrap()
        .insert("us-east-2".into(), 3);
    let (_handle, _actor) = start(
        State::new(Config::default(), now_ms()),
        None,
        None,
        None,
        Some(host_config(&fake, &["us-east-1", "us-east-2"], 1, 8)),
        None,
    );
    until_hosts(&fake, "the on-demand host", |f| {
        f.fail_lists.lock().unwrap()["us-east-2"] == 0 && !f.present("us-east-1").is_empty()
    })
    .await;
    let calls = fake.calls();
    let first_od = calls
        .iter()
        .position(|c| c == "launch us-east-1 on-demand 1")
        .expect("on demand once both regions are counted");
    let listed_ok = calls
        .iter()
        .enumerate()
        .filter(|(_, c)| *c == "list us-east-2")
        .map(|(i, _)| i)
        .nth(3)
        .expect("a fourth list of us-east-2");
    assert!(
        first_od > listed_ok,
        "on demand launched while us-east-2 was uncounted: {calls:?}"
    );
}

/// A host that is reclaimed (spot) or terminated while the fleet is awake is replaced.
#[tokio::test]
async fn a_reclaimed_host_is_replaced() {
    use fcvm::fleet::coord::hosts::FakeHosts;
    let fake = Arc::new(FakeHosts::default());
    *fake.launch_state.lock().unwrap() = Some("running".into());
    let (_handle, _actor) = start(
        State::new(Config::default(), now_ms()),
        None,
        None,
        None,
        Some(host_config(&fake, &["us-east-1"], 1, 8)),
        None,
    );
    until_hosts(&fake, "first host", |f| f.present("us-east-1").len() == 1).await;
    fake.set_state("us-east-1", "running", "terminated");
    until_hosts(&fake, "replacement", |f| f.present("us-east-1").len() == 1).await;
    assert_eq!(launches(&fake).len(), 2, "{:?}", fake.calls());
}

/// A launch whose answer is lost (EC2 launched, the reply never came) is asked again with
/// the same token, so EC2 answers with the instance it launched and no second host starts,
/// although no list names the first one yet.
#[tokio::test]
async fn a_launch_whose_answer_is_lost_is_asked_again_with_its_token() {
    use fcvm::fleet::coord::hosts::FakeHosts;
    let fake = Arc::new(FakeHosts::default());
    *fake.ambiguous.lock().unwrap() = 1;
    *fake.hide_new.lock().unwrap() = Some((0, 4));
    let (_handle, _actor) = start(
        State::new(Config::default(), now_ms()),
        None,
        None,
        None,
        Some(host_config(&fake, &["us-east-1"], 1, 8)),
        None,
    );
    until_hosts(&fake, "asked again", |f| launches(f).len() >= 2).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    // Every instance ever launched, terminated ones included: a second one would be
    // terminated as excess once both are listed, so the present count cannot tell.
    let launched = fake.hosts.lock().unwrap()["us-east-1"].len();
    assert_eq!(
        launched,
        1,
        "a second host for one shortfall: {:?}",
        fake.calls()
    );
}

/// A launch whose answer is lost just before the fleet sleeps (#1289): the asleep pass asks
/// again with its token, learns the instance no list names yet, and terminates it, instead
/// of leaving it running until the asleep check five minutes later.
#[tokio::test]
async fn a_lost_launch_is_terminated_when_the_fleet_sleeps_before_a_list_names_it() {
    use fcvm::fleet::coord::hosts::FakeHosts;
    let config = Config {
        power_managed: true,
        idle_scale_down_secs: 1,
        ..Config::default()
    };
    let fake = Arc::new(FakeHosts::default());
    *fake.ambiguous.lock().unwrap() = 1;
    *fake.hide_new.lock().unwrap() = Some((0, u32::MAX));
    let mut hosts = host_config(&fake, &["us-east-1"], 1, 8);
    // No second pass while awake: the token is asked again only after the sleep.
    hosts.poll = Duration::from_secs(30);
    hosts.liveness = Duration::from_secs(30);
    let (handle, _actor) = start(
        State::new(config, now_ms()),
        None,
        None,
        None,
        Some(hosts),
        None,
    );
    let mut v = page_viewer(&handle).await;
    v.until(|s| s["viewers"]["active"] == 1).await;
    until_hosts(&fake, "the lost launch", |f| launches(f).len() == 1).await;
    v.send(json!({"type": "visibility", "visible": false}))
        .await;
    v.until(|s| s["fleet"]["power"]["state"] == "asleep").await;
    until_hosts(&fake, "the lost launch's host terminated", |f| {
        f.present("us-east-1").is_empty()
    })
    .await;
    assert_eq!(
        launches(&fake),
        vec!["launch us-east-1 spot 1", "launch us-east-1 spot 1"],
        "one launch, then its token asked again"
    );
}

/// A lost launch whose token never gets an answer stops holding its region after
/// `lost_launch_ttl`: tokens are kept across power changes now, so without the limit one such
/// token would keep the region from launching for as long as the coordinator runs.
#[tokio::test]
async fn a_lost_launch_that_never_answers_stops_holding_its_region() {
    use fcvm::fleet::coord::hosts::FakeHosts;
    let fake = Arc::new(FakeHosts::default());
    *fake.stuck.lock().unwrap() = 1;
    let mut hosts = host_config(&fake, &["us-east-1"], 1, 8);
    hosts.lost_launch_ttl = Duration::from_millis(500);
    let (_handle, _actor) = start(
        State::new(Config::default(), now_ms()),
        None,
        None,
        None,
        Some(hosts),
        None,
    );
    until_hosts(&fake, "a host after the stuck token is dropped", |f| {
        f.present("us-east-1").len() == 1
    })
    .await;
}

/// A GPU host that comes up after the EC2 half alone made the fleet awake still gets its
/// last phase in the wake's record (#1289): the pass that sees it running publishes it
/// before the region's host watch ends.
#[tokio::test]
async fn a_host_running_after_the_ec2_half_woke_the_fleet_records_its_boot() {
    use fcvm::fleet::coord::hosts::FakeHosts;
    use fleet_core::protocol::SlotReport;
    let config = Config {
        power_managed: true,
        idle_scale_down_secs: 1,
        ec2_max: 2,
        fcvm_tiles: 8,
        light_interval_ms: 0,
        ..Config::default()
    };
    let fake = Arc::new(FakeHosts::default());
    let (handle, _actor) = start(
        State::new(config, now_ms()),
        None,
        None,
        None,
        Some(host_config(&fake, &["us-east-1"], 1, 8)),
        None,
    );
    let mut v = page_viewer(&handle).await;
    v.send(json!({"type": "visibility", "visible": false}))
        .await;
    v.until(|s| s["fleet"]["power"]["state"] == "asleep").await;
    until_hosts(&fake, "asleep", |f| f.present("us-east-1").is_empty()).await;
    v.send(json!({"type": "visibility", "visible": true})).await;
    v.until(|s| {
        s["fleet"]["power"]["state"] == "waking"
            && s["fleet"]["power"]["hosts"]
                .as_array()
                .is_some_and(|h| h.len() == 1)
    })
    .await;
    for id in ["ec2-1", "ec2-2"] {
        handle
            .send(Event::Ec2 {
                at: 0,
                report: SlotReport {
                    id: id.into(),
                    phase: "running".into(),
                    generation: 1,
                    vm: Some(format!("i-{id}")),
                    frame_url: Some(format!("wss://{id}.example/frames")),
                    timings: Default::default(),
                    error: None,
                    retry_in_ms: None,
                    ipv6: None,
                    ipv4: None,
                    v4_port: None,
                    place: None,
                    desktop_at: None,
                    first_chunk_at: None,
                },
            })
            .await;
    }
    v.until(|s| s["fleet"]["power"]["state"] == "awake").await;
    fake.set_state("us-east-1", "pending", "running");
    let booted = |s: &Value| {
        s["fleet"]["power"]["hosts"].as_array().is_some_and(|h| {
            h.len() == 1
                && h[0]["phases"]
                    .as_array()
                    .is_some_and(|p| p.iter().any(|p| p["phase"] == "booted"))
        })
    };
    tokio::time::timeout(Duration::from_secs(5), v.until(booted))
        .await
        .expect("the host's boot is recorded after the fleet woke");
}

/// An on-demand launch whose answer is lost counts against the fleet-wide cap until its
/// retry answers: with a cap of 1 and spot refused in two regions, the second region does
/// not launch on demand beside a host the first may have.
#[tokio::test]
async fn a_lost_on_demand_launch_holds_its_place_under_the_cap() {
    use fcvm::fleet::coord::hosts::{FakeHosts, Market};
    let fake = Arc::new(FakeHosts::default());
    for r in ["us-east-1", "us-east-2"] {
        fake.capacity
            .lock()
            .unwrap()
            .insert((r.into(), Market::Spot), 0);
    }
    *fake.ambiguous.lock().unwrap() = 1;
    *fake.hide_new.lock().unwrap() = Some((0, 4));
    let (_handle, _actor) = start(
        State::new(Config::default(), now_ms()),
        None,
        None,
        None,
        Some(host_config(&fake, &["us-east-1", "us-east-2"], 1, 1)),
        None,
    );
    until_hosts(&fake, "an on-demand launch", |f| {
        launches(f).iter().any(|c| c.contains("on-demand"))
    })
    .await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    let hosts = fake.hosts.lock().unwrap().clone();
    let od = hosts
        .values()
        .flatten()
        .filter(|h| h.market == Market::OnDemand)
        .count();
    assert_eq!(
        od,
        1,
        "on-demand instances over the cap: {:?}",
        fake.calls()
    );
}

/// A lost launch's host can fill its region before a later list omits it. The recovered
/// host still has visibility protection, so this never creates a second instance.
#[tokio::test]
async fn a_lost_launch_whose_host_is_listed_stays_protected_from_later_omissions() {
    use fcvm::fleet::coord::hosts::FakeHosts;
    let fake = Arc::new(FakeHosts::default());
    *fake.ambiguous.lock().unwrap() = 1;
    *fake.launch_state.lock().unwrap() = Some("running".into());
    *fake.hide_new.lock().unwrap() = Some((1, 4));
    let (_handle, _actor) = start(
        State::new(Config::default(), now_ms()),
        None,
        None,
        None,
        Some(host_config(&fake, &["us-east-1"], 1, 8)),
        None,
    );
    until_hosts(&fake, "past the omitted recovered-host lists", |f| {
        f.calls().iter().filter(|c| c.starts_with("list ")).count() >= 8
    })
    .await;
    // Include terminated instances: a duplicate may already have been removed as excess.
    let launched = fake.hosts.lock().unwrap()["us-east-1"].len();
    assert_eq!(launched, 1, "{:?}", fake.calls());
}

/// A lost on-demand launch whose host the next list shows releases its reservation: its
/// token is dropped, and the host is counted once. With a cap of 2, a second on-demand host
/// still launches when the spot host is reclaimed and spot is refused.
#[tokio::test]
async fn a_lost_launch_whose_host_is_listed_releases_its_reservation() {
    use fcvm::fleet::coord::hosts::{FakeHosts, Host, Market};
    let fake = Arc::new(FakeHosts::default());
    fake.capacity.lock().unwrap().extend([
        (("us-east-1".to_string(), Market::Spot), 0),
        (("us-east-2".to_string(), Market::Spot), 0),
    ]);
    // A spot host from before: the shortfall is one host, which falls back to on demand.
    fake.hosts.lock().unwrap().insert(
        "us-east-2".into(),
        vec![Host {
            id: "i-0123456789abcdef0".into(),
            state: "running".into(),
            market: Market::Spot,
            sources: Vec::new(),
            zone: None,
        }],
    );
    *fake.ambiguous.lock().unwrap() = 1;
    let (_handle, _actor) = start(
        State::new(Config::default(), now_ms()),
        None,
        None,
        None,
        Some(host_config(&fake, &["us-east-1", "us-east-2"], 2, 2)),
        None,
    );
    until_hosts(&fake, "the lost launch's on-demand host", |f| {
        f.present("us-east-1").len() == 1
    })
    .await;
    // Past the pass that lists the lost launch's host.
    tokio::time::sleep(Duration::from_millis(300)).await;
    fake.set_state("us-east-2", "running", "terminated");
    until_hosts(&fake, "a second on-demand host", |f| {
        ["us-east-1", "us-east-2"]
            .iter()
            .flat_map(|r| f.present(r))
            .filter(|h| h.market == Market::OnDemand)
            .count()
            == 2
    })
    .await;
}

/// A lost launch that launched part of its count is asked again with its token, and the
/// instances its answer names that the list already shows are not counted twice: only the
/// one host still missing falls back to on demand.
#[tokio::test]
async fn a_lost_partial_launch_counts_its_listed_hosts_once() {
    use fcvm::fleet::coord::hosts::{FakeHosts, Market};
    let fake = Arc::new(FakeHosts::default());
    fake.capacity
        .lock()
        .unwrap()
        .insert(("us-east-1".into(), Market::Spot), 2);
    *fake.ambiguous.lock().unwrap() = 1;
    let (_handle, _actor) = start(
        State::new(Config::default(), now_ms()),
        None,
        None,
        None,
        Some(host_config(&fake, &["us-east-1"], 3, 8)),
        None,
    );
    until_hosts(&fake, "three hosts", |f| f.present("us-east-1").len() == 3).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let hosts = fake.hosts.lock().unwrap()["us-east-1"].clone();
    let count = |m: Market| hosts.iter().filter(|h| h.market == m).count();
    assert_eq!(
        (count(Market::Spot), count(Market::OnDemand)),
        (2, 1),
        "{:?}",
        fake.calls()
    );
}

/// A list can name a new host and the next one leave it out (DescribeInstances is eventually
/// consistent): the host still counts, and no second one is launched.
#[tokio::test]
async fn a_host_a_later_list_leaves_out_is_not_launched_again() {
    use fcvm::fleet::coord::hosts::FakeHosts;
    let fake = Arc::new(FakeHosts::default());
    *fake.hide_new.lock().unwrap() = Some((1, 4));
    let (_handle, _actor) = start(
        State::new(Config::default(), now_ms()),
        None,
        None,
        None,
        Some(host_config(&fake, &["us-east-1"], 1, 8)),
        None,
    );
    until_hosts(&fake, "launched", |f| !launches(f).is_empty()).await;
    // Past the one list that names it, the four that leave it out, and more.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(launches(&fake).len(), 1, "{:?}", fake.calls());
    assert_eq!(fake.present("us-east-1").len(), 1);
}

/// A running host remains protected when a later list omits it during the launch grace.
#[tokio::test]
async fn a_running_host_a_later_list_leaves_out_is_not_launched_again() {
    use fcvm::fleet::coord::hosts::FakeHosts;
    let fake = Arc::new(FakeHosts::default());
    *fake.launch_state.lock().unwrap() = Some("running".into());
    *fake.hide_new.lock().unwrap() = Some((1, 4));
    let (_handle, _actor) = start(
        State::new(Config::default(), now_ms()),
        None,
        None,
        None,
        Some(host_config(&fake, &["us-east-1"], 1, 8)),
        None,
    );
    // One visible list, four omitted lists, and subsequent visible lists have all run.
    until_hosts(&fake, "past the omitted running-host lists", |f| {
        f.calls().iter().filter(|c| c.starts_with("list ")).count() >= 8
    })
    .await;
    assert_eq!(launches(&fake).len(), 1, "{:?}", fake.calls());
    assert_eq!(fake.present("us-east-1").len(), 1);
}

/// A coordinator that restarts keeps the hosts it finds (an on-demand fallback from before
/// the restart included): nothing is launched beside them.
#[tokio::test]
async fn a_restart_keeps_the_hosts_it_finds() {
    use fcvm::fleet::coord::hosts::{FakeHosts, Host, Market};
    let fake = Arc::new(FakeHosts::default());
    fake.hosts.lock().unwrap().insert(
        "us-east-1".into(),
        vec![Host {
            id: "i-0123456789abcdef0".into(),
            state: "running".into(),
            market: Market::OnDemand,
            sources: Vec::new(),
            zone: None,
        }],
    );
    let (_handle, _actor) = start(
        State::new(Config::default(), now_ms()),
        None,
        None,
        None,
        Some(host_config(&fake, &["us-east-1"], 1, 8)),
        None,
    );
    until_hosts(&fake, "listed", |f| {
        f.calls().iter().filter(|c| c.starts_with("list")).count() >= 3
    })
    .await;
    assert!(launches(&fake).is_empty(), "{:?}", fake.calls());
    assert_eq!(fake.present("us-east-1").len(), 1);
}

/// Pages mode's host group spends under its own on-demand cap: with spot refused for
/// capacity it falls back to on demand in the same pass while the GPU hosts' cap is 0 and
/// their region waits for spot.
#[tokio::test]
async fn a_spot_refused_renders_host_launches_on_demand_under_its_own_cap() {
    use fcvm::fleet::coord::hosts::{FakeHosts, Market};
    let gpu = Arc::new(FakeHosts::default());
    let renders = renders_fake();
    for f in [&gpu, &renders] {
        f.capacity
            .lock()
            .unwrap()
            .insert(("us-east-1".into(), Market::Spot), 0);
    }
    let (_handle, _actor) = start_two_groups(
        State::new(Config::default(), now_ms()),
        None,
        host_config(&gpu, &["us-east-1"], 1, 0),
        renders_config(&renders, "us-east-1"),
    );
    until_hosts(&renders, "the on-demand renders host", |f| {
        f.present("us-east-1").len() == 1
    })
    .await;
    assert_eq!(
        launches(&renders)[..2],
        ["launch us-east-1 spot 1", "launch us-east-1 on-demand 1"]
    );
    assert_eq!(renders.present("us-east-1")[0].market, Market::OnDemand);
    // Past several capacity retries: still one, and the GPU group launched nothing on demand.
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(renders.hosts.lock().unwrap()["us-east-1"].len(), 1);
    assert!(
        launches(&gpu).iter().all(|c| c.contains(" spot ")),
        "{:?}",
        gpu.calls()
    );
}

/// A region short of pages mode's host for the account's quota marks the coordinator
/// degraded under the class's own component, `scale-renders`, while the GPU hosts' `scale`
/// stays healthy; the failure goes once the quota allows the launch.
#[tokio::test]
async fn a_quota_refused_renders_launch_marks_its_class_degraded() {
    use fcvm::fleet::coord::hosts::{FakeHosts, Market};
    let gpu = Arc::new(FakeHosts::default());
    let renders = renders_fake();
    for m in [Market::Spot, Market::OnDemand] {
        renders
            .capacity
            .lock()
            .unwrap()
            .insert(("us-east-1".into(), m), 0);
    }
    renders.refusal.lock().unwrap().insert(
        Market::OnDemand,
        "VcpuLimitExceeded: your current vCPU limit of 96".into(),
    );
    let (handle, _actor) = start_two_groups(
        State::new(Config::default(), now_ms()),
        None,
        host_config(&gpu, &["us-east-1"], 1, 8),
        renders_config(&renders, "us-east-1"),
    );
    let failure = |s: &Value, component: &str| {
        s["failures"].as_array().and_then(|f| {
            f.iter()
                .find(|f| f["kind"] == "coordinator_degraded" && f["component"] == component)
                .cloned()
        })
    };
    let mut v = page_viewer(&handle).await;
    let s = tokio::time::timeout(
        Duration::from_secs(10),
        v.until(|s| failure(s, "scale-renders").is_some()),
    )
    .await
    .expect("the renders quota failure is reported");
    let reason = failure(&s, "scale-renders").unwrap()["reason"].clone();
    assert!(
        reason.as_str().unwrap().contains("VcpuLimitExceeded"),
        "{reason}"
    );
    // The GPU hosts launched: their component is healthy, and stays so between the renders
    // group's attempts.
    until_hosts(&gpu, "the GPU host", |f| f.present("us-east-1").len() == 1).await;
    let since = v.latest().0;
    let end = tokio::time::Instant::now() + Duration::from_millis(800);
    while tokio::time::timeout_at(end, v.recv()).await.is_ok() {}
    for (version, s) in v.snapshots.range(since..) {
        assert!(
            failure(s, "scale-renders").is_some(),
            "snapshot {version} dropped the renders quota failure: {}",
            s["failures"]
        );
        assert!(
            failure(s, "scale").is_none(),
            "snapshot {version} reports the GPU hosts degraded: {}",
            s["failures"]
        );
    }
    renders.capacity.lock().unwrap().clear();
    renders.refusal.lock().unwrap().clear();
    until_hosts(&renders, "the launch the quota allows", |f| {
        f.present("us-east-1").len() == 1
    })
    .await;
    tokio::time::timeout(
        Duration::from_secs(10),
        v.until(|s| failure(s, "scale-renders").is_none()),
    )
    .await
    .expect("the renders quota failure clears");
}

/// Pages mode's host group reports none of what the wall counts GPU hosts by: no instances
/// for the wake's record (`ScaleInstances`) and no expected hosts (`HostsExpected`, which
/// would replace the GPU hosts' and leave the fcvm side waiting for a host with no GPU).
#[tokio::test]
async fn a_renders_group_reports_no_gpu_hosts() {
    use fcvm::fleet::coord::hosts::run;
    let renders = renders_fake();
    *renders.launch_state.lock().unwrap() = Some("running".into());
    let (handle, _reports, events) = recorder();
    let (power_tx, power_rx) = tokio::sync::watch::channel("waking".to_string());
    let (_drain_tx, drain_rx) = tokio::sync::mpsc::unbounded_channel();
    let (_hello_tx, hello_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(run(
        renders_config(&renders, "us-east-1"),
        power_rx,
        drain_rx,
        hello_rx,
        tokio::sync::watch::channel(true).1,
        handle,
    ));
    until_hosts(&renders, "the renders host", |f| {
        f.present("us-east-1").len() == 1
    })
    .await;
    power_tx.send("awake".into()).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    power_tx.send("asleep".into()).unwrap();
    until_hosts(&renders, "asleep", |f| f.present("us-east-1").is_empty()).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let events = events.lock().unwrap().clone();
    for e in &events {
        assert!(
            !matches!(
                e,
                Event::ScaleInstances { .. } | Event::HostsExpected { .. }
            ),
            "{e:?}"
        );
        if let Event::Degraded { component, .. } = e {
            assert_eq!(component, "scale-renders", "{e:?}");
        }
    }
}

/// A spot interruption notice on pages mode's host launches nothing: with one host, the
/// replacement waits for EC2 to take the instance, as a region's single GPU host does.
#[tokio::test]
async fn a_renders_host_notice_waits_for_ec2_to_take_it() {
    use fcvm::fleet::coord::hosts::FakeHosts;
    let gpu = Arc::new(FakeHosts::default());
    let renders = renders_fake();
    *renders.launch_state.lock().unwrap() = Some("running".into());
    let (handle, _actor) = start_two_groups(
        State::new(Config::default(), now_ms()),
        None,
        host_config(&gpu, &["us-east-1"], 1, 8),
        renders_config(&renders, "us-east-1"),
    );
    until_hosts(&renders, "the renders host", |f| {
        f.present("us-east-1").len() == 1
    })
    .await;
    let id = renders.present("us-east-1")[0].id.clone();
    let url = page_url(&handle).await;
    let mut agent = dial_pages_agent_on(&url, &id).await;
    let mut v = Viewer::connect(&url).await;
    v.until(|s| !s["renders"].is_null()).await;
    agent
        .send(Message::Text(
            json!({"type": "draining", "reason": "spot interruption notice"})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    // The notice reached the state (and the launchers) before the window starts.
    tokio::time::timeout(
        Duration::from_secs(10),
        v.until(|s| s["renders"]["draining"] == true),
    )
    .await
    .expect("the notice is in the state");
    // Many polls later: the host still runs and nothing was launched beside it.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(launches(&renders).len(), 1, "{:?}", renders.calls());
    assert_eq!(renders.present("us-east-1").len(), 1);
    // EC2 takes it: the replacement is launched.
    renders.set_state("us-east-1", "running", "terminated");
    until_hosts(&renders, "the replacement", |f| {
        f.present("us-east-1").len() == 1
    })
    .await;
    assert_eq!(launches(&renders).len(), 2, "{:?}", renders.calls());
}

/// Each launcher keeps only the notices of its own instances. With two awake GPU hosts a
/// GPU host's notice launches its replacement at once; pages mode's host's notice launches
/// nothing in either group, and the GPU host's notice launches nothing in pages mode's.
#[tokio::test]
async fn a_notice_reaches_only_the_launcher_of_its_instance() {
    use fcvm::fleet::coord::hosts::FakeHosts;
    let gpu = Arc::new(FakeHosts::default());
    let renders = renders_fake();
    for f in [&gpu, &renders] {
        *f.launch_state.lock().unwrap() = Some("running".into());
    }
    let (handle, _actor) = start_two_groups(
        State::new(Config::default(), now_ms()),
        None,
        host_config(&gpu, &["us-east-1"], 2, 8),
        renders_config(&renders, "us-east-1"),
    );
    until_hosts(&gpu, "the GPU hosts", |f| f.present("us-east-1").len() == 2).await;
    until_hosts(&renders, "the renders host", |f| {
        f.present("us-east-1").len() == 1
    })
    .await;
    let url = page_url(&handle).await;
    let renders_id = renders.present("us-east-1")[0].id.clone();
    let gpu_id = gpu.present("us-east-1")[0].id.clone();
    let mut pages = dial_pages_agent_on(&url, &renders_id).await;
    let (mut wall, _) = fcvm::tls_provider::ws_connect(url.replace("/live", "/agent").as_str())
        .await
        .unwrap();
    let hello = json!({"type": "hello", "host": gpu_id, "arch": "x86_64", "capacity": 1,
        "gpus": [{"sbdf": "0000:01:00.0", "name": "Tesla T4"}]});
    wall.send(Message::Text(hello.to_string().into()))
        .await
        .unwrap();
    let mut v = Viewer::connect(&url).await;
    let s = tokio::time::timeout(
        Duration::from_secs(10),
        v.until(|s| {
            !s["renders"].is_null() && s["fleet"]["hosts"].as_array().is_some_and(|h| h.len() == 1)
        }),
    )
    .await
    .unwrap_or_else(|_| panic!("both agents in the state: {}", v.latest().1));
    let _ = s;
    let notice = || {
        Message::Text(
            json!({"type": "draining", "reason": "spot interruption notice"})
                .to_string()
                .into(),
        )
    };
    pages.send(notice()).await.unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        v.until(|s| s["renders"]["draining"] == true),
    )
    .await
    .expect("the renders host's notice is in the state");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(launches(&gpu).len(), 1, "{:?}", gpu.calls());
    assert_eq!(launches(&renders).len(), 1, "{:?}", renders.calls());
    wall.send(notice()).await.unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        v.until(|s| s["fleet"]["hosts"][0]["draining"] == true),
    )
    .await
    .expect("the GPU host's notice is in the state");
    until_hosts(&gpu, "the GPU host's replacement", |f| {
        launches(f).len() == 2
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(launches(&renders).len(), 1, "{:?}", renders.calls());
}

/// Pages mode's host and its overlay survive the coordinator. The first coordinator
/// launches the host, a viewer sets a transform, the host's agent is ordered it, and the
/// coordinator's task is ended with no shutdown (as a SIGKILL ends the process: no sleep
/// pass, no last write). A second one on the stored state adopts the running instance by
/// its tags, launches nothing beside it, and orders the returning agent the same overlay.
#[tokio::test]
async fn a_restarted_coordinator_adopts_the_renders_host_and_orders_it_again() {
    use fcvm::fleet::coord::hosts::FakeHosts;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fleet.json");
    let config = Config {
        light_interval_ms: 0,
        ..Config::default()
    };
    let gpu = Arc::new(FakeHosts::default());
    let renders = renders_fake();
    *renders.launch_state.lock().unwrap() = Some("running".into());
    let (handle, actor) = start_two_groups(
        State::new(config.clone(), now_ms()),
        Some(store::spawn_writer(path.clone())),
        host_config(&gpu, &["us-east-1"], 1, 8),
        renders_config(&renders, "us-east-1"),
    );
    until_hosts(&renders, "the renders host", |f| {
        f.present("us-east-1").len() == 1
    })
    .await;
    let id = renders.present("us-east-1")[0].id.clone();
    let url = page_url(&handle).await;
    let mut agent = dial_pages_agent_on(&url, &id).await;
    let mut v = Viewer::connect(&url).await;
    v.until(|s| !s["renders"].is_null()).await;
    v.intent("o-0", "renders_transform", json!({"name": "mirror"}))
        .await;
    let r = v.receipt("o-0").await;
    assert_eq!(r["outcome"], "committed", "{r}");
    let ordered = pages_order(&mut agent, |o| !o["overlay"].is_null()).await;
    actor.abort();
    let _ = actor.await;
    drop(handle);

    let calls_before = renders.calls().len();
    let stored = store::load(&path).unwrap().expect("a stored state");
    let (handle, _actor) = start_two_groups(
        stored.resumed(config, now_ms()),
        Some(store::spawn_writer(path.clone())),
        host_config(&gpu, &["us-east-1"], 1, 8),
        renders_config(&renders, "us-east-1"),
    );
    let url = page_url(&handle).await;
    let mut agent = dial_pages_agent_on(&url, &id).await;
    let again = pages_order(&mut agent, |o| !o["overlay"].is_null()).await;
    assert_eq!(again, ordered);
    until_hosts(&renders, "listed by the second coordinator", |f| {
        f.calls()[calls_before..]
            .iter()
            .filter(|c| c.starts_with("list"))
            .count()
            >= 5
    })
    .await;
    assert_eq!(launches(&renders).len(), 1, "{:?}", renders.calls());
    assert!(
        !renders.calls().iter().any(|c| c.starts_with("terminate")),
        "{:?}",
        renders.calls()
    );
    assert_eq!(renders.present("us-east-1")[0].id, id);
}

/// A page shown again wakes a sleeping fleet only while `min_wake_remaining_secs` of the
/// limit without a new viewer remain (fleet/PROTOCOL.md, `fleet.power`). With less, the
/// coordinator launches no host for it: the page stays on the sleep card, and its Wake
/// button, an arrival, launches them for the whole limit.
#[tokio::test]
async fn a_page_shown_again_near_the_limit_launches_no_host_and_its_wake_does() {
    use fcvm::fleet::coord::hosts::FakeHosts;
    // The coordinator applies its rules once a second, so the times are seconds apart.
    const LIMIT_MS: u64 = 8000;
    const MIN_MS: u64 = 5000;
    let config = Config {
        power_managed: true,
        idle_scale_down_secs: 1,
        sleep_without_new_viewer_secs: LIMIT_MS / 1000,
        min_wake_remaining_secs: MIN_MS / 1000,
        ..Config::default()
    };
    let fake = Arc::new(FakeHosts::default());
    *fake.launch_state.lock().unwrap() = Some("running".into());
    let (handle, _actor) = start(
        State::new(config, now_ms()),
        None,
        None,
        None,
        Some(host_config(&fake, &["us-east-1"], 1, 8)),
        None,
    );
    let mut v = page_viewer(&handle).await;
    let s = v.until(|s| s["viewers"]["active"] == 1).await;
    let arrived = s["fleet"]["power"]["last_arrival_at"].as_u64().unwrap();
    until_hosts(&fake, "the awake fleet's host", |f| launches(f).len() == 1).await;
    // Hidden: asleep after the idle second, and the host goes.
    v.send(json!({"type": "visibility", "visible": false}))
        .await;
    v.until(|s| s["fleet"]["power"]["state"] == "asleep").await;
    until_hosts(&fake, "the host terminated", |f| {
        f.calls().iter().any(|c| c.starts_with("terminate"))
    })
    .await;
    // Shown again with less than the minimum of the limit left, and well before its end.
    let late = arrived + LIMIT_MS - MIN_MS + 500;
    tokio::time::sleep(Duration::from_millis(late.saturating_sub(now_ms()))).await;
    let shown = now_ms();
    assert!(shown + 2000 < arrived + LIMIT_MS, "shown too late to tell");
    v.send(json!({"type": "visibility", "visible": true})).await;
    let s = v.until(|s| s["viewers"]["active"] == 1).await;
    assert_eq!(s["fleet"]["power"]["state"], "asleep", "{s}");
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let power = serde_json::from_str::<Value>(handle.snapshot.borrow().text()).unwrap()["state"]
        ["fleet"]["power"]
        .clone();
    assert_eq!(power["state"], "asleep", "{power}");
    assert_eq!(power["last_arrival_at"], arrived);
    assert_eq!(launches(&fake).len(), 1, "{:?}", fake.calls());
    // The Wake button: an arrival, a host, and the whole limit from the press.
    v.intent("w1", "wake", json!({})).await;
    assert_eq!(v.receipt("w1").await["outcome"], "committed");
    let s = v.until(|s| s["fleet"]["power"]["state"] != "asleep").await;
    let woke = s["fleet"]["power"]["last_arrival_at"].as_u64().unwrap();
    assert!(woke >= shown, "{s}");
    assert_eq!(
        s["fleet"]["power"]["sleep_without_arrival_at"],
        woke + LIMIT_MS
    );
    until_hosts(&fake, "the host the wake launched", |f| {
        launches(f).len() == 2
    })
    .await;
}

/// Two awake hosts in `us-east-1`, spread over three zones and running, with an agent of
/// two GPUs on each whose slots render: the fake, the coordinator, the agents and a viewer.
async fn two_spread_hosts(
    config: Config,
) -> (
    Arc<fcvm::fleet::coord::hosts::FakeHosts>,
    Handle,
    Vec<String>,
    Vec<FakeAgent>,
    Viewer,
) {
    use fcvm::fleet::coord::hosts::{FakeHosts, HostSpread};
    let fake = Arc::new(FakeHosts::default());
    fake.zones.lock().unwrap().insert(
        "us-east-1".into(),
        ["us-east-1a", "us-east-1b", "us-east-1c"]
            .map(String::from)
            .to_vec(),
    );
    *fake.launch_state.lock().unwrap() = Some("running".into());
    let mut hosts = host_config(&fake, &["us-east-1"], 2, 8);
    hosts.spread = HostSpread::Az;
    let (handle, _actor) = start(
        State::new(config, now_ms()),
        None,
        None,
        None,
        Some(hosts),
        None,
    );
    let mut v = page_viewer(&handle).await;
    until_hosts(&fake, "two hosts", |f| f.live_zones("us-east-1").len() == 2).await;
    let first = fake.live_zones("us-east-1");
    let zones: std::collections::BTreeSet<_> = first.values().flatten().collect();
    assert_eq!(zones.len(), 2, "the two hosts share a zone: {first:?}");
    let ids: Vec<String> = first.keys().cloned().collect();
    let mut agents = Vec::new();
    for id in &ids {
        let mut a = FakeAgent::connect(&handle, id, 2);
        for slot in a.assign().await {
            a.report(&slot.id, "running", slot.generation);
        }
        agents.push(a);
    }
    v.until_within(|s| s["fleet"]["n"] == 4 && every_tile_has_a_gpu(s))
        .await;
    (fake, handle, ids, agents, v)
}

/// Every tile of the snapshot is a slot's, none dark.
fn every_tile_has_a_gpu(s: &Value) -> bool {
    s["tiles"]
        .as_array()
        .is_some_and(|t| !t.is_empty() && t.iter().all(|t| t["slot"].is_string()))
}

/// Two awake hosts: a spot notice on one launches its replacement at once, in the zone
/// neither host is in; the other host's GPUs take every place, with no dark tile, until the
/// replacement renders; and the drained host is terminated once its replacement runs.
#[tokio::test]
async fn a_reclaimed_host_of_two_is_replaced_in_another_zone_and_the_tiles_stay_assigned() {
    let config = Config {
        power_managed: true,
        fcvm_tiles: 4,
        fill_from_serving_hosts: true,
        ..Config::default()
    };
    let (fake, _handle, ids, agents, mut v) = two_spread_hosts(config).await;
    let before = fake.live_zones("us-east-1");
    agents[1]
        .to_coord
        .send(AgentMsg::Draining {
            reason: "spot interruption notice".into(),
        })
        .unwrap();
    let s = v
        .until_within(|s| s["fleet"]["n"] == 2 && every_tile_has_a_gpu(s))
        .await;
    for t in s["tiles"].as_array().unwrap() {
        assert!(
            ["slot-1", "slot-2"].contains(&t["slot"].as_str().unwrap()),
            "a tile is not on the host that stays: {s}"
        );
    }
    until_hosts(&fake, "the replacement, and the drained host gone", |f| {
        let live = f.live_zones("us-east-1");
        live.len() == 2 && !live.contains_key(&ids[1])
    })
    .await;
    let after = fake.live_zones("us-east-1");
    let new: Vec<_> = after
        .iter()
        .filter(|(id, _)| !before.contains_key(*id))
        .collect();
    assert_eq!(new.len(), 1, "{after:?}");
    let used: Vec<_> = before.values().collect();
    assert!(
        !used.contains(&new[0].1),
        "the replacement went into a zone a host was in: {before:?} -> {after:?}"
    );
    assert_eq!(new[0].1.as_deref(), Some("us-east-1c"));
    assert_eq!(
        launches(&fake).last().map(String::as_str),
        Some("launch us-east-1 spot 1 in us-east-1c"),
        "{:?}",
        fake.calls()
    );
}

/// A GPU of one of two hosts leaves the PCIe link: a third host is launched while the first
/// keeps its other tile, a coordinator restart meanwhile terminates none of the three, and
/// the host with the dead GPU is terminated once the third host's GPUs render.
#[tokio::test]
async fn a_host_with_a_dead_gpu_is_replaced_across_a_coordinator_restart() {
    use fcvm::fleet::coord::hosts::FakeHosts;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fleet.json");
    let config = Config {
        power_managed: true,
        fcvm_tiles: 4,
        fill_from_serving_hosts: true,
        replace_dead_gpu_hosts: true,
        ..Config::default()
    };
    let fake = Arc::new(FakeHosts::default());
    *fake.launch_state.lock().unwrap() = Some("running".into());
    let begin = |state: State| {
        start(
            state,
            Some(store::spawn_writer(path.clone())),
            None,
            None,
            Some(host_config(&fake, &["us-east-1"], 2, 8)),
            None,
        )
    };
    async fn join(handle: &Handle, id: &str) -> FakeAgent {
        let mut a = FakeAgent::connect(handle, id, 2);
        for slot in a.assign().await {
            a.report(&slot.id, "running", slot.generation);
        }
        a
    }
    let live = || fake.live_zones("us-east-1").into_keys().collect::<Vec<_>>();
    let ended = || {
        let calls = fake.calls().into_iter();
        calls
            .filter(|c| c.starts_with("terminate"))
            .collect::<Vec<_>>()
    };

    let (handle, actor) = begin(State::new(config.clone(), now_ms()));
    let mut v = page_viewer(&handle).await;
    until_hosts(&fake, "two hosts", |_| live().len() == 2).await;
    let first = live();
    let (old, other) = (first[0].clone(), first[1].clone());
    let a = join(&handle, &old).await;
    let b = join(&handle, &other).await;
    v.until_within(|s| s["fleet"]["n"] == 4 && every_tile_has_a_gpu(s))
        .await;
    a.to_coord
        .send(AgentMsg::Quarantine {
            slot: "slot-1".into(),
            sbdf: "0000:01:00.0".into(),
            error: "GPU 0000:01:00.0 did not reset".into(),
            report: Some("report-1".into()),
            gone: true,
        })
        .unwrap();
    let s = v
        .until_within(|s| {
            let f = s["failures"].as_array().unwrap();
            f.iter().any(|f| f["kind"] == "host_replacing")
        })
        .await;
    assert_eq!(s["fleet"]["n"], 3, "its other tile left the wall: {s}");
    until_hosts(&fake, "the replacement", |_| live().len() == 3).await;
    until_hosts(&fake, "the replacement stored", |_| {
        let stored = store::load(&path).unwrap();
        stored.is_some_and(|s| s.fleet.replacing.contains_key(&old))
    })
    .await;
    actor.abort();
    let _ = actor.await;
    drop((a, b, v, handle));

    let lists = |f: &FakeHosts| {
        let calls = f.calls().into_iter();
        calls.filter(|c| c.starts_with("list")).count()
    };
    let before = lists(&fake);
    let stored = store::load(&path).unwrap().expect("a stored state");
    let (handle, _actor) = begin(stored.resumed(config, now_ms()));
    let mut v = page_viewer(&handle).await;
    until_hosts(&fake, "passes of the second coordinator", |f| {
        lists(f) >= before + 5
    })
    .await;
    assert!(ended().is_empty(), "{:?}", fake.calls());
    let _a = join(&handle, &old).await;
    let _b = join(&handle, &other).await;
    v.until_within(|s| s["fleet"]["n"] == 3).await;
    assert_eq!(live().len(), 3, "{:?}", fake.calls());
    let new = live().into_iter().find(|id| !first.contains(id)).unwrap();
    let _c = join(&handle, &new).await;
    until_hosts(&fake, "the old host gone", |_| live().len() == 2).await;
    assert_eq!(ended(), [format!("terminate us-east-1 {old}")]);
    v.until_within(|s| s["fleet"]["n"] == 4 && every_tile_has_a_gpu(s))
        .await;
    assert_eq!(launches(&fake).len(), 2, "{:?}", fake.calls());
}

/// A reclaimed host's agent can go before EC2's lists show the instance going: the host still
/// does not count, so the region is not over its capacity and its pending replacement is
/// not terminated for it.
#[tokio::test]
async fn a_drained_host_whose_agent_leaves_first_does_not_cost_its_replacement() {
    let config = Config {
        power_managed: true,
        fcvm_tiles: 4,
        fill_from_serving_hosts: true,
        ..Config::default()
    };
    let (fake, _handle, ids, mut agents, mut v) = two_spread_hosts(config).await;
    *fake.launch_state.lock().unwrap() = Some("pending".into());
    agents[1]
        .to_coord
        .send(AgentMsg::Draining {
            reason: "spot interruption notice".into(),
        })
        .unwrap();
    until_hosts(&fake, "the replacement", |f| {
        f.live_zones("us-east-1").len() == 3
    })
    .await;
    let replacement: Vec<String> = fake
        .live_zones("us-east-1")
        .into_keys()
        .filter(|id| !ids.contains(id))
        .collect();
    // The agent goes; EC2 still lists its instance running.
    let gone = agents.pop().unwrap();
    drop(gone.to_coord);
    gone.conn.await.unwrap().unwrap();
    // Its host leaves the fleet's connected hosts.
    v.until_within(|s| s["fleet"]["hosts"].as_array().is_some_and(|h| h.len() == 1))
        .await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    let live = fake.live_zones("us-east-1");
    assert!(
        live.contains_key(&replacement[0]),
        "the replacement was terminated: {:?}",
        fake.calls()
    );
    assert_eq!(live.len(), 3, "{:?}", fake.calls());
}

/// A spot notice whose agent disconnects while the launcher waits on an EC2 list, before it
/// has read the notice, still launches the replacement: the notice is not lost when the
/// host leaves the state (Codex on #1973).
#[tokio::test]
async fn a_notice_whose_agent_leaves_before_the_launcher_reads_it_still_replaces_the_host() {
    let config = Config {
        power_managed: true,
        fcvm_tiles: 4,
        fill_from_serving_hosts: true,
        ..Config::default()
    };
    let (fake, _handle, ids, mut agents, mut v) = two_spread_hosts(config).await;
    let launched = launches(&fake).len();
    let lists = |f: &fcvm::fleet::coord::hosts::FakeHosts| {
        f.calls().iter().filter(|c| c.starts_with("list ")).count()
    };
    // Hold the launcher inside its next list.
    let held = fake.hold_lists.clone().lock_owned().await;
    let before = lists(&fake);
    until_hosts(&fake, "the launcher inside a list", |f| lists(f) > before).await;
    agents[1]
        .to_coord
        .send(AgentMsg::Draining {
            reason: "spot interruption notice".into(),
        })
        .unwrap();
    v.until_within(|s| s["fleet"]["hosts"][1]["draining"] == true)
        .await;
    let gone = agents.pop().unwrap();
    drop(gone.to_coord);
    gone.conn.await.unwrap().unwrap();
    v.until_within(|s| s["fleet"]["hosts"].as_array().is_some_and(|h| h.len() == 1))
        .await;
    drop(held);
    // EC2 still lists the drained host running: only the notice says it is going.
    until_hosts(&fake, "the replacement, and the drained host gone", |f| {
        let live = f.live_zones("us-east-1");
        launches(f).len() > launched && live.len() == 2 && !live.contains_key(&ids[1])
    })
    .await;
}

/// When the zones no host is in have no capacity, a spread launch takes a zone a host is
/// in rather than leaving the region short.
#[tokio::test]
async fn a_spread_launch_falls_back_to_a_used_zone_when_the_others_are_full() {
    use fcvm::fleet::coord::hosts::{FakeHosts, HostSpread, Market};
    let fake = Arc::new(FakeHosts::default());
    fake.zones.lock().unwrap().insert(
        "us-east-1".into(),
        ["us-east-1a", "us-east-1b"].map(String::from).to_vec(),
    );
    for m in [Market::Spot, Market::OnDemand] {
        fake.zone_capacity
            .lock()
            .unwrap()
            .insert(("us-east-1".into(), "us-east-1b".into(), m), 0);
    }
    let mut hosts = host_config(&fake, &["us-east-1"], 2, 8);
    hosts.spread = HostSpread::Az;
    let config = Config {
        power_managed: true,
        ..Config::default()
    };
    let (handle, _actor) = start(
        State::new(config, now_ms()),
        None,
        None,
        None,
        Some(hosts),
        None,
    );
    let _v = page_viewer(&handle).await;
    until_hosts(&fake, "two hosts", |f| f.live_zones("us-east-1").len() == 2).await;
    let zones: Vec<_> = fake
        .live_zones("us-east-1")
        .into_values()
        .flatten()
        .collect();
    assert_eq!(zones, ["us-east-1a", "us-east-1a"], "{:?}", fake.calls());
    assert_eq!(
        launches(&fake),
        [
            "launch us-east-1 spot 1",
            "launch us-east-1 spot 1 in us-east-1b",
            "launch us-east-1 on-demand 1 in us-east-1b",
            "launch us-east-1 spot 1",
        ]
    );
}

/// A meter whose listings keep failing does not leave the fleet unmetered: past its bound the
/// regions it cannot list are charged at the fleet's launch cap, and the budget still trips.
#[tokio::test]
async fn an_inventory_that_stays_unknown_is_charged_at_the_launch_cap_and_trips() {
    use fcvm::fleet::coord::spend::{self, Billed, MeterConfig, MeterDriver, SpotPrice};
    struct Blind;
    #[async_trait::async_trait]
    impl MeterDriver for Blind {
        async fn instances(&self, _: &str) -> anyhow::Result<Vec<Billed>> {
            anyhow::bail!("DescribeInstances: UnauthorizedOperation")
        }
        async fn spot_prices(&self, _: &str, _: &[String]) -> anyhow::Result<Vec<SpotPrice>> {
            Ok(Vec::new())
        }
    }
    let config = Config {
        power_managed: true,
        fcvm_tiles: 4,
        fill_from_serving_hosts: true,
        daily_spend_usd: Some(1.0),
        ..Config::default()
    };
    let (_fake, handle, _ids, _agents, mut v) = two_spread_hosts(config).await;
    tokio::spawn(spend::run(
        MeterConfig {
            driver: Arc::new(Blind),
            regions: vec!["us-east-1".into()],
            retired: Vec::new(),
            on_demand: spend::on_demand_rates(&[]).unwrap(),
            every: Duration::from_millis(50),
            spot_ttl: Duration::from_secs(60),
            stale_after: Duration::from_millis(100),
            cap_usd_per_hour: 100.0,
            lambda_usd_per_instance_hour: None,
        },
        handle.clone(),
    ));
    let s = v
        .until_within(|s| s["fleet"]["spend"]["reason"] == "budget")
        .await;
    assert_eq!(
        s["fleet"]["spend"]["usd_per_hour"], 100.0,
        "{}",
        s["fleet"]["spend"]
    );
}

/// The launch cap already counts the Lambda tiles: an inventory the meter cannot list is
/// charged the cap, not the cap and the Lambda tiles a second time.
#[tokio::test]
async fn an_unknown_inventory_with_lambda_tiles_is_charged_the_cap_once() {
    use fcvm::fleet::coord::spend::{self, Billed, MeterConfig, MeterDriver, SpotPrice};
    struct Blind;
    #[async_trait::async_trait]
    impl MeterDriver for Blind {
        async fn instances(&self, _: &str) -> anyhow::Result<Vec<Billed>> {
            anyhow::bail!("DescribeInstances: UnauthorizedOperation")
        }
        async fn spot_prices(&self, _: &str, _: &[String]) -> anyhow::Result<Vec<SpotPrice>> {
            Ok(Vec::new())
        }
    }
    let config = Config {
        power_managed: true,
        fcvm_tiles: 4,
        ec2_max: 2,
        lambda_max: 2,
        fill_from_serving_hosts: true,
        daily_spend_usd: Some(1_000_000.0),
        ..Config::default()
    };
    let (_fake, handle, _ids, _agents, mut v) = two_spread_hosts(config).await;
    tokio::time::timeout(
        Duration::from_secs(10),
        handle.lambda.clone().wait_for(|l| l.len() == 2),
    )
    .await
    .expect("two Lambda tiles assigned")
    .unwrap();
    tokio::spawn(spend::run(
        MeterConfig {
            driver: Arc::new(Blind),
            regions: vec!["us-east-1".into()],
            retired: Vec::new(),
            on_demand: spend::on_demand_rates(&[]).unwrap(),
            every: Duration::from_millis(50),
            spot_ttl: Duration::from_secs(60),
            stale_after: Duration::from_millis(100),
            cap_usd_per_hour: 100.0,
            lambda_usd_per_instance_hour: Some(1.0),
        },
        handle.clone(),
    ));
    let s = v
        .until_within(|s| {
            s["fleet"]["spend"]["usd_per_hour"]
                .as_f64()
                .is_some_and(|r| r >= 100.0)
        })
        .await;
    assert_eq!(
        s["fleet"]["spend"]["usd_per_hour"], 100.0,
        "{}",
        s["fleet"]["spend"]
    );
}

/// The spend meter prices every host the fleet runs, a reclaimed host's replacement
/// included, and the budget trip it causes terminates all of them.
#[tokio::test]
async fn a_budget_trip_stops_every_awake_host_and_a_replacement() {
    use fcvm::fleet::coord::spend::{self, Billed, MeterConfig, MeterDriver, SpotPrice};
    struct Meter(Arc<fcvm::fleet::coord::hosts::FakeHosts>);
    #[async_trait::async_trait]
    impl MeterDriver for Meter {
        async fn instances(&self, region: &str) -> anyhow::Result<Vec<Billed>> {
            Ok(self
                .0
                .present(region)
                .into_iter()
                .map(|h| Billed {
                    id: h.id,
                    instance_type: "g4dn.metal".into(),
                    spot: false,
                    zone: h.zone.unwrap_or_default(),
                    tile: false,
                })
                .collect())
        }
        async fn spot_prices(&self, _: &str, _: &[String]) -> anyhow::Result<Vec<SpotPrice>> {
            Ok(Vec::new())
        }
    }
    let config = Config {
        power_managed: true,
        fcvm_tiles: 4,
        fill_from_serving_hosts: true,
        daily_spend_usd: Some(1.0),
        ..Config::default()
    };
    let (fake, handle, _ids, agents, mut v) = two_spread_hosts(config).await;
    // The replacement stays pending, so the drained host is not terminated for it.
    *fake.launch_state.lock().unwrap() = Some("pending".into());
    agents[1]
        .to_coord
        .send(AgentMsg::Draining {
            reason: "spot interruption notice".into(),
        })
        .unwrap();
    until_hosts(&fake, "the replacement beside both hosts", |f| {
        f.live_zones("us-east-1").len() == 3
    })
    .await;
    tokio::spawn(spend::run(
        MeterConfig {
            driver: Arc::new(Meter(fake.clone())),
            regions: vec!["us-east-1".into()],
            retired: Vec::new(),
            on_demand: spend::on_demand_rates(&[]).unwrap(),
            every: Duration::from_millis(50),
            spot_ttl: Duration::from_secs(60),
            stale_after: Duration::from_secs(300),
            cap_usd_per_hour: 0.0,
            lambda_usd_per_instance_hour: None,
        },
        handle.clone(),
    ));
    let s = v
        .until_within(|s| s["fleet"]["spend"]["reason"] == "budget")
        .await;
    assert_eq!(
        s["fleet"]["spend"]["instances"], 3,
        "{}",
        s["fleet"]["spend"]
    );
    v.until_within(|s| s["fleet"]["power"]["state"] == "asleep")
        .await;
    until_hosts(&fake, "every host terminated", |f| {
        f.present("us-east-1").is_empty()
    })
    .await;
}

/// No poster is taken while tiles are starting or a race relaunches them: their regions
/// would be black. (On a GPU host the first posters of two runs were black frames, taken
/// mid-race and while the first VMs started.)
#[tokio::test]
async fn no_poster_is_planned_while_tiles_start_or_race() {
    let config = Config {
        restart_cooldown_secs: 0,
        ..Config::default()
    };
    let (handle, _actor) = start(State::new(config, now_ms()), None, None, None, None, None);
    let mut agent = FakeAgent::connect(&handle, "gpu-a", 1);
    agent.assign().await;
    agent
        .to_coord
        .send(AgentMsg::Aggregate {
            frame_url: "ws://gpu-host.example:20200/frames".into(),
            ipv6: None,
            ipv4: None,
            v4_port: None,
        })
        .unwrap();
    // Nor while the tiles are still starting (the first poster of a GPU run was black).
    agent.report("slot-1", "restoring", 1);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        handle.poster_plan().await.is_none(),
        "a poster planned while a tile starts"
    );
    agent.report("slot-1", "running", 1);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while handle
        .poster_plan()
        .await
        .is_none_or(|p| p.sources.is_empty())
    {
        assert!(
            std::time::Instant::now() < deadline,
            "no plan before the race"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let r = handle
        .apply(Event::Intent {
            at: 0,
            viewer: "v-1".into(),
            client: Some("198.51.100.9".into()),
            id: "race".into(),
            name: "restart_now".into(),
            args: json!({}),
            check: None,
            secret: None,
        })
        .await
        .unwrap();
    assert_eq!(r.outcome, fleet_core::state::Outcome::Committed);
    assert!(
        handle.poster_plan().await.is_none(),
        "a poster planned during a race"
    );
    agent.report("slot-1", "running", 2);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while handle.poster_plan().await.is_none() {
        assert!(
            std::time::Instant::now() < deadline,
            "no plan after the race"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A poster capture waits for a frame from every source, so an aggregator with no region
/// (a host whose GPUs are all on standby, or the EC2 side with no tile) must not be one:
/// it never streams, and the whole capture would be discarded.
#[tokio::test]
async fn a_poster_plan_names_only_placed_aggregators() {
    let config = Config {
        max_tiles: 1,
        ..Config::default()
    };
    let (handle, _actor) = start(
        State::new(config, now_ms()),
        None,
        None,
        Some("ws://127.0.0.1:9/frames".into()),
        None,
        None,
    );
    let mut a = FakeAgent::connect(&handle, "gpu-a", 1);
    let slots = a.assign().await;
    assert!(slots[0].rect.is_some());
    a.report("slot-1", "running", 1);
    a.to_coord
        .send(AgentMsg::Aggregate {
            frame_url: "ws://gpu-a.example:20200/frames".into(),
            ipv6: None,
            ipv4: None,
            v4_port: None,
        })
        .unwrap();
    // gpu-b's only GPU is on standby: max_tiles is taken by gpu-a.
    let b = FakeAgent::connect(&handle, "gpu-b", 1);
    b.to_coord
        .send(AgentMsg::Aggregate {
            frame_url: "ws://gpu-b.example:20200/frames".into(),
            ipv6: None,
            ipv4: None,
            v4_port: None,
        })
        .unwrap();
    // A scrub after it on the same connection shows when gpu-b's aggregate is applied.
    b.to_coord
        .send(AgentMsg::Scrub {
            slot: "slot-2".into(),
            sbdf: "0000:01:00.0".into(),
            ok: true,
            error: None,
        })
        .unwrap();
    let mut snaps = handle.snapshot.clone();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let v: Value = serde_json::from_str(snaps.borrow_and_update().text()).unwrap();
            if v["state"]["counters"]["scrubs"] == 1 {
                return;
            }
            snaps.changed().await.unwrap();
        }
    })
    .await
    .expect("gpu-b's messages applied");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let plan = loop {
        if let Some(p) = handle
            .poster_plan()
            .await
            .filter(|p| p.sources.iter().any(|u| u.contains("gpu-a")))
        {
            break p;
        }
        assert!(std::time::Instant::now() < deadline, "no plan");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(
        plan.sources,
        vec!["ws://gpu-a.example:20200/frames".to_string()]
    );
}

/// An agent that dials in over `/agent` speaks the same messages, one per text frame: its
/// hello brings the scene and the assignment, and closing the socket takes the host out.
#[tokio::test]
async fn an_agent_can_dial_the_agent_websocket() {
    let c = coordinator_with(Opts::default()).await;
    let agent_url = c.url.replace("/live", "/agent");
    let (mut ws, _) = fcvm::tls_provider::ws_connect(agent_url.as_str())
        .await
        .unwrap();
    let hello = json!({"type": "hello", "host": "gpu-dial", "arch": "x86_64",
        "gpus": [{"sbdf": "0000:01:00.0", "name": "Tesla T4"}], "capacity": 1});
    ws.send(Message::Text(hello.to_string().into()))
        .await
        .unwrap();
    let mut kinds = Vec::new();
    while kinds.len() < 2 {
        let m = tokio::time::timeout(Duration::from_secs(10), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if let Message::Text(t) = m {
            let v: Value = serde_json::from_str(&t).unwrap();
            kinds.push(v["type"].as_str().unwrap().to_string());
        }
    }
    assert_eq!(kinds, vec!["scene", "assign"]);
    let mut v = Viewer::connect(&c.url).await;
    v.until(|s| s["fleet"]["n"] == 1).await;
    ws.close(None).await.unwrap();
    v.until(|s| s["fleet"]["n"] == 0).await;
}

/// A fake versioned S3. PUT adds a version of the body at the path and answers its ETag,
/// which is a hash of the body as a single-part PUT's is, honouring `If-Match` and
/// `If-None-Match: *` with 412 as S3 does (a PUT with neither replaces whatever is there);
/// GET returns the newest version or 404, `?versionId=` that version, and
/// `GET /<bucket>?prefix=<key>&versions=` lists the versions newest first. Every request
/// must be SigV4-signed with the payload's hash. `deny` answers 403 to everything,
/// `lose_put_answer` stores the next PUT and answers it 500, and a GET of the version named
/// in `unreadable` answers 503.
/// A path and a body to put there.
type PathAndBody = (String, Vec<u8>);

/// Per path, its versions oldest first: (version id, body).
type Versions = BTreeMap<String, Vec<(String, Vec<u8>)>>;

#[derive(Clone, Default)]
struct FakeS3 {
    objects: Arc<std::sync::Mutex<Versions>>,
    next: Arc<std::sync::atomic::AtomicU64>,
    deny: Arc<std::sync::atomic::AtomicBool>,
    lose_put_answer: Arc<std::sync::atomic::AtomicBool>,
    unreadable: Arc<std::sync::Mutex<Option<String>>>,
    /// A version another writer puts at this path just before the next version listing is
    /// served (between a GET and the listing that follows it).
    on_list: Arc<std::sync::Mutex<Option<PathAndBody>>>,
}

fn fake_etag(body: &[u8]) -> String {
    use sha2::Digest;
    format!("\"{}\"", hex::encode(&sha2::Sha256::digest(body)[..16]))
}

impl FakeS3 {
    fn latest(&self, path: &str) -> Option<Vec<u8>> {
        self.objects
            .lock()
            .unwrap()
            .get(path)
            .and_then(|v| v.last())
            .map(|(_, b)| b.clone())
    }

    /// Add a version as another writer would, bypassing the conditions.
    fn put_version(&self, path: &str, body: Vec<u8>) {
        let id = format!(
            "v{}",
            self.next.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        );
        self.objects
            .lock()
            .unwrap()
            .entry(path.to_string())
            .or_default()
            .push((id, body));
    }
}

async fn fake_s3(s3: FakeS3) -> String {
    use axum::body::Bytes;
    use axum::http::{HeaderMap, Method, StatusCode, Uri};
    let app = axum::Router::new()
        .fallback(
            |axum::extract::State(s3): axum::extract::State<FakeS3>,
             method: Method,
             uri: Uri,
             headers: HeaderMap,
             body: Bytes| async move {
                use axum::response::IntoResponse;
                use sha2::Digest;
                if uri.path() == "/fleet-state/drills/prod-budget-day" {
                    assert_eq!(headers["range"], "bytes=0-10");
                }
                if s3.deny.load(std::sync::atomic::Ordering::SeqCst) {
                    return StatusCode::FORBIDDEN.into_response();
                }
                let auth = headers
                    .get("authorization")
                    .map(|v| v.to_str().unwrap().to_string());
                assert!(
                    auth.as_deref().is_some_and(|a| a
                        .starts_with("AWS4-HMAC-SHA256 Credential=AKIDFORTESTS/")
                        && a.contains("/s3/aws4_request")),
                    "{auth:?}"
                );
                assert_eq!(
                    headers["x-amz-content-sha256"].to_str().unwrap(),
                    hex::encode(sha2::Sha256::digest(&body))
                );
                let query: BTreeMap<String, String> = uri
                    .query()
                    .unwrap_or("")
                    .split('&')
                    .filter(|p| !p.is_empty())
                    .map(|p| {
                        let (k, v) = p.split_once('=').unwrap_or((p, ""));
                        (k.to_string(), v.replace("%2F", "/"))
                    })
                    .collect();
                let path = uri.path().to_string();
                match method {
                    Method::PUT => {
                        let id = format!(
                            "v{}",
                            s3.next.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                        );
                        let mut o = s3.objects.lock().unwrap();
                        let current = o.get(&path).and_then(|v| v.last()).map(|(_, b)| fake_etag(b));
                        let header = |n: &str| headers.get(n).map(|v| v.to_str().unwrap().to_string());
                        let refused = match (header("if-match"), header("if-none-match")) {
                            (Some(m), _) => current.as_deref() != Some(m.as_str()),
                            (None, Some(n)) if n == "*" => current.is_some(),
                            _ => false,
                        };
                        if refused {
                            return StatusCode::PRECONDITION_FAILED.into_response();
                        }
                        o.entry(path).or_default().push((id, body.to_vec()));
                        if s3.lose_put_answer.swap(false, std::sync::atomic::Ordering::SeqCst) {
                            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                        }
                        (StatusCode::OK, [("etag", fake_etag(&body))]).into_response()
                    }
                    Method::GET if query.contains_key("versions") => {
                        if let Some((p, b)) = s3.on_list.lock().unwrap().take() {
                            s3.put_version(&p, b);
                        }
                        let bucket = path.trim_matches('/').to_string();
                        let prefix = query.get("prefix").cloned().unwrap_or_default();
                        let mut xml = String::from("<ListVersionsResult>");
                        for (p, versions) in s3.objects.lock().unwrap().iter() {
                            let Some(key) = p.strip_prefix(&format!("/{bucket}/")) else {
                                continue;
                            };
                            if !key.starts_with(&prefix) {
                                continue;
                            }
                            for (i, (id, _)) in versions.iter().enumerate().rev() {
                                xml.push_str(&format!(
                                    "<Version><Key>{key}</Key><VersionId>{id}</VersionId><IsLatest>{}</IsLatest></Version>",
                                    i + 1 == versions.len()
                                ));
                            }
                        }
                        xml.push_str("</ListVersionsResult>");
                        (StatusCode::OK, xml).into_response()
                    }
                    Method::GET => {
                        if query.contains_key("versionId")
                            && *s3.unreadable.lock().unwrap() == query.get("versionId").cloned()
                        {
                            return StatusCode::SERVICE_UNAVAILABLE.into_response();
                        }
                        let o = s3.objects.lock().unwrap();
                        let found = o.get(&path).and_then(|v| match query.get("versionId") {
                            Some(id) => v.iter().find(|(e, _)| e == id),
                            None => v.last(),
                        });
                        match found {
                            Some((id, b)) => (
                                StatusCode::OK,
                                [("etag", fake_etag(b)), ("x-amz-version-id", id.clone())],
                                b.clone(),
                            )
                                .into_response(),
                            None => StatusCode::NOT_FOUND.into_response(),
                        }
                    }
                    _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
                }
            },
        )
        .with_state(s3);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    base
}

#[tokio::test]
async fn a_missing_or_off_budget_marker_clears_the_override_but_a_failed_read_does_not() {
    use fcvm::fleet::coord::spend::read_drill;
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDFORTESTS");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-for-tests");
    let s3 = FakeS3::default();
    let base = fake_s3(s3.clone()).await;
    let obj =
        store::S3Object::with_endpoint("fleet-state", "drills/prod-budget-day", "us-east-2", &base)
            .unwrap();
    let path = "/fleet-state/drills/prod-budget-day";
    assert_eq!(read_drill(&obj).await.unwrap(), None);
    s3.put_version(path, b"2000-02-29".to_vec());
    assert_eq!(read_drill(&obj).await.unwrap(), Some(11_016));
    s3.deny.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(read_drill(&obj)
        .await
        .unwrap_err()
        .to_string()
        .contains("403"));
    s3.deny.store(false, std::sync::atomic::Ordering::SeqCst);
    s3.put_version(path, b"truncated!!".to_vec());
    assert!(read_drill(&obj).await.is_err());
    s3.put_version(path, b"off".to_vec());
    assert_eq!(read_drill(&obj).await.unwrap(), None);
}

/// With --state-bucket the state is one S3 object: none at first, the last state written
/// at shutdown, read back whole; a refused read is an error, never an empty state.
#[tokio::test]
async fn the_state_lives_in_s3_and_a_refused_read_is_an_error() {
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDFORTESTS");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-for-tests");
    let s3 = FakeS3::default();
    let base = fake_s3(s3.clone()).await;
    let obj =
        || store::S3Object::with_endpoint("fleet-state", "state.json", "us-east-2", &base).unwrap();
    assert!(obj().load().await.unwrap().is_none(), "no object yet");
    let (handle, actor) = start(
        State::new(
            Config {
                light_interval_ms: 0,
                ..Config::default()
            },
            1_000,
        ),
        Some(store::spawn_s3_writer(obj()).0),
        None,
        None,
        None,
        None,
    );
    let mut last = 0;
    for i in 0..3 {
        last = handle
            .apply(Event::Intent {
                at: 0,
                viewer: "v-1".into(),
                client: Some("198.51.100.9".into()),
                id: format!("l-{i}"),
                name: "light".into(),
                args: light(i as f64),
                check: None,
                secret: None,
            })
            .await
            .unwrap()
            .version;
    }
    let final_version = shutdown_at_final_version(&handle, actor, last).await;
    assert!(s3
        .objects
        .lock()
        .unwrap()
        .contains_key("/fleet-state/state.json"));
    let back = obj().load().await.unwrap().expect("the state object");
    assert_eq!(back.version, final_version);
    for i in 0..3 {
        assert!(
            back.receipts.contains_key(&format!("l-{i}")),
            "receipt l-{i}"
        );
    }
    s3.deny.store(true, std::sync::atomic::Ordering::SeqCst);
    let e = obj().load().await.unwrap_err();
    assert!(format!("{e:#}").contains("403"), "{e:#}");
}

/// Two coordinators that write one state object: every write is conditional on the object
/// this writer last read or wrote, so the second writer's write fails instead of replacing
/// what the first acknowledged, and its writer stops writing and says so.
#[tokio::test]
async fn a_second_writer_of_the_state_object_loses_and_stops() {
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDFORTESTS");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-for-tests");
    let s3 = FakeS3::default();
    let base = fake_s3(s3.clone()).await;
    let obj =
        || store::S3Object::with_endpoint("fleet-state", "state.json", "us-east-2", &base).unwrap();
    let lost = |e: anyhow::Error| e.downcast_ref::<store::LostWrite>().is_some();
    // Each writer's states differ, as two coordinators' do: S3's ETag is a hash of the body.
    let state = |version: u64| {
        let mut s = State::new(Config::default(), 1_000);
        s.version = version;
        serde_json::to_vec(&s).unwrap()
    };
    let bytes = state(1);
    let (a, b) = (obj(), obj());
    assert!(a.load().await.unwrap().is_none());
    assert!(b.load().await.unwrap().is_none());
    a.put(&state(10)).await.unwrap();
    let e = b.put(&state(20)).await.unwrap_err();
    assert!(
        lost(e),
        "the second first write replaced the first writer's object"
    );
    a.put(&state(11)).await.unwrap();
    // A writer that read the object since writes it, and the other one loses then.
    b.load().await.unwrap();
    b.put(&state(21)).await.unwrap();
    assert!(lost(a.put(&state(12)).await.unwrap_err()));
    // Through the writer task: the write is answered not stored, the writer says it lost,
    // and a later state is not written at all.
    let c = obj();
    c.load().await.unwrap();
    s3.put_version("/fleet-state/state.json", state(30));
    let (tx, mut gone) = store::spawn_s3_writer(c);
    let ask = |tx: &store::StoreTx| {
        let (ack, done) = tokio::sync::oneshot::channel();
        tx.send(store::StoreCmd {
            bytes: Some(Arc::new(bytes.clone())),
            ack: Some(ack),
        })
        .unwrap();
        done
    };
    assert!(!ask(&tx).await.unwrap(), "a lost write is not stored");
    tokio::time::timeout(Duration::from_secs(5), gone.wait_for(|l| *l))
        .await
        .expect("the writer says it lost")
        .unwrap();
    let versions = s3.objects.lock().unwrap()["/fleet-state/state.json"].len();
    assert!(!ask(&tx).await.unwrap());
    assert_eq!(
        s3.objects.lock().unwrap()["/fleet-state/state.json"].len(),
        versions,
        "a writer that lost writes nothing more"
    );
}

/// A newest state object that does not parse does not stop the coordinator: it resumes from
/// the newest earlier version that parses (the bucket keeps versions), and its next write is
/// conditional on the newest version, so it replaces the broken one. With no version that
/// parses it is an error.
#[tokio::test]
async fn an_unreadable_state_object_resumes_from_the_newest_version_that_parses() {
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDFORTESTS");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-for-tests");
    let s3 = FakeS3::default();
    let base = fake_s3(s3.clone()).await;
    let path = "/fleet-state/state.json";
    let mut old = State::new(Config::default(), 1_000);
    old.version = 40;
    let mut good = old.clone();
    good.version = 41;
    good.fleet.race_count = 7;
    s3.put_version(path, serde_json::to_vec(&old).unwrap());
    s3.put_version(path, serde_json::to_vec(&good).unwrap());
    s3.put_version(path, b"{\"version\": 42, \"fleet\": ".to_vec());
    s3.put_version(path, b"not json".to_vec());
    let obj =
        store::S3Object::with_endpoint("fleet-state", "state.json", "us-east-2", &base).unwrap();
    let back = obj.load().await.unwrap().expect("an earlier version");
    assert_eq!((back.version, back.fleet.race_count), (41, 7));
    obj.put(&serde_json::to_vec(&back).unwrap()).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<State>(&s3.latest(path).unwrap())
            .unwrap()
            .version,
        41
    );
    // Nothing parses.
    let other = "/fleet-state/other.json";
    s3.put_version(other, b"[]".to_vec());
    s3.put_version(other, b"not json".to_vec());
    let obj =
        store::S3Object::with_endpoint("fleet-state", "other.json", "us-east-2", &base).unwrap();
    let e = obj.load().await.unwrap_err();
    assert!(format!("{e:#}").contains("no earlier version"), "{e:#}");
}

/// The last state a fake store stored.
type StoredSlot = Arc<std::sync::Mutex<Option<Arc<Vec<u8>>>>>;

/// A fake store that keeps an unwritten state, as the real writers do, and fails every write
/// while `failing` is set. The last stored state is in the returned slot.
fn failing_store(failing: Arc<std::sync::atomic::AtomicBool>) -> (store::StoreTx, StoredSlot) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<store::StoreCmd>();
    let stored = Arc::new(std::sync::Mutex::new(None::<Arc<Vec<u8>>>));
    let s2 = stored.clone();
    tokio::spawn(async move {
        let mut pending: Option<Arc<Vec<u8>>> = None;
        while let Some(cmd) = rx.recv().await {
            if cmd.bytes.is_some() {
                pending = cmd.bytes;
            }
            if pending.is_some() && !failing.load(std::sync::atomic::Ordering::SeqCst) {
                *s2.lock().unwrap() = pending.take();
            }
            if let Some(a) = cmd.ack {
                let _ = a.send(pending.is_none());
            }
        }
    });
    (tx, stored)
}

/// A committed receipt tells the viewer its change is made, so it is sent only once a stored
/// state holds the change: while every write fails the viewer hears nothing, and once one is
/// stored the receipt comes, and the stored state holds it. A refusal changes nothing and is
/// answered at once.
#[tokio::test]
async fn a_receipt_is_sent_only_once_a_stored_state_holds_its_change() {
    let failing = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (tx, stored) = failing_store(failing.clone());
    let c = coordinator_with(Opts {
        store: Some(tx),
        ..Opts::default()
    })
    .await;
    let mut refused = Viewer::connect_from(&c.url, Some("198.51.100.30")).await;
    refused
        .intent(
            "bad-1",
            "light",
            json!({"pos": [1.0e9, 0.0, 0.0], "color": [1, 1, 1]}),
        )
        .await;
    let r = tokio::time::timeout(Duration::from_secs(1), refused.receipt("bad-1"))
        .await
        .expect("a refusal is answered at once");
    assert_eq!(r["outcome"], "refused");
    let mut v = Viewer::connect_from(&c.url, Some("198.51.100.31")).await;
    v.intent("l-0", "light", light(0.0)).await;
    // A refusal on the same connection is not held behind the commit waiting for the store.
    v.intent(
        "bad-2",
        "light",
        json!({"pos": [1.0e9, 0.0, 0.0], "color": [1, 1, 1]}),
    )
    .await;
    let r = tokio::time::timeout(Duration::from_secs(1), v.receipt("bad-2"))
        .await
        .expect("a refusal is answered while an earlier commit waits for the store");
    assert_eq!(r["outcome"], "refused");
    // The store ticks once a second: three ticks pass with every write failing.
    assert!(
        tokio::time::timeout(Duration::from_secs(3), v.receipt("l-0"))
            .await
            .is_err(),
        "a receipt was sent before any stored state held its change"
    );
    failing.store(false, std::sync::atomic::Ordering::SeqCst);
    let r = tokio::time::timeout(Duration::from_secs(5), v.receipt("l-0"))
        .await
        .expect("the receipt once a write holding it is stored");
    assert_eq!(r["outcome"], "committed");
    let bytes = stored.lock().unwrap().clone().expect("a stored state");
    let state: State = serde_json::from_slice(&bytes).unwrap();
    assert!(state.receipts.contains_key("l-0"));
    assert!(state.version >= r["version"].as_u64().unwrap());
}

/// A PUT that S3 stored but whose answer was lost: the retry is refused (412) by the
/// coordinator's own write, which is not another writer. The object is one of the bodies it
/// sent, so it writes on it, and a later state is stored on top.
#[tokio::test]
async fn a_write_whose_answer_was_lost_is_not_taken_for_another_writer() {
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDFORTESTS");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-for-tests");
    let s3 = FakeS3::default();
    let base = fake_s3(s3.clone()).await;
    let path = "/fleet-state/state.json";
    let state = |version: u64| {
        let mut s = State::new(Config::default(), 1_000);
        s.version = version;
        serde_json::to_vec(&s).unwrap()
    };
    let (tx, lost) = store::spawn_s3_writer(
        store::S3Object::with_endpoint("fleet-state", "state.json", "us-east-2", &base).unwrap(),
    );
    let write = |bytes: Vec<u8>| {
        let (ack, done) = tokio::sync::oneshot::channel();
        tx.send(store::StoreCmd {
            bytes: Some(Arc::new(bytes)),
            ack: Some(ack),
        })
        .unwrap();
        done
    };
    assert!(write(state(1)).await.unwrap());
    // The second write is stored, and its answer lost.
    s3.lose_put_answer
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(!write(state(2)).await.unwrap(), "no answer, not stored");
    assert_eq!(s3.latest(path), Some(state(2)), "S3 stored it");
    // The writer sends a newer state on the old ETag.
    assert!(
        write(state(3)).await.unwrap(),
        "a write refused only by this coordinator's own earlier write is stored"
    );
    assert!(!*lost.borrow(), "the writer did not stop");
    assert_eq!(s3.latest(path), Some(state(3)));
}

/// Recovery from an unreadable object starts below the version its GET read. When another
/// writer replaces the object between that GET and the version listing, the newest listed
/// version is the replacement, which parses: the object is read again and the coordinator
/// starts from it, not from a version older than both.
#[tokio::test]
async fn recovery_reads_again_when_the_object_is_replaced_meanwhile() {
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDFORTESTS");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-for-tests");
    let s3 = FakeS3::default();
    let base = fake_s3(s3.clone()).await;
    let path = "/fleet-state/state.json";
    let state = |version: u64| {
        let mut s = State::new(Config::default(), 1_000);
        s.version = version;
        serde_json::to_vec(&s).unwrap()
    };
    s3.put_version(path, state(40));
    s3.put_version(path, b"not json".to_vec());
    *s3.on_list.lock().unwrap() = Some((path.to_string(), state(42)));
    let obj =
        store::S3Object::with_endpoint("fleet-state", "state.json", "us-east-2", &base).unwrap();
    let back = obj.load().await.unwrap().expect("a state");
    assert_eq!(back.version, 42, "the replacement, not an older version");
}

/// Recovery from an unreadable newest object stops at an earlier version it cannot read
/// (503): that version may hold changes the older ones lack, so loading an older one past it
/// could drop them. A version that is gone (404) is passed over.
#[tokio::test]
async fn recovery_stops_at_an_earlier_version_it_cannot_read() {
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDFORTESTS");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-for-tests");
    let s3 = FakeS3::default();
    let base = fake_s3(s3.clone()).await;
    let path = "/fleet-state/state.json";
    let mut old = State::new(Config::default(), 1_000);
    old.version = 40;
    let mut newer = old.clone();
    newer.version = 41;
    s3.put_version(path, serde_json::to_vec(&old).unwrap());
    s3.put_version(path, serde_json::to_vec(&newer).unwrap());
    s3.put_version(path, b"not json".to_vec());
    // The fake numbers versions v0, v1, v2 in the order they were put: v1 is `newer`.
    *s3.unreadable.lock().unwrap() = Some("v1".into());
    let obj =
        store::S3Object::with_endpoint("fleet-state", "state.json", "us-east-2", &base).unwrap();
    let e = obj.load().await.unwrap_err();
    assert!(format!("{e:#}").contains("503"), "{e:#}");
    *s3.unreadable.lock().unwrap() = None;
    let back = obj.load().await.unwrap().expect("a version");
    assert_eq!(back.version, 41);
}

/// The test's own coordinator dies with the test (SIGKILL on the parent's death, the parent
/// rechecked after the fork), as tests/common/mod.rs::set_test_pdeathsig does for the VM
/// tests: nextest's SIGKILL skips kill_on_drop.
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
/// repository's per-hop teardown rule asks, and starts from an empty environment, so a shell
/// with deployment settings (FLEET_HOST_TEMPLATES, AWS credentials) cannot reach real capacity.
#[test]
fn every_fcvm_this_file_spawns_dies_with_the_test() {
    let src = include_str!("test_fleet_coord.rs");
    let needle = concat!("Command::new(env!(\"CARGO_BIN_", "EXE_fcvm\"))");
    let mut found = 0;
    for (i, _) in src.match_indices(needle) {
        found += 1;
        let after: String = src[i..].lines().take(24).collect::<Vec<_>>().join("\n");
        assert!(
            after.contains("arm_test_pdeathsig(&mut"),
            "a spawn without a parent-death signal:\n{after}"
        );
        assert!(
            after.contains(".env_clear()"),
            "a spawn that inherits the test's environment:\n{after}"
        );
    }
    assert!(found > 0, "the check found no spawn to look at");
}

/// An EC2 driver that counts its sweeps and launches nothing.
#[derive(Default)]
struct CountingSweeps {
    sweeps: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl ec2::Ec2Driver for CountingSweeps {
    async fn launch(&self, _tile: &str) -> Result<ec2::Launched, ec2::LaunchError> {
        Err(ec2::LaunchError::Failed(anyhow::anyhow!(
            "no launches in this test"
        )))
    }
    async fn ready(&self, _tile: &str, l: &ec2::Launched) -> anyhow::Result<ec2::Launched> {
        Ok(l.clone())
    }
    async fn terminate(&self, _instance: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn post_scene(
        &self,
        _tile: &str,
        _l: &ec2::Launched,
        _body: &fleet_core::protocol::RendererScene,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn post_budget(
        &self,
        _tile: &str,
        _l: &ec2::Launched,
        _body: &fleet_core::protocol::BudgetBody,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn health(&self, _tile: &str, _l: &ec2::Launched) -> anyhow::Result<serde_json::Value> {
        anyhow::bail!("no renderer")
    }
    async fn sweep(&self) -> anyhow::Result<usize> {
        self.sweeps
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(0)
    }
}

/// A starting coordinator sweeps the EC2 tiles an earlier one left only once its first state
/// write is stored, which the conditional PUT makes a proof that it owns the state object: a
/// coordinator that lost the object to another one never sweeps that one's tiles.
#[tokio::test]
async fn the_startup_ec2_sweep_waits_for_a_stored_write() {
    let failing = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (tx, _stored) = failing_store(failing.clone());
    let driver = Arc::new(CountingSweeps::default());
    let (_handle, _actor) = start(
        State::new(Config::default(), now_ms()),
        Some(tx),
        Some(driver.clone()),
        None,
        None,
        None,
    );
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        driver.sweeps.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "swept before any write was stored"
    );
    failing.store(false, std::sync::atomic::Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(5), async {
        while driver.sweeps.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the sweep once a write is stored");
}

/// A committed word's receipt waits for the store, so while writes fail a page's words wait
/// too. A word id sent again joins the one waiting (one receipt, not one per copy), and past
/// `WORDS_WAITING` waiting words a new one is refused at once, unrecorded, so a store outage
/// cannot pile up a connection's tasks.
#[tokio::test]
async fn words_waiting_for_the_store_are_joined_and_capped() {
    let failing = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (tx, _stored) = failing_store(failing.clone());
    let c = coordinator_with(Opts {
        config: Config {
            word_interval_ms: 0,
            light_interval_ms: 0,
            ..Config::default()
        },
        store: Some(tx),
        ..Opts::default()
    })
    .await;
    let mut v = Viewer::connect_from(&c.url, Some("198.51.100.40")).await;
    v.intent("w-0", "word", json!({"text": "w0"})).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    for _ in 0..50 {
        v.intent("w-0", "word", json!({"text": "w0"})).await;
    }
    for i in 1..live::WORDS_WAITING {
        v.intent(&format!("w-{i}"), "word", json!({"text": format!("w{i}")}))
            .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let over = format!("w-{}", live::WORDS_WAITING);
    v.intent(&over, "word", json!({"text": "over"})).await;
    let r = tokio::time::timeout(Duration::from_secs(1), v.receipt(&over))
        .await
        .expect("a word past the cap is answered at once");
    assert_eq!(r["outcome"], "refused", "{r}");
    assert_eq!(r["reason"], live::WORDS_WAITING_REFUSAL);
    assert_eq!(r["version"], 0, "not recorded: it may be sent again");
    failing.store(false, std::sync::atomic::Ordering::SeqCst);
    let until = Instant::now() + Duration::from_secs(3);
    while tokio::time::timeout(until.saturating_duration_since(Instant::now()), v.recv())
        .await
        .is_ok()
    {}
    let first: Vec<&Value> = v.receipts.iter().filter(|r| r["id"] == "w-0").collect();
    assert_eq!(first.len(), 1, "one receipt for one word id: {first:?}");
    assert_eq!(first[0]["outcome"], "committed");
}

/// A claim that ends while its receipt waits for the store (here: writes fail for longer
/// than the claim lasts) is still told to its page once the receipt goes, as ended, so the
/// page does not wait for a GPU that is gone.
#[tokio::test]
async fn a_claim_that_ends_while_its_receipt_waits_is_told_as_ended() {
    let failing = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (tx, _stored) = failing_store(failing.clone());
    let c = coordinator_with(Opts {
        config: Config {
            max_tiles: 1,
            claim_secs: 1,
            light_interval_ms: 0,
            ..Config::default()
        },
        store: Some(tx),
        ..Opts::default()
    })
    .await;
    let mut agent = FakeAgent::connect(&c.handle, "gpu-a", 2);
    agent.assign().await;
    let mut v = Viewer::connect(&c.url).await;
    v.until(|s| s["fleet"]["n"] == 1).await;
    v.intent("c-0", "claim_gpu", claim_args()).await;
    // The claim lasts 1 s; the store ticks find every write failing for 3 s.
    tokio::time::sleep(Duration::from_secs(3)).await;
    failing.store(false, std::sync::atomic::Ordering::SeqCst);
    let r = tokio::time::timeout(Duration::from_secs(5), v.receipt("c-0"))
        .await
        .expect("the receipt once stored");
    assert_eq!(r["outcome"], "committed", "{r}");
    let m = tokio::time::timeout(
        Duration::from_secs(5),
        v.message_where("claim", |m| m["claim"]["phase"] == "ended"),
    )
    .await
    .expect("the page is told its claim ended");
    assert_eq!(m["claim"]["ended"], "expired");
}

/// A viewer whose claim ended while its receipt waited for the store, and that claimed again
/// meanwhile, is told the first claim ended: the first claim's watcher stays with its own
/// session instead of taking up the second, which has a watcher of its own.
#[tokio::test]
async fn a_claims_watcher_stays_with_its_own_session() {
    let failing = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (tx, _stored) = failing_store(failing.clone());
    let c = coordinator_with(Opts {
        config: Config {
            max_tiles: 1,
            claim_secs: 1,
            claim_cooldown_secs: 0,
            light_interval_ms: 0,
            ..Config::default()
        },
        store: Some(tx),
        ..Opts::default()
    })
    .await;
    let mut agent = FakeAgent::connect(&c.handle, "gpu-a", 2);
    agent.assign().await;
    let mut v = Viewer::connect(&c.url).await;
    v.until(|s| s["fleet"]["n"] == 1).await;
    v.intent("c-0", "claim_gpu", claim_args()).await;
    // The first claim lasts 1 s; the second comes while every write still fails.
    tokio::time::sleep(Duration::from_secs(2)).await;
    v.intent("c-1", "claim_gpu", claim_args()).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    failing.store(false, std::sync::atomic::Ordering::SeqCst);
    for id in ["c-0", "c-1"] {
        let r = tokio::time::timeout(Duration::from_secs(5), v.receipt(id))
            .await
            .expect("the receipt once stored");
        assert_eq!(r["outcome"], "committed", "{r}");
    }
    let ended = tokio::time::timeout(
        Duration::from_secs(5),
        v.message_where("claim", |m| {
            m["claim"]["id"] == "claim-1" && m["claim"]["phase"] == "ended"
        }),
    )
    .await
    .expect("the first claim is told ended");
    assert_eq!(ended["claim"]["ended"], "expired");
    tokio::time::timeout(
        Duration::from_secs(5),
        v.message_where("claim", |m| m["claim"]["id"] == "claim-2"),
    )
    .await
    .expect("the second claim is told");
}

/// `fcvm fleet coord` on a state file, its stderr echoed to the test's, and its `/live` URL.
struct CoordProcess {
    child: tokio::process::Child,
    url: String,
    /// Its stderr, the agent commands' included, until the last writer closes it.
    stderr: tokio::sync::mpsc::UnboundedReceiver<String>,
}

async fn coord_process(state: &std::path::Path) -> CoordProcess {
    coord_process_with(state, &[]).await
}

async fn coord_process_with(state: &std::path::Path, extra: &[&str]) -> CoordProcess {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_fcvm"));
    // Nothing from the shell that runs the test: an operator's FLEET_* or AWS settings would
    // turn on host launches, EC2 tiles or an S3 store in a test of a local state file.
    cmd.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    }
    cmd.args([
        "fleet",
        "coord",
        "--listen",
        "127.0.0.1:0",
        "--max-tiles",
        "1",
    ])
    .arg("--state-file")
    .arg(state)
    .env("RUST_LOG", "fcvm=info")
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::piped())
    .kill_on_drop(true);
    arm_test_pdeathsig(&mut cmd);
    cmd.args(extra);
    let mut child = cmd.spawn().unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let (addr_tx, addr_rx) = tokio::sync::oneshot::channel::<String>();
    let (line_tx, stderr) = tokio::sync::mpsc::unbounded_channel();
    // Read stderr to its end, so the process never blocks on a full pipe.
    tokio::spawn(async move {
        let mut addr_tx = Some(addr_tx);
        while let Ok(Some(l)) = lines.next_line().await {
            eprintln!("coord: {l}");
            let _ = line_tx.send(l.clone());
            if let Some(a) = l.strip_prefix("fleet coordinator listening on ") {
                if let Some(t) = addr_tx.take() {
                    let _ = t.send(a.trim().to_string());
                }
            }
        }
    });
    let addr = tokio::time::timeout(Duration::from_secs(30), addr_rx)
        .await
        .expect("the coordinator listens within 30 s")
        .expect("the coordinator printed its address");
    CoordProcess {
        child,
        url: format!("ws://{addr}/live"),
        stderr,
    }
}

/// SIGTERM to a coordinator process stops its agent commands before it exits (#3002): it
/// closes an agent's input, waits for the agent's cleanup and logs its exit. The agent holds
/// its cleanup until the test has seen the input end, so a coordinator that does not wait
/// cannot log that exit.
#[tokio::test]
async fn a_coordinator_process_stops_its_agent_commands_on_sigterm() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("agent.sh");
    std::fs::write(
        &script,
        "echo agent-up >&2\ncat >/dev/null\necho agent-input-ended >&2\n\
         read go < \"$1/gate\"\n: > \"$1/cleaned\"\n",
    )
    .unwrap();
    let gate = dir.path().join("gate");
    nix::unistd::mkfifo(&gate, nix::sys::stat::Mode::S_IRWXU).unwrap();
    // Opened for both directions, so that neither this open nor the write blocks.
    let mut gate = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&gate)
        .unwrap();
    let agent = shell_words::join(["sh", script.to_str().unwrap(), dir.path().to_str().unwrap()]);
    let mut coord =
        coord_process_with(&dir.path().join("fleet.json"), &["--agent-cmd", &agent]).await;
    // A viewer's first snapshot: the coordinator is serving, so its signal handlers are set.
    let mut viewer = Viewer::connect(&coord.url).await;
    viewer.until_within(|_| true).await;

    async fn line(coord: &mut CoordProcess, wanted: &str) {
        let read = async {
            while let Some(l) = coord.stderr.recv().await {
                if l == wanted {
                    return;
                }
            }
            panic!("the coordinator's stderr closed with no line {wanted:?}");
        };
        tokio::time::timeout(Duration::from_secs(120), read)
            .await
            .unwrap_or_else(|_| panic!("no line {wanted:?} in 120 s"));
    }
    line(&mut coord, "agent-up").await;
    let pid = nix::unistd::Pid::from_raw(coord.child.id().unwrap() as i32);
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).unwrap();
    line(&mut coord, "agent-input-ended").await;
    gate.write_all(b"go\n").unwrap();

    let ended = async {
        let status = coord.child.wait().await.unwrap();
        let mut rest = Vec::new();
        while let Some(l) = coord.stderr.recv().await {
            rest.push(l);
        }
        (status, rest)
    };
    let (status, rest) = tokio::time::timeout(Duration::from_secs(120), ended)
        .await
        .expect("the coordinator exits");
    assert!(status.success(), "{status}");
    assert!(
        rest.iter().any(|l| l.contains("agent exited")),
        "the coordinator exited without waiting for its agent command"
    );
    assert!(dir.path().join("cleaned").exists(), "the agent was killed");
}

/// `fcvm fleet coord --lease` on the fake S3's `fleet-state/state.json`, with its stderr.
struct LeasedProcess {
    child: tokio::process::Child,
    stderr: tokio::sync::mpsc::UnboundedReceiver<String>,
}

const LEASED_STATE: &str = "/fleet-state/state.json";

impl LeasedProcess {
    fn start(s3: &str, extra: &[&str]) -> LeasedProcess {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_fcvm"));
        cmd.env_clear();
        arm_test_pdeathsig(&mut cmd);
        if let Some(path) = std::env::var_os("PATH") {
            cmd.env("PATH", path);
        }
        cmd.args([
            "fleet",
            "coord",
            "--listen",
            "127.0.0.1:0",
            "--max-tiles",
            "1",
        ])
        .args(["--state-bucket", "fleet-state", "--state-key", "state.json"])
        .args([
            "--state-region",
            "us-east-2",
            "--trust-cf-connecting-ip",
            "--state-endpoint",
            s3,
        ])
        .args(extra)
        .env("AWS_ACCESS_KEY_ID", "AKIDFORTESTS")
        .env("AWS_SECRET_ACCESS_KEY", "secret-for-tests")
        .env("RUST_LOG", "fcvm=info")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
        let mut child = cmd.spawn().unwrap();
        let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
        let (tx, stderr) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok(Some(l)) = lines.next_line().await {
                eprintln!("coord: {l}");
                let _ = tx.send(l);
            }
        });
        LeasedProcess { child, stderr }
    }

    /// The rest of the first line that holds `wanted`.
    async fn after(&mut self, wanted: &str) -> String {
        let read = async {
            while let Some(l) = self.stderr.recv().await {
                if let Some((_, rest)) = l.split_once(wanted) {
                    return rest.trim().to_string();
                }
            }
            panic!("the coordinator's stderr closed with no {wanted:?}");
        };
        tokio::time::timeout(Duration::from_secs(120), read)
            .await
            .unwrap_or_else(|_| panic!("no {wanted:?} in 120 s"))
    }

    fn signal(&self, signal: nix::sys::signal::Signal) {
        let pid = nix::unistd::Pid::from_raw(self.child.id().unwrap() as i32);
        nix::sys::signal::kill(pid, signal).unwrap();
    }

    async fn exit(&mut self) -> std::process::ExitStatus {
        tokio::time::timeout(Duration::from_secs(120), self.child.wait())
            .await
            .expect("the coordinator exits")
            .unwrap()
    }
}

fn stored_lease(body: &[u8]) -> Value {
    serde_json::from_slice::<Value>(body).unwrap()["lease"].clone()
}

/// A second coordinator beside the first writes nothing and passes a viewer on to it. When the
/// first ends by `signal`, the second takes the lease on the object the first left and serves
/// what the first acknowledged, on the address it stood by on. Returns the lease the first left
/// and how long the second waited for it.
async fn a_standby_takes_over(signal: nix::sys::signal::Signal) -> (Value, Duration) {
    let s3 = FakeS3::default();
    let base = fake_s3(s3.clone()).await;
    let mut first = LeasedProcess::start(&base, &["--lease", "standby"]);
    first.after("fleet coordinator listening on ").await;
    let holder = stored_lease(&s3.latest(LEASED_STATE).unwrap())["holder"].clone();

    let mut second = LeasedProcess::start(&base, &["--lease", "standby"]);
    let addr = second.after("fleet coordinator standing by on ").await;
    second.after("the state object's holder").await;
    // Through the standby: only the first coordinator can answer this.
    let url = format!("ws://{addr}/live");
    let mut v = Viewer::connect(&url).await;
    v.until(|s| !s["scene"].is_null()).await;
    v.intent("l-0", "light", light(3.0)).await;
    let r = v.receipt("l-0").await;
    assert_eq!(r["outcome"], "committed", "{r}");

    let ended = std::time::Instant::now();
    first.signal(signal);
    let status = first.exit().await;
    if signal == nix::sys::signal::Signal::SIGTERM {
        assert!(status.success(), "{status}");
    }
    second.after("fleet coordinator listening on ").await;
    let waited = ended.elapsed();

    // Every write but the second's own is the first's, and none of the first's is after it.
    let writers: Vec<Value> = s3.objects.lock().unwrap()[LEASED_STATE]
        .iter()
        .map(|(_, b)| stored_lease(b))
        .collect();
    let taken = writers.iter().position(|l| l["holder"] != holder).unwrap();
    assert!(writers[taken..].iter().all(|l| l["holder"] != holder));
    assert_eq!(writers[taken]["term"], 2);

    let mut w = Viewer::connect(&url).await;
    let s = w.until(|s| !s["scene"].is_null()).await;
    let lights = s["scene"]["lights"].as_array().unwrap();
    assert_eq!(lights.len(), 1, "the light: {lights:?}");
    w.intent("l-0", "light", light(3.0)).await;
    let again = w.receipt("l-0").await;
    assert_eq!(again["version"], r["version"], "the first receipt");
    second.signal(nix::sys::signal::Signal::SIGTERM);
    assert!(second.exit().await.success());
    (writers[taken - 1].clone(), waited)
}

#[tokio::test]
async fn a_standby_takes_the_lease_a_stopped_coordinator_released() {
    let (left, waited) = a_standby_takes_over(nix::sys::signal::Signal::SIGTERM).await;
    assert_eq!(left["released"], true, "{left}");
    // The product's own bound, not the host's speed: below it the lease had not lapsed.
    assert!(waited < Duration::from_secs(45), "{waited:?}");
}

#[tokio::test]
async fn a_standby_takes_the_lease_of_a_killed_coordinator_only_once_it_lapsed() {
    let (left, waited) = a_standby_takes_over(nix::sys::signal::Signal::SIGKILL).await;
    assert_eq!(left["released"], false, "{left}");
    // The holder's last write was at most 5 s before, and the standby read it after that.
    assert!(waited > Duration::from_secs(38), "{waited:?}");
}

/// A coordinator that has another's lease taken from it stops, and does not write again.
#[tokio::test]
async fn a_coordinator_whose_lease_is_taken_ends_without_writing() {
    let s3 = FakeS3::default();
    let base = fake_s3(s3.clone()).await;
    let mut first = LeasedProcess::start(&base, &["--lease", "standby"]);
    first.after("fleet coordinator listening on ").await;
    let mut taken: Value = serde_json::from_slice(&s3.latest(LEASED_STATE).unwrap()).unwrap();
    taken["lease"]["holder"] = "another".into();
    taken["lease"]["term"] = 2.into();
    let taken = serde_json::to_vec(&taken).unwrap();
    s3.put_version(LEASED_STATE, taken.clone());
    first.after("FLEET_STATE_WRITE_LOST").await;
    assert!(!first.exit().await.success());
    assert_eq!(s3.latest(LEASED_STATE).unwrap(), taken);
}

/// An object with no lease may still have its writer: a standby ends with an error before it
/// listens, and changes nothing. `--lease hold` takes it. Without `--lease` none is written.
#[tokio::test]
async fn only_hold_takes_an_object_without_a_lease() {
    let s3 = FakeS3::default();
    let base = fake_s3(s3.clone()).await;
    let mut plain = LeasedProcess::start(&base, &[]);
    plain.after("fleet coordinator listening on ").await;
    plain.signal(nix::sys::signal::Signal::SIGTERM);
    assert!(plain.exit().await.success());
    let before = s3.latest(LEASED_STATE).unwrap();
    assert_eq!(stored_lease(&before), Value::Null);

    let mut standby = LeasedProcess::start(&base, &["--lease", "standby"]);
    standby.after("the state object has no lease").await;
    assert!(!standby.exit().await.success());
    while let Some(l) = standby.stderr.recv().await {
        assert!(!l.contains("standing by on"), "{l}");
    }
    assert_eq!(s3.latest(LEASED_STATE).unwrap(), before);

    let mut hold = LeasedProcess::start(&base, &["--lease", "hold"]);
    hold.after("fleet coordinator listening on ").await;
    assert_eq!(stored_lease(&s3.latest(LEASED_STATE).unwrap())["term"], 1);

    // A coordinator without the flag waits for the holder, and starts once it released.
    let mut plain = LeasedProcess::start(&base, &[]);
    plain
        .after("waiting for it to be released or to lapse")
        .await;
    hold.signal(nix::sys::signal::Signal::SIGTERM);
    assert!(hold.exit().await.success());
    plain.after("fleet coordinator listening on ").await;
    plain.signal(nix::sys::signal::Signal::SIGTERM);
    assert!(plain.exit().await.success());
    assert_eq!(stored_lease(&s3.latest(LEASED_STATE).unwrap()), Value::Null);
}

/// An agent on the coordinator's `/agent` socket with two GPUs: with one tile on the wall, the
/// second is the standby GPU a claim takes.
async fn dial_agent(live: &str) -> Ws {
    let (mut ws, _) = fcvm::tls_provider::ws_connect(live.replace("/live", "/agent").as_str())
        .await
        .unwrap();
    let hello = json!({"type": "hello", "host": "gpu-a", "arch": "x86_64", "capacity": 2,
        "gpus": [{"sbdf": "0000:01:00.0", "name": "Tesla T4"},
                 {"sbdf": "0000:02:00.0", "name": "Tesla T4"}]});
    ws.send(Message::Text(hello.to_string().into()))
        .await
        .unwrap();
    ws
}

/// The owner's rule: a change the coordinator acknowledged survives the coordinator dying.
/// A viewer drops a light, votes for the next stop and claims a GPU, and is answered for each;
/// the process is then stopped with `signal` the moment the last answer arrives (SIGKILL: no
/// shutdown runs at all). A new process on the same state file holds all of it: each intent
/// sent again gets its first receipt, the light and the vote are in the snapshot, and the
/// page that held the claim takes it back with its token.
async fn acknowledged_state_survives(signal: nix::sys::signal::Signal) {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("fleet.json");
    let mut first = coord_process(&state).await;
    let _agent = dial_agent(&first.url).await;
    let mut v = Viewer::connect(&first.url).await;
    let s = v.until(|s| s["fleet"]["n"] == 1).await;
    let target = s["nudges"]["targets"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    v.intent("l-0", "light", light(3.0)).await;
    v.intent("n-0", "nudge", json!({"target": target})).await;
    v.intent("c-0", "claim_gpu", claim_args()).await;
    let mut versions = BTreeMap::new();
    for id in ["l-0", "n-0", "c-0"] {
        let r = v.receipt(id).await;
        assert_eq!(r["outcome"], "committed", "{r}");
        versions.insert(id, r["version"].as_u64().unwrap());
    }
    let claim = v.message("claim").await["claim"].clone();
    let pid = nix::unistd::Pid::from_raw(first.child.id().unwrap() as i32);
    nix::sys::signal::kill(pid, signal).unwrap();
    let status = tokio::time::timeout(Duration::from_secs(30), first.child.wait())
        .await
        .expect("the coordinator exits")
        .unwrap();
    if signal == nix::sys::signal::Signal::SIGTERM {
        assert!(
            status.success(),
            "a stopped coordinator stored its state: {status}"
        );
    }

    let second = coord_process(&state).await;
    let mut w = Viewer::connect(&second.url).await;
    let s = w.until(|s| !s["scene"].is_null()).await;
    let lights = s["scene"]["lights"].as_array().unwrap();
    assert_eq!(lights.len(), 1, "the light: {lights:?}");
    assert_eq!(lights[0]["pos"][0], 3.0);
    let tally: u64 = s["nudges"]["targets"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["id"] == target.as_str())
        .map(|t| t["votes"].as_u64().unwrap())
        .sum();
    assert_eq!(tally, 1, "the vote: {}", s["nudges"]);
    // Each intent sent again: its first receipt, from the stored state.
    w.intent("l-0", "light", light(3.0)).await;
    w.intent("n-0", "nudge", json!({"target": target})).await;
    w.intent("c-0", "claim_gpu", claim_args()).await;
    for (id, version) in &versions {
        let r = w.receipt(id).await;
        assert_eq!(r["outcome"], "committed", "{r}");
        assert_eq!(r["version"].as_u64(), Some(*version), "{id}: {r}");
    }
    // The page that held the claim reconnects and takes it back with its token.
    let mut page = Viewer::connect(&second.url).await;
    page.intent("r-0", "resume_claim", json!({"token": claim["token"]}))
        .await;
    let r = page.receipt("r-0").await;
    assert_eq!(r["outcome"], "committed", "{r}");
    let back = page.message("claim").await["claim"].clone();
    assert_eq!(back["id"], claim["id"]);
    assert_eq!(back["token"], claim["token"]);
    assert_eq!(back["expires_at"], claim["expires_at"]);
}

#[tokio::test]
async fn acknowledged_state_survives_a_sigkill() {
    acknowledged_state_survives(nix::sys::signal::Signal::SIGKILL).await;
}

#[tokio::test]
async fn acknowledged_state_survives_a_sigterm() {
    acknowledged_state_survives(nix::sys::signal::Signal::SIGTERM).await;
}

/// An agent on the coordinator's `/agent` socket that runs pages mode and nothing else.
async fn dial_pages_agent(live: &str) -> Ws {
    dial_pages_agent_on(live, "pages-a").await
}

/// [`dial_pages_agent`] for the host named `host`.
async fn dial_pages_agent_on(live: &str, host: &str) -> Ws {
    let (mut ws, _) = fcvm::tls_provider::ws_connect(live.replace("/live", "/agent").as_str())
        .await
        .unwrap();
    let hello = json!({"type": "hello", "host": host, "arch": "aarch64", "capacity": 0,
        "gpus": [], "renders": {"cpus": 40,
        "pages": [{"id": "example", "url": "https://example.com/"}]}});
    ws.send(Message::Text(hello.to_string().into()))
        .await
        .unwrap();
    ws
}

/// The next pages order the coordinator sends on `ws` that satisfies `f`.
async fn pages_order(ws: &mut Ws, f: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let m = ws.next().await.expect("the agent socket is open").unwrap();
            if let Message::Text(t) = m {
                let v: Value = serde_json::from_str(&t).unwrap();
                if v["type"] == "renders" && f(&v["order"]) {
                    return v["order"].clone();
                }
            }
        }
    })
    .await
    .expect("a pages order within 10 s")
}

/// Pages mode's overlay is acknowledged state. A viewer sets a transform and is answered;
/// the process is stopped with `signal` the moment the answer arrives. A new process on the
/// same state file orders the returning host the same overlay with the same number, shows
/// it to a new page with the same end time, and answers the intent sent again with its
/// first receipt.
async fn a_pages_overlay_survives(signal: nix::sys::signal::Signal) {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("fleet.json");
    let mut first = coord_process(&state).await;
    let mut agent = dial_pages_agent(&first.url).await;
    let mut v = Viewer::connect(&first.url).await;
    v.until(|s| !s["renders"].is_null()).await;
    v.intent("o-0", "renders_transform", json!({"name": "mirror"}))
        .await;
    let r = v.receipt("o-0").await;
    assert_eq!(r["outcome"], "committed", "{r}");
    let version = r["version"].as_u64().unwrap();
    let shown = v.at_least(version).await["renders"]["overlay"].clone();
    assert_eq!(shown["transform"], "mirror");
    let ordered = pages_order(&mut agent, |o| !o["overlay"].is_null()).await;
    assert_eq!(ordered["overlay"]["transform"], "mirror");
    let pid = nix::unistd::Pid::from_raw(first.child.id().unwrap() as i32);
    nix::sys::signal::kill(pid, signal).unwrap();
    tokio::time::timeout(Duration::from_secs(30), first.child.wait())
        .await
        .expect("the coordinator exits")
        .unwrap();

    let second = coord_process(&state).await;
    let mut agent = dial_pages_agent(&second.url).await;
    let again = pages_order(&mut agent, |o| !o["overlay"].is_null()).await;
    assert_eq!(again["overlay"], ordered["overlay"]);
    let mut w = Viewer::connect(&second.url).await;
    let s = w.until(|s| !s["renders"]["overlay"].is_null()).await;
    assert_eq!(s["renders"]["overlay"], shown);
    w.intent("o-0", "renders_transform", json!({"name": "mirror"}))
        .await;
    let r = w.receipt("o-0").await;
    assert_eq!(r["outcome"], "committed", "{r}");
    assert_eq!(r["version"].as_u64(), Some(version));
}

#[tokio::test]
async fn a_pages_overlay_survives_a_sigkill() {
    a_pages_overlay_survives(nix::sys::signal::Signal::SIGKILL).await;
}

#[tokio::test]
async fn a_pages_overlay_survives_a_sigterm() {
    a_pages_overlay_survives(nix::sys::signal::Signal::SIGTERM).await;
}

/// Pages mode's text goes through the wall's text check, alone, before it is set: an
/// allowed text is ordered to the host, a refused one changes nothing, and a host that does
/// not run the mode gets no pages order at all.
#[tokio::test]
async fn a_pages_overlay_text_needs_an_allow_from_the_text_check() {
    let checker: Arc<dyn TextChecker> = Arc::new(FakeCheck {
        refuse: vec!["nasty".into()],
        fail: false,
        delay: Duration::from_millis(20),
    });
    let (url, _h) = coordinator(checker).await;
    let mut gpu = dial_agent(&url).await;
    let mut agent = dial_pages_agent(&url).await;
    let mut a = Viewer::connect_from(&url, Some("198.51.100.1")).await;
    let mut b = Viewer::connect_from(&url, Some("198.51.100.2")).await;
    a.until(|s| !s["renders"].is_null()).await;
    b.intent("o1", "renders_overlay", json!({"text": "so nasty"}))
        .await;
    let r = b.receipt("o1").await;
    assert_eq!(r["outcome"], "refused", "{r}");
    assert_eq!(r["check"]["verdict"], "refuse");
    a.intent("o2", "renders_overlay", json!({"text": "  hello   there "}))
        .await;
    let r = a.receipt("o2").await;
    assert_eq!(r["outcome"], "committed", "{r}");
    assert_eq!(r["check"]["verdict"], "allow");
    let order = pages_order(&mut agent, |o| !o["overlay"].is_null()).await;
    assert_eq!(order["overlay"]["text"], "hello there");
    // Limited before the check: no verdict.
    a.intent("o3", "renders_overlay", json!({"text": "again"}))
        .await;
    let r = a.receipt("o3").await;
    assert_eq!(r["reason"], "one change every 30 s");
    assert!(r.get("check").is_none());
    let s = a.at_least(r["version"].as_u64().unwrap()).await;
    assert_eq!(s["renders"]["overlay"]["text"], "hello there");
    assert!(!s.to_string().contains("nasty"));
    // The GPU host said nothing of pages in its hello: nothing it was sent is a pages order.
    // The coordinator goes on sending it scenes, so read for a bounded time.
    let until = Instant::now() + Duration::from_secs(1);
    while let Ok(Some(Ok(m))) =
        tokio::time::timeout(until.saturating_duration_since(Instant::now()), gpu.next()).await
    {
        if let Message::Text(t) = m {
            let v: Value = serde_json::from_str(&t).unwrap();
            assert_ne!(v["type"], "renders", "{v}");
        }
    }
}

/// A claim's token is the one the page sent with `claim_gpu`, so a page that reconnects
/// before it heard about its claim can still take it back; the token is in no action, and a
/// token the page could not have made well is refused without being recorded.
#[tokio::test]
async fn a_claims_token_is_the_one_its_page_sent() {
    let c = coordinator_with(Opts {
        config: Config {
            max_tiles: 1,
            light_interval_ms: 0,
            ..Config::default()
        },
        ..Opts::default()
    })
    .await;
    let _agent = dial_agent(&c.url).await;
    let mut v = Viewer::connect(&c.url).await;
    v.until(|s| s["fleet"]["n"] == 1).await;
    // A claim needs the page's token: a malformed one, and none at all, are refused
    // unrecorded (no coordinator-made token stands in for a page that sends none).
    for (id, args) in [
        ("bad", json!({"token": "short"})),
        ("none", json!({})),
        ("null", json!({"token": null})),
    ] {
        v.intent(id, "claim_gpu", args).await;
        let r = v.receipt(id).await;
        assert_eq!(
            (r["outcome"].as_str(), r["version"].as_u64()),
            (Some("refused"), Some(0)),
            "{id}: {r}"
        );
        assert_eq!(r["reason"], live::CLAIM_TOKEN_REFUSAL, "{id}: {r}");
    }
    let token = "0123456789abcdef0123456789abcdef";
    v.intent("c-0", "claim_gpu", json!({"token": token})).await;
    let r = v.receipt("c-0").await;
    assert_eq!(r["outcome"], "committed", "{r}");
    let claim = v.message("claim").await["claim"].clone();
    assert_eq!(claim["token"], token);
    let s = v.at_least(r["version"].as_u64().unwrap()).await;
    let shown = s["actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "c-0")
        .unwrap()
        .clone();
    assert_eq!(shown["args"], json!({}), "the token is in no action");
}

/// One EC2 API call: its region and its parameters.
type Ec2Call = (String, BTreeMap<String, String>);

/// A fake EC2 query API. `spot_capacity` lists the regions with spot capacity; on-demand
/// launches always succeed. Calls are recorded as (region, params).
#[derive(Clone, Default)]
struct FakeEc2Api {
    spot_capacity: Vec<String>,
    /// Per region, the instances a tag-filtered DescribeInstances finds.
    tagged: BTreeMap<String, Vec<String>>,
    /// Instances DescribeInstances reports terminated.
    gone: Vec<String>,
    /// For a spot launch that names a subnet: the subnets with capacity, and those whose AZ
    /// does not offer the type (`Unsupported`).
    spot_subnets: Vec<String>,
    unsupported_subnets: Vec<String>,
    /// How many RunInstances calls are answered RequestLimitExceeded before any is served.
    throttle_runs: Arc<std::sync::atomic::AtomicU32>,
    /// How long a RunInstances answer takes.
    run_delay: Duration,
    /// An unpromoted latest version has a different host type from the default.
    unpublished_template: bool,
    /// The template's default names g4dn.metal at its first read and g5g.metal after.
    template_changes: bool,
    /// How many CreateFleet calls launch and then answer 503, as a request whose answer is lost.
    lose_fleet_answers: Arc<std::sync::atomic::AtomicU32>,
    /// Each CreateFleet ClientToken seen, with the request it came with: a later request with
    /// that token and other parameters is refused with IdempotentParameterMismatch, as EC2 does.
    fleet_tokens:
        Arc<std::sync::Mutex<std::collections::HashMap<String, BTreeMap<String, String>>>>,
    calls: Arc<std::sync::Mutex<Vec<Ec2Call>>>,
}

async fn fake_ec2_api(api: FakeEc2Api) -> String {
    use axum::http::{HeaderMap, StatusCode};
    let app = axum::Router::new()
        .fallback(
            |axum::extract::State(api): axum::extract::State<FakeEc2Api>,
             headers: HeaderMap,
             body: String| async move {
                let auth = headers["authorization"].to_str().unwrap().to_string();
                let region = auth.split('/').nth(2).unwrap().to_string();
                let params: BTreeMap<String, String> = body
                    .split('&')
                    .filter_map(|kv| kv.split_once('='))
                    .map(|(k, v)| {
                        let dec = |s: &str| {
                            let mut out = Vec::new();
                            let b = s.as_bytes();
                            let mut i = 0;
                            while i < b.len() {
                                if b[i] == b'%' {
                                    out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
                                    i += 3;
                                } else {
                                    out.push(b[i]);
                                    i += 1;
                                }
                            }
                            String::from_utf8(out).unwrap()
                        };
                        (dec(k), dec(v))
                    })
                    .collect();
                api.calls.lock().unwrap().push((region.clone(), params.clone()));
                let action = params["Action"].as_str();
                let error = |code: &str| {
                    (
                        StatusCode::BAD_REQUEST,
                        format!("<Response><Errors><Error><Code>{code}</Code><Message>none here</Message></Error></Errors></Response>"),
                    )
                };
                match action {
                    "RunInstances" => {
                        tokio::time::sleep(api.run_delay).await;
                        let throttled = take_one(&api.throttle_runs);
                        if throttled {
                            return (
                                StatusCode::SERVICE_UNAVAILABLE,
                                "<Response><Errors><Error><Code>RequestLimitExceeded</Code><Message>Request limit exceeded.</Message></Error></Errors></Response>".into(),
                            );
                        }
                        let spot = params["LaunchTemplate.LaunchTemplateName"] == "fcvm-fleet-tile-x86_64";
                        match params.get("NetworkInterface.1.SubnetId") {
                            Some(s) if api.unsupported_subnets.contains(s) => return error("Unsupported"),
                            Some(s) if spot && !api.spot_subnets.contains(s) => {
                                return error("InsufficientInstanceCapacity")
                            }
                            Some(_) => {}
                            None if spot && !api.spot_capacity.contains(&region) => {
                                return error("InsufficientInstanceCapacity")
                            }
                            None => {}
                        }
                        (StatusCode::OK, "<RunInstancesResponse><instancesSet><item><instanceId>i-0123456789abcdef0</instanceId></item></instancesSet></RunInstancesResponse>".into())
                    }
                    "DescribeInstances" if params.contains_key("Filter.1.Name") => {
                        let items: String = api
                            .tagged
                            .get(&region)
                            .into_iter()
                            .flatten()
                            .map(|id| format!("<item><instancesSet><item><instanceId>{id}</instanceId><instanceState><code>16</code><name>running</name></instanceState></item></instancesSet></item>"))
                            .collect();
                        (StatusCode::OK, format!("<DescribeInstancesResponse><reservationSet>{items}</reservationSet></DescribeInstancesResponse>"))
                    }
                    "DescribeInstances" if api.gone.contains(&params["InstanceId.1"]) => (StatusCode::OK, format!("<DescribeInstancesResponse><reservationSet><item><instancesSet><item><instanceId>{}</instanceId><instanceState><code>48</code><name>terminated</name></instanceState></item></instancesSet></item></reservationSet></DescribeInstancesResponse>", params["InstanceId.1"])),
                    "DescribeInstances" => (StatusCode::OK, "<DescribeInstancesResponse><reservationSet><item><instancesSet><item><instanceId>i-0123456789abcdef0</instanceId><instanceState><code>16</code><name>running</name></instanceState><ipAddress>127.0.0.1</ipAddress><ipv6Address>2001:db8::5</ipv6Address></item></instancesSet></item></reservationSet></DescribeInstancesResponse>".into()),
                    "TerminateInstances" => (StatusCode::OK, "<TerminateInstancesResponse/>".into()),
                    "GetConsoleOutput" => (StatusCode::OK, format!("<GetConsoleOutputResponse><instanceId>{}</instanceId><timestamp>2026-12-09T01:40:00.000Z</timestamp><output>WyAgICAwLjAwMDAwMF0gTGludXggdmVyc2lvbgpmYy1hZ2VudDogbm8gcm91dGUgdG8gdGhlIGNvb3JkaW5hdG9yCg==</output></GetConsoleOutputResponse>", params["InstanceId"])),
                    // An instant EC2 Fleet: spot is refused per pool where the region has no spot
                    // capacity (a 200 with an errorSet, as EC2 answers it); on demand launches.
                    "DescribeLaunchTemplateVersions" => {
                        let reads = api.calls.lock().unwrap().iter().filter(|(_, p)| p["Action"] == "DescribeLaunchTemplateVersions").count();
                        let ty = if api.unpublished_template && params["LaunchTemplateVersion.1"] != "$Default" {
                            "g4dn.xlarge"
                        } else if api.template_changes && reads > 1 {
                            "g5g.metal"
                        } else {
                            "g4dn.metal"
                        };
                        (StatusCode::OK, format!("<DescribeLaunchTemplateVersionsResponse><launchTemplateVersionSet><item><launchTemplateData><instanceType>{ty}</instanceType></launchTemplateData></item></launchTemplateVersionSet></DescribeLaunchTemplateVersionsResponse>"))
                    }
                    // IAM's FleetTypesOnly checks ec2:InstanceType on the fleet's instances, and
                    // CreateFleet supplies that key only from the request's overrides: an override
                    // that names no host type is refused as a whole, as EC2 answers it.
                    "CreateFleet" if params.iter().any(|(k, _)| {
                        k.ends_with(".SubnetId")
                            && !matches!(
                                params.get(&k.replace(".SubnetId", ".InstanceType")).map(String::as_str),
                                Some("g4dn.metal" | "g5g.metal")
                            )
                    }) => (
                        StatusCode::FORBIDDEN,
                        "<Response><Errors><Error><Code>UnauthorizedOperation</Code><Message>You are not authorized to perform this operation.</Message></Error></Errors></Response>".into(),
                    ),
                    "CreateFleet" => {
                        if let Some(token) = params.get("ClientToken") {
                            let mut seen = api.fleet_tokens.lock().unwrap();
                            match seen.get(token) {
                                Some(first) if *first != params => return error("IdempotentParameterMismatch"),
                                Some(_) => {}
                                None => {
                                    seen.insert(token.clone(), params.clone());
                                }
                            }
                        }
                        let lost = take_one(&api.lose_fleet_answers);
                        if lost {
                            return (
                                StatusCode::SERVICE_UNAVAILABLE,
                                "<Response><Errors><Error><Code>InternalError</Code><Message>An internal error has occurred.</Message></Error></Errors></Response>".into(),
                            );
                        }
                        let spot = params["TargetCapacitySpecification.DefaultTargetCapacityType"] == "spot";
                        if spot && !api.spot_capacity.contains(&region) {
                            return (StatusCode::OK, "<CreateFleetResponse><fleetId>fleet-0</fleetId><errorSet><item><lifecycle>spot</lifecycle><errorCode>UnfulfillableCapacity</errorCode><errorMessage>Unable to fulfill capacity due to your request configuration.</errorMessage></item></errorSet><fleetInstanceSet/></CreateFleetResponse>".into());
                        }
                        // Placed in the first override's subnet.
                        let subnet = params.get("LaunchTemplateConfigs.1.Overrides.1.SubnetId").cloned().unwrap_or_default();
                        (StatusCode::OK, format!("<CreateFleetResponse><fleetId>fleet-1</fleetId><fleetInstanceSet><item><launchTemplateAndOverrides><overrides><subnetId>{subnet}</subnetId></overrides></launchTemplateAndOverrides><instanceIds><item>i-1234567890abcdef0</item></instanceIds></item></fleetInstanceSet></CreateFleetResponse>"))
                    }
                    // Each subnet is in the zone its id ends with (`...a` in `<region>a`).
                    "DescribeSubnets" => {
                        let items: String = params
                            .iter()
                            .filter(|(k, _)| k.starts_with("SubnetId."))
                            .map(|(_, s)| {
                                let zone = format!("{region}{}", &s[s.len() - 1..]);
                                format!("<item><subnetId>{s}</subnetId><availabilityZone>{zone}</availabilityZone></item>")
                            })
                            .collect();
                        (StatusCode::OK, format!("<DescribeSubnetsResponse><subnetSet>{items}</subnetSet></DescribeSubnetsResponse>"))
                    }
                    _ => error("InvalidAction"),
                }
            },
        )
        .with_state(api);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    base
}

/// The host driver reads an instance's latest console with one GetConsoleOutput, signed like
/// its other EC2 calls, and decodes its base64 output.
#[tokio::test]
async fn the_aws_host_driver_reads_the_latest_console() {
    use fcvm::fleet::coord::hosts::{AwsHosts, HostDriver};
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDFORTESTS");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-for-tests");
    let api = FakeEc2Api::default();
    let base = fake_ec2_api(api.clone()).await;
    let mut d = AwsHosts::new(
        &["us-east-1:fcvm-fleet-host-x86_64".parse().unwrap()],
        &["us-east-1:subnet-0000000000000000a".parse().unwrap()],
        "prod".into(),
    )
    .unwrap();
    d.endpoints.insert("us-east-1".into(), base);
    let text = d.console("us-east-1", "i-0123456789abcdef0").await.unwrap();
    assert_eq!(
        text,
        "[    0.000000] Linux version\nfc-agent: no route to the coordinator\n"
    );
    let calls = api.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1, "{calls:?}");
    let (region, params) = &calls[0];
    assert_eq!(region, "us-east-1");
    assert_eq!(params["Action"], "GetConsoleOutput");
    assert_eq!(params["InstanceId"], "i-0123456789abcdef0");
    assert_eq!(params["Latest"], "true");
    assert_eq!(params["Version"], "2016-11-15");
}

/// A spread launch reads the region's subnets' zones once (DescribeSubnets), names only the
/// subnets of the zones it was given, and reports the zone each instance landed in.
#[tokio::test]
async fn the_aws_host_driver_launches_into_the_subnets_of_the_zones_it_is_given() {
    use fcvm::fleet::coord::hosts::{AwsHosts, HostDriver, Market};
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDFORTESTS");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-for-tests");
    let api = FakeEc2Api::default();
    let base = fake_ec2_api(api.clone()).await;
    let mut d = AwsHosts::new(
        &["us-east-1:fcvm-fleet-host-x86_64".parse().unwrap()],
        &[
            "us-east-1:subnet-0000000000000000a".parse().unwrap(),
            "us-east-1:subnet-0000000000000000b".parse().unwrap(),
        ],
        "prod".into(),
    )
    .unwrap();
    d.endpoints.insert("us-east-1".into(), base);
    assert_eq!(
        d.zones("us-east-1").await.unwrap(),
        ["us-east-1a", "us-east-1b"]
    );
    assert_eq!(
        d.zones("us-east-1").await.unwrap(),
        ["us-east-1a", "us-east-1b"]
    );
    let got = d
        .launch(
            "us-east-1",
            Market::OnDemand,
            1,
            "t-1",
            &["us-east-1b".to_string()],
        )
        .await
        .unwrap();
    assert_eq!(
        got.zones.get("i-1234567890abcdef0").map(String::as_str),
        Some("us-east-1b"),
        "{got:?}"
    );
    let calls = api.calls.lock().unwrap().clone();
    let reads = calls
        .iter()
        .filter(|(_, p)| p["Action"] == "DescribeSubnets")
        .count();
    assert_eq!(reads, 1, "the zones are read once: {calls:?}");
    let fleet = calls
        .iter()
        .find(|(_, p)| p["Action"] == "CreateFleet")
        .map(|(_, p)| p.clone())
        .unwrap();
    let subnets: Vec<&String> = fleet
        .iter()
        .filter(|(k, _)| k.ends_with(".SubnetId"))
        .map(|(_, v)| v)
        .collect();
    assert_eq!(
        subnets,
        [&"subnet-0000000000000000b".to_string()],
        "{fleet:?}"
    );
}

/// The host driver asks EC2 Fleet for every template and subnet of the region at once, reads a
/// spot refusal for capacity out of the answer's errorSet (EC2 answers 200), and an on-demand
/// request launches; the fleet's hosts are listed by their tags.
#[tokio::test]
async fn the_aws_host_driver_launches_through_an_instant_fleet() {
    use fcvm::fleet::coord::hosts::{AwsHosts, HostDriver, Market};
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDFORTESTS");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-for-tests");
    let api = FakeEc2Api {
        unpublished_template: true,
        tagged: [(
            "us-east-1".to_string(),
            vec!["i-0123456789abcdef0".to_string()],
        )]
        .into(),
        ..Default::default()
    };
    let base = fake_ec2_api(api.clone()).await;
    let mut d = AwsHosts::new(
        &["us-east-1:fcvm-fleet-host-x86_64".parse().unwrap()],
        &[
            "us-east-1:subnet-0000000000000000a".parse().unwrap(),
            "us-east-1:subnet-0000000000000000b".parse().unwrap(),
        ],
        "stage".into(),
    )
    .unwrap();
    d.endpoints.insert("us-east-1".into(), base);
    let spot = d
        .launch("us-east-1", Market::Spot, 1, "token-spot", &[])
        .await
        .unwrap();
    assert!(spot.ids.is_empty(), "{spot:?}");
    assert_eq!(spot.refused.len(), 1, "{spot:?}");
    assert!(spot.refused[0].starts_with("UnfulfillableCapacity: "));
    let od = d
        .launch("us-east-1", Market::OnDemand, 1, "token-od", &[])
        .await
        .unwrap();
    assert_eq!(od.ids, vec!["i-1234567890abcdef0".to_string()]);
    let calls = api.calls.lock().unwrap().clone();
    // The template's type is read once and reused for the second launch.
    let reads: Vec<_> = calls
        .iter()
        .filter(|(_, p)| p["Action"] == "DescribeLaunchTemplateVersions")
        .collect();
    assert_eq!(reads.len(), 1, "{calls:?}");
    assert_eq!(reads[0].1["LaunchTemplateName"], "fcvm-fleet-host-x86_64");
    assert_eq!(reads[0].1["LaunchTemplateVersion.1"], "$Default");
    let (region, p) = calls
        .iter()
        .find(|(_, p)| p["Action"] == "CreateFleet")
        .unwrap();
    assert_eq!(region, "us-east-1");
    assert_eq!(
        p["LaunchTemplateConfigs.1.Overrides.1.InstanceType"],
        "g4dn.metal"
    );
    assert_eq!(p["ClientToken"], "token-spot");
    assert_eq!(p["Type"], "instant");
    assert_eq!(
        p["LaunchTemplateConfigs.1.LaunchTemplateSpecification.Version"],
        "$Default"
    );
    assert_eq!(
        p["LaunchTemplateConfigs.1.LaunchTemplateSpecification.LaunchTemplateName"],
        "fcvm-fleet-host-x86_64"
    );
    assert_eq!(
        p["LaunchTemplateConfigs.1.Overrides.2.SubnetId"],
        "subnet-0000000000000000b"
    );
    assert_eq!(p["TagSpecification.1.Tag.2.Value"], "fcvm-fleet-host");
    let hosts = d.hosts("us-east-1").await.unwrap();
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0].id, "i-0123456789abcdef0");
    let list = &api
        .calls
        .lock()
        .unwrap()
        .iter()
        .find(|(_, p)| p["Action"] == "DescribeInstances")
        .unwrap()
        .1
        .clone();
    assert_eq!(list["Filter.1.Value.1"], "fcvm-fleet-host");
    assert_eq!(list["Filter.2.Value.1"], "stage");
    // A template with no subnet in its region is refused at start.
    assert!(AwsHosts::new(&["us-east-1:t".parse().unwrap()], &[], "stage".into()).is_err());
}

/// Pages mode's host driver launches and lists its own class: its CreateFleet tags the
/// instances `Purpose=fcvm-fleet-renders` (and names them so), and its DescribeInstances
/// asks for that tag, so a GPU host is never one of its hosts and the reverse.
#[tokio::test]
async fn the_aws_host_driver_tags_and_lists_its_class() {
    use fcvm::fleet::coord::hosts::{AwsHosts, HostClass, HostDriver, Market};
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDFORTESTS");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-for-tests");
    let api = FakeEc2Api::default();
    let base = fake_ec2_api(api.clone()).await;
    let mut d = AwsHosts::for_class(
        &["us-east-1:fcvm-fleet-renders-arm64".parse().unwrap()],
        &["us-east-1:subnet-0000000000000000a".parse().unwrap()],
        "stage".into(),
        HostClass::Renders,
    )
    .unwrap();
    d.endpoints.insert("us-east-1".into(), base);
    d.launch("us-east-1", Market::OnDemand, 1, "token-r", &[])
        .await
        .unwrap();
    d.hosts("us-east-1").await.unwrap();
    let calls = api.calls.lock().unwrap().clone();
    let fleet = &calls
        .iter()
        .find(|(_, p)| p["Action"] == "CreateFleet")
        .unwrap()
        .1;
    assert_eq!(
        fleet["TagSpecification.1.Tag.1.Value"],
        "fcvm-fleet-renders"
    );
    assert_eq!(fleet["TagSpecification.1.Tag.2.Key"], "Purpose");
    assert_eq!(
        fleet["TagSpecification.1.Tag.2.Value"],
        "fcvm-fleet-renders"
    );
    assert_eq!(fleet["TagSpecification.1.Tag.3.Value"], "stage");
    let list = &calls
        .iter()
        .find(|(_, p)| p["Action"] == "DescribeInstances")
        .unwrap()
        .1;
    assert_eq!(list["Filter.1.Name"], "tag:Purpose");
    assert_eq!(list["Filter.1.Value.1"], "fcvm-fleet-renders");
    assert_eq!(list["Filter.2.Value.1"], "stage");
    // Its flags name themselves in a refusal.
    let e = AwsHosts::for_class(
        &["us-east-1:t".parse().unwrap()],
        &[],
        "stage".into(),
        HostClass::Renders,
    )
    .err()
    .unwrap()
    .to_string();
    assert!(e.contains("--renders-template"), "{e}");
}

/// The spend meter lists pages mode's host with the GPU hosts and the EC2 tiles: one
/// DescribeInstances asks for every `Purpose` the fleet launches, so the renders host is
/// charged under the same daily ceiling.
#[tokio::test]
async fn the_spend_meter_lists_the_renders_host_with_the_rest() {
    use fcvm::fleet::coord::spend::{AwsMeter, MeterDriver};
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDFORTESTS");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-for-tests");
    let api = FakeEc2Api::default();
    let base = fake_ec2_api(api.clone()).await;
    let mut m = AwsMeter::new("stage".into()).unwrap();
    m.endpoints.insert("us-east-1".into(), base);
    m.instances("us-east-1").await.unwrap();
    let calls = api.calls.lock().unwrap().clone();
    let list = &calls
        .iter()
        .find(|(_, p)| p["Action"] == "DescribeInstances")
        .unwrap()
        .1;
    assert_eq!(list["Filter.2.Name"], "tag:Purpose");
    let purposes: Vec<&str> = list
        .iter()
        .filter(|(k, _)| k.starts_with("Filter.2.Value."))
        .map(|(_, v)| v.as_str())
        .collect();
    assert_eq!(
        purposes,
        [
            "fcvm-fleet-host",
            "fcvm-fleet-tile",
            "fcvm-fleet-renders",
            "fcvm-fleet-starts"
        ]
    );
}

/// A CreateFleet whose answer is lost is asked again with the same ClientToken (#1329). If the
/// template's instance type changed and the cached type expired in between, the retry must
/// still send the first request's parameters: EC2 refuses a token with other parameters
/// (IdempotentParameterMismatch), and the region would launch nothing until a restart.
#[tokio::test]
async fn a_lost_create_fleet_is_asked_again_with_the_same_parameters() {
    use fcvm::fleet::coord::hosts::{AwsHosts, HostDriver, Market};
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDFORTESTS");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-for-tests");
    let api = FakeEc2Api {
        template_changes: true,
        lose_fleet_answers: Arc::new(std::sync::atomic::AtomicU32::new(1)),
        ..Default::default()
    };
    let base = fake_ec2_api(api.clone()).await;
    let mut d = AwsHosts::new(
        &["us-east-1:fcvm-fleet-host-x86_64".parse().unwrap()],
        &["us-east-1:subnet-0000000000000000a".parse().unwrap()],
        "stage".into(),
    )
    .unwrap();
    d.endpoints.insert("us-east-1".into(), base);
    // Every launch reads the template again, as one after the cache's five minutes does.
    d.template_type_ttl = Duration::ZERO;
    d.launch("us-east-1", Market::OnDemand, 1, "token-lost", &[])
        .await
        .expect_err("the first answer is lost");
    let again = d
        .launch("us-east-1", Market::OnDemand, 1, "token-lost", &[])
        .await
        .expect("the retry with the same token is answered");
    assert_eq!(again.ids, vec!["i-1234567890abcdef0".to_string()]);
    let calls = api.calls.lock().unwrap().clone();
    let fleets: Vec<_> = calls
        .iter()
        .filter(|(_, p)| p["Action"] == "CreateFleet")
        .map(|(_, p)| p.clone())
        .collect();
    assert_eq!(fleets.len(), 2, "{calls:?}");
    assert_eq!(fleets[0], fleets[1], "the retry changed the request");
    assert_eq!(
        fleets[1]["LaunchTemplateConfigs.1.Overrides.1.InstanceType"],
        "g4dn.metal"
    );
    // A new launch reads the changed type.
    d.launch("us-east-1", Market::OnDemand, 1, "token-new", &[])
        .await
        .unwrap();
    let calls = api.calls.lock().unwrap().clone();
    let last = calls
        .iter()
        .rev()
        .find(|(_, p)| p["Action"] == "CreateFleet")
        .unwrap();
    assert_eq!(
        last.1["LaunchTemplateConfigs.1.Overrides.1.InstanceType"],
        "g5g.metal"
    );
}

/// `alive` reads the instance's state and asks its renderer: a running tile whose renderer
/// answers is alive, a terminated one (a spot reclaim) or one whose renderer reports an
/// error is dead, and one whose renderer does not answer is silent.
#[tokio::test]
async fn the_aws_tile_driver_sees_a_reclaimed_instance_and_a_stopped_renderer() {
    use fcvm::fleet::coord::ec2::{Ec2Driver, Liveness};
    use fcvm::fleet::coord::ec2_aws::AwsEc2;
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDFORTESTS");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-for-tests");
    let api = FakeEc2Api {
        gone: vec!["i-reclaimed-1".to_string()],
        ..Default::default()
    };
    let base = fake_ec2_api(api.clone()).await;
    // A renderer answering `body` at /health, on a port of its own.
    async fn renderer(body: Value) -> u16 {
        let app = axum::Router::new().route(
            "/health",
            axum::routing::get(move || {
                let body = body.clone();
                async move { axum::Json(body) }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        port
    }
    let driver = |port: u16| {
        let mut d = AwsEc2::new(
            vec!["us-east-1".to_string()],
            "fcvm-fleet-tile-x86_64".into(),
            None,
            "fcvm.example".into(),
        )
        .unwrap();
        d.endpoints.insert("us-east-1".into(), base.clone());
        d.health_scheme = "http".into();
        d.health_port = port;
        d
    };
    let launched = |id: &str| ec2::Launched {
        instance: format!("us-east-1/{id}"),
        frame_url: None,
        ipv6: None,
        ipv4: None,
    };
    let running = launched("i-0123456789abcdef0");
    let ready = driver(renderer(json!({"ready": true})).await);
    assert_eq!(
        ready.alive("ec2-1", &running).await.unwrap(),
        Liveness::Alive
    );
    match ready
        .alive("ec2-1", &launched("i-reclaimed-1"))
        .await
        .unwrap()
    {
        Liveness::Dead(why) => assert!(why.contains("terminated"), "{why}"),
        other => panic!("a reclaimed instance is {other:?}"),
    }
    let failed = driver(renderer(json!({"ready": true, "error": "CUDA error 999"})).await);
    match failed.alive("ec2-1", &running).await.unwrap() {
        Liveness::Dead(why) => assert!(why.contains("CUDA error 999"), "{why}"),
        other => panic!("a failed renderer is {other:?}"),
    }
    // Nothing listens on this address, and nothing else can while the socket is held.
    let (_held, closed) = test_ports::refused_address();
    match driver(closed.port())
        .alive("ec2-1", &running)
        .await
        .unwrap()
    {
        Liveness::Silent(_) => {}
        other => panic!("a renderer that does not answer is {other:?}"),
    }
}

/// A restarted coordinator does not know the tile instances an earlier one launched:
/// `sweep` finds every instance tagged `Purpose=fcvm-fleet-tile` that is not terminated, in
/// every fleet region, and terminates them.
#[tokio::test]
async fn the_aws_tile_driver_sweeps_every_tagged_tile_instance() {
    use fcvm::fleet::coord::ec2::Ec2Driver;
    use fcvm::fleet::coord::ec2_aws::AwsEc2;
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDFORTESTS");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-for-tests");
    let api = FakeEc2Api {
        tagged: BTreeMap::from([(
            "us-east-1".to_string(),
            vec!["i-swept-1".to_string(), "i-swept-2".to_string()],
        )]),
        ..Default::default()
    };
    let base = fake_ec2_api(api.clone()).await;
    let regions = vec!["us-east-1".to_string(), "us-west-2".to_string()];
    let mut d = AwsEc2::new(
        regions.clone(),
        "fcvm-fleet-tile-x86_64".into(),
        None,
        "fcvm.example".into(),
    )
    .unwrap();
    for r in &regions {
        d.endpoints.insert(r.clone(), base.clone());
    }
    d.fleet = "stage-test".into();
    assert_eq!(d.sweep().await.unwrap(), 2);
    let calls = api.calls.lock().unwrap();
    let describes: Vec<&Ec2Call> = calls
        .iter()
        .filter(|(_, p)| p["Action"] == "DescribeInstances")
        .collect();
    assert_eq!(describes.len(), 2, "one tag-filtered describe per region");
    for (_, p) in &describes {
        assert_eq!(p["Filter.1.Name"], "tag:Purpose");
        assert_eq!(p["Filter.1.Value.1"], "fcvm-fleet-tile");
        assert_eq!(p["Filter.2.Name"], "instance-state-name");
        // Only this fleet's tiles: another coordinator's in the account are left alone.
        assert_eq!(p["Filter.3.Name"], "tag:Fleet");
        assert_eq!(p["Filter.3.Value.1"], "stage-test");
    }
    let terminates: Vec<&Ec2Call> = calls
        .iter()
        .filter(|(_, p)| p["Action"] == "TerminateInstances")
        .collect();
    assert_eq!(terminates.len(), 1, "nothing to terminate in us-west-2");
    assert_eq!(terminates[0].0, "us-east-1");
    assert_eq!(terminates[0].1["InstanceId.1"], "i-swept-1");
    assert_eq!(terminates[0].1["InstanceId.2"], "i-swept-2");
}

/// The renderer answers `/health` with 200 while CUDA starts and after it fails, so a tile
/// is ready only when the body says `ready`, and a body with an `error` fails the launch
/// (the tile is then terminated and launched again) instead of being accepted.
#[tokio::test]
async fn the_aws_tile_driver_waits_for_a_ready_renderer_and_refuses_a_failed_one() {
    use fcvm::fleet::coord::ec2::Ec2Driver;
    use fcvm::fleet::coord::ec2_aws::AwsEc2;
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDFORTESTS");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-for-tests");
    // Serves `bodies` in turn, the last one from then on; counts the requests.
    async fn renderer(bodies: Vec<Value>) -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n2 = n.clone();
        let app = axum::Router::new().route(
            "/health",
            axum::routing::get(move || {
                let n2 = n2.clone();
                let bodies = bodies.clone();
                async move {
                    let i = n2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    axum::Json(bodies[i.min(bodies.len() - 1)].clone())
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (port, n)
    }
    let base = fake_ec2_api(FakeEc2Api::default()).await;
    let driver = |port: u16| {
        let mut d = AwsEc2::new(
            vec!["us-east-1".to_string()],
            "fcvm-fleet-tile-x86_64".into(),
            None,
            "fcvm.example".into(),
        )
        .unwrap();
        d.endpoints.insert("us-east-1".into(), base.clone());
        d.health_scheme = "http".into();
        d.health_port = port;
        d.poll = Duration::from_millis(20);
        d.ready_timeout = Duration::from_secs(5);
        d
    };
    let launched = ec2::Launched {
        instance: "us-east-1/i-0123456789abcdef0".into(),
        frame_url: None,
        ipv6: None,
        ipv4: None,
    };
    let (port, n) = renderer(vec![json!({"ready": false}), json!({"ready": true})]).await;
    driver(port).ready("ec2-1", &launched).await.unwrap();
    assert_eq!(
        n.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "a renderer that is not ready yet is asked again"
    );
    let (port, _) = renderer(vec![json!({"ready": false, "error": "CUDA init failed"})]).await;
    let e = driver(port)
        .ready("ec2-1", &launched)
        .await
        .expect_err("a failed renderer is not a ready tile");
    assert!(format!("{e:#}").contains("CUDA init failed"), "{e:#}");
}

/// An instance that never serves is given up after 180 s, not 600 s (#3105: a tile stayed
/// black for ten minutes; the slowest healthy launch measured took 84 s). Each one in a row
/// doubles the wait up to 600 s, so a region where every instance is slow is not relaunched
/// every 180 s for ever.
#[tokio::test]
async fn an_instance_that_never_serves_is_given_up_sooner_and_a_slow_region_gets_longer() {
    use fcvm::fleet::coord::ec2::Ec2Driver;
    use fcvm::fleet::coord::ec2_aws::AwsEc2;
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDFORTESTS");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-for-tests");
    let app = axum::Router::new().route(
        "/health",
        axum::routing::get(|| async { axum::Json(json!({"ready": false})) }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let mut d = AwsEc2::new(
        vec!["us-east-1".to_string()],
        "fcvm-fleet-tile-x86_64".into(),
        None,
        "fcvm.example".into(),
    )
    .unwrap();
    assert_eq!(d.ready_timeout, Duration::from_secs(180));
    assert_eq!(d.ready_timeout_max, Duration::from_secs(600));
    let base = fake_ec2_api(FakeEc2Api::default()).await;
    d.endpoints.insert("us-east-1".into(), base);
    d.health_scheme = "http".into();
    d.health_port = port;
    // The same 180 to 600, in milliseconds.
    d.ready_timeout = Duration::from_millis(180);
    d.ready_timeout_max = Duration::from_millis(600);
    let launched = ec2::Launched {
        instance: "us-east-1/i-0123456789abcdef0".into(),
        frame_url: None,
        ipv6: None,
        ipv4: None,
    };
    for (timed_out, want) in [(0, 180), (1, 360), (2, 600), (3, 600), (u32::MAX, 600)] {
        let e = d
            .ready_after("ec2-1", &launched, timed_out)
            .await
            .expect_err("it never serves");
        let e = e.downcast::<ec2::NotServed>().expect("a timeout");
        assert_eq!(e.waited, Duration::from_millis(want), "after {timed_out}");
    }
}

/// Serves according to a script, and records what each launch was told of the tile's
/// timeouts in a row.
struct ScriptedReadyEc2 {
    launches: std::sync::atomic::AtomicUsize,
    told: tokio::sync::mpsc::UnboundedSender<u32>,
}

#[async_trait::async_trait]
impl ec2::Ec2Driver for ScriptedReadyEc2 {
    async fn launch(&self, _tile: &str) -> Result<ec2::Launched, ec2::LaunchError> {
        let n = self
            .launches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(ec2::Launched {
            instance: format!("i-test-{n}"),
            frame_url: None,
            ipv6: None,
            ipv4: None,
        })
    }
    async fn ready(&self, _tile: &str, _l: &ec2::Launched) -> anyhow::Result<ec2::Launched> {
        unreachable!("the tile task tells the driver its timeouts")
    }
    async fn ready_after(
        &self,
        _tile: &str,
        l: &ec2::Launched,
        timed_out: u32,
    ) -> anyhow::Result<ec2::Launched> {
        let _ = self.told.send(timed_out);
        match l.instance.as_str() {
            "i-test-0" => Err(ec2::NotServed {
                instance: l.instance.clone(),
                waited: Duration::from_secs(180),
            }
            .into()),
            "i-test-1" => anyhow::bail!("i-test-1's renderer failed"),
            _ => Ok(l.clone()),
        }
    }
    async fn alive(&self, _tile: &str, l: &ec2::Launched) -> anyhow::Result<ec2::Liveness> {
        Ok(match l.instance.as_str() {
            "i-test-2" => ec2::Liveness::Dead("reclaimed".into()),
            _ => ec2::Liveness::Alive,
        })
    }
    fn liveness_every(&self) -> Duration {
        Duration::from_millis(20)
    }
    async fn terminate(&self, _instance: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn post_scene(
        &self,
        _tile: &str,
        _l: &ec2::Launched,
        _body: &fleet_core::protocol::RendererScene,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn post_budget(
        &self,
        _tile: &str,
        _l: &ec2::Launched,
        _body: &fleet_core::protocol::BudgetBody,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn health(&self, _tile: &str, _l: &ec2::Launched) -> anyhow::Result<serde_json::Value> {
        anyhow::bail!("no renderer")
    }
}

/// The tile task counts its own instances that did not serve in time and tells the driver: a
/// failed renderer does not count, and one that serves starts the count over.
#[tokio::test]
async fn a_tile_tells_the_driver_how_many_instances_in_a_row_did_not_serve() {
    let config = Config {
        ec2_max: 1,
        max_tiles: 1,
        ..Config::default()
    };
    let (tx, mut told) = tokio::sync::mpsc::unbounded_channel();
    let driver: Arc<dyn ec2::Ec2Driver> = Arc::new(ScriptedReadyEc2 {
        launches: Default::default(),
        told: tx,
    });
    let (handle, _actor) = start(
        State::new(config, now_ms()),
        None,
        Some(driver),
        None,
        None,
        None,
    );
    let mut agent = FakeAgent::connect(&handle, "gpu-a", 1);
    agent.assign().await;
    agent.report("slot-1", "running", 1);
    // Timed out, failed, served and reclaimed, served.
    for (launch, want) in [0, 1, 1, 0].into_iter().enumerate() {
        let got = tokio::time::timeout(Duration::from_secs(120), told.recv())
            .await
            .expect("the tile is launched again")
            .unwrap();
        assert_eq!(got, want, "launch {launch}");
    }
}

/// A starting tile's renderer is asked for `/health` every 250 ms, not every describe
/// (3 s): the coordinator saw tiles ready up to 3 s late. EC2 is described once per `poll`
/// all the same, so an instance reclaimed while it boots is still noticed.
#[tokio::test]
async fn a_starting_tile_is_seen_ready_within_the_health_poll_not_the_describe_poll() {
    use fcvm::fleet::coord::ec2::Ec2Driver;
    use fcvm::fleet::coord::ec2_aws::{AwsEc2, HEALTH_POLL};
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDFORTESTS");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-for-tests");
    let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let n2 = n.clone();
    let app = axum::Router::new().route(
        "/health",
        axum::routing::get(move || {
            let i = n2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move { axum::Json(json!({"ready": i >= 2})) }
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let api = FakeEc2Api::default();
    let base = fake_ec2_api(api.clone()).await;
    let mut d = AwsEc2::new(
        vec!["us-east-1".to_string()],
        "fcvm-fleet-tile-x86_64".into(),
        None,
        "fcvm.example".into(),
    )
    .unwrap();
    assert!(d.health_poll == HEALTH_POLL && HEALTH_POLL <= Duration::from_millis(250));
    d.endpoints.insert("us-east-1".into(), base);
    d.health_scheme = "http".into();
    d.health_port = port;
    d.poll = Duration::from_secs(3);
    d.ready_timeout = Duration::from_secs(20);
    let launched = ec2::Launched {
        instance: "us-east-1/i-0123456789abcdef0".into(),
        frame_url: None,
        ipv6: None,
        ipv4: None,
    };
    let t = std::time::Instant::now();
    d.ready("ec2-1", &launched).await.unwrap();
    let took = t.elapsed();
    assert_eq!(n.load(std::sync::atomic::Ordering::SeqCst), 3);
    // Two not-ready answers, then ready: two health polls, far less than one describe poll.
    assert!(took < Duration::from_millis(1500), "ready after {took:?}");
    let describes = api
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, p)| p["Action"] == "DescribeInstances")
        .count();
    assert_eq!(describes, 1, "one describe within the first poll");
}

/// A tile driver for [`FakeEc2Api`] in us-east-1 over `subnets`, with an on-demand template.
fn subnet_tile_driver(base: &str, subnets: &str) -> fcvm::fleet::coord::ec2_aws::AwsEc2 {
    use fcvm::fleet::coord::ec2_aws::{networks, AwsEc2};
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDFORTESTS");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-for-tests");
    let mut d = AwsEc2::new(
        vec!["us-east-1".to_string()],
        "fcvm-fleet-tile-x86_64".into(),
        Some("fcvm-fleet-tile-on-demand-x86_64".into()),
        "fcvm.example".into(),
    )
    .unwrap();
    d.endpoints.insert("us-east-1".into(), base.to_string());
    d.networks = networks(
        &[format!("us-east-1:{subnets}")],
        &["us-east-1:sg-0fleet".to_string()],
    )
    .unwrap();
    d
}

/// A RunInstances that EC2 throttles is sent again after a short backoff, so the launch
/// goes on through its AZs to an instance. Before, a throttle failed the whole launch: on
/// 2026-10-27 a wake's eight tiles sent 56 RunInstances at once, most were throttled, and
/// each throttled tile waited out the tile backoff (1 to 30 s) and started over; the last
/// tile launched 3 min 36 s after the wake.
#[tokio::test]
async fn a_throttled_launch_is_sent_again_not_failed() {
    use fcvm::fleet::coord::ec2::Ec2Driver;
    let api = FakeEc2Api {
        spot_subnets: vec!["subnet-a".into()],
        throttle_runs: Arc::new(std::sync::atomic::AtomicU32::new(3)),
        ..Default::default()
    };
    let base = fake_ec2_api(api.clone()).await;
    let d = subnet_tile_driver(&base, "subnet-a");
    let l = match d.launch("ec2-1").await {
        Ok(l) => l,
        Err(e) => panic!("the launch failed: {e:?}"),
    };
    assert_eq!(l.instance, "us-east-1/i-0123456789abcdef0");
    let runs = api
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, p)| p["Action"] == "RunInstances")
        .count();
    assert_eq!(runs, 4, "three throttled sends and the one that launched");
}

/// The waits before a throttled call is sent again are spread, so the tiles EC2 throttled
/// together do not all send again in the same instant and get throttled again, and they
/// start short (the RunInstances bucket refills within seconds) and stay under the cap.
#[test]
fn throttled_calls_wait_short_jittered_backoffs() {
    use fcvm::fleet::coord::ec2_aws::{throttle_wait, THROTTLE_MAX_WAIT};
    let base = Duration::from_millis(250);
    let first: Vec<Duration> = (0..64).map(|_| throttle_wait(base, 1)).collect();
    assert!(
        first.iter().all(|w| *w >= base / 2 && *w <= base),
        "{first:?}"
    );
    let distinct: std::collections::BTreeSet<Duration> = first.iter().copied().collect();
    assert!(
        distinct.len() > 32,
        "64 waits took {} values: {first:?}",
        distinct.len()
    );
    for attempt in 1..20 {
        assert!(throttle_wait(base, attempt) <= THROTTLE_MAX_WAIT);
    }
    assert!(throttle_wait(base, 3) >= base * 2, "the wait doubles");
}

/// Tiles launching at once share what each option (template, AZ) answered: one launch tries
/// an option whose answer is unknown while the others wait for it, and every launch skips a
/// fresh capacity refusal. Eight tiles over three refused spot AZs then send three spot
/// RunInstances, not 24, and each reaches the on-demand template.
#[tokio::test]
async fn tiles_launching_together_try_a_refused_az_once() {
    use fcvm::fleet::coord::ec2::Ec2Driver;
    let api = FakeEc2Api {
        // No spot capacity in any AZ; on demand launches.
        run_delay: Duration::from_millis(20),
        ..Default::default()
    };
    let base = fake_ec2_api(api.clone()).await;
    let d = Arc::new(subnet_tile_driver(&base, "subnet-a,subnet-b,subnet-c"));
    let launches: Vec<_> = (1..=8)
        .map(|n| {
            let d = d.clone();
            tokio::spawn(async move { d.launch(&format!("ec2-{n}")).await })
        })
        .collect();
    for l in launches {
        match l.await.unwrap() {
            Ok(l) => assert_eq!(l.instance, "us-east-1/i-0123456789abcdef0"),
            Err(e) => panic!("a launch failed: {e:?}"),
        }
    }
    let calls = api.calls.lock().unwrap();
    let runs = |template: &str| {
        calls
            .iter()
            .filter(|(_, p)| {
                p["Action"] == "RunInstances" && p["LaunchTemplate.LaunchTemplateName"] == template
            })
            .count()
    };
    assert_eq!(runs("fcvm-fleet-tile-x86_64"), 3, "one spot try per AZ");
    assert_eq!(
        runs("fcvm-fleet-tile-on-demand-x86_64"),
        8,
        "one on-demand launch per tile"
    );
}

/// With subnets configured for a region, a launch tries each of them (one per AZ) in order,
/// naming the whole interface (subnet, the region's group, a public IPv4 and an IPv6
/// address), and moves to the next AZ on a capacity refusal or an `Unsupported` type, before
/// the next region. Before, a launch named no subnet, so the template's one AZ decided.
#[tokio::test]
async fn the_aws_tile_driver_tries_every_az_of_a_region_before_the_next() {
    use fcvm::fleet::coord::ec2::Ec2Driver;
    use fcvm::fleet::coord::ec2_aws::{networks, AwsEc2};
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDFORTESTS");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-for-tests");
    let api = FakeEc2Api {
        // us-west-2 has capacity for a launch that names no subnet: a launch must not get
        // there while an AZ of us-east-1 has some.
        spot_capacity: vec!["us-west-2".into()],
        spot_subnets: vec!["subnet-c".into()],
        unsupported_subnets: vec!["subnet-a".into()],
        ..Default::default()
    };
    let base = fake_ec2_api(api.clone()).await;
    let regions = vec!["us-east-1".to_string(), "us-west-2".to_string()];
    let mut d = AwsEc2::new(
        regions.clone(),
        "fcvm-fleet-tile-x86_64".into(),
        None,
        "fcvm.example".into(),
    )
    .unwrap();
    for r in &regions {
        d.endpoints.insert(r.clone(), base.clone());
    }
    d.networks = networks(
        &["us-east-1:subnet-a,subnet-b,subnet-c".to_string()],
        &["us-east-1:sg-0fleet".to_string()],
    )
    .unwrap();
    let l = d.launch("ec2-1").await.unwrap();
    assert_eq!(l.instance, "us-east-1/i-0123456789abcdef0");
    let calls = api.calls.lock().unwrap();
    let runs: Vec<&Ec2Call> = calls
        .iter()
        .filter(|(_, p)| p["Action"] == "RunInstances")
        .collect();
    let tried: Vec<(&str, Option<&str>)> = runs
        .iter()
        .map(|(r, p)| {
            (
                r.as_str(),
                p.get("NetworkInterface.1.SubnetId").map(String::as_str),
            )
        })
        .collect();
    assert_eq!(
        tried,
        vec![
            ("us-east-1", Some("subnet-a")),
            ("us-east-1", Some("subnet-b")),
            ("us-east-1", Some("subnet-c")),
        ],
        "every AZ of the first region, in order, and no other region"
    );
    for (_, p) in &runs {
        assert_eq!(
            p["LaunchTemplate.LaunchTemplateName"],
            "fcvm-fleet-tile-x86_64"
        );
        assert_eq!(p["NetworkInterface.1.DeviceIndex"], "0");
        assert_eq!(p["NetworkInterface.1.SecurityGroupId.1"], "sg-0fleet");
        assert_eq!(p["NetworkInterface.1.AssociatePublicIpAddress"], "true");
        assert_eq!(p["NetworkInterface.1.Ipv6AddressCount"], "1");
        assert_eq!(p["NetworkInterface.1.DeleteOnTermination"], "true");
    }
}

/// `--ec2-subnets` and `--ec2-security-group` (or their environment variables) parse into
/// one network per region; a region with subnets and no group is refused at start.
#[test]
fn tile_networks_need_a_group_for_every_region_with_subnets() {
    use fcvm::fleet::coord::ec2_aws::networks;
    let n = networks(
        &[
            "us-east-1:subnet-a,subnet-b".to_string(),
            String::new(),
            "us-west-2:subnet-z".to_string(),
        ],
        &[
            "us-east-1:sg-1".to_string(),
            "us-west-2:sg-2".to_string(),
            "us-east-2:sg-3".to_string(),
        ],
    )
    .unwrap();
    assert_eq!(n["us-east-1"].subnets, vec!["subnet-a", "subnet-b"]);
    assert_eq!(n["us-east-1"].security_group, "sg-1");
    assert_eq!(n["us-west-2"].subnets, vec!["subnet-z"]);
    assert!(
        !n.contains_key("us-east-2"),
        "a group alone names no subnet"
    );
    let e = networks(&["us-east-1:subnet-a".to_string()], &[]).unwrap_err();
    assert!(
        format!("{e:#}").contains("no --ec2-security-group"),
        "{e:#}"
    );
    assert!(networks(&["subnet-a".to_string()], &[]).is_err());
    assert!(networks(
        &[
            "us-east-1:subnet-a".to_string(),
            "us-east-1:subnet-b".to_string()
        ],
        &["us-east-1:sg-1".to_string()]
    )
    .is_err());
}

/// The AWS tile driver: a spot launch from the template, tagged, in the first region with
/// capacity; ready once the instance runs and its renderer answers at `<tile>.<zone>`
/// (resolved to the instance itself); terminate by id in its region. With no spot capacity
/// anywhere it uses the on-demand template, and without one it reports no capacity.
#[tokio::test]
async fn the_aws_tile_driver_launches_waits_and_terminates() {
    use fcvm::fleet::coord::ec2::{Ec2Driver, LaunchError};
    use fcvm::fleet::coord::ec2_aws::AwsEc2;
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDFORTESTS");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-for-tests");
    // The tile's renderer, which must be asked for by the tile's name.
    let hosts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let h2 = hosts.clone();
    let scenes = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let s2 = scenes.clone();
    let renderer = axum::Router::new()
        .route(
            "/health",
            axum::routing::get(move |headers: axum::http::HeaderMap| {
                let h2 = h2.clone();
                async move {
                    h2.lock()
                        .unwrap()
                        .push(headers["host"].to_str().unwrap().to_string());
                    axum::Json(json!({"ready": true}))
                }
            }),
        )
        .route(
            "/scene",
            axum::routing::post(
                move |headers: axum::http::HeaderMap, axum::Json(b): axum::Json<Value>| {
                    let s2 = s2.clone();
                    async move {
                        // A fleet renderer takes a scene only with the scene token.
                        if headers.get("authorization").and_then(|v| v.to_str().ok())
                            != Some("Bearer tok-ec2")
                        {
                            return axum::http::StatusCode::UNAUTHORIZED;
                        }
                        s2.lock().unwrap().push(b);
                        axum::http::StatusCode::OK
                    }
                },
            ),
        );
    let rl = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rport = rl.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(rl, renderer).await.unwrap() });
    let regions = vec!["us-east-1".to_string(), "us-west-2".to_string()];
    let driver = |api: &FakeEc2Api, base: &str, od: Option<&str>| {
        let mut d = AwsEc2::new(
            regions.clone(),
            "fcvm-fleet-tile-x86_64".into(),
            od.map(str::to_string),
            "fcvm.example".into(),
        )
        .unwrap();
        for r in &regions {
            d.endpoints.insert(r.clone(), base.to_string());
        }
        d.health_scheme = "http".into();
        d.health_port = rport;
        d.poll = Duration::from_millis(20);
        d.ready_timeout = Duration::from_secs(5);
        d.scene_token = fcvm::fleet::coord::scene_token::SceneToken::new(Some("tok-ec2".into()));
        let _ = api;
        d
    };

    let api = FakeEc2Api {
        spot_capacity: vec!["us-west-2".into()],
        ..Default::default()
    };
    let base = fake_ec2_api(api.clone()).await;
    let d = driver(&api, &base, None);
    let l = d.launch("ec2-1").await.unwrap();
    assert_eq!(l.instance, "us-west-2/i-0123456789abcdef0");
    assert_eq!(
        l.frame_url.as_deref(),
        Some("wss://ec2-1.fcvm.example/frames")
    );
    {
        // The launches; the template-type reads before each are not counted.
        let calls: Vec<_> = api
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, p)| p["Action"] == "RunInstances")
            .cloned()
            .collect();
        assert_eq!(calls[0].0, "us-east-1", "the first region is tried first");
        let (region, p) = &calls[1];
        assert_eq!(region, "us-west-2");
        assert_eq!(p["LaunchTemplate.Version"], "$Default");
        // The type the rate check passed is the type launched, not whatever the default
        // version names by the time the launch is sent.
        assert_eq!(p["InstanceType"], "g4dn.metal");
        assert_eq!(p["TagSpecification.1.Tag.1.Key"], "Purpose");
        assert_eq!(p["TagSpecification.1.Tag.1.Value"], "fcvm-fleet-tile");
        assert_eq!(p["TagSpecification.1.Tag.2.Value"], "ec2-1");
        assert_eq!(p["TagSpecification.1.Tag.3.Key"], "Fleet");
        assert_eq!(p["TagSpecification.1.Tag.3.Value"], "stage");
    }
    let up = d.ready("ec2-1", &l).await.unwrap();
    assert_eq!(up.ipv4.as_deref(), Some("127.0.0.1"));
    assert_eq!(up.ipv6.as_deref(), Some("2001:db8::5"));
    assert_eq!(
        hosts.lock().unwrap()[0],
        format!("ec2-1.fcvm.example:{rport}")
    );
    // The tile's renderer gets its scene body, layout generation included.
    let mut body =
        fleet_core::protocol::SharedScene::new(&fleet_core::scene::Scene::new(1_000), 16.0 / 9.0)
            .for_renderer(fleet_core::tiling::Rect {
                x: 0.5,
                y: 0.0,
                w: 0.5,
                h: 1.0,
            });
    body.layout_generation = 7;
    body.rect_from_frame = 900;
    d.post_scene("ec2-1", &up, &body).await.unwrap();
    let got = scenes.lock().unwrap()[0].clone();
    assert_eq!(got["layout_generation"], json!(7));
    assert_eq!(got["rect_from_frame"], json!(900));
    assert_eq!(got["rect"]["x"], 0.5);
    d.terminate(&l.instance).await.unwrap();
    {
        let calls = api.calls.lock().unwrap();
        let (region, p) = calls.last().unwrap();
        assert_eq!(
            (region.as_str(), p["Action"].as_str()),
            ("us-west-2", "TerminateInstances")
        );
        assert_eq!(p["InstanceId.1"], "i-0123456789abcdef0");
    }

    // No spot capacity anywhere: the on-demand template, else no capacity.
    let api = FakeEc2Api::default();
    let base = fake_ec2_api(api.clone()).await;
    let l = driver(&api, &base, Some("fcvm-fleet-tile-od-x86_64"))
        .launch("ec2-2")
        .await
        .unwrap();
    assert_eq!(l.instance, "us-east-1/i-0123456789abcdef0");
    assert_eq!(
        api.calls.lock().unwrap().last().unwrap().1["LaunchTemplate.LaunchTemplateName"],
        "fcvm-fleet-tile-od-x86_64"
    );
    match driver(&api, &base, None).launch("ec2-3").await {
        Err(LaunchError::NoCapacity(why)) => {
            assert!(
                why.contains("us-east-1") && why.contains("us-west-2"),
                "{why}"
            )
        }
        other => panic!("expected no capacity, got {other:?}"),
    }
}

/// A DNS query for `name` and `qtype` to `server` over UDP (or TCP): the rcode, whether AA
/// is set, and the addresses of the answer.
async fn ask_dns(
    server: fcvm::fleet::coord::authority::Served,
    name: &str,
    qtype: u16,
    tcp: bool,
) -> (u8, bool, Vec<String>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut q = vec![0x12, 0x34, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for l in name.split('.') {
        q.push(l.len() as u8);
        q.extend_from_slice(l.as_bytes());
    }
    q.push(0);
    q.extend_from_slice(&qtype.to_be_bytes());
    q.extend_from_slice(&[0, 1]);
    let m = if tcp {
        let mut s = tokio::net::TcpStream::connect(server.tcp).await.unwrap();
        s.write_all(&(q.len() as u16).to_be_bytes()).await.unwrap();
        s.write_all(&q).await.unwrap();
        let len = s.read_u16().await.unwrap() as usize;
        let mut m = vec![0; len];
        s.read_exact(&mut m).await.unwrap();
        m
    } else {
        let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        sock.send_to(&q, server.udp).await.unwrap();
        let mut buf = [0u8; 1500];
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), sock.recv_from(&mut buf))
            .await
            .expect("an answer within 2 s")
            .unwrap();
        buf[..n].to_vec()
    };
    assert_eq!(&m[..2], &[0x12, 0x34]);
    let an = u16::from_be_bytes([m[6], m[7]]);
    let mut i = q.len();
    let mut out = Vec::new();
    for _ in 0..an {
        assert_eq!(m[i] & 0xC0, 0xC0, "an answer owned by the question's name");
        let t = u16::from_be_bytes([m[i + 2], m[i + 3]]);
        let len = u16::from_be_bytes([m[i + 10], m[i + 11]]) as usize;
        let rd = &m[i + 12..i + 12 + len];
        match (t, len) {
            (1, 4) => out.push(std::net::Ipv4Addr::new(rd[0], rd[1], rd[2], rd[3]).to_string()),
            (28, 16) => {
                out.push(std::net::Ipv6Addr::from(<[u8; 16]>::try_from(rd).unwrap()).to_string())
            }
            _ => {}
        }
        i += 12 + len;
    }
    (m[3] & 0xF, m[2] & 0x04 != 0, out)
}

/// Launch names in `tiles.fcvm.example`, and the zone the actor will publish.
fn subzone_names() -> (
    fcvm::fleet::coord::Names,
    tokio::sync::watch::Receiver<Arc<fcvm::fleet::coord::authority::Zone>>,
) {
    use fcvm::fleet::coord::authority::{Acme, Zone, ZoneConfig};
    let cfg = Arc::new(
        ZoneConfig::new(
            "tiles.fcvm.example",
            &["ns1-tiles.fcvm.example".into()],
            Acme::Cname("_acme-challenge.fcvm.example".into()),
        )
        .unwrap(),
    );
    let (zone, rx) = tokio::sync::watch::channel(Arc::new(Zone::default()));
    (fcvm::fleet::coord::Names { cfg, zone }, rx)
}

/// A coordinator serving the launch names' subzone, its DNS server's address, the zone it
/// answers from, and an agent with one slot.
async fn subzone_fixture() -> (
    Handle,
    fcvm::fleet::coord::authority::Served,
    tokio::sync::watch::Receiver<Arc<fcvm::fleet::coord::authority::Zone>>,
    FakeAgent,
) {
    subzone_fixture_with(Config::default(), None).await
}

async fn subzone_fixture_with(
    config: Config,
    ec2: Option<Arc<dyn ec2::Ec2Driver>>,
) -> (
    Handle,
    fcvm::fleet::coord::authority::Served,
    tokio::sync::watch::Receiver<Arc<fcvm::fleet::coord::authority::Zone>>,
    FakeAgent,
) {
    use fcvm::fleet::coord::authority::Authority;
    let (names, rx) = subzone_names();
    let server = Authority {
        cfg: names.cfg.clone(),
        zone: rx.clone(),
    }
    .serve("127.0.0.1:0".parse().unwrap(), 1000)
    .await
    .unwrap();
    let (handle, _actor) = start(
        State::new(config, now_ms()),
        None,
        ec2,
        None,
        None,
        Some(names),
    );
    let mut agent = FakeAgent::connect(&handle, "gpu-a", 1);
    agent.assign().await;
    (handle, server, rx, agent)
}

fn report_slot(agent: &FakeAgent, generation: u64, v6: Option<&str>, v4: Option<&str>) {
    agent
        .to_coord
        .send(AgentMsg::Slot(SlotReport {
            id: "slot-1".into(),
            phase: if v6.is_some() { "running" } else { "starting" }.into(),
            generation,
            ipv6: v6.map(str::to_string),
            ipv4: v4.map(str::to_string),
            v4_port: v4.map(|_| 20200),
            ..Default::default()
        }))
        .unwrap();
}

/// `Authority::serve` on port 0 used to take the port the kernel gave the UDP socket and
/// bind TCP to that number. UDP and TCP have separate port spaces, so the TCP bind failed
/// ("binding TCP 127.0.0.1:<port>") whenever any other socket on the host held that TCP
/// port. The kernel picks each protocol's port itself now. It returns the same number for
/// both about once in the ephemeral range's size (28,232 here), so in 16 serves at least one
/// pair differs; with TCP's port copied from UDP's, every pair is equal.
#[tokio::test]
async fn dns_port_zero_is_asked_of_the_kernel_once_per_protocol() {
    use fcvm::fleet::coord::authority::Authority;
    let (names, rx) = subzone_names();
    let mut served = Vec::new();
    for _ in 0..16 {
        let a = Authority {
            cfg: names.cfg.clone(),
            zone: rx.clone(),
        };
        served.push(a.serve("127.0.0.1:0".parse().unwrap(), 1000).await.unwrap());
    }
    assert!(
        served.iter().any(|s| s.udp.port() != s.tcp.port()),
        "TCP's port was copied from UDP's in all {} serves: {served:?}",
        served.len()
    );
}

/// `serve` binds TCP to `listen` itself. Rebuilding the address from its IP and a port
/// drops the scope id of a link-local IPv6 address (`fe80::1%eth0`): UDP binds, TCP fails with
/// EINVAL, and the coordinator does not start. A runtime test needs an interface with a
/// link-local address, which a CI host may not have, so this pins the source.
#[test]
fn dns_serve_binds_tcp_to_the_listen_address_as_given() {
    let src = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/fleet/coord/authority.rs"
    ))
    .unwrap();
    let from = src.find("pub async fn serve").expect("serve");
    let body = &src[from..from + src[from..].find("\n    }\n").expect("end of serve")];
    assert!(
        body.contains("TcpListener::bind(listen)"),
        "serve must bind TCP to `listen`:\n{body}"
    );
    assert!(
        !body.contains("SocketAddr::new"),
        "serve must not rebuild an address from its IP: the scope id is lost:\n{body}"
    );
}

/// The first snapshot whose tile shows both frame URLs other than `not`; the zone the DNS
/// server answers from is read right after it.
async fn published_urls(
    handle: &Handle,
    zone: &tokio::sync::watch::Receiver<Arc<fcvm::fleet::coord::authority::Zone>>,
    not: Option<&str>,
) -> (String, String, Arc<fcvm::fleet::coord::authority::Zone>) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let tile = serde_json::from_str::<Value>(handle.snapshot.borrow().text()).unwrap()["state"]
            ["tiles"][0]
            .clone();
        let z = zone.borrow().clone();
        if let (Some(v6), Some(v4)) = (tile["frame_url"].as_str(), tile["frame_url_v4"].as_str()) {
            if Some(v6) != not {
                return (v6.to_string(), v4.to_string(), z);
            }
        }
        assert!(Instant::now() < deadline, "no published URLs: {tile}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn host_of(url: &str) -> String {
    let rest = url.strip_prefix("wss://").unwrap();
    rest.split(['/', ':']).next().unwrap().to_string()
}

/// With the subzone served by the coordinator, a launch's names are published as they are
/// minted, with no wait: the zone already holds them when a snapshot first shows them, and
/// the server answers them (AA) over UDP and TCP. A relaunch's new names replace them, and
/// the old ones stop answering.
#[tokio::test]
async fn a_minted_name_answers_at_once_and_a_replaced_one_does_not() {
    let (handle, server, zone, agent) = subzone_fixture().await;
    report_slot(&agent, 1, Some("2001:db8::1"), Some("192.0.2.10"));
    let (v6_url, v4_url, z) = published_urls(&handle, &zone, None).await;
    let (v6, v4) = (host_of(&v6_url), host_of(&v4_url));
    assert!(
        v6.starts_with("slot-1-") && v6.ends_with(".tiles.fcvm.example"),
        "{v6_url}"
    );
    assert_eq!(v4_url, format!("wss://{v4}:20200/frames"));
    // In the zone before the snapshot named it.
    assert!(z.aaaa.contains_key(&v6) && z.a.contains_key(&v4), "{z:?}");
    assert_eq!(
        ask_dns(server, &v6, 28, false).await,
        (0, true, vec!["2001:db8::1".to_string()])
    );
    assert_eq!(
        ask_dns(server, &v4, 1, true).await,
        (0, true, vec!["192.0.2.10".to_string()])
    );
    // The relaunch: the old names answer until the new launch's replace them.
    report_slot(&agent, 2, None, None);
    report_slot(&agent, 2, Some("2001:db8::2"), Some("192.0.2.11"));
    let (new_url, _, _) = published_urls(&handle, &zone, Some(&v6_url)).await;
    let new = host_of(&new_url);
    assert_ne!(new, v6);
    assert_eq!(
        ask_dns(server, &new, 28, false).await,
        (0, true, vec!["2001:db8::2".to_string()])
    );
    assert_eq!(ask_dns(server, &v6, 28, false).await, (3, true, vec![]));
    assert_eq!(ask_dns(server, &v4, 1, false).await, (3, true, vec![]));
    // Outside the subzone: refused.
    assert_eq!(
        ask_dns(server, "slot-1.fcvm.example", 28, false).await,
        (5, false, vec![])
    );
}

/// A slot that reports another address at the same generation gets new names at once; its
/// old names pointed at an address it left, and stop answering.
#[tokio::test]
async fn a_new_address_at_the_same_generation_gets_new_names() {
    let (handle, server, zone, agent) = subzone_fixture().await;
    report_slot(&agent, 1, Some("2001:db8::1"), Some("192.0.2.10"));
    let (first, _, _) = published_urls(&handle, &zone, None).await;
    report_slot(&agent, 1, Some("2001:db8::5"), Some("192.0.2.10"));
    let (second, _, _) = published_urls(&handle, &zone, Some(&first)).await;
    assert_ne!(host_of(&first), host_of(&second));
    assert_eq!(
        ask_dns(server, &host_of(&second), 28, false).await,
        (0, true, vec!["2001:db8::5".to_string()])
    );
    assert_eq!(
        ask_dns(server, &host_of(&first), 28, false).await,
        (3, true, vec![])
    );
}

/// The aggregate `id` in the latest snapshot (`agg:gpu-a`, `agg:ec2`), or null.
fn aggregate_of(handle: &Handle, id: &str) -> Value {
    let state = &serde_json::from_str::<Value>(handle.snapshot.borrow().text()).unwrap()["state"];
    state["aggregates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == id)
        .cloned()
        .unwrap_or(Value::Null)
}

/// The first snapshot in which aggregate `id` shows a `frame_url` other than `not`: its two
/// frame URLs.
async fn aggregate_urls(handle: &Handle, id: &str, not: Option<&str>) -> (String, String) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let a = aggregate_of(handle, id);
        if let (Some(v6), Some(v4)) = (a["frame_url"].as_str(), a["frame_url_v4"].as_str()) {
            if Some(v6) != not {
                return (v6.to_string(), v4.to_string());
            }
        }
        assert!(
            Instant::now() < deadline,
            "no published aggregator URLs: {a}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn report_aggregate(agent: &FakeAgent, v6: Option<&str>, v4: Option<&str>) {
    agent
        .to_coord
        .send(AgentMsg::Aggregate {
            frame_url: "ws://gpu-a.internal:20300/frames".into(),
            ipv6: v6.map(str::to_string),
            ipv4: v4.map(str::to_string),
            v4_port: v4.map(|_| 20208),
        })
        .unwrap();
}

/// A host aggregator that serves browsers is named like a launch, under
/// `agg-<host>-<token>` in the subzone: AAAA its own IPv6 address, the `-v4` A the host's
/// IPv4 address with the aggregator's port in `frame_url_v4`, and the coordinator's server
/// answers both from the moment the page can read them. An aggregator that reports no
/// public address gets no URL (the page is https and cannot open its plain one) and no
/// names. A new address is a new label, and the old names stop answering.
#[tokio::test]
async fn a_host_aggregator_is_named_in_the_subzone_and_answers() {
    let (handle, server, _zone, agent) = subzone_fixture().await;
    report_slot(&agent, 1, Some("2001:db8::2"), Some("192.0.2.10"));
    let deadline = Instant::now() + Duration::from_secs(5);
    while aggregate_of(&handle, "agg:gpu-a").is_null() {
        assert!(Instant::now() < deadline, "the host's band never appeared");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    report_aggregate(&agent, None, None);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let a = aggregate_of(&handle, "agg:gpu-a");
    assert!(
        a["frame_url"].is_null() && a["frame_url_v4"].is_null(),
        "the plain URL reached an https page: {a}"
    );

    report_aggregate(&agent, Some("2001:db8::1"), Some("192.0.2.10"));
    let (v6_url, v4_url) = aggregate_urls(&handle, "agg:gpu-a", None).await;
    let (v6, v4) = (host_of(&v6_url), host_of(&v4_url));
    let label = v6
        .strip_suffix(".tiles.fcvm.example")
        .expect("in the subzone");
    assert!(
        label.starts_with("agg-gpu-a-") && label.len() == "agg-gpu-a-".len() + 8,
        "{v6_url}"
    );
    assert_eq!(v6_url, format!("wss://{label}.tiles.fcvm.example/frames"));
    assert_eq!(
        v4_url,
        format!("wss://{label}-v4.tiles.fcvm.example:20208/frames")
    );
    assert_eq!(
        ask_dns(server, &v6, 28, false).await,
        (0, true, vec!["2001:db8::1".to_string()])
    );
    assert_eq!(
        ask_dns(server, &v4, 1, false).await,
        (0, true, vec!["192.0.2.10".to_string()])
    );

    // Another address (a new host prefix): new names, and the old ones stop answering.
    report_aggregate(&agent, Some("2001:db8:5::1"), Some("192.0.2.10"));
    let (second, _) = aggregate_urls(&handle, "agg:gpu-a", Some(&v6_url)).await;
    assert_ne!(host_of(&second), v6);
    assert_eq!(
        ask_dns(server, &host_of(&second), 28, false).await,
        (0, true, vec!["2001:db8:5::1".to_string()])
    );
    assert_eq!(ask_dns(server, &v6, 28, false).await, (3, true, vec![]));
    assert_eq!(ask_dns(server, &v4, 1, false).await, (3, true, vec![]));
}

/// With published names, a host's aggregator is no poster source until its name is there (the
/// URL its agent reports is on that host's loopback): the poster reads the host's tile.
#[tokio::test]
async fn a_poster_plan_names_no_agents_own_url_once_names_are_published() {
    let (handle, _server, _zone, agent) = subzone_fixture().await;
    // The tile's report follows the aggregator's on one connection, so a plan that names a
    // source was made with both applied.
    agent
        .to_coord
        .send(AgentMsg::Aggregate {
            frame_url: "ws://127.0.0.1:20300/frames".into(),
            ipv6: None,
            ipv4: None,
            v4_port: None,
        })
        .unwrap();
    report_slot(&agent, 1, Some("2001:db8::2"), Some("192.0.2.10"));
    let plan = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            match handle.poster_plan().await {
                Some(plan) if !plan.sources.is_empty() => return plan,
                _ => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    })
    .await
    .expect("a plan with a source");
    assert_eq!(plan.sources.len(), 1, "{:?}", plan.sources);
    assert!(
        plan.sources[0].contains(".tiles.fcvm.example"),
        "{:?}",
        plan.sources
    );
}

/// The EC2 half's aggregator serving browsers with TLS is named `agg-ec2-<token>` in the
/// subzone at the coordinator's own addresses, both on 443, and the server answers both.
#[tokio::test]
async fn the_ec2_aggregator_is_named_in_the_subzone_and_answers() {
    let config = Config {
        ec2_max: 1,
        ec2_aggregate_ipv6: Some("2001:db8:20::5".into()),
        ec2_aggregate_ipv4: Some("192.0.2.44".into()),
        ..Config::default()
    };
    let ec2: Arc<dyn ec2::Ec2Driver> = Arc::new(ec2::FakeEc2::new(
        Duration::from_millis(10),
        Duration::from_millis(10),
    ));
    let (handle, server, _zone, _agent) = subzone_fixture_with(config, Some(ec2)).await;
    let (v6_url, v4_url) = aggregate_urls(&handle, "agg:ec2", None).await;
    let (v6, v4) = (host_of(&v6_url), host_of(&v4_url));
    let label = v6
        .strip_suffix(".tiles.fcvm.example")
        .expect("in the subzone");
    assert!(
        label.starts_with("agg-ec2-") && label.len() == "agg-ec2-".len() + 8,
        "{v6_url}"
    );
    assert_eq!(
        v4_url,
        format!("wss://{label}-v4.tiles.fcvm.example/frames")
    );
    assert_eq!(
        ask_dns(server, &v6, 28, false).await,
        (0, true, vec!["2001:db8:20::5".to_string()])
    );
    assert_eq!(
        ask_dns(server, &v4, 1, true).await,
        (0, true, vec!["192.0.2.44".to_string()])
    );
}

/// An EC2 tile whose renderer reports a fit; it records the budgets posted to it.
struct BudgetEc2 {
    posted: std::sync::Mutex<Vec<fleet_core::protocol::BudgetBody>>,
}

#[async_trait::async_trait]
impl ec2::Ec2Driver for BudgetEc2 {
    async fn launch(&self, _tile: &str) -> Result<ec2::Launched, ec2::LaunchError> {
        Ok(ec2::Launched {
            instance: "i-test".into(),
            frame_url: None,
            ipv6: None,
            ipv4: None,
        })
    }
    async fn ready(&self, _tile: &str, l: &ec2::Launched) -> anyhow::Result<ec2::Launched> {
        Ok(l.clone())
    }
    async fn terminate(&self, _instance: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn post_scene(
        &self,
        _tile: &str,
        _l: &ec2::Launched,
        _body: &fleet_core::protocol::RendererScene,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn post_budget(
        &self,
        _tile: &str,
        _l: &ec2::Launched,
        body: &fleet_core::protocol::BudgetBody,
    ) -> anyhow::Result<()> {
        self.posted.lock().unwrap().push(*body);
        Ok(())
    }
    async fn health(&self, _tile: &str, _l: &ec2::Launched) -> anyhow::Result<serde_json::Value> {
        Ok(json!({"fps": 30.0, "budget_fit": 1.0e6, "t": 5.0}))
    }
}

/// The coordinator reads every tile's fit (the agents' health reports, the EC2 tile's
/// `/health`), and the slowest tile's budget reaches the agents and the EC2 tile with one
/// start time.
#[tokio::test]
async fn the_slowest_tile_sets_one_budget_for_every_tile() {
    let config = Config {
        ec2_max: 1,
        ..Config::default()
    };
    let driver = Arc::new(BudgetEc2 {
        posted: Default::default(),
    });
    let (handle, _actor) = start(
        State::new(config, now_ms()),
        None,
        Some(driver.clone() as Arc<dyn ec2::Ec2Driver>),
        None,
        None,
        None,
    );
    let mut agent = FakeAgent::connect(&handle, "gpu-a", 2);
    agent.assign().await;
    agent.report("slot-1", "running", 1);
    agent.report("slot-2", "running", 1);
    for (id, fit, t) in [("slot-1", 2.0e6, 4.0), ("slot-2", 5.0e5, 6.0)] {
        agent
            .to_coord
            .send(AgentMsg::Health(fleet_core::protocol::HealthReport {
                id: id.into(),
                fps: 30.0,
                gpu: Value::Null,
                budget_fit: Some(fit),
                t: Some(t),
                render_ms_max: None,
                budget_every_pixel: None,
                boot_id: None,
                minecraft: None,
                machine: None,
                vm_stats: None,
            }))
            .unwrap();
    }
    let got = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let CoordMsg::Budget(b) = agent.next().await {
                return b;
            }
        }
    })
    .await
    .expect("a budget within 20 s");
    assert_eq!(got.budget, fleet_core::budget::ladder_floor(5.0e5 / 1.15));
    assert_eq!(
        got.t, 7.0,
        "a second past the newest frame (6.0), on a frame"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while driver.posted.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "the EC2 tile got no budget");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        driver.posted.lock().unwrap()[0],
        fleet_core::protocol::BudgetBody {
            budget: got.budget,
            t: got.t,
            every_pixel: false
        }
    );
}

/// A tile whose own fit draws every pixel while the grid's budget gives it a checkerboard
/// is granted every pixel after three rounds; the slowest tile keeps the grid's budget and
/// its checkerboard.
#[tokio::test]
async fn a_tile_whose_fit_draws_every_pixel_is_granted_it() {
    let (handle, _actor) = start(
        State::new(Config::default(), now_ms()),
        None,
        None,
        None,
        None,
        None,
    );
    let mut agent = FakeAgent::connect(&handle, "gpu-a", 2);
    agent.assign().await;
    agent.report("slot-1", "running", 1);
    agent.report("slot-2", "running", 1);
    // slot-1 fits 825,518 (every pixel of its 550,896 at one sample), slot-2 only its
    // checkerboard (275,173): the grid is under both every-pixel budgets.
    for (id, fit) in [("slot-1", 825_518.0), ("slot-2", 275_173.0)] {
        agent
            .to_coord
            .send(AgentMsg::Health(fleet_core::protocol::HealthReport {
                id: id.into(),
                fps: 30.0,
                gpu: Value::Null,
                budget_fit: Some(fit),
                t: Some(5.0),
                render_ms_max: None,
                budget_every_pixel: Some(275_448.0),
                boot_id: Some(format!("boot-{id}")),
                minecraft: None,
                machine: None,
                vm_stats: None,
            }))
            .unwrap();
    }
    let got = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let CoordMsg::Budget(b) = agent.next().await {
                if b.every_pixel.values().any(|e| e.on) {
                    return b;
                }
            }
        }
    })
    .await
    .expect("a grant within 30 s");
    assert!(
        got.budget < 275_448,
        "the grid draws a checkerboard: {}",
        got.budget
    );
    assert!(got.for_tile("slot-1", Some("boot-slot-1")).every_pixel);
    assert!(!got.for_tile("slot-2", Some("boot-slot-2")).every_pixel);
    assert!(
        !got.for_tile("slot-1", Some("boot-other")).every_pixel,
        "the grant is for the renderer process that earned it"
    );
}

/// One instance of [`PoolEc2`]: state, tags, image, spot request.
type PoolInstance = (String, BTreeMap<String, String>, String, Option<String>);

/// A stateful EC2 for the tile pool: instances with states, tags, images and spot requests.
#[derive(Default)]
struct PoolEc2 {
    instances: BTreeMap<String, PoolInstance>,
    next: u32,
    /// The pool template's current image.
    image: String,
    /// Creating a candidate version must not change launches or invalidate the default pool.
    candidate_image: Option<String>,
    cancelled: Vec<String>,
    /// Instances terminated while their spot request was not cancelled.
    uncancelled_terminates: Vec<String>,
    /// Instances whose StartInstances fails (a spot request not yet disabled).
    start_fails: Vec<String>,
    /// Instances launched more than a week ago.
    old: Vec<String>,
    /// Instances a filtered DescribeInstances lists as stopped and pooled whatever they are
    /// (a list read before a resume and a release changed them).
    listed_stopped: Vec<String>,
    /// TerminateInstances calls that fail before one succeeds.
    terminate_fails: u32,
    /// CreateTags calls for FleetPool that fail before one succeeds.
    pool_tag_fails: u32,
    actions: Vec<String>,
}

async fn pool_ec2_api(api: Arc<std::sync::Mutex<PoolEc2>>) -> String {
    use axum::http::StatusCode;
    let app = axum::Router::new().fallback(move |body: String| {
        let api = api.clone();
        async move {
            let p: BTreeMap<String, String> = body
                .split('&')
                .filter_map(|kv| kv.split_once('='))
                .map(|(k, v)| {
                    let v = v.replace("%24", "$").replace("%3A", ":").replace("%2F", "/");
                    (k.replace("%2E", "."), v)
                })
                .collect();
            let mut a = api.lock().unwrap();
            let action = p["Action"].clone();
            a.actions.push(action.clone());
            let ids = |p: &BTreeMap<String, String>, key: &str| -> Vec<String> {
                (1..)
                    .map_while(|i| p.get(&format!("{key}.{i}")).cloned())
                    .collect()
            };
            let old = a.old.clone();
            let item = |id: &str, (st, tags, img, sir): &PoolInstance| {
                let at = if old.contains(&id.to_string()) {
                    "2020-01-01T00:00:00.000Z".to_string()
                } else {
                    jiff::Timestamp::now().to_string()
                };
                let tags: String = tags
                    .iter()
                    .map(|(k, v)| format!("<item><key>{k}</key><value>{v}</value></item>"))
                    .collect();
                let sir = sir.as_ref().map(|r| format!("<spotInstanceRequestId>{r}</spotInstanceRequestId>")).unwrap_or_default();
                format!("<item><instancesSet><item><instanceId>{id}</instanceId><imageId>{img}</imageId><instanceState><name>{st}</name></instanceState><launchTime>{at}</launchTime><ipAddress>127.0.0.1</ipAddress>{sir}<tagSet>{tags}</tagSet></item></instancesSet></item>")
            };
            let ok = |s: String| (StatusCode::OK, s);
            match action.as_str() {
                "RunInstances" => {
                    a.next += 1;
                    let id = format!("i-pool{:012}", a.next);
                    let mut tags = BTreeMap::new();
                    for i in 1.. {
                        let Some(k) = p.get(&format!("TagSpecification.1.Tag.{i}.Key")) else { break };
                        tags.insert(k.clone(), p[&format!("TagSpecification.1.Tag.{i}.Value")].clone());
                    }
                    // The pool template's requests are persistent; the spot template's one-time.
                    let sir = match p["LaunchTemplate.LaunchTemplateName"].as_str() {
                        "tile-pool" => Some(format!("sir-{}", a.next)),
                        "tile-spot" => Some(format!("sir-once-{}", a.next)),
                        _ => None,
                    };
                    let img = if p["LaunchTemplate.Version"] == "$Default" { a.image.clone() } else { a.candidate_image.clone().unwrap_or_else(|| a.image.clone()) };
                    a.instances.insert(id.clone(), ("running".into(), tags, img, sir));
                    ok(format!("<RunInstancesResponse><instancesSet><item><instanceId>{id}</instanceId></item></instancesSet></RunInstancesResponse>"))
                }
                "DescribeInstances" => {
                    let wanted = ids(&p, "InstanceId");
                    let states = ids(&p, "Filter.2.Value");
                    let fleet = p.get("Filter.3.Value.1").cloned();
                    let items: String = a
                        .instances
                        .iter()
                        .map(|(id, i)| {
                            let mut i = i.clone();
                            if wanted.is_empty() && a.listed_stopped.contains(id) {
                                i.0 = "stopped".into();
                                i.1.insert("FleetPool".into(), "stage-test".into());
                            }
                            (id, i)
                        })
                        .filter(|(id, (st, tags, _, _))| {
                            if !wanted.is_empty() {
                                return wanted.contains(id);
                            }
                            states.contains(st)
                                && tags.get("Purpose").map(String::as_str) == Some("fcvm-fleet-tile")
                                && tags.get("Fleet") == fleet.as_ref()
                        })
                        .map(|(id, i)| item(id, &i))
                        .collect();
                    ok(format!("<DescribeInstancesResponse><reservationSet>{items}</reservationSet></DescribeInstancesResponse>"))
                }
                "DescribeLaunchTemplateVersions" => ok(format!(
                    "<DescribeLaunchTemplateVersionsResponse><launchTemplateVersionSet><item><launchTemplateData><imageId>{}</imageId><instanceType>g4dn.metal</instanceType></launchTemplateData></item></launchTemplateVersionSet></DescribeLaunchTemplateVersionsResponse>",
                    if p["LaunchTemplateVersion.1"] == "$Default" { &a.image } else { a.candidate_image.as_ref().unwrap_or(&a.image) }
                )),
                "StartInstances" => {
                    let id = p["InstanceId.1"].clone();
                    if a.start_fails.contains(&id) {
                        return (StatusCode::BAD_REQUEST, "<Response><Errors><Error><Code>IncorrectSpotRequestState</Code><Message>not yet</Message></Error></Errors></Response>".into());
                    }
                    a.instances.get_mut(&id).unwrap().0 = "running".into();
                    ok("<StartInstancesResponse/>".into())
                }
                "StopInstances" => {
                    let id = p["InstanceId.1"].clone();
                    a.instances.get_mut(&id).unwrap().0 = "stopped".into();
                    ok("<StopInstancesResponse/>".into())
                }
                "CreateTags" => {
                    let id = p["ResourceId.1"].clone();
                    let (k, v) = (p["Tag.1.Key"].clone(), p["Tag.1.Value"].clone());
                    if k == "FleetPool" && a.pool_tag_fails > 0 {
                        a.pool_tag_fails -= 1;
                        // Not a throttle: the driver sends a throttled call again.
                        return (StatusCode::INTERNAL_SERVER_ERROR, "<Response><Errors><Error><Code>InternalError</Code><Message>failed</Message></Error></Errors></Response>".into());
                    }
                    a.instances.get_mut(&id).unwrap().1.insert(k, v);
                    ok("<CreateTagsResponse/>".into())
                }
                "DeleteTags" => {
                    let id = p["ResourceId.1"].clone();
                    let k = p["Tag.1.Key"].clone();
                    a.instances.get_mut(&id).unwrap().1.remove(&k);
                    ok("<DeleteTagsResponse/>".into())
                }
                "DescribeSpotInstanceRequests" => {
                    let items: String = ids(&p, "SpotInstanceRequestId")
                        .iter()
                        .map(|r| {
                            let t = if r.starts_with("sir-once-") { "one-time" } else { "persistent" };
                            format!("<item><spotInstanceRequestId>{r}</spotInstanceRequestId><type>{t}</type></item>")
                        })
                        .collect();
                    ok(format!("<DescribeSpotInstanceRequestsResponse><spotInstanceRequestSet>{items}</spotInstanceRequestSet></DescribeSpotInstanceRequestsResponse>"))
                }
                "CancelSpotInstanceRequests" => {
                    let r = ids(&p, "SpotInstanceRequestId");
                    a.cancelled.extend(r);
                    ok("<CancelSpotInstanceRequestsResponse/>".into())
                }
                "TerminateInstances" => {
                    if a.terminate_fails > 0 {
                        a.terminate_fails -= 1;
                        return (StatusCode::INTERNAL_SERVER_ERROR, "<Response><Errors><Error><Code>InternalError</Code><Message>failed</Message></Error></Errors></Response>".into());
                    }
                    for id in ids(&p, "InstanceId") {
                        let sir = a.instances[&id].3.clone();
                        if sir.is_some_and(|r| !r.starts_with("sir-once-") && !a.cancelled.contains(&r)) {
                            a.uncancelled_terminates.push(id.clone());
                        }
                        a.instances.get_mut(&id).unwrap().0 = "terminated".into();
                    }
                    ok("<TerminateInstancesResponse/>".into())
                }
                _ => (StatusCode::BAD_REQUEST, "<Response><Errors><Error><Code>InvalidAction</Code><Message>no</Message></Error></Errors></Response>".into()),
            }
        }
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    base
}

async fn pool_driver(
    max: usize,
) -> (
    fcvm::fleet::coord::ec2_aws::AwsEc2,
    Arc<std::sync::Mutex<PoolEc2>>,
) {
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDFORTESTS");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-for-tests");
    let api = Arc::new(std::sync::Mutex::new(PoolEc2 {
        image: "ami-0123456789abcdef0".into(),
        ..Default::default()
    }));
    let base = pool_ec2_api(api.clone()).await;
    let mut d = fcvm::fleet::coord::ec2_aws::AwsEc2::new(
        vec!["us-east-1".to_string()],
        "tile-spot".into(),
        Some("tile-on-demand".into()),
        "fcvm.example".into(),
    )
    .unwrap();
    d.endpoints.insert("us-east-1".into(), base);
    d.fleet = "stage-test".into();
    d.pool_max = max;
    d.pool_template = Some("tile-pool".into());
    (d, api)
}

fn state_of(
    api: &Arc<std::sync::Mutex<PoolEc2>>,
    instance: &str,
) -> (String, BTreeMap<String, String>) {
    let id = instance.split_once('/').unwrap().1;
    let a = api.lock().unwrap();
    let (st, tags, _, _) = &a.instances[id];
    (st.clone(), tags.clone())
}

/// A newer candidate template is inert until its version becomes the validated default.
#[tokio::test]
async fn an_unpromoted_template_does_not_launch_or_evict_the_default_tile_pool() {
    use fcvm::fleet::coord::ec2::Ec2Driver;
    let (d, api) = pool_driver(2).await;
    let first = d.launch("ec2-1").await.unwrap();
    d.release(&first.instance).await.unwrap();
    let current = api.lock().unwrap().image.clone();
    api.lock().unwrap().candidate_image = Some("ami-22222222222222222".into());
    let resumed = d
        .resume("ec2-2")
        .await
        .expect("the default image remains current");
    assert_eq!(resumed.instance, first.instance);
    let second = d.launch("ec2-3").await.unwrap();
    {
        let a = api.lock().unwrap();
        let id = second.instance.split_once('/').unwrap().1;
        assert_eq!(
            a.instances[id].2, current,
            "cold launch uses the validated default"
        );
        assert!(
            a.cancelled.is_empty(),
            "publishing a candidate does not evict the pool"
        );
    }
    d.release(&resumed.instance).await.unwrap();
    let promoted = "ami-33333333333333333";
    api.lock().unwrap().image = promoted.into();
    assert!(
        d.resume("ec2-4").await.is_none(),
        "the previous default is retired before resume"
    );
    assert_eq!(state_of(&api, &resumed.instance).0, "terminated");
    let replacement = d.launch("ec2-4").await.unwrap();
    assert_ne!(replacement.instance, resumed.instance);
    let a = api.lock().unwrap();
    let id = replacement.instance.split_once('/').unwrap().1;
    assert_eq!(
        a.instances[id].2, promoted,
        "the replacement launches the new default"
    );
}

/// A tile whose FleetPool tag fails while the fleet sleeps is terminated, not left running
/// with no owner: nothing would stop it until the coordinator's next start sweeps.
#[tokio::test]
async fn a_tile_that_cannot_be_tagged_into_the_pool_is_terminated() {
    use fcvm::fleet::coord::ec2::Ec2Driver;
    let (d, api) = pool_driver(2).await;
    let l = d.launch("ec2-1").await.unwrap();
    api.lock().unwrap().pool_tag_fails = 1;
    d.release(&l.instance).await.unwrap();
    let (st, tags) = state_of(&api, &l.instance);
    assert_eq!(st, "terminated", "tags {tags:?}");
    assert!(api.lock().unwrap().uncancelled_terminates.is_empty());
}

/// A stale pooled instance (an older image) whose termination fails is tried again at the
/// next resume: its claim is released with the failure, not kept for the coordinator's
/// lifetime, where every later resume would step over it and it would stay counted in the pool.
#[tokio::test]
async fn a_stale_pooled_tile_whose_termination_fails_is_terminated_at_the_next_resume() {
    use fcvm::fleet::coord::ec2::Ec2Driver;
    let (d, api) = pool_driver(2).await;
    {
        let mut a = api.lock().unwrap();
        let tags: BTreeMap<String, String> = [
            ("Purpose", "fcvm-fleet-tile"),
            ("Fleet", "stage-test"),
            ("FleetPool", "stage-test"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        a.instances.insert(
            "i-stale000000001".into(),
            (
                "stopped".into(),
                tags,
                "ami-0older0000000000".into(),
                Some("sir-7".into()),
            ),
        );
        a.terminate_fails = 1;
    }
    assert!(d.resume("ec2-1").await.is_none());
    assert_eq!(
        api.lock().unwrap().instances["i-stale000000001"].0,
        "stopped"
    );
    assert!(d.resume("ec2-1").await.is_none());
    let (state, actions) = {
        let a = api.lock().unwrap();
        (a.instances["i-stale000000001"].0.clone(), a.actions.clone())
    };
    assert_eq!(
        state, "terminated",
        "the second resume did not try the stale instance again: {actions:?}"
    );
}

/// DescribeInstances and DescribeSpotInstanceRequests are read item by item: EC2 does not
/// promise the order of an item's elements, so a field before `<instanceId>` (or a request
/// type before its id) belongs to its own item, not to the one before it.
#[test]
fn ec2_answers_parse_by_item_whatever_the_field_order() {
    use fcvm::fleet::coord::ec2_aws::{parse_instances, persistent_requests};
    let xml = "<DescribeInstancesResponse><reservationSet><item><instancesSet>\
        <item><imageId>ami-a</imageId><instanceState><name>stopped</name></instanceState>\
        <tagSet><item><key>FleetPool</key><value>stage</value></item></tagSet>\
        <spotInstanceRequestId>sir-a</spotInstanceRequestId><instanceId>i-a</instanceId></item>\
        <item><instanceId>i-b</instanceId><imageId>ami-b</imageId>\
        <instanceState><name>running</name></instanceState></item>\
        </instancesSet></item></reservationSet></DescribeInstancesResponse>";
    let got = parse_instances(xml);
    assert_eq!(got.len(), 2, "{got:?}");
    let a = got.iter().find(|i| i.id == "i-a").unwrap();
    let b = got.iter().find(|i| i.id == "i-b").unwrap();
    assert_eq!(
        (a.image.as_deref(), a.state.as_str()),
        (Some("ami-a"), "stopped")
    );
    assert!(
        a.pooled && a.spot_request.as_deref() == Some("sir-a"),
        "{a:?}"
    );
    assert_eq!(
        (b.image.as_deref(), b.state.as_str()),
        (Some("ami-b"), "running")
    );
    assert!(!b.pooled && b.spot_request.is_none(), "{b:?}");
    let sirs = "<DescribeSpotInstanceRequestsResponse><spotInstanceRequestSet>\
        <item><type>persistent</type><spotInstanceRequestId>sir-p</spotInstanceRequestId></item>\
        <item><spotInstanceRequestId>sir-o</spotInstanceRequestId><type>one-time</type></item>\
        </spotInstanceRequestSet></DescribeSpotInstanceRequestsResponse>";
    assert_eq!(persistent_requests(sirs), vec!["sir-p".to_string()]);
}

/// A tile released when the fleet sleeps is stopped into the pool, and the next wake starts
/// it (15.5 s to a first frame on staging, against 81 to 84 s for a launch) instead of
/// launching; cold launches use the pool template, whose instances can be stopped.
#[tokio::test]
async fn a_tile_released_into_the_pool_is_started_at_the_next_wake() {
    use fcvm::fleet::coord::ec2::Ec2Driver;
    let (d, api) = pool_driver(2).await;
    assert!(
        d.resume("ec2-1").await.is_none(),
        "an empty pool resumes nothing"
    );
    let l = d.launch("ec2-1").await.unwrap();
    assert_eq!(
        api.lock()
            .unwrap()
            .instances
            .values()
            .next()
            .unwrap()
            .3
            .as_deref(),
        Some("sir-1"),
        "launched from the pool template"
    );
    d.release(&l.instance).await.unwrap();
    let (st, tags) = state_of(&api, &l.instance);
    assert_eq!(st, "stopped");
    assert_eq!(
        tags.get("FleetPool").map(String::as_str),
        Some("stage-test")
    );
    let r = d.resume("ec2-2").await.expect("the pooled tile starts");
    assert_eq!(r.instance, l.instance);
    assert_eq!(
        r.frame_url.as_deref(),
        Some("wss://ec2-2.fcvm.example/frames")
    );
    let (st, tags) = state_of(&api, &r.instance);
    assert_eq!(st, "running");
    assert_eq!(tags.get("FleetTile").map(String::as_str), Some("ec2-2"));
    assert!(!tags.contains_key("FleetPool"));
    let a = api.lock().unwrap();
    assert_eq!(a.actions.iter().filter(|x| *x == "RunInstances").count(), 1);
    assert!(a.uncancelled_terminates.is_empty());
}

/// A full pool, a tile of an older image, and the sweep terminate; every terminate cancels
/// the instance's spot request first (a persistent request would launch a replacement),
/// and a pooled tile that does not start yet stays in the pool for a later wake.
#[tokio::test]
async fn the_pool_keeps_at_most_its_size_and_cancels_spot_requests_before_terminating() {
    use fcvm::fleet::coord::ec2::Ec2Driver;
    let (d, api) = pool_driver(1).await;
    let a1 = d.launch("ec2-1").await.unwrap();
    let a2 = d.launch("ec2-2").await.unwrap();
    d.release(&a1.instance).await.unwrap();
    d.release(&a2.instance).await.unwrap();
    assert_eq!(state_of(&api, &a1.instance).0, "stopped");
    assert_eq!(
        state_of(&api, &a2.instance).0,
        "terminated",
        "the pool holds one"
    );
    assert_eq!(api.lock().unwrap().cancelled, vec!["sir-2".to_string()]);
    // Not startable yet: left pooled, and the tile launches.
    let id1 = a1.instance.split_once('/').unwrap().1.to_string();
    api.lock().unwrap().start_fails.push(id1.clone());
    assert!(d.resume("ec2-3").await.is_none());
    assert_eq!(state_of(&api, &a1.instance).0, "stopped");
    api.lock().unwrap().start_fails.clear();
    // A new image: the pooled tile is stale and is terminated, not started.
    api.lock().unwrap().image = "ami-1123456789abcdef0".into();
    assert!(d.resume("ec2-3").await.is_none());
    assert_eq!(state_of(&api, &a1.instance).0, "terminated");
    // A pooled tile launched more than POOL_MAX_AGE ago (its persistent request would have
    // expired) is terminated, not started.
    let c1 = d.launch("ec2-1").await.unwrap();
    d.release(&c1.instance).await.unwrap();
    assert_eq!(state_of(&api, &c1.instance).0, "stopped");
    api.lock()
        .unwrap()
        .old
        .push(c1.instance.split_once('/').unwrap().1.to_string());
    assert!(d.resume("ec2-1").await.is_none());
    assert_eq!(state_of(&api, &c1.instance).0, "terminated");
    // The sweep keeps a pooled stopped tile and terminates a running one.
    let b1 = d.launch("ec2-1").await.unwrap();
    let b2 = d.launch("ec2-2").await.unwrap();
    d.release(&b1.instance).await.unwrap();
    assert_eq!(d.sweep().await.unwrap(), 1);
    assert_eq!(state_of(&api, &b1.instance).0, "stopped");
    assert_eq!(state_of(&api, &b2.instance).0, "terminated");
    let a = api.lock().unwrap();
    assert!(
        a.uncancelled_terminates.is_empty(),
        "{:?}",
        a.uncancelled_terminates
    );
}

/// The tiles of one wake resume at once: each starts a different pooled instance.
#[tokio::test]
async fn tiles_resuming_at_once_start_distinct_pooled_instances() {
    use fcvm::fleet::coord::ec2::Ec2Driver;
    let (d, _api) = pool_driver(2).await;
    let d = Arc::new(d);
    for t in ["ec2-1", "ec2-2"] {
        let l = d.launch(t).await.unwrap();
        d.release(&l.instance).await.unwrap();
    }
    let (a, b, c) = tokio::join!(d.resume("ec2-1"), d.resume("ec2-2"), d.resume("ec2-3"));
    let got = [a, b, c];
    let mut ids: Vec<String> = got.iter().flatten().map(|l| l.instance.clone()).collect();
    assert_eq!(ids.len(), 2, "{got:?}");
    ids.dedup();
    assert_eq!(ids.len(), 2, "two tiles started one instance: {got:?}");
}

/// The tile task: a tile with no instance asks the pool first; the relaunch of a running
/// tile (a race) launches cold; a tile that leaves the assignment releases its instance.
struct PoolTask {
    calls: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl ec2::Ec2Driver for PoolTask {
    async fn launch(&self, tile: &str) -> Result<ec2::Launched, ec2::LaunchError> {
        let mut c = self.calls.lock().unwrap();
        c.push(format!("launch {tile}"));
        Ok(ec2::Launched {
            instance: format!("i-cold-{}", c.len()),
            frame_url: None,
            ipv6: None,
            ipv4: None,
        })
    }
    async fn resume(&self, tile: &str) -> Option<ec2::Launched> {
        self.calls.lock().unwrap().push(format!("resume {tile}"));
        Some(ec2::Launched {
            instance: "i-pooled".into(),
            frame_url: None,
            ipv6: None,
            ipv4: None,
        })
    }
    async fn release(&self, instance: &str) -> anyhow::Result<()> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("release {instance}"));
        Ok(())
    }
    async fn ready(&self, _tile: &str, l: &ec2::Launched) -> anyhow::Result<ec2::Launched> {
        Ok(l.clone())
    }
    async fn terminate(&self, instance: &str) -> anyhow::Result<()> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("terminate {instance}"));
        Ok(())
    }
    async fn post_scene(
        &self,
        _t: &str,
        _l: &ec2::Launched,
        _b: &fleet_core::protocol::RendererScene,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn post_budget(
        &self,
        _t: &str,
        _l: &ec2::Launched,
        _b: &fleet_core::protocol::BudgetBody,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn health(&self, _t: &str, _l: &ec2::Launched) -> anyhow::Result<serde_json::Value> {
        anyhow::bail!("no renderer")
    }
}

#[tokio::test]
async fn a_wake_resumes_tiles_a_race_launches_them_and_a_sleep_releases_them() {
    use fleet_core::protocol::AssignSlot;
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let driver: Arc<dyn ec2::Ec2Driver> = Arc::new(PoolTask {
        calls: calls.clone(),
    });
    let (handle, _actor) = start(
        State::new(Config::default(), now_ms()),
        None,
        None,
        None,
        None,
        None,
    );
    let slot = |g: u64| AssignSlot {
        id: "ec2-1".into(),
        sbdf: String::new(),
        generation: g,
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
    };
    let (assign, assign_rx) = tokio::sync::watch::channel(vec![slot(1)]);
    let (_scene, scene_rx) = tokio::sync::watch::channel(None);
    let (_budget, budget_rx) = tokio::sync::watch::channel(None);
    tokio::spawn(ec2::run(driver, assign_rx, scene_rx, budget_rx, handle));
    let until = |n: usize| {
        let calls = calls.clone();
        async move {
            tokio::time::timeout(Duration::from_secs(5), async {
                while calls.lock().unwrap().len() < n {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{:?}", calls.lock().unwrap()));
        }
    };
    until(1).await;
    assign.send(vec![slot(2)]).unwrap();
    until(3).await;
    assign.send(vec![]).unwrap();
    until(4).await;
    let c = calls.lock().unwrap().clone();
    assert_eq!(c[..2], ["resume ec2-1", "launch ec2-1"], "{c:?}");
    // The race's old instance is terminated once its replacement is accepted (on a task of
    // its own), and the sleep releases the replacement.
    let mut rest = c[2..].to_vec();
    rest.sort();
    assert_eq!(rest, ["release i-cold-2", "terminate i-pooled"], "{c:?}");
}

/// Without the pool, tiles launch one-time spot; terminating one cancels nothing (a one-time
/// request closes when fulfilled, and the role may not be allowed to cancel it).
#[tokio::test]
async fn a_one_time_spot_tile_is_terminated_without_a_cancel() {
    use fcvm::fleet::coord::ec2::Ec2Driver;
    let (mut d, api) = pool_driver(0).await;
    d.pool_template = None;
    let l = d.launch("ec2-1").await.unwrap();
    d.release(&l.instance).await.unwrap();
    assert_eq!(state_of(&api, &l.instance).0, "terminated");
    let a = api.lock().unwrap();
    assert!(a.cancelled.is_empty(), "{:?}", a.cancelled);
    assert!(!a
        .actions
        .contains(&"CancelSpotInstanceRequests".to_string()));
}

/// A resume works from a list that can be older than its claim: an instance listed stopped
/// and pooled may since have been started for another tile. It is started only if it is
/// stopped and pooled when claimed, so a resume never takes a running tile's instance.
#[tokio::test]
async fn a_resume_does_not_take_an_instance_the_pool_list_shows_stale() {
    use fcvm::fleet::coord::ec2::Ec2Driver;
    let (d, api) = pool_driver(2).await;
    let l = d.launch("ec2-1").await.unwrap();
    let id = l.instance.split_once('/').unwrap().1.to_string();
    // ec2-1 runs on it; the list still says stopped and pooled.
    api.lock().unwrap().listed_stopped.push(id);
    assert!(d.resume("ec2-2").await.is_none());
    let (st, tags) = state_of(&api, &l.instance);
    assert_eq!(st, "running");
    assert_eq!(tags.get("FleetTile").map(String::as_str), Some("ec2-1"));
    assert!(!api
        .lock()
        .unwrap()
        .actions
        .contains(&"StartInstances".to_string()));
}

/// The broadcast aggregator's layout is the whole image, every placed tile read directly
/// (also when its host runs an aggregator), and nothing at all while no tile is placed (the
/// aggregator is then stopped and nothing is pushed).
#[tokio::test]
async fn the_broadcast_layout_is_the_whole_image_of_every_placed_tile() {
    let config = Config {
        max_tiles: 2,
        fcvm_tiles: 2,
        ..Config::default()
    };
    let (handle, _actor) = start(State::new(config, now_ms()), None, None, None, None, None);
    let mut layouts = handle.broadcast_layout.clone();
    assert!(layouts.borrow().is_none(), "a layout with no host");
    let mut a = FakeAgent::connect(&handle, "gpu-a", 2);
    let slots = a.assign().await;
    assert_eq!(slots.len(), 2);
    a.report("slot-1", "running", 1);
    a.report("slot-2", "running", 1);
    let wait =
        |layouts: &mut tokio::sync::watch::Receiver<Option<fcvm::fleet::aggregate::Layout>>,
         ok: fn(&fcvm::fleet::aggregate::Layout) -> bool| {
            let mut layouts = layouts.clone();
            async move {
                tokio::time::timeout(
                    Duration::from_secs(10),
                    layouts.wait_for(|l| l.as_ref().is_some_and(ok)),
                )
                .await
                .expect("the broadcast layout within 10 s")
                .unwrap()
                .clone()
                .unwrap()
            }
        };
    let l = wait(&mut layouts, |l| {
        l.tiles.len() == 2 && l.tiles.iter().all(|t| t.url.is_some())
    })
    .await;
    assert_eq!(
        l.region,
        fleet_core::tiling::Rect {
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0
        }
    );
    let mut ids: Vec<&str> = l.tiles.iter().map(|t| t.id.as_str()).collect();
    ids.sort();
    assert_eq!(ids, vec!["slot-1", "slot-2"]);
    let urls: Vec<&str> = l.tiles.iter().filter_map(|t| t.url.as_deref()).collect();
    assert!(
        urls.contains(&"ws://gpu-host.example:20001/frames"),
        "{urls:?}"
    );
    let tile_rects: Vec<_> = slots.iter().filter_map(|s| s.rect).collect();
    for t in &l.tiles {
        assert!(tile_rects.contains(&t.rect), "a tile at its own rectangle");
    }
    // The host reports its aggregator: the broadcast still reads the tiles, at its own height.
    a.to_coord
        .send(AgentMsg::Aggregate {
            frame_url: "ws://gpu-a.example:20200/frames".into(),
            ipv6: None,
            ipv4: None,
            v4_port: None,
        })
        .unwrap();
    a.report("slot-1", "running", 1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let l = layouts.borrow().clone().unwrap();
    assert_eq!(l.tiles.len(), 2);
    assert!(l.tiles.iter().all(|t| t.id.starts_with("slot-")));
    // The host leaves: no region has a tile, so there is no broadcast layout.
    drop(a.to_coord);
    a.conn.await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(10), layouts.wait_for(|l| l.is_none()))
        .await
        .expect("no layout once the host is gone")
        .unwrap();
}

/// A Lambda tile is part of the AWS half's grid: both the AWS half's aggregate and the
/// broadcast read it by its frame URL, which reaches it through the coordinator's front and
/// its tunnel, so its rectangle is not left black in either.
#[tokio::test]
async fn the_aws_aggregate_and_the_broadcast_read_the_lambda_tiles_too() {
    let config = Config {
        max_tiles: 4,
        fcvm_tiles: 2,
        ec2_max: 2,
        lambda_max: 1,
        ..Config::default()
    };
    let (handle, _actor) = start(State::new(config, now_ms()), None, None, None, None, None);
    let mut a = FakeAgent::connect(&handle, "gpu-a", 2);
    a.assign().await;
    a.report("slot-1", "running", 1);
    a.report("slot-2", "running", 1);
    let lambda = tokio::time::timeout(
        Duration::from_secs(10),
        handle.lambda.clone().wait_for(|l| !l.is_empty()),
    )
    .await
    .expect("a Lambda tile assigned")
    .unwrap()
    .clone();
    let id = lambda[0].id.clone();
    handle
        .send(Event::Lambda {
            at: 0,
            report: SlotReport {
                id: id.clone(),
                phase: "running".into(),
                generation: lambda[0].generation,
                vm: Some("environment-1".into()),
                frame_url: Some(format!("wss://{id}.x.example/frames")),
                ..SlotReport::default()
            },
        })
        .await;
    let url = format!("wss://{id}.x.example/frames");
    let has_lambda = |l: &Option<fcvm::fleet::aggregate::Layout>| {
        l.as_ref().is_some_and(|l| {
            l.tiles
                .iter()
                .any(|t| t.id == id && t.url.as_deref() == Some(url.as_str()))
        })
    };
    tokio::time::timeout(
        Duration::from_secs(10),
        handle.ec2_layout.clone().wait_for(|l| has_lambda(l)),
    )
    .await
    .expect("the AWS half's aggregate reads the Lambda tile")
    .unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        handle.broadcast_layout.clone().wait_for(|l| has_lambda(l)),
    )
    .await
    .expect("the broadcast reads the Lambda tile")
    .unwrap();
}

/// A gate of `seats` seats, a known key, an open playback URL, and short timers.
fn test_gate(seats: usize, grace: Duration) -> Arc<admission::Gate> {
    Arc::new(admission::Gate {
        seats: admission::Seats::new(Some(seats)).with_grace(grace),
        key: admission::AdmitKey([3; 32]),
        playback: Some(admission::Playback::Open(
            "https://playback.example/channel.m3u8".into(),
        )),
        tick: Duration::from_millis(50),
    })
}

/// With every seat held, a new viewer is late: told so, given the broadcast and no direct
/// token, and refused a GPU of its own, so no client state it flips can open a direct
/// stream. The seated viewers' direct tokens validate under the coordinator's key.
#[tokio::test]
async fn a_viewer_past_the_direct_capacity_gets_the_broadcast_and_no_direct_token() {
    let gate = test_gate(2, Duration::from_secs(60));
    let c = coordinator_with(Opts {
        gate: Some(gate.clone()),
        ..Opts::default()
    })
    .await;
    let now = || now_ms() / 1000;
    let mut seated = Vec::new();
    // Each from its own address: one client at its own seat limit is told that instead.
    for ip in ["198.51.100.1", "198.51.100.2"] {
        let mut v = Viewer::connect_from(&c.url, Some(ip)).await;
        let a = v.message("admission").await;
        assert_eq!(a["locked"], false);
        assert!(a["seat"].is_string());
        let hello = v.message("hello").await;
        let token = a["direct"]["value"].as_str().unwrap();
        assert!(admission::direct_token_valid(
            std::slice::from_ref(&gate.key),
            token,
            now()
        ));
        assert!(
            token.contains(hello["viewer"].as_str().unwrap()),
            "the token names its viewer"
        );
        assert_eq!(
            a["broadcast"]["value"],
            "https://playback.example/channel.m3u8"
        );
        seated.push(v);
    }
    let mut late = Viewer::connect(&c.url).await;
    let a = late.message("admission").await;
    assert_eq!(a["locked"], true);
    assert_eq!(a["seat"], Value::Null);
    assert_eq!(
        a["direct"],
        Value::Null,
        "a late viewer holds no direct token"
    );
    assert_eq!(a["reason"], "All 2 places for live video are taken.");
    assert_eq!(
        a["broadcast"]["value"],
        "https://playback.example/channel.m3u8"
    );
    assert_eq!(a["seat_free"], false);
    assert_eq!(a["capacity"], 2);
    // A GPU of its own is a direct stream too.
    late.intent("own", "claim_gpu", claim_args()).await;
    let r = late.receipt("own").await;
    assert_eq!(r["outcome"], "refused");
    assert_eq!(r["reason"], live::LATE_CLAIM);
    // And so is taking one back after a restart: a page that comes back late holds no direct
    // token to view it with. Refused before the claim is looked up, unrecorded.
    late.intent("resume", "resume_claim", claim_args()).await;
    let r = late.receipt("resume").await;
    assert_eq!(
        (r["outcome"].as_str(), r["version"].as_u64()),
        (Some("refused"), Some(0)),
        "{r}"
    );
    assert_eq!(r["reason"], live::LATE_CLAIM);
    // So is a borrowed phone.
    late.intent("phone", "claim_phone", json!({})).await;
    let r = late.receipt("phone").await;
    assert_eq!(r["outcome"], "refused");
    assert_eq!(r["reason"], live::LATE_CLAIM);
    // And a borrowed Windows sandbox, which is shown from its direct stream too.
    late.intent("sandbox", "claim_windows", json!({})).await;
    let r = late.receipt("sandbox").await;
    assert_eq!(r["outcome"], "refused");
    assert_eq!(r["reason"], live::LATE_CLAIM);
    // And a borrowed Minecraft server, which is driven over its tile's view socket, whose
    // first message is a direct token.
    late.intent("server", "claim_minecraft", json!({})).await;
    let r = late.receipt("server").await;
    assert_eq!(r["outcome"], "refused");
    assert_eq!(r["reason"], live::LATE_CLAIM);
    // No later admission ever gives it a token.
    tokio::time::sleep(Duration::from_millis(300)).await;
    while let Ok(Some(Ok(m))) =
        tokio::time::timeout(Duration::from_millis(100), late.ws.next()).await
    {
        if let Message::Text(t) = m {
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["type"] == "admission" {
                assert_eq!(v["direct"], Value::Null);
            }
        }
    }
}

/// A seat stays with its ticket for the grace after its connection closes: a newcomer is
/// still late, the page that comes back with the ticket has its seat again. Past the grace
/// the seat frees, a late viewer still connected is told (and stays late: no promotion
/// mid-session), and the next connection is seated.
#[tokio::test]
async fn a_closed_seat_is_kept_for_its_ticket_then_freed_without_promoting_anyone() {
    let gate = test_gate(1, Duration::from_millis(600));
    let c = coordinator_with(Opts {
        gate: Some(gate.clone()),
        ..Opts::default()
    })
    .await;
    let mut first = Viewer::connect(&c.url).await;
    let a = first.message("admission").await;
    let ticket = a["seat"].as_str().unwrap().to_string();
    let mut late = Viewer::connect(&c.url).await;
    assert_eq!(late.message("admission").await["locked"], true);
    first.ws.close(None).await.unwrap();
    drop(first);
    tokio::time::sleep(Duration::from_millis(150)).await;
    // Within the grace: the newcomer is late, the ticket's page is seated again.
    let mut other = Viewer::connect(&c.url).await;
    assert_eq!(other.message("admission").await["locked"], true);
    drop(other);
    // A ticket in the URL is not read (a URL lands in access logs): the page is late.
    let mut by_url = Viewer::connect(&format!("{}?seat={ticket}", c.url)).await;
    assert_eq!(by_url.message("admission").await["locked"], true);
    drop(by_url);
    let mut back = Viewer::connect_with_seat(&c.url, &ticket).await;
    let a = back.message("admission").await;
    assert_eq!(a["locked"], false);
    assert_eq!(a["seat"], ticket.as_str());
    // Closed again and past the grace: the late viewer is told a seat is free, and is
    // still late.
    back.ws.close(None).await.unwrap();
    drop(back);
    let freed = late
        .message_where("admission", |m| m["seat_free"] == true)
        .await;
    assert_eq!(freed["locked"], true);
    assert_eq!(freed["direct"], Value::Null);
    // A reload is a new connection, admitted afresh.
    let mut reload = Viewer::connect(&c.url).await;
    assert_eq!(reload.message("admission").await["locked"], false);
}

const OFFICE: &str = "198.51.100.7";
const ANN: &str = "ann-0123456789abcdef";
const BOB: &str = "bob-0123456789abcdef";

/// A coordinator with `seats` seats: its `/live` URL and its gate.
async fn with_seats(seats: usize, grace: Duration) -> (String, Arc<admission::Gate>) {
    let gate = test_gate(seats, grace);
    let c = coordinator_with(Opts {
        gate: Some(gate.clone()),
        trust_cf: true,
        ..Opts::default()
    })
    .await;
    (c.url, gate)
}

/// The people of one office share an address. With the default 500 seats, 50 of their pages are
/// seated, and the next is told why it is not.
#[tokio::test]
async fn an_office_behind_one_address_is_seated_up_to_a_tenth_of_the_seats() {
    let (url, _) = with_seats(500, Duration::from_secs(60)).await;
    let mut pages = Vec::new();
    for i in 1..=50 {
        let mut v = Viewer::connect_from(&url, Some(OFFICE)).await;
        let a = v.message("admission").await;
        assert_eq!(a["locked"], false, "page {i} of the office: {a}");
        pages.push(v);
    }
    let mut next = Viewer::connect_from(&url, Some(OFFICE)).await;
    let a = next.message("admission").await;
    assert_eq!(a["locked"], true, "one address took more than its share");
    assert_eq!(
        a["reason"],
        "50 pages on your network are showing live video, the most one network may have."
    );
    let mut elsewhere = Viewer::connect_from(&url, Some("198.51.100.8")).await;
    assert_eq!(elsewhere.message("admission").await["locked"], false);
}

/// A hidden page gives its seat back after the grace though its socket stays open, and takes a
/// seat again when it is shown. Hidden for less than the grace, it keeps the one it had.
#[tokio::test]
async fn a_hidden_page_gives_its_seat_back_and_takes_one_when_it_is_shown() {
    let (url, gate) = with_seats(1, Duration::from_millis(400)).await;
    let mut ann = Viewer::connect_tab(&url, OFFICE, ANN, false).await;
    let first = ann.message("admission").await;
    assert_eq!(first["locked"], false);
    let mut bob = Viewer::connect_tab(&url, OFFICE, BOB, true).await;
    assert_eq!(bob.message("admission").await["locked"], true);
    // A quick look at another tab: hers when she is back, and bob is not seated.
    ann.visible(false).await;
    ann.visible(true).await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(gate.seats.held(Instant::now()), 1);
    assert!(gate
        .seats
        .holds(first["seat"].as_str().unwrap(), Instant::now()));
    // Hidden past the grace: bob, whose page waits, is seated without a reload.
    ann.visible(false).await;
    let a = bob.next_admission(|m| m["locked"] == false).await;
    assert!(a["direct"]["value"].is_string());
    // Shown again while bob watches: she is told why, and is seated once he is gone.
    ann.visible(true).await;
    let a = ann.next_admission(|m| m["locked"] == true).await;
    assert_eq!(a["reason"], "All 1 places for live video are taken.");
    assert_eq!(a["movable"], false, "bob's seat is not hers to move");
}

/// "Watch here instead": with every place held, a page takes the seat of its own browser's other
/// tab, which is told at once; another person behind the same address keeps theirs, and one who
/// holds none gets nothing.
#[tokio::test]
async fn take_seat_moves_a_seat_between_tabs_of_one_browser_only() {
    let (url, gate) = with_seats(2, Duration::from_secs(60)).await;
    let mut bob = Viewer::connect_tab(&url, OFFICE, BOB, false).await;
    let bobs = bob.message("admission").await["seat"].clone();
    let mut old = Viewer::connect_tab(&url, OFFICE, ANN, false).await;
    assert_eq!(old.message("admission").await["locked"], false);

    let mut eve = Viewer::connect_tab(&url, OFFICE, "eve-0123456789abcdef", true).await;
    let a = eve.message("admission").await;
    assert_eq!((&a["locked"], &a["movable"]), (&json!(true), &json!(false)));
    eve.send(json!({"type": "take_seat"})).await;
    assert_eq!(
        eve.message("admission").await["locked"],
        true,
        "a stranger took a seat"
    );

    let mut new = Viewer::connect_tab(&url, OFFICE, ANN, true).await;
    let a = new.message("admission").await;
    assert_eq!((&a["locked"], &a["movable"]), (&json!(true), &json!(true)));
    assert_eq!(
        a["reason"],
        "2 pages on your network are showing live video, the most one network may have. \
         One of them is another tab of yours."
    );
    new.send(json!({"type": "take_seat"})).await;
    let a = new.next_admission(|m| m["locked"] == false).await;
    assert!(a["direct"]["value"].is_string());
    let told = old.next_admission(|m| m["locked"] == true).await;
    assert_eq!(told["reason"], admission::MOVED_REASON);
    assert_eq!(told["direct"], Value::Null);
    assert_eq!(told["movable"], true, "and it can be moved back");
    assert!(
        gate.seats.holds(bobs.as_str().unwrap(), Instant::now()),
        "another person's seat was taken"
    );
    assert_eq!(gate.seats.held(Instant::now()), 2);
}

/// Switching between two tabs of one browser with every place held: the tab on screen has the
/// live video, whichever of the two messages (one shown, one hidden) comes first, and the hidden
/// one is told at once to close its streams, which its seat no longer covers.
#[tokio::test]
async fn the_live_video_follows_the_visible_tab_of_a_browser() {
    let (url, gate) = with_seats(1, Duration::from_secs(60)).await;
    let mut a = Viewer::connect_tab(&url, OFFICE, ANN, true).await;
    assert_eq!(a.message("admission").await["locked"], false);
    let mut b = Viewer::connect_tab(&url, OFFICE, ANN, true).await;
    assert_eq!(b.message("admission").await["locked"], true);
    a.visible(false).await;
    b.next_admission(|m| m["locked"] == false).await;
    tokio::time::timeout(Duration::from_secs(10), a.message("pause"))
        .await
        .expect("the hidden tab is told to close its streams within 10 s");
    // Back to the first tab, and its message is the first to arrive.
    a.visible(true).await;
    a.next_admission(|m| m["locked"] == true).await;
    b.visible(false).await;
    a.next_admission(|m| m["locked"] == false).await;
    assert_eq!(gate.seats.held(Instant::now()), 1);
}

/// A client whose first message is not a seat message is admitted without a ticket at once,
/// and that message is handled like any other; one that sends nothing is admitted after
/// `SEAT_WAIT`.
#[tokio::test]
async fn a_first_message_that_is_not_a_seat_is_still_handled() {
    let gate = test_gate(2, Duration::from_millis(600));
    let c = coordinator_with(Opts {
        gate: Some(gate.clone()),
        ..Opts::default()
    })
    .await;
    let mut v = Viewer::connect_silent(&c.url).await;
    v.send(json!({"type": "ping", "client_unix_ms": 7.0})).await;
    let started = std::time::Instant::now();
    assert_eq!(v.message("admission").await["locked"], false);
    assert!(started.elapsed() < fcvm::fleet::coord::live::SEAT_WAIT);
    assert_eq!(v.message("clock").await["client_unix_ms"], 7.0);
    let mut quiet = Viewer::connect_silent(&c.url).await;
    let started = std::time::Instant::now();
    assert_eq!(quiet.message("admission").await["locked"], false);
    assert!(started.elapsed() >= fcvm::fleet::coord::live::SEAT_WAIT - Duration::from_millis(100));
}

/// A tile lent to a visitor ("Your own GPU") draws that visitor's private camera over the
/// whole image: the broadcast keeps its rectangle black instead of streaming it.
#[tokio::test]
async fn the_broadcast_never_streams_a_borrowed_tile() {
    let (url, handle) = coordinator(allow_all()).await;
    let mut agent = FakeAgent::connect(&handle, "gpu-a", 2);
    agent.assign().await;
    agent.report("slot-1", "running", 1);
    agent.report("slot-2", "running", 1);
    let mut a = Viewer::connect_from(&url, Some("198.51.100.1")).await;
    a.until(|s| s["tiles"][1]["phase"] == "running").await;
    a.intent("c1", "claim_gpu", claim_args()).await;
    assert_eq!(a.receipt("c1").await["outcome"], "committed");
    loop {
        if agent.assign().await[1].private_camera.is_some() {
            break;
        }
    }
    // The private VM is up and has its frames.
    agent.report("slot-2", "running", 2);
    a.message_where("claim", |m| m["claim"]["phase"] == "running")
        .await;
    let mut layouts = handle.broadcast_layout.clone();
    let l = tokio::time::timeout(
        Duration::from_secs(10),
        layouts.wait_for(|l| {
            l.as_ref()
                .is_some_and(|l| l.tiles.iter().any(|t| t.id == "slot-1" && t.url.is_some()))
        }),
    )
    .await
    .expect("a broadcast layout")
    .unwrap()
    .clone()
    .unwrap();
    for t in &l.tiles {
        assert!(
            t.id != "slot-2" || t.url.is_none(),
            "the broadcast streams the borrowed tile: {:?}",
            t.url
        );
    }
}

/// A coordinator whose direct tokens are made with `key` (hex).
fn start_with_keys(state: State, key: &str) -> (Handle, tokio::task::JoinHandle<()>) {
    let keys = fcvm::fleet::coord::Keys {
        admit: vec![key.to_string()],
        mirror: vec![key.to_string()],
    };
    fcvm::fleet::coord::start_with_groups(state, None, None, None, None, vec![], None, keys)
}

/// The GPU mirror's key and the direct-stream key are handed out with or without a
/// broadcast, and reach the agents' scenes (which give the mirror's to phones only) but no
/// browser.
#[tokio::test]
async fn mirror_keys_reach_phones_with_or_without_a_broadcast() {
    use fcvm::fleet::coord::admission_keys;
    let key = "cd".repeat(32);
    let mut gate = admission::Gate::open();
    gate.key = admission::AdmitKey::from_hex(&key).unwrap();
    assert_eq!(gate.seats.capacity(), None, "no broadcast");
    let given = admission_keys(&gate);
    assert_eq!(
        (given.admit, given.mirror),
        (vec![key.clone()], vec![key.clone()])
    );
    gate.seats = admission::Seats::new(Some(500));
    let given = admission_keys(&gate);
    assert_eq!(
        (given.admit, given.mirror),
        (vec![key.clone()], vec![key.clone()])
    );
    let config = Config {
        max_tiles: 1,
        fcvm_tiles: 1,
        ..Config::default()
    };
    let (handle, _actor) = start_with_keys(State::new(config, now_ms()), &key);
    let mut a = FakeAgent::connect(&handle, "gpu-a", 1);
    let scene = loop {
        if let CoordMsg::Scene(s) = a.next().await {
            if !s.mirror_keys.is_empty() {
                break s;
            }
        }
    };
    assert_eq!(scene.mirror_keys, vec![key.clone()]);
    assert_eq!(
        scene.admit_keys,
        vec![key.clone()],
        "no broadcast: direct streams are checked too"
    );
    let body = scene.for_renderer(fleet_core::tiling::Rect {
        x: 0.0,
        y: 0.0,
        w: 1.0,
        h: 1.0,
    });
    assert!(
        body.mirror_keys.is_empty(),
        "a renderer's body never carries them"
    );
    let text = handle.snapshot.borrow().text().clone();
    assert!(!text.contains(&key), "a snapshot carries the mirror's key");
}

/// An agent that connects as the coordinator starts is sent no scene without the keys: a tile
/// that held one would drop it until the next scene.
#[tokio::test]
async fn no_scene_goes_out_without_the_admission_keys() {
    let config = Config {
        max_tiles: 1,
        fcvm_tiles: 1,
        ..Config::default()
    };
    let key = "ab".repeat(32);
    let (handle, _actor) = start_with_keys(State::new(config, now_ms()), &key);
    let mut a = FakeAgent::connect(&handle, "gpu-a", 1);
    let scene = loop {
        if let CoordMsg::Scene(s) = a.next().await {
            break s;
        }
    };
    assert_eq!(
        (scene.admit_keys, scene.mirror_keys),
        (vec![key.clone()], vec![key])
    );
}

/// The coordinator's admission keys reach every renderer through the scene the agents post,
/// and the broadcast aggregator through its layout, and never appear in a snapshot.
#[tokio::test]
async fn admission_keys_reach_renderers_and_layouts_but_no_browser() {
    let config = Config {
        max_tiles: 1,
        fcvm_tiles: 1,
        ..Config::default()
    };
    let key = "ab".repeat(32);
    let (handle, _actor) = start_with_keys(State::new(config, now_ms()), &key);
    let mut a = FakeAgent::connect(&handle, "gpu-a", 1);
    let scene = loop {
        if let CoordMsg::Scene(s) = a.next().await {
            if !s.admit_keys.is_empty() {
                break s;
            }
        }
    };
    assert_eq!(scene.admit_keys, vec![key.clone()]);
    assert_eq!(
        scene
            .for_renderer(fleet_core::tiling::Rect {
                x: 0.0,
                y: 0.0,
                w: 1.0,
                h: 1.0
            })
            .admit_keys,
        vec![key.clone()],
        "the renderer's body carries them"
    );
    a.assign().await;
    a.report("slot-1", "running", 1);
    let mut layouts = handle.broadcast_layout.clone();
    let l = tokio::time::timeout(
        Duration::from_secs(10),
        layouts.wait_for(|l| l.as_ref().is_some_and(|l| !l.tiles.is_empty())),
    )
    .await
    .expect("a broadcast layout")
    .unwrap()
    .clone()
    .unwrap();
    assert_eq!(l.admit_keys, vec![key.clone()]);
    let text = handle.snapshot.borrow().text().clone();
    assert!(!text.is_empty());
    assert!(!text.contains(&key), "a snapshot carries an admission key");
}

/// A GPU host's hello that arrives during a wake gets its assignment at once, with every
/// GPU placed and none on standby: while the fleet is still waking, and after the EC2 half
/// alone made it awake, before any GPU host's hello (the order of issue 1437's wake). The
/// agent starts no VM before its assignment, so an assignment held here is
/// time a viewer sees black tiles.
#[tokio::test]
async fn a_hello_during_a_wake_gets_its_assignment_at_once() {
    use fleet_core::protocol::SlotReport;
    for ec2_awake in [false, true] {
        let config = Config {
            power_managed: true,
            idle_scale_down_secs: 1,
            ec2_max: 2,
            fcvm_tiles: 8,
            light_interval_ms: 0,
            ..Config::default()
        };
        let (handle, _actor) = start(State::new(config, now_ms()), None, None, None, None, None);
        // A state starts awake: sleep with no visible page, then wake on one.
        let mut v = page_viewer(&handle).await;
        v.send(json!({"type": "visibility", "visible": false}))
            .await;
        v.until(|s| s["fleet"]["power"]["state"] == "asleep").await;
        v.send(json!({"type": "visibility", "visible": true})).await;
        v.until(|s| s["fleet"]["power"]["state"] == "waking").await;
        if ec2_awake {
            for id in ["ec2-1", "ec2-2"] {
                handle
                    .send(Event::Ec2 {
                        at: 0,
                        report: SlotReport {
                            id: id.into(),
                            phase: "running".into(),
                            generation: 1,
                            vm: Some(format!("i-{id}")),
                            frame_url: Some(format!("wss://{id}.example/frames")),
                            timings: Default::default(),
                            error: None,
                            retry_in_ms: None,
                            ipv6: None,
                            ipv4: None,
                            v4_port: None,
                            place: None,
                            desktop_at: None,
                            first_chunk_at: None,
                        },
                    })
                    .await;
            }
            v.until(|s| s["fleet"]["power"]["state"] == "awake").await;
        }
        let t0 = Instant::now();
        let mut agent = FakeAgent::connect(&handle, "gpu-a", 8);
        let slots = tokio::time::timeout(Duration::from_secs(1), agent.assign())
            .await
            .unwrap_or_else(|_| {
                panic!("no assignment 1 s after the hello (EC2 awake: {ec2_awake})")
            });
        assert!(t0.elapsed() < Duration::from_secs(1));
        assert_eq!(slots.len(), 8, "EC2 awake: {ec2_awake}");
        for s in &slots {
            assert!(
                s.rect.is_some() && !s.standby && !s.warm,
                "EC2 awake: {ec2_awake}: {s:?}"
            );
        }
    }
}

/// `GET /power` says that the fleet is asleep and leaves it asleep: it is no viewer and no arrival.
/// A viewer's join then wakes the fleet, and the answer follows.
#[tokio::test]
async fn reading_the_power_state_does_not_wake_a_sleeping_fleet() {
    let c = coordinator_with(Opts {
        config: Config {
            light_interval_ms: 0,
            power_managed: true,
            idle_scale_down_secs: 600,
            sleep_without_new_viewer_secs: 1,
            ..Config::default()
        },
        verifier: turnstile_fake(),
        site_key: Some("site-key-for-tests".into()),
        ..Opts::default()
    })
    .await;
    let url = c.url.replace("ws://", "http://").replace("/live", "/power");
    let power = || async {
        let r = fcvm::tls_provider::get(&url).await.unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(r.headers()["cache-control"], "no-store");
        r.json::<Value>().await.unwrap()
    };
    let mut v = Viewer::connect(&c.url).await;
    let asleep = v.until(|s| s["fleet"]["power"]["state"] == "asleep").await;
    for _ in 0..3 {
        assert_eq!(power().await, json!({"power": "asleep"}));
    }
    let s = published(&c.handle);
    assert_eq!(s["fleet"]["power"], asleep["fleet"]["power"]);
    assert_eq!(s["viewers"]["count"], 0, "{}", s["viewers"]);
    v.send(json!({"type": "verify", "token": "good"})).await;
    let s = v.until(|s| s["fleet"]["power"]["state"] != "asleep").await;
    assert_ne!(
        power().await,
        json!({"power": "asleep"}),
        "{}",
        s["fleet"]["power"]
    );
}

/// The coordinator reports the commit its image was built from (FLEET_COMMIT, baked in at build), so a
/// smoke can say which commit it tested; a coordinator built without one says so with null.
#[tokio::test]
async fn the_coordinator_reports_the_commit_it_was_built_from() {
    for commit in [Some("a".repeat(40)), None] {
        let c = coordinator_with(Opts {
            commit: commit.clone(),
            ..Opts::default()
        })
        .await;
        let url = c
            .url
            .replace("ws://", "http://")
            .replace("/live", "/version");
        let r = fcvm::tls_provider::get(&url).await.unwrap();
        assert_eq!(r.status(), 200);
        let body: Value = r.json().await.unwrap();
        assert_eq!(body, json!({"commit": commit}));
    }
}
