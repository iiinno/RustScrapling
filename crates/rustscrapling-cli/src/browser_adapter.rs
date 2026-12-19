//! Bridges the low-level CDP browser to the shared tiered fetch policy.
//! The default browser Page/FrameManager abstraction is never instantiated.

#![allow(clippy::result_large_err)]

use std::path::PathBuf;
use std::sync::Arc;

use rustscrapling_browser::{
    BrowserClient, BrowserGetOptions, InitScript, LaunchOptions, LightpandaOptions, ObscuraOptions,
    PageWait, PreExtractOptions, WafChallengeVendor, WafSolveStrategy,
};
use rustscrapling_fetch::{classify_waf, clearance::is_clearance_cookie, Clearance, WafVendor};
use rustscrapling_fetch::{
    BrowserBackend, BrowserFuture, BrowserLadder, FetchError, FetchErrorKind, FetchResponse,
    FetchTier, LimitBreakRuntime, PerformedAction, PerformedActionKind,
};
use tokio::sync::Mutex;

/// Where the CDP browser comes from.
#[derive(Debug, Clone)]
enum BrowserSource {
    /// An externally managed browser; the caller owns its lifetime.
    Endpoint(String),
    /// `obscura serve`, launched and stopped by this process.
    Obscura(PathBuf),
    /// A user-installed `lightpanda serve`, launched and stopped by this process.
    Lightpanda(PathBuf),
    /// Chrome/Chromium with a private temporary profile.
    Chrome(PathBuf),
}

impl BrowserSource {
    /// The name this engine carries in a `fallback=…` note.
    fn label(&self) -> &'static str {
        match self {
            Self::Endpoint(_) => "cdp",
            Self::Obscura(_) => "obscura",
            Self::Lightpanda(_) => "lightpanda",
            Self::Chrome(_) => "chrome",
        }
    }
}

/// The engines a fetch may use, in the order they are tried.
#[derive(Debug, Clone)]
struct Lane {
    primary: BrowserSource,
    /// A second engine, tried once when the primary is refused, too thin or
    /// cannot start. Absent when one engine is all the deployment has.
    fallback: Option<BrowserSource>,
}

/// Explicit choices win in the order `--cdp-url`, `--obscura-path`,
/// `--chrome-path`, and are used alone: a caller who names an engine gets that
/// engine. Without one, a Lightpanda the deployment opted into
/// (`RUSTSCRAPLING_LIGHTPANDA_PATH`) comes first, with Chrome behind it.
/// Otherwise Obscura (`RUSTSCRAPLING_OBSCURA_PATH`, the installed
/// one or `PATH`) is preferred over a discovered Chrome/Chromium, which stays
/// as the fallback
/// browser behind [`BrowserLadder`] so a refused or unstartable Obscura page
/// still arrives.
fn lane_sources(
    chrome_path: Option<PathBuf>,
    obscura_path: Option<PathBuf>,
    endpoint: Option<String>,
) -> Option<Lane> {
    lane_for(
        chrome_path,
        obscura_path,
        endpoint,
        rustscrapling_browser::installed::discover_lightpanda_binary(None, false),
        rustscrapling_browser::installed::obscura_executable(),
        chrome_executable(),
    )
}

/// [`lane_sources`] with the environment's engines passed in, so the default
/// policy is testable without touching the deployment.
fn lane_for(
    chrome_path: Option<PathBuf>,
    obscura_path: Option<PathBuf>,
    endpoint: Option<String>,
    lightpanda: Option<PathBuf>,
    obscura: Option<PathBuf>,
    chrome: Option<PathBuf>,
) -> Option<Lane> {
    if let Some(url) = endpoint {
        return Some(Lane {
            primary: BrowserSource::Endpoint(url),
            fallback: None,
        });
    }
    if let Some(path) = obscura_path {
        return Some(Lane {
            primary: BrowserSource::Obscura(path),
            fallback: None,
        });
    }
    if let Some(path) = chrome_path {
        return Some(Lane {
            primary: BrowserSource::Chrome(path),
            fallback: None,
        });
    }
    if let Some(path) = lightpanda {
        return Some(Lane {
            primary: BrowserSource::Lightpanda(path),
            fallback: chrome.map(BrowserSource::Chrome),
        });
    }
    match (obscura, chrome) {
        (Some(primary), Some(fallback)) => Some(Lane {
            primary: BrowserSource::Obscura(primary),
            fallback: Some(BrowserSource::Chrome(fallback)),
        }),
        (Some(primary), None) => Some(Lane {
            primary: BrowserSource::Obscura(primary),
            fallback: None,
        }),
        (None, Some(primary)) => Some(Lane {
            primary: BrowserSource::Chrome(primary),
            fallback: None,
        }),
        (None, None) => None,
    }
}

/// The browser backends one CLI command uses, in the order they are tried.
///
/// The ladder decision itself lives in `rustscrapling-fetch`; this type only
/// owns the launched engines so a command can close them inside its runtime.
/// Configuration for opening a [`BrowserLane`] without long positional parameter lists.
#[derive(Clone, Default)]
pub struct BrowserLaneOptions {
    pub chrome_path: Option<PathBuf>,
    pub obscura_path: Option<PathBuf>,
    pub endpoint: Option<String>,
    pub proxy: Option<String>,
    pub init_script: Option<InitScript>,
    pub wait: PageWait,
    pub chrome_no_sandbox: bool,
    pub pre_extract: PreExtractOptions,
    pub limitbreak: Option<Arc<LimitBreakRuntime>>,
    pub fingerprint: Option<rustscrapling_fetch::FingerprintProfile>,
    pub explicit_timezone: bool,
    /// When true, do not attempt on-demand Obscura binary auto-installation
    /// if no browser is already installed (e.g. fast multi-URL `rscr research`).
    pub disable_auto_install: bool,
}

#[derive(Clone, Default)]
struct CdpBackendOptions {
    proxy: Option<String>,
    init_script: Option<InitScript>,
    wait: PageWait,
    chrome_no_sandbox: bool,
    pre_extract: PreExtractOptions,
    limitbreak: Option<Arc<LimitBreakRuntime>>,
    fingerprint: Option<rustscrapling_fetch::FingerprintProfile>,
    explicit_timezone: bool,
}

pub struct BrowserLane {
    backend: Arc<dyn BrowserBackend>,
    launched: Vec<Arc<CdpBackend>>,
    lazy_obscura: Option<Arc<AutoInstallObscuraBackend>>,
    reaper_task: std::sync::Mutex<Option<tokio::task::AbortHandle>>,
}

impl BrowserLane {
    /// Build the configured browsers. `None` means the deployment has no
    /// browser at all; callers keep their typed "browser unavailable" error.
    /// `init_script` is the already-validated upstream `init_script`: every
    /// page either engine opens runs it before the page's own scripts.
    pub fn open(
        chrome_path: Option<PathBuf>,
        obscura_path: Option<PathBuf>,
        endpoint: Option<String>,
        proxy: Option<String>,
        init_script: Option<InitScript>,
    ) -> Option<Arc<Self>> {
        Self::open_with_wait(
            chrome_path,
            obscura_path,
            endpoint,
            proxy,
            init_script,
            PageWait::default(),
        )
    }

