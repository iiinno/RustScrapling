//! Bounded warm browser-context pool with speculative pre-warm, idle TTL
//! reaping, crash/unhealthy eviction, and lock-free atomic telemetry
//! (De-Obscura Pillar B).

use crate::protocol::WarmPoolStatus;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::future::Future;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as SyncMutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

#[inline]
fn lock_sync<T>(m: &SyncMutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Composite pool key isolating warm browser contexts by engine/backend kind
/// and profile/session identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PoolKey {
    pub backend_kind: String,
    pub profile_key: String,
}

impl PoolKey {
    pub fn new(backend_kind: impl Into<String>, profile_key: impl Into<String>) -> Self {
        Self {
            backend_kind: backend_kind.into(),
            profile_key: profile_key.into(),
        }
    }
}

impl fmt::Display for PoolKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.backend_kind, self.profile_key)
    }
}

/// Type-erased process RSS sampler returning Resident Set Size in bytes.
pub type RssSampler = Arc<dyn Fn() -> Option<u64> + Send + Sync>;

/// Parse the resident page count (2nd whitespace-delimited field) from a Linux
/// `/proc/self/statm` line and convert it to bytes using `page_size`.
pub fn parse_proc_statm_rss_bytes(statm: &str, page_size: u64) -> Option<u64> {
    let resident_pages: u64 = statm.split_ascii_whitespace().nth(1)?.parse().ok()?;
    resident_pages.checked_mul(page_size)
}

#[cfg(target_os = "linux")]
fn linux_page_size() -> u64 {
    static PAGE_SIZE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *PAGE_SIZE.get_or_init(|| {
        const AT_PAGESZ: usize = 6;
        if let Ok(auxv) = std::fs::read("/proc/self/auxv") {
            let word = std::mem::size_of::<usize>();
            for chunk in auxv.chunks_exact(word * 2) {
                let key = usize::from_ne_bytes(
                    chunk[..word]
                        .try_into()
                        .unwrap_or([0; std::mem::size_of::<usize>()]),
                );
                let val = usize::from_ne_bytes(
                    chunk[word..]
                        .try_into()
                        .unwrap_or([0; std::mem::size_of::<usize>()]),
                );
                if key == 0 {
                    break;
                }
                if key == AT_PAGESZ && val > 0 {
                    return val as u64;
                }
            }
        }
        4096
    })
}

/// Lightweight, zero-allocation process RSS sampler.
///
/// On Linux, reads `/proc/self/statm` into a stack buffer and multiplies the
/// resident page count by the kernel page size (`AT_PAGESZ`). On non-Linux
/// platforms, returns `None` as a graceful fallback unless a custom
/// [`RssSampler`] is provided via [`WarmBrowserPool::with_rss_sampler`].
#[cfg(target_os = "linux")]
pub fn sample_process_rss_bytes() -> Option<u64> {
    use std::io::Read;
    let mut file = std::fs::File::open("/proc/self/statm").ok()?;
    let mut buf = [0u8; 128];
    let n = file.read(&mut buf).ok()?;
    let text = std::str::from_utf8(&buf[..n]).ok()?;
    parse_proc_statm_rss_bytes(text, linux_page_size())
}

#[cfg(not(target_os = "linux"))]
pub fn sample_process_rss_bytes() -> Option<u64> {
    None
}

/// Convenience wrapper returning the current process RSS in MiB.
pub fn sample_process_rss_mib() -> Option<u64> {
    sample_process_rss_bytes().map(|bytes| bytes / (1024 * 1024))
}

/// Default estimated per-slot RSS weight (MiB) for Chrome / Chromium / CDP slots.
pub const DEFAULT_CHROME_RSS_WEIGHT_MIB: u64 = 250;
/// Default estimated per-slot RSS weight (MiB) for external Lightpanda 1.0 CDP slots.
pub const DEFAULT_LIGHTPANDA_RSS_WEIGHT_MIB: u64 = 40;
/// Default estimated per-slot RSS weight (MiB) for Obscura slots.
pub const DEFAULT_OBSCURA_RSS_WEIGHT_MIB: u64 = 180;
/// Default conservative estimated per-slot RSS weight (MiB) for unrecognized backends.
pub const DEFAULT_FALLBACK_RSS_WEIGHT_MIB: u64 = 250;

/// Per-backend estimated RSS weights (in MiB) used by [`WarmBrowserPool`] for
/// multi-backend weighted admission control, memory-pressure eviction priority,
/// and status telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackendRssWeights {
    pub chrome_mib: u64,
    pub lightpanda_mib: u64,
    pub obscura_mib: u64,
    pub default_mib: u64,
}

impl Default for BackendRssWeights {
    fn default() -> Self {
        Self {
            chrome_mib: DEFAULT_CHROME_RSS_WEIGHT_MIB,
            lightpanda_mib: DEFAULT_LIGHTPANDA_RSS_WEIGHT_MIB,
            obscura_mib: DEFAULT_OBSCURA_RSS_WEIGHT_MIB,
            default_mib: DEFAULT_FALLBACK_RSS_WEIGHT_MIB,
        }
    }
}

impl BackendRssWeights {
    /// Return the estimated RSS weight (MiB, clamped to at least 1) for `backend_kind`.
    #[inline]
    pub fn weight_for_backend(&self, backend_kind: &str) -> u64 {
        let weight = if backend_kind.eq_ignore_ascii_case("lightpanda")
            || backend_kind.eq_ignore_ascii_case("lightpanda-cdp")
        {
            self.lightpanda_mib
        } else if backend_kind.eq_ignore_ascii_case("obscura") {
            self.obscura_mib
        } else if backend_kind.eq_ignore_ascii_case("chrome")
            || backend_kind.eq_ignore_ascii_case("chromium")
            || backend_kind.eq_ignore_ascii_case("cdp")
            || backend_kind.eq_ignore_ascii_case("headed")
        {
            self.chrome_mib
        } else {
            self.default_mib
        };
        weight.max(1)
    }

