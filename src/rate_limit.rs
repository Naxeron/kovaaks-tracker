//! Shared request pacing, rolling-window quota smoothing, priority admission, and 429 cooldown coordination.

use std::collections::VecDeque;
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

    let now = now_unix_secs.unwrap_or_else(current_unix_secs);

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

/// Parse `X-RateLimit-Reset` / `RateLimit-Reset` as a non-negative delay in seconds.
///
/// Supports relative seconds, Unix epoch seconds (`>= 1e9`), and Unix epoch milliseconds (`>= 1e12`).
pub fn parse_rate_limit_reset(value: Option<&str>, now_unix_secs: Option<f64>) -> Option<f64> {
    let raw = value?.trim();
    if raw.is_empty() {
        return None;
    }
    let num = raw.parse::<f64>().ok()?;
    if !num.is_finite() || num < 0.0 {
        return None;
    }
    let delay = if num >= 1_000_000_000_000.0 {
        (num / 1000.0) - now_unix_secs.unwrap_or_else(current_unix_secs)
    } else if num >= 1_000_000_000.0 {
        num - now_unix_secs.unwrap_or_else(current_unix_secs)
    } else {
        num
    };
    if !delay.is_finite() {
        return None;
    }
    Some(delay.clamp(0.0, 3600.0))
}

fn current_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

struct PacerState {
    min_interval: f64,
    learned_floor: f64,
    interval: f64,
    max_interval: f64,
    // Rolling-window budget (e.g. KovaaKs' ~150-160 req/min IP quota): allows fast short bursts
    // at `min_interval` (4 req/s) for small refreshes, then smoothly settles to steady pacing
    // before the 60s window fills so bulk fetches avoid cascading 429 cooldown storms.
    window_secs: f64,
    max_per_window: f64,
    min_per_window: f64,
    max_per_window_cap: f64,
    learned_window_cap: Option<f64>,
    admitted: VecDeque<f64>,
    cooldown_default: f64,
    next_cooldown: f64,
    wave_cooldown: f64,
    next_request_at: f64,
    cooldown_until: f64,
    last_rate_limit: f64,
    last_relaxation: f64,
    successes: u32,
    high_priority_waiters: usize,
}

impl PacerState {
    fn prune_window(&mut self, now: f64) {
        if self.window_secs <= 0.0 {
            return;
        }
        let cutoff = now - self.window_secs;
        while let Some(&front) = self.admitted.front() {
            if front <= cutoff {
                self.admitted.pop_front();
            } else {
                break;
            }
        }
    }

    /// Compute effective spacing after admitting a request at `now` so short bursts run at
    /// `interval` while sustained fetches smoothly pace inside the rolling window budget.
    fn effective_spacing_after_admit(&self, now: f64) -> f64 {
        let base = self.interval.max(self.learned_floor);
        if self.window_secs <= 0.0 || self.max_per_window <= 0.0 {
            return base;
        }
        let cap = self.max_per_window.floor().max(1.0);
        let burst_threshold = (cap * 0.35).floor() as usize;
        let used = self.admitted.len();
        if used < burst_threshold {
            return base;
        }
        let steady = self.window_secs / cap;
        let remaining = (cap as usize).saturating_sub(used);
        let smooth = if remaining == 0 {
            self.admitted
                .front()
                .map(|&oldest| (oldest + self.window_secs - now).max(steady))
                .unwrap_or(steady)
        } else if let Some(&oldest) = self.admitted.front() {
            let time_left = (oldest + self.window_secs - now).max(0.0);
            time_left / remaining as f64
        } else {
            steady
        };
        base.max(steady).max(smooth).min(self.max_interval)
    }

    /// Additional wait required if the rolling window is completely full right now.
    fn window_wait_until(&self) -> f64 {
        if self.window_secs <= 0.0 || self.max_per_window <= 0.0 {
            return 0.0;
        }
        let cap = self.max_per_window.floor().max(1.0) as usize;
        if self.admitted.len() >= cap
            && let Some(&oldest) = self.admitted.front()
        {
            return oldest + self.window_secs;
        }
        0.0
    }
}

struct PriorityGuard<'a> {
    state: &'a Mutex<PacerState>,
    active: bool,
}

