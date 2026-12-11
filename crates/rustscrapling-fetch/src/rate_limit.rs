//! `Retry-After` parsing and per-host AIMD rate/concurrency control (#134).
//!
//! Honors RFC 7231 `Retry-After` headers (both delta-seconds and HTTP-date
//! formats) on HTTP 429/503 responses within the caller's deadline budget, and
//! coordinates per-host Additive Increase / Multiplicative Decrease (AIMD)
//! concurrency and pacing intervals.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;

/// Configuration for the per-host AIMD concurrency and interval controller.
#[derive(Debug, Clone)]
pub struct AimdConfig {
    /// Initial and maximum concurrent in-flight HTTP requests per host.
    pub max_concurrency: usize,
    /// Floor on per-host concurrency under rate-limit backpressure.
    pub min_concurrency: usize,
    /// Baseline minimum interval between requests to a healthy host.
    pub base_interval: Duration,
    /// Interval applied on the first 429/503 or latency spike when `base_interval` is zero.
    pub initial_backoff_interval: Duration,
    /// Upper bound on the AIMD pacing interval (unless a host's `robots.txt`
    /// `Crawl-delay` floor is higher).
    pub max_interval: Duration,
    /// Multiplicative increase factor applied to the interval on 429/503 or latency spikes.
    pub interval_backoff_factor: f64,
    /// Consecutive non-throttled successes required before one additive
    /// recovery step.
    pub recovery_success_threshold: u32,
    /// Additive reduction applied to the pacing interval on each recovery step.
    pub interval_recovery_step: Duration,
    /// Response latency multiplier relative to the host's EWMA baseline above
    /// which a latency spike triggers AIMD backoff (`<= 1.0` disables detection).
    pub latency_spike_factor: f64,
    /// Minimum absolute response latency required before a latency spike can
    /// trigger, avoiding false positives on tiny sub-millisecond jitter.
    pub latency_spike_min_latency: Duration,
    /// Minimum healthy response samples required to establish a host's latency
    /// baseline before spike detection activates.
    pub latency_warmup_samples: u32,
    /// EWMA smoothing factor in `(0.0, 1.0]` used to update the per-host
    /// latency baseline on healthy responses.
    pub latency_ewma_alpha: f64,
}

impl Default for AimdConfig {
    fn default() -> Self {
        Self {
            max_concurrency: 4,
            min_concurrency: 1,
            base_interval: Duration::ZERO,
            initial_backoff_interval: Duration::from_millis(250),
            max_interval: Duration::from_secs(30),
            interval_backoff_factor: 2.0,
            recovery_success_threshold: 3,
            interval_recovery_step: Duration::from_millis(100),
            latency_spike_factor: 3.0,
            latency_spike_min_latency: Duration::from_millis(500),
            latency_warmup_samples: 3,
            latency_ewma_alpha: 0.25,
        }
    }
}

/// Observable per-host AIMD state snapshot.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct HostAimdSnapshot {
    pub concurrency_limit: usize,
    pub in_flight: usize,
    pub interval: Duration,
    pub consecutive_successes: u32,
    pub crawl_delay_floor: Duration,
    pub baseline_latency: Option<Duration>,
    pub latency_samples: u32,
    pub latency_spikes: u32,
}

/// Returned when waiting for a host's pacing/Retry-After window would exceed
/// the caller's remaining deadline budget.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct BudgetExceeded {
    pub required_wait: Duration,
}

struct HostState {
    concurrency_limit: usize,
    in_flight: usize,
    interval: Duration,
    crawl_delay_floor: Duration,
    next_allowed_at: Option<Instant>,
    consecutive_successes: u32,
    baseline_latency_ms: Option<f64>,
    latency_samples: u32,
    latency_spikes: u32,
    notify: Arc<Notify>,
}

impl HostState {
    fn new(config: &AimdConfig) -> Self {
        let max_c = config.max_concurrency.max(1);
        let min_c = config.min_concurrency.max(1).min(max_c);
        Self {
            concurrency_limit: max_c.max(min_c),
            in_flight: 0,
            interval: config.base_interval.min(config.max_interval),
            crawl_delay_floor: Duration::ZERO,
            next_allowed_at: None,
            consecutive_successes: 0,
            baseline_latency_ms: None,
            latency_samples: 0,
            latency_spikes: 0,
            notify: Arc::new(Notify::new()),
        }
    }

