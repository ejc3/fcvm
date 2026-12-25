//! Pages mode: the wall's state on a renders host, as a pure function of what happened.
//!
//! The host's module (and `fcvm fleet renders-bench`, which is that module without a
//! coordinator or viewers) feeds this every completed render, each side's cgroup CPU counter
//! and CPU pressure, and the coordinator's orders, and reads back two things: how many
//! renders each side runs in flight, and the report. Every figure the page shows for the
//! mode comes from here, so the live wall and the benchmark's reference row are computed by
//! one piece of code. Nothing here reads a clock, a file or a socket.

use crate::renders::{
    RendersOrder, RendersPage, RendersReport, SideReport, TileReport, SIDE_FCVM, SIDE_KITESURF,
};
use crate::renders_search::{page_mean_ms, Pair, Render, SearchParams};
use std::collections::{BTreeMap, VecDeque};

/// The sides in the order the wall indexes them.
pub const SIDES: [&str; 2] = [SIDE_FCVM, SIDE_KITESURF];

/// Failures in a row after which a tile says it stopped.
pub const STOPPED_AFTER: u32 = 5;

#[derive(Debug, Clone, PartialEq)]
struct Tile {
    done: u64,
    failed: u64,
    failed_in_a_row: u32,
    last_ms: Option<f64>,
    last_at: Option<u64>,
    last_error: Option<String>,
    /// The host does not render this page on this side, and why.
    unsupported: Option<String>,
}

/// One side's counts and its trailing window.
#[derive(Debug, Clone, PartialEq)]
struct Meter {
    window_ms: u64,
    since: u64,
    done: u64,
    failed: u64,
    /// Completed renders in the window: when, which page, how long.
    recent: VecDeque<(u64, usize, f64)>,
    /// The side cgroup's cumulative CPU time in the window: when, usec.
    cpu: VecDeque<(u64, u64)>,
    tiles: Vec<Tile>,
    engines: Option<u32>,
    recycles: Option<u64>,
    setup: BTreeMap<String, String>,
}

impl Meter {
    fn new(pages: usize, window_ms: u64, now: u64) -> Self {
        Meter {
            window_ms,
            since: now,
            done: 0,
            failed: 0,
            recent: VecDeque::new(),
            cpu: VecDeque::new(),
            tiles: vec![
                Tile {
                    done: 0,
                    failed: 0,
                    failed_in_a_row: 0,
                    last_ms: None,
                    last_at: None,
                    last_error: None,
                    unsupported: None,
                };
                pages
            ],
            engines: None,
            recycles: None,
            setup: BTreeMap::new(),
        }
    }

    fn trim(&mut self, now: u64) {
        let from = now.saturating_sub(self.window_ms);
        while self.recent.front().is_some_and(|r| r.0 < from) {
            self.recent.pop_front();
        }
        // Keep one sample at or before the window's start, to measure across the whole of it.
        while self.cpu.len() > 1 && self.cpu[1].0 <= from {
            self.cpu.pop_front();
        }
    }

    fn render(&mut self, at: u64, page: usize, ms: f64, error: Option<&str>) {
        let Some(tile) = self.tiles.get_mut(page) else {
            return;
        };
        match error {
            None => {
                self.done += 1;
                tile.done += 1;
                tile.failed_in_a_row = 0;
                tile.last_ms = Some(ms);
                tile.last_at = Some(at);
                tile.last_error = None;
                self.recent.push_back((at, page, ms));
            }
            Some(e) => {
                self.failed += 1;
                tile.failed += 1;
                tile.failed_in_a_row += 1;
                tile.last_error = Some(e.to_string());
            }
        }
        self.trim(at);
    }

