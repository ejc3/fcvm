//! A coordinator that starts again over the hosts an earlier one launched, for every host
//! class: the state object and a driver in memory outlive it.
//!
//! Time is tokio's paused clock, which the coordinator's events are stamped by too.

use fcvm::fleet::coord::hosts::{
    FakeHosts, Host, HostClass, HostConfig, HostDriver, HostGroups, HostSpread, Market,
};
use fcvm::fleet::coord::spend::{self, Billed, MeterConfig, SpotPrice};
use fcvm::fleet::coord::{start_with_clock, store, Handle};
use fleet_core::{Config, State};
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
/// once its lists have shown no host for two minutes.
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

/// EC2's prices and instances for the meter: one on-demand host in us-east-1, and `blind`
/// regions that cannot be listed.
struct Meter {
    blind: &'static str,
}

#[async_trait::async_trait]
impl spend::MeterDriver for Meter {
    async fn instances(&self, region: &str) -> anyhow::Result<Vec<Billed>> {
        anyhow::ensure!(region != self.blind, "refused");
        let host = Billed {
            id: "i-left".into(),
            instance_type: "g4dn.metal".into(),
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

/// A host in a region with no template left is charged until it is gone. A retired region
/// that cannot be listed is not charged the launch cap, as a region with a template is.
#[tokio::test(start_paused = true)]
async fn a_retired_regions_host_is_metered() {
    for (blind, instances) in [("", 1), ("us-east-1", 0)] {
        let w = World::new(HostClass::Gpu);
        let c = w.coordinator(&["us-east-2"], |_| ());
        let mut cfg = MeterConfig {
            driver: Arc::new(Meter { blind }),
            regions: vec!["us-east-2".into()],
            retired: Vec::new(),
            on_demand: spend::on_demand_rates(&[]).unwrap(),
            every: Duration::from_secs(30),
            spot_ttl: Duration::from_secs(1800),
            stale_after: Duration::from_secs(300),
            cap_usd_per_hour: 1000.0,
            lambda_usd_per_instance_hour: None,
        };
        cfg.retire(["us-east-1", "us-east-2"].map(String::from).into_iter());
        assert_eq!(cfg.retired, ["us-east-1"], "us-east-2 is metered already");
        tokio::spawn(spend::run(cfg, c.handle.clone()));
        sleep(Duration::from_secs(900)).await;
        let spend = w.state().unwrap().fleet.spend;
        assert_eq!(spend.instances, instances, "{spend:?}");
        assert_eq!(spend.usd_per_hour > 0.0, instances == 1, "{spend:?}");
        assert!(spend.usd_per_hour < 1000.0, "{spend:?}");
        c.crash().await;
    }
}