    /// [`Self::open`] with upstream's post-load waits (`--network-idle`,
    /// `--wait`, `--wait-selector`) applied to every page either engine reads.
    pub fn open_with_wait(
        chrome_path: Option<PathBuf>,
        obscura_path: Option<PathBuf>,
        endpoint: Option<String>,
        proxy: Option<String>,
        init_script: Option<InitScript>,
        wait: PageWait,
    ) -> Option<Arc<Self>> {
        Self::open_configured(BrowserLaneOptions {
            chrome_path,
            obscura_path,
            endpoint,
            proxy,
            init_script,
            wait,
            chrome_no_sandbox: rustscrapling_browser::chrome_no_sandbox_from_env(),
            ..BrowserLaneOptions::default()
        })
    }

    /// Build the configured browsers from a structured [`BrowserLaneOptions`] record.
    pub fn open_configured(options: BrowserLaneOptions) -> Option<Arc<Self>> {
        let explicit_engine = options.chrome_path.is_some()
            || options.obscura_path.is_some()
            || options.endpoint.is_some();
        let backend_opts = CdpBackendOptions {
            proxy: options.proxy,
            init_script: options.init_script,
            wait: options.wait,
            chrome_no_sandbox: options.chrome_no_sandbox,
            pre_extract: options.pre_extract,
            limitbreak: options.limitbreak,
            fingerprint: options.fingerprint,
            explicit_timezone: options.explicit_timezone,
        };
        let Some(lane) = lane_sources(options.chrome_path, options.obscura_path, options.endpoint)
        else {
            if !explicit_engine
                && !options.disable_auto_install
                && crate::install::obscura_auto_install_allowed()
            {
                let lazy = Arc::new(AutoInstallObscuraBackend::new(backend_opts));
                return Some(Arc::new(Self {
                    backend: Arc::clone(&lazy) as Arc<dyn BrowserBackend>,
                    launched: Vec::new(),
                    lazy_obscura: Some(lazy),
                    reaper_task: std::sync::Mutex::new(None),
                }));
            }
            return None;
        };
        let primary =
            CdpBackend::with_options(lane.primary.clone(), pool_size(), backend_opts.clone());
        let mut launched = vec![Arc::clone(&primary)];
        let backend: Arc<dyn BrowserBackend> = match lane.fallback {
            Some(source) => {
                let fallback = CdpBackend::with_options(source.clone(), pool_size(), backend_opts);
                launched.push(Arc::clone(&fallback));
                let ladder = match lane.primary {
                    BrowserSource::Lightpanda(_) => BrowserLadder::with_light_primary,
                    _ => BrowserLadder::with_fallback,
                };
                ladder(primary, lane.primary.label(), fallback, source.label())
            }
            None => primary,
        };
        Some(Arc::new(Self {
            backend,
            launched,
            lazy_obscura: None,
            reaper_task: std::sync::Mutex::new(None),
        }))
    }

    /// The backend to hand to [`rustscrapling_fetch::Fetcher::with_browser`].
    pub fn backend(&self) -> Arc<dyn BrowserBackend> {
        Arc::clone(&self.backend)
    }

    /// Pre-launch the headless Cloudflare Chrome instance and its default tab
    /// in the background so the first cold Cloudflare fetch skips process
    /// startup and tab setup (D-059).
    pub fn warm_up_cloudflare(&self) {
        for backend in &self.launched {
            backend.warm_up_chrome();
        }
    }

    /// Cumulative `(browsers_closed_idle, browser_idle_relaunches)` across all
    /// engines in this lane (#109).
    pub fn idle_stats(&self) -> (u64, u64) {
        self.launched
            .iter()
            .fold((0, 0), |(closed, relaunched), b| {
                let (c, r) = b.idle_stats();
                (closed.saturating_add(c), relaunched.saturating_add(r))
            })
    }

    /// Close any idle browsers across all engines in this lane (#109).
    pub async fn reap_idle(&self) -> usize {
        let mut closed = 0;
        for backend in &self.launched {
            closed += backend.reap_idle().await;
        }
        closed
    }

    /// Start a background task that periodically closes idle browsers so a
    /// long-lived daemon returns to HTTP-level RSS when browsers are unused (#109).
    pub fn start_idle_reaper(self: &Arc<Self>) {
        let min_timeout = self.launched.iter().filter_map(|b| b.idle_timeout()).min();
        let Some(min_timeout) = min_timeout else {
            return;
        };
        let period = (min_timeout / 2)
            .max(std::time::Duration::from_secs(1))
            .min(std::time::Duration::from_secs(10));
        let lane = Arc::clone(self);
        let task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(period);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                let _ = lane.reap_idle().await;
            }
        });
        if let Some(prev) = self
            .reaper_task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(task.abort_handle())
        {
            prev.abort();
        }
    }

    /// Close every browser this lane launched, inside the runtime that owns it.
    pub async fn shutdown(&self) {
        if let Some(handle) = self
            .reaper_task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            handle.abort();
        }
        for backend in &self.launched {
            backend.shutdown().await;
        }
        if let Some(lazy) = &self.lazy_obscura {
            lazy.shutdown().await;
        }
    }
}

pub struct CdpBackend {
    source: BrowserSource,
    /// `RUSTSCRAPLING_PUBLIC_ONLY`: launched browsers egress through the D-027
    /// guard, and an attached browser (`--cdp-url`) is refused (D-042).
    public_only: bool,
    proxy: Option<String>,
    /// Upstream `init_script`, applied to every page either engine opens.
    init_script: Option<InitScript>,
    /// Upstream post-load waits for every page this engine reads.
    wait: PageWait,
    /// Explicit opt-in to Chrome `--no-sandbox` (off by default; Issue #148).
    chrome_no_sandbox: bool,
    /// Pre-extraction interaction policy (#133).
    pre_extract: PreExtractOptions,
    /// Optional LimitBreak runtime for per-URL playbook consent/expand/scroll selectors (#133).
    limitbreak: Option<Arc<LimitBreakRuntime>>,
    /// Resolved geo-locale fingerprint aligned with the HTTP tier (#137).
    fingerprint: Option<rustscrapling_fetch::FingerprintProfile>,
    /// True when the caller explicitly requested `--timezone` (so engines that
    /// cannot honour `Emulation.setTimezoneOverride`, like Obscura v0.2.7,
    /// report the error honestly rather than silently skipping it).
    explicit_timezone: bool,
    /// Headless browsers, each with its own process, guard and serialized
    /// default page; requests run in parallel across them (#41). They are
    /// launched only when that many requests overlap.
    headless: Vec<Mutex<BrowserSlot>>,
    /// Bounds the requests holding a headless browser to the pool size.
    headless_permits: tokio::sync::Semaphore,
    /// Set while background pre-warming holds `headless[0]`, so an arriving
    /// request awaits that slot instead of spawning a duplicate Chrome.
    warming: std::sync::atomic::AtomicBool,
    warmup_task: std::sync::Mutex<Option<tokio::task::AbortHandle>>,
    /// Memory (bytes) above which a browser is replaced (#43).
    recycle_bytes: std::sync::atomic::AtomicU64,
    /// Idle duration (ms) after which an unused browser is closed (#109); 0 disables.
    idle_timeout_ms: std::sync::atomic::AtomicU64,
    /// [`Self::idle_timeout_ms`] for the headed window (D-066).
    headed_idle_timeout_ms: std::sync::atomic::AtomicU64,
    idle_closed: std::sync::atomic::AtomicU64,
    idle_relaunched: std::sync::atomic::AtomicU64,
    headed: Mutex<BrowserSlot>,
}

struct BrowserSlot {
    client: Option<BrowserClient>,
    last_used: std::time::Instant,
    evicted_idle: bool,
}

impl BrowserSlot {
    fn empty() -> Self {
        Self {
            client: None,
            last_used: std::time::Instant::now(),
            evicted_idle: false,
        }
    }
}

