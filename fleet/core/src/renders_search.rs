//! Pages mode: a side's search for the number of renders in flight its CPUs carry.
//!
//! A pure function of what it is fed: completed renders (which page, how long, whether it
//! succeeded, and the level it started at), the side cgroup's cumulative CPU pressure, and
//! the time. It reads no clock and no file, so the same inputs give the same decisions, a
//! recorded run can be replayed in a test, and the live wall and the benchmark run one
//! rule. Both sides use it with the same [`SearchParams`].
//!
//! The rule:
//!
//! - **Baseline.** At one in flight, each page's median render time.
//! - **Step.** Until the side has first spiked, the renders in flight double (1, 2, 4, up
//!   to its most). The first spike or failure on a doubled step goes back to the last level
//!   that held, and from there, as after it, a step is one more render in flight. Pages are
//!   taken in rotation by the caller, so every page has its turn at every level.
//! - **Dwell.** A level is judged once every page has `min_renders` renders that started at
//!   it (the slowest page sets the time), or after `dwell_max_ms`.
//! - **Spike.** For each page, its median at the level over its own baseline; the level's
//!   figure is the median of those over the pages. The level spiked when that is above
//!   `ratio`, or when the share of the dwell in which some task of the side waited for a CPU
//!   is above `pressure`.
//! - **Back-off.** To the level below, which held: it becomes the limit.
//! - **Hold.** After a back-off a side holds its level for `hold_ms` (five minutes), then
//!   tries one more render in flight: one probe per hold. A probe that spikes goes back and
//!   holds again; one that does not becomes the limit and is held. At the end of each hold
//!   the held level is judged over the whole hold first, and steps down if it no longer
//!   holds (a level that held alone may not once the other side is at its own limit).
//! - **Failure.** A failed render at the level backs off at once, to half.
//!
//! An overlay changes the pages and not the CPUs, so it does not start the search again: a
//! side first renders each page once, as many in flight as it may run (the refresh pass), so
//! every tile shows the change soon. A dwell is a sum over the time the side renders the
//! captured pages: samples, time, CPU pressure and completed renders add up over its
//! stretches, and it ends and is judged as one in a single piece would. While other pages
//! are up, a pass runs or a drain runs, nothing is added and nothing is decided but a
//! failure. So visitors who keep other pages up hold a side where it is, a side that has
//! yet to take its baseline at one in flight.
//!
//! The other side's load makes this side's renders slower without sharing a core with it, so
//! a baseline taken while the other side was idle reads its load as this side's
//! oversubscription. [`Pair`] has each side take its baseline again, one at a time, once
//! both have found a limit.

use crate::renders::{BackOff, CurvePoint, Search, SearchPhase, SpikeCause};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchParams {
    /// Render time at a level over the time at one in flight, above which the level spiked.
    pub ratio: f64,
    /// The share of a dwell with some task of the side waiting for a CPU, above which the
    /// level spiked.
    pub pressure: f64,
    /// Renders every page completes at a level before it is judged.
    pub min_renders: u32,
    /// The longest a level waits for them.
    pub dwell_max_ms: u64,
    /// How long a side holds its level after a back-off, or after a probe that held, before
    /// it tries one more render in flight.
    pub hold_ms: u64,
    /// The most renders in flight the side may run (its engines, its memory).
    pub max_in_flight: u32,
}

impl Default for SearchParams {
    fn default() -> Self {
        SearchParams {
            ratio: 1.25,
            pressure: 0.15,
            min_renders: 3,
            dwell_max_ms: 90_000,
            hold_ms: 300_000,
            max_in_flight: 64,
        }
    }
}

/// One completed render, as the search needs it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Render {
    /// The page's index in the wall's order.
    pub page: usize,
    pub ms: f64,
    pub ok: bool,
    /// The level the side ran (the renders in flight it was asked to keep) when this one
    /// started. A side kept below its level by something else (an engine being started
    /// again) still tags its renders with the level.
    pub level: u32,
    /// The side's dwell epoch ([`LimitSearch::epoch`]) when this one started. A render that
    /// ends in a later dwell says nothing about that dwell, even at the same level (a 5, 6,
    /// 5 probe), so it counts toward the rate only.
    pub epoch: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Baseline,
    Adding,
    Holding,
}

/// What a level measured over its dwell.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Measured {
    ratio: Option<f64>,
    pressure: Option<f64>,
    renders_per_s: f64,
    render_ms: Option<f64>,
}

/// Where a page is in a refresh pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refresh {
    Waiting,
    Out,
    Done,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LimitSearch {
    params: SearchParams,
    pages: usize,
    level: u32,
    /// Moves every time a dwell begins and never goes back, a restart included.
    epoch: u64,
    phase: Phase,
    baseline: Vec<Option<f64>>,
    /// The pages are as captured. A dwell accumulates on those alone: its samples, its
    /// time and its CPU pressure add up over the stretches they are up.
    plain: bool,
    /// When the pages last changed.
    changed_ms: Option<u64>,
    /// A baseline taken again was given up to an overlay, and is still to be taken.
    retake_due: bool,
    /// Render times of the renders that started at the current level, by page.
    at_level: Vec<Vec<f64>>,
    failed_at_level: u32,
    /// Still doubling: no step has spiked and no limit has been held.
    doubling: bool,
    /// The last level that held on the way up.
    held: u32,
    /// Gone back from a doubled step, and no render of the dwell has ended: the ones above
    /// its level may still run.
    draining: bool,
    /// Renders completed while the current dwell accumulated, whatever level they started
    /// at: the level's rate.
    completed: u32,
    /// When the current dwell began; none before the first step.
    since_ms: Option<u64>,
    /// The dwell's time, the part of it with a CPU pressure reading, and the waiting there.
    ran_ms: u64,
    read_ms: u64,
    waited_usec: u64,
    /// The time and pressure total the dwell accumulates from. None while it does not:
    /// other pages are up, a pass or a drain runs, or no step has been made since.
    mark: Option<(u64, Option<u64>)>,
    hold_until_ms: u64,
    limit: Option<u32>,
    backed_off: Option<BackOff>,
    curve: BTreeMap<u32, (f64, f64)>,
    /// The level to go back to once a baseline taken again is done.
    return_to: Option<u32>,
    /// The refresh pass under way, by page.
    refresh: Option<Vec<Refresh>>,
    /// The side runs nothing on this host (`--max-fcvm 0`): no search, no level, and it
    /// does not hold the other side's baseline back.
    off: bool,
}

/// A render time for a set of renders of several pages: the mean over the pages of each
/// page's median, which is the time to render one of each page divided by the pages. Pages
/// with no render are left out; none with no render at all.
///
/// Not the median over all the renders. The pages differ by an order of magnitude, the
/// median over all of them falls between two groups of pages, and one render more of a
/// fast or of a slow page moves it from one group to the other.
pub fn page_mean_ms<'a>(by_page: impl IntoIterator<Item = &'a [f64]>) -> Option<f64> {
    let medians: Vec<f64> = by_page.into_iter().filter_map(median).collect();
    (!medians.is_empty()).then(|| medians.iter().sum::<f64>() / medians.len() as f64)
}

fn median(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut v = values.to_vec();
    v.sort_by(|a, b| a.total_cmp(b));
    let n = v.len();
    Some(if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    })
}

impl LimitSearch {
    pub fn new(params: SearchParams, pages: usize) -> Self {
        LimitSearch {
            params,
            pages,
            level: 1,
            epoch: 0,
            phase: Phase::Baseline,
            baseline: vec![None; pages],
            plain: true,
            changed_ms: None,
            retake_due: false,
            at_level: vec![Vec::new(); pages],
            failed_at_level: 0,
            doubling: true,
            held: 1,
            draining: false,
            completed: 0,
            since_ms: None,
            ran_ms: 0,
            read_ms: 0,
            waited_usec: 0,
            mark: None,
            hold_until_ms: 0,
            limit: None,
            backed_off: None,
            curve: BTreeMap::new(),
            return_to: None,
            refresh: None,
            off: false,
        }
    }

    /// The side runs nothing here. A restart keeps it.
    pub fn set_off(&mut self) {
        self.off = true;
    }

    /// The most renders in flight this side may run (its workers, its engines, its memory).
    /// The sides share every other parameter; this one is each side's own, and a restart
    /// keeps it. A level above the new most comes down now, and so do the limit and the
    /// level a baseline taken again goes back to.
    pub fn set_max_in_flight(&mut self, most: u32) {
        self.params.max_in_flight = most.max(1);
        let most = self.params.max_in_flight;
        self.limit = self.limit.map(|l| l.min(most));
        self.return_to = self.return_to.map(|l| l.min(most));
        self.held = self.held.min(most);
        if self.level > self.params.max_in_flight {
            self.level = self.params.max_in_flight;
            for v in &mut self.at_level {
                v.clear();
            }
            self.failed_at_level = 0;
            self.completed = 0;
            // a pass's renders are told apart by the epoch: it stays for them
            self.epoch += u64::from(self.refresh.is_none());
        }
    }

