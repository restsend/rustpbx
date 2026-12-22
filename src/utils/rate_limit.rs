//! Fixed-window per-key rate limiter with bounded FIFO/LRU memory.
//!
//! One instance belongs to the route owner that mounts the guarded endpoint;
//! there is no process-global state. Keys are evicted by LRU once the cap is
//! reached, so memory stays bounded even under a key-flooding client.

use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use lru::LruCache;
use parking_lot::Mutex;

/// Default maximum number of tracked keys per limiter.
pub const DEFAULT_CAP: usize = 4096;

/// Sliding window length for budget resets.
const WINDOW: Duration = Duration::from_secs(60);

/// Per-key counter with a 60-second reset window and an LRU-capped key set.
pub struct SlidingWindowRateLimiter {
    entries: Mutex<LruCache<String, (Instant, u32)>>,
}

impl SlidingWindowRateLimiter {
    /// Create a limiter tracking at most `cap` keys. A zero cap falls back to
    /// [`DEFAULT_CAP`].
    pub fn new(cap: usize) -> Self {
        let cap = NonZeroUsize::new(cap)
            .unwrap_or_else(|| NonZeroUsize::new(DEFAULT_CAP).expect("DEFAULT_CAP is non-zero"));
        Self {
            entries: Mutex::new(LruCache::new(cap)),
        }
    }

    /// Account one request for `key`; returns `true` while the request is
    /// within `budget` in the current window. `budget == 0` disables the
    /// guard (always allows) without allocating a key entry.
    pub fn check(&self, key: &str, budget: u32) -> bool {
        if budget == 0 {
            return true;
        }
        let now = Instant::now();
        let mut entries = self.entries.lock();
        let entry = entries.get_or_insert_mut(key.to_string(), || (now, 0));
        if entry.0.elapsed() >= WINDOW {
            *entry = (now, 0);
        }
        entry.1 = entry.1.saturating_add(1);
        entry.1 <= budget
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_after_budget_and_resets_window() {
        let limiter = SlidingWindowRateLimiter::new(DEFAULT_CAP);
        assert!(limiter.check("client", 2));
        assert!(limiter.check("client", 2));
        assert!(!limiter.check("client", 2));
        // Simulate the window elapsing.
        {
            let mut entries = limiter.entries.lock();
            let entry = entries.get_mut("client").unwrap();
            entry.0 = Instant::now() - WINDOW;
        }
        assert!(limiter.check("client", 2));
    }

    #[test]
    fn budgets_are_keyed_independently() {
        let limiter = SlidingWindowRateLimiter::new(DEFAULT_CAP);
        assert!(limiter.check("a", 1));
        assert!(!limiter.check("a", 1));
        assert!(limiter.check("b", 1));
    }

    #[test]
    fn zero_budget_always_allows_without_tracking() {
        let limiter = SlidingWindowRateLimiter::new(DEFAULT_CAP);
        for _ in 0..10 {
            assert!(limiter.check("any", 0));
        }
        assert_eq!(limiter.entries.lock().len(), 0);
    }

    #[test]
    fn lru_eviction_caps_memory_and_resets_evicted_key_budget() {
        let limiter = SlidingWindowRateLimiter::new(2);
        assert!(limiter.check("a", 1));
        assert!(limiter.check("b", 1));
        // b is the most recently used; inserting c evicts a.
        assert!(limiter.check("c", 1));
        assert_eq!(limiter.entries.lock().len(), 2);
        // a was evicted: it starts with a fresh budget instead of being
        // rejected from the previous window.
        assert!(limiter.check("a", 1));
        assert_eq!(limiter.entries.lock().len(), 2);
        // b was the least recently used once a returned.
        assert!(!limiter.entries.lock().contains("b"));
    }
}
