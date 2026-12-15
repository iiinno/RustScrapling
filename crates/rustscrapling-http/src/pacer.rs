//! Low-contention sharded per-host AIMD concurrency and polite pacing controller.
//!
//! Pure protocol-politeness control:
//! - Smoothly backs off (`cwnd *= beta`, polite spacing, `Retry-After` cooldown)
//!   when a host responds with HTTP 429 or 503.
//! - Slowly recovers via additive increase on healthy 2xx/3xx responses.
//! - Isolates every host in its own cache-line-aligned, lock-free atomic state
//!   across 64 cache-line-padded shards so throttling on one origin never
//!   stalls healthy origins.

use crate::retry_after::RetryBackoffPolicy;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

const SHARD_COUNT: usize = 64;
const SHARD_MASK: usize = SHARD_COUNT - 1;
const MILLI_SCALE: u32 = 1_000;

/// Baseline minimum spacing for Crossref Polite Pool (3 req/s ≈ 334 ms).
pub const CROSSREF_POLITE_INTERVAL: Duration = Duration::from_millis(334);
/// Baseline minimum spacing for arXiv Atom API (1 req / 3 s).
pub const ARXIV_API_INTERVAL: Duration = Duration::from_secs(3);
/// Baseline minimum spacing for Wikipedia MediaWiki REST API (500 req/h = 7.2 s).
pub const WIKIPEDIA_API_INTERVAL: Duration = Duration::from_millis(7_200);
/// Baseline minimum spacing for OpenAlex free tier (10 req/s = 100 ms).
pub const OPENALEX_FREE_INTERVAL: Duration = Duration::from_millis(100);
/// Baseline minimum spacing for GitHub REST API unauthenticated/polite traffic (1 req/s).
pub const GITHUB_API_INTERVAL: Duration = Duration::from_secs(1);

/// Wikimedia User-Agent policy compliant descriptive client identifier.
pub const WIKIPEDIA_COMPLIANT_USER_AGENT: &str =
    "RustScrapling/1.0 (https://github.com/iiinno/RustScrapling; mailto:polite@rustscrapling.dev)";

/// Configuration for [`HostPacer`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HostPacerConfig {
    /// Initial per-host concurrency window (default: 4).
    pub initial_concurrency: u32,
    /// Minimum per-host concurrency floor during heavy throttling (default: 1).
    pub min_concurrency: u32,
    /// Maximum per-host concurrency ceiling during sustained healthy traffic (default: 16).
    pub max_concurrency: u32,
    /// Additive increase per healthy 2xx/3xx response in thousandths of a slot
    /// (default: 250 = +0.25 slots per success, i.e. +1 slot every 4 successes).
    pub additive_increase_milli: u32,
    /// Multiplicative decrease factor on 429/503 in thousandths (default: 500 = 0.5x).
    pub multiplicative_decrease_milli: u32,
    /// Baseline minimum interval between consecutive requests to the same host
    /// when healthy (default: `Duration::ZERO` for zero artificial delay).
    pub base_interval: Duration,
    /// Minimum polite spacing applied immediately after a 429/503 (default: 100ms).
    pub throttle_min_interval: Duration,
    /// Upper bound for adaptive per-host spacing (default: 5s).
    pub max_interval: Duration,
    /// Soft cap on tracked hosts across all shards (default: 4096).
    pub max_hosts: usize,
    /// Backoff policy used when a 429/503 omits `Retry-After` or to clamp
    /// server-supplied `Retry-After` values.
    pub backoff: RetryBackoffPolicy,
    /// Automatically apply built-in primary-source API politeness profiles
    /// (Crossref Polite 3 req/s, arXiv 1 req/3s, Wikipedia 500 req/h, OpenAlex,
    /// GitHub REST API) when initializing matching hosts (default: `true`).
    pub apply_builtin_api_profiles: bool,
}