    /// Render every page but the `skipped` once before the search goes on.
    pub fn start_refresh(&mut self, skipped: impl Fn(usize) -> bool) {
        let pass: Vec<Refresh> = (0..self.pages)
            .map(|p| match skipped(p) {
                true => Refresh::Done,
                false => Refresh::Waiting,
            })
            .collect();
        self.refresh = (!self.off && pass.contains(&Refresh::Waiting)).then_some(pass);
        self.mark = None;
    }

    pub fn refreshing(&self) -> bool {
        self.refresh.is_some()
    }

    /// The next page of the pass to render; none once each has been handed out.
    pub fn take_refresh(&mut self) -> Option<usize> {
        let pass = self.refresh.as_mut()?;
        let page = pass.iter().position(|p| *p == Refresh::Waiting)?;
        pass[page] = Refresh::Out;
        Some(page)
    }

    /// A page taken for the pass was not rendered after all.
    pub fn give_back(&mut self, page: usize) {
        if let Some(p) = self.refresh.as_mut().and_then(|r| r.get_mut(page)) {
            if *p == Refresh::Out {
                *p = Refresh::Waiting;
            }
        }
    }

    /// The dwell the side is in; a render is tagged with it when it starts.
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Renders in flight the side should run now.
    pub fn in_flight(&self) -> u32 {
        if self.off {
            0
        } else if self.refresh.is_some() {
            self.params.max_in_flight
        } else {
            self.level
        }
    }

    /// The highest level that held, once the side has stepped back from a spike or reached
    /// the most it may run.
    pub fn limit(&self) -> Option<u32> {
        self.limit
    }

    /// The side found a limit (it stepped back from a spike, or reached the most it may
    /// run) and holds a level.
    pub fn settled(&self) -> bool {
        self.off || self.limit.is_some() && self.phase == Phase::Holding && !self.refreshing()
    }

    /// The pages have not changed for a longest dwell.
    fn quiet(&self, now_ms: u64) -> bool {
        self.changed_ms
            .is_none_or(|t| now_ms.saturating_sub(t) >= self.params.dwell_max_ms)
    }

    pub fn taking_baseline(&self) -> bool {
        self.phase == Phase::Baseline
    }

    /// A render completed. It counts toward the rate of the level the side runs now. Its
    /// time and its failure say something about the dwell it started in only, so one that
    /// started at another level or in an earlier dwell is not kept beyond that.
    pub fn render(&mut self, r: Render) {
        if r.page >= self.pages {
            return;
        }
        if let Some(pass) = &mut self.refresh {
            // one attempt a page, failed or not; a render of an earlier epoch is not it
            if r.epoch == self.epoch && pass[r.page] == Refresh::Out {
                pass[r.page] = Refresh::Done;
                if pass.iter().all(|p| *p == Refresh::Done) {
                    self.refresh = None;
                    self.epoch += 1;
                }
            }
            return;
        }
        if r.ok && self.mark.is_some() {
            self.completed += 1;
        }
        if r.level != self.level || r.epoch != self.epoch {
            return;
        }
        if !r.ok {
            self.failed_at_level += 1;
        } else if self.plain && r.ms.is_finite() && r.ms >= 0.0 {
            self.at_level[r.page].push(r.ms);
        }
    }

    fn begin(&mut self, now_ms: u64, pressure_usec: Option<u64>) {
        self.epoch += 1;
        for v in &mut self.at_level {
            v.clear();
        }
        self.failed_at_level = 0;
        self.completed = 0;
        self.since_ms = Some(now_ms);
        (self.ran_ms, self.read_ms, self.waited_usec) = (0, 0, 0);
        self.mark = self.plain.then_some((now_ms, pressure_usec));
    }

    /// The dwell starts from here: nothing of the drain is in it.
    fn end_drain(&mut self) {
        self.draining = false;
        self.completed = 0;
        (self.ran_ms, self.read_ms, self.waited_usec) = (0, 0, 0);
    }

    /// The time since the mark is the dwell's.
    fn accumulate(&mut self, now_ms: u64, pressure_usec: Option<u64>) {
        if let Some((at, was)) = self.mark {
            let ms = now_ms.saturating_sub(at);
            self.ran_ms += ms;
            if let (Some(a), Some(b)) = (was, pressure_usec) {
                if b >= a {
                    self.read_ms += ms;
                    self.waited_usec += b - a;
                }
            }
        }
        self.mark = Some((now_ms, pressure_usec));
    }

    fn dwell_done(&self) -> bool {
        self.ran_ms >= self.params.dwell_max_ms
            || self
                .at_level
                .iter()
                .all(|v| v.len() >= self.params.min_renders as usize)
    }

    fn measure(&self) -> Measured {
        let dwell_ms = self.ran_ms.max(1);
        let mut ratios = Vec::new();
        for (page, times) in self.at_level.iter().enumerate() {
            if let (Some(m), Some(base)) = (median(times), self.baseline[page]) {
                if base > 0.0 {
                    ratios.push(m / base);
                }
            }
        }
        // A figure from fewer than half the pages is not the level's.
        let ratio = (ratios.len() * 2 >= self.pages.max(1))
            .then(|| median(&ratios))
            .flatten();
        let pressure =
            (self.read_ms > 0).then(|| self.waited_usec as f64 / 1000.0 / self.read_ms as f64);
        Measured {
            ratio,
            pressure,
            renders_per_s: f64::from(self.completed) * 1000.0 / dwell_ms as f64,
            render_ms: page_mean_ms(self.at_level.iter().map(Vec::as_slice)),
        }
    }

    fn record(&mut self, m: &Measured) {
        if let Some(ms) = m.render_ms {
            self.curve.insert(self.level, (m.renders_per_s, ms));
        }
    }

    fn spiked(&self, m: &Measured) -> Option<SpikeCause> {
        if m.ratio.is_some_and(|r| r > self.params.ratio) {
            Some(SpikeCause::RenderTime)
        } else if m.pressure.is_some_and(|p| p > self.params.pressure) {
            Some(SpikeCause::CpuPressure)
        } else {
            None
        }
    }

    /// A doubled step spiked or failed with untried levels below it: back to the last one
    /// that held and up from there by one. No limit is found yet.
    fn overshot(&mut self, now_ms: u64, pressure: Option<u64>) -> bool {
        if !(self.doubling && self.level > self.held + 1) {
            return false;
        }
        self.doubling = false;
        self.level = self.held + 1;
        self.begin(now_ms, pressure);
        self.draining = true;
        true
    }

    fn back_off(&mut self, cause: SpikeCause, m: &Measured, now_ms: u64, pressure: Option<u64>) {
        self.doubling = false;
        let from = self.level;
        self.level = if cause == SpikeCause::Failed {
            (from / 2).max(1)
        } else {
            from.saturating_sub(1).max(1)
        };
        self.limit = Some(self.level);
        self.backed_off = Some(BackOff {
            from,
            cause,
            ratio: m.ratio,
            pressure: m.pressure,
            at: now_ms,
        });
        self.phase = Phase::Holding;
        self.hold_until_ms = now_ms + self.params.hold_ms;
        self.begin(now_ms, pressure);
    }

    fn hold(&mut self, now_ms: u64, pressure: Option<u64>) {
        self.doubling = false;
        self.phase = Phase::Holding;
        self.hold_until_ms = now_ms + self.params.hold_ms;
        self.begin(now_ms, pressure);
    }

    /// One decision, to be made about once a second. `pressure_usec` is the side cgroup's
    /// cumulative `some` time from `cpu.pressure`, when it can be read. Returns the renders
    /// in flight the side should run from now.
    pub fn step(&mut self, now_ms: u64, pressure_usec: Option<u64>) -> u32 {
        if self.off {
            return 0;
        }
        if self.refresh.is_some() {
            return self.in_flight();
        }
        if self.since_ms.is_none() {
            self.begin(now_ms, pressure_usec);
            return self.level;
        }
        // A drain's time counts only for what a failure in it reports: it is dropped when
        // the drain ends.
        if self.plain {
            self.accumulate(now_ms, pressure_usec);
        }
        if self.failed_at_level > 0 && self.phase != Phase::Baseline && self.level > 1 {
            if !self.overshot(now_ms, pressure_usec) {
                let m = self.measure();
                self.back_off(SpikeCause::Failed, &m, now_ms, pressure_usec);
            }
            return self.level;
        }
        // Under other pages nothing accumulates and nothing is decided but a failure.
        if !self.plain {
            return self.level;
        }
        if self.draining {
            // A render of this dwell starts only once fewer than its level are in flight,
            // so one that has ended says the excess is gone: the dwell accumulates from here.
            let waited_out = self
                .since_ms
                .is_some_and(|t| now_ms.saturating_sub(t) >= self.params.dwell_max_ms);
            if waited_out || self.failed_at_level > 0 || self.at_level.iter().any(|v| !v.is_empty())
            {
                self.end_drain();
                self.mark = Some((now_ms, pressure_usec));
            }
            return self.level;
        }
        match self.phase {
            Phase::Baseline => {
                if !self.dwell_done() {
                    return self.level;
                }
                for page in 0..self.pages {
                    if let Some(m) = median(&self.at_level[page]) {
                        self.baseline[page] = Some(m);
                    }
                }
                let m = self.measure();
                self.record(&m);
                match self.return_to.take() {
                    Some(level) => {
                        self.level = level;
                        self.hold(now_ms, pressure_usec);
                    }
                    None => {
                        self.phase = Phase::Adding;
                        self.level = 2.min(self.params.max_in_flight.max(1));
                        self.begin(now_ms, pressure_usec);
                    }
                }
            }
            Phase::Adding => {
                if !self.dwell_done() {
                    return self.level;
                }
                let m = self.measure();
                self.record(&m);
                if let Some(cause) = self.spiked(&m) {
                    if !self.overshot(now_ms, pressure_usec) {
                        self.back_off(cause, &m, now_ms, pressure_usec);
                    }
                } else if self.level >= self.params.max_in_flight || self.backed_off.is_some() {
                    // The most the side may run, or a probe that held: this is the limit now,
                    // held for a whole hold before the next probe.
                    self.limit = Some(self.level);
                    self.hold(now_ms, pressure_usec);
                } else {
                    self.held = self.level;
                    self.level = if self.doubling {
                        self.params.max_in_flight.min(self.level.saturating_mul(2))
                    } else {
                        self.level + 1
                    };
                    self.begin(now_ms, pressure_usec);
                }
            }
            Phase::Holding => {
                if now_ms < self.hold_until_ms || !self.dwell_done() {
                    return self.level;
                }
                let m = self.measure();
                self.record(&m);
                if let Some(cause) = self.spiked(&m).filter(|_| self.level > 1) {
                    self.back_off(cause, &m, now_ms, pressure_usec);
                } else if self.level >= self.params.max_in_flight {
                    self.hold(now_ms, pressure_usec);
                } else {
                    self.phase = Phase::Adding;
                    self.level += 1;
                    self.begin(now_ms, pressure_usec);
                }
            }
        }
        self.level
    }

