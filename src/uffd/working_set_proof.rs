//! Exhaustive state-space proofs and deterministic PRNG fuzzing for the working-set
//! per-tier freeze and multi-serve reconciliation protocol.
//!
//! Structure mirrors `src/fleet/agent/potato.rs`:
//! 1. Algebraic proofs over `PageSet::union_respecting_frozen`, `PageSet::sync_from_published`,
//!    and `covered_tiers` across all small-universe combinations.
//! 2. Exhaustive DFS exploration of the split-phase multi-serve publication state machine
//!    (two serves sharing one sidecar, concurrent mid-write clone completions, transient write
//!    errors, flock contention, and snapshot supersession), asserting safety and liveness
//!    invariants on every reachable state and transition.
//! 3. Deterministic PRNG fuzzing directly against real `WorkingSetStore`,
//!    `WorkingSetPersistence`, `flock`, and binary v4 sidecars on disk.

use super::*;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering::SeqCst;

/// Two representative tiers in the small-universe proofs: tier 0 (0..500 ms) and tier 1
/// (500 ms..1 s). Every remaining tier mirrors tier 1 so `all_tiers_frozen()` holds iff both
/// representative tiers reach `RECORDING_CLONES`.
const PROOF_GRANULES: u64 = 2;
const PROOF_MEM_LEN: u64 = PROOF_GRANULES * GRANULE;

fn expand_tiers(t0: u64, t1: u64) -> [u64; TIERS] {
    let mut arr = [t1; TIERS];
    arr[0] = t0;
    arr
}

fn expand_covered(c0: bool, c1: bool) -> [bool; TIERS] {
    let mut arr = [c1; TIERS];
    arr[0] = c0;
    arr
}

fn pageset_from_stamps(stamps: [FirstTouch; 2], counts: [u64; TIERS]) -> PageSet {
    let mut set = PageSet::empty(PROOF_MEM_LEN);
    for (g, &stamp) in stamps.iter().enumerate() {
        if stamp != 0 {
            set.insert_range_at(g as u64 * GRANULE, GRANULE, stamp);
        }
    }
    set.tier_recordings = counts;
    set
}

fn stamp_of(set: &PageSet, granule: usize) -> Option<FirstTouch> {
    if set.contains(granule as u64) {
        Some(set.first[granule])
    } else {
        None
    }
}

/// Exhaustively prove the algebraic invariants of `PageSet::union_respecting_frozen`,
/// `PageSet::sync_from_published`, and `covered_tiers` over all small-universe inputs.
#[test]
fn prove_pageset_tier_algebra_exhaustively() {
    // Representative stamps: absent (0), two distinct stamps in tier 0 (1, 5), two distinct
    // stamps in tier 1 (6, 10), and one stamp in the unbounded last tier (3000).
    let stamps: [FirstTouch; 6] = [0, 1, 5, 6, 10, 3000];
    let counts = [0u64, 1, RECORDING_CLONES - 1, RECORDING_CLONES];

    // Theorem 1 & 2: `union_respecting_frozen` never mutates a frozen tier (neither adds,
    // deletes, nor re-stamps into or out of it) and monotonically preserves open-tier granules
    // with the earliest open-tier stamp.
    let mut checked_unions = 0usize;
    for &b0 in &stamps {
        for &b1 in &stamps {
            for &o0 in &stamps {
                for &o1 in &stamps {
                    for freeze_mask in 0u8..8 {
                        let mut frozen = [false; TIERS];
                        frozen[0] = (freeze_mask & 1) != 0;
                        frozen[1] = (freeze_mask & 2) != 0;
                        frozen[TIERS - 1] = (freeze_mask & 4) != 0;

                        let base = pageset_from_stamps([b0, b1], [0; TIERS]);
                        let other = pageset_from_stamps([o0, o1], [0; TIERS]);
                        let mut out = base.clone();
                        let (added, changed) = out.union_respecting_frozen(&other, &frozen);
                        checked_unions += 1;

                        let mut expected_added = 0u64;
                        let mut expected_changed = false;
                        for g in 0..2 {
                            let bs = stamp_of(&base, g);
                            let os = stamp_of(&other, g);
                            let rs = stamp_of(&out, g);
                            match (bs, os) {
                                (None, None) => assert_eq!(rs, None),
                                (None, Some(t)) => {
                                    if frozen[tier_of(t)] {
                                        assert_eq!(
                                            rs,
                                            None,
                                            "frozen tier {} accepted new granule {g} (stamp {t})",
                                            tier_of(t)
                                        );
                                    } else {
                                        assert_eq!(rs, Some(t));
                                        expected_added += 1;
                                    }
                                }
                                (Some(bt), None) => {
                                    assert_eq!(rs, Some(bt), "union deleted existing granule {g}");
                                }
                                (Some(bt), Some(ot)) => {
                                    if frozen[tier_of(bt)] {
                                        assert_eq!(
                                            rs,
                                            Some(bt),
                                            "union altered frozen granule {g} from {bt} to {rs:?}"
                                        );
                                    } else {
                                        let kept = earlier(bt, ot);
                                        if kept != bt && !frozen[tier_of(kept)] {
                                            assert_eq!(rs, Some(kept));
                                            expected_changed = true;
                                        } else {
                                            assert_eq!(
                                                rs,
                                                Some(bt),
                                                "open granule {g} moved into frozen tier"
                                            );
                                        }
                                    }
                                }
                            }
                            // Frozen-tier preservation biconditional.
                            if let Some(bt) = bs {
                                if frozen[tier_of(bt)] {
                                    assert_eq!(rs, Some(bt));
                                }
                            }
                            if let Some(rt) = rs {
                                if frozen[tier_of(rt)] {
                                    assert_eq!(
                                        bs,
                                        Some(rt),
                                        "granule {g} appeared in frozen tier {} without being in base",
                                        tier_of(rt)
                                    );
                                }
                            }
                        }
                        assert_eq!(added, expected_added);
                        assert_eq!(changed, expected_changed);
                    }
                }
            }
        }
    }
    assert_eq!(checked_unions, 6 * 6 * 6 * 6 * 8);

    // Theorem 3: `sync_from_published` makes every frozen tier of `published` match verbatim,
    // never drops a local granule belonging to an open tier, is monotonically non-decreasing in
    // `tier_recordings`, and is strictly idempotent.
    let mut checked_syncs = 0usize;
    for &k0 in &stamps {
        for &k1 in &stamps {
            for &p0 in &stamps {
                for &p1 in &stamps {
                    for &pt0 in &counts {
                        for &pt1 in &counts {
                            let mut p_counts = [0u64; TIERS];
                            p_counts[0] = pt0;
                            p_counts[1] = pt1;
                            p_counts[TIERS - 1] = pt1;
                            let k_counts = expand_tiers(1, 1);

                            let known_before = pageset_from_stamps([k0, k1], k_counts);
                            let published = pageset_from_stamps([p0, p1], p_counts);
                            let pub_frozen = published.frozen_tiers();

                            let mut synced = known_before.clone();
                            synced.sync_from_published(&published);
                            checked_syncs += 1;

                            for g in 0..2 {
                                let ks = stamp_of(&known_before, g);
                                let ps = stamp_of(&published, g);
                                let ss = stamp_of(&synced, g);
                                // Frozen tiers of `published` match verbatim.
                                if let Some(pt) = ps {
                                    if pub_frozen[tier_of(pt)] {
                                        assert_eq!(
                                            ss,
                                            Some(pt),
                                            "frozen published granule {g} not mirrored"
                                        );
                                    }
                                }
                                if let Some(st) = ss {
                                    if pub_frozen[tier_of(st)] {
                                        assert_eq!(
                                            ps,
                                            Some(st),
                                            "synced granule {g} stayed in frozen tier {} absent from published",
                                            tier_of(st)
                                        );
                                    }
                                }
                                // Local granules in open tiers of `published` are never lost
                                // (unless `published` itself froze that granule in another tier).
                                if let Some(kt) = ks {
                                    if !pub_frozen[tier_of(kt)] {
                                        assert!(
                                            ss.is_some(),
                                            "sync dropped open-tier local granule {g}"
                                        );
                                    }
                                }
                            }
                            for t in 0..TIERS {
                                assert_eq!(
                                    synced.tier_recordings[t],
                                    known_before.tier_recordings[t]
                                        .max(published.tier_recordings[t])
                                );
                            }
                            // Idempotence: a second sync is a strict no-op.
                            let mut twice = synced.clone();
                            let (added2, changed2) = twice.sync_from_published(&published);
                            assert_eq!((added2, changed2), (0, false));
                            assert_eq!(twice, synced);
                        }
                    }
                }
            }
        }
    }
    assert_eq!(checked_syncs, 6 * 6 * 6 * 6 * 4 * 4);

    // Theorem 4: `covered_tiers` is exact and monotonic at every tier boundary.
    let mut prev = [false; TIERS];
    for (idx, &bound_tenths) in TIER_BOUNDS.iter().enumerate() {
        let exact_ms = u64::from(bound_tenths) * 100;
        let below = covered_tiers(Duration::from_millis(exact_ms - 1), false);
        let at = covered_tiers(Duration::from_millis(exact_ms), false);
        let above = covered_tiers(Duration::from_millis(exact_ms + 1), false);
        assert!(!below[idx], "tier {idx} covered 1 ms before its bound");
        assert!(at[idx], "tier {idx} not covered at its bound");
        assert_eq!(at, above, "tier {idx} changed 1 ms after its bound");
        assert!(
            !above[TIERS - 1],
            "unbounded last tier covered without window completion"
        );
        for t in 0..TIERS {
            assert!(!prev[t] || below[t], "coverage regressed at tier {t}");
            assert!(!below[t] || at[t], "coverage regressed at tier {t}");
        }
        prev = above;
    }
    assert_eq!(covered_tiers(Duration::ZERO, true), [true; TIERS]);
    assert_eq!(covered_tiers(Duration::ZERO, false), [false; TIERS]);
}