impl Default for HostPacerConfig {
    fn default() -> Self {
        Self {
            initial_concurrency: 4,
            min_concurrency: 1,
            max_concurrency: 16,
            additive_increase_milli: 250,
            multiplicative_decrease_milli: 500,
            base_interval: Duration::ZERO,
            throttle_min_interval: Duration::from_millis(100),
            max_interval: Duration::from_secs(5),
            max_hosts: 4096,
            backoff: RetryBackoffPolicy::default(),
            apply_builtin_api_profiles: true,
        }
    }
}

impl HostPacerConfig {
    /// Crossref REST API Polite Pool pacing profile (3 req/s, bounded concurrency).
    pub fn crossref_polite() -> Self {
        Self {
            initial_concurrency: 2,
            min_concurrency: 1,
            max_concurrency: 3,
            base_interval: CROSSREF_POLITE_INTERVAL,
            throttle_min_interval: Duration::from_secs(1),
            max_interval: Duration::from_secs(15),
            ..Self::default()
        }
    }

    /// arXiv Atom API pacing profile (strict 1 request per 3 seconds, single connection).
    pub fn arxiv_api() -> Self {
        Self {
            initial_concurrency: 1,
            min_concurrency: 1,
            max_concurrency: 1,
            base_interval: ARXIV_API_INTERVAL,
            throttle_min_interval: Duration::from_secs(5),
            max_interval: Duration::from_secs(30),
            ..Self::default()
        }
    }

    /// Wikipedia MediaWiki REST API pacing profile (500 req/h sustained ≈ 7.2 s spacing).
    pub fn wikipedia_api() -> Self {
        Self {
            initial_concurrency: 1,
            min_concurrency: 1,
            max_concurrency: 2,
            base_interval: WIKIPEDIA_API_INTERVAL,
            throttle_min_interval: Duration::from_secs(10),
            max_interval: Duration::from_secs(60),
            ..Self::default()
        }
    }

    /// OpenAlex free-tier single-DOI lookup pacing profile (polite 10 req/s).
    pub fn openalex_free() -> Self {
        Self {
            initial_concurrency: 2,
            min_concurrency: 1,
            max_concurrency: 4,
            base_interval: OPENALEX_FREE_INTERVAL,
            throttle_min_interval: Duration::from_millis(500),
            max_interval: Duration::from_secs(10),
            ..Self::default()
        }
    }

    /// GitHub REST API pacing profile (1 req/s polite spacing).
    pub fn github_api() -> Self {
        Self {
            initial_concurrency: 2,
            min_concurrency: 1,
            max_concurrency: 4,
            base_interval: GITHUB_API_INTERVAL,
            throttle_min_interval: Duration::from_secs(2),
            max_interval: Duration::from_secs(30),
            ..Self::default()
        }
    }
}

/// Look up the built-in primary-source API politeness pacing profile for `host`
/// (zero heap allocations on typical hostnames <= 256 bytes).
pub fn builtin_api_pacing_profile(host: &str) -> Option<HostPacerConfig> {
    let mut stack_buf = [0u8; 256];
    let normalized_owned;
    let normalized: &str = match normalize_host_stack(host, &mut stack_buf) {
        Some(s) => s,
        None => {
            normalized_owned = crate::guard::normalize_host(host);
            &normalized_owned
        }
    };
    builtin_api_pacing_profile_normalized(normalized)
}

#[inline]
fn builtin_api_pacing_profile_normalized(normalized: &str) -> Option<HostPacerConfig> {
    match normalized {
        "api.crossref.org" => Some(HostPacerConfig::crossref_polite()),
        "export.arxiv.org" => Some(HostPacerConfig::arxiv_api()),
        "api.openalex.org" => Some(HostPacerConfig::openalex_free()),
        "api.github.com" => Some(HostPacerConfig::github_api()),
        h if h.ends_with(".wikipedia.org") && h.len() > ".wikipedia.org".len() => {
            Some(HostPacerConfig::wikipedia_api())
        }
        _ => None,
    }
}