/// A browser held for one request: its slot stays locked, and the pool permit
/// taken, until the lease drops.
struct BrowserLease<'a> {
    browser: tokio::sync::MutexGuard<'a, BrowserSlot>,
    _permit: Option<tokio::sync::SemaphorePermit<'a>>,
}

impl Drop for BrowserLease<'_> {
    fn drop(&mut self) {
        self.browser.last_used = std::time::Instant::now();
    }
}

impl std::ops::Deref for BrowserLease<'_> {
    type Target = Option<BrowserClient>;
    fn deref(&self) -> &Self::Target {
        &self.browser.client
    }
}

/// Processes per engine in the headless pool. One browser serializes its
/// requests on one tab, and keeping one process (with its own guard, D-042)
/// per concurrent request is what keeps a refusal attributed to the request
/// that caused it. `RUSTSCRAPLING_BROWSER_POOL` (1..=8) overrides the default.
fn pool_size() -> usize {
    std::env::var("RUSTSCRAPLING_BROWSER_POOL")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|size| (1..=MAX_BROWSER_POOL).contains(size))
        .unwrap_or_else(|| DEFAULT_POOL.load(std::sync::atomic::Ordering::Relaxed))
}

const MAX_BROWSER_POOL: usize = 8;
static DEFAULT_POOL: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);

/// Set the pool size used when `RUSTSCRAPLING_BROWSER_POOL` is unset. A
/// one-shot command keeps one browser; the daemon serves overlapping
/// requests and raises it.
pub fn set_default_pool_size(size: usize) {
    DEFAULT_POOL.store(
        size.clamp(1, MAX_BROWSER_POOL),
        std::sync::atomic::Ordering::Relaxed,
    );
}

impl CdpBackend {
    #[cfg(test)]
    fn with_pool(
        source: BrowserSource,
        proxy: Option<String>,
        init_script: Option<InitScript>,
        wait: PageWait,
        fingerprint: Option<rustscrapling_fetch::FingerprintProfile>,
        explicit_timezone: bool,
        size: usize,
    ) -> Arc<Self> {
        Self::with_options(
            source,
            size,
            CdpBackendOptions {
                proxy,
                init_script,
                wait,
                fingerprint,
                explicit_timezone,
                ..CdpBackendOptions::default()
            },
        )
    }

    fn with_options(source: BrowserSource, size: usize, options: CdpBackendOptions) -> Arc<Self> {
        let idle_ms = idle_timeout_ms_for(&source, DEFAULT_IDLE_TIMEOUT_SECS);
        let headed_idle_ms = idle_timeout_ms_for(&source, DEFAULT_HEADED_IDLE_TIMEOUT_SECS);
        Arc::new(Self {
            source,
            public_only: crate::policy::public_only(),
            proxy: options.proxy,
            init_script: options.init_script,
            wait: options.wait,
            chrome_no_sandbox: options.chrome_no_sandbox,
            pre_extract: options.pre_extract,
            limitbreak: options.limitbreak,
            fingerprint: options.fingerprint,
            explicit_timezone: options.explicit_timezone,
            headless: (0..size)
                .map(|_| Mutex::new(BrowserSlot::empty()))
                .collect(),
            headless_permits: tokio::sync::Semaphore::new(size),
            warming: std::sync::atomic::AtomicBool::new(false),
            warmup_task: std::sync::Mutex::new(None),
            recycle_bytes: std::sync::atomic::AtomicU64::new(recycle_threshold()),
            idle_timeout_ms: std::sync::atomic::AtomicU64::new(idle_ms),
            headed_idle_timeout_ms: std::sync::atomic::AtomicU64::new(headed_idle_ms),
            idle_closed: std::sync::atomic::AtomicU64::new(0),
            idle_relaunched: std::sync::atomic::AtomicU64::new(0),
            headed: Mutex::new(BrowserSlot::empty()),
        })
    }

    /// Launch slot 0 and configure its default tab asynchronously when this
    /// backend is Chrome. Failures are ignored so a later request retries and
    /// surfaces the typed `BrowserUnavailable` error.
    fn warm_up_chrome(self: &Arc<Self>) {
        if !matches!(self.source, BrowserSource::Chrome(_)) || self.headless.is_empty() {
            return;
        }
        if self
            .warming
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_err()
        {
            return;
        }
        struct ResetWarming(Arc<CdpBackend>);
        impl Drop for ResetWarming {
            fn drop(&mut self) {
                self.0
                    .warming
                    .store(false, std::sync::atomic::Ordering::Release);
            }
        }
        let backend = Arc::clone(self);
        let task = tokio::spawn(async move {
            let _reset = ResetWarming(Arc::clone(&backend));
            let guard = backend.headless[0].lock().await;
            if let Ok(mut guard) = backend.ensure_browser(guard, false).await {
                if let Some(client) = guard.client.as_ref() {
                    let options = backend.get_options(false, DEFAULT_NAVIGATION_TIMEOUT);
                    let _ = client
                        .prepare_default_page(options.capture_network, options.settings.as_ref())
                        .await;
                }
                guard.last_used = std::time::Instant::now();
            }
        });
        *self
            .warmup_task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(task.abort_handle());
    }

