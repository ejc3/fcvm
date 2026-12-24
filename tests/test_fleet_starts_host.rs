//! The Starts host's launches over a driver in memory: the demand (`StartsDemand`) through the
//! coordinator's own launcher, with the group `fcvm fleet coord` builds from its flags.
//!
//! Time is tokio's paused clock, which the coordinator's events are stamped by too: it moves
//! only when every task waits, so a minute here costs nothing and no wait races the work.

use fcvm::fleet::coord::hosts::{FakeHosts, HostClass, HostConfig, Market};
use fcvm::fleet::coord::{agents, host_groups, start_with_clock, store, Handle};
use fleet_core::{Config, Event, State};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::time::{sleep, Instant};

const REGION: &str = "us-east-1";
/// 2026-12-22 00:00 UTC.
const EPOCH_MS: u64 = 1_797_897_600_000;

fn config() -> Config {
    Config {
        power_managed: true,
        sleep_without_new_viewer_secs: 0,
        daily_spend_usd: Some(750.0),
        ..Config::default()
    }
}

/// One fleet's EC2 and its state object: they outlive a coordinator.
struct World {
    began: Instant,
    gpu: Arc<FakeHosts>,
    starts: Arc<FakeHosts>,
    stored: Arc<Mutex<Option<Vec<u8>>>>,
}

struct Coordinator {
    handle: Handle,
    actor: tokio::task::JoinHandle<()>,
}

impl World {
    fn new() -> Self {
        let fake = |first| {
            let f = FakeHosts::numbered_from(first);
            *f.launch_state.lock().unwrap() = Some("running".into());
            Arc::new(f)
        };
        World {
            began: Instant::now(),
            gpu: fake(0),
            starts: fake(0xa << 60),
            stored: Default::default(),
        }
    }

    fn now_ms(&self) -> u64 {
        EPOCH_MS + self.began.elapsed().as_millis() as u64
    }

    /// The groups the coordinator's flags make, over the drivers in memory.
    fn groups(&self) -> Vec<HostConfig> {
        use clap::Parser;
        use fcvm::cli::{Cli, Commands, FleetCommand};
        let argv = "fcvm fleet coord --listen 127.0.0.1:0 \
                    --host-template us-east-1:gpu --host-subnet us-east-1:subnet-1 \
                    --starts-template us-east-1:starts --starts-subnet us-east-1:subnet-1";
        let Commands::Fleet(fleet) = Cli::try_parse_from(argv.split_whitespace()).unwrap().cmd
        else {
            panic!("not a fleet command");
        };
        let FleetCommand::Coord(args) = fleet.cmd else {
            panic!("not the coordinator's");
        };
        let groups = host_groups(&args).unwrap();
        assert_eq!(groups.len(), 2);
        groups
            .into_iter()
            .map(|g| HostConfig {
                driver: match g.class {
                    HostClass::Starts => self.starts.clone(),
                    _ => self.gpu.clone(),
                },
                ..g
            })
            .collect()
    }

    /// A coordinator that resumes from the stored state, if there is one.
    fn coordinator(&self) -> Coordinator {
        let state = match self.stored.lock().unwrap().as_deref() {
            Some(bytes) => serde_json::from_slice::<State>(bytes)
                .unwrap()
                .resumed(config(), self.now_ms()),
            None => State::new(config(), self.now_ms()),
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<store::StoreCmd>();
        let stored = self.stored.clone();
        tokio::spawn(async move {
            while let Some(cmd) = rx.recv().await {
                if let Some(bytes) = cmd.bytes {
                    *stored.lock().unwrap() = Some(bytes.to_vec());
                }
                if let Some(ack) = cmd.ack {
                    let _ = ack.send(true);
                }
            }
        });
        let began = self.began;
        let clock = move || EPOCH_MS + began.elapsed().as_millis() as u64;
        let groups = self.groups();
        let (handle, actor) = start_with_clock(
            state,
            Some(tx),
            None,
            None,
            None,
            groups,
            None,
            Default::default(),
            Box::new(clock),
        );
        Coordinator { handle, actor }
    }

    fn starts_launches(&self) -> Vec<String> {
        let calls = self.starts.calls();
        calls
            .into_iter()
            .filter(|c| c.starts_with("launch"))
            .collect()
    }

    fn starts_ids(&self) -> Vec<String> {
        let hosts = self.starts.present(REGION);
        hosts.into_iter().map(|h| h.id).collect()
    }
}

impl Coordinator {
    /// `viewer` joins, or its page says what it shows and whether it is visible.
    async fn page(&self, viewer: &str, visible: bool, starts: bool) {
        self.handle
            .send(Event::ViewerJoined {
                at: 0,
                viewer: viewer.into(),
                client: Some("198.51.100.7".into()),
                returning: false,
            })
            .await;
        self.handle
            .send(Event::Visibility {
                at: 0,
                viewer: viewer.into(),
                visible,
                starts,
            })
            .await;
    }

