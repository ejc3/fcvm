//! How long each step of a snapshot's prepare took, for one log line of the one-shot.
//!
//! The host sees the prepare as one exec and logs one `prepare_ms`. The steps are marked in
//! the order they run, so the line says which of them the time went to.

use std::sync::Mutex;
use std::time::Instant;

struct Steps {
    last: Instant,
    line: String,
}

static STEPS: Mutex<Option<Steps>> = Mutex::new(None);

/// Start timing the prepare's first step.
pub fn begin() {
    *STEPS.lock().unwrap() = Some(Steps {
        last: Instant::now(),
        line: String::new(),
    });
}

/// The step `name` ends here. Nothing outside a prepare ([`begin`]).
pub fn done(name: &str) {
    if let Some(steps) = STEPS.lock().unwrap().as_mut() {
        let now = Instant::now();
        let ms = (now - steps.last).as_secs_f64() * 1000.0;
        steps.line.push_str(&format!(" {name}_ms={ms:.1}"));
        steps.last = now;
    }
}

/// Log the steps marked since [`begin`].
pub fn log() {
    if let Some(steps) = STEPS.lock().unwrap().take() {
        eprintln!("[fc-agent] snapshot prepare steps:{}", steps.line);
    }
}
