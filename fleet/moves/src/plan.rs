//! What the director does next: who may ask for a step, which step comes by itself, and how a VM
//! that is not where it should be is found again. No clock and no machine here.

use std::collections::HashMap;
use std::net::IpAddr;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Move,
    Upgrade,
    Kill,
}

/// Moves between two upgrades that nobody asked for.
const MOVES: u32 = 3;
/// How long the page rests before a step that nobody asked for, and before one that somebody did.
const REST: u64 = 4_000;
const BREATH: u64 = 2_000;
/// How often one address may ask.
const PATIENCE: u64 = 5_000;

/// Times are milliseconds of one clock.
#[derive(Debug, Default)]
pub struct Plan {
    /// Moves since a proxy was last upgraded.
    moves: u32,
    running: bool,
    /// When the last step ended, or the first visitor came.
    rested: u64,
    asked: HashMap<IpAddr, u64>,
}

impl Plan {
    /// Take a visitor's command, or say why not.
    pub fn admit(&mut self, who: IpAddr, now: u64) -> Result<(), &'static str> {
        self.asked.retain(|_, asked| now < *asked + PATIENCE);
        if self.running {
            return Err("Something else is running");
        }
        if now < self.rested + BREATH {
            return Err("The last step has only just ended");
        }
        if self.asked.contains_key(&who) {
            return Err("One step every five seconds, please");
        }
        self.asked.insert(who, now);
        Ok(())
    }

    /// The step that comes by itself and when, if `can` allows one.
    pub fn next(&self, can: impl Fn(Kind) -> bool) -> Option<(Kind, u64)> {
        if self.running {
            return None;
        }
        let kinds = match self.moves >= MOVES {
            true => [Kind::Upgrade, Kind::Move],
            false => [Kind::Move, Kind::Upgrade],
        };
        let kind = kinds.into_iter().find(|kind| can(*kind))?;
        Some((kind, self.rested + REST))
    }

    pub fn begin(&mut self) {
        self.running = true;
    }

    pub fn end(&mut self, kind: Kind, now: u64) {
        self.running = false;
        self.rested = now;
        match kind {
            Kind::Move => self.moves += 1,
            Kind::Upgrade => self.moves = 0,
            Kind::Kill => {}
        }
    }

    /// Somebody has begun to watch.
    pub fn watched(&mut self, now: u64) {
        self.rested = self.rested.max(now);
    }
}

/// What a host answers. `verify/DirectorVerify` proves what follows from `decide`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Found {
    pub vm: Option<Vm>,
    /// A VM starts, or is being saved.
    pub busy: bool,
    /// Its snapshots, by number.
    pub saved: Vec<u64>,
    /// It holds the base, without which it can start nothing.
    pub base: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Vm {
    pub address: std::net::Ipv4Addr,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Here(usize),
    Wait,
    /// Restore this snapshot on this host.
    Restore(u64, usize),
    /// The VM is lost: start another on this host.
    Anew(usize),
}