/// Model of one `WorkingSetStore` process, executing the exact transition rules of
/// `admit_recorder`, `finish_recording_outcome`, and split-phase `merge_and_persist_with`
/// against real `PageSet` values.
#[derive(Clone, Debug)]
struct ModelServe {
    known: PageSet,
    tier_completed: [u64; 2],
    local_tier_completed: [u64; 2],
    published_tier_completed: [u64; 2],
    dirty_version: u64,
    published_version: u64,
    in_flight: u64,
    unpublished: bool,
    had_write_err: bool,
    started_all_frozen: bool,
    freeze_logs: u8,
    /// Split-phase snapshot taken under `known.lock()` before acquiring the sidecar flock.
    pub_snap: Option<(PageSet, [u64; 2], u64)>,
}

impl ModelServe {
    fn open(disk: Option<&PageSet>) -> Self {
        let known = disk
            .cloned()
            .unwrap_or_else(|| PageSet::empty(PROOF_MEM_LEN));
        let tier_completed = [known.tier_recordings[0], known.tier_recordings[1]];
        let started_all_frozen = known.all_tiers_frozen();
        Self {
            known,
            tier_completed,
            local_tier_completed: [0; 2],
            published_tier_completed: [0; 2],
            dirty_version: 0,
            published_version: 0,
            in_flight: 0,
            unpublished: false,
            had_write_err: false,
            started_all_frozen,
            freeze_logs: 0,
            pub_snap: None,
        }
    }

    fn min_tier_completed(&self) -> u64 {
        self.tier_completed[0].min(self.tier_completed[1])
    }

    fn has_unpublished_changes(&self) -> bool {
        self.dirty_version > self.published_version
    }

    fn admit(&mut self) -> bool {
        let prev = self.in_flight;
        self.in_flight += 1;
        if self.min_tier_completed() + prev >= RECORDING_CLONES {
            self.in_flight -= 1;
            return false;
        }
        true
    }

