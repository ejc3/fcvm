//! The machine reports on their way from the hosts' agents to `/live` pages (fleet/PROTOCOL.md,
//! "Machine reports"): the latest report of each connected host, in memory only. It is a
//! rebuildable cache, no part of the fleet's state: it moves no version and is never stored,
//! and each agent's next report fills it again after a restart.
//!
//! A page is sent the whole set as one `machines` message, at most every
//! [`REPORT_EVERY_MS`], plus once at once when a host appears or goes, or the modes on a host
//! change, so a page that opens on a quiet fleet is not left without a name for its machine.

use fleet_core::machine::{Board, MachineHost, MachineReport, Placed, REPORT_EVERY_MS};
use fleet_core::protocol::ServerMsg;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::watch;

/// The message a page is sent; none before any host has reported.
pub type Latest = Option<Arc<str>>;

#[derive(Default)]
struct State {
    board: Board,
    placed: BTreeMap<String, Placed>,
    /// The hosts of the last message.
    sent: Vec<MachineHost>,
}

struct Inner {
    state: Mutex<State>,
    tx: watch::Sender<Latest>,
}

#[derive(Clone)]
pub struct Machines(Arc<Inner>);

impl Default for Machines {
    fn default() -> Self {
        Machines(Arc::new(Inner {
            state: Mutex::default(),
            tx: watch::channel(None).0,
        }))
    }
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// What a message names apart from its readings and VM counts: which hosts, and which modes
/// on each.
fn shape(hosts: &[MachineHost]) -> Vec<(&str, Vec<&str>)> {
    hosts
        .iter()
        .map(|h| {
            (
                h.key.as_str(),
                h.modes.iter().map(|m| m.mode.as_str()).collect(),
            )
        })
        .collect()
}

impl Machines {
    /// Send the pages the set as it is at `now`: when `due` (the interval's tick) if anything
    /// in it changed, and otherwise only if the hosts or their modes did.
    fn offer(&self, s: &mut State, now: u64, due: bool) {
        let hosts = s.board.hosts(&s.placed, now);
        if hosts == s.sent || (!due && shape(&hosts) == shape(&s.sent)) {
            return;
        }
        s.sent = hosts.clone();
        let text: Arc<str> = serde_json::to_string(&ServerMsg::Machines { at: now, hosts })
            .expect("server messages serialize")
            .into();
        self.0.tx.send_replace(Some(text));
    }

    fn change(&self, now: u64, due: bool, f: impl FnOnce(&mut State)) {
        let mut s = self.0.state.lock().unwrap();
        f(&mut s);
        self.offer(&mut s, now, due);
    }

    /// The coordinator accepted connection `conn`'s hello for `host`.
    pub fn claim(&self, host: &str, conn: u64) {
        let now = unix_ms();
        self.change(now, false, |s| s.board.claim(host, conn, now));
    }

    pub fn publish(&self, host: &str, conn: u64, report: MachineReport) {
        let now = unix_ms();
        self.change(now, false, |s| {
            s.board.publish(host, conn, &report, now);
        });
    }

    pub fn forget(&self, host: &str, conn: u64) {
        self.change(unix_ms(), false, |s| s.board.forget(host, conn));
    }

    /// Which modes are on which host, from the fleet's state.
    pub fn place(&self, placed: BTreeMap<String, Placed>) {
        self.change(unix_ms(), false, |s| s.placed = placed);
    }

    /// The interval's tick, at coordinator time `now`.
    pub fn tick(&self, now: u64) {
        self.change(now, true, |_| {});
    }

    /// Tick every [`REPORT_EVERY_MS`] until every handle is gone.
    pub fn spawn_ticker(&self) {
        let weak: Weak<Inner> = Arc::downgrade(&self.0);
        tokio::spawn(async move {
            let mut every = tokio::time::interval(Duration::from_millis(REPORT_EVERY_MS));
            every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                every.tick().await;
                let Some(inner) = weak.upgrade() else { return };
                Machines(inner).tick(unix_ms());
            }
        });
    }

    pub fn subscribe(&self) -> watch::Receiver<Latest> {
        self.0.tx.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleet_core::machine::{ModeVms, EXPIRE_MS};
    use serde_json::Value;

    fn report(cpu_pct: f64) -> MachineReport {
        MachineReport {
            cpus: Some(4),
            cpu_pct: Some(cpu_pct),
            ..MachineReport::default()
        }
    }

    fn sent(rx: &mut watch::Receiver<Latest>) -> Option<Value> {
        rx.has_changed()
            .unwrap()
            .then(|| serde_json::from_str(rx.borrow_and_update().as_ref().unwrap()).unwrap())
    }

    #[test]
    fn a_new_host_is_sent_at_once_and_new_readings_at_the_tick() {
        let m = Machines::default();
        let mut rx = m.subscribe();
        m.claim("host-a", 1);
        assert_eq!(sent(&mut rx), None, "nothing has reported");
        m.publish("host-a", 1, report(10.0));
        let first = sent(&mut rx).expect("a new host goes at once");
        assert_eq!(first["type"], "machines");
        assert_eq!(first["hosts"][0]["reading"]["cpu_pct"], 10.0);
        // A later reading of the same host waits for the tick.
        m.publish("host-a", 1, report(20.0));
        assert_eq!(sent(&mut rx), None);
        m.tick(unix_ms());
        assert_eq!(
            sent(&mut rx).unwrap()["hosts"][0]["reading"]["cpu_pct"],
            20.0
        );
        // Nothing new: the tick says nothing.
        m.tick(unix_ms());
        assert_eq!(sent(&mut rx), None);
    }

    #[test]
    fn a_new_mode_and_a_gone_host_go_at_once_and_an_old_reading_at_the_tick_after_it_expires() {
        let m = Machines::default();
        let mut rx = m.subscribe();
        m.claim("host-a", 1);
        m.publish("host-a", 1, report(10.0));
        sent(&mut rx).unwrap();
        let mut placed = BTreeMap::new();
        placed.insert(
            "host-a".to_string(),
            Placed {
                modes: vec![ModeVms {
                    mode: "wall".into(),
                    vms: Some(2),
                }],
                gpu_sum: None,
            },
        );
        m.place(placed);
        assert_eq!(
            sent(&mut rx).unwrap()["hosts"][0]["modes"][0]["mode"],
            "wall"
        );
        m.tick(unix_ms() + EXPIRE_MS + 1);
        let expired = sent(&mut rx).unwrap();
        assert!(expired["hosts"][0].get("reading").is_none(), "{expired}");
        assert_eq!(expired["hosts"][0]["cpus"], 4);
        m.forget("host-a", 1);
        assert_eq!(sent(&mut rx).unwrap()["hosts"], serde_json::json!([]));
    }

    #[tokio::test(start_paused = true)]
    async fn the_ticker_stops_with_the_last_handle() {
        let m = Machines::default();
        let mut rx = m.subscribe();
        m.spawn_ticker();
        drop(m);
        // The sender goes with the last handle, the ticker's included.
        assert!(rx.changed().await.is_err());
    }
}