/// Point-in-time snapshot of a single host's AIMD pacing state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HostPacerSnapshot {
    pub in_flight: u32,
    pub concurrency_limit: u32,
    pub cwnd_milli: u32,
    pub min_interval: Duration,
    pub cooldown_remaining: Duration,
    pub consecutive_throttles: u32,
    pub total_requests: u64,
    pub total_successes: u64,
    pub total_throttles: u64,
}

/// Outcome of a non-blocking [`HostPacer::try_acquire`] attempt.
#[derive(Debug)]
pub enum TryAcquireOutcome {
    /// Concurrency slot and pacing slot acquired.
    Acquired(HostPermit),
    /// Host is currently in cooldown or pacing window; wait this duration.
    Paced(Duration),
    /// Host has reached its current AIMD concurrency limit.
    AtConcurrencyLimit,
}

#[repr(align(64))]
struct HostState {
    in_flight: AtomicU32,
    cwnd_milli: AtomicU32,
    waiters: AtomicU32,
    min_interval_us: AtomicU64,
    next_allowed_ns: AtomicU64,
    cooldown_until_ns: AtomicU64,
    consecutive_throttles: AtomicU32,
    total_requests: AtomicU64,
    total_successes: AtomicU64,
    total_throttles: AtomicU64,
    epoch: Instant,
    config: HostPacerConfig,
    notify: Notify,
}

impl HostState {
    fn new(config: HostPacerConfig, epoch: Instant) -> Self {
        let min_c = config.min_concurrency.max(1);
        let max_c = config.max_concurrency.max(min_c);
        let init_c = config.initial_concurrency.clamp(min_c, max_c);
        Self {
            in_flight: AtomicU32::new(0),
            cwnd_milli: AtomicU32::new(init_c.saturating_mul(MILLI_SCALE)),
            waiters: AtomicU32::new(0),
            min_interval_us: AtomicU64::new(
                config.base_interval.as_micros().min(u64::MAX as u128) as u64
            ),
            next_allowed_ns: AtomicU64::new(0),
            cooldown_until_ns: AtomicU64::new(0),
            consecutive_throttles: AtomicU32::new(0),
            total_requests: AtomicU64::new(0),
            total_successes: AtomicU64::new(0),
            total_throttles: AtomicU64::new(0),
            epoch,
            config,
            notify: Notify::new(),
        }
    }

    #[inline]
    fn now_ns(&self) -> u64 {
        self.epoch.elapsed().as_nanos().min(u64::MAX as u128) as u64
    }

    #[inline]
    fn concurrency_limit(&self) -> u32 {
        (self.cwnd_milli.load(Ordering::Relaxed) / MILLI_SCALE).max(1)
    }

    #[inline]
    fn wake_one_if_waiting(&self) {
        if self.waiters.load(Ordering::Acquire) > 0 {
            self.notify.notify_one();
        }
    }

