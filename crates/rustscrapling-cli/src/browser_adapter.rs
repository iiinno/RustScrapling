//! Bridges the low-level CDP browser to the shared tiered fetch policy.
//! The default browser Page/FrameManager abstraction is never instantiated.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use rustscrapling_browser::{
    BrowserClient, BrowserGetOptions, InitScript, LaunchOptions, ObscuraOptions,
};
use rustscrapling_fetch::{
    BrowserBackend, BrowserFuture, BrowserLadder, FetchError, FetchErrorKind, FetchResponse,
    FetchTier,
};
use tokio::sync::{Mutex, RwLock, Semaphore};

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
        let lane = lane_sources(chrome_path, obscura_path, endpoint)?;
        let primary =
            CdpBackend::with_source(lane.primary.clone(), proxy.clone(), init_script.clone());
        let mut launched = vec![Arc::clone(&primary)];
        let backend: Arc<dyn BrowserBackend> = match lane.fallback {
            Some(source) => {
                let fallback = CdpBackend::with_source(source.clone(), proxy, init_script);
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

    /// Close every browser this lane launched, inside the runtime that owns it.
    pub async fn shutdown(&self) {
        for backend in &self.launched {
            backend.shutdown().await;
        }
    }
}

const DEFAULT_BROWSER_CONCURRENCY: usize = 4;
const MAX_BROWSER_CONCURRENCY: usize = 16;
const DEFAULT_OBSCURA_MAX_PAGES: u64 = 25;
const DEFAULT_CHROME_MAX_PAGES: u64 = 50;
const DEFAULT_MAX_RSS_MB: u64 = 512;

/// Concurrency and memory-recycling thresholds for a browser backend (#41, #43).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrowserRecyclePolicy {
    /// Maximum concurrent CDP targets open on one browser process.
    pub max_concurrency: usize,
    /// Recycle an owned browser after serving this many pages (`0` disables).
    pub max_pages: u64,
    /// Recycle an owned browser once its process-tree RSS exceeds this many bytes (`0` disables).
    pub max_rss_bytes: u64,
}

impl BrowserRecyclePolicy {
    fn for_source(source: &BrowserSource) -> Self {
        let max_concurrency = std::env::var("RUSTSCRAPLING_BROWSER_CONCURRENCY")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map(|n| n.clamp(1, MAX_BROWSER_CONCURRENCY))
            .unwrap_or(DEFAULT_BROWSER_CONCURRENCY);
        let default_pages = match source {
            BrowserSource::Obscura(_) => DEFAULT_OBSCURA_MAX_PAGES,
            BrowserSource::Chrome(_) => DEFAULT_CHROME_MAX_PAGES,
            BrowserSource::Endpoint(_) => 0,
        };
        let max_pages = std::env::var("RUSTSCRAPLING_BROWSER_MAX_PAGES")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(default_pages);
        let default_rss_mb = match source {
            BrowserSource::Endpoint(_) => 0,
            BrowserSource::Obscura(_) | BrowserSource::Chrome(_) => DEFAULT_MAX_RSS_MB,
        };
        let max_rss_mb = std::env::var("RUSTSCRAPLING_BROWSER_MAX_RSS_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(default_rss_mb);
        Self {
            max_concurrency,
            max_pages,
            max_rss_bytes: max_rss_mb.saturating_mul(1024 * 1024),
        }
    }
}

/// Shared handle to one live browser instance.
///
/// Concurrent fetches hold a shared `read()` guard so multiple CDP targets
/// navigate in parallel over the multiplexed WebSocket. Recycling or shutdown
/// acquires the exclusive `write()` guard, waiting cleanly for in-flight
/// fetches to finish before killing the child process and deleting its profile.
struct BrowserHandle {
    client: RwLock<Option<BrowserClient>>,
    pages_served: AtomicU64,
}

impl BrowserHandle {
    fn new(client: BrowserClient) -> Arc<Self> {
        Arc::new(Self {
            client: RwLock::new(Some(client)),
            pages_served: AtomicU64::new(0),
        })
    }

    async fn is_disconnected(&self) -> bool {
        let guard = self.client.read().await;
        guard.as_ref().is_none_or(BrowserClient::is_disconnected)
    }