impl<'a> PriorityGuard<'a> {
    fn enter(state: &'a Mutex<PacerState>, high_priority: bool) -> Self {
        if high_priority {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.high_priority_waiters += 1;
        }
        Self {
            state,
            active: high_priority,
        }
    }
}

impl Drop for PriorityGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.high_priority_waiters = guard.high_priority_waiters.saturating_sub(1);
        }
    }
}

/// Admits HTTP requests with zero-drift rolling-window pacing, priority lanes, and shared 429 cooldowns.
pub struct RequestPacer {
    origin: Instant,
    state: Mutex<PacerState>,
}

impl Default for RequestPacer {
    fn default() -> Self {
        // Empirical KovaaKs IP quota is ~150-160 req/min (~2.5 req/s sustained) with a short
        // burst allowance. Allow bursts up to 4 req/s (0.25s) for small refreshes, then smoothly
        // pace at 144 req/min (2.4 req/s) to avoid cascading 429 cooldowns.
        Self::with_window(0.25, 0.25, 15.0, 4.0, 60.0, 144.0, 156.0)
    }
}

impl RequestPacer {
    pub fn new(interval: f64, cooldown_default: f64, max_interval: f64) -> Self {
        Self::with_bounds(interval, interval, cooldown_default, max_interval)
    }