    /// Maximum number of concurrent slots of `backend_kind` that fit within `budget_mib`.
    #[inline]
    pub fn max_slots_for_budget(&self, backend_kind: &str, budget_mib: u64) -> usize {
        (budget_mib / self.weight_for_backend(backend_kind)) as usize
    }
}

/// Configuration for [`WarmBrowserPool`].
#[derive(Debug, Clone)]
pub struct WarmPoolConfig {
    /// Maximum number of concurrently checked-out slots across all keys when
    /// `rss_budget_mib` is `None`. Clamped to at least 1.
    pub max_concurrency: usize,
    /// Maximum total idle warm slots retained across all keys.
    pub max_total_idle: usize,
    /// Maximum idle warm slots retained per `(backend_kind, profile_key)`.
    pub max_idle_per_key: usize,
    /// Idle time-to-live after which unused warm slots are evicted.
    pub idle_ttl: Duration,
    /// Optional hard maximum age of any slot regardless of activity.
    pub max_slot_age: Option<Duration>,
    /// Optional maximum number of checkouts per slot before recycling.
    pub max_reuses: Option<u64>,
    /// Optional soft RSS ceiling in MiB. When sampled process RSS exceeds this
    /// ceiling, [`WarmBrowserPool::reap_for_memory_pressure`] evicts the
    /// heaviest/coldest idle slots outside locks and pauses speculative pre-warming.
    pub max_rss_mib: Option<u64>,
    /// Optional total RSS admission budget in MiB for multi-backend memory-tier
    /// scheduling. When `Some(budget_mib)`, the concurrency semaphore is
    /// denominated in MiB permits so a single daemon can hold more concurrent
    /// Lightpanda (~40 MiB) slots than Chrome (~250 MiB) slots within the same
    /// memory budget. When `None` (default), classic `max_concurrency` slot
    /// counting is used.
    pub rss_budget_mib: Option<u64>,
    /// Per-backend estimated RSS weights (MiB) for weighted admission control
    /// and memory-pressure eviction prioritization.
    pub backend_rss_weights: BackendRssWeights,
}

impl Default for WarmPoolConfig {
    fn default() -> Self {
        Self {
            max_concurrency: 6,
            max_total_idle: 8,
            max_idle_per_key: 3,
            idle_ttl: Duration::from_secs(180),
            max_slot_age: Some(Duration::from_secs(1800)),
            max_reuses: None,
            max_rss_mib: None,
            rss_budget_mib: None,
            backend_rss_weights: BackendRssWeights::default(),
        }
    }
}

impl WarmPoolConfig {
    /// Enable RSS-weighted multi-backend admission control with `budget_mib`.
    pub fn with_rss_budget_mib(mut self, budget_mib: u64) -> Self {
        self.rss_budget_mib = Some(budget_mib);
        self
    }

    /// Override the per-backend RSS weight table.
    pub fn with_backend_rss_weights(mut self, weights: BackendRssWeights) -> Self {
        self.backend_rss_weights = weights;
        self
    }
}

/// A pooled browser context or session handle.
pub trait WarmSlot: Send + Sync + 'static {
    /// Lightweight liveness probe checked on checkout, return, and idle reaping.
    /// Returning `false` evicts the slot immediately.
    fn is_healthy(&self) -> bool {
        true
    }

    /// Lightweight reset hook run outside pool locks when recycling a healthy
    /// slot back into the idle pool (for example, resetting a warm tab to
    /// `about:blank` or clearing transient buffers). Returning `false` evicts
    /// the slot instead of returning it to the pool.
    fn reset_for_reuse(&mut self) -> bool {
        true
    }
}

pub type SpawnFuture<'a, S, E> = Pin<Box<dyn Future<Output = Result<S, E>> + Send + 'a>>;

/// Factory responsible for cold-spawning new browser context slots on cache
/// misses or speculative pre-warm.
pub trait SlotFactory: Send + Sync + 'static {
    type Slot: WarmSlot;
    type Error: Send + Sync + 'static;

    fn spawn<'a>(&'a self, key: &'a PoolKey) -> SpawnFuture<'a, Self::Slot, Self::Error>;
}

/// Error returned when acquiring a slot from [`WarmBrowserPool`].
#[derive(Debug)]
pub enum PoolError<E> {
    /// The pool has been closed and will not issue further slots.
    Closed,
    /// Spawning a fresh slot on a cold miss failed.
    Spawn(E),
}

impl<E: fmt::Display> fmt::Display for PoolError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => f.write_str("warm browser pool is closed"),
            Self::Spawn(err) => write!(f, "failed to spawn browser slot: {err}"),
        }
    }
}

impl<E: fmt::Debug + fmt::Display> std::error::Error for PoolError<E> {}

struct PoolMetrics {
    warm_hits: AtomicU64,
    cold_spawns: AtomicU64,
    evictions: AtomicU64,
    memory_evictions: AtomicU64,
    active_slots: AtomicU64,
    idle_slots: AtomicU64,
    active_estimated_rss_mib: AtomicU64,
    idle_estimated_rss_mib: AtomicU64,
    total_acquire_ns: AtomicU64,
    total_acquires: AtomicU64,
}

impl PoolMetrics {
    fn new() -> Self {
        Self {
            warm_hits: AtomicU64::new(0),
            cold_spawns: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            memory_evictions: AtomicU64::new(0),
            active_slots: AtomicU64::new(0),
            idle_slots: AtomicU64::new(0),
            active_estimated_rss_mib: AtomicU64::new(0),
            idle_estimated_rss_mib: AtomicU64::new(0),
            total_acquire_ns: AtomicU64::new(0),
            total_acquires: AtomicU64::new(0),
        }
    }