    /// Close every browser this backend launched, inside the runtime that owns
    /// it. Relying on `Drop` at process exit left throwaway profiles behind,
    /// because the drop runs after the runtime and its child handles are gone.
    pub async fn shutdown(&self) {
        if let Some(handle) = self
            .warmup_task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            handle.abort();
        }
        for slot in self.headless.iter().chain([&self.headed]) {
            if let Ok(mut guard) =
                tokio::time::timeout(std::time::Duration::from_secs(2), slot.lock()).await
            {
                if let Some(client) = guard.client.take() {
                    let _ = client.shutdown().await;
                }
            }
        }
    }

    /// The shortest idle timeout in force, which sets the reaper's period.
    fn idle_timeout(&self) -> Option<std::time::Duration> {
        [&self.idle_timeout_ms, &self.headed_idle_timeout_ms]
            .into_iter()
            .filter_map(idle_duration)
            .min()
    }

    pub fn idle_stats(&self) -> (u64, u64) {
        (
            self.idle_closed.load(std::sync::atomic::Ordering::Relaxed),
            self.idle_relaunched
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// Close any browser slot that has been idle longer than `idle_timeout` (#109).
    /// Uses `try_lock` so active requests are never blocked.
    pub async fn reap_idle(&self) -> usize {
        let mut to_shutdown = Vec::new();
        let headless = self
            .headless
            .iter()
            .map(|slot| (slot, &self.idle_timeout_ms));
        for (slot, timeout) in headless.chain([(&self.headed, &self.headed_idle_timeout_ms)]) {
            let Some(timeout) = idle_duration(timeout) else {
                continue;
            };
            if let Ok(mut guard) = slot.try_lock() {
                if guard.client.is_some() && guard.last_used.elapsed() >= timeout {
                    if let Some(client) = guard.client.take() {
                        guard.evicted_idle = true;
                        to_shutdown.push(client);
                    }
                }
            }
        }
        let closed = to_shutdown.len();
        for client in to_shutdown {
            let _ = client.shutdown().await;
        }
        if closed > 0 {
            self.idle_closed
                .fetch_add(closed as u64, std::sync::atomic::Ordering::Relaxed);
        }
        closed
    }

    /// Take a browser for one request. A headed window is a single slot; a
    /// headless request takes a pool permit, then a free slot, preferring one
    /// whose browser is already running so no process starts needlessly.
    async fn lease(&self, headed: bool) -> Result<BrowserLease<'_>, FetchError> {
        if headed {
            return Ok(BrowserLease {
                browser: self.ensure_browser(self.headed.lock().await, true).await?,
                _permit: None,
            });
        }
        let permit = self
            .headless_permits
            .acquire()
            .await
            .map_err(|_| failed("browser pool closed"))?;
        // With the permit held, at least one slot is free.
        let mut free = None;
        let mut free_index = None;
        let mut found_running = false;
        for (idx, slot) in self.headless.iter().enumerate() {
            if let Ok(guard) = slot.try_lock() {
                if guard.client.is_some() {
                    free = Some(guard);
                    free_index = Some(idx);
                    found_running = true;
                    break;
                }
                if free.is_none() {
                    free = Some(guard);
                    free_index = Some(idx);
                }
            }
        }
        // If no slot is already warm and slot 0 is mid-warmup (or just
        // finished warming right after its `try_lock` missed), claim slot 0
        // instead of launching a duplicate Chrome in slot 1.
        let guard = if !found_running && !self.headless.is_empty() && free_index != Some(0) {
            if self
                .warming
                .swap(false, std::sync::atomic::Ordering::AcqRel)
            {
                drop(free);
                self.headless[0].lock().await
            } else if let Ok(slot0) = self.headless[0].try_lock() {
                match free {
                    Some(free) if slot0.client.is_none() => {
                        drop(slot0);
                        free
                    }
                    free => {
                        drop(free);
                        slot0
                    }
                }
            } else if let Some(guard) = free {
                guard
            } else {
                self.headless[0].lock().await
            }
        } else if let Some(guard) = free {
            guard
        } else if !self.headless.is_empty() {
            self.headless[0].lock().await
        } else {
            return Err(failed("no free browser despite a pool permit"));
        };
        Ok(BrowserLease {
            browser: self.ensure_browser(guard, false).await?,
            _permit: Some(permit),
        })
    }

    async fn ensure_browser<'a>(
        &self,
        mut guard: tokio::sync::MutexGuard<'a, BrowserSlot>,
        headed: bool,
    ) -> Result<tokio::sync::MutexGuard<'a, BrowserSlot>, FetchError> {
        // A browser that died (crash, OOM kill) stays dead: without this a
        // long-lived daemon failed every later browser request until restart.
        // The dead client is shut down first so its throwaway profile goes.
        if guard
            .client
            .as_ref()
            .is_some_and(BrowserClient::is_disconnected)
        {
            if let Some(dead) = guard.client.take() {
                let _ = dead.shutdown().await;
            }
        }
        // A long-lived browser keeps the memory of heavy pages it no longer
        // shows (#43). The slot is locked, so no request is on this browser;
        // it is replaced before the next one instead of growing until the
        // OOM killer takes the daemon's whole pool.
        if guard
            .client
            .as_ref()
            .and_then(BrowserClient::process_id)
            .and_then(process_tree_rss)
            .is_some_and(|rss| {
                rss > self
                    .recycle_bytes
                    .load(std::sync::atomic::Ordering::Relaxed)
            })
        {
            if let Some(grown) = guard.client.take() {
                let _ = grown.shutdown().await;
            }
        }
        if guard.client.is_none() {
            let client = match &self.source {
                BrowserSource::Endpoint(_) if self.public_only => {
                    // The guard is installed at launch; a browser someone else
                    // started egresses on its own.
                    return Err(public_only_refusal(
                        "an attached browser (--cdp-url) cannot be held to public destinations",
                    ));
                }
                BrowserSource::Endpoint(url) => BrowserClient::connect(url)
                    .await
                    .map(|client| client.with_init_script(self.init_script.clone())),
                BrowserSource::Obscura(path) => {
                    if headed {
                        // Obscura has no visible window; a second launch would
                        // only repeat the headless attempt.
                        return Err(failed("Obscura has no headed mode"));
                    }
                    let mut launch = ObscuraOptions::new(path);
                    launch.proxy = self.proxy.clone();
                    launch.init_script = self.init_script.clone();
                    if self.public_only {
                        launch.net_guard = Some(public_net_guard());
                    }
                    BrowserClient::launch_obscura(launch).await
                }
                BrowserSource::Lightpanda(path) => {
                    if headed {
                        return Err(failed("Lightpanda has no headed mode")
                            .with_kind(FetchErrorKind::BrowserUnavailable));
                    }
                    let mut launch = LightpandaOptions::new(path);
                    launch.proxy = self.proxy.clone();
                    launch.init_script = self.init_script.clone();
                    if self.public_only {
                        launch.net_guard = Some(public_net_guard());
                    }
                    BrowserClient::launch_lightpanda(launch).await
                }
                BrowserSource::Chrome(path) => {
                    let mut launch = LaunchOptions::new(path);
                    launch.headless = !headed;
                    launch.no_sandbox = self.chrome_no_sandbox;
                    launch.proxy = self.proxy.clone();
                    launch.extra_args = rustscrapling_browser::upstream_launch_args(!headed);
                    launch.init_script = self.init_script.clone();
                    if self.public_only {
                        launch.net_guard = Some(public_net_guard());
                    }
                    BrowserClient::launch(launch).await
                }
            }
            .map_err(|e| match e {
                rustscrapling_browser::BrowserError::SandboxUnavailable(message) => {
                    FetchError::new(
                        FetchErrorKind::BrowserSandboxUnavailable,
                        format!("Could not initialize CDP browser: {message}"),
                        rustscrapling_browser::CHROME_SANDBOX_HINT,
                    )
                }
                // An engine that cannot start is the one failure the ladder
                // hands to the other engine (D-041).
                e => failed(&format!("Could not initialize CDP browser: {e}"))
                    .with_kind(FetchErrorKind::BrowserUnavailable),
            })?;
            if guard.evicted_idle {
                guard.evicted_idle = false;
                self.idle_relaunched
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            guard.client = Some(client);
        }
        guard.last_used = std::time::Instant::now();
        Ok(guard)
    }
}

/// Memory above which a browser is replaced between requests.
/// `RUSTSCRAPLING_BROWSER_RECYCLE_MB` overrides the default.
fn recycle_threshold() -> u64 {
    std::env::var("RUSTSCRAPLING_BROWSER_RECYCLE_MB")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|&mb| mb >= 128)
        .unwrap_or(DEFAULT_RECYCLE_MB)
        * 1024
        * 1024
}

const DEFAULT_RECYCLE_MB: u64 = 768;
const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 60;
/// A headed window is the last resort of one fetch and holds 350-450 MiB, so
/// it is kept only for a follow-up on the same site (D-066).
const DEFAULT_HEADED_IDLE_TIMEOUT_SECS: u64 = 15;

fn idle_duration(ms: &std::sync::atomic::AtomicU64) -> Option<std::time::Duration> {
    let ms = ms.load(std::sync::atomic::Ordering::Relaxed);
    (ms > 0).then(|| std::time::Duration::from_millis(ms))
}

