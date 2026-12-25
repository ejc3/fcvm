//! Carrying a job out: what a bot does this tick (walk, place, break, leave a block out, give a
//! site up) and which job it takes next. `bots.rs` acts on the answers. Pure.

use crate::map::Grid;
use crate::village::{Job, NEAR, Op, Village, Work};

/// The least time between two blocks placed or broken by one bot. A host runs 128 servers on
/// a fixed CPU budget: this holds a bot to no more blocks a minute than walls and towers of one
/// wool took (docs/fleet/minecraft.md).
pub const BLOCK_MS: u64 = 2_300;
/// An op refused this many times is left out.
pub const TRIES: u32 = 3;
/// A site is given up after this many blocks in a row left out because the bot did not get to
/// where it places them from.
const GIVE_UP: u32 = 3;
/// How long a bot walks straight for a standing column before it asks the pathfinder, how long
/// the pathfinder has, and how soon after asking its "no goal" means anything.
const STRAIGHT_MS: u64 = 6_000;
const PATH_MS: u64 = 15_000;
const SETTLE_MS: u64 = 1_000;
/// The wait after a search for free land that found nothing, doubled each time up to the most.
const MISS_MIN_MS: u64 = 2_000;
const MISS_MAX_MS: u64 = 60_000;

/// How long the walk to a new job may take.
pub const WALK_MS: u64 = 25_000;

/// Whether the walk to a new job, due to end at `until`, is over.
pub fn walk_over(arrived: bool, path_done: bool, now: u64, until: u64) -> bool {
    // No goal is the answer too before the pathfinder has taken the goal up.
    arrived || now >= until || (path_done && now + WALK_MS >= until + SETTLE_MS)
}

/// A job and how far a bot is through it.
#[derive(Debug, Clone)]
pub struct Doing {
    pub job: Job,
    pub at: usize,
    /// Whether the job has been gone over again for what did not take.
    pub again: bool,
}

impl Doing {
    pub fn new(job: Job) -> Self {
        Doing {
            job,
            at: 0,
            again: false,
        }
    }
}

/// What a bot knows of the world as it builds.
pub trait Eyes {
    /// The block at `at`: `Some(None)` for air, `None` where the chunk is not loaded.
    fn there(&self, at: (i32, i32, i32)) -> Option<Option<&str>>;
    /// Whether it stands in the middle of `column`.
    fn stands_at(&self, column: (i32, i32)) -> bool;
    /// How many columns off `column` it is.
    fn columns_off(&self, column: (i32, i32)) -> i32;
    /// Whether the pathfinder has no goal left: it arrived, or it gave up.
    fn path_done(&self) -> bool;
}

/// What to do this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Wait,
    /// Stop walking.
    Halt,
    /// Walk straight round the build towards a column of the ring round it.
    Straight((i32, i32)),
    /// Ask the pathfinder for a column.
    Path((i32, i32)),
    Place(Op),
    /// Break what is at a place.
    Break((i32, i32, i32)),
    /// The job is over: its lot may be taken down later.
    Finish(u32),
    /// The bot cannot get to the site: the job is over.
    GiveUp(u32),
}

#[derive(Debug, Clone)]
pub struct Builder {
    pub doing: Doing,
    /// Walking to the op's standing column until this time; 0 when it stands there.
    walk_until: u64,
    /// When the pathfinder was asked to get there.
    pathed: Option<u64>,
    /// Times this op was tried.
    tries: u32,
    next: u64,
    /// Blocks in a row left out unreached.
    unreached: u32,
}

impl Builder {
    /// A job from its op `doing.at`, the next block not before `next`.
    pub fn new(doing: Doing, next: u64) -> Self {
        Builder {
            doing,
            walk_until: 0,
            pathed: None,
            tries: 0,
            next,
            unreached: 0,
        }
    }

    fn advance(&mut self) {
        self.doing.at += 1;
        (self.tries, self.walk_until, self.pathed) = (0, 0, None);
    }

