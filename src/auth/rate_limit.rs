//! Lightweight in-memory sliding-window rate limiter (`architecture.md` §7).
//!
//! Used to bound brute-force login / token exchange attempts and dynamic-client registration
//! abuse. Keyed by client IP (or a caller-supplied composite key). No external dependency.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug)]
struct Bucket {
    hits: VecDeque<Instant>,
}

/// A per-key sliding-window counter.
#[derive(Debug)]
pub struct SlidingWindowLimiter {
    window: Duration,
    max: usize,
    buckets: Mutex<HashMap<String, Bucket>>,
}

impl SlidingWindowLimiter {
    pub fn new(window: Duration, max: usize) -> Self {
        Self {
            window,
            max: max.max(1),
            buckets: Mutex::new(HashMap::new()),
        }
    }

    /// Drop timestamps older than the window and return the current hit count.
    fn prune<'a>(&self, bucket: &'a mut Bucket, now: Instant) -> usize {
        while let Some(front) = bucket.hits.front() {
            if now.duration_since(*front) >= self.window {
                bucket.hits.pop_front();
            } else {
                break;
            }
        }
        bucket.hits.len()
    }

    /// Number of seconds until the oldest in-window hit expires (>= 1).
    fn retry_after(&self, bucket: &Bucket, now: Instant) -> u64 {
        bucket
            .hits
            .front()
            .map(|oldest| {
                self.window
                    .saturating_sub(now.duration_since(*oldest))
                    .as_secs()
                    .max(1)
            })
            .unwrap_or(1)
    }

    /// Check whether `key` is under the limit, without recording a hit.
    pub fn check(&self, key: &str) -> Result<(), u64> {
        let now = Instant::now();
        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let bucket = map.entry(key.to_string()).or_insert_with(|| Bucket {
            hits: VecDeque::new(),
        });
        let count = self.prune(bucket, now);
        if count >= self.max {
            Err(self.retry_after(bucket, now))
        } else {
            Ok(())
        }
    }

    /// Record one hit for `key` (used for failures only on login endpoints).
    pub fn record(&self, key: &str) {
        let now = Instant::now();
        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let bucket = map.entry(key.to_string()).or_insert_with(|| Bucket {
            hits: VecDeque::new(),
        });
        self.prune(bucket, now);
        bucket.hits.push_back(now);
        // Opportunistic cleanup so an attacker cannot grow the map without bound.
        if map.len() > 4096 {
            map.retain(|_, b| {
                b.hits
                    .back()
                    .is_some_and(|t| now.duration_since(*t) < self.window)
            });
        }
    }

    /// Atomically check-and-record (for registration / token endpoints where every request
    /// counts, successful or not).
    pub fn check_and_record(&self, key: &str) -> Result<(), u64> {
        self.check(key)?;
        self.record(key);
        Ok(())
    }

    /// Forget all state for `key` (e.g. after a successful login).
    pub fn reset(&self, key: &str) {
        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_after_limit_and_reports_retry_after() {
        let limiter = SlidingWindowLimiter::new(Duration::from_secs(60), 2);
        assert!(limiter.check("ip").is_ok());
        limiter.record("ip");
        assert!(limiter.check("ip").is_ok());
        limiter.record("ip");
        let retry = limiter.check("ip").unwrap_err();
        assert!(retry >= 1 && retry <= 60, "retry_after={retry}");
        // Different key is unaffected.
        assert!(limiter.check("other").is_ok());
        limiter.reset("ip");
        assert!(limiter.check("ip").is_ok());
    }

    #[test]
    fn check_and_record_counts_every_call() {
        let limiter = SlidingWindowLimiter::new(Duration::from_secs(60), 1);
        assert!(limiter.check_and_record("k").is_ok());
        assert!(limiter.check_and_record("k").is_err());
    }

    #[test]
    fn old_hits_expire() {
        let limiter = SlidingWindowLimiter::new(Duration::from_millis(30), 1);
        limiter.record("k");
        assert!(limiter.check("k").is_err());
        std::thread::sleep(Duration::from_millis(60));
        assert!(limiter.check("k").is_ok());
    }
}