    fn report(&self, now: u64, search: crate::renders::Search) -> SideReport {
        let from = now.saturating_sub(self.window_ms);
        let mut by_page: Vec<Vec<f64>> = vec![Vec::new(); self.tiles.len()];
        let mut n = 0usize;
        for (_, page, ms) in self.recent.iter().filter(|r| r.0 >= from) {
            n += 1;
            if let Some(times) = by_page.get_mut(*page) {
                times.push(*ms);
            }
        }
        let render_ms = page_mean_ms(by_page.iter().map(Vec::as_slice));
        // The window a rate is over is no longer than the side has been counting.
        let window = self.window_ms.min(now.saturating_sub(self.since)).max(1);
        let (cpus_busy, cpu_ms_per_render) = match (self.cpu.front(), self.cpu.back()) {
            (Some(a), Some(b)) if b.0 > a.0 && b.1 >= a.1 => {
                let usec = (b.1 - a.1) as f64;
                let renders = self
                    .recent
                    .iter()
                    .filter(|r| r.0 > a.0 && r.0 <= b.0)
                    .count();
                (
                    usec / 1000.0 / (b.0 - a.0) as f64,
                    (renders > 0).then(|| usec / 1000.0 / renders as f64),
                )
            }
            _ => (0.0, None),
        };
        SideReport {
            search,
            renders_per_s: n as f64 * 1000.0 / window as f64,
            render_ms,
            cpus_busy,
            cpu_ms_per_render,
            done: self.done,
            failed: self.failed,
            since: self.since,
            engines: self.engines,
            recycles: self.recycles,
            setup: self.setup.clone(),
        }
    }

    fn tiles(&self, now: u64, side: &str, pages: &[RendersPage]) -> Vec<TileReport> {
        let from = now.saturating_sub(self.window_ms);
        let window = self.window_ms.min(now.saturating_sub(self.since)).max(1);
        self.tiles
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let n = self
                    .recent
                    .iter()
                    .filter(|r| r.1 == i && r.0 >= from)
                    .count();
                let (state, reason) = if let Some(why) = &t.unsupported {
                    ("unsupported", Some(why.clone()))
                } else if t.failed_in_a_row >= STOPPED_AFTER {
                    ("stopped", t.last_error.clone())
                } else if t.done == 0 {
                    ("waiting", None)
                } else {
                    ("rendering", None)
                };
                TileReport {
                    page: pages[i].id.clone(),
                    side: side.to_string(),
                    state: state.to_string(),
                    reason,
                    renders_per_s: n as f64 * 1000.0 / window as f64,
                    last_ms: t.last_ms,
                    last_at: t.last_at,
                    done: t.done,
                    failed: t.failed,
                }
            })
            .collect()
    }
}

/// Whether a side's pages are as captured under `order`: a Chromium-only transform is on
/// the `fcvm` side's alone.
fn plain(order: &RendersOrder, side: usize) -> bool {
    order
        .overlay
        .as_ref()
        .is_none_or(|o| o.text.is_none() && (o.transform.is_none() || side == 1 && o.chromium_only))
}

/// A completed render, as the host's drivers hand it over.
#[derive(Debug, Clone, PartialEq)]
pub struct Completed {
    /// 0 for `fcvm`, 1 for `kitesurf` ([`SIDES`]).
    pub side: usize,
    pub page: usize,
    /// When it completed (Unix ms) and how long it took.
    pub at: u64,
    pub ms: f64,
    /// Renders in flight on its side when it started.
    pub level: u32,
    /// The side's search epoch when it started ([`Wall::epochs`]).
    pub epoch: u64,
    /// Why it failed, when it did.
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Wall {
    pages: Vec<RendersPage>,
    params: SearchParams,
    pair: Pair,
    meters: [Meter; 2],
    /// Where each side's rotation of pages is.
    cursors: [usize; 2],
    run: bool,
    /// The overlay order the host was last given, and the one its replays serve.
    ordered_seq: Option<u64>,
    serving_seq: Option<u64>,
    withheld: Option<String>,
}

impl Wall {
    pub fn new(pages: Vec<RendersPage>, params: SearchParams, window_ms: u64, now: u64) -> Self {
        let n = pages.len();
        Wall {
            pair: Pair::new(params.clone(), n),
            meters: [Meter::new(n, window_ms, now), Meter::new(n, window_ms, now)],
            pages,
            params,
            cursors: [0; 2],
            run: false,
            ordered_seq: None,
            serving_seq: None,
            withheld: None,
        }
    }