    #[inline]
    fn record_acquire_latency(&self, elapsed: Duration) {
        let ns = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
        self.total_acquire_ns.fetch_add(ns, Ordering::Relaxed);
        self.total_acquires.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    fn avg_acquire_ns(&self) -> u64 {
        let count = self.total_acquires.load(Ordering::Relaxed);
        self.total_acquire_ns
            .load(Ordering::Relaxed)
            .checked_div(count)
            .unwrap_or(0)
    }

    fn snapshot(&self) -> WarmPoolStatus {
        WarmPoolStatus {
            warm_hits: self.warm_hits.load(Ordering::Relaxed),
            cold_spawns: self.cold_spawns.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
            memory_evictions: self.memory_evictions.load(Ordering::Relaxed),
            active_slots: self.active_slots.load(Ordering::Relaxed),
            idle_slots: self.idle_slots.load(Ordering::Relaxed),
            avg_acquire_us: self.avg_acquire_ns() / 1_000,
            active_estimated_rss_mib: self.active_estimated_rss_mib.load(Ordering::Relaxed),
            idle_estimated_rss_mib: self.idle_estimated_rss_mib.load(Ordering::Relaxed),
        }
    }
}

struct IdleSlot<S> {
    key: Arc<PoolKey>,
    slot: S,
    created_at: Instant,
    idle_since: Instant,
    reuses: u64,
    rss_weight_mib: u64,
}

struct IdleState<S> {
    buckets: HashMap<Arc<PoolKey>, VecDeque<IdleSlot<S>>>,
    total_idle: usize,
    total_idle_rss_mib: u64,
}

impl<S> IdleState<S> {
    fn new() -> Self {
        Self {
            buckets: HashMap::new(),
            total_idle: 0,
            total_idle_rss_mib: 0,
        }
    }
}

struct IdleStore<S> {
    config: WarmPoolConfig,
    closed: AtomicBool,
    metrics: Arc<PoolMetrics>,
    rss_sampler: RssSampler,
    idle: SyncMutex<IdleState<S>>,
}

impl<S: WarmSlot> IdleStore<S> {
    fn is_expired_idle(&self, entry: &IdleSlot<S>, now: Instant) -> bool {
        if now.saturating_duration_since(entry.idle_since) >= self.config.idle_ttl {
            return true;
        }
        self.is_expired_lifetime(entry.created_at, entry.reuses, now)
    }

    fn is_expired_lifetime(&self, created_at: Instant, reuses: u64, now: Instant) -> bool {
        if let Some(max_age) = self.config.max_slot_age {
            if now.saturating_duration_since(created_at) >= max_age {
                return true;
            }
        }
        if let Some(max_reuses) = self.config.max_reuses {
            if reuses >= max_reuses {
                return true;
            }
        }
        false
    }

    /// Pop the hottest (MRU / LIFO) healthy, non-expired warm slot for `key`.
    /// Any expired or unhealthy slots encountered are dropped outside the lock.
    /// Retains the empty `VecDeque` bucket so the subsequent `push_idle` on
    /// guard drop reuses it in O(1) without heap reallocation or map rehashing.
    fn pop_warm(&self, key: &PoolKey, now: Instant) -> Option<IdleSlot<S>> {
        if self.metrics.idle_slots.load(Ordering::Relaxed) == 0 {
            return None;
        }
        let mut evicted: Vec<S> = Vec::new();
        let mut found = None;
        {
            let mut guard = lock_sync(&self.idle);
            let state = &mut *guard;
            if let Some(bucket) = state.buckets.get_mut(key) {
                while let Some(candidate) = bucket.pop_back() {
                    state.total_idle = state.total_idle.saturating_sub(1);
                    state.total_idle_rss_mib = state
                        .total_idle_rss_mib
                        .saturating_sub(candidate.rss_weight_mib);
                    if self.is_expired_idle(&candidate, now) || !candidate.slot.is_healthy() {
                        evicted.push(candidate.slot);
                    } else {
                        found = Some(candidate);
                        break;
                    }
                }
            }
            self.metrics
                .idle_slots
                .store(state.total_idle as u64, Ordering::Relaxed);
            self.metrics
                .idle_estimated_rss_mib
                .store(state.total_idle_rss_mib, Ordering::Relaxed);
        }
        if !evicted.is_empty() {
            self.metrics
                .evictions
                .fetch_add(evicted.len() as u64, Ordering::Relaxed);
            drop(evicted);
        }
        found
    }