    fn finish_recording(&mut self, observed: &PageSet, c0: bool, c1: bool) {
        let covered = expand_covered(c0, c1);
        let locally_frozen = self.known.frozen_tiers();
        let was_all_frozen = self.known.all_tiers_frozen();
        let (added, mut changed) = self
            .known
            .union_respecting_frozen(observed, &locally_frozen);
        if !observed.is_empty() || !self.known.is_empty() {
            for (tier, &was_covered) in covered.iter().enumerate() {
                if was_covered && self.known.tier_recordings[tier] < RECORDING_CLONES {
                    if tier == 0 {
                        self.local_tier_completed[0] += 1;
                        let count = (self.tier_completed[0] + 1).min(RECORDING_CLONES);
                        self.tier_completed[0] = count;
                        if count > self.known.tier_recordings[0] {
                            self.known.tier_recordings[0] = count;
                            changed = true;
                        }
                    } else if tier == 1 {
                        self.local_tier_completed[1] += 1;
                        let count = (self.tier_completed[1] + 1).min(RECORDING_CLONES);
                        self.tier_completed[1] = count;
                        if count > self.known.tier_recordings[1] {
                            self.known.tier_recordings[1] = count;
                            changed = true;
                        }
                    } else {
                        // Mirror tier 1 for the remaining tiers.
                        let count = self.tier_completed[1].min(RECORDING_CLONES);
                        if count > self.known.tier_recordings[tier] {
                            self.known.tier_recordings[tier] = count;
                            changed = true;
                        }
                    }
                }
            }
            if !was_all_frozen && self.known.all_tiers_frozen() {
                self.freeze_logs += 1;
            }
        }
        self.in_flight = self.in_flight.saturating_sub(1);
        if added > 0 || changed {
            self.dirty_version += 1;
        }
    }

    fn start_publish(&mut self) {
        assert!(self.pub_snap.is_none());
        self.pub_snap = Some((
            self.known.clone(),
            self.local_tier_completed,
            self.dirty_version,
        ));
    }

    fn finish_publish(
        &mut self,
        disk: &mut Option<PageSet>,
        superseded: bool,
        outcome: PubOutcome,
    ) -> bool {
        let (merged, local, dirty_version) = self.pub_snap.take().expect("publish in flight");
        if matches!(outcome, PubOutcome::Contended) {
            self.unpublished = true;
            return false;
        }
        let on_disk = if superseded { None } else { disk.clone() };
        let published = self.published_tier_completed;
        let out = if let Some(d) = on_disk.as_ref() {
            let disk_frozen = d.frozen_tiers();
            let mut out = d.clone();
            out.union_respecting_frozen(&merged, &disk_frozen);
            let t0 = d.tier_recordings[0]
                .saturating_add(local[0].saturating_sub(published[0]))
                .min(RECORDING_CLONES);
            let t1 = d.tier_recordings[1]
                .saturating_add(local[1].saturating_sub(published[1]))
                .min(RECORDING_CLONES);
            out.tier_recordings = expand_tiers(t0, t1);
            out
        } else {
            let mut out = merged;
            let t0 = out.tier_recordings[0]
                .max(local[0].saturating_sub(published[0]))
                .min(RECORDING_CLONES);
            let t1 = out.tier_recordings[1]
                .max(local[1].saturating_sub(published[1]))
                .min(RECORDING_CLONES);
            out.tier_recordings = expand_tiers(t0, t1);
            out
        };
        let changed = match on_disk.as_ref() {
            Some(d) => d != &out,
            None => !out.is_empty(),
        };
        let persisted = changed && !superseded;
        let write_ok = match outcome {
            PubOutcome::Ok => {
                if persisted {
                    *disk = Some(out.clone());
                }
                true
            }
            PubOutcome::WriteErr => !persisted,
            PubOutcome::Contended => unreachable!(),
        };
        if write_ok && !superseded {
            self.published_tier_completed[0] = self.published_tier_completed[0].max(local[0]);
            self.published_tier_completed[1] = self.published_tier_completed[1].max(local[1]);
            self.published_version = self.published_version.max(dirty_version);
            if !self.has_unpublished_changes() {
                self.had_write_err = false;
            }
        } else if !write_ok {
            self.had_write_err = true;
        }
        self.unpublished = false;
        let reconcile_target = if superseded {
            None
        } else if write_ok {
            Some(&out)
        } else {
            on_disk.as_ref()
        };
        if let Some(target) = reconcile_target {
            let was_all_frozen = self.known.all_tiers_frozen();
            self.known.sync_from_published(target);
            self.tier_completed[0] = self.tier_completed[0].max(self.known.tier_recordings[0]);
            self.tier_completed[1] = self.tier_completed[1].max(self.known.tier_recordings[1]);
            if !was_all_frozen && self.known.all_tiers_frozen() {
                self.freeze_logs += 1;
            }
        }
        !write_ok
    }

    fn key(&self) -> ServeKey {
        ServeKey {
            stamps: [
                stamp_of(&self.known, 0).unwrap_or(0),
                stamp_of(&self.known, 1).unwrap_or(0),
            ],
            tier_completed: self.tier_completed,
            local_tier_completed: self.local_tier_completed,
            published_tier_completed: self.published_tier_completed,
            dirty: self.has_unpublished_changes(),
            in_flight: self.in_flight,
            unpublished: self.unpublished,
            had_write_err: self.had_write_err,
            freeze_logs: self.freeze_logs,
            pub_snap: self.pub_snap.as_ref().map(|(m, l, dv)| SnapKey {
                stamps: [stamp_of(m, 0).unwrap_or(0), stamp_of(m, 1).unwrap_or(0)],
                counts: [m.tier_recordings[0], m.tier_recordings[1]],
                local: *l,
                matches_dirty: *dv == self.dirty_version,
            }),
        }
    }
}

#[derive(PartialEq, Eq, Hash)]
struct SnapKey {
    stamps: [FirstTouch; 2],
    counts: [u64; 2],
    local: [u64; 2],
    matches_dirty: bool,
}