    /// The most renders in flight `side` may run on this host.
    pub fn cap(&mut self, side: usize, most: u32) {
        if let Some(s) = self.pair.sides.get_mut(side) {
            s.set_max_in_flight(most);
        }
    }

    /// `side` runs nothing on this host: it has no level, reports none, and the other side
    /// takes its baselines without waiting for it.
    pub fn off(&mut self, side: usize) {
        if let Some(s) = self.pair.sides.get_mut(side) {
            s.set_off();
        }
    }

    /// The coordinator's order. A new overlay changes the pages of every render, so the
    /// windows are emptied and each side's dwell starts again; the counts and what the
    /// searches found go on. On a wall that was running, each side first renders every
    /// page once, all together, so the change shows soon. The first order is a cold start
    /// and makes no such pass. A stop or a start searches from nothing.
    pub fn order(&mut self, order: &RendersOrder, now: u64) {
        let seq = order.overlay.as_ref().map(|o| o.seq);
        let changed = seq != self.ordered_seq;
        let toggled = order.run != self.run;
        if changed {
            self.ordered_seq = seq;
            for (side, search) in self.pair.sides.iter_mut().enumerate() {
                search.pages_changed(plain(order, side), now);
            }
            self.empty_windows(now);
        }
        if toggled {
            self.run = order.run;
            self.pair.restart();
            self.empty_windows(now);
        } else if changed && self.run {
            for (side, search) in self.pair.sides.iter_mut().enumerate() {
                let tiles = &self.meters[side].tiles;
                search.start_refresh(|page| tiles[page].unsupported.is_some());
            }
        }
    }

    fn empty_windows(&mut self, now: u64) {
        for m in &mut self.meters {
            m.recent.clear();
            m.cpu.clear();
            m.since = now;
        }
    }

    /// The replays serve this overlay now (none: the pages as captured).
    pub fn serving(&mut self, seq: Option<u64>) {
        self.serving_seq = seq;
    }

    /// The host renders nothing, and why (no snapshot yet, a kernel without the bridge
    /// teardown fix, a seal that does not match); `None` clears it.
    pub fn withhold(&mut self, why: Option<String>) {
        self.withheld = why;
    }

    /// The host does not render `page` on `side`, and why.
    pub fn unsupported(&mut self, side: usize, page: usize, why: String) {
        if let Some(t) = self.meters[side].tiles.get_mut(page) {
            t.unsupported = Some(why);
        }
    }

    /// Each side's search epoch now: a render started from here is tagged with it.
    pub fn epochs(&self) -> [u64; 2] {
        [self.pair.sides[0].epoch(), self.pair.sides[1].epoch()]
    }

    pub fn render(&mut self, r: &Completed) {
        if r.side > 1 {
            return;
        }
        self.pair.sides[r.side].render(Render {
            page: r.page,
            ms: r.ms,
            ok: r.error.is_none(),
            level: r.level,
            epoch: r.epoch,
        });
        self.meters[r.side].render(r.at, r.page, r.ms, r.error.as_deref());
    }

    /// A side's cgroup CPU counter (`cpu.stat` `usage_usec`) at `at`.
    pub fn cpu(&mut self, side: usize, at: u64, usage_usec: u64) {
        let m = &mut self.meters[side];
        m.cpu.push_back((at, usage_usec));
        m.trim(at);
    }

    /// The `kitesurf` side's engine processes and recycles so far, and a side's `Setup`
    /// values.
    pub fn engines(&mut self, running: u32, recycles: u64) {
        self.meters[1].engines = Some(running);
        self.meters[1].recycles = Some(recycles);
    }

    pub fn setup(&mut self, side: usize, values: BTreeMap<String, String>) {
        self.meters[side].setup = values;
    }