    /// Return a healthy slot to the idle pool, enforcing per-key and global
    /// idle caps via LRU eviction. Evicted slots are dropped outside the lock.
    fn push_idle(&self, entry: IdleSlot<S>) {
        if self.closed.load(Ordering::Acquire)
            || self.config.max_idle_per_key == 0
            || self.config.max_total_idle == 0
        {
            self.metrics.evictions.fetch_add(1, Ordering::Relaxed);
            drop(entry.slot);
            return;
        }
        let mut evicted: Option<S> = None;
        {
            let mut guard = lock_sync(&self.idle);
            if self.closed.load(Ordering::Acquire) {
                drop(guard);
                self.metrics.evictions.fetch_add(1, Ordering::Relaxed);
                drop(entry.slot);
                return;
            }
            let state = &mut *guard;
            let per_key_full = state
                .buckets
                .get(&entry.key)
                .is_some_and(|b| b.len() >= self.config.max_idle_per_key);
            if per_key_full {
                if let Some(bucket) = state.buckets.get_mut(&entry.key) {
                    if let Some(oldest) = bucket.pop_front() {
                        state.total_idle = state.total_idle.saturating_sub(1);
                        state.total_idle_rss_mib = state
                            .total_idle_rss_mib
                            .saturating_sub(oldest.rss_weight_mib);
                        evicted = Some(oldest.slot);
                    }
                }
            } else if state.total_idle >= self.config.max_total_idle {
                // Evict global LRU (oldest `idle_since` across all buckets).
                let victim_key = state
                    .buckets
                    .iter()
                    .filter_map(|(k, b)| b.front().map(|front| (k, front.idle_since)))
                    .min_by_key(|(_, idle_since)| *idle_since)
                    .map(|(k, _)| Arc::clone(k));
                if let Some(vk) = victim_key {
                    let mut empty = false;
                    if let Some(bucket) = state.buckets.get_mut(&vk) {
                        if let Some(oldest) = bucket.pop_front() {
                            state.total_idle = state.total_idle.saturating_sub(1);
                            state.total_idle_rss_mib = state
                                .total_idle_rss_mib
                                .saturating_sub(oldest.rss_weight_mib);
                            evicted = Some(oldest.slot);
                        }
                        empty = bucket.is_empty();
                    }
                    if empty {
                        state.buckets.remove(&vk);
                    }
                }
            }
            let added_rss = entry.rss_weight_mib;
            if let Some(bucket) = state.buckets.get_mut(&entry.key) {
                bucket.push_back(entry);
            } else {
                let bucket_cap = self.config.max_total_idle.saturating_mul(2).max(16);
                if state.buckets.len() >= bucket_cap {
                    state.buckets.retain(|_, b| !b.is_empty());
                }
                let map_key = Arc::clone(&entry.key);
                let mut bucket = VecDeque::with_capacity(self.config.max_idle_per_key.min(8));
                bucket.push_back(entry);
                state.buckets.insert(map_key, bucket);
            }
            state.total_idle += 1;
            state.total_idle_rss_mib = state.total_idle_rss_mib.saturating_add(added_rss);
            self.metrics
                .idle_slots
                .store(state.total_idle as u64, Ordering::Relaxed);
            self.metrics
                .idle_estimated_rss_mib
                .store(state.total_idle_rss_mib, Ordering::Relaxed);
        }
        if let Some(slot) = evicted {
            self.metrics.evictions.fetch_add(1, Ordering::Relaxed);
            drop(slot);
        }
    }

    /// Pop the highest-RSS-weight idle slot (breaking ties by oldest
    /// `idle_since`) so memory-pressure reaping reclaims heavy Chrome slots
    /// before lightweight Lightpanda slots, while preserving strict LRU order
    /// among equal-weight backends. Dropped outside the lock.
    fn pop_coldest_idle(&self) -> Option<S> {
        let mut guard = lock_sync(&self.idle);
        let state = &mut *guard;
        let victim_key = state
            .buckets
            .iter()
            .filter_map(|(k, b)| {
                b.front()
                    .map(|front| (k, front.rss_weight_mib, front.idle_since))
            })
            .max_by(|(_, w_a, t_a), (_, w_b, t_b)| w_a.cmp(w_b).then_with(|| t_b.cmp(t_a)))
            .map(|(k, _, _)| Arc::clone(k))?;
        let mut empty = false;
        let mut popped = None;
        if let Some(bucket) = state.buckets.get_mut(&victim_key) {
            if let Some(oldest) = bucket.pop_front() {
                state.total_idle = state.total_idle.saturating_sub(1);
                state.total_idle_rss_mib = state
                    .total_idle_rss_mib
                    .saturating_sub(oldest.rss_weight_mib);
                popped = Some(oldest.slot);
            }
            empty = bucket.is_empty();
        }
        if empty {
            state.buckets.remove(&victim_key);
        }
        self.metrics
            .idle_slots
            .store(state.total_idle as u64, Ordering::Relaxed);
        self.metrics
            .idle_estimated_rss_mib
            .store(state.total_idle_rss_mib, Ordering::Relaxed);
        popped
    }

    fn is_over_memory_ceiling(&self) -> bool {
        let Some(max_rss_mib) = self.config.max_rss_mib else {
            return false;
        };
        let ceiling_bytes = max_rss_mib.saturating_mul(1024 * 1024);
        let Some(rss_bytes) = (self.rss_sampler)() else {
            return false;
        };
        rss_bytes > ceiling_bytes
    }

    /// Evict the coldest idle slots (outside locks) while sampled process RSS
    /// exceeds `config.max_rss_mib`. Returns the number of slots evicted.
    fn reap_for_memory_pressure(&self) -> usize {
        let Some(max_rss_mib) = self.config.max_rss_mib else {
            return 0;
        };
        if self.metrics.idle_slots.load(Ordering::Relaxed) == 0 {
            return 0;
        }
        let ceiling_bytes = max_rss_mib.saturating_mul(1024 * 1024);
        let mut evicted_count = 0usize;
        while let Some(rss_bytes) = (self.rss_sampler)() {
            if rss_bytes <= ceiling_bytes {
                break;
            }
            let Some(slot) = self.pop_coldest_idle() else {
                break;
            };
            // Drop outside the idle mutex so browser teardown never blocks pool operations.
            drop(slot);
            evicted_count += 1;
            self.metrics.evictions.fetch_add(1, Ordering::Relaxed);
            self.metrics
                .memory_evictions
                .fetch_add(1, Ordering::Relaxed);
        }
        evicted_count
    }

