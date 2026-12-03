//! Bridges the low-level CDP browser to the shared tiered fetch policy.
//! The default browser Page/FrameManager abstraction is never instantiated.

use std::path::PathBuf;
use std::sync::Arc;

use rustscrapling_browser::{
    BrowserAction, BrowserClient, BrowserGetOptions, ElementState, InitScript, LaunchOptions,
    LoadState, ObscuraOptions,
};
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
/// Post-navigation rendering wait policy for browser fetches (`--network-idle`,
/// `--wait`, `--wait-selector`). Even with all fields off/None, a thin 2xx HTML
/// shell (< 120 visible chars) automatically waits best-effort for network idle
/// so JS-rendered SPAs can hydrate before returning.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BrowserWaitPolicy {
    pub network_idle: bool,
    pub wait_ms: Option<u64>,
    pub wait_selector: Option<String>,
}

impl BrowserWaitPolicy {
    pub fn is_explicit(&self) -> bool {
        self.network_idle || self.wait_ms.is_some() || self.wait_selector.is_some()
    }
}

/// Bounded best-effort network-idle wait (8 s) so pages with persistent
/// analytics/websockets never consume the full 30 s fetch deadline.
const NETWORK_IDLE_WAIT_MS: f64 = 8_000.0;
const WAIT_SELECTOR_TIMEOUT_MS: f64 = 10_000.0;
const MIN_HYDRATED_HTML_TEXT: usize = 120;

pub struct BrowserLane {
    backend: Arc<dyn BrowserBackend>,
    launched: Vec<Arc<CdpBackend>>,
}

impl BrowserLane {
    /// Build the configured browsers with the default wait policy.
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
            BrowserWaitPolicy::default(),
        )
    }

    /// Build the configured browsers with an explicit [`BrowserWaitPolicy`].
    pub fn open_with_wait(
        chrome_path: Option<PathBuf>,
        obscura_path: Option<PathBuf>,
        endpoint: Option<String>,
        proxy: Option<String>,
        init_script: Option<InitScript>,
        wait: BrowserWaitPolicy,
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
    wait: BrowserWaitPolicy,
    headless: Mutex<Option<BrowserClient>>,
    headed: Mutex<Option<BrowserClient>>,
}

impl CdpBackend {
    fn with_source(
        source: BrowserSource,
        proxy: Option<String>,
        init_script: Option<InitScript>,
        wait: BrowserWaitPolicy,
    ) -> Arc<Self> {
        Arc::new(Self {
            source,
            public_only: crate::policy::public_only(),
            proxy,
            init_script,
            wait,
            headless: Mutex::new(None),
            headed: Mutex::new(None),
        })
    }

    /// Close every browser this backend launched, inside the runtime that owns
    /// it. Relying on `Drop` at process exit left throwaway profiles behind,
    /// because the drop runs after the runtime and its child handles are gone.
    pub async fn shutdown(&self) {
        for slot in [&self.headless, &self.headed] {
            if let Some(client) = slot.lock().await.take() {
                let _ = client.shutdown().await;
            }
        }
    }

    async fn ensure_browser(
        &self,
        headed: bool,
    ) -> Result<tokio::sync::MutexGuard<'_, Option<BrowserClient>>, FetchError> {
        let slot = if headed { &self.headed } else { &self.headless };
        let mut guard = slot.lock().await;
        // A browser that died (crash, OOM kill) stays dead: without this a
        // long-lived daemon failed every later browser request until restart.
        // The dead client is shut down first so its throwaway profile goes.
        if guard.as_ref().is_some_and(BrowserClient::is_disconnected) {
            if let Some(dead) = guard.take() {
                let _ = dead.shutdown().await;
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
            settings,
            referrer: Some("https://www.google.com/".into()),
            max_recorded_requests: rustscrapling_browser::UPSTREAM_MAX_RECORDED_REQUESTS,
        }
    }
}