    /// One decision, about once a second: the renders in flight each side runs from now.
    /// Nothing while the host is ordered to stop or renders are withheld.
    pub fn step(&mut self, now: u64, pressure_usec: [Option<u64>; 2]) -> [u32; 2] {
        if !self.run || self.withheld.is_some() {
            return [0, 0];
        }
        self.pair.step(now, pressure_usec)
    }

    /// The page of `side`'s next render: the pages it renders, in rotation. During a refresh
    /// pass, each of them once and then none.
    pub fn next_page(&mut self, side: usize) -> Option<usize> {
        if self.pair.sides[side].refreshing() {
            return self.pair.sides[side].take_refresh();
        }
        for _ in 0..self.pages.len() {
            let page = self.cursors[side] % self.pages.len();
            self.cursors[side] += 1;
            if self.renders_page(side, page) {
                return Some(page);
            }
        }
        None
    }

    /// A render of `page` could not be given to a worker.
    pub fn unsent(&mut self, side: usize, page: usize) {
        self.pair.sides[side].give_back(page);
    }

    /// The renders each side may have in flight now; none while ordered to stop or withheld.
    pub fn levels(&self) -> [u32; 2] {
        if !self.run || self.withheld.is_some() {
            return [0, 0];
        }
        [
            self.pair.sides[0].in_flight(),
            self.pair.sides[1].in_flight(),
        ]
    }

    /// Which pages a side renders: all but the unsupported.
    pub fn renders_page(&self, side: usize, page: usize) -> bool {
        self.meters[side]
            .tiles
            .get(page)
            .is_some_and(|t| t.unsupported.is_none())
    }

    pub fn params(&self) -> &SearchParams {
        &self.params
    }

