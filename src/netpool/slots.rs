//! The pool's bookkeeping: which namespace is free and which is lent, and to which lease.
//!
//! Pure state. No process, socket or namespace is touched here, so the rules can be tested
//! exhaustively: a namespace has at most one lease, it is lent only when it is ready, and
//! every namespace is in exactly one state at any time, whatever order the events come in.

use std::collections::VecDeque;

pub type SlotId = u32;
pub type LeaseId = u64;

/// Where one namespace is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Nothing is built: the pool has as many namespaces as it keeps free.
    Idle,
    /// Being built: the first build, or the replacement of a destroyed namespace.
    Building,
    /// Built or reset, verified, and free.
    Ready,
    /// Lent. The lease is one connection, and this is its number.
    Leased(LeaseId),
    /// Its lease ended; being reset and verified.
    Resetting,
    /// Being destroyed: its verification failed, or one of its processes died.
    Destroying,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counts {
    pub idle: usize,
    pub building: usize,
    pub ready: usize,
    pub leased: usize,
    pub resetting: usize,
    pub destroying: usize,
}

impl Counts {
    pub fn total(&self) -> usize {
        self.idle + self.building + self.ready + self.leased + self.resetting + self.destroying
    }

    /// Namespaces that are free or about to be.
    fn supply(&self) -> usize {
        self.building + self.ready + self.resetting
    }
}

/// A transition the table refused: the event does not fit the namespace's state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub slot: SlotId,
    pub event: &'static str,
    pub state: State,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "namespace {} cannot be {} while it is {:?}",
            self.slot, self.event, self.state
        )
    }
}

impl std::error::Error for Refused {}

struct Slot {
    state: State,
    /// Leases this namespace has had since it was built.
    generation: u64,
}

/// What a claim got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Claimed {
    pub slot: SlotId,
    pub lease: LeaseId,
    /// The namespace's generation with this lease counted: 1 is its first lease.
    pub generation: u64,
}

pub struct Table {
    slots: Vec<Slot>,
    /// Ready namespaces, the one ready longest first.
    ready: VecDeque<SlotId>,
    next_lease: LeaseId,
    /// Claims waiting for a namespace.
    waiting: usize,
    /// Namespaces to keep free ([`Self::start_build`]).
    keep: usize,
}

impl Table {
    /// `slots` namespaces, none of them built, of which `keep` are to be free at any time.
    pub fn new(slots: usize, keep: usize) -> Self {
        Self {
            slots: (0..slots)
                .map(|_| Slot {
                    state: State::Idle,
                    generation: 0,
                })
                .collect(),
            ready: VecDeque::new(),
            next_lease: 1,
            waiting: 0,
            keep,
        }
    }

    /// Start building `slot` if fewer namespaces than the table keeps are free or on their
    /// way. With `keep` the number of slots that is always so.
    pub fn start_build(&mut self, slot: SlotId) -> bool {
        self.state(slot) == State::Idle
            && self.wants_a_build()
            && self
                .step(slot, "built", |s| s == State::Idle, State::Building)
                .is_ok()
    }

    /// Whether an idle slot would be built now.
    pub fn wants_a_build(&self) -> bool {
        self.counts().supply() < self.keep
    }

    /// Whether a namespace whose lease has ended is one too many. Twice what is kept free may
    /// stay, so that a burst of starts and stops recycles namespaces rather than building and
    /// destroying them.
    pub fn has_too_many(&self) -> bool {
        self.counts().supply() > self.keep.saturating_mul(2)
    }

    fn step(
        &mut self,
        slot: SlotId,
        event: &'static str,
        from: impl Fn(State) -> bool,
        to: State,
    ) -> Result<(), Refused> {
        let state = self.slots[slot as usize].state;
        if !from(state) {
            return Err(Refused { slot, event, state });
        }
        self.slots[slot as usize].state = to;
        Ok(())
    }

    /// The build of `slot` finished and its fingerprint is taken.
    pub fn built(&mut self, slot: SlotId) -> Result<(), Refused> {
        self.step(slot, "built", |s| s == State::Building, State::Ready)?;
        self.slots[slot as usize].generation = 0;
        self.ready.push_back(slot);
        Ok(())
    }

    /// Lend the namespace that has been ready longest, if one is.
    pub fn claim(&mut self) -> Option<Claimed> {
        let slot = self.ready.pop_front()?;
        let lease = self.next_lease;
        self.next_lease += 1;
        let entry = &mut self.slots[slot as usize];
        debug_assert_eq!(entry.state, State::Ready);
        entry.state = State::Leased(lease);
        entry.generation += 1;
        Some(Claimed {
            slot,
            lease,
            generation: entry.generation,
        })
    }

