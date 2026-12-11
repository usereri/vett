//! Rate limiting and a tiny TTL cache.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(60);

/// Sliding-window limiter: at most `per_minute` acquisitions in any 60s window.
pub struct RateLimiter {
    per_minute: usize,
    stamps: tokio::sync::Mutex<VecDeque<tokio::time::Instant>>,
}

impl RateLimiter {
    pub fn new(per_minute: usize) -> Self {
        Self { per_minute: per_minute.max(1), stamps: tokio::sync::Mutex::new(VecDeque::new()) }
    }

    pub async fn acquire(&self) {
        loop {
            let wait = {
                let mut s = self.stamps.lock().await;
                let now = tokio::time::Instant::now();
                while s.front().is_some_and(|t| now.duration_since(*t) >= WINDOW) {
                    s.pop_front();
                }
                if s.len() < self.per_minute {
                    s.push_back(now);
                    return;
                }
                WINDOW - now.duration_since(*s.front().expect("non-empty")) + Duration::from_millis(5)
            };
            tokio::time::sleep(wait).await;
        }
    }
}

/// Spaces calls at least `interval` apart (e.g. Jupiter free tier: 1 request every 2 s).
/// Callers queue on the lock, so concurrent calls go out one by one.
pub struct MinInterval {
    interval: Duration,
    next: tokio::sync::Mutex<Option<tokio::time::Instant>>,
}

impl MinInterval {
    pub fn new(interval: Duration) -> Self {
        Self { interval, next: tokio::sync::Mutex::new(None) }
    }

    pub async fn acquire(&self) {
        let mut next = self.next.lock().await;
        if let Some(at) = *next {
            tokio::time::sleep_until(at).await;
        }
        *next = Some(tokio::time::Instant::now() + self.interval);
    }
}

/// Thread-safe TTL cache with a size cap (expired entries are evicted first).
pub struct TtlCache<V: Clone> {
    max_entries: usize,
    map: Mutex<HashMap<String, (Instant, V)>>,
}

impl<V: Clone> TtlCache<V> {
    pub fn new(max_entries: usize) -> Self {
        Self { max_entries, map: Mutex::new(HashMap::new()) }
    }

    pub fn get(&self, key: &str) -> Option<V> {
        let mut m = self.map.lock().expect("cache poisoned");
        match m.get(key) {
            Some((exp, v)) if Instant::now() < *exp => Some(v.clone()),
            Some(_) => {
                m.remove(key);
                None
            }
            None => None,
        }
    }

    pub fn set(&self, key: impl Into<String>, v: V, ttl: Duration) {
        let mut m = self.map.lock().expect("cache poisoned");
        if m.len() >= self.max_entries {
            let now = Instant::now();
            m.retain(|_, (exp, _)| *exp > now);
            if m.len() >= self.max_entries
                && let Some(k) = m.keys().next().cloned()
            {
                m.remove(&k);
            }
        }
        m.insert(key.into(), (Instant::now() + ttl, v));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn limiter_waits_when_window_full() {
        let l = RateLimiter::new(2);
        let t0 = tokio::time::Instant::now();
        l.acquire().await;
        l.acquire().await;
        l.acquire().await; // must wait ~60s (time is paused, so this is instant in real time)
        assert!(t0.elapsed() >= Duration::from_secs(59));
    }

    #[tokio::test(start_paused = true)]
    async fn min_interval_spaces_calls() {
        let g = MinInterval::new(Duration::from_secs(2));
        let t0 = tokio::time::Instant::now();
        g.acquire().await;
        g.acquire().await;
        g.acquire().await;
        assert!(t0.elapsed() >= Duration::from_secs(4));
    }

    #[test]
    fn cache_expires() {
        let c = TtlCache::new(10);
        c.set("a", 1, Duration::from_secs(60));
        assert_eq!(c.get("a"), Some(1));
        c.set("b", 2, Duration::from_millis(0));
        assert_eq!(c.get("b"), None);
    }
}