    pub fn step(&mut self, now: u64, eyes: &impl Eyes) -> Step {
        // Past what needs nothing done.
        while let Some(op) = self.doing.job.ops.get(self.doing.at) {
            // Not loaded: walk there and look.
            let Some(there) = eyes.there(op.at) else {
                break;
            };
            if !self.doing.job.done(self.doing.at, there) {
                break;
            }
            self.advance();
        }
        let job = &self.doing.job;
        if self.doing.at == job.ops.len() {
            let missed = (0..self.doing.at).any(|i| {
                eyes.there(job.ops[i].at)
                    .is_some_and(|there| !job.done(i, there))
            });
            if missed && !self.doing.again {
                (self.doing.at, self.doing.again) = (0, true);
                return Step::Wait;
            }
            return Step::Finish(job.plot);
        }
        let op = job.ops[self.doing.at];
        // Walk to the standing column first: round the build, a few steps over level ground.
        // The pathfinder is for the long walk: a search for every block took 7% more CPU at
        // 256 servers, and it shares the guest's one CPU with the server. A block whose chunk
        // is not loaded is further off than the server sends: only the pathfinder gets there.
        let loaded = eyes.there(op.at).is_some();
        if !loaded || !eyes.stands_at(op.stand) {
            if self.walk_until == 0 {
                self.walk_until = now + STRAIGHT_MS;
            }
            let Some(asked) = self.pathed else {
                if loaded && now < self.walk_until {
                    return Step::Straight(op.stand);
                }
                (self.pathed, self.walk_until) = (Some(now), now + PATH_MS);
                return Step::Path(op.stand);
            };
            // No goal left is arrival only beside the spot: further off, it gave up.
            let ended = eyes.path_done() && now >= asked + SETTLE_MS;
            if now >= self.walk_until || (ended && eyes.columns_off(op.stand) > 2) {
                self.advance();
                self.unreached += 1;
                if self.unreached >= GIVE_UP {
                    self.doing.at = self.doing.job.ops.len();
                    return Step::GiveUp(self.doing.job.plot);
                }
                return Step::Halt;
            }
            return if ended && loaded {
                Step::Straight(op.stand)
            } else {
                Step::Wait
            };
        }
        self.unreached = 0;
        if self.walk_until != 0 {
            (self.walk_until, self.pathed) = (0, None);
            return Step::Halt;
        }
        if now < self.next {
            return Step::Wait;
        }
        if self.tries >= TRIES {
            self.advance();
            return Step::Wait;
        }
        (self.tries, self.next) = (self.tries + 1, now + BLOCK_MS);
        match op.work {
            Work::Place { .. } if !eyes.there(op.at).is_some_and(|b| op.blocked_by(b)) => {
                Step::Place(op)
            }
            _ => Step::Break(op.at),
        }
    }
}

/// A search for free land that found nothing.
#[derive(Debug, Clone, Copy)]
struct Miss {
    /// The map and the lots as they were.
    seen: Seen,
    at: u64,
    wait: u64,
}

/// What a search's answer turns on: the map, and the lots and those finished.
type Seen = (u64, (usize, usize));

impl Miss {
    /// Whether to search again: a build started or finished is searched for at once, a map that
    /// changed once the wait is over, and one that stays the same after the longest wait
    /// (another seed may find room).
    fn over(&self, seen: Seen, now: u64) -> bool {
        let wait = if self.seen.0 == seen.0 {
            MISS_MAX_MS
        } else {
            self.wait
        };
        self.seen.1 != seen.1 || now >= self.at + wait
    }

    /// The miss after `last`, each wait twice the one before.
    fn after(last: Option<Miss>, seen: Seen, now: u64) -> Miss {
        let wait = last.map_or(MISS_MIN_MS, |m| (m.wait * 2).min(MISS_MAX_MS));
        Miss {
            seen,
            at: now,
            wait,
        }
    }
}

/// What the map's columns hold, in one number (FNV-1a).
fn stamp(grid: &Grid) -> u64 {
    grid.cells.iter().fold(0xcbf29ce484222325, |h, c| {
        (h ^ (u64::from(c.material) << 8 | u64::from(c.height))).wrapping_mul(0x100000001b3)
    })
}

/// What the bots have built, and the job each has put down (reseeded, or driven).
#[derive(Debug, Default)]
pub struct Plans {
    pub village: Village,
    put_down: Vec<Option<Doing>>,
    /// Reseeded, and not yet started on something of its own.
    own: Vec<bool>,
    miss: Option<Miss>,
    /// Each bot's last search close by that found nothing.
    close: Vec<Option<Miss>>,
}

impl Plans {
    pub fn new(bots: usize) -> Self {
        Plans {
            put_down: vec![None; bots],
            own: vec![false; bots],
            close: vec![None; bots],
            ..Plans::default()
        }
    }

