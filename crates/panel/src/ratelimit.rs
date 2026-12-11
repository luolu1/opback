//! A small in-memory throttle keyed by client IP. It tracks failures within a
//! sliding window and blocks a key once it exceeds a threshold, which blunts
//! online password/2FA guessing.

use std::collections::HashMap;
use std::time::{Duration, Instant};

struct Entry {
    failures: u32,
    first: Instant,
    blocked_until: Option<Instant>,
}

pub struct RateLimiter {
    entries: std::sync::Mutex<HashMap<String, Entry>>,
    max: u32,
    window: Duration,
    block: Duration,
}

impl RateLimiter {
    pub fn new(max: u32, window: Duration, block: Duration) -> Self {
        Self { entries: std::sync::Mutex::new(HashMap::new()), max, window, block }
    }

    /// Reports whether `key` may attempt a login, and if not, how long to wait.
    pub fn allow(&self, key: &str) -> (bool, Duration) {
        let mut entries = self.entries.lock().unwrap();
        let now = Instant::now();
        let Some(e) = entries.get(key) else { return (true, Duration::ZERO) };
        if let Some(until) = e.blocked_until {
            if now < until {
                return (false, until - now);
            }
        }
        if now.duration_since(e.first) > self.window {
            entries.remove(key);
        }
        (true, Duration::ZERO)
    }

    /// Records a failed attempt, blocking the key past the threshold.
    pub fn fail(&self, key: &str) {
        let mut entries = self.entries.lock().unwrap();
        let now = Instant::now();
        let e = entries.entry(key.to_string()).or_insert(Entry {
            failures: 0,
            first: now,
            blocked_until: None,
        });
        if now.duration_since(e.first) > self.window {
            e.first = now;
            e.failures = 0;
        }
        e.failures += 1;
        if e.failures >= self.max {
            e.blocked_until = Some(now + self.block);
            e.failures = 0;
            e.first = now;
        }
    }

    /// Clears the failure state for a key after a successful login.
    pub fn reset(&self, key: &str) {
        self.entries.lock().unwrap().remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_after_threshold() {
        let l = RateLimiter::new(3, Duration::from_secs(60), Duration::from_secs(10));
        for _ in 0..2 {
            assert!(l.allow("k").0);
            l.fail("k");
        }
        assert!(l.allow("k").0);
        l.fail("k"); // third failure crosses the threshold
        let (ok, wait) = l.allow("k");
        assert!(!ok);
        assert!(wait > Duration::ZERO);
        // A different key is unaffected.
        assert!(l.allow("other").0);
        // Reset clears the block.
        l.reset("k");
        assert!(l.allow("k").0);
    }
}