impl BrowserBackend for CdpBackend {
    fn fetch<'a>(&'a self, url: &'a str, headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            let browser = self.ensure_browser(headed).await?;
            let client = browser.as_ref().expect("initialized browser");
            let options = self.get_options(headed);
            let fetched = if self.wait.is_explicit() {
                fetch_with_wait_policy(client, url, &options, &self.wait).await
            } else {
                match self.source {
                    // Obscura cannot clear a Cloudflare challenge; its page goes
                    // back as it is, and the ladder sends a challenge to Chrome.
                    BrowserSource::Obscura(_) => client.get(url, options.clone()).await,
                    // Chrome clears the challenge on the same navigation, as
                    // upstream `solve_cloudflare` does (D-041).
                    BrowserSource::Chrome(_) | BrowserSource::Endpoint(_) => {
                        client
                            .get_solving_cloudflare(
                                url,
                                options.clone(),
                                CLOUDFLARE_SOLVE_TIMEOUT_MS,
                            )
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
                })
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
            let mut response = fetched?;
            // Automatic JS hydration guard: when a 2xx non-blocked page arrives
            // as a thin HTML shell (< 120 visible chars) with no explicit wait
            // flags, wait best-effort for network idle so SPA frameworks finish
            // rendering before returning.
            if !self.wait.is_explicit()
                && response.blocked.is_none()
                && response.status.is_some_and(|s| (200..300).contains(&s))
                && is_thin_html_shell(&response.body)
            {
                let auto_wait = BrowserWaitPolicy {
                    network_idle: true,
                    wait_ms: None,
                    wait_selector: None,
                };
                let hydrated = fetch_with_wait_policy(client, url, &options, &auto_wait).await;
                let refused = client.take_blocked_destinations();
                if !refused.is_empty() {
                    return Err(public_only_refusal(&format!(
                        "refused internal destinations: {}",
                        refused.join(", ")
                    )));
                }
                if let Ok(hydrated) = hydrated {
                    if hydrated.blocked.is_none()
                        && visible_html_text_len(&hydrated.body)
                            > visible_html_text_len(&response.body)
                    {
                        response = hydrated;
                    }
                }
            }
            let status = response.status.ok_or_else(|| FetchError {
                kind: FetchErrorKind::Transport,
                message: "CDP did not supply an HTTP status for this navigation".into(),
                hint: "Enable network capture or inspect the page".into(),
                status: None,
            })?;
            // A page that is still a challenge or a refusal is returned with
            // its status; the fetch policy judges it (`content_defect`).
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
        })
    }
}

/// Upstream `solve_cloudflare` uses the page timeout (30 s by default).
const CLOUDFLARE_SOLVE_TIMEOUT_MS: f64 = 30_000.0;