    /// Bot `n` leaves this job until it next looks for work. It holds one: a second is
    /// dropped, and its lot may be taken down like any other.
    pub fn put_down(&mut self, n: usize, doing: Option<Doing>) {
        match (&self.put_down[n], doing) {
            (None, doing) => self.put_down[n] = doing,
            (Some(_), Some(dropped)) => self.village.finished(dropped.job.plot),
            (Some(_), None) => {}
        }
    }

    /// A new session or scene: what each bot does next is its own choice.
    pub fn reseeded(&mut self) {
        self.own.fill(true);
        // A new seed looks at once.
        self.close.fill(None);
    }

    /// The next job for bot `n` at column `from`. `near`: it is to start close by (just
    /// reseeded, or just out of the water); `reach` is the whole map's. A bot just reseeded
    /// starts something no other copy of this tile holds, before the job it had.
    #[allow(clippy::too_many_arguments)]
    pub fn next_job(
        &mut self,
        grid: &Grid,
        from: (i32, i32),
        n: usize,
        seed: u64,
        near: bool,
        reach: i32,
        now: u64,
    ) -> Option<Doing> {
        let mut held = None;
        if self.own[n] || near {
            let seen = (stamp(grid), self.village.counts());
            if self.close[n].is_none_or(|m| m.over(seen, now)) {
                if self.own[n]
                    && let Some(job) = self.village.own(grid, from, n, seed)
                {
                    (self.own[n], self.close[n]) = (false, None);
                    return Some(Doing::new(job));
                }
                if near {
                    held = self.village.plan(grid, from, n, seed, NEAR).map(Doing::new);
                }
                self.close[n] = held
                    .is_none()
                    .then(|| Miss::after(self.close[n], seen, now));
            }
        }
        if held.is_none() {
            // A job taken up again is nothing of the bot's own.
            if let Some(doing) = self.put_down[n].take() {
                return Some(doing);
            }
            if !near {
                held = self.search(grid, from, n, seed, reach, now);
            }
        }
        if held.is_some() {
            self.own[n] = false;
        }
        held
    }