    fn effective_min_interval(&self, config: &AimdConfig) -> Duration {
        config.base_interval.max(self.crawl_delay_floor)
    }

    fn effective_max_interval(&self, config: &AimdConfig) -> Duration {
        config.max_interval.max(self.effective_min_interval(config))
    }

    fn apply_multiplicative_backoff(&mut self, config: &AimdConfig) {
        self.consecutive_successes = 0;

        let min_c = config.min_concurrency.max(1);
        self.concurrency_limit = (self.concurrency_limit / 2).max(min_c);

        let factor =
            if config.interval_backoff_factor.is_finite() && config.interval_backoff_factor > 1.0 {
                config.interval_backoff_factor
            } else {
                2.0
            };
        let next_interval = if self.interval.is_zero() {
            config.initial_backoff_interval
        } else {
            let scaled = (self.interval.as_millis() as f64) * factor;
            let ms = scaled.ceil().min(u64::MAX as f64) as u64;
            Duration::from_millis(ms.max(1))
        };
        let floor = self.effective_min_interval(config);
        let ceiling = self.effective_max_interval(config);
        self.interval = next_interval.max(floor).min(ceiling);
    }

    fn apply_additive_recovery(&mut self, config: &AimdConfig) -> Option<Arc<Notify>> {
        self.consecutive_successes = self.consecutive_successes.saturating_add(1);
        let threshold = config.recovery_success_threshold.max(1);
        if self.consecutive_successes >= threshold {
            self.consecutive_successes = 0;
            let max_c = config.max_concurrency.max(1);
            let grew = self.concurrency_limit < max_c;
            self.concurrency_limit = (self.concurrency_limit + 1).min(max_c);
            let floor = self.effective_min_interval(config);
            self.interval = self
                .interval
                .saturating_sub(config.interval_recovery_step)
                .max(floor);
            grew.then(|| Arc::clone(&self.notify))
        } else {
            None
        }
    }

    fn snapshot(&self) -> HostAimdSnapshot {
        HostAimdSnapshot {
            concurrency_limit: self.concurrency_limit,
            in_flight: self.in_flight,
            interval: self.interval,
            consecutive_successes: self.consecutive_successes,
            crawl_delay_floor: self.crawl_delay_floor,
            baseline_latency: self
                .baseline_latency_ms
                .map(|ms| Duration::from_secs_f64((ms / 1000.0).max(0.0))),
            latency_samples: self.latency_samples,
            latency_spikes: self.latency_spikes,
        }
    }
}

/// Per-host AIMD concurrency and pacing controller shared by a [`crate::Fetcher`].
#[derive(Clone)]
pub struct HostRateController {
    config: AimdConfig,
    hosts: Arc<Mutex<HashMap<String, HostState>>>,
}

/// RAII guard holding one in-flight concurrency slot for a host.
pub struct HostPermit {
    hosts: Arc<Mutex<HashMap<String, HostState>>>,
    host: String,
}

impl Drop for HostPermit {
    fn drop(&mut self) {
        let notify = {
            let mut map = self
                .hosts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = map.get_mut(&self.host) {
                entry.in_flight = entry.in_flight.saturating_sub(1);
                Some(Arc::clone(&entry.notify))
            } else {
                None
            }
        };
        if let Some(notify) = notify {
            notify.notify_one();
        }
    }
}