    async fn leaves(&self, viewer: &str) {
        self.handle
            .send(Event::ViewerLeft {
                at: 0,
                viewer: viewer.into(),
            })
            .await;
    }

    fn view(&self) -> Value {
        let text = self.handle.snapshot.borrow().text().clone();
        serde_json::from_str::<Value>(&text).unwrap()["state"].take()
    }

    /// The agent of the Starts host `id`, serving the board, for as long as the returned
    /// stream is held.
    async fn starts_agent(&self, id: &str) -> tokio::io::DuplexStream {
        let (mut ours, theirs) = tokio::io::duplex(1 << 16);
        let handle = self.handle.clone();
        tokio::spawn(async move {
            let (input, output) = tokio::io::split(theirs);
            let _ = agents::serve_connection(input, output, &handle).await;
        });
        let hello = json!({"type": "hello", "host": id, "arch": "aarch64", "gpus": [],
                           "capacity": 0, "starts_only": true});
        let starts = json!({"type": "starts", "stream_url": "ws://192.0.2.20/starts/v1"});
        ours.write_all(format!("{hello}\n{starts}\n").as_bytes())
            .await
            .unwrap();
        until("the board of the Starts host", || {
            self.view()["starts"]["host"] == id
        })
        .await;
        ours
    }

    /// Ends the coordinator as SIGKILL does: no last write and no sleep pass.
    async fn kill(self) {
        self.actor.abort();
        let _ = self.actor.await;
    }
}

/// Waits for `done`, an hour of the paused clock at most.
async fn until(what: &str, done: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(3600);
    while !done() {
        assert!(Instant::now() < end, "never: {what}");
        sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_starts_viewer_has_one_spot_host_until_120_s_after_it_leaves() {
    let w = World::new();
    let c = w.coordinator();
    c.page("wall", true, false).await;
    until("the wall's GPU host", || w.gpu.present(REGION).len() == 1).await;
    // A page in another mode, and a Starts page that is hidden: nothing.
    c.page("hidden", false, true).await;
    sleep(Duration::from_secs(400)).await;
    assert_eq!(w.starts_launches(), Vec::<String>::new());

    c.page("v1", true, true).await;
    until("the Starts host", || w.starts_ids().len() == 1).await;
    let id = w.starts_ids().remove(0);
    let _agent = c.starts_agent(&id).await;
    let view = c.view();
    assert_eq!(view["starts"]["hosts"][0]["kind"], "starts", "{view}");
    // It is none of the wall's hosts, and the wake's record does not name it.
    assert!(
        !view["fleet"]["hosts"].to_string().contains(&id)
            && !view["fleet"]["power"].to_string().contains(&id),
        "{}",
        view["fleet"]
    );
    // Watched for an hour: the same one host.
    sleep(Duration::from_secs(3600)).await;
    assert_eq!(w.starts_launches(), [format!("launch {REGION} spot 1")]);
    assert_eq!(w.starts_ids(), [id]);

    c.leaves("v1").await;
    let left = Instant::now();
    until("the Starts host's end", || w.starts_ids().is_empty()).await;
    let kept = left.elapsed();
    assert!(
        kept >= Duration::from_secs(120) && kept < Duration::from_secs(125),
        "kept for {kept:?}"
    );
    // The wall is still watched, and nothing launches a Starts host again.
    sleep(Duration::from_secs(900)).await;
    assert_eq!(w.gpu.present(REGION).len(), 1);
    assert_eq!(w.starts_launches().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_refused_starts_launch_waits_for_spot_and_never_goes_on_demand() {
    let w = World::new();
    let spot = (REGION.to_string(), Market::Spot);
    w.starts.capacity.lock().unwrap().insert(spot.clone(), 0);
    let c = w.coordinator();
    c.page("v1", true, true).await;
    let ask = format!("launch {REGION} spot 1");
    until("the first refusal", || !w.starts_launches().is_empty()).await;
    sleep(Duration::from_secs(150)).await;
    // At 0, 60 and 120 s.
    assert_eq!(w.starts_launches(), vec![ask.clone(); 3]);
    // The GPU hosts are launched whatever the Starts host's market says.
    assert_eq!(w.gpu.present(REGION).len(), 1);
    w.starts.capacity.lock().unwrap().remove(&spot);
    until("spot again", || w.starts_ids().len() == 1).await;
    assert_eq!(w.starts.present(REGION)[0].market, Market::Spot);
    assert!(w.starts_launches().iter().all(|l| *l == ask));
}

impl World {
    /// EC2 has no Starts host to give, and says `refusal`.
    fn refuse(&self, refusal: &str) {
        let spot = (REGION.to_string(), Market::Spot);
        self.starts.capacity.lock().unwrap().insert(spot, 0);
        let mut said = self.starts.refusal.lock().unwrap();
        said.insert(Market::Spot, refusal.into());
    }

    /// The next `n` lists of the Starts hosts fail.
    fn fail_lists(&self, n: u32) {
        let mut lists = self.starts.fail_lists.lock().unwrap();
        lists.insert(REGION.into(), n);
    }

    fn allow(&self) {
        self.starts.capacity.lock().unwrap().clear();
        self.starts.refusal.lock().unwrap().clear();
    }
}

const NO_CAPACITY: &str = "InsufficientInstanceCapacity: no Spot capacity in the zones asked";

/// The prod smoke takes the GPU hosts' board for the Starts host's only on the coordinator's word
/// that EC2 is short of the host (`fleet.starts_shortage`). It is there through the minute
/// between two asks, and gone once a host is launched or none is wanted.
#[tokio::test(start_paused = true)]
async fn a_refusal_for_capacity_or_price_is_in_the_state_until_a_host_is_launched_or_unwanted() {
    for (refusal, code) in [
        (NO_CAPACITY, "InsufficientInstanceCapacity"),
        (
            "SpotMaxPriceTooLow: your price is below the Spot price",
            "SpotMaxPriceTooLow",
        ),
        ("UnfulfillableCapacity: x", "UnfulfillableCapacity"),
    ] {
        let w = World::new();
        w.refuse(refusal);
        let c = w.coordinator();
        c.page("v1", true, true).await;
        let short = || c.view()["fleet"]["starts_shortage"].take();
        until("the shortage", || !short().is_null()).await;
        assert_eq!(short()["codes"], json!([code]));
        for _ in 0..90 {
            sleep(Duration::from_secs(1)).await;
            assert_eq!(short()["codes"], json!([code]), "between two asks");
        }
        // No degraded component: a shortage is no fault of the fleet's.
        assert_eq!(c.view()["failures"], json!([]));
        w.allow();
        until("spot again", || w.starts_ids().len() == 1).await;
        until("the shortage's end", || short().is_null()).await;
    }
    let w = World::new();
    w.refuse(NO_CAPACITY);
    let c = w.coordinator();
    c.page("wall", true, false).await;
    c.page("v1", true, true).await;
    let short = || c.view()["fleet"]["starts_shortage"].take();
    until("the shortage", || !short().is_null()).await;
    c.leaves("v1").await;
    sleep(Duration::from_secs(125)).await;
    assert_eq!(short(), Value::Null, "nobody wants a host");
}

/// Nothing else a launch can answer reads as a shortage: the account's quota, a type its zones do
/// not offer, no permission, or a shortage beside one of those.
#[tokio::test(start_paused = true)]
async fn a_refusal_for_anything_else_is_not_a_shortage() {
    for refusal in [
        "MaxSpotInstanceCountExceeded: Max spot instance count exceeded",
        "VcpuLimitExceeded: more vCPU capacity than your limit allows",
        "Unsupported: the type is not supported in the zone",
        "no code at all",
    ] {
        let w = World::new();
        w.refuse(refusal);
        let c = w.coordinator();
        c.page("v1", true, true).await;
        until("two asks", || w.starts_launches().len() > 1).await;
        assert_eq!(
            c.view()["fleet"]["starts_shortage"],
            Value::Null,
            "{refusal}"
        );
    }
    let w = World::new();
    w.refuse(NO_CAPACITY);
    let c = w.coordinator();
    c.page("v1", true, true).await;
    let short = || c.view()["fleet"]["starts_shortage"].take();
    until("the shortage", || !short().is_null()).await;
    // Between two asks the hosts cannot be listed: the failure is said, not the shortage.
    let failures = || c.view()["failures"] != json!([]);
    w.fail_lists(3);
    until("the listing's failure", failures).await;
    assert_eq!(short(), Value::Null);
    until("the shortage again", || !short().is_null() && !failures()).await;
    // The next ask fails for another reason: the shortage is not what is known any more.
    let denied = "UnauthorizedOperation: not authorized to perform this operation";
    *w.starts.fail_launch.lock().unwrap() = Some(denied.into());
    until("the failure", failures).await;
    assert_eq!(short(), Value::Null);
}

/// A host that came and never said hello is a fault, which a refusal of its replacement must not
/// hide: the shortage is not said again until the demand starts anew.
#[tokio::test(start_paused = true)]
async fn a_refusal_after_a_silent_host_is_not_a_shortage() {
    let w = World::new();
    let c = w.coordinator();
    c.page("v1", true, true).await;
    until("the Starts host", || w.starts_ids().len() == 1).await;
    w.refuse(NO_CAPACITY);
    until("the end of the silent host", || w.starts_ids().is_empty()).await;
    until("a refusal", || w.starts_launches().len() > 1).await;
    for _ in 0..200 {
        sleep(Duration::from_secs(1)).await;
        assert_eq!(c.view()["fleet"]["starts_shortage"], Value::Null);
    }
    // A host that EC2 takes back is a shortage when EC2 has no other.
    let w = World::new();
    let c = w.coordinator();
    c.page("v1", true, true).await;
    until("the Starts host", || w.starts_ids().len() == 1).await;
    let id = w.starts_ids().remove(0);
    let agent = c.starts_agent(&id).await;
    w.refuse(NO_CAPACITY);
    w.starts.set_state(REGION, "running", "terminated");
    drop(agent);
    let short = || c.view()["fleet"]["starts_shortage"].take();
    until("the shortage", || !short().is_null()).await;
}

/// The spend ceiling puts the fleet to sleep, and the Starts host goes with it at once,
/// watched or not.
#[tokio::test(start_paused = true)]
async fn the_spend_ceiling_ends_the_starts_host_at_once() {
    let w = World::new();
    let c = w.coordinator();
    c.page("v1", true, true).await;
    until("the Starts host", || w.starts_ids().len() == 1).await;
    let at = Instant::now();
    c.handle
        .send(Event::Burn {
            at: 0,
            usd_per_hour: 1e6,
            instances: 2,
            by_backing: Default::default(),
        })
        .await;
    until("the Starts host's end", || w.starts_ids().is_empty()).await;
    assert!(
        at.elapsed() < Duration::from_secs(5),
        "after {:?}",
        at.elapsed()
    );
    sleep(Duration::from_secs(600)).await;
    assert_eq!(w.starts_launches().len(), 1);
}

/// A deploy, or a crash, in a session: the next coordinator finds the demand in the stored
/// state and keeps the host for the page that comes back, and for 120 s if none does.
#[tokio::test(start_paused = true)]
async fn a_restarted_coordinator_keeps_the_host_a_viewer_watches() {
    for returns in [true, false] {
        let w = World::new();
        let c = w.coordinator();
        c.page("v1", true, true).await;
        until("the Starts host", || w.starts_ids().len() == 1).await;
        let ids = w.starts_ids();
        let agent = c.starts_agent(&ids[0]).await;
        until("the stored demand", || {
            let stored = w.stored.lock().unwrap();
            let state: Option<Value> = stored
                .as_deref()
                .map(|b| serde_json::from_slice(b).unwrap());
            state.is_some_and(|s| s["fleet"]["starts_demand"]["wanted"] == true)
        })
        .await;
        c.kill().await;
        drop(agent);
        // Down for longer than the linger.
        sleep(Duration::from_secs(300)).await;

        let c = w.coordinator();
        let restarted = Instant::now();
        if returns {
            sleep(Duration::from_secs(100)).await;
            assert_eq!(w.starts_ids(), ids);
            c.page("v1", true, true).await;
            let _agent = c.starts_agent(&ids[0]).await;
            sleep(Duration::from_secs(3600)).await;
            assert_eq!(w.starts_ids(), ids, "the host is kept");
        } else {
            until("the unwatched host's end", || w.starts_ids().is_empty()).await;
            let kept = restarted.elapsed();
            assert!(
                kept >= Duration::from_secs(120) && kept < Duration::from_secs(125),
                "kept for {kept:?}"
            );
        }
        assert_eq!(w.starts_launches().len(), 1, "{:?}", w.starts.calls());
    }
}