    #[inline]
    fn try_claim_slot(&self) -> Result<(), Option<Duration>> {
        // 1. Check active Retry-After / throttle cooldown without calling
        //    clock_gettime when no cooldown is active (healthy fast path).
        let cooldown = self.cooldown_until_ns.load(Ordering::Acquire);
        let mut cached_now_ns: Option<u64> = None;
        if cooldown > 0 {
            let now = self.now_ns();
            if cooldown > now {
                return Err(Some(Duration::from_nanos(cooldown - now)));
            }
            cached_now_ns = Some(now);
        }

        // 2. Claim a concurrency slot atomically if below current AIMD limit.
        let limit = self.concurrency_limit();
        let mut current = self.in_flight.load(Ordering::Acquire);
        loop {
            if current >= limit {
                return Err(None);
            }
            match self.in_flight.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }

        // 3. Reserve polite spacing interval (skipped completely when 0).
        let interval_us = self.min_interval_us.load(Ordering::Relaxed);
        if interval_us > 0 {
            let now_ns = cached_now_ns.unwrap_or_else(|| self.now_ns());
            let interval_ns = interval_us.saturating_mul(1_000);
            let mut next = self.next_allowed_ns.load(Ordering::Acquire);
            loop {
                if next > now_ns {
                    self.in_flight.fetch_sub(1, Ordering::AcqRel);
                    self.wake_one_if_waiting();
                    return Err(Some(Duration::from_nanos(next - now_ns)));
                }
                let target = now_ns.saturating_add(interval_ns);
                match self.next_allowed_ns.compare_exchange_weak(
                    next,
                    target,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(actual) => next = actual,
                }
            }
        }

        self.total_requests.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn apply_feedback(&self, status: u16, retry_after: Option<Duration>) {
        let min_cwnd = self
            .config
            .min_concurrency
            .max(1)
            .saturating_mul(MILLI_SCALE);
        let max_cwnd = self
            .config
            .max_concurrency
            .max(self.config.min_concurrency.max(1))
            .saturating_mul(MILLI_SCALE);
        let base_us = self.config.base_interval.as_micros().min(u64::MAX as u128) as u64;
        let max_us = self.config.max_interval.as_micros().min(u64::MAX as u128) as u64;

        if matches!(status, 429 | 503) {
            let streak = self
                .consecutive_throttles
                .fetch_add(1, Ordering::AcqRel)
                .saturating_add(1);
            self.total_throttles.fetch_add(1, Ordering::Relaxed);

            // Multiplicative decrease on concurrency window.
            let factor = self.config.multiplicative_decrease_milli.clamp(100, 950);
            let mut cwnd = self.cwnd_milli.load(Ordering::Relaxed);
            loop {
                let next = ((u64::from(cwnd) * u64::from(factor)) / u64::from(MILLI_SCALE))
                    .max(u64::from(min_cwnd)) as u32;
                match self.cwnd_milli.compare_exchange_weak(
                    cwnd,
                    next,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(actual) => cwnd = actual,
                }
            }

            // Ramp up polite spacing interval.
            let floor_us = self
                .config
                .throttle_min_interval
                .as_micros()
                .min(u64::MAX as u128) as u64;
            let mut interval = self.min_interval_us.load(Ordering::Relaxed);
            loop {
                let doubled = interval.saturating_mul(2).max(floor_us).min(max_us);
                match self.min_interval_us.compare_exchange_weak(
                    interval,
                    doubled,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(actual) => interval = actual,
                }
            }

            // Set cooldown deadline from Retry-After or jittered exponential backoff.
            let cooldown_dur = self.config.backoff.compute_delay(streak, retry_after);
            let now_ns = self.now_ns();
            let target_ns =
                now_ns.saturating_add(cooldown_dur.as_nanos().min(u64::MAX as u128) as u64);
            self.cooldown_until_ns
                .fetch_max(target_ns, Ordering::AcqRel);
        } else if (200..400).contains(&status) {
            self.consecutive_throttles.store(0, Ordering::Release);
            self.total_successes.fetch_add(1, Ordering::Relaxed);

            // Additive increase on concurrency window.
            let inc = self.config.additive_increase_milli;
            if inc > 0 {
                let mut cwnd = self.cwnd_milli.load(Ordering::Relaxed);
                loop {
                    let next = cwnd.saturating_add(inc).min(max_cwnd);
                    if next == cwnd {
                        break;
                    }
                    match self.cwnd_milli.compare_exchange_weak(
                        cwnd,
                        next,
                        Ordering::AcqRel,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => {
                            if next / MILLI_SCALE > cwnd / MILLI_SCALE {
                                self.wake_one_if_waiting();
                            }
                            break;
                        }
                        Err(actual) => cwnd = actual,
                    }
                }
            }

            // Smoothly decay polite spacing back toward baseline.
            let mut interval = self.min_interval_us.load(Ordering::Relaxed);
            while interval > base_us {
                let diff = interval - base_us;
                let next = if diff <= 1_000 {
                    base_us
                } else {
                    base_us + (diff * 3) / 4
                };
                match self.min_interval_us.compare_exchange_weak(
                    interval,
                    next,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(actual) => interval = actual,
                }
            }
        }
    }
}

/// RAII concurrency permit returned by [`HostPacer::acquire`] or
/// [`HostPacer::try_acquire`]. Dropping the permit releases the host slot and
/// wakes a waiting task if any is queued.
pub struct HostPermit {
    state: Arc<HostState>,
    recorded: bool,
}

impl std::fmt::Debug for HostPermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostPermit")
            .field("in_flight", &self.state.in_flight.load(Ordering::Relaxed))
            .field("recorded", &self.recorded)
            .finish()
    }
}