    /// Take the baseline again at one in flight, then go back to the level held now.
    pub fn rebaseline(&mut self, now_ms: u64, pressure_usec: Option<u64>) {
        if self.off || self.refresh.is_some() || self.phase == Phase::Baseline {
            return;
        }
        self.retake_due = false;
        self.return_to = Some(self.limit.unwrap_or(self.level));
        self.level = 1;
        self.phase = Phase::Baseline;
        self.begin(now_ms, pressure_usec);
    }

    /// The pages changed, to the captured ones (`plain`) or to others. The search keeps
    /// its level, phase, limit, curve, hold and the dwell's sum so far. A baseline being
    /// taken again is given up: the side goes back to its level and holds, and takes it
    /// later.
    pub fn pages_changed(&mut self, plain: bool, now_ms: u64) {
        self.plain = plain;
        self.changed_ms = Some(now_ms);
        self.mark = None;
        self.failed_at_level = 0;
        if self.draining {
            self.end_drain();
        }
        self.epoch += 1;
        if self.phase == Phase::Baseline && !plain {
            if let Some(level) = self.return_to.take() {
                self.level = level;
                self.hold(now_ms, None);
                self.retake_due = true;
            }
        }
    }

    /// What runs changed (a stop and a start, a new snapshot or engine build): what was
    /// measured no longer describes it. From one in flight, with nothing known.
    pub fn restart(&mut self) {
        let (off, epoch) = (self.off, self.epoch);
        let plain = self.plain;
        *self = LimitSearch::new(self.params.clone(), self.pages);
        self.plain = plain;
        self.off = off;
        self.epoch = epoch + 1;
    }

    /// The search as the page shows it.
    pub fn view(&self) -> Search {
        if self.off {
            return Search::default();
        }
        // A pass says how many of its renders it has left, as many as run together.
        let pass = self.refresh.as_ref().map(|pass| {
            let left = pass.iter().filter(|p| **p != Refresh::Done).count() as u32;
            left.min(self.params.max_in_flight)
        });
        Search {
            in_flight: pass.unwrap_or(self.level),
            phase: match self.phase {
                _ if pass.is_some() => SearchPhase::Starting,
                Phase::Baseline => SearchPhase::Starting,
                Phase::Adding => SearchPhase::Adding,
                Phase::Holding => SearchPhase::Holding,
            },
            backed_off: self.backed_off.clone(),
            // A side held at the most it may run renews its hold and never probes higher.
            hold_until: (pass.is_none()
                && self.plain
                && self.phase == Phase::Holding
                && self.level < self.params.max_in_flight)
                .then_some(self.hold_until_ms),
            limit: self.limit,
            curve: self
                .curve
                .iter()
                .map(|(level, (rps, ms))| CurvePoint {
                    in_flight: *level,
                    renders_per_s: *rps,
                    render_ms: *ms,
                })
                .collect(),
        }
    }
}

/// The two sides' searches. Each runs the same rule on its own inputs; the only thing they
/// share is when each takes its baseline again.
#[derive(Debug, Clone, PartialEq)]
pub struct Pair {
    pub sides: [LimitSearch; 2],
    rebased: [bool; 2],
}

impl Pair {
    pub fn new(params: SearchParams, pages: usize) -> Self {
        Pair {
            sides: [
                LimitSearch::new(params.clone(), pages),
                LimitSearch::new(params, pages),
            ],
            rebased: [false; 2],
        }
    }

    /// One decision for both sides. Once both have found a limit and hold it, each takes its
    /// baseline again with the other at its limit, one side at a time. A baseline is taken
    /// again on the pages as captured only, once they have been plain for a longest dwell:
    /// visitors who keep changing them put it off rather than holding a side at one in
    /// flight.
    pub fn step(&mut self, now_ms: u64, pressure_usec: [Option<u64>; 2]) -> [u32; 2] {
        if self.sides.iter().all(|s| s.settled()) {
            if let Some(i) = (0..2).find(|&i| {
                let s = &self.sides[i];
                !s.off && s.plain && s.quiet(now_ms) && (!self.rebased[i] || s.retake_due)
            }) {
                self.sides[i].rebaseline(now_ms, pressure_usec[i]);
                self.rebased[i] = true;
            }
        }
        [
            self.sides[0].step(now_ms, pressure_usec[0]),
            self.sides[1].step(now_ms, pressure_usec[1]),
        ]
    }