/// Per-engine idle timeout (ms) before closing an unused browser (#109).
/// Supports `RUSTSCRAPLING_CHROME_IDLE_SECS` / `RUSTSCRAPLING_OBSCURA_IDLE_SECS`
/// falling back to `RUSTSCRAPLING_BROWSER_IDLE_SECS` (0 disables idle reaping),
/// then to `default_secs`.
fn idle_timeout_ms_for(source: &BrowserSource, default_secs: u64) -> u64 {
    let specific_key = match source {
        BrowserSource::Chrome(_) => Some("RUSTSCRAPLING_CHROME_IDLE_SECS"),
        BrowserSource::Obscura(_) => Some("RUSTSCRAPLING_OBSCURA_IDLE_SECS"),
        BrowserSource::Lightpanda(_) => Some("RUSTSCRAPLING_LIGHTPANDA_IDLE_SECS"),
        BrowserSource::Endpoint(_) => None,
    };
    let specific = specific_key.and_then(|k| {
        std::env::var(k)
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
    });
    let general = std::env::var("RUSTSCRAPLING_BROWSER_IDLE_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok());
    specific
        .or(general)
        .unwrap_or(default_secs)
        .saturating_mul(1000)
}

/// Memory of a process and all its descendants (Chrome's renderers, Obscura's
/// workers), in bytes. Linux only; elsewhere nothing is recycled.
fn process_tree_rss(root: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let mut parents = Vec::new();
        for entry in std::fs::read_dir("/proc").ok()?.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            // `stat` is "pid (comm) state ppid ...": the comm may hold spaces.
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                continue;
            };
            let Some(ppid) = stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().nth(1))
                .and_then(|ppid| ppid.parse::<u32>().ok())
            else {
                continue;
            };
            parents.push((pid, ppid));
        }
        let mut tree = vec![root];
        let mut index = 0;
        while index < tree.len() {
            let parent = tree[index];
            tree.extend(
                parents
                    .iter()
                    .filter(|(_, ppid)| *ppid == parent)
                    .map(|(pid, _)| *pid),
            );
            index += 1;
        }
        Some(tree.iter().map(|&pid| process_memory(pid)).sum())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = root;
        None
    }
}