impl HostPermit {
    /// Record the HTTP response status and optional parsed `Retry-After`
    /// duration directly against this permit's host state (zero hash lookup).
    #[inline]
    pub fn record_response(&mut self, status: u16, retry_after: Option<Duration>) {
        if !self.recorded {
            self.recorded = true;
            self.state.apply_feedback(status, retry_after);
        }
    }
}

impl Drop for HostPermit {
    #[inline]
    fn drop(&mut self) {
        self.state.in_flight.fetch_sub(1, Ordering::AcqRel);
        self.state.wake_one_if_waiting();
    }
}

struct WaiterGuard<'a>(&'a HostState);

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        self.0.waiters.fetch_sub(1, Ordering::AcqRel);
    }
}

#[repr(align(64))]
struct Shard(RwLock<HashMap<Box<str>, Arc<HostState>>>);

/// Sharded, low-contention per-host AIMD concurrency and polite pacing
/// controller.
pub struct HostPacer {
    config: HostPacerConfig,
    epoch: Instant,
    shards: [Shard; SHARD_COUNT],
    max_hosts_per_shard: usize,
    host_profiles: RwLock<HashMap<Box<str>, HostPacerConfig>>,
}

impl HostPacer {
    /// Create a new [`HostPacer`] wrapped in an [`Arc`] with the given config.
    pub fn new(config: HostPacerConfig) -> Arc<Self> {
        let max_hosts_per_shard = (config.max_hosts / SHARD_COUNT).max(8);
        let shards = std::array::from_fn(|_| Shard(RwLock::new(HashMap::new())));
        Arc::new(Self {
            config,
            epoch: Instant::now(),
            shards,
            max_hosts_per_shard,
            host_profiles: RwLock::new(HashMap::new()),
        })
    }

    /// Create a new [`HostPacer`] with default polite AIMD settings and
    /// built-in primary-source API politeness profiles enabled.
    pub fn with_defaults() -> Arc<Self> {
        Self::new(HostPacerConfig::default())
    }

    /// Register an explicit per-host pacing profile override. If `host` has
    /// not yet been initialized, its first slot uses `profile`; if already
    /// tracked, subsequent resets or newly registered hosts use `profile`.
    pub fn register_host_profile(&self, host: &str, profile: HostPacerConfig) {
        let normalized = crate::guard::normalize_host(host);
        if normalized.is_empty() {
            return;
        }
        let mut profiles = self
            .host_profiles
            .write()
            .unwrap_or_else(|e| e.into_inner());
        profiles.insert(normalized.into_boxed_str(), profile);
    }

    /// Return the effective [`HostPacerConfig`] for `host` (explicit override >
    /// built-in API profile when enabled > default pacer config).
    pub fn profile_for_host(&self, host: &str) -> HostPacerConfig {
        let mut stack_buf = [0u8; 256];
        let normalized_owned;
        let normalized: &str = match normalize_host_stack(host, &mut stack_buf) {
            Some(s) => s,
            None => {
                normalized_owned = crate::guard::normalize_host(host);
                &normalized_owned
            }
        };
        self.effective_config_for_normalized(normalized)
    }

    #[inline]
    fn effective_config_for_normalized(&self, normalized: &str) -> HostPacerConfig {
        {
            let profiles = self.host_profiles.read().unwrap_or_else(|e| e.into_inner());
            if let Some(&cfg) = profiles.get(normalized) {
                return cfg;
            }
        }
        if self.config.apply_builtin_api_profiles {
            if let Some(cfg) = builtin_api_pacing_profile_normalized(normalized) {
                return cfg;
            }
        }
        self.config
    }