    /// The work changed on both sides.
    pub fn restart(&mut self) {
        for s in &mut self.sides {
            s.restart();
        }
        self.rebased = [false; 2];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A side whose render time, CPU pressure and failures depend only on its level.
    #[derive(Clone, Copy)]
    struct Sim {
        /// From this level a render takes twice as long.
        time_from: u32,
        /// From this level half of each dwell has a task waiting for a CPU.
        pressure_from: u32,
        /// From this level every render fails.
        fails_from: u32,
        /// How long a render takes below `time_from`: what the pages cost.
        base_ms: f64,
    }

    impl Default for Sim {
        fn default() -> Self {
            Sim {
                time_from: u32::MAX,
                pressure_from: u32::MAX,
                fails_from: u32::MAX,
                base_ms: 100.0,
            }
        }
    }

    impl Sim {
        /// One second of the side: every page's renders at its level, then a decision.
        fn second(&self, s: &mut LimitSearch, now: &mut u64, waited_usec: &mut u64) {
            let (level, epoch) = (s.in_flight(), s.epoch());
            for page in 0..s.pages {
                for _ in 0..s.params.min_renders {
                    s.render(Render {
                        page,
                        ms: self.base_ms * if level >= self.time_from { 2.0 } else { 1.0 },
                        ok: level < self.fails_from,
                        level,
                        epoch,
                    });
                }
            }
            *now += 1_000;
            *waited_usec += if level >= self.pressure_from {
                500_000
            } else {
                0
            };
            s.step(*now, Some(*waited_usec));
        }

        /// Run until the side holds a limit; the dwells it began on the way.
        fn settle(&self, s: &mut LimitSearch) -> u64 {
            let (mut now, mut waited) = (0, 0);
            s.step(now, Some(waited));
            let first = s.epoch();
            while !s.settled() {
                self.second(s, &mut now, &mut waited);
                assert!(now < 1_000_000, "never settled: {:?}", s.view());
            }
            s.epoch() - first
        }
    }

    /// A cap lowered while a baseline is taken again holds: the level the search goes back
    /// to and the limit it shows come down to the new most (#2148).
    #[test]
    fn a_lower_cap_during_a_rebaseline_holds_after_it() {
        let mut s = LimitSearch::new(params(), 1);
        s.set_max_in_flight(8);
        s.step(0, None);
        s.level = 6;
        s.limit = Some(6);
        s.phase = Phase::Holding;
        s.rebaseline(1_000, None);
        assert_eq!(s.in_flight(), 1);
        s.set_max_in_flight(3);
        assert_eq!(s.limit(), Some(3));
        assert_eq!(s.return_to, Some(3));
    }

    /// A side climbing on plain pages, at level 4.
    fn climbing(sim: &Sim) -> (LimitSearch, u64, u64) {
        let mut s = LimitSearch::new(SearchParams::default(), 2);
        let (mut now, mut waited) = (0, 0);
        s.step(now, Some(waited));
        while s.in_flight() < 4 {
            sim.second(&mut s, &mut now, &mut waited);
        }
        (s, now, waited)
    }

    /// The levels a side ran, from its first step until it held a limit.
    fn levels(sim: &Sim, most: u32) -> (Option<u32>, u64, Vec<u32>) {
        let mut s = LimitSearch::new(SearchParams::default(), 2);
        s.set_max_in_flight(most);
        let (mut now, mut waited) = (0, 0);
        s.step(now, Some(waited));
        let first = s.epoch();
        let mut levels = vec![s.in_flight()];
        while !s.settled() {
            sim.second(&mut s, &mut now, &mut waited);
            levels.push(s.in_flight());
            assert!(now < 1_000_000, "never settled: {:?}", s.view());
        }
        (s.limit(), s.epoch() - first, levels)
    }

    /// Doubling finds the limit that climbing by one found, in fewer dwells once the limit
    /// is above a few: at a limit of 2 it spends one dwell more, on the 4 it overshot to.
    /// The limits and dwells of climbing by one are what that rule gave on these sides.
    #[test]
    fn doubling_finds_the_limit_of_climbing_by_one_in_fewer_dwells() {
        let flat = Sim::default();
        for (name, sim, most, limit, by_one, doubling) in [
            (
                "time past 18",
                Sim {
                    time_from: 19,
                    ..flat
                },
                64,
                18,
                19,
                9,
            ),
            (
                "cpus past 38",
                Sim {
                    pressure_from: 39,
                    ..flat
                },
                48,
                38,
                39,
                14,
            ),
            (
                "spike at 2",
                Sim {
                    time_from: 2,
                    ..flat
                },
                64,
                1,
                2,
                2,
            ),
            (
                "spike at 3",
                Sim {
                    time_from: 3,
                    ..flat
                },
                64,
                2,
                3,
                4,
            ),
            (
                "past a doubled level",
                Sim {
                    time_from: 17,
                    ..flat
                },
                64,
                16,
                17,
                7,
            ),
            (
                "on the capped most",
                Sim {
                    pressure_from: 40,
                    ..flat
                },
                40,
                39,
                40,
                15,
            ),
            ("never", flat, 40, 40, 40, 7),
            (
                "fails past 12",
                Sim {
                    fails_from: 13,
                    ..flat
                },
                64,
                6,
                13,
                10,
            ),
            (
                "fails past 1",
                Sim {
                    fails_from: 2,
                    ..flat
                },
                64,
                1,
                2,
                2,
            ),
        ] {
            let (found, dwells, ran) = levels(&sim, most);
            println!("{name}: limit {found:?}, {by_one} dwells by one, {dwells} doubling");
            assert_eq!(found, Some(limit), "{name}: {ran:?}");
            assert_eq!(dwells, doubling, "{name}: {ran:?}");
        }
    }

    #[test]
    fn a_spike_on_a_doubled_step_goes_back_and_climbs_by_one() {
        let sim = Sim {
            time_from: 12,
            ..Sim::default()
        };
        let (limit, _, ran) = levels(&sim, 64);
        // a second at 9 passes before the measuring starts
        assert_eq!(ran, [1, 2, 4, 8, 16, 9, 9, 10, 11, 12, 11]);
        assert_eq!(limit, Some(11));
    }

    /// Going back from 16 to 9 leaves renders of the 16 running, and the CPUs they wait for
    /// are not the 9's. Nothing of the 9 starts until they have ended, so its dwell is
    /// measured from when the first of its renders has.
    #[test]
    fn a_dwell_after_going_back_is_measured_once_the_excess_has_ended() {
        let sim = Sim {
            time_from: 12,
            ..Sim::default()
        };
        let mut s = LimitSearch::new(SearchParams::default(), 2);
        let (mut now, mut waited) = (0, 0);
        s.step(now, Some(waited));
        while !(s.in_flight() == 9) {
            sim.second(&mut s, &mut now, &mut waited);
        }
        // three seconds of the excess draining, every task waiting
        for _ in 0..3 {
            now += 1_000;
            waited += 1_000_000;
            s.step(now, Some(waited));
        }
        sim.second(&mut s, &mut now, &mut waited);
        sim.second(&mut s, &mut now, &mut waited);
        assert_eq!(s.in_flight(), 10, "{:?}", s.view());
    }

    /// Going back waits for a render to end, and no longer than the longest dwell: a side
    /// whose renders never end still steps on.
    #[test]
    fn going_back_waits_no_longer_than_a_dwell() {
        let sim = Sim {
            time_from: 12,
            ..Sim::default()
        };
        let mut s = LimitSearch::new(SearchParams::default(), 2);
        let (mut now, mut waited) = (0, 0);
        s.step(now, Some(waited));
        while s.in_flight() != 9 {
            sim.second(&mut s, &mut now, &mut waited);
        }
        s.step(now + 90_000, Some(waited));
        s.step(now + 180_000, Some(waited));
        assert_eq!(s.in_flight(), 10, "{:?}", s.view());
    }

    /// A probe after a hold is one more, however the side got there.
    #[test]
    fn a_probe_after_a_hold_is_one_more() {
        let sim = Sim {
            time_from: 7,
            ..Sim::default()
        };
        let mut s = LimitSearch::new(SearchParams::default(), 2);
        sim.settle(&mut s);
        let mut now = 10_000_000;
        let mut waited = 0;
        sim.second(&mut s, &mut now, &mut waited);
        assert_eq!(s.in_flight(), 7);
        // and one that holds is the limit, held, not doubled from
        let higher = Sim::default();
        higher.second(&mut s, &mut now, &mut waited);
        higher.second(&mut s, &mut now, &mut waited);
        assert_eq!((s.limit(), s.in_flight()), (Some(7), 7));
    }

    #[test]
    fn a_change_of_pages_keeps_what_the_search_found() {
        let sim = Sim::default();
        let (mut s, now, _) = climbing(&sim);
        let (level, curve, epoch) = (s.in_flight(), s.view().curve, s.epoch());
        s.pages_changed(false, now);
        assert_eq!(s.in_flight(), level);
        assert_eq!(s.view().curve, curve);
        assert_eq!(s.view().phase, SearchPhase::Adding);
        assert!(s.epoch() > epoch);
        // and a side that holds keeps its limit, its hold and its back-off
        let sim = Sim {
            time_from: 7,
            ..Sim::default()
        };
        let mut s = LimitSearch::new(SearchParams::default(), 2);
        sim.settle(&mut s);
        let held = s.view();
        let now = 10_000_000;
        s.pages_changed(false, now);
        s.pages_changed(true, now);
        assert_eq!(s.view(), held);
    }

    /// Under other pages nothing is judged, so no level is raised there and none is
    /// stepped down on CPU pressure or render time. A failed render still backs off.
    #[test]
    fn under_other_pages_only_a_failure_moves_the_level() {
        let (mut s, mut now, mut waited) = climbing(&Sim::default());
        s.pages_changed(false, now);
        let slow_and_busy = Sim {
            base_ms: 500.0,
            pressure_from: 2,
            ..Sim::default()
        };
        for _ in 0..200 {
            slow_and_busy.second(&mut s, &mut now, &mut waited);
        }
        assert_eq!((s.in_flight(), s.limit()), (4, None), "{:?}", s.view());
        let failing = Sim {
            fails_from: 2,
            ..Sim::default()
        };
        failing.second(&mut s, &mut now, &mut waited);
        assert!(s.in_flight() < 4, "{:?}", s.view());
        // a side that holds probes only once the captured pages are back
        let mut s = LimitSearch::new(SearchParams::default(), 2);
        let sim = Sim {
            time_from: 7,
            ..Sim::default()
        };
        sim.settle(&mut s);
        let mut now = 10_000_000;
        s.pages_changed(false, now);
        for _ in 0..4 {
            sim.second(&mut s, &mut now, &mut waited);
        }
        assert_eq!((s.in_flight(), s.view().phase), (6, SearchPhase::Holding));
        assert_eq!(s.view().hold_until, None);
    }

    /// Back on the baseline's pages the render-time ratio judges again, so an overlay over a
    /// climb leaves no limit that the times would have refused.
    #[test]
    fn a_climb_an_overlay_lands_in_still_ends_at_the_limit_the_times_allow() {
        let sim = Sim {
            time_from: 12,
            ..Sim::default()
        };
        let (mut s, mut now, mut waited) = climbing(&sim);
        s.set_max_in_flight(40);
        s.pages_changed(false, now);
        for _ in 0..60 {
            sim.second(&mut s, &mut now, &mut waited);
        }
        s.pages_changed(true, now);
        let cleared = now;
        while s.limit() != Some(11) {
            sim.second(&mut s, &mut now, &mut waited);
            assert!(now < 100_000_000);
        }
        println!(
            "limit 11 found {} s after the clear",
            (now - cleared) / 1000
        );
        assert!(now - cleared < 60_000, "{}", now - cleared);
    }

    /// A curve point is of the baseline's pages: one measured under an overlay would stand
    /// beside the others as if it compared.
    #[test]
    fn a_dwell_under_an_overlay_adds_no_curve_point() {
        let (mut s, mut now, mut waited) = climbing(&Sim::default());
        let curve = s.view().curve;
        s.pages_changed(false, now);
        let slow = Sim {
            base_ms: 500.0,
            ..Sim::default()
        };
        for _ in 0..5 {
            slow.second(&mut s, &mut now, &mut waited);
        }
        assert_eq!(s.view().curve, curve);
    }

    /// A render out: (page, level, epoch, ms, done at).
    type Out = (usize, u32, u64, u64, u64);

    /// Two sides in time: each runs its level's renders at once, each render taking
    /// `ms(side, levels)`, a decision a second, and the pages change every `every_ms` (0 for
    /// never) as `work` says for the change's number.
    struct Timed {
        pair: Pair,
        now: u64,
        /// The renders out, by side.
        out: [Vec<Out>; 2],
        next: [usize; 2],
        changes: u64,
    }

    impl Timed {
        fn new(most: u32, pages: usize) -> Self {
            let mut pair = Pair::new(SearchParams::default(), pages);
            for s in &mut pair.sides {
                s.set_max_in_flight(most);
            }
            pair.step(0, [Some(0), Some(0)]);
            Timed {
                pair,
                now: 0,
                out: Default::default(),
                next: [0; 2],
                changes: 0,
            }
        }

        fn run(
            &mut self,
            for_ms: u64,
            every_ms: u64,
            plain: impl Fn(u64) -> bool,
            ms: impl Fn(usize, [u32; 2]) -> u64,
        ) {
            let until = self.now + for_ms;
            while self.now < until {
                self.now += 100;
                if every_ms != 0 && self.now.is_multiple_of(every_ms) {
                    self.changes += 1;
                    for s in &mut self.pair.sides {
                        s.pages_changed(plain(self.changes), self.now);
                        s.start_refresh(|_| false);
                    }
                }
                for side in 0..2 {
                    let now = self.now;
                    let s = &mut self.pair.sides[side];
                    self.out[side].retain(|&(page, level, epoch, ms, done)| {
                        if done <= now {
                            s.render(Render {
                                page,
                                ms: ms as f64,
                                ok: true,
                                level,
                                epoch,
                            });
                        }
                        done > now
                    });
                }
                let levels = [0, 1].map(|i| self.pair.sides[i].in_flight());
                for side in 0..2 {
                    let s = &mut self.pair.sides[side];
                    while self.out[side].len() < levels[side] as usize {
                        let page = if s.refreshing() {
                            match s.take_refresh() {
                                Some(p) => p,
                                None => break,
                            }
                        } else {
                            self.next[side] += 1;
                            (self.next[side] - 1) % s.pages
                        };
                        let takes = ms(side, levels);
                        self.out[side].push((
                            page,
                            levels[side],
                            s.epoch(),
                            takes,
                            self.now + takes,
                        ));
                    }
                }
                if self.now.is_multiple_of(1_000) {
                    self.pair.step(self.now, [Some(0), Some(0)]);
                }
            }
        }
    }

    /// A set and a clear in turn.
    fn set_and_clear(n: u64) -> bool {
        n.is_multiple_of(2)
    }

    /// Another text each time: never the plain pages.
    fn new_text(_: u64) -> bool {
        false
    }

    /// However often a set and a clear follow each other, the first baseline ends: every
    /// stretch of plain pages adds to it.
    #[test]
    fn the_first_baseline_ends_however_often_the_pages_are_set_and_cleared() {
        for every in [5_000, 15_000, 29_000] {
            let mut t = Timed::new(16, 14);
            while t.pair.sides[0].taking_baseline() && t.now < 600_000 {
                t.run(1_000, every, set_and_clear, |_, _| 500);
            }
            println!(
                "set and clear every {every} ms: baseline ended at {} ms",
                t.now
            );
            assert!(t.now <= 100_000, "every {every} ms: {}", t.now);
            let taken = t.pair.sides[0].baseline.iter().flatten().count();
            assert!(taken >= 7, "every {every} ms: {taken}");
        }
    }

    /// Visitors who keep new text up without a break leave no plain pages to take a
    /// baseline on: the side stays at one, and takes it once they stop.
    #[test]
    fn a_baseline_waits_for_plain_pages() {
        let mut t = Timed::new(16, 14);
        t.run(607_000, 15_000, new_text, |_, _| 500);
        let s = &t.pair.sides[0];
        assert_eq!((s.in_flight(), s.view().phase), (1, SearchPhase::Starting));
        for s in &mut t.pair.sides {
            s.pages_changed(true, t.now);
        }
        let stopped = t.now;
        while t.pair.sides[0].taking_baseline() {
            t.run(1_000, 0, new_text, |_, _| 500);
            assert!(t.now - stopped <= 100_000);
        }
    }

    /// A set and a clear in turn for ever: the sides still climb to their most.
    #[test]
    fn a_side_climbs_while_visitors_set_and_clear() {
        for every in [5_000, 15_000, 29_000] {
            let mut t = Timed::new(16, 14);
            t.run(900_000, every, set_and_clear, |_, _| 500);
            for s in &t.pair.sides {
                assert_eq!(s.limit(), Some(16), "every {every} ms: {:?}", s.view());
            }
        }
    }

    /// A baseline taken again is given up by the first overlay that lands in it: the side
    /// goes straight back to its level and holds, and takes it once the pages have been
    /// plain for a longest dwell. Changes every few seconds keep no side at one in flight.
    #[test]
    fn a_retaken_baseline_is_given_up_to_an_overlay_and_taken_later() {
        for every in [5_000, 15_000, 29_000] {
            let mut t = Timed::new(3, 14);
            while !t.pair.sides[0].taking_baseline() || t.pair.sides[0].limit().is_none() {
                t.run(100, 0, set_and_clear, |_, _| 500);
                assert!(t.now < 600_000);
            }
            for s in &mut t.pair.sides {
                s.pages_changed(false, t.now);
            }
            let s = &t.pair.sides[0];
            assert_eq!(
                (s.in_flight(), s.view().phase),
                (3, SearchPhase::Holding),
                "straight back"
            );
            let mut at_one = 0;
            for _ in 0..300 {
                t.run(1_000, every, set_and_clear, |_, _| 500);
                at_one += t.pair.sides.iter().filter(|s| s.in_flight() == 1).count();
            }
            println!("every {every} ms: {at_one} side-seconds at one in flight of 600");
            assert_eq!(at_one, 0, "every {every} ms");
            // quiet and plain: taken again, both, and back to the limit
            // as the wall does: a change, then its pass
            for s in &mut t.pair.sides {
                s.pages_changed(true, t.now);
                s.start_refresh(|_| false);
            }
            let mut again = [false; 2];
            for _ in 0..400 {
                t.run(1_000, 0, set_and_clear, |_, _| 500);
                for (i, s) in t.pair.sides.iter().enumerate() {
                    again[i] |= s.taking_baseline();
                }
            }
            assert!(again[0], "every {every} ms");
            assert_eq!(t.pair.sides[0].in_flight(), 3);
        }
    }

    #[test]
    fn a_change_during_a_baseline_leaves_it_to_the_captured_pages() {
        let sim = Sim::default();
        let mut s = LimitSearch::new(SearchParams::default(), 2);
        let (mut now, mut waited) = (0, 0);
        s.step(now, Some(waited));
        s.pages_changed(false, now);
        for _ in 0..100 {
            sim.second(&mut s, &mut now, &mut waited);
        }
        assert!(s.taking_baseline());
        s.pages_changed(true, now);
        sim.second(&mut s, &mut now, &mut waited);
        assert_eq!(s.in_flight(), 2);
    }

    /// Both sides climb at once, and a side that runs past its bend (a doubled step) slows
    /// the other down while it is there. Each still finds the limit it finds alone.
    #[test]
    fn a_sides_overshoot_leaves_the_others_limit_as_it_finds_it_alone() {
        for (a, b) in [
            (11, 29),
            (29, 11),
            (11, 38),
            (38, 11),
            (16, 17),
            (5, 40),
            (64, 13),
            (32, 40),
        ] {
            let bends = [a + 1, b + 1];
            // `slower`: the other side's render time, in percent, while this one is past
            // the first level that spikes it
            let limits = |slower: u64| {
                let mut t = Timed::new(64, 14);
                let mut first = [None; 2];
                while first.contains(&None) && t.now < 3_600_000 {
                    t.run(1_000, 0, set_and_clear, |side, levels| {
                        let own = if levels[side] >= bends[side] {
                            1_000
                        } else {
                            500
                        };
                        let other = 1 - side;
                        own * if levels[other] > bends[other] {
                            slower
                        } else {
                            100
                        } / 100
                    });
                    for (first, s) in first.iter_mut().zip(&t.pair.sides) {
                        *first = first.or(s.limit());
                    }
                }
                first
            };
            assert_eq!(limits(100), [Some(a), Some(b)]);
            for slower in [130, 200] {
                assert_eq!(limits(slower), [Some(a), Some(b)], "{a} {b} {slower}");
            }
        }
    }

    /// Other pages than the captured ones are up from now, and `n` says which.
    fn other(s: &mut LimitSearch, n: u64, now: u64) {
        let _ = n;
        s.pages_changed(false, now);
        s.start_refresh(|_| false);
    }

    /// The captured pages are back.
    fn plain(s: &mut LimitSearch, now: u64) {
        s.pages_changed(true, now);
        s.start_refresh(|_| false);
    }

    /// One second: the pass under way, or a render of each of `pages` at `ms`; then a step
    /// with `waited` more microseconds of CPU pressure.
    fn second_of(
        s: &mut LimitSearch,
        clock: &mut (u64, u64),
        waited: u64,
        pages: &[usize],
        ms: f64,
    ) {
        let (level, epoch) = (s.in_flight(), s.epoch());
        let render = |s: &mut LimitSearch, page| {
            s.render(Render {
                page,
                ms,
                ok: true,
                level,
                epoch,
            });
        };
        if s.refreshing() {
            while let Some(page) = s.take_refresh() {
                render(s, page);
            }
        } else {
            for &page in pages {
                render(s, page);
            }
        }
        clock.0 += 1_000;
        clock.1 += waited;
        s.step(clock.0, Some(clock.1));
    }

    /// A dwell that an overlay cut in two is judged on all of its own time, not on the
    /// first second after the clear: not its CPU pressure, and not two samples.
    #[test]
    fn a_dwell_in_pieces_is_judged_as_one_in_a_single_piece() {
        let all = [0, 1, 2, 3];
        for busy in [0, 200_000] {
            let mut s = LimitSearch::new(SearchParams::default(), 4);
            let mut clock = (0, 0);
            s.step(0, Some(0));
            while s.in_flight() < 4 {
                for _ in 0..3 {
                    second_of(&mut s, &mut clock, 0, &all, 100.0);
                }
            }
            // twenty seconds at 4, two pages with a render each, then an overlay
            for _ in 0..19 {
                second_of(&mut s, &mut clock, 0, &[], 100.0);
            }
            second_of(&mut s, &mut clock, 0, &[0, 1], 100.0);
            other(&mut s, 1, clock.0);
            for _ in 0..100 {
                second_of(&mut s, &mut clock, 0, &all, 100.0);
            }
            plain(&mut s, clock.0);
            second_of(&mut s, &mut clock, 0, &[], 100.0);
            for _ in 0..3 {
                second_of(&mut s, &mut clock, busy, &[], 100.0);
            }
            assert_eq!(
                (s.in_flight(), s.view().phase, s.view().backed_off),
                (4, SearchPhase::Adding, None),
                "{busy}"
            );
        }
    }

    /// A dwell after going back runs its own longest time from when the excess has ended,
    /// with no overlay anywhere.
    #[test]
    fn a_dwell_after_going_back_runs_its_longest_from_the_end_of_the_drain() {
        let all = [0, 1, 2, 3];
        let mut s = LimitSearch::new(SearchParams::default(), 4);
        let mut clock = (0, 0);
        s.step(0, Some(0));
        while s.in_flight() < 4 {
            for _ in 0..3 {
                second_of(&mut s, &mut clock, 0, &all, 100.0);
            }
        }
        for _ in 0..3 {
            second_of(&mut s, &mut clock, 0, &all, 300.0);
        }
        assert_eq!(s.in_flight(), 3);
        for _ in 0..80 {
            second_of(&mut s, &mut clock, 0, &[], 100.0);
        }
        second_of(&mut s, &mut clock, 0, &[0, 1], 200.0);
        for _ in 0..89 {
            second_of(&mut s, &mut clock, 0, &[], 100.0);
        }
        assert_eq!((s.in_flight(), s.limit()), (3, None), "{:?}", s.view());
        second_of(&mut s, &mut clock, 0, &[], 100.0);
        assert_eq!(s.limit(), Some(2));
    }

    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    /// A side whose true limit is 16, with six slow pages (page p ends a render every
    /// 2(p+1) s) and bursts of CPU pressure that no whole dwell reads as a spike (a second
    /// in five has 40%), for two hours. Visitors set a text, another, or clear, every 30 to
    /// 230 s, and an overlay goes after 120 s. The limit it ends with.
    fn noisy(seed: u64, visitors: bool) -> Option<u32> {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) + 3);
        let pages = 6;
        let mut s = LimitSearch::new(SearchParams::default(), pages);
        s.set_max_in_flight(32);
        let mut clock = (0, 0);
        s.step(0, Some(0));
        let (mut cost, mut until) = (1.0, None);
        let mut next_change = 5_000 + rng.below(60_000);
        while clock.0 < 2 * 3_600_000 {
            let now = clock.0;
            if visitors && now >= next_change {
                let n = rng.below(3);
                until = (n != 0).then(|| now + 120_000);
                cost = 1.0 + n as f64;
                match n {
                    0 => plain(&mut s, now),
                    n => other(&mut s, n, now),
                }
                next_change = now + 30_000 + rng.below(200_000);
            } else if until.is_some_and(|u| now >= u) {
                (cost, until) = (1.0, None);
                plain(&mut s, now);
            }
            let waited = if rng.below(5) == 0 { 400_000 } else { 0 };
            if s.refreshing() {
                second_of(&mut s, &mut clock, waited, &[], 50.0);
                continue;
            }
            let (level, epoch) = (s.in_flight(), s.epoch());
            let slow = if level >= 17 { 2.0 } else { 1.0 };
            for page in 0..pages {
                if (now / 1000) % (2 * (page as u64 + 1)) == 0 {
                    s.render(Render {
                        page,
                        ms: 100.0 * (page + 1) as f64 * cost * slow,
                        ok: true,
                        level,
                        epoch,
                    });
                }
            }
            second_of(&mut s, &mut clock, waited, &[], 0.0);
        }
        s.limit()
    }

    #[test]
    fn visitors_do_not_move_the_limit_a_side_finds_under_bursts_of_pressure() {
        for (visitors, least) in [(false, 30), (true, 29)] {
            let found: Vec<_> = (1..=30).map(|seed| noisy(seed, visitors)).collect();
            let right = found.iter().filter(|l| **l == Some(16)).count();
            assert!(
                right >= least,
                "visitors {visitors}: {right} of 30, {found:?}"
            );
        }
    }

    /// Each side has its own most renders in flight, and starting again keeps it.
    #[test]
    fn a_sides_own_most_survives_a_restart_and_caps_its_level() {
        let mut pair = Pair::new(SearchParams::default(), 2);
        pair.sides[0].set_max_in_flight(3);
        pair.sides[1].set_max_in_flight(5);
        pair.restart();
        let mut now = 0;
        pair.step(now, [Some(0), Some(0)]);
        for _ in 0..200 {
            for side in &mut pair.sides {
                let level = side.in_flight();
                for page in 0..2 {
                    for _ in 0..3 {
                        let epoch = side.epoch();
                        side.render(Render {
                            page,
                            ms: 100.0,
                            ok: true,
                            level,
                            epoch,
                        });
                    }
                }
            }
            now += 1000;
            let levels = pair.step(now, [Some(0), Some(0)]);
            assert!(levels[0] <= 3 && levels[1] <= 5, "{levels:?}");
        }
        assert_eq!(pair.sides[0].limit(), Some(3));
        assert_eq!(pair.sides[1].limit(), Some(5));
        // lowered while running: the level comes down with it
        pair.sides[1].set_max_in_flight(2);
        assert_eq!(pair.sides[1].in_flight(), 2);
    }

    fn params() -> SearchParams {
        SearchParams {
            max_in_flight: 12,
            ..Default::default()
        }
    }

    /// Feed `n` renders of `ms` for each of `pages` pages at the search's current level.
    fn feed(s: &mut LimitSearch, pages: usize, n: usize, ms: f64) {
        let level = s.in_flight();
        for page in 0..pages {
            for _ in 0..n {
                s.render(Render {
                    page,
                    ms,
                    ok: true,
                    level,
                    epoch: s.epoch(),
                });
            }
        }
    }

    /// Climb with render time `f(level)` and pressure share `p(level)` until the first
    /// back-off; returns the time.
    fn climb(
        s: &mut LimitSearch,
        f: impl Fn(u32) -> f64,
        p: impl Fn(u32) -> f64,
        now: &mut u64,
        psi: &mut u64,
    ) {
        s.step(*now, Some(*psi));
        for _ in 0..200 {
            if s.view().backed_off.is_some() {
                return;
            }
            let level = s.in_flight();
            feed(s, 2, 3, f(level));
            *now += 1000;
            *psi += (p(level) * 1_000_000.0) as u64;
            s.step(*now, Some(*psi));
        }
        panic!("no back-off in 200 steps");
    }

    /// A render counts for the dwell it started in. One started at level 5 in the first
    /// dwell at 5 and ending after a 5, 6, 5 probe is the earlier dwell's: its failure is not
    /// the new dwell's, and does not back the side off again.
    #[test]
    fn a_render_that_started_in_an_earlier_dwell_at_the_same_level_is_not_this_dwells() {
        let mut s = LimitSearch::new(params(), 2);
        let (mut now, mut psi) = (0u64, 0u64);
        s.step(now, Some(psi));
        let mut old = None;
        while s.view().backed_off.is_none() {
            let level = s.in_flight();
            if level == 5 {
                old = Some((level, s.epoch()));
            }
            feed(&mut s, 2, 3, if level <= 5 { 100.0 } else { 1000.0 });
            now += 1000;
            s.step(now, Some(psi));
            assert!(now < 200_000, "no back-off");
        }
        assert_eq!(s.in_flight(), 5, "back at 5 after the probe of 6");
        let (level, epoch) = old.unwrap();
        assert_ne!(epoch, s.epoch());
        s.render(Render {
            page: 0,
            ms: 5.0,
            ok: false,
            level,
            epoch,
        });
        psi += 1;
        assert_eq!(s.step(now + 1, Some(psi)), 5);
        assert_eq!(s.view().backed_off.unwrap().cause, SpikeCause::RenderTime);
    }

    /// A level's rate is every render the side completed while it ran the level. Renders
    /// that were in flight when the level began complete in its first second or so; left
    /// out, a short dwell reads low by the mean render time over the dwell (on a host, a
    /// 5 s probe of 16 in flight read 20.8 renders a second while the side completed 24.2).
    /// The level's render time is still of the renders that started at it.
    #[test]
    fn a_levels_rate_counts_the_renders_that_complete_during_it() {
        let mut s = LimitSearch::new(params(), 2);
        s.step(0, Some(0));
        // the baseline at one in flight: three renders a page, 1,000 ms each, in 6 s
        feed(&mut s, 2, 3, 1000.0);
        assert_eq!(s.step(6_000, Some(0)), 2);
        // Level 2 for four seconds, completing two renders a second throughout. Those of
        // the first second started before the level began.
        for page in 0..2 {
            s.render(Render {
                page,
                ms: 1000.0,
                ok: true,
                level: 1,
                epoch: s.epoch(),
            });
        }
        assert_eq!(s.step(7_000, Some(0)), 2, "no render of this level yet");
        feed(&mut s, 2, 3, 1100.0);
        assert_eq!(s.step(10_000, Some(0)), 4);
        let at = s.view().curve[1].clone();
        assert_eq!(at.in_flight, 2);
        assert!((at.renders_per_s - 2.0).abs() < 1e-9, "{at:?}");
        assert_eq!(at.render_ms, 1100.0);
    }

    /// A side that reaches its most renders in flight without a spike has found its limit
    /// as much as one that stepped back, so the pair takes both baselines again. Without
    /// that, the other side keeps a baseline taken while this one was idle.
    #[test]
    fn a_side_held_at_its_cap_counts_as_settled_for_the_baselines() {
        let mut pair = Pair::new(params(), 2);
        pair.sides[1].set_max_in_flight(3);
        let mut now = 0;
        pair.step(now, [Some(0), Some(0)]);
        let mut again = [false; 2];
        let mut held = [false; 2];
        for _ in 0..400 {
            for side in 0..2 {
                let level = pair.sides[side].in_flight();
                // side 0 spikes at 5 in flight; side 1 never does, and is capped at 3
                let ms = if side == 0 && level >= 5 {
                    140.0
                } else {
                    100.0
                };
                feed(&mut pair.sides[side], 2, 3, ms);
                if pair.sides[side].limit().is_some() {
                    held[side] = true;
                }
                if held[side] && pair.sides[side].taking_baseline() {
                    again[side] = true;
                }
            }
            now += 1000;
            pair.step(now, [Some(0), Some(0)]);
        }
        assert!(pair.sides[1].settled(), "held at its cap of 3");
        assert_eq!(again, [true, true], "both baselines taken again");
        assert_eq!(pair.sides[1].limit(), Some(3));
    }

    #[test]
    fn a_level_waits_until_every_page_has_its_renders() {
        let mut s = LimitSearch::new(params(), 2);
        s.step(0, Some(0));
        // page 0 has its three, page 1 has two
        for _ in 0..3 {
            s.render(Render {
                page: 0,
                ms: 100.0,
                ok: true,
                level: 1,
                epoch: s.epoch(),
            });
        }
        for _ in 0..2 {
            s.render(Render {
                page: 1,
                ms: 900.0,
                ok: true,
                level: 1,
                epoch: s.epoch(),
            });
        }
        assert_eq!(s.step(1000, Some(0)), 1);
        assert_eq!(s.view().phase, SearchPhase::Starting);
        s.render(Render {
            page: 1,
            ms: 900.0,
            ok: true,
            level: 1,
            epoch: s.epoch(),
        });
        assert_eq!(s.step(2000, Some(0)), 2);
        assert_eq!(s.view().phase, SearchPhase::Adding);
        // and no longer than the longest dwell
        assert_eq!(s.step(2000 + 89_999, Some(0)), 2);
        assert_eq!(s.step(2000 + 90_000, Some(0)), 4);
    }

    #[test]
    fn render_time_past_the_ratio_backs_off_to_the_level_below() {
        let mut s = LimitSearch::new(params(), 2);
        let (mut now, mut psi) = (0, 0);
        // flat to 5 in flight, then 30% slower
        climb(
            &mut s,
            |l| if l <= 5 { 100.0 } else { 130.0 },
            |_| 0.0,
            &mut now,
            &mut psi,
        );
        let v = s.view();
        let back = v.backed_off.unwrap();
        assert_eq!((back.from, back.cause), (6, SpikeCause::RenderTime));
        assert!((back.ratio.unwrap() - 1.3).abs() < 1e-9);
        assert_eq!(
            (v.in_flight, v.limit, v.phase),
            (5, Some(5), SearchPhase::Holding)
        );
    }

    #[test]
    fn pressure_alone_backs_off_and_says_so() {
        let mut s = LimitSearch::new(params(), 2);
        let (mut now, mut psi) = (0, 0);
        climb(
            &mut s,
            |_| 100.0,
            |l| if l <= 7 { 0.02 } else { 0.2 },
            &mut now,
            &mut psi,
        );
        let back = s.view().backed_off.unwrap();
        assert_eq!((back.from, back.cause), (8, SpikeCause::CpuPressure));
        assert!((back.pressure.unwrap() - 0.2).abs() < 1e-6);
        assert_eq!(s.in_flight(), 7);
    }

    #[test]
    fn each_page_is_held_to_its_own_time_at_one_in_flight() {
        // A page that takes 6 s alone is not a spike; the level's figure is the median of
        // the pages' own ratios.
        let mut s = LimitSearch::new(params(), 3);
        s.step(0, Some(0));
        let times = [100.0, 300.0, 6000.0];
        for now in 1..=4u64 {
            let level = s.in_flight();
            for (page, ms) in times.iter().enumerate() {
                for _ in 0..3 {
                    s.render(Render {
                        page,
                        ms: *ms,
                        ok: true,
                        level,
                        epoch: s.epoch(),
                    });
                }
            }
            s.step(now * 1000, Some(0));
        }
        assert!(s.view().backed_off.is_none());
        assert_eq!(s.in_flight(), 12);
    }

    #[test]
    fn a_failed_render_backs_off_at_once_to_half() {
        let mut s = LimitSearch::new(params(), 2);
        let (mut now, mut psi) = (0u64, 0u64);
        s.step(now, Some(psi));
        // a step of one, as after a side's first spike
        s.doubling = false;
        while s.in_flight() < 8 {
            feed(&mut s, 2, 3, 100.0);
            now += 1000;
            s.step(now, Some(psi));
        }
        s.render(Render {
            page: 0,
            ms: 5.0,
            ok: false,
            level: 8,
            epoch: s.epoch(),
        });
        psi += 1;
        assert_eq!(s.step(now + 1, Some(psi)), 4);
        let back = s.view().backed_off.unwrap();
        assert_eq!((back.from, back.cause), (8, SpikeCause::Failed));
        // a failure at one in flight has nowhere to go
        let mut one = LimitSearch::new(params(), 1);
        one.step(0, None);
        one.render(Render {
            page: 0,
            ms: 1.0,
            ok: false,
            level: 1,
            epoch: one.epoch(),
        });
        assert_eq!(one.step(1000, None), 1);
    }

    #[test]
    fn after_a_back_off_a_side_probes_once_per_hold() {
        let mut s = LimitSearch::new(params(), 2);
        let (mut now, mut psi) = (0, 0);
        let f = |l: u32| if l <= 5 { 100.0 } else { 140.0 };
        climb(&mut s, f, |_| 0.0, &mut now, &mut psi);
        let mut probes = Vec::new();
        let start = now;
        // An hour of decisions: every probe is one step up from 5, five minutes after the
        // last step back, and comes back at the next decision.
        for _ in 0..3600 {
            let before = s.in_flight();
            feed(&mut s, 2, 3, f(before));
            now += 1000;
            let after = s.step(now, Some(psi));
            if after > before {
                probes.push(now - start);
                assert_eq!((before, after), (5, 6));
            }
            assert!(after == 5 || after == 6, "left the limit: {after}");
        }
        assert_eq!(probes.len(), 11);
        assert!(
            probes.windows(2).all(|w| w[1] - w[0] == 301_000),
            "{probes:?}"
        );
        assert_eq!(s.limit(), Some(5));
    }

    #[test]
    fn a_probe_that_holds_becomes_the_limit_and_is_held() {
        // The first spike at 6 was noise: 6 holds from then on, 7 does not.
        let mut s = LimitSearch::new(params(), 2);
        let (mut now, mut psi) = (0, 0);
        climb(
            &mut s,
            |l| if l <= 5 { 100.0 } else { 140.0 },
            |_| 0.0,
            &mut now,
            &mut psi,
        );
        let f = |l: u32| if l <= 6 { 100.0 } else { 140.0 };
        let mut levels = Vec::new();
        for _ in 0..1000 {
            let level = s.in_flight();
            feed(&mut s, 2, 3, f(level));
            now += 1000;
            levels.push(s.step(now, Some(psi)));
        }
        // 300 s at 5, a probe to 6 that holds, 300 s at 6, a probe to 7 that does not
        assert_eq!(levels[298], 5);
        assert_eq!(levels[299], 6);
        assert!(levels[300..600].iter().all(|l| *l == 6));
        assert_eq!((levels[600], levels[601]), (7, 6));
        assert_eq!(s.limit(), Some(6));
    }

    /// The report says when a hold ends: `hold_until_ms` after a back-off, and again after a
    /// probe that held, which starts a hold of its own that `backed_off.at` does not time
    /// (#2160). It says nothing outside a hold.
    #[test]
    fn the_report_says_when_each_hold_ends() {
        let hold = params().hold_ms;
        let mut s = LimitSearch::new(params(), 2);
        let (mut now, mut psi) = (0, 0);
        climb(
            &mut s,
            |l| if l <= 5 { 100.0 } else { 140.0 },
            |_| 0.0,
            &mut now,
            &mut psi,
        );
        let v = s.view();
        assert_eq!(v.phase, SearchPhase::Holding);
        assert_eq!(v.hold_until, Some(v.backed_off.as_ref().unwrap().at + hold));
        let f = |l: u32| if l <= 6 { 100.0 } else { 140.0 };
        let mut probed = false;
        for _ in 0..400 {
            let level = s.in_flight();
            feed(&mut s, 2, 3, f(level));
            now += 1000;
            s.step(now, Some(psi));
            let v = s.view();
            if v.phase != SearchPhase::Holding {
                probed = true;
                assert_eq!(v.hold_until, None, "{v:?}");
            }
        }
        assert!(probed);
        // holding at 6 after the probe to 6 held, the back-off at 5 long past
        let v = s.view();
        assert_eq!((v.phase, v.in_flight), (SearchPhase::Holding, 6));
        let until = v.hold_until.unwrap();
        assert!(until > v.backed_off.as_ref().unwrap().at + hold, "{v:?}");
        assert!(now < until && until <= now + hold, "{until} at {now}");
    }

    /// A side held at the most it may run renews its hold there and never probes higher, so
    /// its report names no end of a hold (the page would read one as a probe to come).
    #[test]
    fn a_side_held_at_its_cap_names_no_end_of_a_hold() {
        let mut s = LimitSearch::new(
            SearchParams {
                max_in_flight: 3,
                ..Default::default()
            },
            2,
        );
        let mut now = 0;
        s.step(now, Some(0));
        for _ in 0..400 {
            feed(&mut s, 2, 3, 100.0);
            now += 1000;
            s.step(now, Some(0));
        }
        let v = s.view();
        assert_eq!((v.phase, v.in_flight), (SearchPhase::Holding, 3), "{v:?}");
        assert_eq!(v.hold_until, None, "{v:?}");
    }

    #[test]
    fn a_held_level_that_no_longer_holds_steps_down() {
        // The other side reached its limit: everything here is 30% slower than at baseline.
        let mut s = LimitSearch::new(params(), 2);
        let (mut now, mut psi) = (0, 0);
        climb(
            &mut s,
            |l| if l <= 5 { 100.0 } else { 140.0 },
            |_| 0.0,
            &mut now,
            &mut psi,
        );
        assert_eq!(s.in_flight(), 5);
        for _ in 0..301 {
            feed(&mut s, 2, 3, 130.0);
            now += 1000;
            s.step(now, Some(psi));
        }
        let v = s.view();
        assert_eq!((v.in_flight, v.limit), (4, Some(4)));
        assert_eq!(v.backed_off.unwrap().from, 5);
    }

    #[test]
    fn a_baseline_taken_again_returns_to_the_held_level() {
        let mut s = LimitSearch::new(params(), 2);
        let (mut now, mut psi) = (0, 0);
        climb(
            &mut s,
            |l| if l <= 5 { 100.0 } else { 140.0 },
            |_| 0.0,
            &mut now,
            &mut psi,
        );
        s.rebaseline(now, Some(psi));
        assert_eq!((s.in_flight(), s.view().phase), (1, SearchPhase::Starting));
        // 10% slower at one in flight now: the other side is at its limit
        feed(&mut s, 2, 3, 110.0);
        now += 1000;
        assert_eq!(s.step(now, Some(psi)), 5);
        assert_eq!(s.view().phase, SearchPhase::Holding);
        // 130 ms at 6 was a spike against 100 and is not against 110
        for _ in 0..300 {
            feed(&mut s, 2, 3, 110.0);
            now += 1000;
            s.step(now, Some(psi));
        }
        assert_eq!(s.in_flight(), 6);
        feed(&mut s, 2, 3, 130.0);
        now += 1000;
        s.step(now, Some(psi));
        let v = s.view();
        assert_eq!(
            v.backed_off.unwrap().from,
            6,
            "the old spike, not a new one"
        );
        assert_eq!(
            (v.in_flight, v.limit, v.phase),
            (6, Some(6), SearchPhase::Holding)
        );
    }

    #[test]
    fn the_same_inputs_give_the_same_decisions() {
        let run = || {
            let mut s = LimitSearch::new(params(), 2);
            let (mut now, mut psi) = (0u64, 0u64);
            let mut trace = Vec::new();
            s.step(now, Some(psi));
            for i in 0..600u64 {
                let level = s.in_flight();
                feed(
                    &mut s,
                    2,
                    3,
                    100.0 + (level as f64).powi(2) + (i % 7) as f64,
                );
                now += 1000;
                psi += 1000 * level as u64;
                trace.push(s.step(now, Some(psi)));
            }
            (trace, s)
        };
        assert_eq!(run(), run());
    }

    #[test]
    fn each_side_takes_its_baseline_again_once_both_have_settled_one_at_a_time() {
        let mut p = Pair::new(params(), 2);
        let (mut now, mut psi) = (0u64, [0u64; 2]);
        let knee = [4u32, 9u32];
        let mut baselines = [0u32; 2];
        let mut was = [false; 2];
        p.step(now, [Some(0), Some(0)]);
        for _ in 0..900 {
            for i in 0..2 {
                let level = p.sides[i].in_flight();
                let ms = if level <= knee[i] { 100.0 } else { 150.0 };
                feed(&mut p.sides[i], 2, 3, ms);
                psi[i] += 1;
            }
            now += 1000;
            p.step(now, [Some(psi[0]), Some(psi[1])]);
            let taking = [p.sides[0].taking_baseline(), p.sides[1].taking_baseline()];
            assert!(
                !(taking[0] && taking[1]) || now <= 2000,
                "both at one in flight"
            );
            for i in 0..2 {
                if taking[i] && !was[i] && now > 2000 {
                    baselines[i] += 1;
                    // the other side holds its limit meanwhile
                    assert_eq!(p.sides[1 - i].limit(), Some(knee[1 - i]));
                }
                was[i] = taking[i];
            }
        }
        assert_eq!(baselines, [1, 1]);
        assert_eq!([p.sides[0].limit(), p.sides[1].limit()], [Some(4), Some(9)]);
    }

    #[test]
    fn a_side_that_is_off_runs_nothing_and_does_not_hold_the_other_back() {
        let mut pair = Pair::new(params(), 2);
        pair.sides[0].set_off();
        pair.sides[1].set_max_in_flight(1);
        assert_eq!(pair.step(0, [Some(0), Some(0)]), [0, 1]);
        // the other side's baseline, then its one level at its cap: it has its limit
        feed(&mut pair.sides[1], 2, 3, 1000.0);
        assert_eq!(pair.step(6_000, [Some(0), Some(0)])[0], 0);
        feed(&mut pair.sides[1], 2, 3, 1000.0);
        pair.step(12_000, [Some(0), Some(0)]);
        assert!(pair.sides[1].settled());
        // both settled, so the other side takes its baseline again; the off side would
        // otherwise never be settled and it would never be asked to
        pair.step(13_000, [Some(0), Some(0)]);
        assert!(pair.sides[1].taking_baseline());
        assert_eq!(pair.sides[0].view(), Search::default());
        assert_eq!(pair.sides[0].in_flight(), 0);
        // a restart (a new overlay) keeps it off
        pair.restart();
        assert_eq!(pair.step(14_000, [Some(0), Some(0)])[0], 0);
        assert_eq!(pair.sides[0].view().in_flight, 0);
    }

    #[test]
    fn a_restart_knows_nothing() {
        let mut s = LimitSearch::new(params(), 2);
        let (mut now, mut psi) = (0, 0);
        climb(
            &mut s,
            |l| if l <= 5 { 100.0 } else { 140.0 },
            |_| 0.0,
            &mut now,
            &mut psi,
        );
        s.restart();
        assert_eq!(s.view(), LimitSearch::new(params(), 2).view());
        assert_eq!(s.in_flight(), 1);
    }
}