    /// Count one more claim as waiting, if a namespace is on its way to it: each waiting claim
    /// has a ready namespace or one being reset of its own. A claim past those is refused,
    /// since nothing says when a lent namespace comes back.
    pub fn wait(&mut self) -> bool {
        let counts = self.counts();
        let room = self.waiting < counts.ready + counts.resetting;
        self.waiting += usize::from(room);
        room
    }

    /// A waiting claim has its namespace or has given up.
    pub fn stop_waiting(&mut self) {
        debug_assert!(self.waiting > 0);
        self.waiting -= 1;
    }

    pub fn waiting(&self) -> usize {
        self.waiting
    }

    /// `lease` on `slot` ended. Refused for any other lease: an old lease's end must not
    /// take the namespace from the lease that has it now.
    pub fn released(&mut self, slot: SlotId, lease: LeaseId) -> Result<(), Refused> {
        self.step(
            slot,
            "released",
            |s| s == State::Leased(lease),
            State::Resetting,
        )
    }

    /// The reset of `slot` finished and its fingerprint matched.
    pub fn reset_done(&mut self, slot: SlotId) -> Result<(), Refused> {
        self.step(slot, "reset", |s| s == State::Resetting, State::Ready)?;
        self.ready.push_back(slot);
        Ok(())
    }

    /// `slot` must not be lent again: its verification failed or one of its processes died.
    /// From any state with a namespace but `Destroying`; a lease it had is over.
    pub fn condemn(&mut self, slot: SlotId) -> Result<(), Refused> {
        self.step(
            slot,
            "condemned",
            |s| !matches!(s, State::Destroying | State::Idle),
            State::Destroying,
        )?;
        self.ready.retain(|ready| *ready != slot);
        Ok(())
    }

    /// Condemn every ready namespace at once ([`Self::condemn`]), and say how many there
    /// were: none of them may be lent again, and a claim made after this gets none.
    pub fn condemn_ready(&mut self) -> usize {
        let ready: Vec<SlotId> = self.ready.drain(..).collect();
        for slot in &ready {
            debug_assert_eq!(self.slots[*slot as usize].state, State::Ready);
            self.slots[*slot as usize].state = State::Destroying;
        }
        ready.len()
    }

    /// The processes of `slot` are gone; it can be built again.
    pub fn destroyed(&mut self, slot: SlotId) -> Result<(), Refused> {
        self.step(slot, "destroyed", |s| s == State::Destroying, State::Idle)
    }

    pub fn state(&self, slot: SlotId) -> State {
        self.slots[slot as usize].state
    }