impl HostRateController {
    pub fn new(config: AimdConfig) -> Self {
        Self {
            config,
            hosts: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Inspect current AIMD state for `host` (normalizing to ASCII lowercase).
    pub fn snapshot(&self, host: &str) -> HostAimdSnapshot {
        let key = host.to_ascii_lowercase();
        let map = self
            .hosts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.get(&key)
            .map(HostState::snapshot)
            .unwrap_or_else(|| HostState::new(&self.config).snapshot())
    }

    /// Set a per-host `robots.txt` `Crawl-delay` lower bound.
    ///
    /// AIMD additive recovery will never reduce the host's pacing interval
    /// below `crawl_delay`, and the current interval is raised immediately if
    /// it was lower than the floor.
    pub fn set_crawl_delay(&self, host: &str, crawl_delay: Duration) {
        let key = host.to_ascii_lowercase();
        let mut map = self
            .hosts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = map
            .entry(key)
            .or_insert_with(|| HostState::new(&self.config));
        entry.crawl_delay_floor = crawl_delay;
        let floor = entry.effective_min_interval(&self.config);
        if entry.interval < floor {
            entry.interval = floor;
        }
    }

    /// Parse `robots.txt` for `user_agent` and apply any `Crawl-delay`
    /// directive as the host's pacing floor. Returns the applied floor, if any.
    pub fn apply_robots_txt(
        &self,
        host: &str,
        robots_txt: &str,
        user_agent: &str,
    ) -> Option<Duration> {
        let delay = parse_robots_crawl_delay(robots_txt, user_agent)?;
        self.set_crawl_delay(host, delay);
        Some(delay)
    }

    /// Apply multiplicative decrease to concurrency and multiplicative increase
    /// to pacing interval on HTTP 429/503, updating the host's earliest next
    /// request time. Returns the recommended wait duration.
    pub fn record_rate_limited(&self, host: &str, retry_after: Option<Duration>) -> Duration {
        self.record_rate_limited_at(host, retry_after, Instant::now())
    }

    pub fn record_rate_limited_at(
        &self,
        host: &str,
        retry_after: Option<Duration>,
        now: Instant,
    ) -> Duration {
        let key = host.to_ascii_lowercase();
        let mut map = self
            .hosts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = map
            .entry(key)
            .or_insert_with(|| HostState::new(&self.config));

        entry.apply_multiplicative_backoff(&self.config);

        let wait = retry_after
            .unwrap_or(entry.interval)
            .max(entry.crawl_delay_floor);
        if !wait.is_zero() {
            if let Some(target) = now.checked_add(wait) {
                entry.next_allowed_at = Some(
                    entry
                        .next_allowed_at
                        .map_or(target, |prev| prev.max(target)),
                );
            }
        }
        wait
    }

    /// Record a non-throttled response. Once `recovery_success_threshold`
    /// consecutive successes accumulate, additively increase concurrency by 1
    /// (up to `max_concurrency`) and reduce interval by `interval_recovery_step`
    /// (down to `base_interval.max(crawl_delay_floor)`).
    pub fn record_success(&self, host: &str) {
        let key = host.to_ascii_lowercase();
        let notify = {
            let mut map = self
                .hosts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(entry) = map.get_mut(&key) else {
                return;
            };
            entry.apply_additive_recovery(&self.config)
        };
        if let Some(notify) = notify {
            notify.notify_one();
        }
    }

    /// Record a non-throttled response along with its observed latency.
    ///
    /// Maintains an EWMA baseline latency per host. Once `latency_warmup_samples`
    /// healthy responses have been observed, any response whose latency is at
    /// least `latency_spike_min_latency` and exceeds
    /// `baseline * latency_spike_factor` triggers AIMD multiplicative backoff
    /// and returns `true`. Otherwise updates the baseline, advances additive
    /// recovery, and returns `false`.
    pub fn record_success_with_latency(&self, host: &str, latency: Duration) -> bool {
        self.record_success_with_latency_at(host, latency, Instant::now())
    }

    pub fn record_success_with_latency_at(
        &self,
        host: &str,
        latency: Duration,
        now: Instant,
    ) -> bool {
        let key = host.to_ascii_lowercase();
        let (spiked, notify) = {
            let mut map = self
                .hosts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entry = map
                .entry(key)
                .or_insert_with(|| HostState::new(&self.config));

            let latency_ms = latency.as_secs_f64() * 1000.0;
            let spike_enabled = self.config.latency_spike_factor.is_finite()
                && self.config.latency_spike_factor > 1.0;
            let is_spike = spike_enabled
                && entry.latency_samples >= self.config.latency_warmup_samples
                && latency >= self.config.latency_spike_min_latency
                && entry.baseline_latency_ms.is_some_and(|baseline| {
                    baseline > 0.0 && latency_ms >= baseline * self.config.latency_spike_factor
                });

            if is_spike {
                entry.latency_spikes = entry.latency_spikes.saturating_add(1);
                entry.apply_multiplicative_backoff(&self.config);
                if !entry.interval.is_zero() {
                    if let Some(target) = now.checked_add(entry.interval) {
                        entry.next_allowed_at = Some(
                            entry
                                .next_allowed_at
                                .map_or(target, |prev| prev.max(target)),
                        );
                    }
                }
                (true, None)
            } else {
                let alpha = if self.config.latency_ewma_alpha.is_finite()
                    && self.config.latency_ewma_alpha > 0.0
                    && self.config.latency_ewma_alpha <= 1.0
                {
                    self.config.latency_ewma_alpha
                } else {
                    0.25
                };
                entry.baseline_latency_ms = Some(match entry.baseline_latency_ms {
                    Some(prev) => prev * (1.0 - alpha) + latency_ms * alpha,
                    None => latency_ms,
                });
                entry.latency_samples = entry.latency_samples.saturating_add(1);
                let notify = entry.apply_additive_recovery(&self.config);
                (false, notify)
            }
        };
        if let Some(notify) = notify {
            notify.notify_one();
        }
        spiked
    }

    /// Acquire a per-host concurrency slot and wait out any active pacing or
    /// `Retry-After` window if it fits within `deadline`.
    ///
    /// Returns `(permit, wait_count, wait_ms)` on success, or `BudgetExceeded`
    /// immediately (without sleeping past `deadline`) if the required wait
    /// exceeds the remaining budget.
    pub async fn acquire(
        &self,
        host: &str,
        deadline: Instant,
    ) -> Result<(HostPermit, u32, u64), BudgetExceeded> {
        let key = host.to_ascii_lowercase();
        let mut wait_count: u32 = 0;
        let mut wait_ms: u64 = 0;

        loop {
            enum Action {
                Acquired,
                Sleep(Duration),
                WaitSlot(Arc<Notify>),
                Exceeded(Duration),
            }

            let action = {
                let mut map = self
                    .hosts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let entry = map
                    .entry(key.clone())
                    .or_insert_with(|| HostState::new(&self.config));
                let now = Instant::now();
                if let Some(allowed_at) = entry.next_allowed_at {
                    if allowed_at > now {
                        let wait = allowed_at.saturating_duration_since(now);
                        let remaining = deadline.saturating_duration_since(now);
                        if wait > remaining {
                            Action::Exceeded(wait)
                        } else {
                            Action::Sleep(wait)
                        }
                    } else if entry.in_flight < entry.concurrency_limit {
                        entry.in_flight += 1;
                        entry.next_allowed_at = (!entry.interval.is_zero())
                            .then(|| now.checked_add(entry.interval))
                            .flatten();
                        Action::Acquired
                    } else if now >= deadline {
                        Action::Exceeded(entry.interval.max(Duration::from_secs(1)))
                    } else {
                        Action::WaitSlot(Arc::clone(&entry.notify))
                    }
                } else if entry.in_flight < entry.concurrency_limit {
                    entry.in_flight += 1;
                    entry.next_allowed_at = (!entry.interval.is_zero())
                        .then(|| now.checked_add(entry.interval))
                        .flatten();
                    Action::Acquired
                } else if now >= deadline {
                    Action::Exceeded(entry.interval.max(Duration::from_secs(1)))
                } else {
                    Action::WaitSlot(Arc::clone(&entry.notify))
                }
            };

            match action {
                Action::Acquired => {
                    return Ok((
                        HostPermit {
                            hosts: Arc::clone(&self.hosts),
                            host: key,
                        },
                        wait_count,
                        wait_ms,
                    ));
                }
                Action::Exceeded(required_wait) => {
                    return Err(BudgetExceeded { required_wait });
                }
                Action::Sleep(wait) => {
                    let started = Instant::now();
                    tokio::time::sleep(wait).await;
                    let elapsed = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                    wait_count = wait_count.saturating_add(1);
                    wait_ms = wait_ms.saturating_add(elapsed);
                }
                Action::WaitSlot(notify) => {
                    let started = Instant::now();
                    let tokio_deadline = tokio::time::Instant::from_std(deadline);
                    if tokio::time::timeout_at(tokio_deadline, notify.notified())
                        .await
                        .is_err()
                    {
                        return Err(BudgetExceeded {
                            required_wait: Duration::from_secs(1),
                        });
                    }
                    let elapsed = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                    if elapsed > 0 {
                        wait_count = wait_count.saturating_add(1);
                        wait_ms = wait_ms.saturating_add(elapsed);
                    }
                }
            }
        }
    }
}

/// Convert a wait duration to whole seconds for `FetchError::retry_after_s`,
/// rounding any positive fractional second upward so callers never retry early.
pub fn duration_to_retry_after_secs(wait: Duration) -> u64 {
    if wait.subsec_nanos() > 0 {
        wait.as_secs().saturating_add(1)
    } else {
        wait.as_secs()
    }
}

/// Parse the `Retry-After` header from a response header list.
///
/// Supports both RFC 7231 delta-seconds and HTTP-date (`IMF-fixdate`, RFC 850,
/// and `asctime`) formats.
pub fn parse_retry_after(headers: &[(String, String)]) -> Option<Duration> {
    let value = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))?
        .1
        .trim();
    parse_retry_after_value(value, SystemTime::now())
}

