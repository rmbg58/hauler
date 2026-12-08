//! Global token-bucket rate limiter.
//!
//! Why a token bucket (and not "sleep between chunks"): a per-connection sleep
//! makes the limit depend on how many connections happen to be running, so the
//! effective cap drifts as chunks finish. A single bucket shared by every
//! in-flight connection makes `--max-speed` mean the *process aggregate*, which
//! is what a user typing `--max-speed 5M` actually expects.
//!
//! Burst capacity is 0.5 s worth of tokens (min 64 KiB) so that a single large
//! read does not stall a whole second, while still keeping the 1-second average
//! honest.
use anyhow::{bail, Result};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;

/// Burst allowance: half a second of tokens, floored at 64 KiB so one large read
/// does not stall a whole second - but never more than a second's worth, or a
/// small cap (`--max-speed 1K`) would allow a 64-second burst before throttling.
fn burst_capacity(rate: f64) -> f64 {
    (rate * 0.5).max(64.0 * 1024.0).min(rate)
}

/// Cheap-to-clone handle shared by every chunk of one task.
///
/// `rate == 0` means unlimited (zero-cost fast path in `acquire`). The rate is
/// an atomic so the GUI's speed slider can retune a RUNNING task without
/// restarting it: `set_rate` writes the atomic, and the next read sees it.
/// Capacity is recomputed from the new rate under the state lock so a switch
/// from turbo to 512K cannot leave a 5 MB burst in the bucket.
#[derive(Clone)]
pub struct Limiter {
    inner: Arc<Bucket>,
    /// Process-wide override driven by the GUI speed slider. `-1` = disabled
    /// (use the task's own rate); `0` = unlimited; `>0` = bytes/sec cap. Every
    /// clone of a task's limiter shares this arc, so one store retunes all
    /// running chunks on their next `acquire` without restarting anything.
    global: Option<Arc<AtomicI64>>,
}

struct Bucket {
    rate: AtomicU64,
    state: Mutex<State>,
}

struct State {
    tokens: f64,
    last: Instant,
    capacity: f64,
}

impl Limiter {
    #[allow(dead_code)] // public API + used by tests
    pub fn unlimited() -> Self {
        Self::new(0)
    }

    /// `bytes_per_sec == 0` means unlimited.
    pub fn new(bytes_per_sec: u64) -> Self {
        Self::with_global(bytes_per_sec, None)
    }

    /// Attach a process-wide slider override. Shared across all clones.
    pub fn with_global(bytes_per_sec: u64, global: Option<Arc<AtomicI64>>) -> Self {
        let cap = burst_capacity(bytes_per_sec as f64);
        Self {
            inner: Arc::new(Bucket {
                rate: AtomicU64::new(bytes_per_sec),
                state: Mutex::new(State { tokens: cap, last: Instant::now(), capacity: cap }),
            }),
            global,
        }
    }

    pub fn from_option(bytes_per_sec: Option<u64>) -> Self {
        Self::new(bytes_per_sec.unwrap_or(0))
    }

    pub fn is_limited(&self) -> bool {
        self.rate() > 0
    }

    /// Effective cap: the slider wins when set, else the task's own cap.
    pub fn rate(&self) -> u64 {
        if let Some(g) = self.global.as_ref() {
            let v = g.load(Ordering::Relaxed);
            if v >= 0 {
                return v as u64;
            }
        }
        self.inner.rate.load(Ordering::Relaxed)
    }

    /// Retune in place. Safe from any thread; takes effect on the next read.
    /// Tokens are clamped to the new burst so throttling down is immediate.
    #[allow(dead_code)] // public API + used by tests
    pub fn set_rate(&self, bytes_per_sec: u64) {
        self.inner.rate.store(bytes_per_sec, Ordering::Relaxed);
        if let Ok(mut st) = self.inner.state.try_lock() {
            st.capacity = burst_capacity(bytes_per_sec as f64);
            st.tokens = st.tokens.min(st.capacity);
            st.last = Instant::now();
        }
    }