    /// Active configuration.
    #[inline]
    pub fn config(&self) -> &HostPacerConfig {
        &self.config
    }

    /// Look up or insert per-host state with a zero-allocation read fast path.
    #[inline]
    fn get_or_create_host(&self, host: &str) -> Arc<HostState> {
        let mut stack_buf = [0u8; 256];
        let normalized_owned;
        let normalized: &str = match normalize_host_stack(host, &mut stack_buf) {
            Some(s) => s,
            None => {
                normalized_owned = crate::guard::normalize_host(host);
                &normalized_owned
            }
        };
        let shard_idx = (fnv1a_64(normalized.as_bytes()) as usize) & SHARD_MASK;
        let shard = &self.shards[shard_idx].0;

        // Fast path: shared read lock, zero heap allocation.
        {
            let guard = shard.read().unwrap_or_else(|e| e.into_inner());
            if let Some(state) = guard.get(normalized) {
                return Arc::clone(state);
            }
        }

        // Slow path: first request for this host.
        let effective_cfg = self.effective_config_for_normalized(normalized);
        let mut guard = shard.write().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = guard.get(normalized) {
            return Arc::clone(state);
        }
        if guard.len() >= self.max_hosts_per_shard {
            if let Some(evict_key) = guard
                .iter()
                .find(|(_, st)| st.in_flight.load(Ordering::Relaxed) == 0)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&evict_key);
            }
        }
        let state = Arc::new(HostState::new(effective_cfg, self.epoch));
        guard.insert(normalized.into(), Arc::clone(&state));
        state
    }

    /// Non-blocking attempt to acquire a concurrency + pacing permit for `host`.
    #[inline]
    pub fn try_acquire(&self, host: &str) -> TryAcquireOutcome {
        let state = self.get_or_create_host(host);
        match state.try_claim_slot() {
            Ok(()) => TryAcquireOutcome::Acquired(HostPermit {
                state,
                recorded: false,
            }),
            Err(Some(wait)) => TryAcquireOutcome::Paced(wait),
            Err(None) => TryAcquireOutcome::AtConcurrencyLimit,
        }
    }

    /// Asynchronously acquire a concurrency + pacing permit for `host`,
    /// respecting `deadline`. Returns `None` if `deadline` expires before a
    /// permit can be granted.
    pub async fn acquire(&self, host: &str, deadline: tokio::time::Instant) -> Option<HostPermit> {
        let state = self.get_or_create_host(host);
        loop {
            match state.try_claim_slot() {
                Ok(()) => {
                    return Some(HostPermit {
                        state,
                        recorded: false,
                    });
                }
                Err(Some(wait)) => {
                    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if left.is_zero() || wait >= left {
                        return None;
                    }
                    tokio::time::sleep(wait).await;
                }
                Err(None) => {
                    state.waiters.fetch_add(1, Ordering::AcqRel);
                    let _waiter_guard = WaiterGuard(&state);
                    let notified = state.notify.notified();
                    if state.in_flight.load(Ordering::Acquire) < state.concurrency_limit() {
                        continue;
                    }
                    if tokio::time::timeout_at(deadline, notified).await.is_err() {
                        return None;
                    }
                }
            }
        }
    }

    /// Record an HTTP response status and optional parsed `Retry-After`
    /// duration for `host`.
    pub fn record_response(&self, host: &str, status: u16, retry_after: Option<Duration>) {
        let state = self.get_or_create_host(host);
        state.apply_feedback(status, retry_after);
    }

    /// Return a point-in-time snapshot for `host`, if tracked.
    pub fn snapshot(&self, host: &str) -> Option<HostPacerSnapshot> {
        let mut stack_buf = [0u8; 256];
        let normalized_owned;
        let normalized: &str = match normalize_host_stack(host, &mut stack_buf) {
            Some(s) => s,
            None => {
                normalized_owned = crate::guard::normalize_host(host);
                &normalized_owned
            }
        };
        let shard_idx = (fnv1a_64(normalized.as_bytes()) as usize) & SHARD_MASK;
        let guard = self.shards[shard_idx]
            .0
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let state = guard.get(normalized)?;
        let cooldown_until = state.cooldown_until_ns.load(Ordering::Acquire);
        let cooldown_remaining = if cooldown_until > 0 {
            Duration::from_nanos(cooldown_until.saturating_sub(state.now_ns()))
        } else {
            Duration::ZERO
        };
        let cwnd_milli = state.cwnd_milli.load(Ordering::Relaxed);
        Some(HostPacerSnapshot {
            in_flight: state.in_flight.load(Ordering::Relaxed),
            concurrency_limit: (cwnd_milli / MILLI_SCALE).max(1),
            cwnd_milli,
            min_interval: Duration::from_micros(state.min_interval_us.load(Ordering::Relaxed)),
            cooldown_remaining,
            consecutive_throttles: state.consecutive_throttles.load(Ordering::Relaxed),
            total_requests: state.total_requests.load(Ordering::Relaxed),
            total_successes: state.total_successes.load(Ordering::Relaxed),
            total_throttles: state.total_throttles.load(Ordering::Relaxed),
        })
    }
}