/// One process's proportional set size: Chrome's processes share most of
/// their pages, so summing resident sizes counted them three times over
/// (750 MB resident against 246 MB proportional for one browser). Resident
/// size is the fallback where `smaps_rollup` cannot be read.
#[cfg(target_os = "linux")]
fn process_memory(pid: u32) -> u64 {
    let proportional = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup"))
        .ok()
        .and_then(|rollup| {
            rollup
                .lines()
                .find_map(|line| line.strip_prefix("Pss:"))
                .and_then(|kb| kb.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
        });
    proportional.map(|kb| kb * 1024).unwrap_or_else(|| {
        std::fs::read_to_string(format!("/proc/{pid}/statm"))
            .ok()
            .and_then(|statm| statm.split_whitespace().nth(1)?.parse::<u64>().ok())
            .map(|pages| pages * 4096)
            .unwrap_or(0)
    })
}

/// The HTTP layer's own classification, so the browser guard and the HTTP
/// client cannot disagree about what is internal (as in the MCP server).
struct InternalAddresses;

impl rustscrapling_browser::AddressPolicy for InternalAddresses {
    fn is_internal(&self, address: std::net::IpAddr) -> bool {
        rustscrapling_http::is_internal_address(address)
    }
}

fn public_net_guard() -> rustscrapling_browser::NetGuard {
    rustscrapling_browser::NetGuard::new(Arc::new(InternalAddresses))
}

/// A refusal under `RUSTSCRAPLING_PUBLIC_ONLY`. It is a policy answer, not a
/// page defect, so no other tier or engine retries it.
fn public_only_refusal(detail: &str) -> FetchError {
    FetchError::new(
        FetchErrorKind::InvalidRequest,
        format!("RUSTSCRAPLING_PUBLIC_ONLY: {detail}"),
        "Only public destinations are fetched while RUSTSCRAPLING_PUBLIC_ONLY is set",
    )
}

fn failed(message: &str) -> FetchError {
    FetchError::new(
        FetchErrorKind::Browser,
        message,
        "Check --obscura-path, --chrome-path, --cdp-url, proxy, and browser permissions",
    )
}

impl CdpBackend {
    /// Build CDP fetch options using the caller's remaining deadline budget
    /// (#147), instead of a hardcoded 30 s cap.
    fn get_options(
        &self,
        headed: bool,
        navigation_timeout: std::time::Duration,
    ) -> BrowserGetOptions {
        self.get_options_for_url(None, headed, navigation_timeout)
    }

    fn get_options_for_url(
        &self,
        url: Option<&str>,
        headed: bool,
        navigation_timeout: std::time::Duration,
    ) -> BrowserGetOptions {
        let settings = match self.source {
            BrowserSource::Endpoint(_) => None,
            BrowserSource::Obscura(_) => {
                let (locale, accept_language, timezone_id) = match &self.fingerprint {
                    Some(fp) => (
                        Some(fp.locale.clone()),
                        Some(fp.accept_language.clone()),
                        // Obscura v0.2.7 ignores Emulation.setTimezoneOverride;
                        // only forward timezone_id when explicitly requested so
                        // auto-derived timezones do not fail Obscura launches.
                        self.explicit_timezone.then(|| fp.timezone.clone()),
                    ),
                    None => (None, None, None),
                };
                Some(rustscrapling_browser::PageSettings {
                    headless: !headed,
                    viewport: Some((1920, 1080)),
                    locale,
                    timezone_id,
                    accept_language,
                    ..Default::default()
                })
            }
            // Same page settings as Chrome, except the headless agent rename:
            // Lightpanda keeps its own name in the User-Agent.
            BrowserSource::Chrome(_) | BrowserSource::Lightpanda(_) => {
                let (locale, accept_language, timezone_id) = match &self.fingerprint {
                    Some(fp) => (
                        Some(fp.locale.clone()),
                        Some(fp.accept_language.clone()),
                        Some(fp.timezone.clone()),
                    ),
                    None => (None, None, None),
                };
                Some(rustscrapling_browser::PageSettings {
                    headless: !headed && !matches!(self.source, BrowserSource::Lightpanda(_)),
                    viewport: Some((1920, 1080)),
                    locale,
                    timezone_id,
                    accept_language,
                    ..Default::default()
                })
            }
        };
        let mut wait = self.wait.clone();
        let mut pre_extract = self.pre_extract.clone();
        if let (Some(url), Some(lb)) = (url, self.limitbreak.as_deref()) {
            if let Some(pb) = lb.match_playbook_url(url) {
                if wait.wait_selector.is_none() {
                    wait.wait_selector = pb.spec.wait_selector.clone();
                }
                if pre_extract.consent_selectors.is_empty() && !pb.spec.consent_selectors.is_empty()
                {
                    pre_extract.consent_selectors = pb.spec.consent_selectors.clone();
                }
                if pre_extract.expand_selectors.is_empty() && !pb.spec.expand_selectors.is_empty() {
                    pre_extract.expand_selectors = pb.spec.expand_selectors.clone();
                }
                if let Some(scroll) = &pb.spec.scroll {
                    if pre_extract.scroll_selector.is_none() {
                        pre_extract.scroll_selector = scroll.selector.clone();
                    }
                    if let Some(max_steps) = scroll.max_steps {
                        pre_extract.max_scroll_steps = max_steps.min(10);
                    }
                    if let Some(settle_ms) = scroll.settle_ms {
                        pre_extract.scroll_settle_ms = settle_ms.min(5_000);
                    }
                }
            }
        }
        BrowserGetOptions {
            navigation_timeout,
            capture_network: true,
            capture_network_bodies: false,
            settings,
            referrer: Some("https://www.google.com/".into()),
            max_recorded_requests: rustscrapling_browser::UPSTREAM_MAX_RECORDED_REQUESTS,
            wait,
            resource_filter: rustscrapling_browser::SmartResourceFilter::default(),
            pre_extract,
        }
    }

    async fn fetch_with_waf(
        &self,
        url: &str,
        headed: bool,
        waf_vendor: Option<WafVendor>,
        timeout: std::time::Duration,
    ) -> Result<FetchResponse, FetchError> {
        let browser = self.lease(headed).await?;
        let client = browser.as_ref().expect("initialized browser");
        let options = self.get_options_for_url(Some(url), headed, timeout);
        let solve_budget_ms = (timeout.as_secs_f64() * 1000.0).max(1.0);
        let fetched = match self.source {
            // Obscura and Lightpanda cannot clear WAF challenges; the page goes
            // back as it is, and the ladder routes WAF challenges to Chrome.
            BrowserSource::Obscura(_) | BrowserSource::Lightpanda(_) => {
                client.get(url, options).await
            }
            // Chrome runs the per-vendor WAF strategy on the same navigation
            // (D-041, D-061).
            BrowserSource::Chrome(_) | BrowserSource::Endpoint(_) => match waf_vendor {
                Some(vendor) => {
                    let (browser_vendor, strategy) = browser_waf_config(vendor);
                    let timeout_ms =
                        (strategy.challenge_settle_timeout_ms as f64).min(solve_budget_ms);
                    client
                        .get_solving_waf(url, options, browser_vendor, strategy, timeout_ms)
                        .await
                }
                None => {
                    client
                        .get_solving_cloudflare(url, options, solve_budget_ms)
                        .await
                }
            },
        };
        let fetched = match fetched {
            Ok(response) => Ok(response),
            Err(error) if is_redirect_loop_error(&error.to_string()) => {
                if let Some(retry_url) = canonical_redirect_retry_url(url) {
                    let retry_options = self.get_options_for_url(Some(&retry_url), headed, timeout);
                    match self.source {
                        BrowserSource::Obscura(_) | BrowserSource::Lightpanda(_) => {
                            client.get(&retry_url, retry_options).await
                        }
                        BrowserSource::Chrome(_) | BrowserSource::Endpoint(_) => match waf_vendor {
                            Some(vendor) => {
                                let (browser_vendor, strategy) = browser_waf_config(vendor);
                                let timeout_ms = (strategy.challenge_settle_timeout_ms as f64)
                                    .min(solve_budget_ms);
                                client
                                    .get_solving_waf(
                                        &retry_url,
                                        retry_options,
                                        browser_vendor,
                                        strategy,
                                        timeout_ms,
                                    )
                                    .await
                            }
                            None => {
                                client
                                    .get_solving_cloudflare(
                                        &retry_url,
                                        retry_options,
                                        solve_budget_ms,
                                    )
                                    .await
                            }
                        },
                    }
                } else {
                    Err(error)
                }
            }
            Err(error) => Err(error),
        };
        // The guard refused a destination this page reached for (a
        // redirect hop, a subresource, a script's request): the fetch is
        // refused as a whole, as the MCP server does (D-027).
        let refused = client.take_blocked_destinations();
        if !refused.is_empty() {
            return Err(public_only_refusal(&format!(
                "refused internal destinations: {}",
                refused.join(", ")
            )));
        }
        let response = match fetched {
            Ok(response) => response,
            Err(error) => return Err(classify_cdp_error(client, url, waf_vendor, error).await),
        };
        let (status, headers_vec, body_bytes) = verify_browser_response(
            &self.source,
            response.status,
            response.headers,
            response.body,
        )?;
        // Managed browser instances launched here hand over any recognized
        // WAF clearance cookies they hold for the page, for the fetcher to
        // replay over HTTP (D-049, #130). An attached browser (`--cdp-url`)
        // is the user's own: nothing is taken from it.
        let clearance = if matches!(
            self.source,
            BrowserSource::Chrome(_) | BrowserSource::Obscura(_) | BrowserSource::Lightpanda(_)
        ) && response.blocked.is_none()
            && (200..300).contains(&status)
        {
            browser_clearance(client, &response.final_url, self.proxy.as_deref()).await
        } else {
            None
        };
        let tier = if headed {
            FetchTier::Headed
        } else {
            FetchTier::Browser
        };
        finalize_browser_response(
            status,
            response.final_url,
            headers_vec,
            body_bytes,
            tier,
            response.js_exceptions,
            response.actions,
            clearance,
            self.fingerprint.as_ref(),
        )
    }
}

type VerifiedBrowserResponse = (u16, Vec<(String, String)>, Vec<u8>);

fn verify_browser_response(
    source: &BrowserSource,
    status: Option<u16>,
    headers: std::collections::BTreeMap<String, String>,
    body: String,
) -> Result<VerifiedBrowserResponse, FetchError> {
    let headers_vec: Vec<(String, String)> = headers.into_iter().collect();
    let body_bytes = body.into_bytes();
    let status = match status {
        Some(status) => status,
        None => {
            if let Some(vendor) =
                rustscrapling_fetch::classify_waf_mid_response(None, &headers_vec, &body_bytes)
            {
                return Err(waf_blocked_error(
                    vendor,
                    None,
                    "CDP did not supply an HTTP status before WAF challenge",
                ));
            }
            return Err(FetchError::new(
                FetchErrorKind::Transport,
                "CDP did not supply an HTTP status for this navigation",
                "Enable network capture or inspect the page",
            ));
        }
    };
    // Strictly verify rendered content after Chrome finishes (#129): if
    // the rendered page still matches a WAF block/challenge, never hand it
    // back as a successful fetch.
    if matches!(
        source,
        BrowserSource::Chrome(_) | BrowserSource::Endpoint(_)
    ) {
        if let Some(still_waf) = classify_waf(status, &headers_vec, &body_bytes) {
            return Err(FetchError::new(
                FetchErrorKind::Blocked,
                format!("Source refused the request after Chrome strategy (WAF: {still_waf})"),
                "WAF challenge remained unresolved after Chrome escalation; verify manually",
            )
            .with_status(status)
            .with_waf_vendor(still_waf));
        }
    }
    Ok((status, headers_vec, body_bytes))
}

#[allow(clippy::too_many_arguments)]
fn finalize_browser_response(
    status: u16,
    final_url: String,
    headers_vec: Vec<(String, String)>,
    body_bytes: Vec<u8>,
    tier: FetchTier,
    js_exceptions: Vec<String>,
    actions: Vec<rustscrapling_browser::PerformedAction>,
    clearance: Option<Clearance>,
    fingerprint: Option<&rustscrapling_fetch::FingerprintProfile>,
) -> Result<FetchResponse, FetchError> {
    // If CDP captured uncaught JS exceptions and the rendered page is
    // empty, error-only, or thin, classify as `RenderFailed` so
    // `BrowserLadder` can escalate to Chrome with the exception detail.
    if (200..300).contains(&status) && !js_exceptions.is_empty() {
        let input = rustscrapling_fetch::ContentInput::new(
            status,
            &headers_vec,
            &body_bytes,
            tier,
            &final_url,
        );
        let unusable_or_thin = matches!(
            input.defect().map(|e| e.kind),
            Some(FetchErrorKind::Empty | FetchErrorKind::RenderFailed)
        ) || !input.warnings().is_empty();
        if unusable_or_thin {
            return Err(FetchError::new(
                FetchErrorKind::RenderFailed,
                format!(
                    "Browser render failed with uncaught exception: {}",
                    js_exceptions[0]
                ),
                "Retry with another browser engine or inspect page JS errors",
            )
            .with_status(status));
        }
    }
    // A page that is still a challenge or a refusal is returned with
    // its status; the fetch policy judges it (`content_defect`).
    Ok(
        FetchResponse::new(status, final_url, headers_vec, body_bytes, tier)
            .with_protocol("CDP")
            .with_actions(
                actions
                    .into_iter()
                    .map(|a| PerformedAction {
                        kind: match a.kind {
                            rustscrapling_browser::PerformedActionKind::Consent => {
                                PerformedActionKind::Consent
                            }
                            rustscrapling_browser::PerformedActionKind::Expand => {
                                PerformedActionKind::Expand
                            }
                            rustscrapling_browser::PerformedActionKind::Scroll => {
                                PerformedActionKind::Scroll
                            }
                        },
                        target: a.target,
                    })
                    .collect(),
            )
            .with_clearance(clearance)
            .with_fingerprint(fingerprint.map(|fp| fp.metadata())),
    )
}

impl BrowserBackend for CdpBackend {
    fn fetch<'a>(&'a self, url: &'a str, headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.fetch_with_waf(url, headed, None, DEFAULT_NAVIGATION_TIMEOUT)
                .await
        })
    }

    fn fetch_with_timeout<'a>(
        &'a self,
        url: &'a str,
        headed: bool,
        timeout: std::time::Duration,
    ) -> BrowserFuture<'a> {
        Box::pin(async move { self.fetch_with_waf(url, headed, None, timeout).await })
    }

    fn fetch_cloudflare<'a>(&'a self, url: &'a str, headed: bool) -> BrowserFuture<'a> {
        self.fetch_waf(url, headed, WafVendor::Cloudflare)
    }

    fn fetch_cloudflare_with_timeout<'a>(
        &'a self,
        url: &'a str,
        headed: bool,
        timeout: std::time::Duration,
    ) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.fetch_with_waf(url, headed, Some(WafVendor::Cloudflare), timeout)
                .await
        })
    }

    fn fetch_waf<'a>(&'a self, url: &'a str, headed: bool, vendor: WafVendor) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.fetch_with_waf(url, headed, Some(vendor), DEFAULT_NAVIGATION_TIMEOUT)
                .await
        })
    }

    fn fetch_waf_with_timeout<'a>(
        &'a self,
        url: &'a str,
        headed: bool,
        vendor: WafVendor,
        timeout: std::time::Duration,
    ) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.fetch_with_waf(url, headed, Some(vendor), timeout)
                .await
        })
    }
}