    /// Reap all idle slots that exceeded `idle_ttl`, `max_slot_age`,
    /// `max_reuses`, or failed health checks.
    fn reap_idle(&self) -> usize {
        let now = Instant::now();
        let mut evicted: Vec<S> = Vec::new();
        {
            let mut guard = lock_sync(&self.idle);
            let state = &mut *guard;
            let mut empty_keys = Vec::new();
            for (key, bucket) in &mut state.buckets {
                let mut i = 0;
                while i < bucket.len() {
                    let should_evict = {
                        let entry = &bucket[i];
                        self.is_expired_idle(entry, now) || !entry.slot.is_healthy()
                    };
                    if should_evict {
                        if let Some(removed) = bucket.remove(i) {
                            state.total_idle = state.total_idle.saturating_sub(1);
                            state.total_idle_rss_mib = state
                                .total_idle_rss_mib
                                .saturating_sub(removed.rss_weight_mib);
                            evicted.push(removed.slot);
                        }
                    } else {
                        i += 1;
                    }
                }
                if bucket.is_empty() {
                    empty_keys.push(key.clone());
                }
            }
            for key in empty_keys {
                state.buckets.remove(&key);
            }
            self.metrics
                .idle_slots
                .store(state.total_idle as u64, Ordering::Relaxed);
            self.metrics
                .idle_estimated_rss_mib
                .store(state.total_idle_rss_mib, Ordering::Relaxed);
        }
        let count = evicted.len();
        if count > 0 {
            self.metrics
                .evictions
                .fetch_add(count as u64, Ordering::Relaxed);
            drop(evicted);
        }
        count
    }

    fn evict_key(&self, key: &PoolKey) -> usize {
        let mut evicted: Vec<S> = Vec::new();
        {
            let mut state = lock_sync(&self.idle);
            if let Some(bucket) = state.buckets.remove(key) {
                state.total_idle = state.total_idle.saturating_sub(bucket.len());
                for entry in bucket {
                    state.total_idle_rss_mib = state
                        .total_idle_rss_mib
                        .saturating_sub(entry.rss_weight_mib);
                    evicted.push(entry.slot);
                }
            }
            self.metrics
                .idle_slots
                .store(state.total_idle as u64, Ordering::Relaxed);
            self.metrics
                .idle_estimated_rss_mib
                .store(state.total_idle_rss_mib, Ordering::Relaxed);
        }
        let count = evicted.len();
        if count > 0 {
            self.metrics
                .evictions
                .fetch_add(count as u64, Ordering::Relaxed);
            drop(evicted);
        }
        count
    }

    fn evict_profile(&self, profile_key: &str) -> usize {
        let mut evicted: Vec<S> = Vec::new();
        {
            let mut state = lock_sync(&self.idle);
            let matching_keys: Vec<Arc<PoolKey>> = state
                .buckets
                .keys()
                .filter(|k| k.profile_key == profile_key)
                .map(Arc::clone)
                .collect();
            for key in matching_keys {
                if let Some(bucket) = state.buckets.remove(&key) {
                    state.total_idle = state.total_idle.saturating_sub(bucket.len());
                    for entry in bucket {
                        state.total_idle_rss_mib = state
                            .total_idle_rss_mib
                            .saturating_sub(entry.rss_weight_mib);
                        evicted.push(entry.slot);
                    }
                }
            }
            self.metrics
                .idle_slots
                .store(state.total_idle as u64, Ordering::Relaxed);
            self.metrics
                .idle_estimated_rss_mib
                .store(state.total_idle_rss_mib, Ordering::Relaxed);
        }
        let count = evicted.len();
        if count > 0 {
            self.metrics
                .evictions
                .fetch_add(count as u64, Ordering::Relaxed);
            drop(evicted);
        }
        count
    }

    fn drain_all(&self) -> usize {
        let mut evicted: Vec<S> = Vec::new();
        {
            let mut state = lock_sync(&self.idle);
            for (_, bucket) in state.buckets.drain() {
                evicted.extend(bucket.into_iter().map(|e| e.slot));
            }
            state.total_idle = 0;
            state.total_idle_rss_mib = 0;
            self.metrics.idle_slots.store(0, Ordering::Relaxed);
            self.metrics
                .idle_estimated_rss_mib
                .store(0, Ordering::Relaxed);
        }
        let count = evicted.len();
        if count > 0 {
            self.metrics
                .evictions
                .fetch_add(count as u64, Ordering::Relaxed);
            drop(evicted);
        }
        count
    }

    fn idle_count_for_key(&self, key: &PoolKey) -> usize {
        lock_sync(&self.idle)
            .buckets
            .get(key)
            .map_or(0, VecDeque::len)
    }
}

struct ActiveSlot<S> {
    key: Arc<PoolKey>,
    slot: S,
    created_at: Instant,
    reuses: u64,
    rss_weight_mib: u64,
}

/// RAII checkout guard for a warm or freshly spawned browser slot.
///
/// On drop, healthy slots within their lifetime/reuse limits are returned to
/// the pool for instant reuse; crashed or explicitly evicted slots are dropped
/// and counted as evictions.
pub struct WarmSlotGuard<S: WarmSlot> {
    store: Arc<IdleStore<S>>,
    active: Option<ActiveSlot<S>>,
    _permit: OwnedSemaphorePermit,
    evict_on_drop: bool,
    warm_hit: bool,
}

impl<S: WarmSlot> WarmSlotGuard<S> {
    /// Pool key under which this slot was checked out.
    pub fn key(&self) -> &PoolKey {
        &self.active.as_ref().expect("active slot present").key
    }

    /// `true` when this checkout reused a warm idle slot; `false` on a cold spawn.
    pub fn is_warm_hit(&self) -> bool {
        self.warm_hit
    }

    /// Number of times this slot has been checked out (1 on initial cold spawn).
    pub fn reuse_count(&self) -> u64 {
        self.active.as_ref().map_or(0, |a| a.reuses)
    }

    /// Estimated RSS weight (MiB) attributed to this checked-out slot.
    pub fn rss_weight_mib(&self) -> u64 {
        self.active.as_ref().map_or(0, |a| a.rss_weight_mib)
    }

    /// Mark this slot as crashed/unhealthy so it will be evicted instead of
    /// returned to the idle pool when the guard drops.
    pub fn mark_unhealthy(&mut self) {
        self.evict_on_drop = true;
    }

