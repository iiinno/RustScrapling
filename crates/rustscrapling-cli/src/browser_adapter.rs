//! Bridges the low-level CDP browser to the shared tiered fetch policy.
//! The default browser Page/FrameManager abstraction is never instantiated.

use std::path::PathBuf;
use std::sync::Arc;

use rustscrapling_browser::{
    BrowserClient, BrowserGetOptions, InitScript, LaunchOptions, ObscuraOptions, PageWait,
};
use rustscrapling_fetch::{clearance::CLEARANCE_COOKIE, Clearance};
use rustscrapling_fetch::{
    BrowserBackend, BrowserFuture, BrowserLadder, FetchError, FetchErrorKind, FetchResponse,
    FetchTier,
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
/// engine. Without one, Obscura (`RUSTSCRAPLING_OBSCURA_PATH` or `PATH`) is
/// preferred over a discovered Chrome/Chromium, which stays as the fallback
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
        obscura_executable(),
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
        let lane = lane_sources(chrome_path, obscura_path, endpoint)?;
        let primary = CdpBackend::with_source(
            lane.primary.clone(),
            proxy.clone(),
            init_script.clone(),
            wait.clone(),
        );
        let mut launched = vec![Arc::clone(&primary)];
        let backend: Arc<dyn BrowserBackend> = match lane.fallback {
            Some(source) => {
                let fallback = CdpBackend::with_source(source.clone(), proxy, init_script, wait);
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
        Some(Arc::new(Self { backend, launched }))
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

    /// Close every browser this lane launched, inside the runtime that owns it.
    pub async fn shutdown(&self) {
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
    /// Headless browsers, each with its own process, guard and serialized
    /// default page; requests run in parallel across them (#41). They are
    /// launched only when that many requests overlap.
    headless: Vec<Mutex<Option<BrowserClient>>>,
    /// Bounds the requests holding a headless browser to the pool size.
    headless_permits: tokio::sync::Semaphore,
    /// Set while background pre-warming holds `headless[0]`, so an arriving
    /// request awaits that slot instead of spawning a duplicate Chrome.
    warming: std::sync::atomic::AtomicBool,
    warmup_task: std::sync::Mutex<Option<tokio::task::AbortHandle>>,
    /// Memory (bytes) above which a browser is replaced (#43).
    recycle_bytes: std::sync::atomic::AtomicU64,
    headed: Mutex<Option<BrowserClient>>,
}

/// A browser held for one request: its slot stays locked, and the pool permit
/// taken, until the lease drops.
struct BrowserLease<'a> {
    browser: tokio::sync::MutexGuard<'a, Option<BrowserClient>>,
    _permit: Option<tokio::sync::SemaphorePermit<'a>>,
}

impl std::ops::Deref for BrowserLease<'_> {
    type Target = Option<BrowserClient>;
    fn deref(&self) -> &Self::Target {
        &self.browser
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
    fn with_source(
        source: BrowserSource,
        proxy: Option<String>,
        init_script: Option<InitScript>,
        wait: PageWait,
    ) -> Arc<Self> {
        Self::with_pool(source, proxy, init_script, wait, pool_size())
    }

    fn with_pool(
        source: BrowserSource,
        proxy: Option<String>,
        init_script: Option<InitScript>,
        wait: PageWait,
        size: usize,
    ) -> Arc<Self> {
        Arc::new(Self {
            source,
            public_only: crate::policy::public_only(),
            proxy,
            init_script,
            wait,
            headless: (0..size).map(|_| Mutex::new(None)).collect(),
            headless_permits: tokio::sync::Semaphore::new(size),
            warming: std::sync::atomic::AtomicBool::new(false),
            warmup_task: std::sync::Mutex::new(None),
            recycle_bytes: std::sync::atomic::AtomicU64::new(recycle_threshold()),
            headed: Mutex::new(None),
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
            if let Ok(guard) = backend.ensure_browser(guard, false).await {
                if let Some(client) = guard.as_ref() {
                    let options = backend.get_options(false);
                    let _ = client
                        .prepare_default_page(options.capture_network, options.settings.as_ref())
                        .await;
                }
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
                if let Some(client) = guard.take() {
                    let _ = client.shutdown().await;
                }
            }
        }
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
                if guard.is_some() {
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
                    Some(free) if slot0.is_none() => {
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
        mut guard: tokio::sync::MutexGuard<'a, Option<BrowserClient>>,
        headed: bool,
    ) -> Result<tokio::sync::MutexGuard<'a, Option<BrowserClient>>, FetchError> {
        // A browser that died (crash, OOM kill) stays dead: without this a
        // long-lived daemon failed every later browser request until restart.
        // The dead client is shut down first so its throwaway profile goes.
        if guard.as_ref().is_some_and(BrowserClient::is_disconnected) {
            if let Some(dead) = guard.take() {
                let _ = dead.shutdown().await;
            }
        }
        // A long-lived browser keeps the memory of heavy pages it no longer
        // shows (#43). The slot is locked, so no request is on this browser;
        // it is replaced before the next one instead of growing until the
        // OOM killer takes the daemon's whole pool.
        if guard
            .as_ref()
            .and_then(BrowserClient::process_id)
            .and_then(process_tree_rss)
            .is_some_and(|rss| {
                rss > self
                    .recycle_bytes
                    .load(std::sync::atomic::Ordering::Relaxed)
            })
        {
            if let Some(grown) = guard.take() {
                let _ = grown.shutdown().await;
            }
        }
        if guard.is_none() {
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
                    launch.proxy = self.proxy.clone();
                    launch.extra_args = rustscrapling_browser::upstream_launch_args(!headed);
                    launch.init_script = self.init_script.clone();
                    if self.public_only {
                        launch.net_guard = Some(public_net_guard());
                    }
                    BrowserClient::launch(launch).await
                }
            }
            .map_err(|e| FetchError {
                // An engine that cannot start is the one failure the ladder
                // hands to the other engine (D-041).
                kind: FetchErrorKind::BrowserUnavailable,
                ..failed(&format!("Could not initialize CDP browser: {e}"))
            })?;
            *guard = Some(client);
        }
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
    }
}

fn failed(message: &str) -> FetchError {
    FetchError {
        kind: FetchErrorKind::Browser,
        message: message.into(),
        hint: "Check --obscura-path, --chrome-path, --cdp-url, proxy, and browser permissions"
            .into(),
        status: None,
    }
}

impl CdpBackend {
    /// Upstream StealthyFetcher defaults: Google referrer, 30 s navigation,
    /// and — for browsers launched here (not attached via CDP) — the
    /// headless UA fix and a 1920x1080 viewport.
    fn get_options(&self, headed: bool) -> BrowserGetOptions {
        let settings = match self.source {
            BrowserSource::Endpoint(_) => None,
            BrowserSource::Obscura(_) | BrowserSource::Chrome(_) => {
                Some(rustscrapling_browser::PageSettings {
                    headless: !headed,
                    viewport: Some((1920, 1080)),
                    ..Default::default()
                })
            }
        };
        BrowserGetOptions {
            navigation_timeout: std::time::Duration::from_secs(30),
            capture_network: true,
            capture_network_bodies: false,
            settings,
            referrer: Some("https://www.google.com/".into()),
            max_recorded_requests: rustscrapling_browser::UPSTREAM_MAX_RECORDED_REQUESTS,
            wait: self.wait.clone(),
        }
    }
}

impl BrowserBackend for CdpBackend {
    fn fetch<'a>(&'a self, url: &'a str, headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            let browser = self.lease(headed).await?;
            let client = browser.as_ref().expect("initialized browser");
            // Clear any stale egress-guard refusals from a previously cancelled
            // speculative navigation so they are never attributed to this page.
            let _ = client.take_blocked_destinations();
            let options = self.get_options(headed);
            let fetched = match self.source {
                // Obscura cannot clear a Cloudflare challenge; its page goes
                // back as it is, and the ladder sends a challenge to Chrome.
                BrowserSource::Obscura(_) => client.get(url, options).await,
                // Chrome clears the challenge on the same navigation, as
                // upstream `solve_cloudflare` does (D-041).
                BrowserSource::Chrome(_) | BrowserSource::Endpoint(_) => {
                    client
                        .get_solving_cloudflare(url, options, CLOUDFLARE_SOLVE_TIMEOUT_MS)
                        .await
                }
            }
            .map_err(|error| match error {
                rustscrapling_browser::BrowserError::Blocked(message) => FetchError {
                    kind: FetchErrorKind::Blocked,
                    message,
                    hint: "Site challenge remains unresolved; verify manually".into(),
                    status: None,
                },
                other => failed(&format!("CDP navigation failed: {other}")),
            });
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
            let response = fetched?;
            let status = response.status.ok_or_else(|| FetchError {
                kind: FetchErrorKind::Transport,
                message: "CDP did not supply an HTTP status for this navigation".into(),
                hint: "Enable network capture or inspect the page".into(),
                status: None,
            })?;
            // Chrome launched here hands over the Cloudflare clearance it holds
            // for the page, for the fetcher to replay over HTTP (D-049). An
            // attached browser (`--cdp-url`) is the user's own: nothing is
            // taken from it.
            let clearance = if matches!(self.source, BrowserSource::Chrome(_))
                && response.blocked.is_none()
                && (200..300).contains(&status)
            {
                browser_clearance(client, &response.final_url).await
            } else {
                None
            };
            // A page that is still a challenge or a refusal is returned with
            // its status; the fetch policy judges it (`content_defect`).
            Ok(FetchResponse {
                clearance,
                status,
                final_url: response.final_url,
                headers: response.headers.into_iter().collect(),
                body: response.body.into_bytes(),
                tier: if headed {
                    FetchTier::Headed
                } else {
                    FetchTier::Browser
                },
                protocol: Some("CDP".into()),
            })
        })
    }
}

