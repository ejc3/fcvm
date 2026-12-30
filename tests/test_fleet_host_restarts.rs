//! A coordinator that starts again over the hosts an earlier one launched, for every host
//! class: the state object and a driver in memory outlive it.
//!
//! Time is tokio's paused clock, which the coordinator's events are stamped by too.

use fcvm::fleet::coord::hosts::{
    FakeHosts, Host, HostClass, HostConfig, HostDriver, HostGroups, HostSpread, Market,
    RetiredHosts,
};
use fcvm::fleet::coord::spend::{self, Billed, MeterConfig, SpotPrice};
use fcvm::fleet::coord::{start_with_clock, store, Handle};
use fleet_core::state::HostLaunch;
use fleet_core::{Config, State};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::{sleep, Instant};

/// 2026-12-22 00:00 UTC.
const EPOCH_MS: u64 = 1_797_897_600_000;

/// One fleet's hosts of a class and its state object.
struct World {
    class: HostClass,
    began: Instant,
    ec2: Arc<FakeHosts>,
    stored: Arc<Mutex<Option<Vec<u8>>>>,
}

struct Coordinator {
    handle: Handle,
    actor: tokio::task::JoinHandle<()>,
    /// The regions it only empties.
    retired: Vec<String>,
}

impl World {
    fn new(class: HostClass) -> Self {
        World {
            class,
            began: Instant::now(),
            ec2: Default::default(),
            stored: Default::default(),
        }
    }

    fn now_ms(&self) -> u64 {
        EPOCH_MS + self.began.elapsed().as_millis() as u64
    }

    /// The state in the object.
    fn state(&self) -> Option<State> {
        let stored = self.stored.lock().unwrap();
        stored
            .as_deref()
            .map(|b| serde_json::from_slice(b).unwrap())
    }

    /// A coordinator with templates for the class in `regions` (none: no group of it), which
    /// resumes the stored state if there is one. `edit` changes that state first.
    fn coordinator(&self, regions: &[&str], edit: impl Fn(&mut State)) -> Coordinator {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<store::StoreCmd>();
        tokio::spawn(store_writes(self.stored.clone(), rx));
        self.coordinator_on(regions, edit, tx)
    }

    /// [`World::coordinator`] writing its state to `tx`.
    fn coordinator_on(
        &self,
        regions: &[&str],
        edit: impl Fn(&mut State),
        tx: store::StoreTx,
    ) -> Coordinator {
        let config = Config {
            power_managed: true,
            sleep_without_new_viewer_secs: 0,
            ..Config::default()
        };
        let mut state = match self.state() {
            Some(s) => s.resumed(config, self.now_ms()),
            None => State::new(config, self.now_ms()),
        };
        edit(&mut state);
        let launched = if regions.is_empty() {
            Vec::new()
        } else {
            vec![HostConfig {
                class: self.class,
                driver: self.ec2.clone(),
                regions: regions.iter().map(|r| r.to_string()).collect(),
                awake_hosts: 1,
                spread: HostSpread::None,
                on_demand_max: 1,
                poll: Duration::from_secs(2),
                liveness: Duration::from_secs(10),
                capacity_retry: Duration::from_secs(60),
                lost_launch_ttl: Duration::from_secs(300),
                agent_deadline: None,
                console_probe: None,
                hello_failures: Default::default(),
            }]
        };
        let driver = |class| {
            assert_eq!(class, self.class);
            Ok(self.ec2.clone() as Arc<dyn HostDriver>)
        };
        let groups = HostGroups::with_retired(launched, &state.fleet.host_regions, driver).unwrap();
        let retired = groups.retired.iter().map(|r| r.region.clone()).collect();
        let began = self.began;
        let clock = move || EPOCH_MS + began.elapsed().as_millis() as u64;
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
        Coordinator {
            handle,
            actor,
            retired,
        }
    }

    /// A running host of the class in `region`, as an earlier coordinator left it.
    fn left_running(&self, region: &str, id: &str) {
        let host = Host {
            id: id.into(),
            state: "running".into(),
            market: Market::Spot,
            sources: Vec::new(),
            zone: None,
        };
        let mut hosts = self.ec2.hosts.lock().unwrap();
        hosts.entry(region.into()).or_default().push(host);
    }