/// Normalize a host name (trim whitespace, strip IPv6 brackets, strip trailing
/// `.`, ASCII-lowercase) into a caller-provided stack buffer with zero heap
/// allocations. Returns `None` if the normalized host exceeds `buf.len()`.
#[inline]
fn normalize_host_stack<'a>(raw: &str, buf: &'a mut [u8; 256]) -> Option<&'a str> {
    let trimmed = raw
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.');
    let bytes = trimmed.as_bytes();
    if bytes.len() > buf.len() {
        return None;
    }
    for (dst, &src) in buf.iter_mut().zip(bytes.iter()) {
        *dst = src.to_ascii_lowercase();
    }
    std::str::from_utf8(&buf[..bytes.len()]).ok()
}

#[inline]
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aimd_backs_off_on_429_without_stalling_healthy_host() {
        let pacer = HostPacer::new(HostPacerConfig {
            initial_concurrency: 4,
            min_concurrency: 1,
            max_concurrency: 8,
            additive_increase_milli: 500,
            multiplicative_decrease_milli: 500,
            base_interval: Duration::ZERO,
            throttle_min_interval: Duration::from_millis(200),
            max_interval: Duration::from_secs(2),
            ..HostPacerConfig::default()
        });

        pacer.record_response("throttled.example.com", 429, Some(Duration::from_secs(5)));
        let snap_bad = pacer.snapshot("THROTTLED.EXAMPLE.COM.").unwrap();
        assert_eq!(snap_bad.concurrency_limit, 2);
        assert_eq!(snap_bad.consecutive_throttles, 1);
        assert!(snap_bad.cooldown_remaining >= Duration::from_secs(4));
        assert!(matches!(
            pacer.try_acquire("throttled.example.com"),
            TryAcquireOutcome::Paced(_)
        ));

        let mut healthy_permit = match pacer.try_acquire("healthy.example.com") {
            TryAcquireOutcome::Acquired(p) => p,
            other => panic!("healthy host should not stall: {other:?}"),
        };
        healthy_permit.record_response(200, None);
        drop(healthy_permit);

        let snap_good = pacer.snapshot("healthy.example.com").unwrap();
        assert_eq!(snap_good.in_flight, 0);
        assert_eq!(snap_good.cwnd_milli, 4_500);
        assert_eq!(snap_good.total_successes, 1);
    }

    #[test]
    fn concurrency_limit_enforced_and_released_on_drop() {
        let pacer = HostPacer::new(HostPacerConfig {
            initial_concurrency: 2,
            min_concurrency: 1,
            max_concurrency: 4,
            ..HostPacerConfig::default()
        });

        let p1 = match pacer.try_acquire("api.example.com") {
            TryAcquireOutcome::Acquired(p) => p,
            other => panic!("expected permit 1, got {other:?}"),
        };
        let p2 = match pacer.try_acquire("api.example.com") {
            TryAcquireOutcome::Acquired(p) => p,
            other => panic!("expected permit 2, got {other:?}"),
        };
        assert!(matches!(
            pacer.try_acquire("api.example.com"),
            TryAcquireOutcome::AtConcurrencyLimit
        ));
        drop(p1);
        let p3 = match pacer.try_acquire("api.example.com") {
            TryAcquireOutcome::Acquired(p) => p,
            other => panic!("expected permit 3 after drop, got {other:?}"),
        };
        drop(p2);
        drop(p3);
        assert_eq!(pacer.snapshot("api.example.com").unwrap().in_flight, 0);
    }

    #[tokio::test]
    async fn async_acquire_wakes_when_permit_dropped() {
        let pacer = HostPacer::new(HostPacerConfig {
            initial_concurrency: 1,
            ..HostPacerConfig::default()
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let permit = pacer.acquire("wait.example.com", deadline).await.unwrap();

        let pacer_clone = Arc::clone(&pacer);
        let waiter = tokio::spawn(async move {
            let p = pacer_clone.acquire("wait.example.com", deadline).await;
            assert!(p.is_some());
        });

        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(permit);
        waiter.await.unwrap();
    }

    #[test]
    fn builtin_api_politeness_profiles_apply_to_crossref_arxiv_wikipedia() {
        let pacer = HostPacer::with_defaults();

        let crossref = pacer.profile_for_host("API.CROSSREF.ORG");
        assert_eq!(crossref.base_interval, CROSSREF_POLITE_INTERVAL);
        assert_eq!(crossref.max_concurrency, 3);

        let arxiv = pacer.profile_for_host("export.arxiv.org");
        assert_eq!(arxiv.base_interval, ARXIV_API_INTERVAL);
        assert_eq!(arxiv.initial_concurrency, 1);
        assert_eq!(arxiv.max_concurrency, 1);

        let wiki = pacer.profile_for_host("en.wikipedia.org");
        assert_eq!(wiki.base_interval, WIKIPEDIA_API_INTERVAL);
        assert_eq!(wiki.initial_concurrency, 1);
        assert!(WIKIPEDIA_COMPLIANT_USER_AGENT.contains("RustScrapling"));
        assert!(WIKIPEDIA_COMPLIANT_USER_AGENT.contains("mailto:"));

        let openalex = pacer.profile_for_host("api.openalex.org");
        assert_eq!(openalex.base_interval, OPENALEX_FREE_INTERVAL);

        let github = pacer.profile_for_host("api.github.com");
        assert_eq!(github.base_interval, GITHUB_API_INTERVAL);

        assert!(builtin_api_pacing_profile("example.com").is_none());

        // First acquire on export.arxiv.org succeeds; immediate second acquire is paced ~3s.
        let p1 = match pacer.try_acquire("export.arxiv.org") {
            TryAcquireOutcome::Acquired(p) => p,
            other => panic!("expected first arxiv permit, got {other:?}"),
        };
        drop(p1);
        match pacer.try_acquire("export.arxiv.org") {
            TryAcquireOutcome::Paced(wait) => {
                assert!(
                    wait >= Duration::from_secs(2),
                    "expected ~3s spacing for arXiv, got {wait:?}"
                );
            }
            other => panic!("expected arXiv pacing delay, got {other:?}"),
        }

        // Explicit custom profile overrides built-in profile.
        let custom = HostPacerConfig {
            base_interval: Duration::from_millis(500),
            ..HostPacerConfig::default()
        };
        pacer.register_host_profile("api.crossref.org", custom);
        assert_eq!(
            pacer.profile_for_host("api.crossref.org").base_interval,
            Duration::from_millis(500)
        );
    }
}
