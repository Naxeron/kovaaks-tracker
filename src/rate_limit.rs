//! Shared request pacing and 429 cooldown coordination across worker threads.

use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, NaiveDateTime};

/// Parse HTTP `Retry-After` as non-negative seconds (numeric or HTTP date).
pub fn parse_retry_after(value: Option<&str>, now_unix_secs: Option<f64>) -> Option<f64> {
    let raw = value?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(secs) = raw.parse::<f64>() {
        return (secs.is_finite() && secs >= 0.0).then_some(secs);
    }

    let now = now_unix_secs.unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0)
    });

    if let Ok(dt) = DateTime::parse_from_rfc2822(raw) {
        let secs = dt.timestamp() as f64 - now;
        return secs.is_finite().then_some(secs.max(0.0));
    }

    // RFC 7231 IMF-fixdate / obsolete RFC 850 / asctime formats
    for fmt in [
        "%a, %d %b %Y %H:%M:%S GMT",
        "%A, %d-%b-%y %H:%M:%S GMT",
        "%a %b %e %H:%M:%S %Y",
    ] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(raw, fmt) {
            let secs = ndt.and_utc().timestamp() as f64 - now;
            return secs.is_finite().then_some(secs.max(0.0));
        }
    }

    None
}

struct PacerState {
    base_interval: f64,
    interval: f64,
    max_interval: f64,
    cooldown_default: f64,
    next_cooldown: f64,
    wave_cooldown: f64,
    next_request_at: f64,
    cooldown_until: f64,
    last_rate_limit: f64,
    last_relaxation: f64,
    successes: u32,
}

/// Admits HTTP requests at a conservative pace and shares 429 cooldowns across workers.
pub struct RequestPacer {
    origin: Instant,
    state: Mutex<PacerState>,
}

impl Default for RequestPacer {
    fn default() -> Self {
        Self::new(0.25, 15.0, 4.0)
    }
}

impl RequestPacer {
    pub fn new(interval: f64, cooldown_default: f64, max_interval: f64) -> Self {
        assert!(
            interval.is_finite() && interval > 0.0
                && cooldown_default.is_finite() && cooldown_default > 0.0
                && max_interval.is_finite() && max_interval >= interval,
            "Pacing intervals and cooldowns must be finite and positive"
        );
        let cooldown_default = cooldown_default.min(120.0);
        Self {
            origin: Instant::now(),
            state: Mutex::new(PacerState {
                base_interval: interval,
                interval,
                max_interval,
                cooldown_default,
                next_cooldown: cooldown_default,
                wave_cooldown: cooldown_default,
                next_request_at: 0.0,
                cooldown_until: 0.0,
                last_rate_limit: 0.0,
                last_relaxation: 0.0,
                successes: 0,
            }),
        }
    }

    fn elapsed_secs(&self) -> f64 {
        self.origin.elapsed().as_secs_f64()
    }

    /// Wait for admission; returns `false` if `cancel_check` triggers first.
    pub fn wait<F: Fn() -> bool>(&self, cancel_check: Option<&F>) -> bool {
        let sleep_limit = if cancel_check.is_some() { 0.1 } else { 1.0 };
        loop {
            if let Some(check) = cancel_check
                && check()
            {
                return false;
            }
            let delay = {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let now = self.elapsed_secs();
                let wait_until = guard.next_request_at.max(guard.cooldown_until);
                let delay = wait_until - now;
                if delay <= 0.0 {
                    guard.next_request_at = now + guard.interval;
                    return true;
                }
                delay
            };
            std::thread::sleep(Duration::from_secs_f64(delay.min(sleep_limit)));
        }
    }

    /// Apply a shared 429 cooldown and return the remaining delay in seconds.
    pub fn record_rate_limit(&self, retry_after: Option<&str>) -> f64 {
        let hint = parse_retry_after(retry_after, None);
        self.record_rate_limit_at(self.elapsed_secs(), hint)
    }

    pub(crate) fn record_rate_limit_at(&self, now: f64, hint: Option<f64>) -> f64 {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if now >= guard.cooldown_until {
            guard.interval = (guard.interval * 2.0).min(guard.max_interval);
            guard.wave_cooldown = guard.next_cooldown;
            guard.next_cooldown = (guard.next_cooldown * 2.0).min(120.0);
        }
        let delay = guard.wave_cooldown.max(hint.unwrap_or(0.0));
        guard.cooldown_until = guard.cooldown_until.max(now + delay);
        guard.last_rate_limit = now;
        guard.successes = 0;
        (guard.cooldown_until - now).max(0.0)
    }

    /// Relax pacing only after 50 successes and 60s without a 429.
    pub fn record_success(&self) {
        self.record_success_at(self.elapsed_secs());
    }

    pub(crate) fn record_success_at(&self, now: f64) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if now < guard.cooldown_until {
            return;
        }
        guard.successes += 1;
        let last_event = guard.last_rate_limit.max(guard.last_relaxation);
        if guard.successes >= 50 && now - last_event >= 60.0 {
            guard.interval = (guard.interval * 0.8).max(guard.base_interval);
            guard.next_cooldown = (guard.next_cooldown / 2.0).max(guard.cooldown_default);
            guard.successes = 0;
            guard.last_relaxation = now;
        }
    }

    #[cfg(test)]
    pub(crate) fn current_interval(&self) -> f64 {
        self.state.lock().unwrap().interval
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pacer_doubles_once_per_wave_respects_retry_after_and_relaxes() {
        let pacer = RequestPacer::new(0.25, 15.0, 4.0);
        // First 429 at t=10s -> interval 0.25 -> 0.50, cooldown 15s (until t=25s)
        let d1 = pacer.record_rate_limit_at(10.0, None);
        assert!((d1 - 15.0).abs() < 1e-6);
        assert!((pacer.current_interval() - 0.50).abs() < 1e-6);

        // Second 429 during the SAME cooldown wave (t=12s) with Retry-After: 40s
        // must NOT double interval again, but extends cooldown to t=52s!
        let d2 = pacer.record_rate_limit_at(12.0, Some(40.0));
        assert!((d2 - 40.0).abs() < 1e-6);
        assert!((pacer.current_interval() - 0.50).abs() < 1e-6);

        // Successes during cooldown are ignored.
        for _ in 0..60 {
            pacer.record_success_at(20.0);
        }
        assert!((pacer.current_interval() - 0.50).abs() < 1e-6);

        // After 60s since last 429 (t=75s) and 50 successes -> relaxes 0.50 * 0.8 = 0.40!
        for _ in 0..50 {
            pacer.record_success_at(75.0);
        }
        assert!((pacer.current_interval() - 0.40).abs() < 1e-6);
    }
}