    fn present(&self, region: &str) -> usize {
        self.ec2.present(region).len()
    }

    /// The regions the stored state holds for the class.
    fn known(&self) -> Vec<String> {
        let regions = self
            .state()
            .and_then(|s| s.fleet.host_regions.get(self.class.purpose()).cloned());
        regions.into_iter().flatten().collect()
    }
}

impl Coordinator {
    /// The process is gone, with whatever it had not stored.
    async fn crash(self) {
        self.actor.abort();
        let _ = self.actor.await;
        drop(self.handle);
        // Its launcher ends at the next change of the channels the actor held.
        sleep(Duration::from_millis(1)).await;
    }
}

/// Stores what each command of `rx` carries and answers it.
async fn store_writes(
    stored: Arc<Mutex<Option<Vec<u8>>>>,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<store::StoreCmd>,
) {
    while let Some(cmd) = rx.recv().await {
        if let Some(bytes) = cmd.bytes {
            *stored.lock().unwrap() = Some(bytes.to_vec());
        }
        if let Some(ack) = cmd.ack {
            let _ = ack.send(true);
        }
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

/// A deploy that takes away a class's templates, or one region of them, while a host runs
/// there: the next coordinator terminates that host, launches none, and forgets the region
/// once its lists have shown no host for 190 s.
#[tokio::test(start_paused = true)]
async fn hosts_of_a_class_or_region_with_no_template_left_are_terminated() {
    for class in HostClass::ALL {
        for (before, after) in [
            (vec!["us-east-1"], vec![]),
            (vec!["us-east-2", "us-east-1"], vec!["us-east-2"]),
        ] {
            let case = format!("{class:?} {before:?} to {after:?}");
            let w = World::new(class);
            let c = w.coordinator(&before, |_| ());
            assert!(c.retired.is_empty(), "{case}");
            until("the regions stored", || w.known().len() == before.len()).await;
            c.crash().await;
            w.left_running("us-east-1", "i-left");
            // A failed listing and a failed terminate are tried again.
            *w.ec2.fail_lists.lock().unwrap() = [("us-east-1".to_string(), 1)].into();
            *w.ec2.fail_terminate.lock().unwrap() = 1;
            let calls = w.ec2.calls().len();
            let c = w.coordinator(&after, |_| ());
            assert_eq!(c.retired, ["us-east-1"], "{case}");
            until(&format!("{case}: the host terminated"), || {
                w.present("us-east-1") == 0
            })
            .await;
            assert_eq!(w.known().len(), before.len(), "{case}: not empty for long");
            until(&format!("{case}: the region forgotten"), || {
                w.known() == after
            })
            .await;
            let launched = w.ec2.calls()[calls..]
                .iter()
                .any(|c| c.starts_with("launch us-east-1"));
            assert!(!launched, "{case}: {:?}", w.ec2.calls());
            c.crash().await;
            // A later start has nothing to empty.
            let c = w.coordinator(&after, |_| ());
            assert!(c.retired.is_empty(), "{case}");
            c.crash().await;
        }
    }
}

/// A coordinator gone right after EC2 launched a host, before a list named it: the next one
/// counts the host from the stored state and launches no second one, and the host stays once
/// the lists name it. A host that no list ever names is counted for a minute, not for ever.
#[tokio::test(start_paused = true)]
async fn a_host_launched_just_before_a_restart_is_not_launched_again() {
    for class in HostClass::ALL {
        for appears in [true, false] {
            let case = format!("{class:?}, the lists name it: {appears}");
            let w = World::new(class);
            // The wake or, for the Starts host, its demand is on, whoever watches.
            let wanted = |s: &mut State| s.fleet.starts_demand.wanted = true;
            // The lists leave a new host out this many times, then name it.
            *w.ec2.hide_new.lock().unwrap() = Some((0, if appears { 6 } else { u32::MAX }));
            *w.ec2.launch_state.lock().unwrap() = Some("running".into());
            let launches = || {
                let calls = w.ec2.calls();
                calls.iter().filter(|c| c.starts_with("launch ")).count()
            };
            let c = w.coordinator(&["us-east-1"], wanted);
            until(&format!("{case}: the launch stored"), || {
                w.state().is_some_and(|s| !s.fleet.host_launches.is_empty())
            })
            .await;
            assert_eq!(launches(), 1, "{case}");
            c.crash().await;
            let c = w.coordinator(&["us-east-1"], wanted);
            sleep(Duration::from_secs(50)).await;
            assert_eq!(launches(), 1, "{case}: {:?}", w.ec2.calls());
            sleep(Duration::from_secs(60)).await;
            assert_eq!(launches(), if appears { 1 } else { 2 }, "{case}");
            assert_eq!(
                w.state().unwrap().fleet.host_launches.len(),
                usize::from(!appears)
            );
            c.crash().await;
        }
    }
}

/// The coordinator a deploy replaces can launch in a retired region until it is killed, up to
/// 130 s after the next one starts, and the lists can leave that host out for a minute more:
/// it is still terminated.
#[tokio::test(start_paused = true)]
async fn a_host_the_replaced_coordinator_launches_late_is_terminated() {
    for class in HostClass::ALL {
        let w = World::new(class);
        let c = w.coordinator(&["us-east-1"], |_| ());
        until("the region stored", || w.known().len() == 1).await;
        c.crash().await;
        let c = w.coordinator(&[], |_| ());
        // Launched at 130 s, first listed at 185 s.
        sleep(Duration::from_secs(185)).await;
        w.left_running("us-east-1", "i-late");
        sleep(Duration::from_secs(60)).await;
        assert_eq!(w.present("us-east-1"), 0, "{class:?}: {:?}", w.ec2.calls());
        until("the region forgotten", || w.known().is_empty()).await;
        c.crash().await;
    }
}

/// A launch recorded in a region the group no longer has is the retirement's: a sleeping
/// group does not keep polling its other region for it.
#[tokio::test(start_paused = true)]
async fn a_launch_in_a_dropped_region_does_not_keep_a_sleeping_group_polling() {
    for class in HostClass::ALL {
        let w = World::new(class);
        let c = w.coordinator(&["us-east-2"], |s| {
            s.fleet.power.state = "asleep".into();
            let launch = HostLaunch {
                class: class.purpose().into(),
                region: "us-east-1".into(),
                on_demand: false,
                zone: None,
                at: EPOCH_MS,
            };
            s.fleet.host_launches.insert("i-old".into(), launch);
        });
        sleep(Duration::from_secs(900)).await;
        let calls = w.ec2.calls();
        let lists = calls.iter().filter(|c| *c == "list us-east-2").count();
        assert!(
            (1..=10).contains(&lists),
            "{class:?}: {lists} lists in 900 s"
        );
        c.crash().await;
    }
}

/// EC2's prices and instances for the meter: one on-demand host of `instance_type` in
/// us-east-1, and the `blind` region, which cannot be listed.
struct Meter {
    blind: &'static str,
    instance_type: &'static str,
    lists: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl spend::MeterDriver for Meter {
    async fn instances(&self, region: &str) -> anyhow::Result<Vec<Billed>> {
        self.lists.lock().unwrap().push(region.into());
        anyhow::ensure!(region != self.blind, "refused");
        let host = Billed {
            id: "i-left".into(),
            instance_type: self.instance_type.into(),
            spot: false,
            zone: "us-east-1a".into(),
            tile: false,
        };
        Ok(if region == "us-east-1" {
            vec![host]
        } else {
            Vec::new()
        })
    }

    async fn spot_prices(&self, _: &str, _: &[String]) -> anyhow::Result<Vec<SpotPrice>> {
        Ok(Vec::new())
    }
}

/// A coordinator of `class` in us-east-2, and a running meter of that region and of retired
/// ones, us-east-1 among them.
fn metered(
    w: &World,
    instance_type: &'static str,
    blind: &'static str,
) -> (Coordinator, Arc<Meter>, Vec<RetiredHosts>) {
    let c = w.coordinator(&["us-east-2"], |_| ());
    let meter = Arc::new(Meter {
        blind,
        instance_type,
        lists: Default::default(),
    });
    let mut cfg = MeterConfig {
        driver: meter.clone(),
        regions: vec!["us-east-2".into()],
        retired: Vec::new(),
        on_demand: spend::on_demand_rates(&[]).unwrap(),
        every: Duration::from_secs(30),
        spot_ttl: Duration::from_secs(1800),
        stale_after: Duration::from_secs(300),
        cap_usd_per_hour: 1000.0,
        lambda_usd_per_instance_hour: None,
    };
    let retired = ["us-east-1", "us-east-2"].map(|region| RetiredHosts {
        class: w.class,
        region: region.into(),
        driver: w.ec2.clone(),
        emptied: Default::default(),
    });
    cfg.retire(&retired);
    tokio::spawn(spend::run(cfg, c.handle.clone()));
    (c, meter, retired.into())
}

/// A host in a region with no template left is charged at its type's rate, the Starts host's
/// too. A retired region that cannot be listed is not charged the launch cap, as a region
/// with a template is.
#[tokio::test(start_paused = true)]
async fn a_retired_regions_host_is_metered() {
    for (class, instance_type, blind, rate) in [
        (HostClass::Gpu, "g4dn.metal", "", 7.824),
        (HostClass::Starts, "c9gd.metal-48xl", "", 10.2528),
        (HostClass::Gpu, "g4dn.metal", "us-east-1", 0.0),
    ] {
        let w = World::new(class);
        let (c, _meter, _retired) = metered(&w, instance_type, blind);
        sleep(Duration::from_secs(900)).await;
        let spend = w.state().unwrap().fleet.spend;
        assert_eq!(spend.usd_per_hour, rate, "{class:?}: {spend:?}");
        assert_eq!(spend.instances, u32::from(rate > 0.0), "{spend:?}");
        c.crash().await;
    }
}

/// Once a retired region is emptied the meter neither lists nor charges it. A region that a
/// group still uses stays metered.
#[tokio::test(start_paused = true)]
async fn an_emptied_region_leaves_the_meter() {
    let w = World::new(HostClass::Gpu);
    let (c, meter, retired) = metered(&w, "g4dn.metal", "");
    sleep(Duration::from_secs(60)).await;
    for r in &retired {
        r.emptied.store(true, Ordering::Relaxed);
    }
    sleep(Duration::from_secs(60)).await;
    meter.lists.lock().unwrap().clear();
    sleep(Duration::from_secs(60)).await;
    let lists = meter.lists.lock().unwrap().clone();
    assert_eq!(lists, ["us-east-2"; 2]);
    assert_eq!(w.state().unwrap().fleet.spend.usd_per_hour, 0.0);
    c.crash().await;
}

/// No host is listed, launched or terminated before the coordinator's first write is stored:
/// until then another coordinator may own the state object, and these hosts (#3170).
#[tokio::test(start_paused = true)]
async fn hosts_are_not_touched_before_the_first_state_write_is_stored() {
    // No host, so one is to be launched; two, so one is to be terminated.
    for (left, wanted) in [
        (&[][..], "launch us-east-1 "),
        (&["i-a", "i-b"][..], "terminate us-east-1 "),
    ] {
        let w = World::new(HostClass::Gpu);
        for id in left {
            w.left_running("us-east-1", id);
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<store::StoreCmd>();
        let c = w.coordinator_on(&["us-east-1"], |_| (), tx);
        // The first write stays unanswered while the coordinator sends ten more commands,
        // one for each of its store ticks.
        let held = async {
            let first = rx.recv().await.expect("the coordinator runs");
            for _ in 0..10 {
                rx.recv().await.expect("the coordinator runs");
            }
            first
        };
        let first = tokio::time::timeout(Duration::from_secs(120), held)
            .await
            .expect("the coordinator's store commands");
        assert_eq!(w.ec2.calls(), Vec::<String>::new(), "{wanted}");
        // It is stored, and so is every later one.
        first.ack.expect("answered").send(true).unwrap();
        tokio::spawn(store_writes(w.stored.clone(), rx));
        until(wanted, || {
            w.ec2.calls().iter().any(|call| call.starts_with(wanted))
        })
        .await;
        c.crash().await;
    }
}