    /// Consume `n` bytes, sleeping as long as the bucket needs to refill.
    /// Safe to call from many tasks concurrently; the aggregate is enforced.
    pub async fn acquire(&self, n: u64) {
        if n == 0 {
            return;
        }
        let rate = self.rate();
        if rate == 0 {
            return;
        }
        let b = &self.inner;
        // A read larger than the burst capacity would never be satisfied in one
        // go, so split it into capacity-sized slices. Cap the slice against the
        // CURRENT rate: a stale larger capacity would let one read take longer
        // than a second at a newly lowered rate.
        let cap = burst_capacity(rate as f64).max(1.0) as u64;
        let mut left = n;
        while left > 0 {
            let take = left.min(cap).max(1);
            b.consume(take as f64, rate).await;
            left -= take;
            // Honour a slider change between slices without recursion.
            let now_rate = self.rate();
            if now_rate != rate {
                let rest = left;
                if rest > 0 {
                    Box::pin(self.acquire(rest)).await;
                }
                return;
            }
        }
    }
}

impl Bucket {
    async fn consume(&self, n: f64, rate: u64) {
        if rate == 0 {
            return;
        }
        let rate_f = rate as f64;
        loop {
            // Compute how long to wait while holding the lock, then release it
            // BEFORE sleeping - holding it across a sleep would serialise every
            // connection (the same bug class as the file-lock one in engine.rs).
            let wait = {
                let mut st = self.state.lock().await;
                let now = Instant::now();
                let elapsed = now.duration_since(st.last).as_secs_f64();
                st.last = now;
                st.capacity = burst_capacity(rate_f);
                st.tokens = (st.tokens + elapsed * rate_f).min(st.capacity);
                if st.tokens >= n {
                    st.tokens -= n;
                    return;
                }
                let deficit = n - st.tokens;
                Duration::from_secs_f64(deficit / rate_f)
            };
            tokio::time::sleep(wait).await;
        }
    }
}

