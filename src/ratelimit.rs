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

/// Cheap-to-clone handle. `None` inside = unlimited (zero-cost fast path).
#[derive(Clone)]
pub struct Limiter {
    inner: Option<Arc<Bucket>>,
}

struct Bucket {
    rate: f64,
    capacity: f64,
    state: Mutex<State>,
}

struct State {
    tokens: f64,
    last: Instant,
}

impl Limiter {
    pub fn unlimited() -> Self {
        Self { inner: None }
    }

    /// `bytes_per_sec == 0` means unlimited.
    pub fn new(bytes_per_sec: u64) -> Self {
        if bytes_per_sec == 0 {
            return Self::unlimited();
        }
        let rate = bytes_per_sec as f64;
        let capacity = burst_capacity(rate);
        Self {
            inner: Some(Arc::new(Bucket {
                rate,
                capacity,
                state: Mutex::new(State { tokens: capacity, last: Instant::now() }),
            })),
        }
    }

    pub fn from_option(bytes_per_sec: Option<u64>) -> Self {
        match bytes_per_sec {
            Some(n) if n > 0 => Self::new(n),
            _ => Self::unlimited(),
        }
    }

    pub fn is_limited(&self) -> bool {
        self.inner.is_some()
    }

    /// Consume `n` bytes, sleeping as long as the bucket needs to refill.
    /// Safe to call from many tasks concurrently; the aggregate is enforced.
    pub async fn acquire(&self, n: u64) {
        let Some(b) = self.inner.as_ref() else { return };
        if n == 0 {
            return;
        }
        // A read larger than the burst capacity would never be satisfied in one
        // go, so split it into capacity-sized slices.
        let mut left = n;
        while left > 0 {
            let take = left.min(b.capacity as u64).max(1);
            b.consume(take as f64).await;
            left -= take;
        }
    }
}

impl Bucket {
    async fn consume(&self, n: f64) {
        loop {
            // Compute how long to wait while holding the lock, then release it
            // BEFORE sleeping - holding it across a sleep would serialise every
            // connection (the same bug class as the file-lock one in engine.rs).
            let wait = {
                let mut st = self.state.lock().await;
                let now = Instant::now();
                let elapsed = now.duration_since(st.last).as_secs_f64();
                st.last = now;
                st.tokens = (st.tokens + elapsed * self.rate).min(self.capacity);
                if st.tokens >= n {
                    st.tokens -= n;
                    return;
                }
                let deficit = n - st.tokens;
                Duration::from_secs_f64(deficit / self.rate)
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
}
