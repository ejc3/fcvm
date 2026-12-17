//! Formal state-machine proofs (exhaustive DFS) and deterministic concurrency
//! fuzzing for sharded `lruvec` locking in Linux `mm/` (both MGLRU and classic
//! LRU, including memcg reparenting, lockless page-table walks, compound folio
//! splitting, per-shard eviction, and MGLRU enable/disable state switches).
//!
//! Each actor executes the exact multi-step atomic protocol of the C kernel
//! patch, yielding between every lock acquisition, lockless read, atomic CAS,
//! and lock release. Every reachable state is checked for:
//! - Deadlock freedom and strict lock-ordering discipline
//! - List membership integrity (every PG_lru evictable folio appears on
//!   exactly one list, on its constant `folio_lru_shard_idx` shard)
//! - Exact accounting conservation (`gen_nr_pages` sum across shards,
//!   non-negative per-shard `classic_zone_size`, global active/inactive/unevictable
//!   `node_lru_size` conservation)

use std::collections::{BTreeSet, HashSet};

const MAX_NR_GENS: usize = 4;
const MIN_NR_GENS: usize = 2;

const LRU_INACTIVE: usize = 0;
const LRU_ACTIVE: usize = 1;
const LRU_UNEVICTABLE: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum LockId {
    Objcg,
    Shard { memcg: usize, shard: usize },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Shard {
    locked_by: Option<usize>,
    classic_lists: [Vec<usize>; 2],
    gen_lists: [Vec<usize>; MAX_NR_GENS],
    gen_nr_pages: [i64; MAX_NR_GENS],
    classic_zone_size: [i64; 3],
}

impl Shard {
    fn new() -> Self {
        Self {
            locked_by: None,
            classic_lists: [Vec::new(), Vec::new()],
            gen_lists: [Vec::new(), Vec::new(), Vec::new(), Vec::new()],
            gen_nr_pages: [0; MAX_NR_GENS],
            classic_zone_size: [0; 3],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Lruvec {
    max_seq: u32,
    min_seq: u32,
    mglru_enabled: bool,
    dying: bool,
    parent: Option<usize>,
    shards: Vec<Shard>,
}

impl Lruvec {
    fn new(nr_shards: usize, mglru_enabled: bool, parent: Option<usize>) -> Self {
        Self {
            max_seq: (MIN_NR_GENS + 1) as u32,
            min_seq: 0,
            mglru_enabled,
            dying: false,
            parent,
            shards: (0..nr_shards).map(|_| Shard::new()).collect(),
        }
    }

    fn is_active_gen(&self, gen: usize) -> bool {
        let g_max = (self.max_seq as usize) % MAX_NR_GENS;
        let g_prev = ((self.max_seq - 1) as usize) % MAX_NR_GENS;
        gen == g_max || gen == g_prev
    }

    fn nr_gens(&self) -> usize {
        (self.max_seq - self.min_seq + 1) as usize
    }

    fn total_gen_nr_pages(&self, gen: usize) -> i64 {
        self.shards.iter().map(|s| s.gen_nr_pages[gen]).sum()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Folio {
    /// Constant shard index derived from `folio_pfn >> MAX_PAGE_ORDER`.
    shard_idx: usize,
    nr_pages: i64,
    refcount: u32,
    exists: bool,
    flag_lru: bool,
    flag_active: bool,
    flag_unevictable: bool,
    /// -1 when not on MGLRU, 0..MAX_NR_GENS-1 when on MGLRU.
    lru_gen: i8,
    /// Pointer to objcg (all folios in a child cgroup share one objcg whose
    /// `memcg` flips atomically during reparenting).
    objcg: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Actor {
    /// `folio_batch_move_lru` -> `lru_add`
    AddLru {
        folio: usize,
        pc: u8,
        observed_memcg: usize,
    },
    /// `folios_put_refs` -> `__page_cache_release`
    PutRelease {
        folio: usize,
        pc: u8,
        observed_memcg: usize,
    },
    /// `folio_isolate_lru` + `move_folios_to_lru`
    IsolatePutback {
        folio: usize,
        pc: u8,
        observed_memcg: usize,
        isolated: bool,
    },
    /// `__folio_split` -> `lru_add_split_folio`
    SplitCompound {
        head: usize,
        tail: usize,
        pc: u8,
        observed_memcg: usize,
    },
    /// Lockless `folio_update_gen` + `reset_batch_size` (locks shard 0 only!)
    WalkAndReset {
        folio: usize,
        walk_memcg: usize,
        pc: u8,
        live_memcg: usize,
        delta: [i64; MAX_NR_GENS],
    },
    /// `inc_max_seq` (locks all shards in ascending order)
    IncMaxSeq {
        memcg: usize,
        pc: u8,
        next_shard: usize,
    },
    /// `evict_folios`: scans shards one at a time, then lock-all `try_to_inc_min_seq`
    EvictFolios {
        memcg: usize,
        pc: u8,
        cur_shard: usize,
        isolated_folios: Vec<usize>,
        putback_memcg: usize,
    },
    /// `memcg_reparent_objcgs`: `objcg_lock` -> child shards 0..N -> parent shards 0..N
    Reparent {
        child: usize,
        parent: usize,
        objcg: usize,
        pc: u8,
        next_shard: usize,
    },
    /// `lru_gen_change_state`: locks all shards 0..N, switches MGLRU <-> classic
    ChangeState {
        memcg: usize,
        target_enabled: bool,
        pc: u8,
        next_shard: usize,
    },
}

impl Actor {
    fn is_done(&self) -> bool {
        matches!(
            self,
            Actor::AddLru { pc: 255, .. }
                | Actor::PutRelease { pc: 255, .. }
                | Actor::IsolatePutback { pc: 255, .. }
                | Actor::SplitCompound { pc: 255, .. }
                | Actor::WalkAndReset { pc: 255, .. }
                | Actor::IncMaxSeq { pc: 255, .. }
                | Actor::EvictFolios { pc: 255, .. }
                | Actor::Reparent { pc: 255, .. }
                | Actor::ChangeState { pc: 255, .. }
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Model {
    nr_shards: usize,
    lruvecs: Vec<Lruvec>,
    objcg_lock: Option<usize>,
    /// Maps objcg id -> current owning memcg id (atomically flipped on reparent).
    objcg_memcg: Vec<usize>,
    folios: Vec<Folio>,
    node_lru_size: [i64; 3],
    actors: Vec<Actor>,
    /// Per-actor ordered list of currently held locks (for strict lock-order proof).
    held_locks: Vec<Vec<LockId>>,
    /// Fault injection flag for negative self-tests.
    bug_reparent_skip_shard1: bool,
}

impl Model {
    fn new(
        nr_shards: usize,
        lruvecs: Vec<Lruvec>,
        objcg_memcg: Vec<usize>,
        folios: Vec<Folio>,
        actors: Vec<Actor>,
    ) -> Self {
        let n_actors = actors.len();
        Self {
            nr_shards,
            lruvecs,
            objcg_lock: None,
            objcg_memcg,
            folios,
            node_lru_size: [0; 3],
            actors,
            held_locks: vec![Vec::new(); n_actors],
            bug_reparent_skip_shard1: false,
        }
    }

    fn folio_memcg(&self, f: usize) -> usize {
        self.objcg_memcg[self.folios[f].objcg]
    }

    fn lock_rank(&self, lock: LockId) -> (u8, usize, usize) {
        // Strict total order:
        // 0: objcg_lock
        // 1: child lruvec (higher memcg id = deeper in cgroup tree) shards 0..N-1
        //    parent lruvec (lower memcg id = shallower) shards 0..N-1
        // Note: memcg 0 is root/parent, memcg 1 is child, memcg 2 is grandchild.
        // Reparent always locks child (larger id) before parent (smaller id).
        match lock {
            LockId::Objcg => (0, 0, 0),
            LockId::Shard { memcg, shard } => (1, usize::MAX - memcg, shard),
        }
    }

    fn try_lock(&mut self, actor_id: usize, lock: LockId, single_shard_only: bool) -> bool {
        match lock {
            LockId::Objcg => {
                if self.objcg_lock.is_some() {
                    return false;
                }
            }
            LockId::Shard { memcg, shard } => {
                if self.lruvecs[memcg].shards[shard].locked_by.is_some() {
                    return false;
                }
            }
        }

        // Enforce strict lock-ordering discipline on EVERY lock acquisition.
        if single_shard_only {
            assert!(
                self.held_locks[actor_id].is_empty(),
                "single-shard actor {actor_id} attempted to hold two locks: held={:?}, next={lock:?}",
                self.held_locks[actor_id]
            );
        } else if let Some(&last) = self.held_locks[actor_id].last() {
            assert!(
                self.lock_rank(last) < self.lock_rank(lock),
                "lock order violation by actor {actor_id}: held={last:?} (rank {:?}), next={lock:?} (rank {:?})",
                self.lock_rank(last),
                self.lock_rank(lock)
            );
        }

        match lock {
            LockId::Objcg => self.objcg_lock = Some(actor_id),
            LockId::Shard { memcg, shard } => {
                self.lruvecs[memcg].shards[shard].locked_by = Some(actor_id);
            }
        }
        self.held_locks[actor_id].push(lock);
        true
    }

    fn unlock(&mut self, actor_id: usize, lock: LockId) {
        match lock {
            LockId::Objcg => {
                assert_eq!(self.objcg_lock, Some(actor_id));
                self.objcg_lock = None;
            }
            LockId::Shard { memcg, shard } => {
                assert_eq!(self.lruvecs[memcg].shards[shard].locked_by, Some(actor_id));
                self.lruvecs[memcg].shards[shard].locked_by = None;
            }
        }
        let pos = self.held_locks[actor_id]
            .iter()
            .rposition(|l| *l == lock)
            .expect("unlocking lock not held");
        self.held_locks[actor_id].remove(pos);
    }

    fn assert_shard_locked_by(&self, actor_id: usize, memcg: usize, shard: usize) {
        assert_eq!(
            self.lruvecs[memcg].shards[shard].locked_by,
            Some(actor_id),
            "actor {actor_id} touched ({memcg}, shard {shard}) without holding its lock"
        );
    }

    fn lruvec_add_folio(&mut self, actor_id: usize, memcg: usize, f: usize) {
        let s = self.folios[f].shard_idx;
        self.assert_shard_locked_by(actor_id, memcg, s);
        let nr = self.folios[f].nr_pages;
        assert_eq!(
            self.folios[f].lru_gen, -1,
            "adding folio {f} with lru_gen != -1"
        );

        if !self.folios[f].flag_unevictable && self.lruvecs[memcg].mglru_enabled {
            let max_seq = self.lruvecs[memcg].max_seq;
            let min_seq = self.lruvecs[memcg].min_seq;
            let gen_offset = if self.folios[f].flag_active {
                MIN_NR_GENS as u32
            } else {
                MAX_NR_GENS as u32
            };
            let seq = max_seq.saturating_sub(gen_offset - 1).max(min_seq);
            let gen = (seq as usize) % MAX_NR_GENS;
            let active = self.lruvecs[memcg].is_active_gen(gen);

            self.folios[f].lru_gen = gen as i8;
            self.folios[f].flag_active = false;
            self.lruvecs[memcg].shards[s].gen_nr_pages[gen] += nr;
            self.lruvecs[memcg].shards[s].gen_lists[gen].push(f);
            self.node_lru_size[if active { LRU_ACTIVE } else { LRU_INACTIVE }] += nr;
        } else {
            let lru = if self.folios[f].flag_unevictable {
                LRU_UNEVICTABLE
            } else if self.folios[f].flag_active {
                LRU_ACTIVE
            } else {
                LRU_INACTIVE
            };
            self.lruvecs[memcg].shards[s].classic_zone_size[lru] += nr;
            self.node_lru_size[lru] += nr;
            if lru != LRU_UNEVICTABLE {
                self.lruvecs[memcg].shards[s].classic_lists[lru].push(f);
            }
        }
    }

    fn lruvec_del_folio(&mut self, actor_id: usize, memcg: usize, f: usize, reclaiming: bool) {
        let s = self.folios[f].shard_idx;
        self.assert_shard_locked_by(actor_id, memcg, s);
        let nr = self.folios[f].nr_pages;
        let gen = self.folios[f].lru_gen;

        if gen >= 0 {
            let g = gen as usize;
            assert!(
                !self.folios[f].flag_active,
                "MGLRU folio {f} has PG_active set"
            );
            assert!(
                !self.folios[f].flag_unevictable,
                "MGLRU folio {f} has PG_unevictable set"
            );
            let active = self.lruvecs[memcg].is_active_gen(g);
            if !reclaiming && active {
                self.folios[f].flag_active = true;
            }
            self.folios[f].lru_gen = -1;
            self.lruvecs[memcg].shards[s].gen_nr_pages[g] -= nr;
            self.node_lru_size[if active { LRU_ACTIVE } else { LRU_INACTIVE }] -= nr;

            // NOTE: lockless `folio_update_gen()` may have promoted `folio.lru_gen`
            // without moving the folio from its old list yet! So remove from whichever
            // gen_list in shard `s` currently holds `f` (matching `list_del(&folio->lru)`).
            let mut removed = false;
            for gl in &mut self.lruvecs[memcg].shards[s].gen_lists {
                if let Some(pos) = gl.iter().position(|x| *x == f) {
                    gl.remove(pos);
                    removed = true;
                    break;
                }
            }
            assert!(
                removed,
                "MGLRU folio {f} not found on any gen_list of (memcg={memcg}, shard={s})"
            );
        } else {
            let lru = if self.folios[f].flag_unevictable {
                LRU_UNEVICTABLE
            } else if self.folios[f].flag_active {
                LRU_ACTIVE
            } else {
                LRU_INACTIVE
            };
            if lru != LRU_UNEVICTABLE {
                let list = &mut self.lruvecs[memcg].shards[s].classic_lists[lru];
                let pos = list
                    .iter()
                    .position(|x| *x == f)
                    .unwrap_or_else(|| {
                        panic!("classic folio {f} not found on classic_lists[{lru}] of (memcg={memcg}, shard={s})")
                    });
                list.remove(pos);
            }
            self.lruvecs[memcg].shards[s].classic_zone_size[lru] -= nr;
            assert!(
                self.lruvecs[memcg].shards[s].classic_zone_size[lru] >= 0,
                "classic_zone_size went negative on (memcg={memcg}, shard={s}, lru={lru})"
            );
            self.node_lru_size[lru] -= nr;
        }
    }

    fn inc_max_seq_body(&mut self, actor_id: usize, memcg: usize) {
        for s in 0..self.nr_shards {
            self.assert_shard_locked_by(actor_id, memcg, s);
        }
        if self.lruvecs[memcg].nr_gens() == MAX_NR_GENS {
            // inc_min_seq: promote any folios remaining in old_gen across all shards
            let old_gen = (self.lruvecs[memcg].min_seq as usize) % MAX_NR_GENS;
            let next_gen = (old_gen + 1) % MAX_NR_GENS;
            for s in 0..self.nr_shards {
                let items: Vec<usize> =
                    std::mem::take(&mut self.lruvecs[memcg].shards[s].gen_lists[old_gen]);
                for f in items {
                    let cur_gen = self.folios[f].lru_gen as usize;
                    let target_gen = if cur_gen != old_gen {
                        // Already promoted locklessly by folio_update_gen()
                        cur_gen
                    } else {
                        self.folios[f].lru_gen = next_gen as i8;
                        let nr = self.folios[f].nr_pages;
                        let old_act = self.lruvecs[memcg].is_active_gen(old_gen);
                        let new_act = self.lruvecs[memcg].is_active_gen(next_gen);
                        self.lruvecs[memcg].shards[s].gen_nr_pages[old_gen] -= nr;
                        self.lruvecs[memcg].shards[s].gen_nr_pages[next_gen] += nr;
                        if !old_act && new_act {
                            self.node_lru_size[LRU_INACTIVE] -= nr;
                            self.node_lru_size[LRU_ACTIVE] += nr;
                        }
                        next_gen
                    };
                    self.lruvecs[memcg].shards[s].gen_lists[target_gen].push(f);
                }
            }
            self.lruvecs[memcg].min_seq += 1;
        }

        let prev = ((self.lruvecs[memcg].max_seq - 1) as usize) % MAX_NR_GENS;
        let next = ((self.lruvecs[memcg].max_seq + 1) as usize) % MAX_NR_GENS;
        let delta = self.lruvecs[memcg].total_gen_nr_pages(prev)
            - self.lruvecs[memcg].total_gen_nr_pages(next);
        self.node_lru_size[LRU_INACTIVE] += delta;
        self.node_lru_size[LRU_ACTIVE] -= delta;
        self.lruvecs[memcg].max_seq += 1;
    }

    fn try_to_inc_min_seq_body(&mut self, actor_id: usize, memcg: usize) {
        for s in 0..self.nr_shards {
            self.assert_shard_locked_by(actor_id, memcg, s);
        }
        while (self.lruvecs[memcg].min_seq as usize) + MIN_NR_GENS
            <= self.lruvecs[memcg].max_seq as usize
        {
            let gen = (self.lruvecs[memcg].min_seq as usize) % MAX_NR_GENS;
            let all_empty = (0..self.nr_shards)
                .all(|s| self.lruvecs[memcg].shards[s].gen_lists[gen].is_empty());
            if !all_empty {
                break;
            }
            self.lruvecs[memcg].min_seq += 1;
        }
    }

    /// Attempt to advance `actor_id` by one atomic step. Returns `None` if blocked or done.
    fn step_actor(&self, actor_id: usize) -> Option<Self> {
        let mut next = self.clone();
        match next.actors[actor_id].clone() {
            Actor::AddLru {
                folio,
                pc,
                observed_memcg,
            } => match pc {
                0 => {
                    // Lockless read of folio_memcg(folio)
                    let m = next.folio_memcg(folio);
                    next.actors[actor_id] = Actor::AddLru {
                        folio,
                        pc: 1,
                        observed_memcg: m,
                    };
                    Some(next)
                }
                1 => {
                    let s = next.folios[folio].shard_idx;
                    if !next.try_lock(
                        actor_id,
                        LockId::Shard {
                            memcg: observed_memcg,
                            shard: s,
                        },
                        true,
                    ) {
                        return None;
                    }
                    if next.folio_memcg(folio) != observed_memcg {
                        next.unlock(
                            actor_id,
                            LockId::Shard {
                                memcg: observed_memcg,
                                shard: s,
                            },
                        );
                        next.actors[actor_id] = Actor::AddLru {
                            folio,
                            pc: 0,
                            observed_memcg: 0,
                        };
                    } else {
                        next.actors[actor_id] = Actor::AddLru {
                            folio,
                            pc: 2,
                            observed_memcg,
                        };
                    }
                    Some(next)
                }
                2 => {
                    let s = next.folios[folio].shard_idx;
                    assert!(!next.folios[folio].flag_lru);
                    next.lruvec_add_folio(actor_id, observed_memcg, folio);
                    next.folios[folio].flag_lru = true;
                    next.unlock(
                        actor_id,
                        LockId::Shard {
                            memcg: observed_memcg,
                            shard: s,
                        },
                    );
                    next.actors[actor_id] = Actor::AddLru {
                        folio,
                        pc: 255,
                        observed_memcg,
                    };
                    Some(next)
                }
                _ => None,
            },

            Actor::PutRelease {
                folio,
                pc,
                observed_memcg,
            } => match pc {
                0 => {
                    if !next.folios[folio].exists {
                        // If a compound split for this tail folio already finished without splitting,
                        // this tail folio was never created, so PutRelease completes as a no-op.
                        let split_still_pending = next.actors.iter().any(|a| {
                            matches!(a, Actor::SplitCompound { tail, pc, .. } if *tail == folio && *pc != 255)
                        });
                        if !split_still_pending {
                            next.actors[actor_id] = Actor::PutRelease {
                                folio,
                                pc: 255,
                                observed_memcg: 0,
                            };
                            return Some(next);
                        }
                        return None;
                    }
                    if next.folios[folio].refcount == 0 {
                        return None;
                    }
                    // Wait until any initial AddLru has completed or run concurrently:
                    // atomic refcount--
                    next.folios[folio].refcount -= 1;
                    if next.folios[folio].refcount > 0 {
                        next.actors[actor_id] = Actor::PutRelease {
                            folio,
                            pc: 255,
                            observed_memcg: 0,
                        };
                    } else if next.folios[folio].flag_lru {
                        next.actors[actor_id] = Actor::PutRelease {
                            folio,
                            pc: 1,
                            observed_memcg: 0,
                        };
                    } else {
                        // Not on LRU; free immediately.
                        next.folios[folio].exists = false;
                        next.actors[actor_id] = Actor::PutRelease {
                            folio,
                            pc: 255,
                            observed_memcg: 0,
                        };
                    }
                    Some(next)
                }
                1 => {
                    let m = next.folio_memcg(folio);
                    next.actors[actor_id] = Actor::PutRelease {
                        folio,
                        pc: 2,
                        observed_memcg: m,
                    };
                    Some(next)
                }
                2 => {
                    let s = next.folios[folio].shard_idx;
                    if !next.try_lock(
                        actor_id,
                        LockId::Shard {
                            memcg: observed_memcg,
                            shard: s,
                        },
                        true,
                    ) {
                        return None;
                    }
                    if next.folio_memcg(folio) != observed_memcg {
                        next.unlock(
                            actor_id,
                            LockId::Shard {
                                memcg: observed_memcg,
                                shard: s,
                            },
                        );
                        next.actors[actor_id] = Actor::PutRelease {
                            folio,
                            pc: 1,
                            observed_memcg: 0,
                        };
                    } else {
                        next.actors[actor_id] = Actor::PutRelease {
                            folio,
                            pc: 3,
                            observed_memcg,
                        };
                    }
                    Some(next)
                }
                3 => {
                    let s = next.folios[folio].shard_idx;
                    next.lruvec_del_folio(actor_id, observed_memcg, folio, false);
                    next.folios[folio].flag_lru = false;
                    next.folios[folio].flag_active = false;
                    next.folios[folio].flag_unevictable = false;
                    next.folios[folio].exists = false;
                    next.unlock(
                        actor_id,
                        LockId::Shard {
                            memcg: observed_memcg,
                            shard: s,
                        },
                    );
                    next.actors[actor_id] = Actor::PutRelease {
                        folio,
                        pc: 255,
                        observed_memcg,
                    };
                    Some(next)
                }
                _ => None,
            },

            Actor::IsolatePutback {
                folio,
                pc,
                observed_memcg,
                isolated,
            } => match pc {
                0 => {
                    // folio_isolate_lru requires caller holds an elevated refcount
                    if !next.folios[folio].exists || next.folios[folio].refcount == 0 {
                        next.actors[actor_id] = Actor::IsolatePutback {
                            folio,
                            pc: 255,
                            observed_memcg: 0,
                            isolated: false,
                        };
                        return Some(next);
                    }
                    if next.folios[folio].flag_lru {
                        next.folios[folio].flag_lru = false;
                        next.folios[folio].refcount += 1;
                        next.actors[actor_id] = Actor::IsolatePutback {
                            folio,
                            pc: 1,
                            observed_memcg: 0,
                            isolated: true,
                        };
                    } else {
                        next.actors[actor_id] = Actor::IsolatePutback {
                            folio,
                            pc: 255,
                            observed_memcg: 0,
                            isolated: false,
                        };
                    }
                    Some(next)
                }
                1 => {
                    let m = next.folio_memcg(folio);
                    next.actors[actor_id] = Actor::IsolatePutback {
                        folio,
                        pc: 2,
                        observed_memcg: m,
                        isolated,
                    };
                    Some(next)
                }
                2 => {
                    let s = next.folios[folio].shard_idx;
                    if !next.try_lock(
                        actor_id,
                        LockId::Shard {
                            memcg: observed_memcg,
                            shard: s,
                        },
                        true,
                    ) {
                        return None;
                    }
                    if next.folio_memcg(folio) != observed_memcg {
                        next.unlock(
                            actor_id,
                            LockId::Shard {
                                memcg: observed_memcg,
                                shard: s,
                            },
                        );
                        next.actors[actor_id] = Actor::IsolatePutback {
                            folio,
                            pc: 1,
                            observed_memcg: 0,
                            isolated,
                        };
                    } else {
                        next.lruvec_del_folio(actor_id, observed_memcg, folio, false);
                        next.unlock(
                            actor_id,
                            LockId::Shard {
                                memcg: observed_memcg,
                                shard: s,
                            },
                        );
                        next.actors[actor_id] = Actor::IsolatePutback {
                            folio,
                            pc: 3,
                            observed_memcg: 0,
                            isolated,
                        };
                    }
                    Some(next)
                }
                3 => {
                    // move_folios_to_lru: lockless read of folio_memcg
                    let m = next.folio_memcg(folio);
                    next.actors[actor_id] = Actor::IsolatePutback {
                        folio,
                        pc: 4,
                        observed_memcg: m,
                        isolated,
                    };
                    Some(next)
                }
                4 => {
                    let s = next.folios[folio].shard_idx;
                    if !next.try_lock(
                        actor_id,
                        LockId::Shard {
                            memcg: observed_memcg,
                            shard: s,
                        },
                        true,
                    ) {
                        return None;
                    }
                    if next.folio_memcg(folio) != observed_memcg {
                        next.unlock(
                            actor_id,
                            LockId::Shard {
                                memcg: observed_memcg,
                                shard: s,
                            },
                        );
                        next.actors[actor_id] = Actor::IsolatePutback {
                            folio,
                            pc: 3,
                            observed_memcg: 0,
                            isolated,
                        };
                    } else {
                        // Matches mm/vmscan.c:1896-1912: set PG_lru BEFORE folio_put_testzero!
                        next.folios[folio].flag_lru = true;
                        next.folios[folio].refcount -= 1;
                        if next.folios[folio].refcount == 0 {
                            next.folios[folio].flag_lru = false;
                            next.folios[folio].flag_active = false;
                            next.folios[folio].flag_unevictable = false;
                            next.folios[folio].exists = false;
                        } else {
                            next.lruvec_add_folio(actor_id, observed_memcg, folio);
                        }
                        next.unlock(
                            actor_id,
                            LockId::Shard {
                                memcg: observed_memcg,
                                shard: s,
                            },
                        );
                        next.actors[actor_id] = Actor::IsolatePutback {
                            folio,
                            pc: 255,
                            observed_memcg,
                            isolated,
                        };
                    }
                    Some(next)
                }
                _ => None,
            },

            Actor::SplitCompound {
                head,
                tail,
                pc,
                observed_memcg,
            } => match pc {
                0 => {
                    if !next.folios[head].exists
                        || !next.folios[head].flag_lru
                        || next.folios[head].nr_pages != 2
                    {
                        next.actors[actor_id] = Actor::SplitCompound {
                            head,
                            tail,
                            pc: 255,
                            observed_memcg: 0,
                        };
                        return Some(next);
                    }
                    let m = next.folio_memcg(head);
                    next.actors[actor_id] = Actor::SplitCompound {
                        head,
                        tail,
                        pc: 1,
                        observed_memcg: m,
                    };
                    Some(next)
                }
                1 => {
                    let s = next.folios[head].shard_idx;
                    if !next.try_lock(
                        actor_id,
                        LockId::Shard {
                            memcg: observed_memcg,
                            shard: s,
                        },
                        true,
                    ) {
                        return None;
                    }
                    if next.folio_memcg(head) != observed_memcg {
                        next.unlock(
                            actor_id,
                            LockId::Shard {
                                memcg: observed_memcg,
                                shard: s,
                            },
                        );
                        next.actors[actor_id] = Actor::SplitCompound {
                            head,
                            tail,
                            pc: 0,
                            observed_memcg: 0,
                        };
                    } else if !next.folios[head].exists
                        || !next.folios[head].flag_lru
                        || next.folios[head].nr_pages != 2
                    {
                        next.unlock(
                            actor_id,
                            LockId::Shard {
                                memcg: observed_memcg,
                                shard: s,
                            },
                        );
                        next.actors[actor_id] = Actor::SplitCompound {
                            head,
                            tail,
                            pc: 255,
                            observed_memcg,
                        };
                    } else {
                        // Invariant: split sub-folio MUST be in the same shard as head
                        assert_eq!(
                            next.folios[head].shard_idx, next.folios[tail].shard_idx,
                            "split compound folio crosses shard boundary"
                        );
                        next.folios[head].nr_pages = 1;
                        next.folios[tail].exists = true;
                        next.folios[tail].nr_pages = 1;
                        next.folios[tail].refcount = 1;
                        next.folios[tail].flag_lru = true;
                        next.folios[tail].flag_active = next.folios[head].flag_active;
                        next.folios[tail].flag_unevictable = next.folios[head].flag_unevictable;
                        next.folios[tail].lru_gen = next.folios[head].lru_gen;
                        next.folios[tail].objcg = next.folios[head].objcg;
                        // Insert tail onto the EXACT same list as head (matching list_add_tail(&new->lru, &head->lru))
                        if !next.folios[head].flag_unevictable {
                            let mut inserted = false;
                            for gl in &mut next.lruvecs[observed_memcg].shards[s].gen_lists {
                                if let Some(pos) = gl.iter().position(|x| *x == head) {
                                    gl.insert(pos + 1, tail);
                                    inserted = true;
                                    break;
                                }
                            }
                            if !inserted {
                                for cl in &mut next.lruvecs[observed_memcg].shards[s].classic_lists
                                {
                                    if let Some(pos) = cl.iter().position(|x| *x == head) {
                                        cl.insert(pos + 1, tail);
                                        inserted = true;
                                        break;
                                    }
                                }
                            }
                            assert!(inserted, "head folio {head} not on any list during split");
                        }
                        next.unlock(
                            actor_id,
                            LockId::Shard {
                                memcg: observed_memcg,
                                shard: s,
                            },
                        );
                        next.actors[actor_id] = Actor::SplitCompound {
                            head,
                            tail,
                            pc: 255,
                            observed_memcg,
                        };
                    }
                    Some(next)
                }
                _ => None,
            },

            Actor::WalkAndReset {
                folio,
                walk_memcg,
                pc,
                live_memcg: _,
                mut delta,
            } => match pc {
                0 => {
                    // Lockless folio_update_gen(): only runs if folio is currently on MGLRU
                    if !next.folios[folio].exists || next.folios[folio].lru_gen < 0 {
                        next.actors[actor_id] = Actor::WalkAndReset {
                            folio,
                            walk_memcg,
                            pc: 255,
                            live_memcg: 0,
                            delta,
                        };
                        return Some(next);
                    }
                    let old_gen = next.folios[folio].lru_gen as usize;
                    let new_gen = (next.lruvecs[walk_memcg].max_seq as usize) % MAX_NR_GENS;
                    if old_gen == new_gen {
                        next.actors[actor_id] = Actor::WalkAndReset {
                            folio,
                            walk_memcg,
                            pc: 255,
                            live_memcg: 0,
                            delta,
                        };
                        return Some(next);
                    }
                    // Atomic CAS on folio->flags (lru_gen)
                    let nr = next.folios[folio].nr_pages;
                    next.folios[folio].lru_gen = new_gen as i8;
                    delta[old_gen] -= nr;
                    delta[new_gen] += nr;
                    next.actors[actor_id] = Actor::WalkAndReset {
                        folio,
                        walk_memcg,
                        pc: 1,
                        live_memcg: 0,
                        delta,
                    };
                    Some(next)
                }
                1 => {
                    // lruvec_live_lock_shard0_irq(walk->lruvec): walk up dying memcg, lock shard 0
                    let mut m = walk_memcg;
                    while next.lruvecs[m].dying {
                        m = next.lruvecs[m].parent.expect("root memcg cannot die");
                    }
                    if !next.try_lock(actor_id, LockId::Shard { memcg: m, shard: 0 }, true) {
                        return None;
                    }
                    // Apply walk_delta to shard[0].gen_nr_pages & node_lru_size
                    for g in 0..MAX_NR_GENS {
                        let d = delta[g];
                        if d == 0 {
                            continue;
                        }
                        next.lruvecs[m].shards[0].gen_nr_pages[g] += d;
                        let active = next.lruvecs[m].is_active_gen(g);
                        next.node_lru_size[if active { LRU_ACTIVE } else { LRU_INACTIVE }] += d;
                    }
                    next.unlock(actor_id, LockId::Shard { memcg: m, shard: 0 });
                    next.actors[actor_id] = Actor::WalkAndReset {
                        folio,
                        walk_memcg,
                        pc: 255,
                        live_memcg: m,
                        delta: [0; MAX_NR_GENS],
                    };
                    Some(next)
                }
                _ => None,
            },

            Actor::IncMaxSeq {
                memcg,
                pc,
                next_shard,
            } => match pc {
                0 => {
                    if !next.lruvecs[memcg].mglru_enabled {
                        next.actors[actor_id] = Actor::IncMaxSeq {
                            memcg,
                            pc: 255,
                            next_shard: 0,
                        };
                        return Some(next);
                    }
                    if !next.try_lock(
                        actor_id,
                        LockId::Shard {
                            memcg,
                            shard: next_shard,
                        },
                        false,
                    ) {
                        return None;
                    }
                    if next_shard + 1 < next.nr_shards {
                        next.actors[actor_id] = Actor::IncMaxSeq {
                            memcg,
                            pc: 0,
                            next_shard: next_shard + 1,
                        };
                    } else {
                        next.actors[actor_id] = Actor::IncMaxSeq {
                            memcg,
                            pc: 1,
                            next_shard: next.nr_shards,
                        };
                    }
                    Some(next)
                }
                1 => {
                    if next.lruvecs[memcg].mglru_enabled {
                        next.inc_max_seq_body(actor_id, memcg);
                    }
                    for s in (0..next.nr_shards).rev() {
                        next.unlock(actor_id, LockId::Shard { memcg, shard: s });
                    }
                    next.actors[actor_id] = Actor::IncMaxSeq {
                        memcg,
                        pc: 255,
                        next_shard: 0,
                    };
                    Some(next)
                }
                _ => None,
            },

            Actor::EvictFolios {
                memcg,
                pc,
                cur_shard,
                mut isolated_folios,
                putback_memcg,
            } => match pc {
                0 => {
                    // Per-shard scan: lock ONE shard at a time
                    if cur_shard >= next.nr_shards {
                        next.actors[actor_id] = Actor::EvictFolios {
                            memcg,
                            pc: 1,
                            cur_shard: 0,
                            isolated_folios,
                            putback_memcg: 0,
                        };
                        return Some(next);
                    }
                    if !next.try_lock(
                        actor_id,
                        LockId::Shard {
                            memcg,
                            shard: cur_shard,
                        },
                        true,
                    ) {
                        return None;
                    }
                    if next.lruvecs[memcg].mglru_enabled
                        && next.lruvecs[memcg].nr_gens() > MIN_NR_GENS
                    {
                        let min_gen = (next.lruvecs[memcg].min_seq as usize) % MAX_NR_GENS;
                        // Scan up to 2 folios from this shard's oldest gen
                        let mut budget = 2;
                        while budget > 0 {
                            let Some(f) = next.lruvecs[memcg].shards[cur_shard].gen_lists[min_gen]
                                .first()
                                .copied()
                            else {
                                break;
                            };
                            budget -= 1;
                            let fg = next.folios[f].lru_gen as usize;
                            if fg != min_gen {
                                // sort_folio: move promoted folio to its real gen within the same shard
                                next.lruvecs[memcg].shards[cur_shard].gen_lists[min_gen].remove(0);
                                next.lruvecs[memcg].shards[cur_shard].gen_lists[fg].push(f);
                            } else if next.folios[f].refcount > 0 && next.folios[f].flag_lru {
                                // isolate_folio
                                next.folios[f].refcount += 1;
                                next.folios[f].flag_lru = false;
                                next.lruvec_del_folio(actor_id, memcg, f, true);
                                isolated_folios.push(f);
                            } else {
                                // Raced with release_pages / isolation; rotate
                                next.lruvecs[memcg].shards[cur_shard].gen_lists[min_gen].remove(0);
                                next.lruvecs[memcg].shards[cur_shard].gen_lists[min_gen].push(f);
                                break;
                            }
                        }
                    }
                    next.unlock(
                        actor_id,
                        LockId::Shard {
                            memcg,
                            shard: cur_shard,
                        },
                    );
                    next.actors[actor_id] = Actor::EvictFolios {
                        memcg,
                        pc: 0,
                        cur_shard: cur_shard + 1,
                        isolated_folios,
                        putback_memcg: 0,
                    };
                    Some(next)
                }
                1 => {
                    // Lock-all for try_to_inc_min_seq
                    if !next.try_lock(
                        actor_id,
                        LockId::Shard {
                            memcg,
                            shard: cur_shard,
                        },
                        false,
                    ) {
                        return None;
                    }
                    if cur_shard + 1 < next.nr_shards {
                        next.actors[actor_id] = Actor::EvictFolios {
                            memcg,
                            pc: 1,
                            cur_shard: cur_shard + 1,
                            isolated_folios,
                            putback_memcg: 0,
                        };
                    } else {
                        if next.lruvecs[memcg].mglru_enabled {
                            next.try_to_inc_min_seq_body(actor_id, memcg);
                        }
                        for s in (0..next.nr_shards).rev() {
                            next.unlock(actor_id, LockId::Shard { memcg, shard: s });
                        }
                        next.actors[actor_id] = Actor::EvictFolios {
                            memcg,
                            pc: if isolated_folios.is_empty() { 255 } else { 2 },
                            cur_shard: 0,
                            isolated_folios,
                            putback_memcg: 0,
                        };
                    }
                    Some(next)
                }
                2 => {
                    // Put back isolated folios one by one via folio_lru_shard_lock
                    let f = isolated_folios[0];
                    let m = next.folio_memcg(f);
                    next.actors[actor_id] = Actor::EvictFolios {
                        memcg,
                        pc: 3,
                        cur_shard: 0,
                        isolated_folios,
                        putback_memcg: m,
                    };
                    Some(next)
                }
                3 => {
                    let f = isolated_folios[0];
                    let s = next.folios[f].shard_idx;
                    if !next.try_lock(
                        actor_id,
                        LockId::Shard {
                            memcg: putback_memcg,
                            shard: s,
                        },
                        true,
                    ) {
                        return None;
                    }
                    if next.folio_memcg(f) != putback_memcg {
                        next.unlock(
                            actor_id,
                            LockId::Shard {
                                memcg: putback_memcg,
                                shard: s,
                            },
                        );
                        next.actors[actor_id] = Actor::EvictFolios {
                            memcg,
                            pc: 2,
                            cur_shard: 0,
                            isolated_folios,
                            putback_memcg: 0,
                        };
                    } else {
                        isolated_folios.remove(0);
                        next.folios[f].flag_lru = true;
                        next.folios[f].refcount -= 1;
                        if next.folios[f].refcount == 0 {
                            next.folios[f].flag_lru = false;
                            next.folios[f].flag_active = false;
                            next.folios[f].flag_unevictable = false;
                            next.folios[f].exists = false;
                        } else {
                            next.lruvec_add_folio(actor_id, putback_memcg, f);
                        }
                        next.unlock(
                            actor_id,
                            LockId::Shard {
                                memcg: putback_memcg,
                                shard: s,
                            },
                        );
                        next.actors[actor_id] = Actor::EvictFolios {
                            memcg,
                            pc: if isolated_folios.is_empty() { 255 } else { 2 },
                            cur_shard: 0,
                            isolated_folios,
                            putback_memcg: 0,
                        };
                    }
                    Some(next)
                }
                _ => None,
            },

            Actor::Reparent {
                child,
                parent,
                objcg,
                pc,
                next_shard,
            } => match pc {
                0 => {
                    // css_offline marks child dying before reparenting
                    next.lruvecs[child].dying = true;
                    next.actors[actor_id] = Actor::Reparent {
                        child,
                        parent,
                        objcg,
                        pc: 1,
                        next_shard: 0,
                    };
                    Some(next)
                }
                1 => {
                    // Acquire objcg_lock
                    if !next.try_lock(actor_id, LockId::Objcg, false) {
                        return None;
                    }
                    next.actors[actor_id] = Actor::Reparent {
                        child,
                        parent,
                        objcg,
                        pc: 2,
                        next_shard: 0,
                    };
                    Some(next)
                }
                2 => {
                    // Lock child shards 0..N-1
                    let limit = if next.bug_reparent_skip_shard1 {
                        1
                    } else {
                        next.nr_shards
                    };
                    if !next.try_lock(
                        actor_id,
                        LockId::Shard {
                            memcg: child,
                            shard: next_shard,
                        },
                        false,
                    ) {
                        return None;
                    }
                    if next_shard + 1 < limit {
                        next.actors[actor_id] = Actor::Reparent {
                            child,
                            parent,
                            objcg,
                            pc: 2,
                            next_shard: next_shard + 1,
                        };
                    } else {
                        next.actors[actor_id] = Actor::Reparent {
                            child,
                            parent,
                            objcg,
                            pc: 3,
                            next_shard: 0,
                        };
                    }
                    Some(next)
                }
                3 => {
                    // Lock parent shards 0..N-1
                    let limit = if next.bug_reparent_skip_shard1 {
                        1
                    } else {
                        next.nr_shards
                    };
                    if !next.try_lock(
                        actor_id,
                        LockId::Shard {
                            memcg: parent,
                            shard: next_shard,
                        },
                        false,
                    ) {
                        return None;
                    }
                    if next_shard + 1 < limit {
                        next.actors[actor_id] = Actor::Reparent {
                            child,
                            parent,
                            objcg,
                            pc: 3,
                            next_shard: next_shard + 1,
                        };
                    } else {
                        next.actors[actor_id] = Actor::Reparent {
                            child,
                            parent,
                            objcg,
                            pc: 4,
                            next_shard: 0,
                        };
                    }
                    Some(next)
                }
                4 => {
                    // Ensure parent has MAX_NR_GENS if MGLRU enabled (matches max_lru_gen_memcg / recheck)
                    if next.lruvecs[parent].mglru_enabled
                        && next.lruvecs[parent].nr_gens() < MAX_NR_GENS
                    {
                        // Unlock, grow parent max_seq, retry (just like memcontrol.c:307)
                        let limit = if next.bug_reparent_skip_shard1 {
                            1
                        } else {
                            next.nr_shards
                        };
                        for s in (0..limit).rev() {
                            next.unlock(
                                actor_id,
                                LockId::Shard {
                                    memcg: parent,
                                    shard: s,
                                },
                            );
                        }
                        for s in (0..limit).rev() {
                            next.unlock(
                                actor_id,
                                LockId::Shard {
                                    memcg: child,
                                    shard: s,
                                },
                            );
                        }
                        next.unlock(actor_id, LockId::Objcg);
                        next.actors[actor_id] = Actor::Reparent {
                            child,
                            parent,
                            objcg,
                            pc: 5,
                            next_shard: 0,
                        };
                        return Some(next);
                    }

                    // Reparent MGLRU generations & lists per shard
                    if next.lruvecs[child].mglru_enabled {
                        let child_nr_gens = next.lruvecs[child].nr_gens();
                        for i in 0..child_nr_gens {
                            let gen = ((next.lruvecs[child].max_seq as usize) - i) % MAX_NR_GENS;
                            let mut total_nr = 0i64;
                            for s in 0..next.nr_shards {
                                let moved: Vec<usize> = std::mem::take(
                                    &mut next.lruvecs[child].shards[s].gen_lists[gen],
                                );
                                next.lruvecs[parent].shards[s].gen_lists[gen].extend(moved);
                                let nr = next.lruvecs[child].shards[s].gen_nr_pages[gen];
                                next.lruvecs[child].shards[s].gen_nr_pages[gen] = 0;
                                next.lruvecs[parent].shards[s].gen_nr_pages[gen] += nr;
                                total_nr += nr;
                            }
                            let c_act = next.lruvecs[child].is_active_gen(gen);
                            let p_act = next.lruvecs[parent].is_active_gen(gen);
                            if c_act != p_act {
                                next.node_lru_size
                                    [if c_act { LRU_ACTIVE } else { LRU_INACTIVE }] -= total_nr;
                                next.node_lru_size
                                    [if p_act { LRU_ACTIVE } else { LRU_INACTIVE }] += total_nr;
                            }
                        }
                    } else {
                        for s in 0..next.nr_shards {
                            for lru in 0..2 {
                                let moved: Vec<usize> = std::mem::take(
                                    &mut next.lruvecs[child].shards[s].classic_lists[lru],
                                );
                                next.lruvecs[parent].shards[s].classic_lists[lru].extend(moved);
                            }
                        }
                    }

                    // Reparent classic_zone_size per shard (also covers LRU_UNEVICTABLE under MGLRU)
                    for s in 0..next.nr_shards {
                        for lru in 0..3 {
                            let sz = next.lruvecs[child].shards[s].classic_zone_size[lru];
                            if sz != 0 {
                                next.lruvecs[parent].shards[s].classic_zone_size[lru] += sz;
                                next.lruvecs[child].shards[s].classic_zone_size[lru] -= sz;
                            }
                        }
                    }

                    // Atomically reparent objcg -> parent
                    next.objcg_memcg[objcg] = parent;

                    let limit = if next.bug_reparent_skip_shard1 {
                        1
                    } else {
                        next.nr_shards
                    };
                    for s in (0..limit).rev() {
                        next.unlock(
                            actor_id,
                            LockId::Shard {
                                memcg: parent,
                                shard: s,
                            },
                        );
                    }
                    for s in (0..limit).rev() {
                        next.unlock(
                            actor_id,
                            LockId::Shard {
                                memcg: child,
                                shard: s,
                            },
                        );
                    }
                    next.unlock(actor_id, LockId::Objcg);
                    next.actors[actor_id] = Actor::Reparent {
                        child,
                        parent,
                        objcg,
                        pc: 255,
                        next_shard: 0,
                    };
                    Some(next)
                }
                5 => {
                    // Grow parent max_seq by locking parent shards 0..N-1
                    if !next.try_lock(
                        actor_id,
                        LockId::Shard {
                            memcg: parent,
                            shard: next_shard,
                        },
                        false,
                    ) {
                        return None;
                    }
                    if next_shard + 1 < next.nr_shards {
                        next.actors[actor_id] = Actor::Reparent {
                            child,
                            parent,
                            objcg,
                            pc: 5,
                            next_shard: next_shard + 1,
                        };
                    } else {
                        if next.lruvecs[parent].mglru_enabled
                            && next.lruvecs[parent].nr_gens() < MAX_NR_GENS
                        {
                            next.inc_max_seq_body(actor_id, parent);
                        }
                        for s in (0..next.nr_shards).rev() {
                            next.unlock(
                                actor_id,
                                LockId::Shard {
                                    memcg: parent,
                                    shard: s,
                                },
                            );
                        }
                        next.actors[actor_id] = Actor::Reparent {
                            child,
                            parent,
                            objcg,
                            pc: 1,
                            next_shard: 0,
                        };
                    }
                    Some(next)
                }
                _ => None,
            },

            Actor::ChangeState {
                memcg,
                target_enabled,
                pc,
                next_shard,
            } => match pc {
                0 => {
                    if !next.try_lock(
                        actor_id,
                        LockId::Shard {
                            memcg,
                            shard: next_shard,
                        },
                        false,
                    ) {
                        return None;
                    }
                    if next_shard + 1 < next.nr_shards {
                        next.actors[actor_id] = Actor::ChangeState {
                            memcg,
                            target_enabled,
                            pc: 0,
                            next_shard: next_shard + 1,
                        };
                    } else {
                        next.actors[actor_id] = Actor::ChangeState {
                            memcg,
                            target_enabled,
                            pc: 1,
                            next_shard: 0,
                        };
                    }
                    Some(next)
                }
                1 => {
                    if next.lruvecs[memcg].mglru_enabled != target_enabled {
                        next.lruvecs[memcg].mglru_enabled = target_enabled;
                        for s in 0..next.nr_shards {
                            if target_enabled {
                                // fill_evictable: move classic_lists -> gen_lists
                                for lru in 0..2 {
                                    let items: Vec<usize> =
                                        next.lruvecs[memcg].shards[s].classic_lists[lru].clone();
                                    for f in items {
                                        next.lruvec_del_folio(actor_id, memcg, f, false);
                                        next.lruvec_add_folio(actor_id, memcg, f);
                                    }
                                }
                            } else {
                                // drain_evictable: move gen_lists -> classic_lists
                                for g in 0..MAX_NR_GENS {
                                    let items: Vec<usize> =
                                        next.lruvecs[memcg].shards[s].gen_lists[g].clone();
                                    for f in items {
                                        next.lruvec_del_folio(actor_id, memcg, f, false);
                                        next.lruvec_add_folio(actor_id, memcg, f);
                                    }
                                }
                            }
                        }
                    }
                    for s in (0..next.nr_shards).rev() {
                        next.unlock(actor_id, LockId::Shard { memcg, shard: s });
                    }
                    next.actors[actor_id] = Actor::ChangeState {
                        memcg,
                        target_enabled,
                        pc: 255,
                        next_shard: 0,
                    };
                    Some(next)
                }
                _ => None,
            },
        }
    }

    /// Check structural & accounting invariants at EVERY reachable state.
    fn check_invariants(&self, check_exact_quiescent: bool) {
        // 1. Check list membership uniqueness and shard affinity across all memcgs/shards
        let mut seen = BTreeSet::new();
        for (m, lv) in self.lruvecs.iter().enumerate() {
            for (s, sh) in lv.shards.iter().enumerate() {
                for (lru, &sz) in sh.classic_zone_size.iter().enumerate() {
                    assert!(
                        sz >= 0,
                        "negative classic_zone_size on (memcg={m}, shard={s}, lru={lru}): {sz}",
                    );
                }
                for list in &sh.classic_lists {
                    for &f in list {
                        assert!(seen.insert(f), "folio {f} duplicated on LRU lists");
                        assert_eq!(self.folios[f].shard_idx, s, "folio {f} on wrong shard {s}");
                        assert!(
                            self.folios[f].exists,
                            "freed folio {f} still on classic list"
                        );
                        assert_eq!(
                            self.folios[f].lru_gen, -1,
                            "classic folio {f} has lru_gen >= 0"
                        );
                        assert!(!self.folios[f].flag_unevictable);
                    }
                }
                for list in &sh.gen_lists {
                    for &f in list {
                        assert!(seen.insert(f), "folio {f} duplicated on LRU lists");
                        assert_eq!(self.folios[f].shard_idx, s, "folio {f} on wrong shard {s}");
                        assert!(self.folios[f].exists, "freed folio {f} still on MGLRU list");
                        assert!(
                            self.folios[f].lru_gen >= 0,
                            "MGLRU folio {f} has lru_gen < 0"
                        );
                        assert!(!self.folios[f].flag_unevictable);
                        assert!(!self.folios[f].flag_active);
                    }
                }
            }
        }

        // 2. When no actor holds any locks and no walk delta is pending, verify
        //    EXACT conservation of lists, gen_nr_pages, classic_zone_size, and node_lru_size.
        let any_locked = self.objcg_lock.is_some()
            || self
                .lruvecs
                .iter()
                .any(|lv| lv.shards.iter().any(|sh| sh.locked_by.is_some()));
        let any_pending_walk = self.actors.iter().any(
            |a| matches!(a, Actor::WalkAndReset { delta, .. } if delta.iter().any(|&d| d != 0)),
        );

        if check_exact_quiescent || (!any_locked && !any_pending_walk) {
            // Every live folio with PG_lru && !unevictable must be on a list in its owning memcg
            let mut expected_node = [0i64; 3];
            let mut expected_gen: Vec<[i64; MAX_NR_GENS]> =
                vec![[0; MAX_NR_GENS]; self.lruvecs.len()];
            let mut expected_classic: Vec<Vec<[i64; 3]>> =
                vec![vec![[0; 3]; self.nr_shards]; self.lruvecs.len()];

            for (f_idx, f) in self.folios.iter().enumerate() {
                if !f.exists {
                    assert!(!seen.contains(&f_idx), "dead folio {f_idx} on list");
                    continue;
                }
                let being_isolated = self.actors.iter().any(|a| {
                    matches!(
                        a,
                        Actor::IsolatePutback { folio, pc, .. }
                            if *folio == f_idx && (*pc == 1 || *pc == 2)
                    )
                });
                if !f.flag_lru {
                    // May still be on list ONLY if an actor cleared PG_lru before locking to delete!
                    if !being_isolated {
                        assert!(
                            !seen.contains(&f_idx),
                            "non-LRU folio {f_idx} unexpectedly on list"
                        );
                    }
                } else if f.flag_unevictable {
                    assert!(
                        !seen.contains(&f_idx),
                        "unevictable folio {f_idx} on evictable list"
                    );
                } else {
                    assert!(
                        seen.contains(&f_idx),
                        "PG_lru evictable folio {f_idx} missing from all lists!"
                    );
                }

                // Account folios currently present on lists or unevictable (including
                // unevictable folios mid-isolation between test_clear_lru and lruvec_del_folio).
                let on_list = seen.contains(&f_idx);
                if on_list || (f.flag_unevictable && (f.flag_lru || being_isolated)) {
                    let m = self.folio_memcg(f_idx);
                    if f.lru_gen >= 0 {
                        let g = f.lru_gen as usize;
                        expected_gen[m][g] += f.nr_pages;
                        let act = self.lruvecs[m].is_active_gen(g);
                        expected_node[if act { LRU_ACTIVE } else { LRU_INACTIVE }] += f.nr_pages;
                    } else {
                        let lru = if f.flag_unevictable {
                            LRU_UNEVICTABLE
                        } else if f.flag_active {
                            LRU_ACTIVE
                        } else {
                            LRU_INACTIVE
                        };
                        expected_classic[m][f.shard_idx][lru] += f.nr_pages;
                        expected_node[lru] += f.nr_pages;
                    }
                }
            }

            // Note: also check that no folio in `seen` belongs to the wrong memcg!
            for (m, lv) in self.lruvecs.iter().enumerate() {
                for sh in &lv.shards {
                    for list in &sh.classic_lists {
                        for &f in list {
                            assert_eq!(
                                self.folio_memcg(f),
                                m,
                                "folio {f} sits on memcg {m} classic list but belongs to memcg {}",
                                self.folio_memcg(f)
                            );
                        }
                    }
                    for list in &sh.gen_lists {
                        for &f in list {
                            assert_eq!(
                                self.folio_memcg(f),
                                m,
                                "folio {f} sits on memcg {m} MGLRU list but belongs to memcg {}",
                                self.folio_memcg(f)
                            );
                        }
                    }
                }
            }

            let reparent_mid_flight = self
                .actors
                .iter()
                .any(|a| matches!(a, Actor::Reparent { pc, .. } if *pc > 0 && *pc < 255));

            if !reparent_mid_flight {
                for m in 0..self.lruvecs.len() {
                    for (g, &exp) in expected_gen[m].iter().enumerate() {
                        assert_eq!(
                            self.lruvecs[m].total_gen_nr_pages(g),
                            exp,
                            "gen_nr_pages mismatch on memcg {m} gen {g}"
                        );
                    }
                    for s in 0..self.nr_shards {
                        for lru in 0..3 {
                            assert_eq!(
                                self.lruvecs[m].shards[s].classic_zone_size[lru],
                                expected_classic[m][s][lru],
                                "classic_zone_size mismatch on memcg {m} shard {s} lru {lru}"
                            );
                        }
                    }
                }

                assert_eq!(
                    self.node_lru_size, expected_node,
                    "global node_lru_size mismatch"
                );
            } else {
                // While css_offline marked child dying before reparent_locks finished,
                // reset_batch_size may already have redirected its delta to parent;
                // the sum across all memcgs for every generation must still be exact!
                for g in 0..MAX_NR_GENS {
                    let actual_sum: i64 =
                        self.lruvecs.iter().map(|lv| lv.total_gen_nr_pages(g)).sum();
                    let expected_sum: i64 = expected_gen.iter().map(|e| e[g]).sum();
                    assert_eq!(
                        actual_sum, expected_sum,
                        "global gen_nr_pages sum mismatch for gen {g} during reparent"
                    );
                }
            }
        }
    }
}

/// Exhaustive DFS over ALL reachable interleavings of `initial`.
/// Returns `(states_visited, terminal_states)`.
fn run_exhaustive_dfs(initial: Model, max_states: usize) -> (usize, usize) {
    let mut visited: HashSet<Model> = HashSet::new();
    let mut stack: Vec<Model> = vec![initial];
    let mut terminals = 0usize;

    while let Some(state) = stack.pop() {
        if !visited.insert(state.clone()) {
            continue;
        }
        assert!(
            visited.len() <= max_states,
            "DFS exceeded state bound {max_states}; tighten scenario"
        );

        let all_done = state.actors.iter().all(Actor::is_done);
        state.check_invariants(all_done);

        if all_done {
            assert!(
                state.objcg_lock.is_none() && state.held_locks.iter().all(|h| h.is_empty()),
                "terminal state leaked locks: {:?}",
                state.held_locks
            );
            terminals += 1;
            continue;
        }

        let mut progressed = false;
        for a in 0..state.actors.len() {
            if let Some(next) = state.step_actor(a) {
                progressed = true;
                stack.push(next);
            }
        }
        assert!(
            progressed,
            "DEADLOCK detected! Non-terminal state has zero enabled transitions.\nactors={:?}\nheld_locks={:?}",
            state.actors, state.held_locks
        );
    }

    assert!(terminals > 0, "DFS found zero terminal states");
    (visited.len(), terminals)
}

#[test]
fn dfs_mglru_add_put_isolate_and_reparent() {
    // 2 shards, parent (0) + child (1), 2 folios on DIFFERENT shards (0 and 1).
    // Folio 0 starts off-LRU (AddLru racing with Reparent).
    // Folio 1 starts on-LRU (IsolatePutback + PutRelease racing with Reparent).
    let mut parent = Lruvec::new(2, true, None);
    // Give parent MAX_NR_GENS=4 so reparent exercises both steady-state and gen mismatch
    parent.max_seq = 4;
    parent.min_seq = 1;
    let mut child = Lruvec::new(2, true, Some(0));
    child.max_seq = 3;

    let f0 = Folio {
        shard_idx: 0,
        nr_pages: 1,
        refcount: 2,
        exists: true,
        flag_lru: false,
        flag_active: false,
        flag_unevictable: false,
        lru_gen: -1,
        objcg: 0,
    };
    let mut f1 = Folio {
        shard_idx: 1,
        nr_pages: 1,
        refcount: 2,
        exists: true,
        flag_lru: true,
        flag_active: false,
        flag_unevictable: false,
        lru_gen: 0,
        objcg: 0,
    };
    // Place f1 initially on child shard 1 gen 0
    child.shards[1].gen_lists[0].push(1);
    child.shards[1].gen_nr_pages[0] = 1;
    let f1_active = child.is_active_gen(0);
    f1.lru_gen = 0;

    let mut model = Model::new(
        2,
        vec![parent, child],
        vec![1], // objcg 0 starts owned by child (1)
        vec![f0, f1],
        vec![
            Actor::AddLru {
                folio: 0,
                pc: 0,
                observed_memcg: 0,
            },
            Actor::IsolatePutback {
                folio: 1,
                pc: 0,
                observed_memcg: 0,
                isolated: false,
            },
            Actor::PutRelease {
                folio: 1,
                pc: 0,
                observed_memcg: 0,
            },
            Actor::Reparent {
                child: 1,
                parent: 0,
                objcg: 0,
                pc: 0,
                next_shard: 0,
            },
        ],
    );
    model.node_lru_size[if f1_active { LRU_ACTIVE } else { LRU_INACTIVE }] = 1;

    let (states, terminals) = run_exhaustive_dfs(model, 500_000);
    assert!(states > 100, "too few states explored: {states}");
    assert!(terminals > 0);
}

#[test]
fn dfs_mglru_walk_reset_batch_inc_max_seq_and_reparent() {
    // Proves lockless folio_update_gen + shard-0-only reset_batch_size racing
    // with inc_max_seq AND memcg reparenting preserves exact gen_nr_pages sum
    // and global active/inactive node_lru_size across EVERY interleaving!
    let mut parent = Lruvec::new(2, true, None);
    parent.max_seq = 5; // different max_seq from child to test active/inactive flip on reparent!
    parent.min_seq = 2; // nr_gens = 5 - 2 + 1 = 4 == MAX_NR_GENS
    let mut child = Lruvec::new(2, true, Some(0));
    child.max_seq = 3;

    // Folio 0 sits on shard 1 (NOT shard 0!) in gen 0 (inactive in child max_seq=3).
    // Walk promotes folio 0 from gen 0 -> gen 3, then reset_batch_size applies
    // delta to shard 0 (making shard 0 negative/positive while shard 1 keeps original!).
    let f0 = Folio {
        shard_idx: 1,
        nr_pages: 4,
        refcount: 2,
        exists: true,
        flag_lru: true,
        flag_active: false,
        flag_unevictable: false,
        lru_gen: 0,
        objcg: 0,
    };
    child.shards[1].gen_lists[0].push(0);
    child.shards[1].gen_nr_pages[0] = 4;

    let mut model = Model::new(
        2,
        vec![parent, child],
        vec![1],
        vec![f0],
        vec![
            Actor::WalkAndReset {
                folio: 0,
                walk_memcg: 1,
                pc: 0,
                live_memcg: 0,
                delta: [0; MAX_NR_GENS],
            },
            Actor::IncMaxSeq {
                memcg: 1,
                pc: 0,
                next_shard: 0,
            },
            Actor::Reparent {
                child: 1,
                parent: 0,
                objcg: 0,
                pc: 0,
                next_shard: 0,
            },
        ],
    );
    model.node_lru_size[LRU_INACTIVE] = 4;

    let (states, terminals) = run_exhaustive_dfs(model, 500_000);
    assert!(states > 50, "too few states explored: {states}");
    assert!(terminals > 0);
}

#[test]
fn dfs_mglru_evict_per_shard_vs_add_del_inc_max_seq() {
    // Proves per-shard evict_folios + lock-all try_to_inc_min_seq racing with
    // AddLru, PutRelease, and IncMaxSeq has zero deadlocks, zero stale gen reads,
    // and exact accounting.
    let mut root = Lruvec::new(2, true, None);
    root.max_seq = 3;
    root.min_seq = 0;

    let f0 = Folio {
        shard_idx: 0,
        nr_pages: 1,
        refcount: 1,
        exists: true,
        flag_lru: true,
        flag_active: false,
        flag_unevictable: false,
        lru_gen: 0,
        objcg: 0,
    };
    let f1 = Folio {
        shard_idx: 1,
        nr_pages: 1,
        refcount: 2,
        exists: true,
        flag_lru: false,
        flag_active: false,
        flag_unevictable: false,
        lru_gen: -1,
        objcg: 0,
    };
    root.shards[0].gen_lists[0].push(0);
    root.shards[0].gen_nr_pages[0] = 1;

    let mut model = Model::new(
        2,
        vec![root],
        vec![0],
        vec![f0, f1],
        vec![
            Actor::EvictFolios {
                memcg: 0,
                pc: 0,
                cur_shard: 0,
                isolated_folios: Vec::new(),
                putback_memcg: 0,
            },
            Actor::PutRelease {
                folio: 0,
                pc: 0,
                observed_memcg: 0,
            },
            Actor::AddLru {
                folio: 1,
                pc: 0,
                observed_memcg: 0,
            },
            Actor::IncMaxSeq {
                memcg: 0,
                pc: 0,
                next_shard: 0,
            },
        ],
    );
    model.node_lru_size[LRU_INACTIVE] = 1;

    let (states, terminals) = run_exhaustive_dfs(model, 500_000);
    assert!(states > 100, "too few states explored: {states}");
    assert!(terminals > 0);
}

#[test]
fn dfs_split_compound_folio_vs_isolate_put_and_reparent() {
    // Proves splitting a compound folio (head + tail sharing the same shard)
    // while racing with isolate/putback, put/release, and memcg reparenting
    // preserves list integrity and exact accounting.
    let mut parent = Lruvec::new(2, true, None);
    parent.max_seq = 4;
    parent.min_seq = 1;
    let mut child = Lruvec::new(2, true, Some(0));
    child.max_seq = 3;

    let head = Folio {
        shard_idx: 1,
        nr_pages: 2,
        refcount: 2,
        exists: true,
        flag_lru: true,
        flag_active: false,
        flag_unevictable: false,
        lru_gen: 0,
        objcg: 0,
    };
    let tail = Folio {
        shard_idx: 1, // Same shard as head (guaranteed by PFN >> MAX_PAGE_ORDER)
        nr_pages: 0,
        refcount: 0,
        exists: false,
        flag_lru: false,
        flag_active: false,
        flag_unevictable: false,
        lru_gen: -1,
        objcg: 0,
    };
    child.shards[1].gen_lists[0].push(0);
    child.shards[1].gen_nr_pages[0] = 2;

    let mut model = Model::new(
        2,
        vec![parent, child],
        vec![1],
        vec![head, tail],
        vec![
            Actor::SplitCompound {
                head: 0,
                tail: 1,
                pc: 0,
                observed_memcg: 0,
            },
            Actor::IsolatePutback {
                folio: 0,
                pc: 0,
                observed_memcg: 0,
                isolated: false,
            },
            Actor::PutRelease {
                folio: 1,
                pc: 0,
                observed_memcg: 0,
            },
            Actor::Reparent {
                child: 1,
                parent: 0,
                objcg: 0,
                pc: 0,
                next_shard: 0,
            },
        ],
    );
    model.node_lru_size[LRU_INACTIVE] = 2;

    let (states, terminals) = run_exhaustive_dfs(model, 500_000);
    assert!(states > 50, "too few states explored: {states}");
    assert!(terminals > 0);
}

#[test]
fn dfs_classic_lru_and_state_switch() {
    // Proves toggling MGLRU off -> classic LRU while racing with AddLru,
    // IsolatePutback, and PutRelease preserves classic_zone_size >= 0 on every
    // shard and exact global accounting.
    let mut root = Lruvec::new(2, true, None);
    root.max_seq = 3;

    let f0 = Folio {
        shard_idx: 0,
        nr_pages: 1,
        refcount: 2,
        exists: true,
        flag_lru: true,
        flag_active: false,
        flag_unevictable: false,
        lru_gen: 2, // active gen (max_seq=3 -> gens 3 and 2 are active)
        objcg: 0,
    };
    let f1 = Folio {
        shard_idx: 1,
        nr_pages: 1,
        refcount: 2,
        exists: true,
        flag_lru: false,
        flag_active: false,
        flag_unevictable: false,
        lru_gen: -1,
        objcg: 0,
    };
    root.shards[0].gen_lists[2].push(0);
    root.shards[0].gen_nr_pages[2] = 1;

    let mut model = Model::new(
        2,
        vec![root],
        vec![0],
        vec![f0, f1],
        vec![
            Actor::ChangeState {
                memcg: 0,
                target_enabled: false,
                pc: 0,
                next_shard: 0,
            },
            Actor::AddLru {
                folio: 1,
                pc: 0,
                observed_memcg: 0,
            },
            Actor::IsolatePutback {
                folio: 0,
                pc: 0,
                observed_memcg: 0,
                isolated: false,
            },
            Actor::PutRelease {
                folio: 0,
                pc: 0,
                observed_memcg: 0,
            },
        ],
    );
    model.node_lru_size[LRU_ACTIVE] = 1;

    let (states, terminals) = run_exhaustive_dfs(model, 500_000);
    assert!(states > 50, "too few states explored: {states}");
    assert!(terminals > 0);
}

#[test]
fn negative_check_buggy_reparent_missing_shard_is_caught_by_dfs() {
    // Non-vacuity check: if reparent only locks shard 0 and fails to lock
    // shard 1, DFS MUST catch the bug (folio left on wrong memcg / race).
    let mut parent = Lruvec::new(2, true, None);
    parent.max_seq = 4;
    parent.min_seq = 1;
    let mut child = Lruvec::new(2, true, Some(0));
    child.max_seq = 3;

    let f1 = Folio {
        shard_idx: 1,
        nr_pages: 1,
        refcount: 2,
        exists: true,
        flag_lru: false,
        flag_active: false,
        flag_unevictable: false,
        lru_gen: -1,
        objcg: 0,
    };
    let mut model = Model::new(
        2,
        vec![parent, child],
        vec![1],
        vec![f1],
        vec![
            Actor::AddLru {
                folio: 0,
                pc: 0,
                observed_memcg: 0,
            },
            Actor::Reparent {
                child: 1,
                parent: 0,
                objcg: 0,
                pc: 0,
                next_shard: 0,
            },
        ],
    );
    model.bug_reparent_skip_shard1 = true;

    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_exhaustive_dfs(model, 50_000);
    }));
    assert!(
        caught.is_err(),
        "DFS failed to catch buggy reparent that skipped locking shard 1!"
    );
}

/// Deterministic XorShift64 PRNG for reproducible concurrency fuzzing.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn range(&mut self, upper: usize) -> usize {
        (self.next() as usize) % upper
    }
}

/// Exact replica of the C kernel's `folio_lru_shard_idx`:
/// `hash_long(pfn >> MAX_PAGE_ORDER, LRU_SHARD_SHIFT)`.
fn kernel_shard_idx(pfn: u64, nr_shards_shift: u32) -> usize {
    const MAX_PAGE_ORDER: u32 = 10;
    const GOLDEN_RATIO_64: u64 = 0x61C8_8646_80B5_83EB;
    let block = pfn >> MAX_PAGE_ORDER;
    ((block.wrapping_mul(GOLDEN_RATIO_64)) >> (64 - nr_shards_shift)) as usize
}

#[test]
fn shard_index_invariant_for_all_compound_orders_up_to_max_page_order() {
    // For every compound folio order 0..=MAX_PAGE_ORDER (4 KiB .. 4 MiB) at
    // aligned physical addresses across 16 GiB, every constituent subpage MUST
    // hash to the EXACT same shard index as the head page.
    let mut bucket_counts = [0usize; 16];
    for order in 0..=10u32 {
        let step = 1u64 << order;
        let stride = (1u64 << 10).max(step);
        for blk in 0..2048u64 {
            let head_pfn = blk * stride;
            let head_shard = kernel_shard_idx(head_pfn, 4);
            if order == 10 {
                bucket_counts[head_shard] += 1;
            }
            for offset in [0, 1, step / 2, step - 1] {
                assert_eq!(
                    kernel_shard_idx(head_pfn + offset, 4),
                    head_shard,
                    "order={order} head_pfn={head_pfn} offset={offset} crossed shard boundary"
                );
            }
        }
    }
    // Uniform distribution across all 16 shards (2048 / 16 = 128 ideal).
    for (s, &cnt) in bucket_counts.iter().enumerate() {
        assert!(
            (96..=160).contains(&cnt),
            "shard {s} has skewed distribution: {cnt} (expected ~128)"
        );
    }
}

#[test]
fn deterministic_fuzz_16_shards_mglru_and_classic() {
    const NR_SHARDS: usize = 16;
    const SEEDS: u64 = 400;

    for seed in 1..=SEEDS {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let start_mglru = (seed % 3) != 0;

        let parent = Lruvec::new(NR_SHARDS, start_mglru, None);
        let child = Lruvec::new(NR_SHARDS, start_mglru, Some(0));

        // 24 folios spread across 16 shards (some order-1 compound pairs sharing a shard,
        // some unevictable, some active/inactive).
        let mut folios = Vec::new();
        let mut actors = Vec::new();
        for i in 0..16usize {
            let pfn = (rng.next() & 0x3FFF_FFFF) & !0x3FF; // 4 MiB aligned base
            let shard = kernel_shard_idx(pfn, 4);
            let is_compound = i < 4;
            let is_unevictable = !is_compound && (i % 5 == 0);
            let head_id = folios.len();
            folios.push(Folio {
                shard_idx: shard,
                nr_pages: if is_compound { 2 } else { 1 },
                refcount: 2,
                exists: true,
                flag_lru: false,
                flag_active: (rng.next() & 1) == 1,
                flag_unevictable: is_unevictable,
                lru_gen: -1,
                objcg: if i % 2 == 0 { 0 } else { 1 },
            });
            actors.push(Actor::AddLru {
                folio: head_id,
                pc: 0,
                observed_memcg: 0,
            });
            if is_compound {
                let tail_id = folios.len();
                folios.push(Folio {
                    shard_idx: kernel_shard_idx(pfn + 1, 4),
                    nr_pages: 0,
                    refcount: 0,
                    exists: false,
                    flag_lru: false,
                    flag_active: false,
                    flag_unevictable: false,
                    lru_gen: -1,
                    objcg: if i % 2 == 0 { 0 } else { 1 },
                });
                actors.push(Actor::SplitCompound {
                    head: head_id,
                    tail: tail_id,
                    pc: 0,
                    observed_memcg: 0,
                });
                actors.push(Actor::PutRelease {
                    folio: tail_id,
                    pc: 0,
                    observed_memcg: 0,
                });
            } else {
                if rng.range(2) == 0 {
                    actors.push(Actor::IsolatePutback {
                        folio: head_id,
                        pc: 0,
                        observed_memcg: 0,
                        isolated: false,
                    });
                }
                if rng.range(2) == 0 {
                    actors.push(Actor::PutRelease {
                        folio: head_id,
                        pc: 0,
                        observed_memcg: 0,
                    });
                }
                if start_mglru && !is_unevictable && rng.range(3) == 0 {
                    actors.push(Actor::WalkAndReset {
                        folio: head_id,
                        walk_memcg: if i % 2 == 0 { 1 } else { 0 },
                        pc: 0,
                        live_memcg: 0,
                        delta: [0; MAX_NR_GENS],
                    });
                }
            }
        }

        // Add global/lruvec-wide actors
        actors.push(Actor::IncMaxSeq {
            memcg: 0,
            pc: 0,
            next_shard: 0,
        });
        actors.push(Actor::IncMaxSeq {
            memcg: 1,
            pc: 0,
            next_shard: 0,
        });
        actors.push(Actor::EvictFolios {
            memcg: 0,
            pc: 0,
            cur_shard: 0,
            isolated_folios: Vec::new(),
            putback_memcg: 0,
        });
        actors.push(Actor::EvictFolios {
            memcg: 1,
            pc: 0,
            cur_shard: 0,
            isolated_folios: Vec::new(),
            putback_memcg: 0,
        });
        actors.push(Actor::Reparent {
            child: 1,
            parent: 0,
            objcg: 0,
            pc: 0,
            next_shard: 0,
        });
        if seed % 5 == 0 {
            actors.push(Actor::ChangeState {
                memcg: 0,
                target_enabled: !start_mglru,
                pc: 0,
                next_shard: 0,
            });
        }

        // objcg 0 belongs to child (1), objcg 1 belongs to parent (0)
        let mut state = Model::new(NR_SHARDS, vec![parent, child], vec![1, 0], folios, actors);

        let mut steps = 0usize;
        let n_actors = state.actors.len();
        while !state.actors.iter().all(Actor::is_done) {
            let start = rng.range(n_actors);
            let mut stepped = None;
            for offset in 0..n_actors {
                let a = (start + offset) % n_actors;
                if let Some(next) = state.step_actor(a) {
                    stepped = Some(next);
                    break;
                }
            }
            let Some(next) = stepped else {
                panic!(
                    "fuzz seed {seed} DEADLOCKED at step {steps}!\nheld_locks={:?}",
                    state.held_locks
                );
            };
            state = next;
            state.check_invariants(false);
            steps += 1;
            assert!(steps < 50_000, "fuzz seed {seed} did not terminate");
        }
        state.check_invariants(true);
        // Verify reparented child is completely drained!
        for sh in &state.lruvecs[1].shards {
            for g in 0..MAX_NR_GENS {
                assert!(sh.gen_lists[g].is_empty());
                assert_eq!(sh.gen_nr_pages[g], 0);
            }
            for list in &sh.classic_lists {
                assert!(list.is_empty());
            }
            for &sz in &sh.classic_zone_size {
                assert_eq!(sz, 0);
            }
        }
    }
}