    /// Consume the guard and immediately evict the underlying slot.
    pub fn evict(mut self) {
        self.evict_on_drop = true;
        drop(self);
    }
}

impl<S: WarmSlot> Deref for WarmSlotGuard<S> {
    type Target = S;

    fn deref(&self) -> &Self::Target {
        &self.active.as_ref().expect("active slot present").slot
    }
}

impl<S: WarmSlot> DerefMut for WarmSlotGuard<S> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.active.as_mut().expect("active slot present").slot
    }
}

impl<S: WarmSlot> Drop for WarmSlotGuard<S> {
    fn drop(&mut self) {
        self.store
            .metrics
            .active_slots
            .fetch_sub(1, Ordering::Relaxed);
        let Some(mut active) = self.active.take() else {
            return;
        };
        self.store
            .metrics
            .active_estimated_rss_mib
            .fetch_sub(active.rss_weight_mib, Ordering::Relaxed);
        let now = Instant::now();
        let over_memory = self.store.is_over_memory_ceiling();
        if over_memory {
            self.store.metrics.evictions.fetch_add(1, Ordering::Relaxed);
            self.store
                .metrics
                .memory_evictions
                .fetch_add(1, Ordering::Relaxed);
            drop(active.slot);
            self.store.reap_for_memory_pressure();
            return;
        }
        let reusable = !self.evict_on_drop
            && !self.store.closed.load(Ordering::Acquire)
            && active.slot.is_healthy()
            && !self
                .store
                .is_expired_lifetime(active.created_at, active.reuses, now)
            && active.slot.reset_for_reuse();
        if reusable {
            self.store.push_idle(IdleSlot {
                key: active.key,
                slot: active.slot,
                created_at: active.created_at,
                idle_since: now,
                reuses: active.reuses,
                rss_weight_mib: active.rss_weight_mib,
            });
        } else {
            self.store.metrics.evictions.fetch_add(1, Ordering::Relaxed);
            drop(active.slot);
        }
    }
}

struct PoolInner<F: SlotFactory> {
    factory: F,
    semaphore: Arc<Semaphore>,
    weighted_budget_mib: Option<u32>,
    store: Arc<IdleStore<F::Slot>>,
}

/// Bounded warm browser-context pool keyed by `(backend_kind, profile_key)`.
pub struct WarmBrowserPool<F: SlotFactory> {
    inner: Arc<PoolInner<F>>,
}

impl<F: SlotFactory> Clone for WarmBrowserPool<F> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<F: SlotFactory> WarmBrowserPool<F> {
    pub fn new(factory: F, config: WarmPoolConfig) -> Self {
        Self::with_rss_sampler(factory, config, Arc::new(sample_process_rss_bytes))
    }

    /// Construct a pool with an explicit [`RssSampler`] (useful for
    /// deterministic tests or platform-specific memory telemetry).
    pub fn with_rss_sampler(
        factory: F,
        mut config: WarmPoolConfig,
        rss_sampler: RssSampler,
    ) -> Self {
        if config.max_concurrency == 0 {
            config.max_concurrency = 1;
        }
        let weighted_budget_mib = config
            .rss_budget_mib
            .map(|mib| u32::try_from(mib.max(1)).unwrap_or(u32::MAX));
        let semaphore_permits = match weighted_budget_mib {
            Some(budget) => budget as usize,
            None => config.max_concurrency,
        };
        let store = Arc::new(IdleStore {
            config,
            closed: AtomicBool::new(false),
            metrics: Arc::new(PoolMetrics::new()),
            rss_sampler,
            idle: SyncMutex::new(IdleState::new()),
        });
        Self {
            inner: Arc::new(PoolInner {
                factory,
                semaphore: Arc::new(Semaphore::new(semaphore_permits)),
                weighted_budget_mib,
                store,
            }),
        }
    }

    pub fn with_defaults(factory: F) -> Self {
        Self::new(factory, WarmPoolConfig::default())
    }

    #[inline]
    fn permits_for_key(&self, key: &PoolKey) -> u32 {
        match self.inner.weighted_budget_mib {
            Some(budget) => {
                let weight = self
                    .inner
                    .store
                    .config
                    .backend_rss_weights
                    .weight_for_backend(&key.backend_kind);
                u32::try_from(weight).unwrap_or(u32::MAX).min(budget).max(1)
            }
            None => 1,
        }
    }

    /// Checkout a warm slot for `key`, or cold-spawn one via [`SlotFactory`]
    /// while respecting the pool's concurrency or RSS-weighted semaphore.
    pub async fn acquire(
        &self,
        key: &PoolKey,
    ) -> Result<WarmSlotGuard<F::Slot>, PoolError<F::Error>> {
        if self.inner.store.closed.load(Ordering::Acquire) {
            return Err(PoolError::Closed);
        }
        let started = Instant::now();
        let permits = self.permits_for_key(key);
        let permit = match self.inner.semaphore.clone().try_acquire_many_owned(permits) {
            Ok(permit) => permit,
            Err(tokio::sync::TryAcquireError::NoPermits) => self
                .inner
                .semaphore
                .clone()
                .acquire_many_owned(permits)
                .await
                .map_err(|_| PoolError::Closed)?,
            Err(tokio::sync::TryAcquireError::Closed) => return Err(PoolError::Closed),
        };
        self.acquire_with_permit(key, permit, started).await
    }

