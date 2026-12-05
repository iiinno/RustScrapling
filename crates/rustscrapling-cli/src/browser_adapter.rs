//! Bridges the low-level CDP browser to the shared tiered fetch policy.
//! The default browser Page/FrameManager abstraction is never instantiated.

#![allow(clippy::result_large_err)]

use std::path::PathBuf;
use std::sync::Arc;

use rustscrapling_browser::{
    BrowserClient, BrowserGetOptions, InitScript, LaunchOptions, ObscuraOptions, PageWait,
    PreExtractOptions, WafChallengeVendor, WafSolveStrategy,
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
    /// Chrome/Chromium with a private temporary profile.
    Chrome(PathBuf),
}

impl BrowserSource {
    /// The name this engine carries in a `fallback=…` note.
    fn label(&self) -> &'static str {
        match self {
            Self::Endpoint(_) => "cdp",
            Self::Obscura(_) => "obscura",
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
/// engine. Without one, Obscura (`RUSTSCRAPLING_OBSCURA_PATH`, the installed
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
pub struct BrowserLane {
    backend: Arc<dyn BrowserBackend>,
    launched: Vec<Arc<CdpBackend>>,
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
        Self::open_with_options(
            chrome_path,
            obscura_path,
            endpoint,
            proxy,
            init_script,
            wait,
            rustscrapling_browser::chrome_no_sandbox_from_env(),
            PreExtractOptions::default(),
            None,
        )
    }

    /// [`Self::open_with_wait`] with explicit Chrome `--no-sandbox` opt-in
    /// (Issue #148; off by default per D-011), pre-extraction interaction options,
    /// and an optional LimitBreak runtime for per-URL playbook selector lookup (#133).
    #[allow(clippy::too_many_arguments)]
    pub fn open_with_options(
        chrome_path: Option<PathBuf>,
        obscura_path: Option<PathBuf>,
        endpoint: Option<String>,
        proxy: Option<String>,
        init_script: Option<InitScript>,
        wait: PageWait,
        chrome_no_sandbox: bool,
        pre_extract: PreExtractOptions,
        limitbreak: Option<Arc<LimitBreakRuntime>>,
    ) -> Option<Arc<Self>> {
        Self::open_with_full_options(
            chrome_path,
            obscura_path,
            endpoint,
            proxy,
            init_script,
            wait,
            chrome_no_sandbox,
            pre_extract,
            limitbreak,
            None,
            false,
        )
    }

    /// [`Self::open_with_options`] with an aligned geo-locale fingerprint profile (#137).
    #[allow(clippy::too_many_arguments)]
    pub fn open_with_full_options(
        chrome_path: Option<PathBuf>,
        obscura_path: Option<PathBuf>,
        endpoint: Option<String>,
        proxy: Option<String>,
        init_script: Option<InitScript>,
        wait: PageWait,
        chrome_no_sandbox: bool,
        pre_extract: PreExtractOptions,
        limitbreak: Option<Arc<LimitBreakRuntime>>,
        fingerprint: Option<rustscrapling_fetch::FingerprintProfile>,
        explicit_timezone: bool,
    ) -> Option<Arc<Self>> {
        let lane = lane_sources(chrome_path, obscura_path, endpoint)?;
        let primary = CdpBackend::with_source_options(
            lane.primary.clone(),
            proxy.clone(),
            init_script.clone(),
            wait.clone(),
            chrome_no_sandbox,
            pre_extract.clone(),
            limitbreak.clone(),
            fingerprint.clone(),
            explicit_timezone,
        );
        let mut launched = vec![Arc::clone(&primary)];
        let backend: Arc<dyn BrowserBackend> = match lane.fallback {
            Some(source) => {
                let fallback = CdpBackend::with_source_options(
                    source.clone(),
                    proxy,
                    init_script,
                    wait,
                    chrome_no_sandbox,
                    pre_extract,
                    limitbreak,
                    fingerprint,
                    explicit_timezone,
                );
                launched.push(Arc::clone(&fallback));
                BrowserLadder::with_fallback(
                    primary,
                    lane.primary.label(),
                    fallback,
                    source.label(),
                )
            }
            None => primary,
        };
        Some(Arc::new(Self {
            backend,
            launched,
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
    #[allow(clippy::too_many_arguments)]
    fn with_source_options(
        source: BrowserSource,
        proxy: Option<String>,
        init_script: Option<InitScript>,
        wait: PageWait,
        chrome_no_sandbox: bool,
        pre_extract: PreExtractOptions,
        limitbreak: Option<Arc<LimitBreakRuntime>>,
        fingerprint: Option<rustscrapling_fetch::FingerprintProfile>,
        explicit_timezone: bool,
    ) -> Arc<Self> {
        Self::with_pool_options(
            source,
            proxy,
            init_script,
            wait,
            pool_size(),
            chrome_no_sandbox,
            pre_extract,
            limitbreak,
            fingerprint,
            explicit_timezone,
        )
    }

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
        Self::with_pool_options(
            source,
            proxy,
            init_script,
            wait,
            size,
            false,
            PreExtractOptions::default(),
            None,
            fingerprint,
            explicit_timezone,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn with_pool_options(
        source: BrowserSource,
        proxy: Option<String>,
        init_script: Option<InitScript>,
        wait: PageWait,
        size: usize,
        chrome_no_sandbox: bool,
        pre_extract: PreExtractOptions,
        limitbreak: Option<Arc<LimitBreakRuntime>>,
        fingerprint: Option<rustscrapling_fetch::FingerprintProfile>,
        explicit_timezone: bool,
    ) -> Arc<Self> {
        let idle_ms = idle_timeout_ms_for(&source);
        Arc::new(Self {
            source,
            public_only: crate::policy::public_only(),
            proxy,
            init_script,
            wait,
            chrome_no_sandbox,
            pre_extract,
            limitbreak,
            fingerprint,
            explicit_timezone,
            headless: (0..size)
                .map(|_| Mutex::new(BrowserSlot::empty()))
                .collect(),
            headless_permits: tokio::sync::Semaphore::new(size),
            warming: std::sync::atomic::AtomicBool::new(false),
            warmup_task: std::sync::Mutex::new(None),
            recycle_bytes: std::sync::atomic::AtomicU64::new(recycle_threshold()),
            idle_timeout_ms: std::sync::atomic::AtomicU64::new(idle_ms),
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

    fn idle_timeout(&self) -> Option<std::time::Duration> {
        let ms = self
            .idle_timeout_ms
            .load(std::sync::atomic::Ordering::Relaxed);
        (ms > 0).then(|| std::time::Duration::from_millis(ms))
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
        let Some(timeout) = self.idle_timeout() else {
            return 0;
        };
        let mut to_shutdown = Vec::new();
        for slot in self.headless.iter().chain([&self.headed]) {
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
                rustscrapling_browser::BrowserError::SandboxUnavailable(message) => FetchError {
                    kind: FetchErrorKind::BrowserSandboxUnavailable,
                    message: format!("Could not initialize CDP browser: {message}"),
                    hint: rustscrapling_browser::CHROME_SANDBOX_HINT.into(),
                    status: None,
                    final_url: None,
                    attempts: Vec::new(),
                    waf_vendor: None,
                    retry_after_s: None,
                    deadline: None,
                },
                e => FetchError {
                    // An engine that cannot start is the one failure the ladder
                    // hands to the other engine (D-041).
                    kind: FetchErrorKind::BrowserUnavailable,
                    ..failed(&format!("Could not initialize CDP browser: {e}"))
                },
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

/// Per-engine idle timeout (ms) before closing an unused browser (#109).
/// Supports `RUSTSCRAPLING_CHROME_IDLE_SECS` / `RUSTSCRAPLING_OBSCURA_IDLE_SECS`
/// falling back to `RUSTSCRAPLING_BROWSER_IDLE_SECS` (0 disables idle reaping).
fn idle_timeout_ms_for(source: &BrowserSource) -> u64 {
    let specific_key = match source {
        BrowserSource::Chrome(_) => Some("RUSTSCRAPLING_CHROME_IDLE_SECS"),
        BrowserSource::Obscura(_) => Some("RUSTSCRAPLING_OBSCURA_IDLE_SECS"),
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
        .unwrap_or(DEFAULT_IDLE_TIMEOUT_SECS)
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
    FetchError {
        kind: FetchErrorKind::InvalidRequest,
        message: format!("RUSTSCRAPLING_PUBLIC_ONLY: {detail}"),
        hint: "Only public destinations are fetched while RUSTSCRAPLING_PUBLIC_ONLY is set".into(),
        status: None,
        final_url: None,
        attempts: Vec::new(),
        waf_vendor: None,
        retry_after_s: None,
        deadline: None,
    }
}

fn failed(message: &str) -> FetchError {
    FetchError {
        kind: FetchErrorKind::Browser,
        message: message.into(),
        hint: "Check --obscura-path, --chrome-path, --cdp-url, proxy, and browser permissions"
            .into(),
        status: None,
        final_url: None,
        attempts: Vec::new(),
        waf_vendor: None,
        retry_after_s: None,
        deadline: None,
    }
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
            BrowserSource::Chrome(_) => {
                let (locale, accept_language, timezone_id) = match &self.fingerprint {
                    Some(fp) => (
                        Some(fp.locale.clone()),
                        Some(fp.accept_language.clone()),
                        Some(fp.timezone.clone()),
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
            // Obscura cannot clear WAF challenges; its page goes back as it is,
            // and the ladder routes WAF challenges to Chrome.
            BrowserSource::Obscura(_) => client.get(url, options).await,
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
        let headers_vec: Vec<(String, String)> = response.headers.into_iter().collect();
        let body_bytes = response.body.into_bytes();
        let status = match response.status {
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
                return Err(FetchError {
                    kind: FetchErrorKind::Transport,
                    message: "CDP did not supply an HTTP status for this navigation".into(),
                    hint: "Enable network capture or inspect the page".into(),
                    status: None,
                    final_url: None,
                    attempts: Vec::new(),
                    waf_vendor: None,
                    retry_after_s: None,
                    deadline: None,
                });
            }
        };
        // Strictly verify rendered content after Chrome finishes (#129): if
        // the rendered page still matches a WAF block/challenge, never hand it
        // back as a successful fetch.
        if matches!(
            self.source,
            BrowserSource::Chrome(_) | BrowserSource::Endpoint(_)
        ) {
            if let Some(still_waf) = classify_waf(status, &headers_vec, &body_bytes) {
                return Err(FetchError {
                    kind: FetchErrorKind::Blocked,
                    message: format!(
                        "Source refused the request after Chrome strategy (WAF: {still_waf})"
                    ),
                    hint:
                        "WAF challenge remained unresolved after Chrome escalation; verify manually"
                            .into(),
                    status: Some(status),
                    final_url: None,
                    attempts: Vec::new(),
                    waf_vendor: Some(still_waf),
                    retry_after_s: None,
                    deadline: None,
                });
            }
        }
        // Managed browser instances launched here hand over any recognized
        // WAF clearance cookies they hold for the page, for the fetcher to
        // replay over HTTP (D-049, #130). An attached browser (`--cdp-url`)
        // is the user's own: nothing is taken from it.
        let clearance = if matches!(
            self.source,
            BrowserSource::Chrome(_) | BrowserSource::Obscura(_)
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
        // If CDP captured uncaught JS exceptions and the rendered page is
        // empty, error-only, or thin, classify as `RenderFailed` so
        // `BrowserLadder` can escalate to Chrome with the exception detail.
        if (200..300).contains(&status) && !response.js_exceptions.is_empty() {
            let input = rustscrapling_fetch::ContentInput::new(
                status,
                &headers_vec,
                &body_bytes,
                tier,
                &response.final_url,
            );
            let unusable_or_thin = matches!(
                input.defect().map(|e| e.kind),
                Some(FetchErrorKind::Empty | FetchErrorKind::RenderFailed)
            ) || !input.warnings().is_empty();
            if unusable_or_thin {
                return Err(FetchError {
                    kind: FetchErrorKind::RenderFailed,
                    message: format!(
                        "Browser render failed with uncaught exception: {}",
                        response.js_exceptions[0]
                    ),
                    hint: "Retry with another browser engine or inspect page JS errors".into(),
                    status: Some(status),
                    final_url: None,
                    attempts: Vec::new(),
                    waf_vendor: None,
                    retry_after_s: None,
                    deadline: None,
                });
            }
        }
        // A page that is still a challenge or a refusal is returned with
        // its status; the fetch policy judges it (`content_defect`).
        Ok(FetchResponse {
            clearance,
            frames: Vec::new(),
            warnings: Vec::new(),
            degraded: None,
            attempt_metadata: rustscrapling_fetch::AttemptMetadata::default(),
            tier_attempts: Vec::new(),
            fingerprint: self.fingerprint.as_ref().map(|fp| fp.metadata()),
            status,
            final_url: response.final_url,
            headers: headers_vec,
            body: body_bytes,
            tier,
            protocol: Some("CDP".into()),
            attempts: Vec::new(),
            source: None,
            actions: response
                .actions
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
        })
    }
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

fn waf_blocked_error(
    vendor: rustscrapling_fetch::WafVendor,
    status: Option<u16>,
    detail: &str,
) -> FetchError {
    FetchError {
        kind: FetchErrorKind::Blocked,
        message: format!("WAF block ({vendor}) detected on mid-response CDP drop: {detail}"),
        hint: if vendor.browser_bypassable() {
            format!(
                "{vendor} challenge interrupted the primary browser; use Chrome fallback or verify manually"
            )
        } else {
            format!("{vendor} WAF blocked the request; browser bypass is not supported")
        },
        status,
        final_url: None,
        attempts: Vec::new(),
        waf_vendor: Some(vendor),
        retry_after_s: None,
        deadline: None,
    }
}

/// Classify a CDP error, inspecting the last observed document response when
/// Obscura/CDP disconnects or errors mid-response during a WAF challenge (#149).
async fn classify_cdp_error(
    client: &BrowserClient,
    url: &str,
    requested_waf: Option<WafVendor>,
    error: rustscrapling_browser::BrowserError,
) -> FetchError {
    match error {
        rustscrapling_browser::BrowserError::Blocked(message) => {
            let observed = client.last_observed_document(url).await;
            let (status, vendor) = observed
                .as_ref()
                .map(|doc| {
                    let headers: Vec<(String, String)> = doc
                        .headers
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect();
                    let body = doc.body.as_deref().unwrap_or("").as_bytes();
                    (
                        doc.status,
                        rustscrapling_fetch::classify_waf_mid_response(doc.status, &headers, body),
                    )
                })
                .unwrap_or((None, None));
            let waf_vendor = vendor
                .or(requested_waf)
                .or_else(|| infer_waf_vendor_from_message(&message));
            FetchError {
                kind: FetchErrorKind::Blocked,
                message,
                hint: "Site challenge remains unresolved; verify manually".into(),
                status,
                final_url: None,
                attempts: Vec::new(),
                waf_vendor,
                retry_after_s: None,
                deadline: None,
            }
        }
        rustscrapling_browser::BrowserError::Disconnected
        | rustscrapling_browser::BrowserError::Io(_)
        | rustscrapling_browser::BrowserError::Protocol(_) => {
            if let Some(doc) = client.last_observed_document(url).await {
                let headers: Vec<(String, String)> = doc
                    .headers
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                let body = doc.body.as_deref().unwrap_or("").as_bytes();
                if let Some(vendor) =
                    rustscrapling_fetch::classify_waf_mid_response(doc.status, &headers, body)
                {
                    return waf_blocked_error(vendor, doc.status, &error.to_string());
                }
            }
            failed(&format!("CDP navigation failed: {error}"))
        }
        rustscrapling_browser::BrowserError::Timeout(detail) => FetchError {
            kind: FetchErrorKind::Timeout,
            message: format!("CDP navigation timed out: {detail}"),
            hint: "Increase --timeout or retry later".into(),
            status: None,
            final_url: None,
            attempts: Vec::new(),
            waf_vendor: None,
            retry_after_s: None,
            deadline: Some(rustscrapling_fetch::DEADLINE_NAVIGATION.to_owned()),
        },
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
    let lower = message.to_ascii_lowercase();
    WafVendor::ALL
        .into_iter()
        .find(|vendor| lower.contains(vendor.as_str()))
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
mod tests {
    use super::*;

    fn path(name: &str) -> Option<PathBuf> {
        Some(PathBuf::from(name))
    }

    #[test]
    fn a_pinned_engine_is_used_alone() {
        for lane in [
            lane_for(
                None,
                None,
                Some("ws://127.0.0.1:9222/devtools/browser/x".into()),
                path("/obscura"),
                path("/chrome"),
            ),
            lane_for(
                path("/chrome"),
                None,
                None,
                path("/obscura"),
                path("/chrome"),
            ),
            lane_for(
                None,
                path("/obscura"),
                None,
                path("/obscura"),
                path("/chrome"),
            ),
        ] {
            let lane = lane.expect("an explicit engine is a lane");
            assert!(lane.fallback.is_none(), "{lane:?}");
        }
    }

    #[test]
    fn the_default_lane_ladders_obscura_onto_chrome() {
        let lane = lane_for(None, None, None, path("/obscura"), path("/chrome"))
            .expect("both engines are installed");
        assert_eq!(lane.primary.label(), "obscura");
        assert_eq!(
            lane.fallback.as_ref().map(BrowserSource::label),
            Some("chrome")
        );
        let single = lane_for(None, None, None, None, path("/chrome"))
            .expect("Chrome alone is still a lane");
        assert_eq!(single.primary.label(), "chrome");
        assert!(single.fallback.is_none());
        assert!(lane_for(None, None, None, None, None).is_none());
    }

    /// A local page that answers after `delay`, counting overlapping requests.
    async fn slow_site(
        delay: std::time::Duration,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let peak = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = Arc::clone(&peak);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let (peak, active) = (Arc::clone(&seen), Arc::clone(&active));
                tokio::spawn(async move {
                    let mut buffer = [0u8; 2048];
                    let read = socket.read(&mut buffer).await.unwrap_or(0);
                    let page = String::from_utf8_lossy(&buffer[..read]).starts_with("GET /page");
                    let body = if page {
                        use std::sync::atomic::Ordering::SeqCst;
                        let now = active.fetch_add(1, SeqCst) + 1;
                        peak.fetch_max(now, SeqCst);
                        tokio::time::sleep(delay).await;
                        active.fetch_sub(1, SeqCst);
                        format!(
                            "<html><body><article><p>{}</p></article></body></html>",
                            "A page served slowly to measure overlap. ".repeat(10)
                        )
                    } else {
                        String::new()
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        (base, peak)
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires an explicitly configured Chrome for Testing binary"]
    async fn a_browser_pool_serves_overlapping_requests_in_parallel() {
        let chrome = PathBuf::from(
            std::env::var_os("RUSTSCRAPLING_CHROME_FOR_TESTING")
                .expect("set RUSTSCRAPLING_CHROME_FOR_TESTING to an existing Chrome binary"),
        );
        let delay = std::time::Duration::from_millis(1500);
        for (size, expected_peak) in [(1, 1), (3, 3)] {
            let (base, peak) = slow_site(delay).await;
            let backend = CdpBackend::with_pool(
                BrowserSource::Chrome(chrome.clone()),
                None,
                None,
                PageWait::default(),
                None,
                false,
                size,
            );
            let fetches: Vec<_> = (0..3)
                .map(|index| {
                    let backend = Arc::clone(&backend);
                    let url = format!("{base}/page{index}");
                    tokio::spawn(async move { backend.fetch(&url, false).await })
                })
                .collect();
            for fetch in fetches {
                let page = fetch.await.unwrap().expect("every request gets its page");
                assert_eq!(page.status, 200);
            }
            assert_eq!(
                peak.load(std::sync::atomic::Ordering::SeqCst),
                expected_peak,
                "pool of {size}"
            );
            backend.shutdown().await;
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_process_tree_counts_children_memory() {
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        let alone = process_tree_rss(child.id()).unwrap();
        let tree = process_tree_rss(std::process::id()).unwrap();
        child.kill().unwrap();
        let _ = child.wait();
        assert!(alone > 0, "a live child has resident memory");
        // This process's tree holds the child as well as itself.
        assert!(tree > alone);
        assert_eq!(process_tree_rss(u32::MAX), Some(0));
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires an explicitly configured Chrome for Testing binary"]
    async fn a_browser_over_the_memory_limit_is_replaced_before_the_next_request() {
        let chrome = PathBuf::from(
            std::env::var_os("RUSTSCRAPLING_CHROME_FOR_TESTING")
                .expect("set RUSTSCRAPLING_CHROME_FOR_TESTING to an existing Chrome binary"),
        );
        let (base, _) = slow_site(std::time::Duration::ZERO).await;
        let backend = CdpBackend::with_pool(
            BrowserSource::Chrome(chrome),
            None,
            None,
            PageWait::default(),
            None,
            false,
            1,
        );
        let pid = || async {
            backend.headless[0]
                .lock()
                .await
                .client
                .as_ref()
                .and_then(BrowserClient::process_id)
        };
        backend
            .fetch(&format!("{base}/page1"), false)
            .await
            .unwrap();
        let first = pid().await.expect("a launched browser");
        backend
            .fetch(&format!("{base}/page2"), false)
            .await
            .unwrap();
        assert_eq!(
            pid().await,
            Some(first),
            "under the limit the browser stays"
        );
        // Any running Chrome is over one byte.
        backend
            .recycle_bytes
            .store(1, std::sync::atomic::Ordering::Relaxed);
        let page = backend
            .fetch(&format!("{base}/page3"), false)
            .await
            .unwrap();
        assert_eq!(page.status, 200);
        let second = pid().await.expect("a relaunched browser");
        assert_ne!(second, first, "the grown browser was replaced");
        assert!(
            !std::path::Path::new(&format!("/proc/{first}")).exists(),
            "the replaced browser exited"
        );
        backend.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires an explicitly configured Chrome for Testing binary"]
    async fn a_prewarmed_chrome_is_reused_without_launching_a_second_process() {
        let chrome = PathBuf::from(
            std::env::var_os("RUSTSCRAPLING_CHROME_FOR_TESTING")
                .expect("set RUSTSCRAPLING_CHROME_FOR_TESTING to an existing Chrome binary"),
        );
        let (base, _) = slow_site(std::time::Duration::ZERO).await;
        let backend = CdpBackend::with_pool(
            BrowserSource::Chrome(chrome),
            None,
            None,
            PageWait::default(),
            None,
            false,
            2,
        );
        backend.warm_up_chrome();
        // A fetch arriving while warmup is still launching slot 0 must wait
        // for slot 0 instead of spawning a duplicate Chrome in slot 1.
        let page = backend
            .fetch(&format!("{base}/page1"), false)
            .await
            .unwrap();
        assert_eq!(page.status, 200);
        assert!(
            backend.headless[0].lock().await.client.is_some(),
            "slot 0 should hold the pre-warmed Chrome"
        );
        assert!(
            backend.headless[1].lock().await.client.is_none(),
            "a second Chrome must not have launched while slot 0 was warming"
        );
        backend.shutdown().await;
    }

    fn sha1_digest(data: &[u8]) -> [u8; 20] {
        let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
        let mut msg = data.to_vec();
        let bit_len = (data.len() as u64) * 8;
        msg.push(0x80);
        while (msg.len() % 64) != 56 {
            msg.push(0);
        }
        msg.extend_from_slice(&bit_len.to_be_bytes());
        for chunk in msg.as_chunks::<64>().0 {
            let mut w = [0u32; 80];
            for i in 0..16 {
                w[i] = u32::from_be_bytes([
                    chunk[4 * i],
                    chunk[4 * i + 1],
                    chunk[4 * i + 2],
                    chunk[4 * i + 3],
                ]);
            }
            for i in 16..80 {
                w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
            }
            let [mut a, mut b, mut c, mut d, mut e] = h;
            for (i, &wi) in w.iter().enumerate() {
                let (f, k) = match i {
                    0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                    20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                    40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                    _ => (b ^ c ^ d, 0xCA62C1D6u32),
                };
                let temp = a
                    .rotate_left(5)
                    .wrapping_add(f)
                    .wrapping_add(e)
                    .wrapping_add(k)
                    .wrapping_add(wi);
                e = d;
                d = c;
                c = b.rotate_left(30);
                b = a;
                a = temp;
            }
            h[0] = h[0].wrapping_add(a);
            h[1] = h[1].wrapping_add(b);
            h[2] = h[2].wrapping_add(c);
            h[3] = h[3].wrapping_add(d);
            h[4] = h[4].wrapping_add(e);
        }
        let mut out = [0u8; 20];
        for (i, word) in h.iter().enumerate() {
            out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn base64_encode(input: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        for chunk in input.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
            let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
            let triple = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
            out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
            out.push(if chunk.len() > 1 {
                TABLE[((triple >> 6) & 0x3F) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                TABLE[(triple & 0x3F) as usize] as char
            } else {
                '='
            });
        }
        out
    }

    async fn mock_cdp_ws_server(connections: Arc<std::sync::atomic::AtomicUsize>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let connections = Arc::clone(&connections);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let key = req
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case("sec-websocket-key")
                                .then(|| v.trim().to_owned())
                        })
                        .unwrap_or_default();
                    let accept_input = format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
                    let accept = base64_encode(&sha1_digest(accept_input.as_bytes()));
                    let resp = format!(
                        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                    );
                    if stream.write_all(resp.as_bytes()).await.is_ok() {
                        connections.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        // Hold connection open until peer closes.
                        let mut drain = [0u8; 256];
                        while matches!(stream.read(&mut drain).await, Ok(n) if n > 0) {}
                    }
                });
            }
        });
        format!("ws://{addr}/devtools/browser/mock")
    }

    #[tokio::test]
    async fn idle_browser_is_reaped_and_relaunched_on_next_request() {
        let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let endpoint = mock_cdp_ws_server(Arc::clone(&connections)).await;
        let backend = CdpBackend::with_pool(
            BrowserSource::Endpoint(endpoint),
            None,
            None,
            PageWait::default(),
            None,
            false,
            1,
        );
        backend
            .idle_timeout_ms
            .store(80, std::sync::atomic::Ordering::Relaxed);

        // First lease connects and occupies slot 0.
        {
            let lease = backend.lease(false).await.expect("initial lease");
            assert!(lease.is_some());
        }
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(backend.headless[0].lock().await.client.is_some());
        assert_eq!(backend.idle_stats(), (0, 0));

        // Before idle timeout expires, reap_idle does nothing.
        assert_eq!(backend.reap_idle().await, 0);

        // After idle timeout expires, reap_idle closes the idle browser.
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        assert_eq!(backend.reap_idle().await, 1);
        assert!(backend.headless[0].lock().await.client.is_none());
        assert_eq!(backend.idle_stats(), (1, 0));

        // Next request relaunches transparently and records the idle relaunch.
        {
            let lease = backend.lease(false).await.expect("relaunch lease");
            assert!(lease.is_some());
        }
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(backend.idle_stats(), (1, 1));
        backend.shutdown().await;
    }

    async fn read_ws_text_frame(stream: &mut tokio::net::TcpStream) -> Option<String> {
        use tokio::io::AsyncReadExt;
        let mut head = [0u8; 2];
        stream.read_exact(&mut head).await.ok()?;
        let opcode = head[0] & 0x0F;
        if opcode == 0x8 {
            return None;
        }
        let masked = (head[1] & 0x80) != 0;
        let mut len = (head[1] & 0x7F) as usize;
        if len == 126 {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).await.ok()?;
            len = u16::from_be_bytes(ext) as usize;
        } else if len == 127 {
            let mut ext = [0u8; 8];
            stream.read_exact(&mut ext).await.ok()?;
            len = u64::from_be_bytes(ext) as usize;
        }
        let mask = if masked {
            let mut m = [0u8; 4];
            stream.read_exact(&mut m).await.ok()?;
            Some(m)
        } else {
            None
        };
        let mut payload = vec![0u8; len];
        stream.read_exact(&mut payload).await.ok()?;
        if let Some(m) = mask {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= m[i % 4];
            }
        }
        String::from_utf8(payload).ok()
    }

    async fn write_ws_text_frame(stream: &mut tokio::net::TcpStream, text: &str) {
        use tokio::io::AsyncWriteExt;
        let bytes = text.as_bytes();
        let mut frame = Vec::with_capacity(bytes.len() + 4);
        frame.push(0x81);
        if bytes.len() < 126 {
            frame.push(bytes.len() as u8);
        } else {
            frame.push(126);
            frame.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
        }
        frame.extend_from_slice(bytes);
        let _ = stream.write_all(&frame).await;
    }

    /// Mock CDP WebSocket server that emits a Cloudflare 403 challenge
    /// `Network.responseReceived` event on `Page.navigate` and immediately
    /// drops the connection mid-response (simulating Obscura EOF/crash, #149).
    async fn mock_cdp_cf_disconnect_server() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let key = req
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case("sec-websocket-key")
                                .then(|| v.trim().to_owned())
                        })
                        .unwrap_or_default();
                    let accept_input = format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
                    let accept = base64_encode(&sha1_digest(accept_input.as_bytes()));
                    let resp = format!(
                        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                    );
                    if stream.write_all(resp.as_bytes()).await.is_err() {
                        return;
                    }
                    while let Some(text) = read_ws_text_frame(&mut stream).await {
                        let Ok(msg) = serde_json::from_str::<serde_json::Value>(&text) else {
                            continue;
                        };
                        let id = msg.get("id").and_then(serde_json::Value::as_u64);
                        let method = msg
                            .get("method")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default();
                        match method {
                            "Target.createTarget" => {
                                let reply = serde_json::json!({
                                    "id": id,
                                    "result": {"targetId": "target-cf-1"}
                                });
                                write_ws_text_frame(&mut stream, &reply.to_string()).await;
                            }
                            "Target.attachToTarget" => {
                                let reply = serde_json::json!({
                                    "id": id,
                                    "result": {"sessionId": "session-cf-1"}
                                });
                                write_ws_text_frame(&mut stream, &reply.to_string()).await;
                            }
                            "Page.navigate" => {
                                let url = msg
                                    .pointer("/params/url")
                                    .and_then(serde_json::Value::as_str)
                                    .unwrap_or("https://stackoverflow.com/");
                                let event = serde_json::json!({
                                    "method": "Network.responseReceived",
                                    "sessionId": "session-cf-1",
                                    "params": {
                                        "requestId": "req-cf-1",
                                        "type": "Document",
                                        "response": {
                                            "url": url,
                                            "status": 403,
                                            "headers": {
                                                "server": "cloudflare",
                                                "cf-mitigated": "challenge",
                                                "cf-ray": "8abc1234-NRT",
                                                "content-type": "text/html"
                                            }
                                        }
                                    }
                                });
                                write_ws_text_frame(&mut stream, &event.to_string()).await;
                                // Drop connection abruptly mid-response without answering Page.navigate.
                                let _ = stream.shutdown().await;
                                return;
                            }
                            _ => {
                                let reply = serde_json::json!({"id": id, "result": {}});
                                write_ws_text_frame(&mut stream, &reply.to_string()).await;
                            }
                        }
                    }
                });
            }
        });
        format!("ws://{addr}/devtools/browser/mock-cf-drop")
    }

    struct MockChromeBackend {
        cloudflare_calls: Arc<std::sync::atomic::AtomicUsize>,
        plain_calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl BrowserBackend for MockChromeBackend {
        fn fetch<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
            Box::pin(async move {
                self.plain_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(FetchResponse {
                    status: 200,
                    final_url: url.to_owned(),
                    headers: vec![("content-type".into(), "text/html".into())],
                    body: format!(
                        "<html><body><main>{}</main></body></html>",
                        "Plain fallback content. ".repeat(15)
                    )
                    .into_bytes(),
                    tier: FetchTier::Browser,
                    protocol: Some("CDP".into()),
                    attempts: Vec::new(),
                    source: None,
                    actions: Vec::new(),
                    clearance: None,
                    frames: Vec::new(),
                    warnings: Vec::new(),
                    degraded: None,
                    attempt_metadata: rustscrapling_fetch::AttemptMetadata::default(),
                    tier_attempts: Vec::new(),
                    fingerprint: None,
                })
            })
        }

        fn fetch_cloudflare<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
            Box::pin(async move {
                self.cloudflare_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(FetchResponse {
                    status: 200,
                    final_url: url.to_owned(),
                    headers: vec![("content-type".into(), "text/html".into())],
                    body: format!(
                        "<html><body><main>{}</main></body></html>",
                        "Chrome cleared Cloudflare challenge on Stack Overflow. ".repeat(12)
                    )
                    .into_bytes(),
                    tier: FetchTier::Browser,
                    protocol: Some("CDP".into()),
                    attempts: Vec::new(),
                    source: None,
                    actions: Vec::new(),
                    clearance: None,
                    frames: Vec::new(),
                    warnings: Vec::new(),
                    degraded: None,
                    attempt_metadata: rustscrapling_fetch::AttemptMetadata::default(),
                    tier_attempts: Vec::new(),
                    fingerprint: None,
                })
            })
        }
    }

    #[tokio::test]
    async fn mid_challenge_cdp_disconnect_classifies_as_cloudflare_waf_and_falls_back_to_chrome() {
        let endpoint = mock_cdp_cf_disconnect_server().await;
        let url = "https://stackoverflow.com/questions/149";

        // (a) Single CdpBackend classifies the mid-challenge disconnect as Blocked(Cloudflare).
        let primary = CdpBackend::with_pool(
            BrowserSource::Endpoint(endpoint.clone()),
            None,
            None,
            PageWait::default(),
            None,
            false,
            1,
        );
        let err = primary
            .fetch(url, false)
            .await
            .expect_err("mid-challenge disconnect must return typed Blocked error");
        assert_eq!(err.kind, FetchErrorKind::Blocked, "got: {err:?}");
        assert_eq!(err.status, Some(403), "got: {err:?}");
        assert_eq!(
            err.waf_vendor,
            Some(rustscrapling_fetch::WafVendor::Cloudflare),
            "got: {err:?}"
        );
        primary.shutdown().await;

        // (b) BrowserLadder falls back to Chrome via fetch_cloudflare when available.
        let obscura_sim = CdpBackend::with_pool(
            BrowserSource::Endpoint(endpoint),
            None,
            None,
            PageWait::default(),
            None,
            false,
            1,
        );
        let cf_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let plain_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let chrome = Arc::new(MockChromeBackend {
            cloudflare_calls: Arc::clone(&cf_calls),
            plain_calls: Arc::clone(&plain_calls),
        });
        let ladder = BrowserLadder::with_fallback(obscura_sim.clone(), "obscura", chrome, "chrome");
        let page = ladder
            .fetch(url, false)
            .await
            .expect("BrowserLadder must fall back to Chrome on Cloudflare mid-response drop");
        assert_eq!(page.status, 200);
        assert_eq!(
            cf_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "Chrome must be invoked via fetch_cloudflare"
        );
        assert_eq!(plain_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            page.protocol.as_deref(),
            Some("CDP; fallback=chrome; reason=blocked; status=403")
        );
        obscura_sim.shutdown().await;
    }

    #[test]
    fn browser_waf_config_maps_all_six_vendors_to_per_vendor_strategies() {
        for vendor in WafVendor::ALL {
            let (browser_vendor, strategy) = browser_waf_config(vendor);
            assert_eq!(browser_vendor.as_str(), vendor.as_str());
            assert_eq!(
                strategy.run_cloudflare_solver,
                vendor == WafVendor::Cloudflare
            );
            assert_eq!(
                strategy.challenge_settle_timeout_ms,
                vendor.strategy().challenge_settle_timeout_ms
            );
            assert_eq!(strategy.passive_wait_ms, vendor.strategy().passive_wait_ms);
            assert_eq!(
                strategy.max_settle_cycles,
                vendor.strategy().max_settle_cycles
            );
            assert_eq!(
                infer_waf_vendor_from_message(&format!(
                    "{} WAF challenge/block remained unresolved",
                    vendor.as_str()
                )),
                Some(vendor)
            );
        }
    }

    #[test]
    fn get_options_scales_navigation_timeout_beyond_30s() {
        let backend = CdpBackend::with_pool(
            BrowserSource::Endpoint("ws://127.0.0.1:9222/devtools/browser/test".into()),
            None,
            None,
            PageWait::default(),
            None,
            false,
            1,
        );
        let opts = backend.get_options(false, std::time::Duration::from_secs(120));
        assert_eq!(opts.navigation_timeout, std::time::Duration::from_secs(120));
    }
}