    /// The summary the host sends the coordinator and its frame server sends viewers.
    pub fn report(
        &self,
        now: u64,
        frame_url: Option<String>,
        frame_url_v4: Option<String>,
    ) -> RendersReport {
        let mut sides = BTreeMap::new();
        let mut tiles = Vec::new();
        for (i, name) in SIDES.iter().enumerate() {
            let mut search = self.pair.sides[i].view();
            if !self.run || self.withheld.is_some() {
                search.in_flight = 0;
            }
            sides.insert(name.to_string(), self.meters[i].report(now, search));
            tiles.extend(self.meters[i].tiles(now, name, &self.pages));
        }
        RendersReport {
            at: now,
            frame_url,
            frame_url_v4,
            serving: None,
            sides,
            tiles,
            overlay_seq: self.serving_seq,
            harness: None,
            withheld: self.withheld.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::renders::{OrderOverlay, Search, SearchPhase};

    fn pages() -> Vec<RendersPage> {
        ["example", "hn"]
            .iter()
            .map(|id| RendersPage {
                id: id.to_string(),
                url: format!("https://{id}.test/"),
            })
            .collect()
    }

    fn running(now: u64) -> Wall {
        let mut w = Wall::new(pages(), SearchParams::default(), 20_000, now);
        w.order(
            &RendersOrder {
                run: true,
                overlay: None,
            },
            now,
        );
        w
    }

    fn ok(w: &Wall, side: usize, page: usize, at: u64, ms: f64, level: u32) -> Completed {
        Completed {
            side,
            page,
            at,
            ms,
            level,
            epoch: w.epochs()[side],
            error: None,
        }
    }

    #[test]
    fn a_side_that_is_off_reports_no_level() {
        let mut w = running(0);
        w.cap(0, 4);
        w.off(0);
        assert_eq!(w.step(1_000, [None, None])[0], 0);
        let r = w.report(1_000, None, None);
        assert_eq!(r.sides[SIDE_FCVM].search, Search::default());
        assert_eq!(r.sides[SIDE_FCVM].search.limit, None);
    }

    #[test]
    fn a_wall_that_was_not_ordered_to_run_runs_nothing() {
        let mut w = Wall::new(pages(), SearchParams::default(), 20_000, 0);
        assert_eq!(w.step(1_000, [None, None]), [0, 0]);
        let r = w.report(1_000, None, None);
        assert_eq!(r.sides[SIDE_FCVM].search.in_flight, 0);
        assert_eq!(r.tiles.len(), 4);
        assert!(r.tiles.iter().all(|t| t.state == "waiting"));
        w.order(
            &RendersOrder {
                run: true,
                overlay: None,
            },
            2_000,
        );
        assert_eq!(w.step(2_000, [None, None]), [1, 1]);
        w.withhold(Some("no snapshot yet".into()));
        assert_eq!(w.step(3_000, [None, None]), [0, 0]);
        assert_eq!(
            w.report(3_000, None, None).withheld.as_deref(),
            Some("no snapshot yet")
        );
    }

    /// The side's render time is the mean over the pages of each page's median, the time to
    /// render one of each page divided by the pages. The median over all renders falls
    /// between two groups of pages (seven near 300 ms, seven near 700 ms in the recorded
    /// runs) and moves by hundreds of ms with one render: on a host it read 436, 629 and
    /// 732 ms at 36, 37 and 38 in flight while the mean moved by a few percent.
    #[test]
    fn a_sides_render_time_does_not_move_with_one_render_of_another_page() {
        let pages: Vec<RendersPage> = (0..4)
            .map(|i| RendersPage {
                id: format!("p{i}"),
                url: format!("https://p{i}.test/"),
            })
            .collect();
        let time = |extra: usize| {
            let mut w = Wall::new(pages.clone(), SearchParams::default(), 20_000, 0);
            w.order(
                &RendersOrder {
                    run: true,
                    overlay: None,
                },
                0,
            );
            let mut at = 0;
            // five rounds of the four pages: two at 300 ms, two at 700 ms
            for _ in 0..5 {
                for page in 0..4 {
                    at += 100;
                    let ms = if page < 2 { 300.0 } else { 700.0 };
                    w.render(&ok(&w, 0, page, at, ms, 1));
                }
            }
            // and one render more, of a fast page or of a slow one
            w.render(&ok(
                &w,
                0,
                extra,
                at + 100,
                if extra < 2 { 300.0 } else { 700.0 },
                1,
            ));
            w.report(10_000, None, None).sides[SIDE_FCVM].render_ms
        };
        assert_eq!(time(0), Some(500.0));
        assert_eq!(time(3), Some(500.0));
    }

    #[test]
    fn rates_times_and_cpu_come_from_completed_renders_in_the_window() {
        let mut w = running(0);
        w.step(0, [Some(0), Some(0)]);
        w.cpu(0, 0, 0);
        // 40 renders in 20 s on the fcvm side: 30 of page 0 at 200 ms, 10 of page 1 at 1,000
        for i in 0..40u64 {
            let (page, ms) = if i % 4 == 3 { (1, 1000.0) } else { (0, 200.0) };
            w.render(&ok(&w, 0, page, 500 * (i + 1), ms, 1));
        }
        // 26 CPU-seconds over those 20 s
        w.cpu(0, 20_000, 26_000_000);
        let r = w.report(20_000, Some("wss://h/frames".into()), None);
        let s = &r.sides[SIDE_FCVM];
        assert_eq!(s.renders_per_s, 2.0);
        // one of each page: 200 and 1,000 ms
        assert_eq!(s.render_ms, Some(600.0));
        assert!((s.cpus_busy - 1.3).abs() < 1e-9);
        assert_eq!(s.cpu_ms_per_render, Some(650.0));
        assert_eq!((s.done, s.failed), (40, 0));
        let t: Vec<_> = r.tiles.iter().filter(|t| t.side == SIDE_FCVM).collect();
        assert_eq!((t[0].renders_per_s, t[0].last_ms), (1.5, Some(200.0)));
        assert_eq!((t[1].renders_per_s, t[1].done), (0.5, 10));
        assert_eq!(t[1].state, "rendering");
        // the other side rendered nothing: no time, no rate, tiles waiting
        let k = &r.sides[SIDE_KITESURF];
        assert_eq!(
            (k.renders_per_s, k.render_ms, k.cpu_ms_per_render),
            (0.0, None, None)
        );
        assert_eq!(r.frame_url.as_deref(), Some("wss://h/frames"));
        // 30 s later, with nothing more rendered, the window is empty and the counts stand
        let later = w.report(50_000, None, None);
        assert_eq!(later.sides[SIDE_FCVM].renders_per_s, 0.0);
        assert_eq!(later.sides[SIDE_FCVM].done, 40);
        assert_eq!(later.tiles[0].last_at, Some(19_500));
    }

    #[test]
    fn a_tile_that_keeps_failing_says_it_stopped_and_why_and_recovers() {
        let mut w = running(0);
        w.step(0, [None, None]);
        for i in 0..STOPPED_AFTER as u64 {
            w.render(&Completed {
                side: 1,
                page: 1,
                at: 1_000 + i,
                ms: 5.0,
                level: 1,
                epoch: w.epochs()[1],
                error: Some("navigate: connection reset".into()),
            });
        }
        let r = w.report(2_000, None, None);
        let t = r
            .tiles
            .iter()
            .find(|t| t.side == SIDE_KITESURF && t.page == "hn")
            .unwrap();
        assert_eq!(
            (t.state.as_str(), t.reason.as_deref(), t.failed),
            ("stopped", Some("navigate: connection reset"), 5)
        );
        assert_eq!(r.sides[SIDE_KITESURF].failed, 5);
        w.render(&ok(&w, 1, 1, 3_000, 300.0, 1));
        let r = w.report(3_000, None, None);
        assert_eq!(r.tiles[3].state, "rendering");
        w.unsupported(1, 0, "Kitesurf doesn't support WebGL".into());
        assert!(!w.renders_page(1, 0));
        assert!(w.renders_page(0, 0));
        assert_eq!(w.report(3_000, None, None).tiles[2].state, "unsupported");
    }

    /// Both sides climb for a while on plain pages, every level taking 100 ms a render.
    fn climbed() -> (Wall, u64) {
        let mut w = running(0);
        w.step(0, [Some(0), Some(0)]);
        let mut now = 0;
        // short of a limit: the sides are still climbing
        for _ in 0..4 {
            for (side, name) in SIDES.iter().enumerate() {
                let level = w.report(now, None, None).sides[*name].search.in_flight;
                for page in 0..2 {
                    for _ in 0..3 {
                        w.render(&ok(&w, side, page, now, 100.0, level));
                    }
                }
            }
            now += 1_000;
            w.step(now, [Some(0), Some(0)]);
        }
        (w, now)
    }

    /// Every side's refresh pass, rendered.
    fn refreshed(w: &mut Wall, now: u64) {
        for side in 0..2 {
            let level = w.levels()[side];
            while let Some(page) = w.pair.sides[side].take_refresh() {
                w.render(&ok(w, side, page, now, 100.0, level));
            }
        }
    }

    #[test]
    fn a_new_overlay_and_its_end_keep_both_searches_and_the_counts() {
        let (mut w, now) = climbed();
        let before = w.report(now, None, None);
        assert!(before.sides[SIDE_FCVM].search.in_flight > 5);
        assert_eq!(before.overlay_seq, None);
        let set = overlay(1);
        let gone = RendersOrder {
            run: true,
            overlay: None,
        };
        for order in [&set, &gone] {
            w.order(order, now);
            let during = w.report(now, None, None);
            for side in SIDES {
                let s = &during.sides[side];
                // the pass over the two pages first, on emptied windows
                assert_eq!(
                    (s.search.in_flight, s.search.phase),
                    (2, SearchPhase::Starting)
                );
                assert_eq!(s.renders_per_s, 0.0);
                assert!(s.done >= before.sides[side].done);
            }
            refreshed(&mut w, now);
            for side in SIDES {
                assert_eq!(
                    w.report(now, None, None).sides[side].search,
                    before.sides[side].search
                );
            }
        }
        // the report says which overlay the replays serve, once they do
        w.serving(Some(1));
        assert_eq!(w.report(now, None, None).overlay_seq, Some(1));
        // the same order again changes nothing
        w.step(now + 1_000, [Some(0), Some(0)]);
        let held = w.clone();
        w.order(&gone, now + 1_000);
        assert_eq!(w, held);
    }

    /// The `kitesurf` side's pages are as captured under a Chromium-only transform, so its
    /// baseline still holds there.
    #[test]
    fn a_chromium_only_transform_is_no_work_of_the_kitesurf_side() {
        let mut order = overlay(1);
        let o = order.overlay.as_mut().unwrap();
        (o.text, o.transform, o.chromium_only) = (None, Some("invert".into()), true);
        assert!(plain(&order, 1));
        assert!(!plain(&order, 0));
    }

    #[test]
    fn a_stop_and_a_start_search_from_nothing() {
        let (mut w, now) = climbed();
        for run in [false, true] {
            w.order(&RendersOrder { run, overlay: None }, now);
        }
        for side in SIDES {
            let s = &w.report(now, None, None).sides[side].search;
            assert_eq!((s.in_flight, s.phase), (1, SearchPhase::Starting));
            assert!(s.curve.is_empty());
        }
    }

    fn overlay(seq: u64) -> RendersOrder {
        RendersOrder {
            run: true,
            overlay: Some(OrderOverlay {
                text: Some(format!("t{seq}")),
                transform: None,
                chromium_only: false,
                seq,
            }),
        }
    }

    /// Fourteen pages, both sides past their first decision, and then a new overlay.
    fn changed_wall(most: u32) -> Wall {
        let pages = (0..14)
            .map(|i| RendersPage {
                id: format!("p{i}"),
                url: format!("https://p{i}.test/"),
            })
            .collect();
        let mut w = Wall::new(pages, SearchParams::default(), 20_000, 0);
        w.cap(0, most);
        w.cap(1, most);
        w.order(
            &RendersOrder {
                run: true,
                overlay: None,
            },
            0,
        );
        w.step(0, [None, None]);
        w.order(&overlay(1), 1_000);
        w
    }

    /// Every page a side hands out now.
    fn hand_out(w: &mut Wall, side: usize) -> Vec<usize> {
        std::iter::from_fn(|| w.next_page(side)).take(100).collect()
    }

    #[test]
    fn after_an_overlay_change_every_page_is_handed_out_once_at_once() {
        let mut w = changed_wall(64);
        for (side, name) in SIDES.iter().enumerate() {
            assert_eq!(w.levels()[side], 64, "all may be in flight together");
            let mut pages = hand_out(&mut w, side);
            pages.sort_unstable();
            assert_eq!(pages, (0..14).collect::<Vec<_>>());
            let s = &w.report(1_000, None, None).sides[*name].search;
            assert_eq!((s.in_flight, s.phase), (14, SearchPhase::Starting));
        }
        // a side's most bounds the pass
        let w = changed_wall(5);
        assert_eq!(w.levels(), [5, 5]);
        assert_eq!(
            w.report(1_000, None, None).sides[SIDE_FCVM]
                .search
                .in_flight,
            5
        );
    }

    #[test]
    fn the_baseline_starts_when_the_last_refresh_render_has_ended() {
        let mut w = changed_wall(64);
        // a clear: the captured pages again, which alone a baseline is taken on
        let cleared = RendersOrder {
            run: true,
            overlay: None,
        };
        w.order(&cleared, 1_200);
        let pages = hand_out(&mut w, 0);
        let pass = w.epochs()[0];
        // a render from before the change is no page's refresh
        let mut old = ok(&w, 0, 0, 1_500, 9_000.0, 1);
        old.epoch = pass - 1;
        w.render(&old);
        // however long the pass takes, the search decides nothing from it
        for &page in &pages[1..] {
            for _ in 0..4 {
                w.render(&ok(&w, 0, page, 200_000, 100.0, 64));
            }
        }
        assert_eq!(w.step(400_000, [None, None])[0], 64);
        assert_eq!(w.epochs()[0], pass);
        let s = w.report(400_000, None, None).sides[SIDE_FCVM]
            .search
            .clone();
        assert_eq!((s.in_flight, s.curve.len()), (1, 0));
        // the last one ends
        w.render(&ok(&w, 0, pages[0], 400_100, 100.0, 64));
        assert_eq!(w.levels()[0], 1);
        assert!(w.epochs()[0] > pass, "the baseline is a dwell of its own");
        // and nothing of the pass is in it: it takes its own three renders of each page
        assert_eq!(w.step(400_200, [None, None])[0], 1);
        for page in 0..14 {
            for _ in 0..3 {
                w.render(&ok(&w, 0, page, 401_000, 100.0, 1));
            }
        }
        assert_eq!(w.step(402_000, [None, None])[0], 2);
    }

    #[test]
    fn a_refresh_render_that_fails_does_not_hold_the_pass() {
        let mut w = changed_wall(64);
        for page in hand_out(&mut w, 0) {
            let mut r = ok(&w, 0, page, 2_000, 100.0, 64);
            r.error = (page == 3).then(|| "navigate: reset".to_string());
            w.render(&r);
        }
        assert_eq!(w.levels()[0], 1);
        // the rotation covers the failed page like any other
        assert_eq!(hand_out_n(&mut w, 0, 14).len(), 14);
    }

    fn hand_out_n(w: &mut Wall, side: usize, n: usize) -> Vec<usize> {
        (0..n).filter_map(|_| w.next_page(side)).collect()
    }

    #[test]
    fn another_change_during_a_pass_starts_a_new_pass_and_a_stop_ends_it() {
        let mut w = changed_wall(64);
        let pages = hand_out(&mut w, 0);
        let first = w.epochs()[0];
        for &page in &pages[..10] {
            w.render(&ok(&w, 0, page, 2_000, 100.0, 64));
        }
        w.order(&overlay(2), 3_000);
        assert_eq!(hand_out(&mut w, 0).len(), 14);
        // the first pass's renders still out are none of the second's
        for &page in &pages[10..] {
            let mut r = ok(&w, 0, page, 4_000, 100.0, 64);
            r.epoch = first;
            w.render(&r);
        }
        assert_eq!(
            w.report(4_000, None, None).sides[SIDE_FCVM]
                .search
                .in_flight,
            14
        );
        w.order(
            &RendersOrder {
                run: false,
                overlay: overlay(2).overlay,
            },
            5_000,
        );
        assert_eq!(w.levels(), [0, 0]);
    }

    /// The first order is a cold start, the benchmark's only one (it may carry an overlay):
    /// it makes no pass, and neither does a side that is off or a page a side does not render.
    #[test]
    fn a_cold_start_makes_no_pass_and_a_pass_skips_what_a_side_does_not_render() {
        let mut w = Wall::new(pages(), SearchParams::default(), 20_000, 0);
        w.order(&overlay(1), 0);
        assert_eq!(w.levels(), [1, 1]);
        let mut w = running(0);
        w.off(0);
        w.unsupported(1, 0, "no".into());
        w.order(&overlay(1), 1_000);
        assert_eq!(w.levels()[0], 0);
        assert_eq!(hand_out(&mut w, 1), [1]);
    }

    /// A render that could not be given to its worker was not made: its page is still the
    /// pass's to hand out.
    #[test]
    fn a_page_not_sent_to_a_worker_is_handed_out_again() {
        let mut w = changed_wall(64);
        let page = w.next_page(0).unwrap();
        w.unsent(0, page);
        assert_eq!(hand_out(&mut w, 0).len(), 14);
    }
}