#[derive(PartialEq, Eq, Hash)]
struct ServeKey {
    stamps: [FirstTouch; 2],
    tier_completed: [u64; 2],
    local_tier_completed: [u64; 2],
    published_tier_completed: [u64; 2],
    dirty: bool,
    in_flight: u64,
    unpublished: bool,
    had_write_err: bool,
    freeze_logs: u8,
    pub_snap: Option<SnapKey>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PubOutcome {
    Ok,
    WriteErr,
    Contended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CloneObs {
    /// Short clone covering tier 0 only, faulting granule 0 in tier 0.
    ShortG0,
    /// Full-window clone covering all tiers, faulting granule 0 in tier 0 and granule 1 in tier 1.
    FullBoth,
    /// Short clone touching granule 1 at tier 0 (cross-tier stamp promotion candidate).
    ShortPromoteG1,
    /// Zero-miss full-window clone (tests empty-on-empty vs empty-on-populated).
    FullEmpty,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProtoEvent {
    Admit(usize),
    FinishClone(usize, CloneObs),
    StartPublish(usize),
    FinishPublish(usize, PubOutcome),
    Supersede,
}

#[derive(Clone, Copy, Debug)]
struct ProtoBound {
    name: &'static str,
    initial_disk: Option<([FirstTouch; 2], [u64; 2])>,
    finishes_left: [u8; 2],
    max_in_flight: u64,
    obs: &'static [CloneObs],
    errors_left: u8,
    contends_left: u8,
    supersedes_left: u8,
}

#[derive(Clone, Debug)]
struct ProtoWorld {
    serves: [ModelServe; 2],
    disk: Option<PageSet>,
    /// Frozen-tier snapshots recorded the first moment each tier freezes on disk; every future
    /// disk state must match these snapshots verbatim for frozen tiers (I1).
    frozen_disk_stamps: [Option<[Option<FirstTouch>; 2]>; 2],
    superseded: bool,
    /// Budgets keeping the DFS finite while covering all multi-serve/error/contention/supersede
    /// interleavings.
    finishes_left: [u8; 2],
    max_in_flight: u64,
    obs: &'static [CloneObs],
    errors_left: u8,
    contends_left: u8,
    supersedes_left: u8,
}

impl ProtoWorld {
    fn from_bound(bound: ProtoBound) -> Self {
        let disk = bound.initial_disk.map(|(stamps, counts)| {
            pageset_from_stamps(stamps, expand_tiers(counts[0], counts[1]))
        });
        // Serve 0 opens seeing initial_disk; Serve 1 opens before it (stale) when disk is
        // pre-seeded, exercising stale-serve reconciliation from the first step.
        let serve0 = ModelServe::open(disk.as_ref());
        let serve1 = ModelServe::open(None);
        Self {
            serves: [serve0, serve1],
            disk,
            frozen_disk_stamps: [None, None],
            superseded: false,
            finishes_left: bound.finishes_left,
            max_in_flight: bound.max_in_flight,
            obs: bound.obs,
            errors_left: bound.errors_left,
            contends_left: bound.contends_left,
            supersedes_left: bound.supersedes_left,
        }
    }

    fn key(&self) -> impl Eq + std::hash::Hash {
        let disk_key = self.disk.as_ref().map(|d| {
            (
                [stamp_of(d, 0).unwrap_or(0), stamp_of(d, 1).unwrap_or(0)],
                [d.tier_recordings[0], d.tier_recordings[1]],
            )
        });
        (
            self.serves[0].key(),
            self.serves[1].key(),
            disk_key,
            self.superseded,
            self.finishes_left,
            self.errors_left,
            self.contends_left,
            self.supersedes_left,
        )
    }

    fn enabled(&self) -> Vec<ProtoEvent> {
        let mut evs = Vec::new();
        for s in 0..2 {
            if self.serves[s].in_flight < self.max_in_flight && self.finishes_left[s] > 0 {
                evs.push(ProtoEvent::Admit(s));
            }
            if self.serves[s].in_flight > 0 && self.finishes_left[s] > 0 {
                for &obs in self.obs {
                    evs.push(ProtoEvent::FinishClone(s, obs));
                }
            }
            if self.serves[s].pub_snap.is_none() {
                let stale_vs_disk = self
                    .disk
                    .as_ref()
                    .is_some_and(|d| d != &self.serves[s].known);
                if self.serves[s].has_unpublished_changes()
                    || self.serves[s].unpublished
                    || stale_vs_disk
                {
                    evs.push(ProtoEvent::StartPublish(s));
                }
            } else {
                evs.push(ProtoEvent::FinishPublish(s, PubOutcome::Ok));
                if self.errors_left > 0 {
                    evs.push(ProtoEvent::FinishPublish(s, PubOutcome::WriteErr));
                }
                if self.contends_left > 0 {
                    evs.push(ProtoEvent::FinishPublish(s, PubOutcome::Contended));
                }
            }
        }
        if !self.superseded && self.supersedes_left > 0 && self.disk.is_some() {
            evs.push(ProtoEvent::Supersede);
        }
        evs
    }

    fn apply_and_check(&mut self, ev: ProtoEvent) -> std::result::Result<(), String> {
        let prev_disk = self.disk.clone();
        let prev_serves = self.serves.clone();

        match ev {
            ProtoEvent::Admit(s) => {
                let prev_in_flight = self.serves[s].in_flight;
                let expected =
                    self.serves[s].min_tier_completed() + prev_in_flight < RECORDING_CLONES;
                let admitted = self.serves[s].admit();
                if admitted != expected {
                    return Err(format!(
                        "I6: admit returned {admitted}, expected {expected}"
                    ));
                }
            }
            ProtoEvent::FinishClone(s, obs) => {
                self.finishes_left[s] -= 1;
                // Serve 0 and Serve 1 use distinct stamps within each tier so frozen-tier stamp
                // immutability catches any cross-serve overwrite.
                let t0_stamp = if s == 0 { 1 } else { 2 };
                let t1_stamp = if s == 0 { 6 } else { 7 };
                let (observed, c0, c1) = match obs {
                    CloneObs::ShortG0 => {
                        (pageset_from_stamps([t0_stamp, 0], [0; TIERS]), true, false)
                    }
                    CloneObs::FullBoth => (
                        pageset_from_stamps([t0_stamp, t1_stamp], [0; TIERS]),
                        true,
                        true,
                    ),
                    CloneObs::ShortPromoteG1 => {
                        (pageset_from_stamps([0, t0_stamp], [0; TIERS]), true, false)
                    }
                    CloneObs::FullEmpty => (PageSet::empty(PROOF_MEM_LEN), true, true),
                };
                self.serves[s].finish_recording(&observed, c0, c1);
            }
            ProtoEvent::StartPublish(s) => {
                self.serves[s].start_publish();
            }
            ProtoEvent::FinishPublish(s, outcome) => {
                if outcome == PubOutcome::WriteErr {
                    self.errors_left -= 1;
                }
                if outcome == PubOutcome::Contended {
                    self.contends_left -= 1;
                }
                let had_snap_dirty = self.serves[s].pub_snap.as_ref().unwrap().2;
                let was_concurrent_mutation = had_snap_dirty < self.serves[s].dirty_version;
                let write_failed =
                    self.serves[s].finish_publish(&mut self.disk, self.superseded, outcome);

                // Transition-specific invariants:
                // I4: Failed write must not alter disk, advance published counters, freeze an
                // open tier, or drop a concurrent clone's open-tier granule.
                if write_failed {
                    if self.disk != prev_disk {
                        return Err("I4: WriteErr modified disk".into());
                    }
                    if self.serves[s].published_tier_completed
                        != prev_serves[s].published_tier_completed
                    {
                        return Err("I4: WriteErr advanced published_tier_completed".into());
                    }
                    if self.serves[s].published_version != prev_serves[s].published_version {
                        return Err("I4: WriteErr advanced published_version".into());
                    }
                    let disk_frozen = prev_disk
                        .as_ref()
                        .map(PageSet::frozen_tiers)
                        .unwrap_or([false; TIERS]);
                    for t in 0..2 {
                        let was_frozen =
                            prev_serves[s].tier_completed[t] >= RECORDING_CLONES || disk_frozen[t];
                        if !was_frozen && self.serves[s].tier_completed[t] >= RECORDING_CLONES {
                            return Err(format!("I4: WriteErr froze open tier {t} locally"));
                        }
                    }
                    for g in 0..2 {
                        if let Some(st) = stamp_of(&prev_serves[s].known, g) {
                            if !disk_frozen[tier_of(st)]
                                && stamp_of(&self.serves[s].known, g).is_none()
                            {
                                return Err(format!(
                                    "I4: WriteErr dropped open-tier granule {g} (stamp {st})"
                                ));
                            }
                        }
                    }
                }
                // I5: Clean non-superseded publish without concurrent mutations clears dirty.
                if outcome == PubOutcome::Ok && !self.superseded && !was_concurrent_mutation {
                    if self.serves[s].has_unpublished_changes() {
                        return Err(
                            "I5: clean publish left dirty_version > published_version".into()
                        );
                    }
                    if self.serves[s].local_tier_completed
                        != self.serves[s].published_tier_completed
                    {
                        return Err("I5: clean publish left unpublished tier counts".into());
                    }
                }
                // I7: Superseded publish must not alter disk, published counters, or known.
                if self.superseded && outcome != PubOutcome::Contended {
                    if self.disk != prev_disk {
                        return Err("I7: superseded publish modified disk".into());
                    }
                    if self.serves[s].published_tier_completed
                        != prev_serves[s].published_tier_completed
                        || self.serves[s].published_version != prev_serves[s].published_version
                        || self.serves[s].known != prev_serves[s].known
                    {
                        return Err("I7: superseded publish mutated serve state".into());
                    }
                }
            }
            ProtoEvent::Supersede => {
                self.supersedes_left -= 1;
                self.superseded = true;
            }
        }

        // State invariants checked on every reachable state:
        // I1 & I2: Disk tier counts are monotonic, bounded, and frozen tiers are immutable.
        if let Some(d) = self.disk.as_ref() {
            for t in 0..2 {
                if d.tier_recordings[t] > RECORDING_CLONES {
                    return Err(format!("I2: disk tier {t} exceeded cap"));
                }
                if let Some(pd) = prev_disk.as_ref() {
                    if d.tier_recordings[t] < pd.tier_recordings[t] {
                        return Err(format!("I2: disk tier {t} count decreased"));
                    }
                }
                if d.tier_recordings[t] >= RECORDING_CLONES {
                    let tier_view = [0, 1].map(|g| {
                        stamp_of(d, g).filter(|&st| {
                            if t == 0 {
                                tier_of(st) == 0
                            } else {
                                tier_of(st) >= 1
                            }
                        })
                    });
                    match self.frozen_disk_stamps[t] {
                        None => self.frozen_disk_stamps[t] = Some(tier_view),
                        Some(expected) if expected != tier_view => {
                            return Err(format!(
                                "I1: frozen disk tier {t} mutated from {expected:?} to {tier_view:?}"
                            ));
                        }
                        Some(_) => {}
                    }
                }
            }
        } else if prev_disk.is_some() {
            return Err("I2: disk disappeared".into());
        }

        for (s, serve) in self.serves.iter().enumerate() {
            // I3: Per-serve count conservation and consistency.
            for t in 0..2 {
                if serve.published_tier_completed[t] > serve.local_tier_completed[t] {
                    return Err(format!("I3: serve {s} published > local on tier {t}"));
                }
                if serve.tier_completed[t] > RECORDING_CLONES {
                    return Err(format!("I3: serve {s} tier_completed[{t}] exceeded cap"));
                }
                if serve.tier_completed[t] != serve.known.tier_recordings[t] {
                    return Err(format!(
                        "I3: serve {s} tier_completed[{t}] diverged from known.tier_recordings"
                    ));
                }
            }
            if serve.published_version > serve.dirty_version {
                return Err(format!("I3: serve {s} published_version > dirty_version"));
            }
            // I5: Any unpublished local tier count must keep dirty_version > published_version.
            if (0..2).any(|t| serve.local_tier_completed[t] > serve.published_tier_completed[t])
                && !serve.has_unpublished_changes()
            {
                return Err(format!(
                    "I5: serve {s} has unpublished local tier count without dirty flag"
                ));
            }
            // I6: In-flight slots never exceed RECORDING_CLONES.
            if serve.in_flight > RECORDING_CLONES {
                return Err(format!("I6: serve {s} in_flight exceeded cap"));
            }
            // I8: Freeze log emitted at most once, and iff the serve transitioned to all-frozen.
            let want_logs = u8::from(!serve.started_all_frozen && serve.known.all_tiers_frozen());
            if serve.freeze_logs != want_logs {
                return Err(format!(
                    "I8: serve {s} freeze_logs={} != expected {want_logs}",
                    serve.freeze_logs
                ));
            }
        }

        Ok(())
    }
}

struct ExplorationStats {
    states: usize,
    transitions: usize,
    saw_both_frozen: bool,
    saw_remote_freeze_log: bool,
    saw_write_err_recovery: bool,
    saw_contended_retry: bool,
    saw_superseded_refusal: bool,
}

fn explore_protocol(bound: ProtoBound) -> ExplorationStats {
    let mut seen = HashSet::new();
    let start = ProtoWorld::from_bound(bound);
    seen.insert(start.key());
    let mut path: Vec<ProtoEvent> = Vec::new();
    let mut stack = vec![(start.clone(), start.enabled().into_iter())];
    let mut stats = ExplorationStats {
        states: 0,
        transitions: 0,
        saw_both_frozen: false,
        saw_remote_freeze_log: false,
        saw_write_err_recovery: false,
        saw_contended_retry: false,
        saw_superseded_refusal: false,
    };

    while let Some((at, todo)) = stack.last_mut() {
        let Some(ev) = todo.next() else {
            stack.pop();
            path.pop();
            continue;
        };
        let mut next = at.clone();
        if let Err(broken) = next.apply_and_check(ev) {
            panic!(
                "{}: invariant violated: {broken}, after path={path:?} ev={ev:?}",
                bound.name
            );
        }
        stats.transitions += 1;
        if next.disk.as_ref().is_some_and(|d| d.all_tiers_frozen()) {
            stats.saw_both_frozen = true;
        }
        if matches!(ev, ProtoEvent::FinishPublish(s, _) if next.serves[s].freeze_logs == 1 && at.serves[s].freeze_logs == 0)
        {
            stats.saw_remote_freeze_log = true;
        }
        if matches!(
            ev,
            ProtoEvent::FinishPublish(s, PubOutcome::Ok)
                if !at.superseded
                    && at.serves[s].had_write_err
                    && at.serves[s].has_unpublished_changes()
                    && !next.serves[s].has_unpublished_changes()
        ) {
            stats.saw_write_err_recovery = true;
        }
        if matches!(ev, ProtoEvent::FinishPublish(s, PubOutcome::Ok) if at.serves[s].unpublished && !next.serves[s].unpublished)
        {
            stats.saw_contended_retry = true;
        }
        if matches!(ev, ProtoEvent::FinishPublish(_, PubOutcome::Ok) if at.superseded) {
            stats.saw_superseded_refusal = true;
        }
        if seen.insert(next.key()) {
            assert!(
                seen.len() < 300_000,
                "{}: protocol search exceeded state cap ({} states)",
                bound.name,
                seen.len()
            );
            let next_todo = next.enabled().into_iter();
            path.push(ev);
            stack.push((next, next_todo));
        }
    }
    stats.states = seen.len();
    stats
}

/// Exhaustively explore the split-phase two-serve working-set protocol state space across
/// four complete bounded scenarios covering cold-start freeze, mid-write errors with
/// concurrent clones and cross-tier promotion, flock contention with concurrent admission
/// slots, and snapshot supersession. Every reachable interleaving is checked against
/// invariants I1-I8 with zero truncation.
#[test]
fn prove_multi_serve_protocol_exhaustively() {
    // Scenario 1: Cold start from empty disk through partial tier-0 freeze and full freeze
    // across two serves with short, full, and zero-miss clones.
    let cold = explore_protocol(ProtoBound {
        name: "cold-start-freeze",
        initial_disk: None,
        finishes_left: [3, 2],
        max_in_flight: 1,
        obs: &[CloneObs::ShortG0, CloneObs::FullBoth, CloneObs::FullEmpty],
        errors_left: 0,
        contends_left: 0,
        supersedes_left: 0,
    });
    assert!(cold.states >= 500, "cold states={}", cold.states);
    assert!(
        cold.saw_both_frozen,
        "cold search never reached full freeze"
    );
    assert!(
        cold.saw_remote_freeze_log,
        "cold search never exercised remote-freeze log transition"
    );

    // Scenario 2: Pre-seeded disk at count 2/4 (serve 0 current, serve 1 stale) with mid-write
    // concurrent clone finishes, cross-tier stamp promotion, write errors, and recovery.
    let write_err = explore_protocol(ProtoBound {
        name: "mid-write-errors",
        initial_disk: Some(([1, 6], [2, 2])),
        finishes_left: [2, 2],
        max_in_flight: 1,
        obs: &[
            CloneObs::ShortG0,
            CloneObs::FullBoth,
            CloneObs::ShortPromoteG1,
        ],
        errors_left: 1,
        contends_left: 0,
        supersedes_left: 0,
    });
    assert!(
        write_err.states >= 1_000,
        "write_err states={}",
        write_err.states
    );
    assert!(write_err.saw_both_frozen);
    assert!(write_err.saw_remote_freeze_log);
    assert!(
        write_err.saw_write_err_recovery,
        "write_err search never exercised recovery after write error"
    );

    // Scenario 3: Flock contention (EWOULDBLOCK) and retry with multiple in-flight slots per
    // serve.
    let contend = explore_protocol(ProtoBound {
        name: "flock-contention",
        initial_disk: Some(([1, 6], [2, 2])),
        finishes_left: [2, 1],
        max_in_flight: 2,
        obs: &[CloneObs::ShortG0, CloneObs::FullBoth],
        errors_left: 0,
        contends_left: 1,
        supersedes_left: 0,
    });
    assert!(contend.states >= 500, "contend states={}", contend.states);
    assert!(
        contend.saw_contended_retry,
        "contend search never exercised retry after flock contention"
    );

    // Scenario 4: Snapshot supersession at any point (before publish, mid-publish, after write
    // error) across two serves.
    let superseded = explore_protocol(ProtoBound {
        name: "supersession-isolation",
        initial_disk: Some(([1, 6], [2, 2])),
        finishes_left: [2, 1],
        max_in_flight: 1,
        obs: &[CloneObs::ShortG0, CloneObs::FullBoth],
        errors_left: 1,
        contends_left: 0,
        supersedes_left: 1,
    });
    assert!(
        superseded.states >= 500,
        "superseded states={}",
        superseded.states
    );
    assert!(
        superseded.saw_superseded_refusal,
        "superseded search never exercised superseded publish refusal"
    );

    println!(
        "exhaustive proofs complete: cold={} states ({} transitions), write_err={} ({}), contend={} ({}), superseded={} ({})",
        cold.states,
        cold.transitions,
        write_err.states,
        write_err.transitions,
        contend.states,
        contend.transitions,
        superseded.states,
        superseded.transitions,
    );
}

/// Deterministic PRNG (SplitMix64) for reproducible fuzzing without external crates.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }

    fn chance(&mut self, num: usize, den: usize) -> bool {
        self.next_range(den) < num
    }
}

/// Deterministic PRNG fuzzing directly against real `WorkingSetStore` instances, real
/// `WorkingSetPersistence` workers, real `flock` contention, injected mid-write concurrent
/// clones and I/O errors, cross-key isolation, and binary v4 sidecar serialization on disk.
#[test]
fn fuzz_real_working_set_stores_deterministically() {
    let mut rng = SplitMix64(0xFC00_2574_DEAD_BEEF);

    // Run 24 independent seeded worlds so we hit fresh-empty, partial-freeze, full-freeze,
    // mid-write failure, lock contention, async persistence recovery, and supersession phases
    // repeatedly.
    for world in 0..24u64 {
        let dir = tempfile::tempdir().unwrap();
        let mem = dir.path().join("memory.bin");
        let config = dir.path().join("config.json");
        let lock = dir.path().join("snapshot.lock");
        let mem_len = 16 * GRANULE;
        std::fs::write(&mem, vec![0u8; mem_len as usize]).unwrap();
        std::fs::write(&config, format!(r#"{{"world":{world}}}"#)).unwrap();

        let primary_key = if world % 2 == 0 {
            WorkingSetKey::UNKEYED
        } else {
            WorkingSetKey::parse("start-rate").unwrap()
        };
        let other_key = WorkingSetKey::parse("other-workload").unwrap();

        let stores: Vec<Arc<WorkingSetStore>> = (0..3)
            .map(|_| {
                Arc::new(
                    WorkingSetStore::open(&mem, mem_len, &config, &lock, &primary_key).unwrap(),
                )
            })
            .collect();
        let isolated = WorkingSetStore::open(&mem, mem_len, &config, &lock, &other_key).unwrap();
        let persistence = WorkingSetPersistence::new(Arc::clone(&stores[0])).unwrap();

        // Track frozen-tier snapshots once each tier reaches RECORDING_CLONES on disk.
        let mut frozen_disk_tiers: [Option<HashMap<u64, FirstTouch>>; TIERS] =
            std::array::from_fn(|_| None);
        let mut prev_disk_counts = [0u64; TIERS];
        let mut superseded = false;
        let mut disk_at_supersede: Option<Vec<u8>> = None;

        // Track active admitted recorders per store so in_flight stays exact.
        let mut active: [Vec<PageSet>; 3] = [Vec::new(), Vec::new(), Vec::new()];

        let steps = 140usize;
        for step in 0..steps {
            let s = rng.next_range(stores.len());
            let action = rng.next_range(100);

            if !superseded && step == steps - 15 {
                // Supersede the snapshot generation near the end of each world and verify
                // remaining steps never write to disk.
                persistence.drain(Duration::from_secs(5));
                disk_at_supersede = std::fs::read(stores[0].sidecar_path()).ok();
                std::fs::write(&config, format!(r#"{{"world":{world},"gen":2}}"#)).unwrap();
                superseded = true;
            }

            if action < 28 {
                // Admit a recorder.
                let min_c = stores[s].min_tier_completed();
                let cur_in_flight = stores[s].in_flight.load(SeqCst);
                let expected_admit = min_c + cur_in_flight < RECORDING_CLONES;
                match stores[s].admit_recorder() {
                    Some(rec) => {
                        assert!(
                            expected_admit,
                            "world {world} step {step}: admitted past bound"
                        );
                        active[s].push(rec);
                    }
                    None => {
                        assert!(
                            !expected_admit,
                            "world {world} step {step}: rejected below bound"
                        );
                    }
                }
            } else if action < 60 && !active[s].is_empty() {
                // Finish one active recorder with random faults and random elapsed duration.
                let idx = rng.next_range(active[s].len());
                let mut rec = active[s].swap_remove(idx);
                let n_faults = rng.next_range(5);
                for _ in 0..n_faults {
                    let g = rng.next_range(16) as u64;
                    let stamp = match rng.next_range(6) {
                        0 => 1 + (rng.next_range(5) as FirstTouch),
                        1 => 6 + (rng.next_range(5) as FirstTouch),
                        2 => 11 + (rng.next_range(10) as FirstTouch),
                        3 => 21 + (rng.next_range(20) as FirstTouch),
                        4 => 41 + (rng.next_range(40) as FirstTouch),
                        _ => 3000,
                    };
                    rec.insert_range_at(g * GRANULE, GRANULE, stamp);
                }
                let completed = rng.chance(1, 3);
                let elapsed_ms = [0u64, 450, 500, 999, 1000, 1999, 2000, 4500][rng.next_range(8)];
                let covered = covered_tiers(Duration::from_millis(elapsed_ms), completed);

                if s == 0 && rng.chance(1, 2) {
                    persistence.finish("fuzz-async", rec, covered);
                    assert!(persistence.drain(Duration::from_secs(5)));
                } else {
                    stores[s].finish_recording(&rec, covered);
                }
            } else if action < 82 {
                // Synchronous publish with optional mid-write concurrent clone and optional write error.
                let inject_err = rng.chance(1, 3);
                let inject_concurrent = rng.chance(1, 2);
                let store_ref = Arc::clone(&stores[s]);
                let conc_g = rng.next_range(16) as u64;
                let conc_stamp = [1u16, 6, 15, 30, 3000][rng.next_range(5)];
                let conc_cov = covered_tiers(Duration::from_millis(1000), false);

                let prev_pub_counts: [u64; TIERS] =
                    std::array::from_fn(|t| stores[s].published_tier_completed[t].load(SeqCst));
                let prev_pub_ver = stores[s].published_version.load(SeqCst);
                let disk_before = read_set(stores[s].sidecar_path(), &stores[s].key, mem_len);

                let mut conc_admitted = false;
                let mut conc_landed_in_open_tier = false;
                let disk_frozen_before = disk_before
                    .as_ref()
                    .map(PageSet::frozen_tiers)
                    .unwrap_or([false; TIERS]);

                let res = stores[s].merge_and_persist_with(
                    &PageSet::empty(mem_len),
                    false,
                    |path, set, key, len| {
                        if inject_concurrent {
                            if let Some(mut c) = store_ref.admit_recorder() {
                                conc_admitted = true;
                                c.insert_range_at(conc_g * GRANULE, GRANULE, conc_stamp);
                                store_ref.finish_recording(&c, conc_cov);
                                let k = store_ref.known.lock().unwrap();
                                if k.contains(conc_g) {
                                    let st = k.first[conc_g as usize];
                                    conc_landed_in_open_tier = !disk_frozen_before[tier_of(st)];
                                }
                            }
                        }
                        if inject_err {
                            anyhow::bail!("fuzz injected write error");
                        }
                        write_set(path, set, key, len)
                    },
                );
                if res.is_err() {
                    let cur_pub_counts: [u64; TIERS] =
                        std::array::from_fn(|t| stores[s].published_tier_completed[t].load(SeqCst));
                    assert_eq!(
                        cur_pub_counts, prev_pub_counts,
                        "world {world} step {step}: failed write advanced published_tier_completed"
                    );
                    assert_eq!(
                        stores[s].published_version.load(SeqCst),
                        prev_pub_ver,
                        "world {world} step {step}: failed write advanced published_version"
                    );
                    // Any concurrent observation that landed in an open tier on disk must
                    // survive reconciliation after a failed write.
                    if conc_admitted && conc_landed_in_open_tier {
                        assert!(
                            stores[s].to_prefetch().contains(conc_g),
                            "world {world} step {step}: failed write dropped concurrent open-tier granule {conc_g}"
                        );
                    }
                }
            } else if action < 92 {
                // Non-blocking publish under real sidecar flock contention.
                let lock_file = File::options()
                    .create(true)
                    .read(true)
                    .write(true)
                    .truncate(false)
                    .open(stores[s].sidecar_lock_path())
                    .unwrap();
                let held = nix::fcntl::Flock::lock(lock_file, nix::fcntl::FlockArg::LockExclusive)
                    .unwrap();
                let res = stores[s].try_persist_known().unwrap();
                assert!(
                    res.is_none(),
                    "contended try_persist_known must return None"
                );
                assert!(stores[s].unpublished.load(SeqCst));
                held.unlock().unwrap();
                // Retry immediately after releasing contention.
                let _ = stores[s].try_persist_known();
            } else {
                // Re-open from disk and check v4 roundtrip + by_first_touch partition integrity.
                let fresh =
                    WorkingSetStore::open(&mem, mem_len, &config, &lock, &primary_key).unwrap();
                let prefetch = fresh.to_prefetch();
                let tiered = fresh.to_prefetch_ordered();
                let tiered_total: u64 = tiered.iter().map(PageSet::len).sum();
                assert_eq!(
                    tiered_total,
                    prefetch.len(),
                    "world {world} step {step}: by_first_touch lost or duplicated granules"
                );
            }

            // Assert cross-key isolation on disk: publishing or retrying under `primary_key`
            // must never create or write `other_key`'s sidecar.
            assert!(
                !isolated.sidecar_path().exists(),
                "world {world} step {step}: cross-key contamination wrote other workload sidecar"
            );

            // Assert disk invariants.
            if superseded {
                let now_bytes = std::fs::read(stores[0].sidecar_path()).ok();
                assert_eq!(
                    now_bytes, disk_at_supersede,
                    "world {world} step {step}: superseded generation wrote to disk"
                );
            } else if let Some(disk) = read_set(stores[0].sidecar_path(), &stores[0].key, mem_len) {
                for t in 0..TIERS {
                    assert!(
                        disk.tier_recordings[t] >= prev_disk_counts[t],
                        "world {world} step {step}: disk tier {t} count decreased"
                    );
                    assert!(
                        disk.tier_recordings[t] <= RECORDING_CLONES,
                        "world {world} step {step}: disk tier {t} count exceeded cap"
                    );
                    prev_disk_counts[t] = disk.tier_recordings[t];
                    if disk.tier_recordings[t] >= RECORDING_CLONES {
                        let mut tier_map = HashMap::new();
                        for g in 0..16u64 {
                            if disk.contains(g) {
                                let st = disk.first[g as usize];
                                if tier_of(st) == t {
                                    tier_map.insert(g, st);
                                }
                            }
                        }
                        match &frozen_disk_tiers[t] {
                            None => frozen_disk_tiers[t] = Some(tier_map),
                            Some(expected) => assert_eq!(
                                expected, &tier_map,
                                "world {world} step {step}: frozen disk tier {t} mutated"
                            ),
                        }
                    }
                }
            }

            // Assert per-store invariants.
            for (idx, store) in stores.iter().enumerate() {
                assert_eq!(
                    store.in_flight.load(SeqCst),
                    active[idx].len() as u64,
                    "world {world} step {step}: store {idx} in_flight mismatch"
                );
                let known = store.known.lock().unwrap();
                for t in 0..TIERS {
                    let tc = store.tier_completed[t].load(SeqCst);
                    let lc = store.local_tier_completed[t].load(SeqCst);
                    let pc = store.published_tier_completed[t].load(SeqCst);
                    assert_eq!(
                        tc, known.tier_recordings[t],
                        "world {world} step {step}: store {idx} tier_completed[{t}] diverged"
                    );
                    assert!(
                        pc <= lc,
                        "world {world} step {step}: store {idx} published > local on tier {t}"
                    );
                    if lc > pc {
                        assert!(
                            store.has_unpublished_changes(),
                            "world {world} step {step}: store {idx} unpublished count missing dirty flag"
                        );
                    }
                }
                assert!(
                    store.published_version.load(SeqCst) <= store.dirty_version.load(SeqCst),
                    "world {world} step {step}: store {idx} published_version > dirty_version"
                );
            }
        }

        // Clean up active recorders before dropping, and reopen `other_key` from disk to
        // confirm cross-key isolation end-to-end.
        persistence.drain(Duration::from_secs(5));
        let reopened_other =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &other_key).unwrap();
        assert!(
            reopened_other.to_prefetch().is_empty(),
            "world {world}: reopened other_key loaded pages from primary_key"
        );
        for (idx, mut recs) in active.into_iter().enumerate() {
            for rec in recs.drain(..) {
                stores[idx].finish_recording(&rec, [false; TIERS]);
            }
        }
    }
}