    /// Non-blocking variant of [`Self::acquire`]. Returns `Ok(None)` when
    /// insufficient concurrency or RSS-budget permits are currently available.
    pub async fn try_acquire(
        &self,
        key: &PoolKey,
    ) -> Result<Option<WarmSlotGuard<F::Slot>>, PoolError<F::Error>> {
        if self.inner.store.closed.load(Ordering::Acquire) {
            return Err(PoolError::Closed);
        }
        let started = Instant::now();
        let permits = self.permits_for_key(key);
        let permit = match self.inner.semaphore.clone().try_acquire_many_owned(permits) {
            Ok(permit) => permit,
            Err(tokio::sync::TryAcquireError::NoPermits) => return Ok(None),
            Err(tokio::sync::TryAcquireError::Closed) => return Err(PoolError::Closed),
        };
        self.acquire_with_permit(key, permit, started)
            .await
            .map(Some)
    }

    async fn acquire_with_permit(
        &self,
        key: &PoolKey,
        permit: OwnedSemaphorePermit,
        started: Instant,
    ) -> Result<WarmSlotGuard<F::Slot>, PoolError<F::Error>> {
        if let Some(idle) = self.inner.store.pop_warm(key, started) {
            self.inner
                .store
                .metrics
                .warm_hits
                .fetch_add(1, Ordering::Relaxed);
            self.inner
                .store
                .metrics
                .active_slots
                .fetch_add(1, Ordering::Relaxed);
            self.inner
                .store
                .metrics
                .active_estimated_rss_mib
                .fetch_add(idle.rss_weight_mib, Ordering::Relaxed);
            self.inner
                .store
                .metrics
                .record_acquire_latency(started.elapsed());
            return Ok(WarmSlotGuard {
                store: Arc::clone(&self.inner.store),
                active: Some(ActiveSlot {
                    key: idle.key,
                    slot: idle.slot,
                    created_at: idle.created_at,
                    reuses: idle.reuses + 1,
                    rss_weight_mib: idle.rss_weight_mib,
                }),
                _permit: permit,
                evict_on_drop: false,
                warm_hit: true,
            });
        }

        let slot = self
            .inner
            .factory
            .spawn(key)
            .await
            .map_err(PoolError::Spawn)?;
        let spawned_at = Instant::now();
        let rss_weight_mib = self
            .inner
            .store
            .config
            .backend_rss_weights
            .weight_for_backend(&key.backend_kind);
        self.inner
            .store
            .metrics
            .cold_spawns
            .fetch_add(1, Ordering::Relaxed);
        self.inner
            .store
            .metrics
            .active_slots
            .fetch_add(1, Ordering::Relaxed);
        self.inner
            .store
            .metrics
            .active_estimated_rss_mib
            .fetch_add(rss_weight_mib, Ordering::Relaxed);
        self.inner
            .store
            .metrics
            .record_acquire_latency(started.elapsed());
        Ok(WarmSlotGuard {
            store: Arc::clone(&self.inner.store),
            active: Some(ActiveSlot {
                key: Arc::new(key.clone()),
                slot,
                created_at: spawned_at,
                reuses: 1,
                rss_weight_mib,
            }),
            _permit: permit,
            evict_on_drop: false,
            warm_hit: false,
        })
    }

    /// Speculatively pre-warm up to `target_count` idle slots for `key`.
    ///
    /// Uses non-blocking permit acquisition (`try_acquire_many_owned`) so
    /// speculative pre-warming never starves or queues ahead of live callers,
    /// and skips spawning when process RSS exceeds `max_rss_mib`.
    /// Returns the number of slots newly spawned and placed into the idle pool.
    pub async fn prewarm(&self, key: &PoolKey, target_count: usize) -> usize {
        if self.inner.store.closed.load(Ordering::Acquire)
            || self.inner.store.is_over_memory_ceiling()
        {
            return 0;
        }
        let cap = target_count
            .min(self.inner.store.config.max_idle_per_key)
            .min(self.inner.store.config.max_total_idle);
        if cap == 0 {
            return 0;
        }
        let existing = self.inner.store.idle_count_for_key(key);
        let needed = cap.saturating_sub(existing);
        let shared_key = Arc::new(key.clone());
        let permits = self.permits_for_key(key);
        let rss_weight_mib = self
            .inner
            .store
            .config
            .backend_rss_weights
            .weight_for_backend(&key.backend_kind);
        let mut warmed = 0;
        for _ in 0..needed {
            if self.inner.store.closed.load(Ordering::Acquire)
                || self.inner.store.is_over_memory_ceiling()
            {
                break;
            }
            let Ok(permit) = self.inner.semaphore.clone().try_acquire_many_owned(permits) else {
                break;
            };
            match self.inner.factory.spawn(key).await {
                Ok(slot) => {
                    let now = Instant::now();
                    self.inner
                        .store
                        .metrics
                        .cold_spawns
                        .fetch_add(1, Ordering::Relaxed);
                    if slot.is_healthy() && !self.inner.store.closed.load(Ordering::Acquire) {
                        self.inner.store.push_idle(IdleSlot {
                            key: Arc::clone(&shared_key),
                            slot,
                            created_at: now,
                            idle_since: now,
                            reuses: 0,
                            rss_weight_mib,
                        });
                        warmed += 1;
                    } else {
                        self.inner
                            .store
                            .metrics
                            .evictions
                            .fetch_add(1, Ordering::Relaxed);
                        drop(slot);
                    }
                }
                Err(_) => {
                    drop(permit);
                    break;
                }
            }
            drop(permit);
        }
        warmed
    }

    /// Fire-and-forget background speculative pre-warm for `key`.
    pub fn spawn_prewarm(
        &self,
        key: PoolKey,
        target_count: usize,
    ) -> tokio::task::JoinHandle<usize> {
        let pool = self.clone();
        tokio::spawn(async move { pool.prewarm(&key, target_count).await })
    }

    /// Reap all idle slots that have exceeded `idle_ttl`, `max_slot_age`,
    /// `max_reuses`, or failed health checks. Returns the number reaped.
    pub fn reap_idle(&self) -> usize {
        self.inner.store.reap_idle()
    }

