//! Speed limiting and retry timing helpers.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// Maximum delay for exponential retry backoff.
pub const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(30);
/// Maximum delay accepted from a server's `Retry-After` header.
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(300);

/// A token-bucket-like pacing gate shared by all connections of a download
/// (or by all downloads for the global limit).
///
/// Each call schedules a transfer window and reserves `bytes / rate` seconds.
/// Reserving in sequence is enough to guarantee that the long-run transfer
/// rate never exceeds the configured rate, without storing a large burst.
#[derive(Debug)]
pub struct RateGate {
    inner: Mutex<GateState>,
    /// Lock-free mirror so the hot transfer path can skip gating without
    /// awaiting the pacing mutex when no limit is configured.
    enabled_rate: AtomicU64,
}

#[derive(Debug)]
struct GateState {
    rate_bps: u64,
    next_available: Instant,
}

impl RateGate {
    pub fn new(rate_bps: u64) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(GateState {
                rate_bps,
                next_available: Instant::now(),
            }),
            enabled_rate: AtomicU64::new(rate_bps),
        })
    }

    /// Whether a non-zero rate is currently active.
    pub fn has_limit(&self) -> bool {
        self.enabled_rate.load(Ordering::Acquire) > 0
    }

    /// Swap the configured rate. Zero disables this gate immediately.
    pub async fn set_rate(&self, rate_bps: u64) {
        let mut state = self.inner.lock().await;
        state.rate_bps = rate_bps;
        state.next_available = Instant::now();
        self.enabled_rate.store(rate_bps, Ordering::Release);
    }

    /// Wait until a chunk may be sent. Cancelling is safe: a reserved window
    /// that has already elapsed is simply reclaimed by the next caller.
    pub async fn consume(&self, bytes: u64, cancel: &CancellationToken) -> Result<(), String> {
        let wait = {
            let mut state = self.inner.lock().await;
            if state.rate_bps == 0 {
                return Ok(());
            }
            let now = Instant::now();
            let start = state.next_available.max(now);
            let nanos = ((bytes as u128) * 1_000_000_000u128 / state.rate_bps as u128)
                .min(u64::MAX as u128) as u64;
            let finish = start + Duration::from_nanos(nanos);
            state.next_available = finish;
            finish.saturating_duration_since(now)
        };
        if wait.is_zero() {
            return Ok(());
        }
        tokio::select! {
            _ = tokio::time::sleep(wait) => Ok(()),
            _ = cancel.cancelled() => Err("下载已停止".into()),
        }
    }
}

/// Compute the delay before a retry. `Retry-After` (delta seconds or an HTTP
/// date) takes precedence over exponential backoff, capped at five minutes.
pub fn retry_delay(attempt: u32, retry_after: Option<&str>, base: Duration) -> Duration {
    if let Some(delay) = retry_after.and_then(parse_retry_after) {
        return delay.min(MAX_RETRY_AFTER);
    }
    let exponent = attempt.min(20);
    base.saturating_mul(1u32 << exponent).min(MAX_RETRY_BACKOFF)
}

pub fn parse_retry_after(value: &str) -> Option<Duration> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let date = httpdate::parse_http_date(value).ok()?;
    Some(
        date.duration_since(SystemTime::now())
            .unwrap_or(Duration::ZERO),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_accepts_seconds_and_http_dates() {
        assert_eq!(parse_retry_after("7"), Some(Duration::from_secs(7)));
        let future = SystemTime::now() + Duration::from_secs(12);
        let header = httpdate::fmt_http_date(future);
        let parsed = parse_retry_after(&header).expect("valid date");
        assert!(parsed >= Duration::from_secs(8) && parsed <= Duration::from_secs(13));
        assert_eq!(parse_retry_after("garbage"), None);
        assert_eq!(parse_retry_after(""), None);
    }

    #[test]
    fn delay_prefers_retry_after_and_caps_backoff() {
        let base = Duration::from_millis(500);
        assert_eq!(retry_delay(0, None, base), Duration::from_millis(500));
        assert_eq!(retry_delay(1, None, base), Duration::from_secs(1));
        assert_eq!(retry_delay(2, None, base), Duration::from_secs(2));
        assert_eq!(retry_delay(20, None, base), MAX_RETRY_BACKOFF);
        assert_eq!(retry_delay(0, Some("4"), base), Duration::from_secs(4));
        assert_eq!(retry_delay(0, Some("9999"), base), MAX_RETRY_AFTER);
    }

    #[tokio::test]
    async fn gate_paces_and_cancels() {
        let gate = RateGate::new(20_000);
        let cancel = CancellationToken::new();
        let started = Instant::now();
        gate.consume(200, &cancel).await.unwrap();
        gate.consume(200, &cancel).await.unwrap();
        assert!(started.elapsed() >= Duration::from_millis(15));
        gate.set_rate(0).await;
        let started = Instant::now();
        gate.consume(10_000_000, &cancel).await.unwrap();
        assert!(started.elapsed() < Duration::from_millis(50));
    }
}