/// Parse a raw `Retry-After` header value relative to `now`.
pub fn parse_retry_after_value(value: &str, now: SystemTime) -> Option<Duration> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        let secs = trimmed.parse::<u64>().ok()?;
        return Some(Duration::from_secs(secs));
    }
    let target = parse_http_date(trimmed)?;
    match target.duration_since(now) {
        Ok(delta) => Some(delta),
        Err(_) => Some(Duration::ZERO),
    }
}

/// Parse an RFC 7231 HTTP-date (`IMF-fixdate`, RFC 850, or `asctime`) into a
/// UTC `SystemTime`.
pub fn parse_http_date(input: &str) -> Option<SystemTime> {
    let s = input.trim();
    let (year, month, day, hour, min, sec) = parse_imf_fixdate(s)
        .or_else(|| parse_rfc850(s))
        .or_else(|| parse_asctime(s))?;

    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    if day > days_in_month(year, month) {
        return None;
    }
    if hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    let sec = sec.min(59);
    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    let secs = (days as u64)
        .checked_mul(86_400)?
        .checked_add((hour as u64) * 3600 + (min as u64) * 60 + (sec as u64))?;
    UNIX_EPOCH.checked_add(Duration::from_secs(secs))
}

/// `Sun, 06 Nov 1994 08:49:37 GMT`
fn parse_imf_fixdate(s: &str) -> Option<(i32, u8, u8, u8, u8, u8)> {
    let (_, rest) = s.split_once(',')?;
    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() != 5 || !parts[4].eq_ignore_ascii_case("GMT") {
        return None;
    }
    let day = parts[0].parse::<u8>().ok()?;
    let month = parse_month(parts[1])?;
    if parts[2].len() != 4 {
        return None;
    }
    let year = parts[2].parse::<i32>().ok()?;
    let (h, m, sec) = parse_hms(parts[3])?;
    Some((year, month, day, h, m, sec))
}