/// Lazy browser backend that auto-installs Obscura on first browser-tier use
type CachedObscuraBackend = Option<Result<Arc<CdpBackend>, (String, &'static str)>>;

/// when permitted by policy (Issue #379). Never auto-installs Chrome for Testing.
struct AutoInstallObscuraBackend {
    options: CdpBackendOptions,
    inner: Mutex<CachedObscuraBackend>,
}

impl AutoInstallObscuraBackend {
    fn new(options: CdpBackendOptions) -> Self {
        Self {
            options,
            inner: Mutex::new(None),
        }
    }

    async fn ensure_backend(&self) -> Result<Arc<CdpBackend>, FetchError> {
        let mut guard = self.inner.lock().await;
        if let Some(existing) = guard.as_ref() {
            return match existing {
                Ok(backend) => Ok(Arc::clone(backend)),
                Err((msg, hint)) => Err(FetchError::new(
                    FetchErrorKind::BrowserUnavailable,
                    msg.clone(),
                    *hint,
                )),
            };
        }
        let executable = match rustscrapling_browser::installed::obscura_executable() {
            Some(exe) => exe,
            None => match crate::install::auto_install_obscura().await {
                Ok(exe) => exe,
                Err((msg, hint)) => {
                    *guard = Some(Err((msg.clone(), hint)));
                    return Err(FetchError::new(
                        FetchErrorKind::BrowserUnavailable,
                        msg,
                        hint,
                    ));
                }
            },
        };
        let backend = CdpBackend::with_options(
            BrowserSource::Obscura(executable),
            pool_size(),
            self.options.clone(),
        );
        *guard = Some(Ok(Arc::clone(&backend)));
        Ok(backend)
    }

    async fn shutdown(&self) {
        let mut guard = self.inner.lock().await;
        if let Some(Ok(backend)) = guard.take() {
            backend.shutdown().await;
        }
    }
}

impl BrowserBackend for AutoInstallObscuraBackend {
    fn fetch<'a>(&'a self, url: &'a str, headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move { self.ensure_backend().await?.fetch(url, headed).await })
    }

    fn fetch_with_timeout<'a>(
        &'a self,
        url: &'a str,
        headed: bool,
        timeout: std::time::Duration,
    ) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.ensure_backend()
                .await?
                .fetch_with_timeout(url, headed, timeout)
                .await
        })
    }

    fn fetch_cloudflare<'a>(&'a self, url: &'a str, headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.ensure_backend()
                .await?
                .fetch_cloudflare(url, headed)
                .await
        })
    }

    fn fetch_cloudflare_with_timeout<'a>(
        &'a self,
        url: &'a str,
        headed: bool,
        timeout: std::time::Duration,
    ) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.ensure_backend()
                .await?
                .fetch_cloudflare_with_timeout(url, headed, timeout)
                .await
        })
    }

    fn fetch_waf<'a>(&'a self, url: &'a str, headed: bool, vendor: WafVendor) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.ensure_backend()
                .await?
                .fetch_waf(url, headed, vendor)
                .await
        })
    }

    fn fetch_waf_with_timeout<'a>(
        &'a self,
        url: &'a str,
        headed: bool,
        vendor: WafVendor,
        timeout: std::time::Duration,
    ) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.ensure_backend()
                .await?
                .fetch_waf_with_timeout(url, headed, vendor, timeout)
                .await
        })
    }
}

fn waf_blocked_error(
    vendor: rustscrapling_fetch::WafVendor,
    status: Option<u16>,
    detail: &str,
) -> FetchError {
    FetchError::new(FetchErrorKind::Blocked, format!("WAF block ({vendor}) detected on mid-response CDP drop: {detail}"), if vendor.browser_bypassable() {
            format!(
                "{vendor} challenge interrupted the primary browser; use Chrome fallback or verify manually"
            )
        } else {
            format!("{vendor} WAF blocked the request; browser bypass is not supported")
        }).with_optional_status(status).with_waf_vendor(vendor)
}

fn contains_ascii_ignore_case(haystack: &[u8], needle: &[u8]) -> bool {
    let Some((&first, rest)) = needle.split_first() else {
        return true;
    };
    if needle.len() > haystack.len() {
        return false;
    }
    let first_lower = first.to_ascii_lowercase();
    let limit = haystack.len() - needle.len();
    for i in 0..=limit {
        if haystack[i].to_ascii_lowercase() == first_lower
            && haystack[i + 1..i + needle.len()].eq_ignore_ascii_case(rest)
        {
            return true;
        }
    }
    false
}

/// Detect CDP / browser redirect-loop failures such as
/// `CDP error -32000: Network error: Too many redirects` or `ERR_TOO_MANY_REDIRECTS` (#285).
pub(crate) fn is_redirect_loop_error(detail: &str) -> bool {
    let bytes = detail.as_bytes();
    contains_ascii_ignore_case(bytes, b"too many redirects")
        || contains_ascii_ignore_case(bytes, b"err_too_many_redirects")
}