    /// A build anywhere on the map. A search that found no room is not made again while the
    /// map and the lots stay as they were, nor, when they change, before its wait is over.
    fn search(
        &mut self,
        grid: &Grid,
        from: (i32, i32),
        n: usize,
        seed: u64,
        reach: i32,
        now: u64,
    ) -> Option<Doing> {
        let seen = (stamp(grid), self.village.counts());
        if let Some(m) = self.miss
            && m.seen.1 == seen.1
        {
            if !m.over(seen, now) {
                return None;
            }
            // Nothing else to build for that long: what kept the bots from a site may be gone.
            if now >= m.at + MISS_MAX_MS {
                self.village.forgive();
            }
        }
        let job = self.village.plan(grid, from, n, seed, reach);
        self.miss = job.is_none().then(|| Miss::after(self.miss, seen, now));
        job.map(Doing::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::map::{Cell, Region};
    use crate::palette;
    use crate::village::{Block, Face, Kind, Rect};

    /// A bot that goes nowhere by itself.
    struct Fake {
        loaded: bool,
        /// How far it is from any standing column; 0 is standing there.
        off: i32,
        path_done: bool,
    }

    impl Eyes for Fake {
        fn there(&self, _: (i32, i32, i32)) -> Option<Option<&str>> {
            self.loaded.then_some(None)
        }
        fn stands_at(&self, _: (i32, i32)) -> bool {
            self.off == 0
        }
        fn columns_off(&self, _: (i32, i32)) -> i32 {
            self.off
        }
        fn path_done(&self) -> bool {
            self.path_done
        }
    }

    fn job(plot: u32, ops: i32) -> Job {
        Job {
            plot,
            kind: Kind::Fence,
            rect: Rect {
                x0: 0,
                z0: 0,
                x1: ops,
                z1: 0,
            },
            ops: (0..ops)
                .map(|x| Op {
                    at: (x, 71, 0),
                    work: Work::Place {
                        block: Block::OakFence,
                        face: Face::Up,
                    },
                    stand: (x, 1),
                })
                .collect(),
        }
    }

    /// Ticks of 100 ms until the job is finished: the time taken and the steps seen, or `None`
    /// if it is not over within ten minutes.
    fn run(b: &mut Builder, eyes: &Fake) -> (Option<u64>, Vec<Step>) {
        let mut seen = Vec::new();
        for now in (1_000..600_000).step_by(100) {
            let step = b.step(now, eyes);
            if step != Step::Wait {
                seen.push(step);
            }
            if matches!(step, Step::Finish(_) | Step::GiveUp(_)) {
                return (Some(now), seen);
            }
        }
        (None, seen)
    }

    fn paths(steps: &[Step]) -> usize {
        steps.iter().filter(|s| matches!(s, Step::Path(_))).count()
    }

    #[test]
    fn a_block_whose_chunk_is_not_loaded_is_walked_to_and_then_given_up() {
        let mut b = Builder::new(Doing::new(job(7, 40)), 0);
        let (over, seen) = run(
            &mut b,
            &Fake {
                loaded: false,
                off: 40,
                path_done: false,
            },
        );
        assert!(
            matches!(seen.first(), Some(Step::Path((0, 1)))),
            "{:?}",
            seen.first()
        );
        assert!(over.is_some_and(|t| t < 60_000), "{over:?}");
        assert_eq!(seen.last(), Some(&Step::GiveUp(7)));
    }

    #[test]
    fn a_site_that_cannot_be_reached_is_given_up_after_three_blocks() {
        // the pathfinder stops with the bot still far off: it gave up
        let mut b = Builder::new(Doing::new(job(7, 40)), 0);
        let (over, seen) = run(
            &mut b,
            &Fake {
                loaded: true,
                off: 20,
                path_done: true,
            },
        );
        assert_eq!(paths(&seen), 3, "{over:?}");
        assert!(over.is_some_and(|t| t < 30_000), "{over:?}");
        // one still searching has its time, and then the same
        let mut b = Builder::new(Doing::new(job(7, 40)), 0);
        let (over, seen) = run(
            &mut b,
            &Fake {
                loaded: true,
                off: 20,
                path_done: false,
            },
        );
        assert_eq!(paths(&seen), 3, "{over:?}");
        assert!(over.is_some_and(|t| t < 70_000), "{over:?}");
    }

    #[test]
    fn a_path_that_ends_beside_the_spot_is_walked_the_rest_of_the_way() {
        let mut b = Builder::new(Doing::new(job(7, 3)), 0);
        let beside = Fake {
            loaded: true,
            off: 1,
            path_done: true,
        };
        let mut straight = 0;
        for now in (1_000..12_000).step_by(100) {
            match b.step(now, &beside) {
                Step::Straight(_) if now > 9_000 => straight += 1,
                Step::Finish(_) => panic!("given up beside the spot"),
                _ => {}
            }
        }
        assert!(straight > 0);
        assert_eq!(b.doing.at, 0);
    }

    #[test]
    fn a_walk_just_asked_for_is_not_over_because_the_pathfinder_has_no_goal_yet() {
        let until = 1_000 + WALK_MS;
        assert!(!walk_over(false, true, 1_050, until));
        assert!(walk_over(false, true, 3_000, until));
        assert!(walk_over(true, false, 1_050, until));
        assert!(walk_over(false, false, until, until));
    }

    #[test]
    fn a_refused_block_is_tried_three_times_and_left() {
        let mut b = Builder::new(Doing::new(job(7, 2)), 0);
        let (over, seen) = run(
            &mut b,
            &Fake {
                loaded: true,
                off: 0,
                path_done: true,
            },
        );
        let placed = seen.iter().filter(|s| matches!(s, Step::Place(_))).count();
        // two ops, three tries each, and the job gone over once more
        assert_eq!(placed, 12);
        assert!(over.is_some());
    }

    fn flat(side: u32, material: &str) -> Grid {
        let mut g = Grid::new(Region {
            x0: 0,
            z0: 0,
            w: side,
            h: side,
        });
        g.cells.fill(Cell::new(palette::index(material), 70));
        g.ground = g.cells.clone();
        g
    }

    /// A village at its cap, everything in it finished.
    fn full(plans: &mut Plans, g: &Grid) {
        for i in 0..24 {
            let d = plans
                .next_job(g, (64, 64), 0, i, false, 128, i * 10_000)
                .unwrap();
            plans.village.finished(d.job.plot);
        }
        assert_eq!(plans.village.len(), 24);
    }

    #[test]
    fn a_copy_of_a_full_village_builds_something_of_its_own_before_the_job_put_down() {
        let g = flat(128, "grass");
        for seed in 0..10 {
            let mut plans = Plans::new(3);
            full(&mut plans, &g);
            // the take-down the source and the copy both hold
            let held = plans.next_job(&g, (64, 64), 0, 99, false, 128, 0).unwrap();
            plans.put_down(0, Some(held.clone()));
            plans.reseeded();
            let own = plans.next_job(&g, (64, 64), 0, seed, true, 128, 0).unwrap();
            assert_ne!(own.job.plot, held.job.plot, "seed {seed}: the job put down");
            assert!(
                own.job.ops.len() <= 30,
                "{:?} {}",
                own.job.kind,
                own.job.ops.len()
            );
            let (x, _, z) = own.job.ops[0].at;
            assert!((x - 64).abs() <= 24 && (z - 64).abs() <= 24, "{x} {z}");
            // and only once: then the job put down
            plans.village.finished(own.job.plot);
            let next = plans
                .next_job(&g, (64, 64), 0, seed + 1, true, 128, 0)
                .unwrap();
            assert_eq!(next.job.plot, held.job.plot);
        }
    }

    #[test]
    fn a_second_job_put_down_does_not_drop_the_first() {
        let g = flat(128, "grass");
        let mut plans = Plans::new(3);
        let a = plans.next_job(&g, (30, 30), 0, 1, false, 128, 0).unwrap();
        let b = plans.next_job(&g, (90, 90), 0, 2, false, 128, 0).unwrap();
        plans.put_down(0, Some(a.clone()));
        plans.put_down(0, Some(b.clone()));
        // the one dropped gives its place back
        assert!(plans.village.is_done(b.job.plot));
        assert!(!plans.village.is_done(a.job.plot));
        let next = plans.next_job(&g, (30, 30), 0, 3, false, 128, 0).unwrap();
        assert_eq!(next.job.plot, a.job.plot);
    }

    #[test]
    fn sites_given_up_are_tried_again_when_nothing_else_is_left() {
        let g = flat(16, "grass");
        let mut plans = Plans::new(3);
        let mut now = 0;
        let mut given = Vec::new();
        while let Some(d) = plans.next_job(&g, (8, 8), 0, now, false, 16, now) {
            plans.village.given_up(d.job.plot);
            given.push(d.job.plot);
            now += 100_000;
            assert!(given.len() < 100, "the same sites again and again");
        }
        // the search above missed at `now`
        let mut ask = |t| plans.next_job(&g, (8, 8), 0, 1, false, 16, now + t);
        assert!(ask(30_000).is_none());
        let again = ask(61_000).expect("no site is tried again");
        assert!(given.contains(&again.job.plot));
    }

    #[test]
    fn a_build_finished_is_searched_for_at_once() {
        let g = flat(16, "grass");
        let mut plans = Plans::new(3);
        let mut held = Vec::new();
        // fill the map, leaving every build unfinished
        let mut now = 0;
        while let Some(d) = plans.next_job(&g, (8, 8), 0, now, false, 16, now) {
            held.push(d.job.plot);
            now += 100_000;
        }
        plans.village.finished(held[0]);
        assert!(
            plans
                .next_job(&g, (8, 8), 1, 7, false, 16, now + 1)
                .is_some()
        );
    }

    #[test]
    fn a_reseeded_bot_with_no_room_looks_again_only_when_something_may_have_changed() {
        let sea = flat(64, "water");
        let mut plans = Plans::new(3);
        plans.reseeded();
        let ask = |plans: &mut Plans, t: u64| {
            assert!(plans.next_job(&sea, (32, 32), 0, t, true, 64, t).is_none());
        };
        ask(&mut plans, 0);
        let first = plans.village.searches;
        for t in 1..50 {
            ask(&mut plans, t * 1_000);
        }
        assert_eq!(plans.village.searches, first);
        ask(&mut plans, MISS_MAX_MS);
        assert_eq!(plans.village.searches, 2 * first);
        // a new seed looks at once
        plans.reseeded();
        ask(&mut plans, MISS_MAX_MS + 1_000);
        assert_eq!(plans.village.searches, 3 * first);
    }

    #[test]
    fn a_job_taken_up_again_is_not_the_bots_own() {
        let g = flat(16, "grass");
        let mut plans = Plans::new(3);
        let mut held = Vec::new();
        let mut now = 0;
        while let Some(d) = plans.next_job(&g, (8, 8), 0, now, false, 16, now) {
            held.push(d);
            now += 100_000;
        }
        plans.put_down(0, held.pop());
        plans.reseeded();
        assert!(plans.next_job(&g, (8, 8), 0, 7, true, 16, now).is_some());
        assert!(plans.own[0], "it has started nothing of its own");
    }

    /// A bot standing where it needs to, in a world holding these blocks.
    struct Holds(std::collections::HashMap<(i32, i32, i32), &'static str>);

    impl Eyes for Holds {
        fn there(&self, at: (i32, i32, i32)) -> Option<Option<&str>> {
            Some(self.0.get(&at).copied())
        }
        fn stands_at(&self, _: (i32, i32)) -> bool {
            true
        }
        fn columns_off(&self, _: (i32, i32)) -> i32 {
            0
        }
        fn path_done(&self) -> bool {
            true
        }
    }

    /// The places broken and placed at before the job is over.
    fn touched(doing: Doing, world: &Holds) -> Vec<(i32, i32, i32)> {
        let mut b = Builder::new(doing, 0);
        let mut touched = Vec::new();
        for now in (1_000..600_000).step_by(100) {
            match b.step(now, world) {
                Step::Place(op) => touched.push(op.at),
                Step::Break(at) => touched.push(at),
                Step::Finish(_) => return touched,
                _ => {}
            }
        }
        panic!("never finished");
    }

    #[test]
    fn a_take_down_leaves_a_block_that_is_not_the_one_the_build_put_there() {
        let mut down = job(7, 3);
        for op in &mut down.ops {
            op.work = Work::Dig {
                was: Block::OakFence,
            };
        }
        let world = Holds([((0, 71, 0), "oak_fence"), ((1, 71, 0), "bricks")].into());
        let broken = touched(Doing::new(down), &world);
        assert!(broken.iter().all(|&at| at == (0, 71, 0)), "{broken:?}");
        assert!(!broken.is_empty());
    }

    #[test]
    fn a_visitors_block_where_the_build_goes_is_left_and_a_flower_is_not() {
        let world = Holds([((0, 71, 0), "red_wool"), ((1, 71, 0), "poppy")].into());
        let touched = touched(Doing::new(job(7, 2)), &world);
        assert!(
            !touched.is_empty() && touched.iter().all(|&at| at == (1, 71, 0)),
            "{touched:?}"
        );
    }

    #[test]
    fn a_block_put_in_a_paused_jobs_way_is_left() {
        let mut plans = Plans::new(1);
        let mut doing = Doing::new(job(7, 3));
        doing.at = 1;
        plans.put_down(0, Some(doing));
        let resumed = plans.put_down[0].take().unwrap();
        let world = Holds([((0, 71, 0), "oak_fence"), ((2, 71, 0), "glass")].into());
        let touched = touched(resumed, &world);
        assert!(
            !touched.is_empty() && touched.iter().all(|&at| at == (1, 71, 0)),
            "{touched:?}"
        );
    }

    #[test]
    fn a_search_that_found_nothing_is_not_made_again_until_something_changed() {
        let mut sea = flat(64, "water");
        let mut plans = Plans::new(3);
        for t in 0..50 {
            assert!(
                plans
                    .next_job(&sea, (32, 32), 0, t, false, 64, t * 1_000)
                    .is_none()
            );
        }
        assert_eq!(plans.village.searches, 1);
        // and once the longest wait is over, since another seed may find room
        assert!(
            plans
                .next_job(&sea, (32, 32), 0, 1, false, 64, 61_000)
                .is_none()
        );
        assert_eq!(plans.village.searches, 2);
        // a map that keeps changing: further and further apart
        for t in 100..220 {
            sea.cells[t as usize] = Cell::new(palette::index("sand"), 70);
            assert!(
                plans
                    .next_job(&sea, (32, 32), 0, t, false, 64, t * 1_000)
                    .is_none()
            );
        }
        let again = plans.village.searches - 2;
        assert!(
            (2..=8).contains(&again),
            "{again} searches in two minutes of change"
        );
        // room made: found within the longest wait
        let land = flat(64, "grass");
        assert!((220..300).any(|t| {
            plans
                .next_job(&land, (32, 32), 0, t, false, 64, t * 1_000)
                .is_some()
        }));
    }
}