/// `Sunday, 06-Nov-94 08:49:37 GMT`
fn parse_rfc850(s: &str) -> Option<(i32, u8, u8, u8, u8, u8)> {
    let (_, rest) = s.split_once(',')?;
    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() != 3 || !parts[2].eq_ignore_ascii_case("GMT") {
        return None;
    }
    let date_parts: Vec<&str> = parts[0].split('-').collect();
    if date_parts.len() != 3 {
        return None;
    }
    let day = date_parts[0].parse::<u8>().ok()?;
    let month = parse_month(date_parts[1])?;
    let raw_year = date_parts[2].parse::<i32>().ok()?;
    let year = if date_parts[2].len() == 2 {
        if raw_year >= 70 {
            1900 + raw_year
        } else {
            2000 + raw_year
        }
    } else if date_parts[2].len() == 4 {
        raw_year
    } else {
        return None;
    };
    let (h, m, sec) = parse_hms(parts[1])?;
    Some((year, month, day, h, m, sec))
}

/// `Sun Nov  6 08:49:37 1994`
fn parse_asctime(s: &str) -> Option<(i32, u8, u8, u8, u8, u8)> {
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() != 5 {
        return None;
    }
    let month = parse_month(parts[1])?;
    let day = parts[2].parse::<u8>().ok()?;
    let (h, m, sec) = parse_hms(parts[3])?;
    if parts[4].len() != 4 {
        return None;
    }
    let year = parts[4].parse::<i32>().ok()?;
    Some((year, month, day, h, m, sec))
}