    fn rss_bytes(&self) -> Option<u64> {
        child_processes_rss_bytes()
    }

    async fn shutdown(&self) {
        if let Some(client) = self.client.write().await.take() {
            let _ = client.shutdown().await;
        }
    }
}

struct BrowserSlot {
    current: Mutex<Option<Arc<BrowserHandle>>>,
    permits: Arc<Semaphore>,
}

impl BrowserSlot {
    fn new(concurrency: usize) -> Self {
        Self {
            current: Mutex::new(None),
            permits: Arc::new(Semaphore::new(concurrency.max(1))),
        }
    }
}

pub struct CdpBackend {
    source: BrowserSource,
    proxy: Option<String>,
    /// Upstream `init_script`, applied to every page either engine opens.
    init_script: Option<InitScript>,
    policy: BrowserRecyclePolicy,
    headless: BrowserSlot,
    headed: BrowserSlot,
}

impl CdpBackend {
    fn with_source(
        source: BrowserSource,
        proxy: Option<String>,
        init_script: Option<InitScript>,
    ) -> Arc<Self> {
        let policy = BrowserRecyclePolicy::for_source(&source);
        Self::with_source_and_policy(source, proxy, init_script, policy)
    }

    fn with_source_and_policy(
        source: BrowserSource,
        proxy: Option<String>,
        init_script: Option<InitScript>,
        policy: BrowserRecyclePolicy,
    ) -> Arc<Self> {
        let concurrency = policy.max_concurrency.clamp(1, MAX_BROWSER_CONCURRENCY);
        Arc::new(Self {
            source,
            proxy,
            init_script,
            policy,
            headless: BrowserSlot::new(concurrency),
            headed: BrowserSlot::new(concurrency),
        })
    }

    fn slot(&self, headed: bool) -> &BrowserSlot {
        if headed {
            &self.headed
        } else {
            &self.headless
        }
    }

    /// Close every browser this backend launched, inside the runtime that owns
    /// it. Relying on `Drop` at process exit left throwaway profiles behind,
    /// because the drop runs after the runtime and its child handles are gone.
    pub async fn shutdown(&self) {
        for slot in [&self.headless, &self.headed] {
            if let Some(handle) = slot.current.lock().await.take() {
                handle.shutdown().await;
            }
        }
    }

    /// Obtain a shared handle to a live browser, launching or relaunching only
    /// when absent or disconnected. The slot mutex is released immediately so
    /// concurrent requests never serialize behind one navigation (#41).
    async fn ensure_browser(&self, headed: bool) -> Result<Arc<BrowserHandle>, FetchError> {
        let slot = self.slot(headed);
        let mut guard = slot.current.lock().await;
        // A browser that died (crash, OOM kill) stays dead: without this a
        // long-lived daemon failed every later browser request until restart.
        // The dead client is shut down first so its throwaway profile goes.
        if let Some(existing) = guard.as_ref() {
            if existing.is_disconnected().await {
                if let Some(dead) = guard.take() {
                    tokio::spawn(async move {
                        dead.shutdown().await;
                    });
                }
            }
        }
        if let Some(handle) = guard.as_ref() {
            return Ok(Arc::clone(handle));
        }
        let client = match &self.source {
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
                BrowserClient::launch_obscura(launch).await
            }
            BrowserSource::Chrome(path) => {
                let mut launch = LaunchOptions::new(path);
                launch.headless = !headed;
                launch.proxy = self.proxy.clone();
                launch.extra_args = rustscrapling_browser::upstream_launch_args(!headed);
                launch.init_script = self.init_script.clone();
                BrowserClient::launch(launch).await
            }
        }
        .map_err(|e| failed(&format!("Could not initialize CDP browser: {e}")))?;
        let handle = BrowserHandle::new(client);
        *guard = Some(Arc::clone(&handle));
        Ok(handle)
    }

