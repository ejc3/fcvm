//! What the moves demo's programs and tests share. The messages are in docs/fleet/moves.md.

pub mod plan;
pub mod tls;

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// A message of the VM's socket.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Status {
    pub v: u8,
    pub conn: String,
    pub out: Out,
}

/// The VM's own connection. `conn` is empty until there has been one.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Out {
    pub conn: String,
    pub up: bool,
    pub lines: u64,
    pub lost: u64,
    pub age_ms: u64,
}

/// The numbers that came back on one connection. Times are durations since any fixed point.
#[derive(Debug, Clone)]
pub struct Count {
    next: u64,
    pub lines: u64,
    pub lost: u64,
    since: Duration,
    ended: Option<Duration>,
}

impl Count {
    pub fn new(now: Duration) -> Self {
        Count {
            next: 0,
            lines: 0,
            lost: 0,
            since: now,
            ended: None,
        }
    }

    pub fn returned(&mut self, n: u64) {
        if n >= self.next {
            self.lost += n - self.next;
            self.next = n.saturating_add(1);
            self.lines += 1;
        } else {
            self.lost += 1;
        }
    }

    /// The connection ended: its age stops.
    pub fn end(&mut self, now: Duration) {
        self.ended = Some(now);
    }

    pub fn age(&self, now: Duration) -> Duration {
        self.ended.unwrap_or(now).saturating_sub(self.since)
    }
}

/// A browser's allowance: `burst` lines at once, refilled at `rate` a second.
#[derive(Debug)]
pub struct Allowance {
    rate: f64,
    burst: f64,
    left: f64,
    at: Duration,
}

impl Allowance {
    pub fn new(rate: u32, burst: u32, now: Duration) -> Self {
        Allowance {
            rate: rate.into(),
            burst: burst.into(),
            left: burst.into(),
            at: now,
        }
    }

    pub fn take(&mut self, now: Duration) -> bool {
        let earned = now.saturating_sub(self.at).as_secs_f64() * self.rate;
        self.left = (self.left + earned).min(self.burst);
        self.at = now;
        let ok = self.left >= 1.0;
        if ok {
            self.left -= 1.0;
        }
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn count_keeps_lines_lost_and_age() {
        let mut c = Count::new(ms(1000));
        for n in [0, 1, 4, 2] {
            c.returned(n);
        }
        assert_eq!((c.lines, c.lost), (3, 3));
        assert_eq!(c.age(ms(3000)), ms(2000));
        c.end(ms(3000));
        assert_eq!(c.age(ms(9000)), ms(2000));
    }

    #[test]
    fn allowance_takes_a_burst_and_then_the_rate() {
        let mut a = Allowance::new(40, 400, ms(0));
        assert!((0..400).all(|_| a.take(ms(0))));
        assert!(!a.take(ms(0)));
        assert!((0..40).all(|_| a.take(ms(1000))));
        assert!(!a.take(ms(1000)));
        assert!((0..400).all(|_| a.take(ms(100_000))));
        assert!(!a.take(ms(100_000)));
    }
}
