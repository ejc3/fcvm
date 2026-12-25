//! The search for a side's limit, run on the ladders a measurement spike recorded
//! (`tests/fixtures/renders/ladder-*.json`: per page, the render time's quantiles at each
//! recorded number of renders in flight, and the side's CPU pressure there).
//!
//! The simulation: `in_flight` workers take the pages in rotation; a render's time is drawn
//! from the nearer recorded level's quantiles and scaled by the page's median interpolated
//! between the two levels around the current one; pressure is interpolated the same way. A
//! decision is made once a simulated second. Nothing here reads a clock.

use fleet_core::renders::{SearchPhase, SpikeCause};
use fleet_core::renders_search::{LimitSearch, Render, SearchParams};
use serde_json::Value;

struct Ladder {
    levels: Vec<u32>,
    /// By level index, by page: the quantiles (sorted).
    pages: Vec<Vec<Vec<f64>>>,
    pressure: Vec<f64>,
    /// Time a worker spends after a render before it starts the next. From the recording:
    /// the workers' cycle at the level before the bend less the mean render time there, 85 ms
    /// for fcvm (a clone's teardown is 73 of it) and 46 ms for Kitesurf.
    gap_ms: f64,
}

fn ladder(name: &str, gap_ms: f64) -> Ladder {
    let path = format!(
        "{}/tests/fixtures/renders/ladder-{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let names: Vec<String> = serde_json::from_value(doc["pages"].clone()).unwrap();
    let mut levels: Vec<u32> = doc["levels"]
        .as_object()
        .unwrap()
        .keys()
        .map(|k| k.parse().unwrap())
        .collect();
    levels.sort();
    let mut pages = Vec::new();
    let mut pressure = Vec::new();
    for level in &levels {
        let l = &doc["levels"][level.to_string()];
        pressure.push(l["cpu_pressure"].as_f64().unwrap());
        pages.push(
            names
                .iter()
                .map(|n| serde_json::from_value(l["pages"][n].clone()).unwrap())
                .collect(),
        );
    }
    Ladder {
        levels,
        pages,
        pressure,
        gap_ms,
    }
}

fn median(q: &[f64]) -> f64 {
    (q[q.len() / 2 - 1] + q[q.len() / 2]) / 2.0
}

impl Ladder {
    /// The recorded levels around `level` and where it sits between them (0 to 1).
    fn around(&self, level: u32) -> (usize, usize, f64) {
        let hi = self
            .levels
            .iter()
            .position(|l| *l >= level)
            .unwrap_or(self.levels.len() - 1);
        let lo = if self.levels[hi] == level || hi == 0 {
            hi
        } else {
            hi - 1
        };
        let w = if hi == lo {
            0.0
        } else {
            (level - self.levels[lo]) as f64 / (self.levels[hi] - self.levels[lo]) as f64
        };
        (lo, hi, w.clamp(0.0, 1.0))
    }

    fn render_ms(&self, level: u32, page: usize, draw: u64) -> f64 {
        let (lo, hi, w) = self.around(level);
        let near = if w < 0.5 { lo } else { hi };
        let q = &self.pages[near][page];
        let at = (1.0 - w) * median(&self.pages[lo][page]) + w * median(&self.pages[hi][page]);
        q[(draw % q.len() as u64) as usize] * at / median(q)
    }

    fn pressure(&self, level: u32) -> f64 {
        let (lo, hi, w) = self.around(level);
        (1.0 - w) * self.pressure[lo] + w * self.pressure[hi]
    }
}

/// A worker: when it is free again, and the render it carries (page, ms, level, epoch, done at).
type Worker = (f64, Option<(usize, f64, u32, u64, f64)>);

struct Run {
    /// The level after each simulated second.
    levels: Vec<u32>,
    /// Successful renders completed in each simulated second.
    done: Vec<u32>,
    search: LimitSearch,
}

fn run(l: &Ladder, params: SearchParams, seed: u64, seconds: u64) -> Run {
    let n_pages = l.pages[0].len();
    let mut search = LimitSearch::new(params, n_pages);
    let mut rng = seed;
    let mut draw = move || {
        rng = rng
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        rng >> 33
    };
    let mut workers: Vec<Worker> = Vec::new();
    let mut cursor = 0usize;
    let mut psi_usec = 0.0f64;
    let mut out = Run {
        levels: Vec::new(),
        done: Vec::new(),
        search: search.clone(),
    };
    search.step(0, Some(0));
    let tick = 20.0;
    let mut now = 0.0f64;
    for _ in 0..seconds {
        let mut done = 0;
        for _ in 0..(1000.0 / tick) as usize {
            now += tick;
            let level = search.in_flight();
            while workers.len() < level as usize {
                workers.push((0.0, None));
            }
            for (i, w) in workers.iter_mut().enumerate() {
                if let Some((page, ms, at, epoch, done_at)) = w.1 {
                    if done_at <= now {
                        search.render(Render {
                            page,
                            ms,
                            ok: true,
                            level: at,
                            epoch,
                        });
                        done += 1;
                        w.1 = None;
                    }
                }
                if w.1.is_none() && w.0 <= now && (i as u32) < level {
                    let page = cursor % n_pages;
                    cursor += 1;
                    let ms = l.render_ms(level, page, draw());
                    w.1 = Some((page, ms, level, search.epoch(), now + ms));
                    w.0 = now + ms + l.gap_ms;
                }
            }
            psi_usec += l.pressure(level) * tick * 1000.0;
        }
        search.step(now as u64, Some(psi_usec as u64));
        out.levels.push(search.in_flight());
        out.done.push(done);
    }
    out.search = search;
    out
}

fn changes(levels: &[u32]) -> usize {
    levels.windows(2).filter(|w| w[0] != w[1]).count()
}

/// The first step back by one: the side has found its limit. Before it the side doubles,
/// overshoots and goes back further than that.
fn first_step_back_by_one(levels: &[u32]) -> Option<usize> {
    levels.windows(2).position(|w| w[0] == w[1] + 1)
}

/// Steps up: after the limit is found each one is a probe.
fn probes(levels: &[u32]) -> usize {
    levels.windows(2).filter(|w| w[1] > w[0]).count()
}

/// The shortest time, in simulated seconds, between two steps up after the side found its
/// limit: the time between two probes. None with fewer than two probes.
fn shortest_time_between_probes(levels: &[u32]) -> Option<usize> {
    let first_back = first_step_back_by_one(levels)?;
    let ups: Vec<usize> = levels
        .windows(2)
        .enumerate()
        .skip(first_back)
        .filter(|(_, w)| w[1] > w[0])
        .map(|(i, _)| i)
        .collect();
    ups.windows(2).map(|w| w[1] - w[0]).min()
}

/// The rule the page states: after a back-off a side holds for five minutes, then tries one
/// more render in flight. On both recorded ladders, from every seed, two probes are never
/// less than a hold apart, and a probe is one step: up one, and back one if it spiked.
#[test]
fn a_settled_side_probes_once_per_hold() {
    let hold_s = (SearchParams::default().hold_ms / 1000) as usize;
    assert_eq!(hold_s, 300);
    for (name, gap) in [("fcvm", 85.0), ("kitesurf", 46.0)] {
        let l = ladder(name, gap);
        for seed in [1, 2, 3, 4, 5] {
            let secs = 3600;
            let r = run(&l, SearchParams::default(), seed, secs as u64);
            let between = shortest_time_between_probes(&r.levels)
                .unwrap_or_else(|| panic!("{name} seed {seed}: fewer than two probes in an hour"));
            assert!(
                between >= hold_s,
                "{name} seed {seed}: two probes {between} s apart"
            );
            // Any ten minutes after the climb hold at most two probes: four level changes
            // when both spiked, and one more when a held level stepped down at a hold's end.
            let settled = first_step_back_by_one(&r.levels).unwrap() + 1;
            for start in (settled..secs - 600).step_by(60) {
                let window = &r.levels[start..start + 600];
                assert!(
                    probes(window) <= 2,
                    "{name} seed {seed}: {} probes in the ten minutes from {start} s",
                    probes(window)
                );
                assert!(
                    changes(window) <= 5,
                    "{name} seed {seed}: {} level changes in the ten minutes from {start} s",
                    changes(window)
                );
                assert!(
                    window.windows(2).all(|w| w[0].abs_diff(w[1]) <= 1),
                    "{name} seed {seed}: a change of more than one level from {start} s"
                );
            }
        }
    }
}

fn rate(done: &[u32]) -> f64 {
    done.iter().sum::<u32>() as f64 / done.len() as f64
}

#[test]
#[ignore = "prints where the search settles on the recorded ladders; run with --ignored --nocapture"]
fn where_the_search_settles() {
    for (name, gap, secs) in [("fcvm", 85.0, 1800usize), ("kitesurf", 46.0, 2400)] {
        let l = ladder(name, gap);
        for seed in [1, 2, 3, 4, 5] {
            let r = run(&l, SearchParams::default(), seed, secs as u64);
            let v = r.search.view();
            let first = r.levels.windows(2).position(|w| w[1] < w[0]).unwrap();
            let late = &r.levels[secs - 1200..];
            println!(
                "{name} seed {seed}: first step back from {} at {} s; limit {:?}; last 20 min: levels {} to {}, probes {}, changes {}, {:.1} renders/s",
                r.levels[first],
                first + 1,
                v.limit,
                late.iter().min().unwrap(),
                late.iter().max().unwrap(),
                probes(late),
                changes(late),
                rate(&r.done[secs - 1200..])
            );
        }
    }
}

/// fcvm's recorded ladder bends between 16 and 20 in flight (render time 1.19 then 1.47
/// times its time alone; pressure 0.05 then 0.24). The search stops there from any seed,
/// holds the level below its spike, and goes on completing what the ladder recorded there.
#[test]
fn the_search_finds_where_the_fcvm_ladder_bends() {
    let l = ladder("fcvm", 85.0);
    for seed in [1, 2, 3, 4, 5] {
        let r = run(&l, SearchParams::default(), seed, 1200);
        let v = r.search.view();
        let back = v.backed_off.expect("it stepped back");
        assert!((17..=20).contains(&back.from), "seed {seed}: {back:?}");
        let limit = v.limit.unwrap();
        assert!((16..=19).contains(&limit), "seed {seed}: limit {limit}");
        // doubling overshoots once, to 32, and everything after stays at or under the bend
        let found = first_step_back_by_one(&r.levels).unwrap();
        assert!(r.levels.iter().all(|l| *l <= 32), "seed {seed}");
        assert!(
            r.levels[found..].iter().all(|l| *l <= 20),
            "seed {seed}: went past the bend"
        );
        let late = &r.levels[600..];
        assert!(
            late.iter().all(|l| (15..=20).contains(l)),
            "seed {seed}: left the limit: {:?}",
            late.iter().min()
        );
        // a hold, a probe, a step back: a few changes in ten minutes, not one every few seconds
        assert!(
            changes(late) <= 12,
            "seed {seed}: {} changes",
            changes(late)
        );
        // the ladder recorded 25.4 renders/s at 16 in flight and 26.0 at 20
        let rps = rate(&r.done[600..]);
        assert!((23.0..=27.5).contains(&rps), "seed {seed}: {rps} renders/s");
    }
}

/// Kitesurf's recorded ladder bends between 36 and 40 (1.08 then 1.23; pressure 0.05 then
/// 0.15) and is past both thresholds at 48.
#[test]
fn the_search_finds_where_the_kitesurf_ladder_bends() {
    let l = ladder("kitesurf", 46.0);
    for seed in [1, 2, 3, 4, 5] {
        let r = run(&l, SearchParams::default(), seed, 1800);
        let v = r.search.view();
        let back = v.backed_off.expect("it stepped back");
        assert!((38..=44).contains(&back.from), "seed {seed}: {back:?}");
        let limit = v.limit.unwrap();
        assert!((36..=43).contains(&limit), "seed {seed}: limit {limit}");
        // doubling overshoots once, to 64, and everything after stays at or under the bend
        let found = first_step_back_by_one(&r.levels).unwrap();
        assert!(r.levels.iter().all(|l| *l <= 64), "seed {seed}");
        assert!(
            r.levels[found..].iter().all(|l| *l <= 45),
            "seed {seed}: went past the bend"
        );
        let late = &r.levels[1200..];
        assert!(
            changes(late) <= 12,
            "seed {seed}: {} changes",
            changes(late)
        );
        // the ladder recorded 31.3 renders/s at 36 in flight and 31.7 at 40
        let rps = rate(&r.done[1200..]);
        assert!((29.0..=33.5).contains(&rps), "seed {seed}: {rps} renders/s");
    }
}

/// The curve the page draws is what each level measured, and it follows the ladder: more
/// renders a second at every level run until the bend.
#[test]
fn the_curve_follows_the_ladder_up_to_the_bend() {
    let l = ladder("fcvm", 85.0);
    let r = run(&l, SearchParams::default(), 7, 600);
    let curve = r.search.view().curve;
    assert_eq!(curve[0].in_flight, 1);
    let ran: Vec<u32> = curve.iter().map(|c| c.in_flight).collect();
    assert_eq!(ran[..5], [1, 2, 4, 8, 16], "{ran:?}");
    for w in curve.windows(2).take_while(|w| w[1].in_flight <= 16) {
        assert!(
            w[1].renders_per_s > w[0].renders_per_s * 0.97,
            "{:?} then {:?}",
            w[0],
            w[1]
        );
    }
    let at = |n: u32| curve.iter().find(|c| c.in_flight == n).unwrap();
    assert!(at(16).renders_per_s > 12.0 * at(1).renders_per_s);
    assert!(at(16).render_ms < 1.3 * at(1).render_ms);
}

/// With the pressure signal off the ratio alone finds the bend, and with the ratio off
/// the pressure alone does: either signal is enough, and the cause says which fired.
#[test]
fn either_signal_alone_finds_the_bend() {
    let l = ladder("kitesurf", 46.0);
    let ratio_only = SearchParams {
        pressure: f64::INFINITY,
        ..Default::default()
    };
    let r = run(&l, ratio_only, 1, 1200);
    let back = r.search.view().backed_off.unwrap();
    assert_eq!(back.cause, SpikeCause::RenderTime);
    assert!((39..=46).contains(&back.from), "{back:?}");
    let pressure_only = SearchParams {
        ratio: f64::INFINITY,
        ..Default::default()
    };
    let r = run(&l, pressure_only, 1, 1200);
    let back = r.search.view().backed_off.unwrap();
    assert_eq!(back.cause, SpikeCause::CpuPressure);
    assert!((40..=44).contains(&back.from), "{back:?}");
}

/// A side whose most renders in flight is under its bend holds at that most and says so by
/// holding, without a back-off.
#[test]
fn a_side_capped_below_its_bend_holds_at_the_cap() {
    let l = ladder("kitesurf", 46.0);
    let capped = SearchParams {
        max_in_flight: 24,
        ..Default::default()
    };
    let r = run(&l, capped, 1, 900);
    let v = r.search.view();
    assert_eq!((v.in_flight, v.phase), (24, SearchPhase::Holding));
    assert!(v.backed_off.is_none());
    assert_eq!(v.limit, Some(24));
}

/// With no overlay a side decides as it did before a dwell was summed over the stretches
/// of captured pages (the second each level began, and the level).
#[test]
fn with_no_overlay_the_levels_are_these() {
    let fcvm: &[(usize, u32)] = &[
        (23, 2),
        (35, 4),
        (42, 8),
        (47, 16),
        (51, 32),
        (56, 17),
        (61, 16),
        (361, 17),
        (365, 16),
        (665, 17),
        (669, 16),
        (969, 17),
        (973, 16),
    ];
    let kitesurf: &[(usize, u32)] = &[
        (43, 2),
        (66, 4),
        (79, 8),
        (88, 16),
        (97, 32),
        (105, 64),
        (113, 33),
        (122, 34),
        (130, 35),
        (138, 36),
        (147, 37),
        (155, 38),
        (163, 39),
        (171, 40),
        (180, 41),
        (188, 40),
        (488, 41),
        (496, 40),
        (796, 41),
        (803, 40),
        (1103, 41),
        (1112, 40),
    ];
    for (name, gap, pinned) in [("fcvm", 85.0, fcvm), ("kitesurf", 46.0, kitesurf)] {
        let r = run(&ladder(name, gap), SearchParams::default(), 1, 1200);
        let changed: Vec<(usize, u32)> = r
            .levels
            .windows(2)
            .enumerate()
            .filter(|(_, w)| w[0] != w[1])
            .map(|(i, w)| (i + 2, w[1]))
            .collect();
        assert_eq!(changed, pinned, "{name}");
    }
}

/// One seed, twice: the same levels second by second.
#[test]
fn a_run_replays_exactly() {
    let l = ladder("fcvm", 85.0);
    let a = run(&l, SearchParams::default(), 9, 900);
    let b = run(&l, SearchParams::default(), 9, 900);
    assert_eq!(a.levels, b.levels);
    assert_eq!(a.search, b.search);
}