    /// Recycle an owned browser process once it crosses the page-count or RSS
    /// threshold (#43), retiring it asynchronously after in-flight pages finish.
    async fn maybe_recycle(&self, headed: bool, handle: &Arc<BrowserHandle>) {
        if matches!(self.source, BrowserSource::Endpoint(_)) {
            return;
        }
        let served = handle.pages_served.fetch_add(1, Ordering::Relaxed) + 1;
        let over_pages = self.policy.max_pages > 0 && served >= self.policy.max_pages;
        let over_rss = self.policy.max_rss_bytes > 0
            && handle
                .rss_bytes()
                .is_some_and(|rss| rss >= self.policy.max_rss_bytes);
        if !over_pages && !over_rss {
            return;
        }
        let mut guard = self.slot(headed).current.lock().await;
        if guard
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, handle))
        {
            if let Some(retired) = guard.take() {
                tokio::spawn(async move {
                    retired.shutdown().await;
                });
            }
        }
    }
}

/// Navigate `url` in a dedicated ephemeral CDP target and always close that
/// target before returning (#41, #43).
///
/// Using `open_page` directly bypasses `BrowserClient::default_page`'s mutex so
/// multiple concurrent requests run in parallel over one multiplexed WebSocket,
/// and closing the target after every fetch releases page DOM/JS heap memory.
async fn fetch_in_ephemeral_target(
    browser: &BrowserClient,
    url: &str,
    options: BrowserGetOptions,
) -> Result<rustscrapling_browser::BrowserResponse, rustscrapling_browser::BrowserError> {
    let tab = browser.open_page(options.capture_network).await?;
    let outcome = async {
        if let Some(settings) = &options.settings {
            tab.apply_settings(settings).await?;
        }
        tab.set_max_recorded_requests(options.max_recorded_requests)
            .await?;
        tab.navigate_with_referrer(url, options.navigation_timeout, options.referrer.as_deref())
            .await?;
        let body = tab.source().await?;
        let final_url = tab.current_url().await.unwrap_or_else(|_| url.to_owned());
        let network = if options.capture_network {
            tab.take_network().await
        } else {
            Vec::new()
        };
        let document = network
            .iter()
            .rev()
            .find(|entry| {
                entry.resource_type.as_deref() == Some("Document") && entry.status.is_some()
            })
            .or_else(|| network.iter().rev().find(|entry| entry.status.is_some()));
        let status = document.and_then(|entry| entry.status);
        let headers = document
            .map(|entry| entry.headers.clone())
            .unwrap_or_default();
        let blocked = rustscrapling_browser::detect_cloudflare(&body)
            .map(|_| rustscrapling_browser::BlockKind::CloudflareChallenge);
        Ok(rustscrapling_browser::BrowserResponse {
            status,
            final_url,
            body,
            headers,
            blocked,
            network,
        })
    }
    .await;
    let _ = tab.close().await;
    outcome
}

/// Sum resident set size (RSS) in bytes of all child processes owned by this
/// process (e.g. warmed Obscura/Chrome processes) on Linux via `/proc` (#43).
#[cfg(target_os = "linux")]
fn child_processes_rss_bytes() -> Option<u64> {
    let page_size = 4096u64;
    let self_pid = std::process::id();
    let mut visited = std::collections::HashSet::new();
    visited.insert(self_pid);
    let mut stack = Vec::new();
    if let Ok(tasks) = std::fs::read_dir(format!("/proc/{self_pid}/task")) {
        for entry in tasks.flatten() {
            if let Ok(children) = std::fs::read_to_string(entry.path().join("children")) {
                for child in children.split_whitespace() {
                    if let Ok(pid) = child.parse::<u32>() {
                        stack.push(pid);
                    }
                }
            }
        }
    }
    let mut total = 0u64;
    let mut any = false;
    while let Some(pid) = stack.pop() {
        if !visited.insert(pid) {
            continue;
        }
        if let Ok(statm) = std::fs::read_to_string(format!("/proc/{pid}/statm")) {
            if let Some(rss_pages) = statm
                .split_whitespace()
                .nth(1)
                .and_then(|v| v.parse::<u64>().ok())
            {
                total = total.saturating_add(rss_pages.saturating_mul(page_size));
                any = true;
            }
        }
        if let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) {
            for entry in tasks.flatten() {
                if let Ok(children) = std::fs::read_to_string(entry.path().join("children")) {
                    for child in children.split_whitespace() {
                        if let Ok(child_pid) = child.parse::<u32>() {
                            stack.push(child_pid);
                        }
                    }
                }
            }
        }
    }
    any.then_some(total)
}