    pub fn counts(&self) -> Counts {
        let mut counts = Counts::default();
        for slot in &self.slots {
            match slot.state {
                State::Idle => counts.idle += 1,
                State::Building => counts.building += 1,
                State::Ready => counts.ready += 1,
                State::Leased(_) => counts.leased += 1,
                State::Resetting => counts.resetting += 1,
                State::Destroying => counts.destroying += 1,
            }
        }
        counts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready_table(slots: usize) -> Table {
        let mut table = Table::new(slots, slots);
        for slot in 0..slots as SlotId {
            assert!(table.start_build(slot));
            table.built(slot).unwrap();
        }
        table
    }

    #[test]
    fn a_namespace_is_lent_to_one_lease_at_a_time() {
        let mut table = ready_table(2);
        let first = table.claim().unwrap();
        let second = table.claim().unwrap();
        assert_ne!(first.slot, second.slot);
        assert_ne!(first.lease, second.lease);
        assert_eq!(table.claim(), None, "both namespaces are lent");
        assert_eq!(table.state(first.slot), State::Leased(first.lease));
    }

    #[test]
    fn no_more_claims_wait_than_namespaces_are_on_their_way() {
        let mut table = ready_table(3);
        let leases: Vec<_> = (0..3).map(|_| table.claim().unwrap()).collect();
        assert!(!table.wait(), "every namespace is lent");
        for claimed in &leases[..2] {
            table.released(claimed.slot, claimed.lease).unwrap();
        }
        assert!(table.wait() && table.wait(), "two are being reset");
        assert!(!table.wait(), "a third claim has none coming");
        // Reset, and not yet taken by the claim that waits for it.
        table.reset_done(leases[0].slot).unwrap();
        assert!(!table.wait());
        assert!(table.claim().is_some());
        table.stop_waiting();
        assert_eq!(table.waiting(), 1);
    }

    #[test]
    fn a_namespace_is_lent_again_only_after_its_reset() {
        let mut table = ready_table(1);
        let first = table.claim().unwrap();
        assert_eq!(first.generation, 1);
        table.released(first.slot, first.lease).unwrap();
        assert_eq!(table.claim(), None, "a namespace being reset is not free");
        table.reset_done(first.slot).unwrap();
        let second = table.claim().unwrap();
        assert_eq!((second.slot, second.generation), (first.slot, 2));
    }

    /// The end of a lease the namespace no longer has changes nothing: its connection can be
    /// seen closing after the namespace was condemned, destroyed, rebuilt and lent again.
    #[test]
    fn the_end_of_an_old_lease_does_not_touch_the_current_one() {
        let mut table = ready_table(1);
        let old = table.claim().unwrap();
        table.condemn(old.slot).unwrap();
        table.destroyed(old.slot).unwrap();
        assert!(table.start_build(old.slot));
        table.built(old.slot).unwrap();
        let current = table.claim().unwrap();
        assert_eq!(current.generation, 1, "a rebuilt namespace starts over");
        let refused = table.released(old.slot, old.lease).unwrap_err();
        assert_eq!(refused.state, State::Leased(current.lease));
        assert_eq!(table.state(current.slot), State::Leased(current.lease));
    }

    #[test]
    fn a_condemned_namespace_is_never_lent() {
        let mut table = ready_table(2);
        table.condemn(0).unwrap();
        assert_eq!(table.claim().unwrap().slot, 1);
        assert_eq!(table.claim(), None);
        assert!(table.condemn(0).is_err(), "it is already being destroyed");
        assert!(table.reset_done(0).is_err());
        assert!(table.built(0).is_err());
    }

    /// A table that keeps two free builds two, one more for each that is lent, and calls a
    /// returned one too many only past twice that.
    #[test]
    fn as_many_as_are_kept_are_free_whatever_is_lent() {
        let mut table = Table::new(8, 2);
        let build_all = |table: &mut Table| {
            let slots: Vec<_> = (0..8).filter(|slot| table.start_build(*slot)).collect();
            slots.iter().for_each(|slot| table.built(*slot).unwrap());
            slots.len()
        };
        assert_eq!(build_all(&mut table), 2);
        let mut leases = Vec::new();
        for _ in 0..3 {
            leases.extend([table.claim().unwrap(), table.claim().unwrap()]);
            assert_eq!(build_all(&mut table), 2);
        }
        assert_eq!((table.counts().leased, table.counts().ready), (6, 2));
        // Every slot is taken: nothing is left to build.
        leases.push(table.claim().unwrap());
        assert!(table.wants_a_build());
        assert_eq!(build_all(&mut table), 0);
        let too_many: Vec<_> = leases[..5]
            .iter()
            .map(|claimed| {
                table.released(claimed.slot, claimed.lease).unwrap();
                table.has_too_many()
            })
            .collect();
        assert_eq!(too_many, [false, false, false, true, true]);
    }

    /// Every sequence of events, valid or refused, leaves each namespace in exactly one
    /// state, no namespace both free and lent, and no lease on two namespaces.
    #[test]
    fn counts_are_conserved_under_any_order_of_events() {
        const SLOTS: usize = 5;
        const KEEP: usize = 3;
        let mut table = Table::new(SLOTS, KEEP);
        let mut leases: Vec<Option<LeaseId>> = vec![None; SLOTS];
        // A fixed-seed linear congruential generator: the run is the same every time.
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = |bound: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % bound
        };
        for _ in 0..20_000 {
            let slot = next(SLOTS as u64) as SlotId;
            match next(7) {
                0 => {
                    let _ = table.built(slot);
                }
                1 => {
                    if let Some(claimed) = table.claim() {
                        assert_eq!(leases[claimed.slot as usize], None, "lent twice");
                        leases[claimed.slot as usize] = Some(claimed.lease);
                    }
                }
                2 => {
                    // The end of this slot's lease, or of a lease it never had.
                    let lease = leases[slot as usize].unwrap_or(u64::MAX);
                    if table.released(slot, lease).is_ok() {
                        leases[slot as usize] = None;
                    }
                }
                3 => {
                    let _ = table.reset_done(slot);
                }
                4 => {
                    let supply = table.counts().supply();
                    assert!(
                        !table.start_build(slot) || supply < KEEP,
                        "built one too many"
                    );
                }
                5 => {
                    if table.condemn(slot).is_ok() {
                        leases[slot as usize] = None;
                    }
                }
                _ => {
                    let _ = table.destroyed(slot);
                }
            }
            let counts = table.counts();
            assert_eq!(counts.total(), SLOTS);
            assert_eq!(counts.ready, table.ready.len());
            assert_eq!(counts.leased, leases.iter().flatten().count());
            for (slot, lease) in leases.iter().enumerate() {
                match (table.state(slot as SlotId), lease) {
                    (State::Leased(have), Some(want)) => assert_eq!(have, *want),
                    (State::Leased(_), None) | (_, Some(_)) => panic!("lease out of step"),
                    _ => {}
                }
            }
            let mut ready: Vec<SlotId> = table.ready.iter().copied().collect();
            ready.sort_unstable();
            ready.dedup();
            assert_eq!(ready.len(), counts.ready, "a namespace is queued twice");
            for slot in ready {
                assert_eq!(table.state(slot), State::Ready);
            }
        }
    }