/// The `cf_clearance` cookie `client` holds for `page_url`, with the agent of
/// the page it was issued on. A failed read only costs the replay.
async fn browser_clearance(client: &BrowserClient, page_url: &str) -> Option<Clearance> {
    let cookies = client.save_cookies().await.ok()?.cookies;
    if !cookies
        .iter()
        .any(|cookie| cookie.get("name").and_then(|name| name.as_str()) == Some(CLEARANCE_COOKIE))
    {
        return None;
    }
    let user_agent = client.default_page_user_agent().await.ok()??;
    Clearance::from_cdp_cookies(&cookies, page_url, &user_agent)
}

/// Upstream `solve_cloudflare` uses the page timeout (30 s by default).
const CLOUDFLARE_SOLVE_TIMEOUT_MS: f64 = 30_000.0;

fn obscura_executable() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("RUSTSCRAPLING_OBSCURA_PATH") {
        let executable = PathBuf::from(path);
        if executable.is_file() {
            return Some(executable);
        }
    }
    let name = if cfg!(windows) {
        "obscura.exe"
    } else {
        "obscura"
    };
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(name))
            .find(|path| path.is_file())
    })
}

fn chrome_executable() -> Option<PathBuf> {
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
            1,
        );
        let pid = || async {
            backend.headless[0]
                .lock()
                .await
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
            backend.headless[0].lock().await.is_some(),
            "slot 0 should hold the pre-warmed Chrome"
        );
        assert!(
            backend.headless[1].lock().await.is_none(),
            "a second Chrome must not have launched while slot 0 was warming"
        );
        backend.shutdown().await;
    }
}