    /// Evict the coldest idle slots (outside locks) while sampled process RSS
    /// exceeds `WarmPoolConfig::max_rss_mib`. Returns the number evicted.
    pub fn reap_for_memory_pressure(&self) -> usize {
        self.inner.store.reap_for_memory_pressure()
    }

    /// Spawn a background task that periodically reaps expired idle slots and
    /// enforces the `max_rss_mib` soft memory ceiling.
    /// Automatically stops when the pool is closed or all pool handles drop.
    pub fn start_idle_reaper(&self, interval: Duration) -> tokio::task::JoinHandle<()> {
        let weak: Weak<IdleStore<F::Slot>> = Arc::downgrade(&self.inner.store);
        let tick_interval = if interval.is_zero() {
            Duration::from_millis(10)
        } else {
            interval
        };
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(tick_interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Skip immediate first tick.
            ticker.tick().await;
            loop {
                ticker.tick().await;
                let Some(store) = weak.upgrade() else {
                    break;
                };
                if store.closed.load(Ordering::Acquire) {
                    break;
                }
                store.reap_idle();
                store.reap_for_memory_pressure();
            }
        })
    }

    /// Spawn a dedicated lightweight RSS watchdog task that checks process
    /// memory pressure at `interval` (independent of the slower idle TTL
    /// reaper) and immediately evicts the coldest idle slots when RSS exceeds
    /// `WarmPoolConfig::max_rss_mib`.
    pub fn start_rss_watchdog(&self, interval: Duration) -> tokio::task::JoinHandle<()> {
        let weak: Weak<IdleStore<F::Slot>> = Arc::downgrade(&self.inner.store);
        let tick_interval = if interval.is_zero() {
            Duration::from_millis(10)
        } else {
            interval
        };
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(tick_interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                let Some(store) = weak.upgrade() else {
                    break;
                };
                if store.closed.load(Ordering::Acquire) {
                    break;
                }
                store.reap_for_memory_pressure();
            }
        })
    }

    /// Evict all idle slots for an exact `(backend_kind, profile_key)`.
    pub fn evict_key(&self, key: &PoolKey) -> usize {
        self.inner.store.evict_key(key)
    }

    /// Evict all idle slots associated with `profile_key` across all backend kinds.
    pub fn evict_profile(&self, profile_key: &str) -> usize {
        self.inner.store.evict_profile(profile_key)
    }

    /// Close the pool, wake any waiters with [`PoolError::Closed`], and drain
    /// all currently idle slots.
    pub fn close(&self) {
        self.inner.store.closed.store(true, Ordering::Release);
        self.inner.semaphore.close();
        self.inner.store.drain_all();
    }

    pub fn is_closed(&self) -> bool {
        self.inner.store.closed.load(Ordering::Acquire)
    }

    /// Lock-free atomic telemetry snapshot suitable for `DaemonResponse::Status`.
    pub fn stats(&self) -> WarmPoolStatus {
        self.inner.store.metrics.snapshot()
    }

    /// Average acquire latency in nanoseconds (for high-resolution telemetry and benchmarks).
    pub fn avg_acquire_ns(&self) -> u64 {
        self.inner.store.metrics.avg_acquire_ns()
    }

    /// Configured estimated RSS weight (MiB) for `backend_kind`.
    #[inline]
    pub fn backend_weight_mib(&self, backend_kind: &str) -> u64 {
        self.inner
            .store
            .config
            .backend_rss_weights
            .weight_for_backend(backend_kind)
    }

    /// Current total estimated RSS (MiB) across active and idle slots.
    #[inline]
    pub fn estimated_rss_mib(&self) -> u64 {
        let stats = self.stats();
        stats
            .active_estimated_rss_mib
            .saturating_add(stats.idle_estimated_rss_mib)
    }

    /// Remaining admission RSS budget (MiB) when `rss_budget_mib` is configured,
    /// or `None` when classic slot-count concurrency mode is active.
    #[inline]
    pub fn available_budget_mib(&self) -> Option<u64> {
        self.inner
            .weighted_budget_mib
            .map(|_| self.inner.semaphore.available_permits() as u64)
    }

    /// Returns `true` if a slot for `backend_kind` can currently be admitted
    /// without waiting on the concurrency / RSS-budget semaphore.
    #[inline]
    pub fn can_admit(&self, backend_kind: &str) -> bool {
        let needed = match self.inner.weighted_budget_mib {
            Some(budget) => {
                let weight = self.backend_weight_mib(backend_kind);
                u32::try_from(weight).unwrap_or(u32::MAX).min(budget).max(1) as usize
            }
            None => 1,
        };
        self.inner.semaphore.available_permits() >= needed
    }

    /// Maximum concurrent slots of `backend_kind` that this pool can hold.
    #[inline]
    pub fn max_slots_for_backend(&self, backend_kind: &str) -> usize {
        match self.inner.store.config.rss_budget_mib {
            Some(budget_mib) => self
                .inner
                .store
                .config
                .backend_rss_weights
                .max_slots_for_budget(backend_kind, budget_mib),
            None => self.inner.store.config.max_concurrency,
        }
    }

    /// Build a lightweight lock-free telemetry callback for [`crate::DaemonServer::set_warm_pool_stats`].
    pub fn stats_provider(&self) -> Arc<dyn Fn() -> WarmPoolStatus + Send + Sync> {
        let metrics = Arc::clone(&self.inner.store.metrics);
        Arc::new(move || metrics.snapshot())
    }

    /// Build a profile-eviction callback for [`crate::DaemonServer::set_warm_pool_evictor`].
    pub fn profile_evictor(&self) -> Arc<dyn Fn(&str) -> usize + Send + Sync> {
        let store = Arc::clone(&self.inner.store);
        Arc::new(move |profile_key: &str| store.evict_profile(profile_key))
    }
}
