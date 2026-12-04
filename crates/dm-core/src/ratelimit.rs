//! Speed limits: a token bucket that connections draw from as data arrives.
//!
//! A connection that is ahead of the limit waits before reading on, so the server's
//! sending slows to match (TCP flow control). One [`RateLimit`] can be shared by many
//! downloads (a limit for all of them) and a download can draw from several (its own
//! limit and the shared one): it then gets the lowest.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// How much may arrive at once after a pause, in seconds of the limit.
const BURST_SECS: f64 = 0.25;
/// But never less than this, so a low limit still lets a whole network read through.
const MIN_BURST: f64 = 64.0 * 1024.0;

#[derive(Debug)]
pub struct RateLimit {
    /// Bytes per second; 0 = no limit.
    rate: AtomicU64,
    /// Tokens (bytes) available, and when they were last topped up. Negative: borrowed
    /// by a read that was larger than what was there, paid back by waiting.
    bucket: Mutex<(f64, Instant)>,
}

impl Default for RateLimit {
    fn default() -> Self {
        Self::new(0)
    }
}

impl RateLimit {
    /// `bytes_per_sec` 0: no limit (it can be set later).
    pub fn new(bytes_per_sec: u64) -> Self {
        Self { rate: AtomicU64::new(bytes_per_sec), bucket: Mutex::new((0.0, Instant::now())) }
    }

    pub fn rate(&self) -> u64 {
        self.rate.load(Relaxed)
    }

    /// Change the limit; downloads using it follow at once. 0 removes it.
    pub fn set_rate(&self, bytes_per_sec: u64) {
        self.rate.store(bytes_per_sec, Relaxed);
    }

    /// Count `n` bytes that arrived; how long to wait before reading more.
    pub fn charge(&self, n: u64) -> Duration {
        let rate = self.rate() as f64;
        if rate <= 0.0 {
            return Duration::ZERO;
        }
        let burst = (rate * BURST_SECS).max(MIN_BURST);
        let mut b = self.bucket.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let (tokens, at) = *b;
        let tokens = (tokens + now.duration_since(at).as_secs_f64() * rate).min(burst) - n as f64;
        *b = (tokens, now);
        if tokens >= 0.0 { Duration::ZERO } else { Duration::from_secs_f64(-tokens / rate) }
    }

    /// Count `n` bytes and wait as long as the limit asks.
    pub async fn take(&self, n: u64) {
        let wait = self.charge(n);
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_limit_never_waits() {
        let l = RateLimit::new(0);
        assert_eq!(l.charge(u64::MAX / 4), Duration::ZERO);
    }

    #[test]
    fn waits_for_what_was_borrowed() {
        let l = RateLimit::new(100 * 1024);
        // The burst (64 KiB here) is free once the bucket has filled; start it empty.
        let w = l.charge(100 * 1024);
        assert!((w.as_secs_f64() - 1.0).abs() < 0.05, "{w:?}");
        // The debt stays: more data waits longer.
        let w2 = l.charge(50 * 1024);
        assert!((w2.as_secs_f64() - 1.5).abs() < 0.05, "{w2:?}");
        l.set_rate(0);
        assert_eq!(l.charge(1 << 30), Duration::ZERO);
    }

    #[tokio::test]
    async fn holds_a_reader_to_the_limit() {
        let l = RateLimit::new(512 * 1024);
        let t = Instant::now();
        // 1 MiB in 16 KiB reads at 512 KiB/s: about 2 s.
        for _ in 0..64 {
            l.take(16 * 1024).await;
        }
        let secs = t.elapsed().as_secs_f64();
        assert!((1.8..2.4).contains(&secs), "{secs}");
    }
}