    fn copy(table: &Table) -> Table {
        Table {
            slots: table
                .slots
                .iter()
                .map(|slot| Slot {
                    state: slot.state,
                    generation: slot.generation,
                })
                .collect(),
            ready: table.ready.clone(),
            next_lease: table.next_lease,
            waiting: table.waiting,
            keep: table.keep,
        }
    }

    /// A table as the Lean model writes one: its slots, its ready queue, its waiting claims.
    fn key(table: &Table) -> String {
        let letter = |slot: &Slot| match slot.state {
            State::Idle => 'I',
            State::Building => 'B',
            State::Ready => 'R',
            State::Leased(_) => 'L',
            State::Resetting => 'S',
            State::Destroying => 'D',
        };
        format!(
            "{}/{}/{}",
            table.slots.iter().map(letter).collect::<String>(),
            table.ready.iter().map(u32::to_string).collect::<String>(),
            table.waiting
        )
    }

    /// Every call on `table`, in the order of `Pool.Table.calls`, each on a copy: the copy
    /// afterwards, or `None` where the call was refused.
    fn calls(table: &Table) -> Vec<Option<Table>> {
        fn on(table: &Table, call: impl FnOnce(&mut Table) -> bool) -> Option<Table> {
            let mut next = copy(table);
            let done = call(&mut next);
            // A refused call changes nothing.
            if !done {
                assert_eq!(key(&next), key(table));
            }
            done.then_some(next)
        }
        let slots = 0..table.slots.len() as SlotId;
        let lease = |slot: SlotId| match table.state(slot) {
            State::Leased(lease) => lease,
            _ => 0,
        };
        let mut out = Vec::new();
        out.extend(slots.clone().map(|s| on(table, |t| t.start_build(s))));
        out.extend(slots.clone().map(|s| on(table, |t| t.built(s).is_ok())));
        out.push(on(table, |t| {
            let claimed = t.claim();
            if let Some(claimed) = claimed {
                assert_eq!(t.state(claimed.slot), State::Leased(claimed.lease));
                let holders = t
                    .slots
                    .iter()
                    .filter(|s| s.state == State::Leased(claimed.lease));
                assert_eq!(holders.count(), 1);
            }
            claimed.is_some()
        }));
        out.push(on(table, Table::wait));
        out.push(on(table, |t| {
            let waits = t.waiting() > 0;
            if waits {
                t.stop_waiting();
            }
            waits
        }));
        out.extend(
            slots
                .clone()
                .map(|s| on(table, |t| t.released(s, lease(s)).is_ok())),
        );
        out.extend(
            slots
                .clone()
                .map(|s| on(table, |t| t.released(s, table.next_lease).is_ok())),
        );
        out.extend(
            slots
                .clone()
                .map(|s| on(table, |t| t.reset_done(s).is_ok())),
        );
        out.extend(slots.clone().map(|s| on(table, |t| t.condemn(s).is_ok())));
        out.push(on(table, |t| {
            t.condemn_ready();
            true
        }));
        out.extend(slots.map(|s| on(table, |t| t.destroyed(s).is_ok())));
        out
    }

    /// Conformance with `verify/PoolVerify`, whose theorems are about its own table: from every
    /// state three slots reach, keeping one free and keeping two, each call does what the
    /// model's does. `table.fnv` is the model's text of all of them, as lines and FNV-1a, which
    /// the Lean build holds to the model.
    #[test]
    fn the_table_does_what_the_model_does() {
        let mut text = String::new();
        for keep in [1, 2] {
            let first = Table::new(3, keep);
            let mut seen = std::collections::HashSet::from([key(&first)]);
            let mut todo = VecDeque::from([first]);
            while let Some(table) = todo.pop_front() {
                let after: Vec<String> = calls(&table)
                    .into_iter()
                    .map(|next| match next {
                        Some(next) => {
                            let after = key(&next);
                            if seen.insert(after.clone()) {
                                todo.push_back(next);
                            }
                            after
                        }
                        None => "-".to_string(),
                    })
                    .collect();
                text += &format!(
                    "{keep} {} {}{} {}\n",
                    key(&table),
                    u8::from(table.wants_a_build()),
                    u8::from(table.has_too_many()),
                    after.join(" ")
                );
            }
        }
        let hash = text.bytes().fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
        assert_eq!(
            format!("{} {hash}\n", text.lines().count()),
            include_str!("../../verify/PoolVerify/table.fnv"),
            "slots::Table and verify/PoolVerify differ. The model's lines: in verify/, \
             `lake env lean --run PoolVerify/Table.lean`. The table's:\n{text}"
        );
    }
}