/// Navigate on a dedicated page and apply the requested post-load wait steps
/// (`network_idle`, `wait_selector`, `wait_ms`) before reading the DOM source.
async fn fetch_with_wait_policy(
    client: &BrowserClient,
    url: &str,
    options: &BrowserGetOptions,
    wait: &BrowserWaitPolicy,
) -> Result<rustscrapling_browser::BrowserResponse, FetchError> {
    let page = client
        .open_page(options.capture_network)
        .await
        .map_err(|e| failed(&format!("CDP could not open a page: {e}")))?;
    let outcome = async {
        if let Some(settings) = &options.settings {
            page.apply_settings(settings)
                .await
                .map_err(|e| failed(&format!("CDP settings failed: {e}")))?;
        }
        page.set_max_recorded_requests(options.max_recorded_requests)
            .await
            .map_err(|e| failed(&format!("CDP network config failed: {e}")))?;
        page.navigate_with_referrer(url, options.navigation_timeout, options.referrer.as_deref())
            .await
            .map_err(|e| failed(&format!("CDP navigation failed: {e}")))?;
        if wait.network_idle {
            // Best-effort network idle, matching upstream StealthyFetcher: a
            // page with long-lived polling/analytics still returns its DOM.
            let _ = page
                .run_actions(
                    &[BrowserAction::WaitLoad {
                        state: LoadState::NetworkIdle,
                        timeout_ms: NETWORK_IDLE_WAIT_MS,
                    }],
                    false,
                )
                .await;
        }
        if let Some(selector) = &wait.wait_selector {
            page.run_actions(
                &[BrowserAction::WaitElement {
                    target: selector.clone(),
                    state: ElementState::Visible,
                    timeout_ms: WAIT_SELECTOR_TIMEOUT_MS,
                }],
                false,
            )
            .await
            .map_err(|e| FetchError {
                kind: FetchErrorKind::Timeout,
                message: format!("Timed out waiting for selector `{selector}`: {e}"),
                hint: "Check --wait-selector or increase --timeout".into(),
                status: None,
            })?;
        }
        if let Some(ms) = wait.wait_ms.filter(|&ms| ms > 0) {
            let _ = page
                .run_actions(
                    &[BrowserAction::WaitTime {
                        milliseconds: ms as f64,
                    }],
                    false,
                )
                .await;
        }
        let body = page
            .source()
            .await
            .map_err(|e| failed(&format!("CDP could not read page source: {e}")))?;
        let final_url = page.current_url().await.unwrap_or_else(|_| url.to_owned());
        let network = if options.capture_network {
            page.take_network().await
        } else {
            Vec::new()
        };
        let doc = network
            .iter()
            .rev()
            .find(|entry| {
                entry.resource_type.as_deref() == Some("Document") && entry.url == final_url
            })
            .or_else(|| {
                network
                    .iter()
                    .rev()
                    .find(|entry| entry.resource_type.as_deref() == Some("Document"))
            })
            .or_else(|| network.iter().rev().find(|entry| entry.url == final_url))
            .or_else(|| network.last());
        let status = doc.and_then(|entry| entry.status);
        let headers = doc.map(|entry| entry.headers.clone()).unwrap_or_default();
        let blocked = rustscrapling_browser::detect_block(&body, status, &headers);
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
    let _ = page.close().await;
    outcome
}

fn visible_html_text_len(body: &str) -> usize {
    let mut visible = 0usize;
    let mut in_tag = false;
    let mut in_ignored: Option<&'static str> = None;
    let bytes = body.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if let Some(end_tag) = in_ignored {
            if bytes[i..].len() >= end_tag.len()
                && bytes[i..i + end_tag.len()].eq_ignore_ascii_case(end_tag.as_bytes())
            {
                i += end_tag.len();
                in_ignored = None;
                continue;
            }
            i += 1;
            continue;
        }
        if !in_tag && bytes[i] == b'<' {
            if bytes[i..].starts_with(b"<!--") {
                if let Some(end) = body[i + 4..].find("-->") {
                    i += 4 + end + 3;
                    continue;
                }
                break;
            }
            let rest = &bytes[i + 1..];
            for (open, close) in [
                ("script", "</script>"),
                ("style", "</style>"),
                ("noscript", "</noscript>"),
            ] {
                if rest.len() >= open.len()
                    && rest[..open.len()].eq_ignore_ascii_case(open.as_bytes())
                    && rest
                        .get(open.len())
                        .is_none_or(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
                {
                    if let Some(gt) = body[i..].find('>') {
                        i += gt + 1;
                        in_ignored = Some(close);
                    } else {
                        i = bytes.len();
                    }
                    break;
                }
            }
            if in_ignored.is_some() {
                continue;
            }
            in_tag = true;
            i += 1;
            continue;
        }
        if in_tag {
            if bytes[i] == b'>' {
                in_tag = false;
            }
            i += 1;
            continue;
        }
        if let Some(ch) = body[i..].chars().next() {
            if !ch.is_whitespace() {
                visible += 1;
            }
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    visible
}

fn is_thin_html_shell(body: &str) -> bool {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return true;
    }
    let looks_html = trimmed.contains('<') && trimmed.contains('>');
    looks_html && visible_html_text_len(trimmed) < MIN_HYDRATED_HTML_TEXT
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
    fn wait_policy_explicit_detection_and_thin_shell_check() {
        assert!(!BrowserWaitPolicy::default().is_explicit());
        assert!(BrowserWaitPolicy {
            network_idle: true,
            ..Default::default()
        }
        .is_explicit());
        assert!(BrowserWaitPolicy {
            wait_ms: Some(500),
            ..Default::default()
        }
        .is_explicit());
        assert!(BrowserWaitPolicy {
            wait_selector: Some("#content".into()),
            ..Default::default()
        }
        .is_explicit());

        assert!(is_thin_html_shell(
            "<html><head><script>window.__DATA__ = 'long payload ignored as visible text 1234567890 1234567890 1234567890';</script></head><body><div id='root'>Loading...</div></body></html>"
        ));
        assert!(!is_thin_html_shell(r#"{"status":"ok"}"#));
        let hydrated = format!(
            "<html><body><main>{}</main></body></html>",
            "Rendered JavaScript article content. ".repeat(10)
        );
        assert!(!is_thin_html_shell(&hydrated));
    }
}