/// Parse a human rate spec into bytes/second.
///
/// Accepts `5242880`, `5M`, `5MB`, `5MiB`, `500K`, `1.5M`, `10M/s`.
/// Both decimal (MB = 10^6) and binary (MiB = 2^20) suffixes are honoured;
/// a bare `M` is treated as binary because that is what users mean when they
/// say "5 meg" about a download.
pub fn parse_speed(raw: &str) -> Result<u64> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        bail!("empty speed spec");
    }
    let s = s.trim_end_matches("/s").trim();
    if s == "0" || s == "off" || s == "none" || s == "unlimited" {
        return Ok(0);
    }

    let digits_end = s
        .char_indices()
        .position(|(_, c)| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(digits_end);
    if num.is_empty() {
        bail!("speed spec {:?} has no number", raw);
    }
    let value: f64 = num.parse().map_err(|_| anyhow::anyhow!("invalid number in {:?}", raw))?;
    if value < 0.0 {
        bail!("speed must be non-negative");
    }

    let mult: f64 = match unit.trim() {
        "" | "b" => 1.0,
        "k" | "kib" => 1024.0,
        "kb" => 1000.0,
        "m" | "mib" => 1024.0 * 1024.0,
        "mb" => 1_000_000.0,
        "g" | "gib" => 1024.0 * 1024.0 * 1024.0,
        "gb" => 1_000_000_000.0,
        other => bail!("unknown unit {:?} in speed spec {:?}", other, raw),
    };
    let bytes = value * mult;
    if !bytes.is_finite() || bytes > u64::MAX as f64 {
        bail!("speed spec {:?} out of range", raw);
    }
    Ok(bytes.round() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_bytes() {
        assert_eq!(parse_speed("1048576").unwrap(), 1048576);
    }

    #[test]
    fn parses_binary_and_decimal_suffixes() {
        assert_eq!(parse_speed("1K").unwrap(), 1024);
        assert_eq!(parse_speed("1KB").unwrap(), 1000);
        assert_eq!(parse_speed("2M").unwrap(), 2 * 1024 * 1024);
        assert_eq!(parse_speed("2MB").unwrap(), 2_000_000);
        assert_eq!(parse_speed("1G").unwrap(), 1024 * 1024 * 1024);
    }

    #[test]
    fn parses_fractional_and_per_second_suffix() {
        assert_eq!(parse_speed("1.5M").unwrap(), 1572864);
        assert_eq!(parse_speed("10M/s").unwrap(), 10 * 1024 * 1024);
    }

    #[test]
    fn off_means_unlimited() {
        assert_eq!(parse_speed("0").unwrap(), 0);
        assert_eq!(parse_speed("off").unwrap(), 0);
        assert!(!Limiter::from_option(Some(0)).is_limited());
    }

    #[test]
    fn burst_never_exceeds_one_second_of_tokens() {
        assert_eq!(burst_capacity(1024.0), 1024.0, "a 1 KiB/s cap must not allow a 64 KiB burst");
        assert_eq!(burst_capacity(200_000.0), 100_000.0);
        assert_eq!(burst_capacity(10_000_000.0), 5_000_000.0);
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse_speed("").is_err());
        assert!(parse_speed("fast").is_err());
        assert!(parse_speed("10 parsecs").is_err());
    }

    #[tokio::test]
    async fn limiter_enforces_aggregate_rate() {
        // 4 MiB/s with a 0.5 s burst (2 MiB of starting tokens). Asking for 4 MiB
        // means 2 MiB must be refilled at 4 MiB/s, so ~0.5 s of real time.
        let l = Limiter::new(4 * 1024 * 1024);
        let start = Instant::now();
        l.acquire(4 * 1024 * 1024).await;
        let elapsed = start.elapsed().as_secs_f64();
        assert!(elapsed > 0.15, "expected some throttle, got {}s", elapsed);
        assert!(elapsed < 3.0, "over-throttled: {}s", elapsed);
    }

    #[tokio::test]
    async fn concurrent_callers_share_one_budget() {
        // Two tasks each asking for 2 MiB against a 4 MiB/s bucket must together
        // still take about as long as a single 4 MiB request - i.e. the cap is
        // the process aggregate, not per connection.
        let l = Limiter::new(4 * 1024 * 1024);
        let start = Instant::now();
        let a = l.clone();
        let b = l.clone();
        let (r1, r2) = tokio::join!(
            tokio::spawn(async move { a.acquire(2 * 1024 * 1024).await }),
            tokio::spawn(async move { b.acquire(2 * 1024 * 1024).await })
        );
        r1.unwrap();
        r2.unwrap();
        let elapsed = start.elapsed().as_secs_f64();
        // 4 MiB total with a 2 MiB head start -> ~0.5 s, NOT 0.5 s per task.
        assert!(elapsed < 2.0, "per-task bucketing? took {}s", elapsed);
    }

    #[tokio::test]
    async fn unlimited_never_blocks() {
        let l = Limiter::unlimited();
        l.acquire(1 << 40).await; // returns immediately
    }

    #[tokio::test]
    async fn set_rate_retunes_a_running_limiter() {
        let l = Limiter::new(10 * 1024 * 1024);
        assert!(l.is_limited());
        // Turbo then throttle down: the burst must shrink with the rate.
        l.set_rate(0);
        assert!(!l.is_limited());
        let start = Instant::now();
        l.acquire(1 << 20).await;
        assert!(start.elapsed().as_secs_f64() < 0.2, "unlimited acquire stalled");
        l.set_rate(512 * 1024);
        assert!(l.is_limited());
        let start = Instant::now();
        l.acquire(512 * 1024).await;
        assert!(
            start.elapsed().as_secs_f64() > 0.15,
            "throttle-down did not take effect"
        );
    }
}