/// Derive a safe same-resource canonical URL to retry once when browser
/// navigation hits a redirect loop (e.g. stripping query/fragment or toggling a
/// trailing slash on a non-root path like `/news/` -> `/news`) (#285).
pub(crate) fn canonical_redirect_retry_url(url: &str) -> Option<String> {
    let mut parsed = url::Url::parse(url).ok()?;
    if parsed.query().is_some() || parsed.fragment().is_some() {
        parsed.set_query(None);
        parsed.set_fragment(None);
        let candidate = parsed.to_string();
        if candidate != url {
            return Some(candidate);
        }
    }
    let path = parsed.path().to_string();
    if path.len() > 1 && path.ends_with('/') {
        let trimmed = path.trim_end_matches('/');
        parsed.set_path(if trimmed.is_empty() { "/" } else { trimmed });
        let candidate = parsed.to_string();
        if candidate != url {
            return Some(candidate);
        }
    }
    None
}

/// Return the origin root URL (e.g. `https://gigazine.net/`) when `url` points
/// to a non-root path, for actionable redirect-loop recovery hints (#285).
pub(crate) fn canonical_origin_root_url(url: &str) -> Option<String> {
    let mut parsed = url::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if parsed.path() == "/" && parsed.query().is_none() && parsed.fragment().is_none() {
        return None;
    }
    parsed.set_path("/");
    parsed.set_query(None);
    parsed.set_fragment(None);
    Some(parsed.to_string())
}

/// Build a clean, structured redirect-loop [`FetchError`] instead of an opaque
/// CDP `-32000` browser failure (#285).
pub(crate) fn redirect_loop_error(url: &str) -> FetchError {
    let hint = match canonical_origin_root_url(url) {
        Some(root) => format!(
            "Target URL triggered a browser redirect loop; try the canonical URL ({root}) or inspect redirects with `rscr get --no-redirects`"
        ),
        None => "Target URL triggered a browser redirect loop; inspect redirects with `rscr get --no-redirects` or check cookies/canonical URL".to_string(),
    };
    FetchError::new(
        FetchErrorKind::Transport,
        format!("Browser navigation hit a redirect loop (too many redirects) at {url}"),
        hint,
    )
    .with_final_url(url)
}

/// Classify a CDP error, inspecting the last observed document response when
/// Obscura/CDP disconnects or errors mid-response during a WAF challenge (#149).
async fn classify_cdp_error(
    client: &BrowserClient,
    url: &str,
    requested_waf: Option<WafVendor>,
    error: rustscrapling_browser::BrowserError,
) -> FetchError {
    if is_redirect_loop_error(&error.to_string()) {
        return redirect_loop_error(url);
    }
    match error {
        rustscrapling_browser::BrowserError::Blocked(message) => {
            let observed = client.last_observed_document(url).await;
            let (status, vendor) = observed
                .map(|doc| {
                    let status = doc.status;
                    let headers: Vec<(String, String)> = doc.headers.into_iter().collect();
                    let body = doc.body.as_deref().unwrap_or("").as_bytes();
                    (
                        status,
                        rustscrapling_fetch::classify_waf_mid_response(status, &headers, body),
                    )
                })
                .unwrap_or((None, None));
            let waf_vendor = vendor
                .or(requested_waf)
                .or_else(|| infer_waf_vendor_from_message(&message));
            FetchError::new(
                FetchErrorKind::Blocked,
                message,
                "Site challenge remains unresolved; verify manually",
            )
            .with_optional_status(status)
            .with_optional_waf_vendor(waf_vendor)
        }
        rustscrapling_browser::BrowserError::Disconnected
        | rustscrapling_browser::BrowserError::Io(_)
        | rustscrapling_browser::BrowserError::Protocol(_) => {
            if let Some(doc) = client.last_observed_document(url).await {
                let status = doc.status;
                let headers: Vec<(String, String)> = doc.headers.into_iter().collect();
                let body = doc.body.as_deref().unwrap_or("").as_bytes();
                if let Some(vendor) =
                    rustscrapling_fetch::classify_waf_mid_response(status, &headers, body)
                {
                    return waf_blocked_error(vendor, status, &error.to_string());
                }
            }
            failed(&format!("CDP navigation failed: {error}"))
        }
        rustscrapling_browser::BrowserError::Timeout(detail) => FetchError::new(
            FetchErrorKind::Timeout,
            format!("CDP navigation timed out: {detail}"),
            "Increase --timeout or retry later",
        )
        .with_deadline(rustscrapling_fetch::DEADLINE_NAVIGATION.to_owned()),
        other => failed(&format!("CDP navigation failed: {other}")),
    }
}

fn browser_waf_config(vendor: WafVendor) -> (WafChallengeVendor, WafSolveStrategy) {
    let browser_vendor = match vendor {
        WafVendor::Cloudflare => WafChallengeVendor::Cloudflare,
        WafVendor::DataDome => WafChallengeVendor::DataDome,
        WafVendor::Akamai => WafChallengeVendor::Akamai,
        WafVendor::PerimeterX => WafChallengeVendor::PerimeterX,
        WafVendor::AwsWaf => WafChallengeVendor::AwsWaf,
        WafVendor::Incapsula => WafChallengeVendor::Incapsula,
        WafVendor::Vercel => WafChallengeVendor::Vercel,
        WafVendor::Google => WafChallengeVendor::Cloudflare,
    };
    let fetch_strategy = vendor.strategy();
    let strategy = WafSolveStrategy {
        run_cloudflare_solver: fetch_strategy.run_cloudflare_solver,
        challenge_settle_timeout_ms: fetch_strategy.challenge_settle_timeout_ms,
        passive_wait_ms: fetch_strategy.passive_wait_ms,
        max_settle_cycles: fetch_strategy.max_settle_cycles,
        poll_interval_ms: 100,
    };
    (browser_vendor, strategy)
}

fn infer_waf_vendor_from_message(message: &str) -> Option<WafVendor> {
    let bytes = message.as_bytes();
    WafVendor::ALL
        .into_iter()
        .find(|vendor| contains_ascii_ignore_case(bytes, vendor.as_str().as_bytes()))
}

/// Recognized WAF clearance cookies `client` holds for `page_url`, with the
/// agent of the page they were issued on and the normalized egress identity.
/// A failed read only costs the replay (#130).
async fn browser_clearance(
    client: &BrowserClient,
    page_url: &str,
    proxy: Option<&str>,
) -> Option<Clearance> {
    let cookies = client.save_cookies().await.ok()?.cookies;
    if !cookies.iter().any(|cookie| {
        cookie
            .get("name")
            .and_then(|name| name.as_str())
            .is_some_and(is_clearance_cookie)
    }) {
        return None;
    }
    let user_agent = client.default_page_user_agent().await.ok()??;
    Clearance::from_cdp_cookies(&cookies, page_url, &user_agent)
        .map(|clearance| clearance.with_egress(proxy))
}

/// Fallback navigation budget when a caller invokes `BrowserBackend::fetch`
/// without an explicit per-request timeout.
const DEFAULT_NAVIGATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

pub(crate) fn chrome_executable() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("RUSTSCRAPLING_CHROME_PATH") {
        let executable = PathBuf::from(path);
        if executable.is_file() {
            return Some(executable);
        }
    }
    if let Some(installed) = rustscrapling_browser::installed::installed_chrome() {
        return Some(installed);
    }
    let locations: &[&str] = if cfg!(windows) {
        &[
            "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe",
            "C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe",
        ]
    } else {
        &[
            "/usr/bin/google-chrome",
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
            "/opt/google/chrome/chrome",
        ]
    };
    locations
        .iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
}

#[cfg(test)]
mod tests;