#[cfg(not(target_os = "linux"))]
fn child_processes_rss_bytes() -> Option<u64> {
    None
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
            settings,
            referrer: Some("https://www.google.com/".into()),
            max_recorded_requests: rustscrapling_browser::UPSTREAM_MAX_RECORDED_REQUESTS,
        }
    }
}

impl BrowserBackend for CdpBackend {
    fn fetch<'a>(&'a self, url: &'a str, headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            let _permit = self
                .slot(headed)
                .permits
                .acquire()
                .await
                .map_err(|_| failed("browser concurrency semaphore closed"))?;
            let handle = self.ensure_browser(headed).await?;
            let result = {
                let guard = handle.client.read().await;
                let browser = guard
                    .as_ref()
                    .ok_or_else(|| failed("browser was shut down during request"))?;
                let response = fetch_in_ephemeral_target(browser, url, self.get_options(headed))
                    .await
                    .map_err(|e| failed(&format!("CDP navigation failed: {e}")))?;
                if response.blocked.is_some() {
                    // Upstream solves the interstitial before reporting a failure, so
                    // a Cloudflare page is retried through the same solver the MCP
                    // executor uses instead of being refused outright.
                    let page = browser
                        .open_page(false)
                        .await
                        .map_err(|e| failed(&format!("CDP could not open a page: {e}")))?;
                    let outcome = match page.navigate(url, std::time::Duration::from_secs(30)).await
                    {
                        Ok(()) => rustscrapling_browser::solve_cloudflare(&page, 30_000.0)
                            .await
                            .map_err(|e| failed(&format!("Cloudflare solve failed: {e}"))),
                        Err(error) => Err(failed(&format!("CDP navigation failed: {error}"))),
                    };
                    let reloaded = if outcome.is_ok() {
                        Some(
                            fetch_in_ephemeral_target(browser, url, self.get_options(headed)).await,
                        )
                    } else {
                        None
                    };
                    let _ = page.close().await;
                    if let Some(Ok(refreshed)) = reloaded {
                        if refreshed.blocked.is_none() {
                            let Some(status) = refreshed.status else {
                                return Err(failed("CDP did not supply an HTTP status"));
                            };
                            Ok(FetchResponse {
                                status,
                                final_url: refreshed.final_url,
                                headers: refreshed.headers.into_iter().collect(),
                                body: refreshed.body.into_bytes(),
                                tier: if headed {
                                    FetchTier::Headed
                                } else {
                                    FetchTier::Browser
                                },
                                protocol: Some("CDP".into()),
                            })
                        } else {
                            Err(FetchError {
                                kind: FetchErrorKind::Blocked,
                                message: "Browser received a CAPTCHA or challenge page".into(),
                                hint: "Site challenge remains unresolved; verify manually".into(),
                                status: response.status,
                            })
                        }
                    } else {
                        Err(FetchError {
                            kind: FetchErrorKind::Blocked,
                            message: "Browser received a CAPTCHA or challenge page".into(),
                            hint: "Site challenge remains unresolved; verify manually".into(),
                            status: response.status,
                        })
                    }
                } else {
                    let status = response.status.ok_or_else(|| FetchError {
                        kind: FetchErrorKind::Transport,
                        message: "CDP did not supply an HTTP status for this navigation".into(),
                        hint: "Enable network capture or inspect the page".into(),
                        status: None,
                    })?;
                    Ok(FetchResponse {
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
                }
            };
            self.maybe_recycle(headed, &handle).await;
            result
        })
    }
}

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

    #[test]
    fn default_recycle_policy_bounds_concurrency_pages_and_rss() {
        let obscura =
            BrowserRecyclePolicy::for_source(&BrowserSource::Obscura(PathBuf::from("/obscura")));
        assert!(obscura.max_concurrency >= 1 && obscura.max_concurrency <= MAX_BROWSER_CONCURRENCY);
        assert!(obscura.max_pages > 0);
        assert!(obscura.max_rss_bytes > 0);

        let endpoint = BrowserRecyclePolicy::for_source(&BrowserSource::Endpoint(
            "ws://127.0.0.1:9222/devtools/browser/x".into(),
        ));
        assert_eq!(endpoint.max_pages, 0);
        assert_eq!(endpoint.max_rss_bytes, 0);
    }
}
