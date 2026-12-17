// One budget for everything a test waits on, kept under the test runner's own kill.
//
// A test that waits on an event needs a guard against a hang, so that a wait which never
// ends fails with what it waited for. A guard as long as the runner's limit for a test
// never fires: the runner kills the test first and the run ends as a timeout that names
// nothing. Two tests were written that way in one day (the FUSE mount wait in fc-agent and
// the slow-console guest test), each with a guard of 120 s under a runner that kills at
// 120 s.
//
// This file is shared by source: tests/common/mod.rs declares it as a module, and a unit
// test in another crate of the workspace includes it with `include!`. It uses std only.
// `the_hang_guard_budget_is_under_the_runners_kill` (tests/test_ci_workflow_coverage.rs)
// reads .config/nextest.toml and fails if BUDGET stops fitting under the kill.

use std::time::{Duration, Instant};

/// How long all the waits of one test may take together. The runner kills a test at its
/// slow-timeout period times `terminate-after`: 120 s in the default profile, 240 s in ci.
pub const BUDGET: Duration = Duration::from_secs(90);

/// What is left between [`BUDGET`] and the runner's kill, for what a test does outside its
/// waits: starting what it tests, and its teardown.
pub const MARGIN: Duration = Duration::from_secs(20);

/// A test's hang guard: started once, and every wait of the test takes what is left of it.
pub struct HangGuard {
    started: Instant,
}

impl HangGuard {
    /// Start the guard. Call it before the first thing the test waits on.
    pub fn start() -> Self {
        Self {
            started: Instant::now(),
        }
    }

    /// How long a wait that starts now may take.
    pub fn left(&self) -> Duration {
        BUDGET.saturating_sub(self.started.elapsed())
    }

    /// The next value of `events`. Panics, naming `what`, if none arrives within what is
    /// left of the guard or the sender is gone.
    pub fn recv<T>(&self, events: &std::sync::mpsc::Receiver<T>, what: &str) -> T {
        match events.recv_timeout(self.left()) {
            Ok(event) => event,
            Err(error) => panic!(
                "waited for {what}: {error} (the test's hang guard is {BUDGET:?} for all its \
                 waits)"
            ),
        }
    }
}