/// What to do after a look at both hosts, `None` being one that did not answer. `spent` are the
/// snapshots that fcvm could not restore, each with the host where it tried.
pub fn decide(found: &[Option<Found>; 2], spent: &[(u64, usize)], prefer: usize) -> Decision {
    let [Some(a), Some(b)] = found else {
        let runs = |host: &Option<Found>| host.as_ref().is_some_and(|f| f.vm.is_some() && !f.busy);
        return found
            .iter()
            .position(runs)
            .map_or(Decision::Wait, Decision::Here);
    };
    let hosts = [a, b];
    if let Some(here) = hosts
        .iter()
        .position(|host| host.vm.is_some() && !host.busy)
    {
        return Decision::Here(here);
    }
    if hosts.iter().any(|host| host.busy) {
        return Decision::Wait;
    }
    let able = || [prefer, 1 - prefer].into_iter().filter(|n| hosts[*n].base);
    // An older one is no use: the proxies refuse it.
    if let Some(tag) = hosts.iter().flat_map(|host| &host.saved).max() {
        let untried = |n: &usize| hosts[*n].saved.contains(tag) && !spent.contains(&(*tag, *n));
        if [0, 1].iter().any(untried) {
            // None: it is on a host that cannot start it now.
            let host = able().find(untried);
            return host.map_or(Decision::Wait, |n| Decision::Restore(*tag, n));
        }
    }
    able().next().map_or(Decision::Wait, Decision::Anew)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1));
    const B: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 2));

    #[test]
    fn three_moves_and_then_an_upgrade_come_by_themselves() {
        let (mut plan, mut now, mut seen) = (Plan::default(), 0, Vec::new());
        for _ in 0..8 {
            let (kind, at) = plan.next(|_| true).unwrap();
            assert_eq!(at, now + REST);
            plan.begin();
            assert_eq!(plan.next(|_| true), None);
            now = at + 1_000;
            plan.end(kind, now);
            seen.push(kind);
        }
        use Kind::{Move, Upgrade};
        assert_eq!(seen, [Move, Move, Move, Upgrade, Move, Move, Move, Upgrade]);
    }

    #[test]
    fn what_cannot_be_done_is_left_out() {
        let mut plan = Plan::default();
        assert_eq!(plan.next(|_| false), None);
        assert_eq!(
            plan.next(|kind| kind == Kind::Upgrade).unwrap().0,
            Kind::Upgrade
        );
        for _ in 0..5 {
            plan.end(Kind::Move, 0);
        }
        assert_eq!(plan.next(|kind| kind == Kind::Move).unwrap().0, Kind::Move);
    }

    #[test]
    fn one_step_at_a_time_and_one_command_in_five_seconds() {
        let mut plan = Plan::default();
        plan.end(Kind::Kill, 1_000);
        assert!(plan.admit(A, 2_999).is_err());
        assert!(plan.admit(A, 3_000).is_ok());
        plan.begin();
        assert!(plan.admit(B, 3_500).is_err());
        plan.end(Kind::Move, 4_000);
        assert!(plan.admit(A, 7_999).is_err());
        assert!(plan.admit(B, 7_999).is_ok());
        assert!(plan.admit(A, 8_000).is_ok());
    }

    /// Conformance with `verify/DirectorVerify`, whose theorems are about its own `decide`: every pair
    /// of small answers.
    #[test]
    fn the_director_decides_as_the_model_does() {
        use std::fmt::Write as _;
        let mut all = vec![None];
        for n in 0..8 {
            for saved in [vec![], vec![1], vec![2], vec![1, 2], vec![2, 1]] {
                all.push(Some(Found {
                    vm: (n & 4 != 0).then_some(Vm {
                        address: std::net::Ipv4Addr::LOCALHOST,
                    }),
                    busy: n & 2 != 0,
                    base: n & 1 != 0,
                    saved,
                }));
            }
        }
        let key = |found: &Option<Found>| {
            let Some(found) = found else {
                return "-".to_string();
            };
            let bits = [found.vm.is_some(), found.busy, found.base].map(|bit| bit as u8);
            let saved: String = found.saved.iter().map(u64::to_string).collect();
            format!("{}{}{}{saved}", bits[0], bits[1], bits[2])
        };
        let pairs = [(1, 0), (1, 1), (2, 0), (2, 1)];
        let some = |n: u32| (0..4).filter(move |i| n >> i & 1 == 1).map(|i| pairs[i]);
        let tried: Vec<Vec<(u64, usize)>> = (0..16).map(|n| some(n).collect()).collect();
        let mut text = String::new();
        for (a, b) in all.iter().flat_map(|a| all.iter().map(move |b| (a, b))) {
            for (spent, prefer) in tried.iter().flat_map(|spent| [(spent, 0), (spent, 1)]) {
                let answer = match decide(&[a.clone(), b.clone()], spent, prefer) {
                    Decision::Here(n) => format!("here {}", ["a", "b"][n]),
                    Decision::Wait => "wait".to_string(),
                    Decision::Restore(tag, n) => format!("restore {tag} {}", ["a", "b"][n]),
                    Decision::Anew(n) => format!("anew {}", ["a", "b"][n]),
                };
                let spent: String = spent
                    .iter()
                    .map(|(t, n)| format!("{t}{}", ["a", "b"][*n]))
                    .collect();
                writeln!(
                    text,
                    "{} {}; {spent} {}: {answer}",
                    key(a),
                    key(b),
                    ["a", "b"][prefer]
                )
                .unwrap();
            }
        }
        let hash = text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
        });
        assert_eq!(
            format!("{} {hash}\n", text.lines().count()),
            include_str!("../../../verify/DirectorVerify/table.fnv"),
            "plan::decide and verify/DirectorVerify differ. The model's lines: in verify/, \
             `lake env lean --run DirectorVerify/Table.lean`. These are:\n{text}"
        );
    }
}