fn parse_hms(s: &str) -> Option<(u8, u8, u8)> {
    let mut parts = s.split(':');
    let h = parts.next()?.parse::<u8>().ok()?;
    let m = parts.next()?.parse::<u8>().ok()?;
    let sec = parts.next()?.parse::<u8>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((h, m, sec))
}

fn parse_month(s: &str) -> Option<u8> {
    if s.eq_ignore_ascii_case("Jan") {
        Some(1)
    } else if s.eq_ignore_ascii_case("Feb") {
        Some(2)
    } else if s.eq_ignore_ascii_case("Mar") {
        Some(3)
    } else if s.eq_ignore_ascii_case("Apr") {
        Some(4)
    } else if s.eq_ignore_ascii_case("May") {
        Some(5)
    } else if s.eq_ignore_ascii_case("Jun") {
        Some(6)
    } else if s.eq_ignore_ascii_case("Jul") {
        Some(7)
    } else if s.eq_ignore_ascii_case("Aug") {
        Some(8)
    } else if s.eq_ignore_ascii_case("Sep") {
        Some(9)
    } else if s.eq_ignore_ascii_case("Oct") {
        Some(10)
    } else if s.eq_ignore_ascii_case("Nov") {
        Some(11)
    } else if s.eq_ignore_ascii_case("Dec") {
        Some(12)
    } else {
        None
    }
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Howard Hinnant's civil-to-days algorithm: days since 1970-01-01.
fn days_from_civil(year: i32, month: u8, day: u8) -> i64 {
    let y = i64::from(year) - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

/// Parse the effective `Crawl-delay` directive for `user_agent` from a
/// `robots.txt` document.
///
/// Follows standard group precedence: if one or more groups match `user_agent`
/// (case-insensitive), the maximum `Crawl-delay` across those groups is
/// returned; otherwise the maximum `Crawl-delay` across wildcard `*` groups is
/// returned.
pub fn parse_robots_crawl_delay(robots_txt: &str, user_agent: &str) -> Option<Duration> {
    #[derive(Default)]
    struct Group {
        agents: Vec<String>,
        crawl_delay: Option<Duration>,
    }

    let mut groups: Vec<Group> = Vec::new();
    let mut current = Group::default();
    let mut agents: Vec<String> = Vec::new();
    let mut group_has_directives = false;

    for raw in robots_txt.lines() {
        let line = raw.split('#').next().unwrap_or_default().trim();
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let key = name.trim().to_ascii_lowercase();
        let value = value.trim();
        if key == "user-agent" {
            if group_has_directives {
                current.agents = std::mem::take(&mut agents);
                groups.push(std::mem::take(&mut current));
                group_has_directives = false;
            }
            if !value.is_empty() {
                agents.push(value.to_ascii_lowercase());
            }
        } else if !agents.is_empty() {
            if key == "crawl-delay" {
                if let Ok(secs) = value.parse::<f64>() {
                    if secs.is_finite() && secs >= 0.0 {
                        let delay = Duration::from_secs_f64(secs);
                        current.crawl_delay =
                            Some(current.crawl_delay.map_or(delay, |prev| prev.max(delay)));
                    }
                }
            }
            group_has_directives = true;
        }
    }
    if !agents.is_empty() {
        current.agents = agents;
        groups.push(current);
    }

    let target_ua = user_agent.trim().to_ascii_lowercase();
    let has_specific = !target_ua.is_empty()
        && groups
            .iter()
            .any(|g| g.agents.iter().any(|a| a == &target_ua));

    let mut selected: Option<Duration> = None;
    for group in groups {
        let matches = group.agents.iter().any(|a| {
            if has_specific {
                a == &target_ua
            } else {
                a == "*"
            }
        });
        if matches {
            if let Some(delay) = group.crawl_delay {
                selected = Some(selected.map_or(delay, |prev| prev.max(delay)));
            }
        }
    }
    selected
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_delta_seconds_and_http_date_formats() {
        let now = UNIX_EPOCH + Duration::from_secs(784_111_770); // 1994-11-06 08:49:30 GMT
        assert_eq!(
            parse_retry_after_value("12", now),
            Some(Duration::from_secs(12))
        );
        assert_eq!(
            parse_retry_after_value("0", now),
            Some(Duration::from_secs(0))
        );
        assert_eq!(parse_retry_after_value("-5", now), None);
        assert_eq!(parse_retry_after_value("not-a-date", now), None);

        // IMF-fixdate: 7 seconds ahead
        assert_eq!(
            parse_retry_after_value("Sun, 06 Nov 1994 08:49:37 GMT", now),
            Some(Duration::from_secs(7))
        );
        // RFC 850: 7 seconds ahead
        assert_eq!(
            parse_retry_after_value("Sunday, 06-Nov-94 08:49:37 GMT", now),
            Some(Duration::from_secs(7))
        );
        // asctime: 7 seconds ahead
        assert_eq!(
            parse_retry_after_value("Sun Nov  6 08:49:37 1994", now),
            Some(Duration::from_secs(7))
        );
        // Past date -> Duration::ZERO
        let later = UNIX_EPOCH + Duration::from_secs(784_111_800);
        assert_eq!(
            parse_retry_after_value("Sun, 06 Nov 1994 08:49:37 GMT", later),
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn aimd_backs_off_multiplicatively_and_recovers_additively() {
        let ctrl = HostRateController::new(AimdConfig {
            max_concurrency: 4,
            min_concurrency: 1,
            base_interval: Duration::ZERO,
            initial_backoff_interval: Duration::from_millis(200),
            max_interval: Duration::from_secs(5),
            interval_backoff_factor: 2.0,
            recovery_success_threshold: 2,
            interval_recovery_step: Duration::from_millis(100),
            ..AimdConfig::default()
        });

        let initial = ctrl.snapshot("api.example.test");
        assert_eq!(initial.concurrency_limit, 4);
        assert_eq!(initial.interval, Duration::ZERO);

        // First 429: concurrency 4 -> 2, interval 0 -> 200ms
        let w1 = ctrl.record_rate_limited("api.example.test", None);
        assert_eq!(w1, Duration::from_millis(200));
        let s1 = ctrl.snapshot("api.example.test");
        assert_eq!(s1.concurrency_limit, 2);
        assert_eq!(s1.interval, Duration::from_millis(200));

        // Second 429: concurrency 2 -> 1, interval 200ms -> 400ms
        let w2 = ctrl.record_rate_limited("api.example.test", None);
        assert_eq!(w2, Duration::from_millis(400));
        let s2 = ctrl.snapshot("api.example.test");
        assert_eq!(s2.concurrency_limit, 1);
        assert_eq!(s2.interval, Duration::from_millis(400));

        // Single success is not enough yet (threshold = 2)
        ctrl.record_success("api.example.test");
        let s3 = ctrl.snapshot("api.example.test");
        assert_eq!(s3.concurrency_limit, 1);
        assert_eq!(s3.interval, Duration::from_millis(400));
        assert_eq!(s3.consecutive_successes, 1);

        // Second consecutive success triggers one additive recovery step
        ctrl.record_success("api.example.test");
        let s4 = ctrl.snapshot("api.example.test");
        assert_eq!(s4.concurrency_limit, 2);
        assert_eq!(s4.interval, Duration::from_millis(300));
        assert_eq!(s4.consecutive_successes, 0);

        // Unrelated host stays unaffected
        let other = ctrl.snapshot("other.example.test");
        assert_eq!(other.concurrency_limit, 4);
        assert_eq!(other.interval, Duration::ZERO);
    }

    #[test]
    fn latency_spike_triggers_aimd_backoff_and_healthy_responses_recover() {
        let ctrl = HostRateController::new(AimdConfig {
            max_concurrency: 4,
            min_concurrency: 1,
            base_interval: Duration::ZERO,
            initial_backoff_interval: Duration::from_millis(200),
            max_interval: Duration::from_secs(5),
            interval_backoff_factor: 2.0,
            recovery_success_threshold: 2,
            interval_recovery_step: Duration::from_millis(100),
            latency_spike_factor: 3.0,
            latency_spike_min_latency: Duration::from_millis(100),
            latency_warmup_samples: 3,
            latency_ewma_alpha: 0.25,
        });

        let host = "latency.example.test";
        let t0 = Instant::now();

        // Warm up baseline at ~50ms (3 samples)
        for _ in 0..3 {
            assert!(!ctrl.record_success_with_latency_at(host, Duration::from_millis(50), t0));
        }
        let warm = ctrl.snapshot(host);
        assert_eq!(warm.concurrency_limit, 4);
        assert_eq!(warm.interval, Duration::ZERO);
        assert_eq!(warm.latency_samples, 3);
        assert_eq!(warm.latency_spikes, 0);
        assert_eq!(warm.baseline_latency, Some(Duration::from_millis(50)));

        // Small jitter below min_latency floor (e.g. 90ms) does not spike
        assert!(!ctrl.record_success_with_latency_at(host, Duration::from_millis(90), t0));
        assert_eq!(ctrl.snapshot(host).latency_spikes, 0);

        // Sudden 500ms spike (> 3x baseline and >= 100ms floor) triggers backoff
        assert!(ctrl.record_success_with_latency_at(host, Duration::from_millis(500), t0));
        let spiked = ctrl.snapshot(host);
        assert_eq!(spiked.concurrency_limit, 2);
        assert_eq!(spiked.interval, Duration::from_millis(200));
        assert_eq!(spiked.latency_spikes, 1);
        assert_eq!(spiked.consecutive_successes, 0);

        // Two consecutive healthy 50ms responses recover one additive step
        assert!(!ctrl.record_success_with_latency_at(host, Duration::from_millis(50), t0));
        assert!(!ctrl.record_success_with_latency_at(host, Duration::from_millis(50), t0));
        let rec1 = ctrl.snapshot(host);
        assert_eq!(rec1.concurrency_limit, 3);
        assert_eq!(rec1.interval, Duration::from_millis(100));

        // Two more healthy responses recover back to original pace
        assert!(!ctrl.record_success_with_latency_at(host, Duration::from_millis(50), t0));
        assert!(!ctrl.record_success_with_latency_at(host, Duration::from_millis(50), t0));
        let rec2 = ctrl.snapshot(host);
        assert_eq!(rec2.concurrency_limit, 4);
        assert_eq!(rec2.interval, Duration::ZERO);

        // Unrelated host remains completely unaffected
        let other = ctrl.snapshot("healthy.example.test");
        assert_eq!(other.concurrency_limit, 4);
        assert_eq!(other.latency_spikes, 0);
    }

    #[test]
    fn robots_crawl_delay_is_parsed_and_enforced_as_aimd_lower_bound() {
        let robots = "\
User-agent: *
Crawl-delay: 2

User-agent: RustScrapling
Crawl-delay: 0.5 # polite fractional delay
";
        assert_eq!(
            parse_robots_crawl_delay(robots, "RustScrapling"),
            Some(Duration::from_millis(500))
        );
        assert_eq!(
            parse_robots_crawl_delay(robots, "OtherBot"),
            Some(Duration::from_secs(2))
        );

        let ctrl = HostRateController::new(AimdConfig {
            max_concurrency: 4,
            min_concurrency: 1,
            base_interval: Duration::from_millis(50),
            initial_backoff_interval: Duration::from_millis(200),
            max_interval: Duration::from_secs(10),
            interval_backoff_factor: 2.0,
            recovery_success_threshold: 1,
            interval_recovery_step: Duration::from_millis(300),
            ..AimdConfig::default()
        });

        let host = "polite.example.test";
        let applied = ctrl.apply_robots_txt(host, robots, "RustScrapling");
        assert_eq!(applied, Some(Duration::from_millis(500)));

        // Floor raises initial interval immediately to Crawl-delay (500ms)
        let s0 = ctrl.snapshot(host);
        assert_eq!(s0.crawl_delay_floor, Duration::from_millis(500));
        assert_eq!(s0.interval, Duration::from_millis(500));

        // 429 backs off multiplicatively from 500ms -> 1000ms
        let wait = ctrl.record_rate_limited(host, None);
        assert_eq!(wait, Duration::from_millis(1000));
        assert_eq!(ctrl.snapshot(host).interval, Duration::from_millis(1000));

        // Explicit Retry-After: 0 still respects Crawl-delay lower bound
        let wait_zero = ctrl.record_rate_limited(host, Some(Duration::ZERO));
        assert_eq!(wait_zero, Duration::from_millis(500));

        // Repeated additive recovery never drops interval below Crawl-delay floor (500ms)
        for _ in 0..10 {
            ctrl.record_success(host);
        }
        let recovered = ctrl.snapshot(host);
        assert_eq!(recovered.concurrency_limit, 4);
        assert_eq!(recovered.interval, Duration::from_millis(500));
    }
}