    pub fn with_bounds(
        min_interval: f64,
        initial_interval: f64,
        cooldown_default: f64,
        max_interval: f64,
    ) -> Self {
        Self::with_window(
            min_interval,
            initial_interval,
            cooldown_default,
            max_interval,
            0.0,
            0.0,
            0.0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_window(
        min_interval: f64,
        initial_interval: f64,
        cooldown_default: f64,
        max_interval: f64,
        window_secs: f64,
        initial_per_window: f64,
        max_per_window_cap: f64,
    ) -> Self {
        assert!(
            min_interval.is_finite()
                && min_interval > 0.0
                && initial_interval.is_finite()
                && initial_interval >= min_interval
                && cooldown_default.is_finite()
                && cooldown_default > 0.0
                && max_interval.is_finite()
                && max_interval >= initial_interval,
            "Pacing intervals and cooldowns must be finite, positive, and ordered"
        );
        let cooldown_default = cooldown_default.min(120.0);
        let window_secs = if window_secs.is_finite() && window_secs > 0.0 {
            window_secs
        } else {
            0.0
        };
        let max_cap = if window_secs > 0.0 && max_per_window_cap.is_finite() && max_per_window_cap > 0.0 {
            max_per_window_cap.max(30.0)
        } else {
            0.0
        };
        let init_win = if window_secs > 0.0 && initial_per_window.is_finite() && initial_per_window > 0.0 {
            initial_per_window.clamp(30.0, max_cap.max(initial_per_window))
        } else {
            0.0
        };
        Self {
            origin: Instant::now(),
            state: Mutex::new(PacerState {
                min_interval,
                learned_floor: min_interval,
                interval: initial_interval,
                max_interval,
                window_secs,
                max_per_window: init_win,
                min_per_window: 30.0,
                max_per_window_cap: max_cap,
                learned_window_cap: None,
                admitted: VecDeque::with_capacity(init_win as usize + 8),
                cooldown_default,
                next_cooldown: cooldown_default,
                wave_cooldown: cooldown_default,
                next_request_at: 0.0,
                cooldown_until: 0.0,
                last_rate_limit: 0.0,
                last_relaxation: 0.0,
                successes: 0,
                high_priority_waiters: 0,
            }),
        }
    }

    fn elapsed_secs(&self) -> f64 {
        self.origin.elapsed().as_secs_f64()
    }

    /// Seed the rolling-window rate cap from a previously learned session value (persisted in SQLite).
    pub fn seed_window_cap(&self, rpm: f64) {
        if !rpm.is_finite() || rpm <= 0.0 {
            return;
        }
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.window_secs <= 0.0 || guard.max_per_window_cap <= 0.0 {
            return;
        }
        let clamped = rpm.clamp(guard.min_per_window, guard.max_per_window_cap);
        guard.max_per_window = clamped;
        if clamped < guard.max_per_window_cap {
            guard.learned_window_cap = Some(clamped);
        }
    }

    /// Current rolling-window request budget (requests per `window_secs`), if window limiting is enabled.
    pub fn current_window_cap(&self) -> Option<f64> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (guard.window_secs > 0.0 && guard.max_per_window > 0.0).then_some(guard.max_per_window)
    }

    /// Wait for normal-priority admission; returns `false` if `cancel_check` triggers first.
    pub fn wait<F: Fn() -> bool>(&self, cancel_check: Option<&F>) -> bool {
        self.wait_with_priority(cancel_check, false)
    }

    /// Wait for admission with optional priority (e.g. login or post-run auto-sync jumps ahead
    /// of bulk background workers while still respecting request spacing and 429 cooldowns).
    pub fn wait_with_priority<F: Fn() -> bool>(
        &self,
        cancel_check: Option<&F>,
        high_priority: bool,
    ) -> bool {
        let _prio_guard = PriorityGuard::enter(&self.state, high_priority);
        let sleep_limit = if cancel_check.is_some() { 0.05 } else { 0.5 };
        loop {
            if let Some(check) = cancel_check
                && check()
            {
                return false;
            }
            let delay = {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let now = self.elapsed_secs();
                if !high_priority && guard.high_priority_waiters > 0 {
                    0.02
                } else {
                    match Self::try_admit_locked(&mut guard, now) {
                        Ok(()) => return true,
                        Err(d) => d,
                    }
                }
            };
            std::thread::sleep(Duration::from_secs_f64(delay.min(sleep_limit)));
        }
    }

    fn try_admit_locked(guard: &mut PacerState, now: f64) -> Result<(), f64> {
        guard.prune_window(now);
        let wait_until = guard
            .next_request_at
            .max(guard.cooldown_until)
            .max(guard.window_wait_until());
        let delay = wait_until - now;
        if delay > 0.0 {
            return Err(delay);
        }

        if guard.window_secs > 0.0 {
            guard.admitted.push_back(now);
        }
        let spacing = guard.effective_spacing_after_admit(now);
        let overshoot = now - wait_until;
        if guard.next_request_at > 0.0
            && now >= guard.cooldown_until
            && overshoot <= spacing * 0.5
        {
            guard.next_request_at = (wait_until + spacing).max(now + spacing * 0.5);
        } else {
            guard.next_request_at = now + spacing;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn try_admit_at(&self, now: f64) -> Result<(), f64> {
        let mut guard = self.state.lock().unwrap();
        Self::try_admit_locked(&mut guard, now)
    }

    /// Apply a shared 429 cooldown and return the remaining delay in seconds.
    pub fn record_rate_limit(&self, retry_after: Option<&str>) -> f64 {
        let hint = parse_retry_after(retry_after, None);
        self.record_rate_limit_at(self.elapsed_secs(), hint)
    }

    /// Apply a shared 429 cooldown with an already-parsed delay hint (e.g. from `Retry-After` or `X-RateLimit-Reset`).
    pub fn record_rate_limit_hint(&self, hint_secs: Option<f64>) -> f64 {
        self.record_rate_limit_at(self.elapsed_secs(), hint_secs)
    }

    pub(crate) fn record_rate_limit_at(&self, now: f64, hint: Option<f64>) -> f64 {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.prune_window(now);
        if now >= guard.cooldown_until {
            let hit_interval = guard.interval;
            if guard.window_secs > 0.0 && guard.max_per_window > 0.0 {
                // Adapt rolling window budget below the rate that tripped 429 without letting
                // an early carryover 429 right after restart collapse the cap.
                let observed = guard.admitted.len() as f64;
                let candidate = if observed >= guard.max_per_window * 0.6 {
                    (guard.max_per_window * 0.90).min(observed * 0.92)
                } else {
                    guard.max_per_window * 0.90
                };
                let new_cap = candidate.max(guard.min_per_window);
                guard.max_per_window = new_cap;
                guard.learned_window_cap = Some(new_cap);
            } else {
                guard.learned_floor = guard
                    .learned_floor
                    .max((hit_interval * 1.15).min(guard.max_interval));
            }
            guard.interval = (hit_interval * 1.35).min(guard.max_interval);
            guard.wave_cooldown = guard.next_cooldown;
            guard.next_cooldown = (guard.next_cooldown * 2.0).min(120.0);
        }
        let delay = guard.wave_cooldown.max(hint.unwrap_or(0.0));
        guard.cooldown_until = guard.cooldown_until.max(now + delay);
        guard.last_rate_limit = now;
        guard.successes = 0;
        (guard.cooldown_until - now).max(0.0)
    }

    /// Proactively pause until a server-advertised reset window when `Remaining == 0`,
    /// avoiding a 429 penalty wave.
    pub fn record_quota_hint(&self, remaining: Option<u64>, reset_secs: Option<f64>) {
        self.record_quota_hint_at(self.elapsed_secs(), remaining, reset_secs);
    }

    pub(crate) fn record_quota_hint_at(
        &self,
        now: f64,
        remaining: Option<u64>,
        reset_secs: Option<f64>,
    ) {
        if remaining == Some(0)
            && let Some(reset) = reset_secs
            && reset.is_finite()
            && reset > 0.0
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let capped = reset.min(120.0);
            guard.cooldown_until = guard.cooldown_until.max(now + capped);
        }
    }

    /// Gradually relax pacing after sustained clean operation without a 429.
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
        if guard.successes >= 50 && now - last_event >= 45.0 {
            if now - guard.last_rate_limit >= 300.0 && guard.learned_floor > guard.min_interval {
                guard.learned_floor = (guard.learned_floor * 0.95).max(guard.min_interval);
            }
            let target_floor = guard.learned_floor.max(guard.min_interval);
            if guard.interval > target_floor {
                guard.interval = (guard.interval * 0.85).max(target_floor);
            }
            // Only probe window cap upward slightly after 3+ minutes completely 429-free.
            if guard.window_secs > 0.0
                && guard.max_per_window < guard.max_per_window_cap
                && (guard.learned_window_cap.is_none() || now - guard.last_rate_limit >= 180.0)
            {
                guard.max_per_window = (guard.max_per_window + 3.0).min(guard.max_per_window_cap);
            }
            guard.next_cooldown = (guard.next_cooldown / 2.0).max(guard.cooldown_default);
            guard.successes = 0;
            guard.last_relaxation = now;
        }
    }

    #[cfg(test)]
    pub(crate) fn current_interval(&self) -> f64 {
        self.state.lock().unwrap().interval
    }

    #[cfg(test)]
    pub(crate) fn learned_floor(&self) -> f64 {
        self.state.lock().unwrap().learned_floor
    }

    #[cfg(test)]
    pub(crate) fn cooldown_until(&self) -> f64 {
        self.state.lock().unwrap().cooldown_until
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pacer_backs_off_once_per_wave_learns_safe_floor_and_relaxes() {
        let pacer = RequestPacer::with_bounds(0.125, 0.25, 10.0, 4.0);
        // Probe faster after 50 clean successes and 45s -> 0.25 * 0.85 = 0.2125
        for _ in 0..50 {
            pacer.record_success_at(50.0);
        }
        assert!((pacer.current_interval() - 0.2125).abs() < 1e-6);

        // First 429 at t=60s -> interval 0.2125 * 1.35 = 0.286875, learned_floor = 0.2125 * 1.15 = 0.244375
        let d1 = pacer.record_rate_limit_at(60.0, None);
        assert!((d1 - 10.0).abs() < 1e-6);
        assert!((pacer.current_interval() - 0.286875).abs() < 1e-6);
        assert!((pacer.learned_floor() - 0.244375).abs() < 1e-6);

        // Second 429 during the SAME cooldown wave (t=62s) with Retry-After: 40s
        // must NOT multiply interval again, but extends cooldown to t=102s!
        let d2 = pacer.record_rate_limit_at(62.0, Some(40.0));
        assert!((d2 - 40.0).abs() < 1e-6);
        assert!((pacer.current_interval() - 0.286875).abs() < 1e-6);

        // Successes during cooldown are ignored.
        for _ in 0..60 {
            pacer.record_success_at(80.0);
        }
        assert!((pacer.current_interval() - 0.286875).abs() < 1e-6);

        // After 45s+ clean (t=115s) and 50 successes -> relaxes cleanly to learned_floor (0.244375)!
        for _ in 0..50 {
            pacer.record_success_at(115.0);
        }
        assert!((pacer.current_interval() - 0.244375).abs() < 1e-6);
    }

    #[test]
    fn rolling_window_pacer_allows_short_burst_then_smoothly_caps_per_minute() {
        let pacer = RequestPacer::with_window(0.25, 0.25, 15.0, 4.0, 60.0, 144.0, 156.0);
        let mut t = 0.0;
        let mut admitted_in_first_12s = 0usize;
        let mut admitted_in_first_60s = 0usize;
        let mut admitted_in_second_60s = 0usize;

        // Simulate 120 seconds of continuous demand.
        while t < 120.0 {
            match pacer.try_admit_at(t) {
                Ok(()) => {
                    if t < 12.0 {
                        admitted_in_first_12s += 1;
                    }
                    if t < 60.0 {
                        admitted_in_first_60s += 1;
                    } else {
                        admitted_in_second_60s += 1;
                    }
                    t += 0.001;
                }
                Err(delay) => {
                    t += delay + 0.0001;
                }
            }
        }

        // First ~12s bursts at ~4 req/s (fast small refreshes!).
        assert!(
            admitted_in_first_12s >= 45,
            "expected fast burst in first 12s, got {admitted_in_first_12s}"
        );
        // Never exceeds 144 req/min in either minute (avoids KovaaKs' ~160/min 429 wall!).
        assert!(
            (138..=144).contains(&admitted_in_first_60s),
            "minute 1 count out of range: {admitted_in_first_60s}"
        );
        assert!(
            (138..=144).contains(&admitted_in_second_60s),
            "minute 2 count out of range: {admitted_in_second_60s}"
        );
    }

    #[test]
    fn rolling_window_adapts_down_on_429_and_supports_seeding() {
        let pacer = RequestPacer::with_window(0.25, 0.25, 15.0, 4.0, 60.0, 144.0, 156.0);
        pacer.seed_window_cap(132.0);
        assert_eq!(pacer.current_window_cap(), Some(132.0));

        // Admit requests cleanly over 55s then hit a 429 -> learned cap drops gently (~110-120).
        let mut t = 0.0;
        while t < 55.0 {
            match pacer.try_admit_at(t) {
                Ok(()) => t += 0.001,
                Err(d) => t += d + 0.0001,
            }
        }
        let delay = pacer.record_rate_limit_at(55.0, None);
        assert!((delay - 15.0).abs() < 1e-6);
        let cap = pacer.current_window_cap().unwrap();
        assert!((105.0..120.0).contains(&cap), "unexpected adapted cap: {cap}");

        // Early carryover 429 after restart (few admitted) must not collapse cap to 30.
        let pacer2 = RequestPacer::with_window(0.25, 0.25, 15.0, 4.0, 60.0, 144.0, 156.0);
        for i in 0..25 {
            let _ = pacer2.try_admit_at(i as f64 * 0.26);
        }
        pacer2.record_rate_limit_at(7.0, None);
        let cap2 = pacer2.current_window_cap().unwrap();
        assert!((cap2 - 129.6).abs() < 1e-6, "unexpected carryover cap: {cap2}");
    }

    #[test]
    fn quota_hint_pauses_without_escalating_interval() {
        let pacer = RequestPacer::new(0.25, 10.0, 4.0);
        pacer.record_quota_hint_at(10.0, Some(0), Some(7.5));
        assert!((pacer.cooldown_until() - 17.5).abs() < 1e-6);
        assert!((pacer.current_interval() - 0.25).abs() < 1e-6);
    }

    #[test]
    fn rate_limit_reset_parses_relative_and_epoch_values() {
        assert_eq!(
            parse_rate_limit_reset(Some("12.5"), Some(1_700_000_000.0)),
            Some(12.5)
        );
        assert_eq!(
            parse_rate_limit_reset(Some("1700000042"), Some(1_700_000_000.0)),
            Some(42.0)
        );
        assert_eq!(
            parse_rate_limit_reset(Some("1700000015000"), Some(1_700_000_000.0)),
            Some(15.0)
        );
        assert_eq!(parse_rate_limit_reset(Some("-5"), None), None);
    }
}
