//! Browser fetching using Chromium DevTools Protocol (CDP).
//!
//! D-007: the stealth path sends commands directly through the WebSocket
//! transport with chromiumoxide_cdp 0.9 types. It never initializes
//! chromiumoxide's Page/FrameManager, which unconditionally enables Runtime.
//! Runtime is never enabled, not even by the explicit `evaluate` operation:
//! `Runtime.evaluate` returns its result without the domain being enabled.

mod actions;
mod ad_domains;
pub mod cloudflare;
pub mod init_script;
pub mod installed;
mod keys;
mod net_guard;
pub mod network;
mod options;
pub mod pre_extract;
pub mod proxy;
pub mod sandbox;
mod settings;
mod state;
mod transport;
pub mod waf;

pub use actions::{
    ActionError, BrowserAction, ElementState, LoadState, MouseButton, PointerTarget,
};
pub use ad_domains::{ad_domains, resolve_blocked_domains, AD_DOMAINS};
pub use cloudflare::{detect_cloudflare, solve_cloudflare, CloudflareChallenge};
pub use init_script::{InitScript, InitScriptError, INIT_SCRIPT_CDP_METHOD};
pub use net_guard::{
    AddressPolicy, DestinationResolver, GuardResolving, NetGuard, RelayLimits, RunningNetGuard,
    SystemResolver, MAX_CONCURRENT_CONNECTIONS, RELAY_IDLE_TIMEOUT, RELAY_MAX_LIFETIME,
};
pub use network::{
    NetworkRecord, UPSTREAM_MAX_BODY_BYTES, UPSTREAM_MAX_RECORDED_REQUESTS,
    UPSTREAM_MAX_TOTAL_BODY_BYTES,
};
pub use options::{
    parse_additional_args, AdditionalArgs, AdditionalArgsError, Geolocation,
    SUPPORTED_ADDITIONAL_ARGS, UNSUPPORTED_ADDITIONAL_ARGS,
};
pub use pre_extract::{
    PerformedAction, PerformedActionKind, PreExtractOptions, DEFAULT_MAX_EXPAND_CLICKS,
    DEFAULT_MAX_SCROLL_STEPS,
};
pub use proxy::{construct_proxy_dict, ProxyAuth, ProxyConfig, ProxyError, ProxySecret};
pub use sandbox::{
    check_sandbox_availability, chrome_no_sandbox_from_env, evaluate_sandbox_status,
    is_sandbox_launch_failure, parse_env_opt_in, SandboxCheck, CHROME_NO_SANDBOX_ENV,
    CHROME_SANDBOX_DISABLED_WARNING, CHROME_SANDBOX_HINT,
};
pub use settings::{
    fingerprint_for, host_matches_domain, is_tracker_url, is_waf_challenge_url,
    merge_feature_switches, navigator_languages_for_accept_language, upstream_launch_args,
    Fingerprint, PageSettings, SmartResourceFilter, DISABLED_RESOURCE_TYPES, DNS_OVER_HTTPS_FLAG,
    FINGERPRINTS, PLAYWRIGHT_HEADLESS_SWITCHES, PLAYWRIGHT_SWITCHES, TRACKER_BLOCKLIST_HOSTS,
    TRACKER_BLOCKLIST_HOST_PATHS, UPSTREAM_LAUNCH_ARGS, UPSTREAM_VIEWPORT, WAF_ALLOWLIST_HOSTS,
    WAF_ALLOWLIST_HOST_PATHS, WAF_ALLOWLIST_PATH_PREFIXES,
};
pub use state::{
    canonical_origin, parse_state, read_state_file, validate_state, write_state_file,
    BrowserOriginState, BrowserState, LocalStorageItem, MAX_LOCAL_STORAGE_ITEMS,
    MAX_LOCAL_STORAGE_NAME_BYTES, MAX_ORIGIN_BYTES, MAX_STATE_BYTES, MAX_STATE_COOKIES,
    MAX_STATE_ORIGINS,
};
pub use transport::{BrowserError, CdpEvent};
pub use waf::{detect_waf_body, solve_waf_challenge, WafChallengeVendor, WafSolveStrategy};

pub(crate) use network::{
    classify_request_type, is_empty_response, redact_network_url, sanitized_api_body,
    sanitized_request_body, InFlightResource, NetworkCapture, MAX_NETWORK_BODY_BYTES,
};

use chromiumoxide_cdp::cdp::browser_protocol::{dom, target};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tokio::time::sleep;
use transport::Connection;

#[derive(Debug, Clone)]
pub struct LaunchOptions {
    pub chrome_path: PathBuf,
    pub headless: bool,
    /// Chromium command-line proxy URI (host:port or scheme://host:port).
    /// Chrome cannot carry credentials on this switch, so a proxy that needs
    /// them also sets [`Self::proxy_auth`].
    pub proxy: Option<String>,
    /// Credentials for [`Self::proxy`], supplied over CDP
    /// (`Fetch.authRequired` → `Fetch.continueWithAuth`) instead of the
    /// command line, where any process of this user could read them.
    pub proxy_auth: Option<ProxyAuth>,
    pub extra_args: Vec<String>,
    /// D-027 destination guard. When set, the browser is launched behind a
    /// loopback checking proxy that is its only egress, and a caller-supplied
    /// `proxy` is refused (it would resolve destinations itself).
    pub net_guard: Option<NetGuard>,
    /// Upstream `init_script`: a JavaScript file run in every new document
    /// before the document's own scripts.
    pub init_script: Option<InitScript>,
    /// Explicitly opt in to passing `--no-sandbox` to Chrome (off by default;
    /// see DECISIONS D-011 and Issue #148).
    pub no_sandbox: bool,
}

impl LaunchOptions {
    pub fn new(chrome_path: impl Into<PathBuf>) -> Self {
        Self {
            chrome_path: chrome_path.into(),
            headless: true,
            proxy: None,
            proxy_auth: None,
            extra_args: Vec::new(),
            net_guard: None,
            init_script: None,
            no_sandbox: false,
        }
    }
}

/// Build the Chromium command-line arguments for a [`LaunchOptions`] launch
/// (excluding destination-guard switches appended right after). `--no-sandbox`
/// is never added unless `options.no_sandbox` is explicitly `true` (D-011).
pub fn chrome_launch_args(options: &LaunchOptions, profile: &Path) -> Vec<String> {
    let mut args = vec![
        format!("--user-data-dir={}", profile.display()),
        "--remote-debugging-port=0".to_owned(),
        "--no-first-run".to_owned(),
        "--no-default-browser-check".to_owned(),
        "--disable-background-networking".to_owned(),
        window_size_switch().to_owned(),
        "about:blank".to_owned(),
    ];
    if options.headless {
        args.push("--headless=new".to_owned());
    }
    if let Some(proxy) = &options.proxy {
        args.push(format!("--proxy-server={proxy}"));
    }
    for arg in merge_feature_switches(&options.extra_args) {
        args.push(arg);
    }
    if options.no_sandbox && !args.iter().any(|a| a == "--no-sandbox") {
        args.push("--no-sandbox".to_owned());
    }
    args
}

/// Options for launching an Obscura (`obscura serve`) CDP server.
#[derive(Debug, Clone)]
pub struct ObscuraOptions {
    pub obscura_path: PathBuf,
    /// Passed to `obscura serve --proxy`.
    pub proxy: Option<String>,
    /// `--stealth`: consistent fingerprint, plus TLS impersonation and
    /// tracker blocking when Obscura was built with the `stealth` feature.
    pub stealth: bool,
    /// `--allow-private-network`: Obscura blocks loopback and private
    /// destinations by default (SSRF guard). The launch paths here fetch
    /// deterministic localhost fixtures, and Chrome — the fallback browser —
    /// does not block them either, so parity requires allowing them. Callers
    /// that need Obscura's stricter default can turn this off.
    pub allow_private_network: bool,
    /// D-027 destination guard: `obscura serve --proxy` points at the guard's
    /// loopback proxy, and `--allow-private-network` is implied because the
    /// proxy itself is loopback (a caller-supplied `proxy` is refused).
    pub net_guard: Option<NetGuard>,
    /// Upstream `init_script`. Obscura v0.2.7 implements the same CDP command
    /// Chrome does (`addScriptToEvaluateOnNewDocument`), so the script is
    /// registered per page here too, never silently dropped.
    pub init_script: Option<InitScript>,
}

impl ObscuraOptions {
    pub fn new(obscura_path: impl Into<PathBuf>) -> Self {
        Self {
            obscura_path: obscura_path.into(),
            proxy: None,
            stealth: true,
            allow_private_network: true,
            net_guard: None,
            init_script: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct BrowserGetOptions {
    pub navigation_timeout: Duration,
    pub capture_network: bool,
    /// Whether [`BrowserClient::get`] fetches textual XHR/Fetch response and
    /// request bodies over CDP after navigation. Callers that only need the
    /// final document status and headers can disable this to avoid extra CDP
    /// round-trips on ad-heavy pages.
    pub capture_network_bodies: bool,
    /// Applied once when the reusable default page is created (upstream
    /// session settings such as the headless UA fix and 1920x1080 viewport).
    pub settings: Option<PageSettings>,
    /// Navigation referrer (upstream `google_search` uses Google's).
    pub referrer: Option<String>,
    /// Upstream `max_recorded_requests`: how many network responses the page
    /// keeps while `record_requests`/`capture_network` is on.
    pub max_recorded_requests: usize,
    /// What to wait for after the load (and after a Cloudflare solve) before
    /// the page is read: upstream `network_idle`, `wait` and `wait_selector`.
    pub wait: PageWait,
    /// Opt-in WAF-safe resource and tracker filter for this navigation.
    /// Defaults to disabled to preserve upstream parity.
    pub resource_filter: SmartResourceFilter,
    /// Bounded pre-extraction interaction pass (consent banner dismissal,
    /// in-page prose expand buttons, and lazy-load scrolling; #133).
    pub pre_extract: PreExtractOptions,
}

/// Upstream's post-load waits, applied on the page that was navigated.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PageWait {
    pub network_idle: bool,
    pub wait_ms: Option<u64>,
    pub wait_selector: Option<String>,
}

impl PageWait {
    /// Whether the caller asked for any wait.
    pub fn is_requested(&self) -> bool {
        self.network_idle || self.wait_ms.is_some() || self.wait_selector.is_some()
    }
}

/// Network-idle budget: polling or analytics can keep a page busy forever,
/// so the wait gives up and the page is read as it is.
const NETWORK_IDLE_WAIT_MS: f64 = 8_000.0;
/// A page whose main region has fewer visible characters than this after the
/// load is still rendering (a JavaScript shell); it is given time to render
/// unasked (#38).
const THIN_PAGE_TEXT: u64 = 120;
/// How long a thin page is given to render, and how often it is checked.
const CONTENT_WAIT_MS: u64 = 8_000;
const CONTENT_POLL: Duration = Duration::from_millis(300);
/// Poll cadence and quiet threshold after a solved Cloudflare challenge.
/// `SOLVED_PAGE_QUIET` stays above 1 s so delayed fetches started shortly
/// after load are still observed, while ending quickly on static short pages.
const SOLVED_CONTENT_POLL: Duration = Duration::from_millis(100);
const SOLVED_PAGE_QUIET: Duration = Duration::from_millis(1_200);

impl Default for BrowserGetOptions {
    fn default() -> Self {
        Self {
            navigation_timeout: Duration::from_secs(15),
            capture_network: true,
            capture_network_bodies: true,
            settings: None,
            referrer: None,
            max_recorded_requests: UPSTREAM_MAX_RECORDED_REQUESTS,
            wait: PageWait::default(),
            resource_filter: SmartResourceFilter::default(),
            pre_extract: PreExtractOptions::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BlockKind {
    CloudflareChallenge,
    Captcha,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserResponse {
    /// File and data URLs have no HTTP status. Network capture may be disabled.
    pub status: Option<u16>,
    pub final_url: String,
    pub body: String,
    pub headers: BTreeMap<String, String>,
    pub blocked: Option<BlockKind>,
    pub network: Vec<NetworkRecord>,
    /// Pre-extraction interactions performed before DOM capture (#133).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<PerformedAction>,
    /// Uncaught JS exceptions captured passively via `Runtime.exceptionThrown`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub js_exceptions: Vec<String>,
}

/// Last observed top-level document response from CDP network events, retained
/// even when navigation or DOM reading drops mid-response (#149).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ObservedDocument {
    pub url: String,
    pub status: Option<u16>,
    pub headers: BTreeMap<String, String>,
    pub body: Option<String>,
    pub failed: Option<String>,
}

const MAX_SCREENSHOT_BASE64_BYTES: usize = 8 * 1024 * 1024;

/// Budget for one local-document navigation. The page is served from memory,
/// so this only covers a stalled browser, not a slow site.
const LOCAL_DOCUMENT_TIMEOUT: Duration = Duration::from_secs(20);

/// Origins this browser committed, in visit order.
///
/// Upstream `storage_state` walks `context._origins`, which accumulates every
/// origin any page navigated to; a tab only shows one origin, so the record is
/// what lets [`BrowserClient::save_state`] write the others.
struct OriginTracker {
    origins: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl OriginTracker {
    fn spawn(connection: &Arc<Connection>) -> Self {
        let origins = Arc::new(Mutex::new(Vec::new()));
        let recorded = origins.clone();
        let mut events = connection.subscribe();
        let task = tokio::spawn(async move {
            loop {
                let event = match events.recv().await {
                    Ok(event) => event,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                };
                if event.method != "Page.frameNavigated" {
                    continue;
                }
                if event.params.pointer("/frame/parentId").is_some()
                    || event.params.get("frame").is_none()
                {
                    continue;
                }
                let Some(url) = event.params.pointer("/frame/url").and_then(Value::as_str) else {
                    continue;
                };
                let Ok(parsed) = url::Url::parse(url) else {
                    continue;
                };
                if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
                    continue;
                }
                let origin = parsed.origin().ascii_serialization();
                let mut origins = recorded.lock().await;
                if origins.len() < MAX_STATE_ORIGINS && !origins.contains(&origin) {
                    origins.push(origin);
                }
            }
        });
        Self { origins, task }
    }
}

/// An independent browser connection with a single reusable default tab.
/// Use `open_page` to create additional tabs in the same browser context.
pub struct BrowserClient {
    connection: Arc<Connection>,
    endpoint: String,
    default_page: Mutex<Option<BrowserPage>>,
    owned_child: Option<Child>,
    owned_profile: Option<PathBuf>,
    /// D-027 egress guard, when this client was launched with one. Dropping it
    /// stops the checking proxy with the client.
    net_guard: Option<RunningNetGuard>,
    /// Upstream `init_script`, registered on every page this client opens.
    init_script: Option<InitScript>,
    /// Proxy credentials every page of this client answers a
    /// `Fetch.authRequired` challenge with. `None` leaves the `Fetch` domain
    /// off, so ordinary proxying costs no interception.
    proxy_auth: Option<ProxyAuth>,
    /// Origins this client's pages committed (upstream `context._origins`).
    recorded: Arc<Mutex<Vec<String>>>,
    origin_tracker: tokio::task::JoinHandle<()>,
}

/// Apply the caller's post-load waits on the navigated page. Without any, a
/// page whose main region is still empty is polled until its content appears
/// (bounded), so a single-page app is read after it rendered (#38).
///
/// `after_solve` marks a page Chrome reached by solving a Cloudflare
/// challenge. Such a page is often short by nature ("you passed"), and Chrome
/// reports every request, so the wait also ends once the page has been still
/// for [`SOLVED_PAGE_QUIET`]. Obscura reports idle before an app's data
/// request lands (D-048), so its pages keep the full wait.
fn remaining_until(deadline: tokio::time::Instant) -> Duration {
    deadline.saturating_duration_since(tokio::time::Instant::now())
}

async fn wait_after_load(
    page: &BrowserPage,
    wait: &PageWait,
    after_solve: bool,
    deadline: tokio::time::Instant,
) -> Result<(), BrowserError> {
    if wait.network_idle {
        // Best effort, as upstream: a page that never goes idle is still read.
        let remaining_ms = remaining_until(deadline).as_secs_f64() * 1000.0;
        if remaining_ms > 0.0 {
            let _ = page
                .run_actions(
                    &[BrowserAction::WaitLoad {
                        state: LoadState::NetworkIdle,
                        timeout_ms: NETWORK_IDLE_WAIT_MS.min(remaining_ms),
                    }],
                    false,
                )
                .await;
        }
    } else if !wait.is_requested() {
        let initial_text = main_text(page).await;
        let is_interstitial = if after_solve {
            false
        } else {
            matches!(
                cloudflare::detect_cloudflare(&page.source_with_shadow(false).await?),
                Some(challenge) if challenge != cloudflare::CloudflareChallenge::Embedded
            )
        };
        if initial_text.is_none_or(|len| len < THIN_PAGE_TEXT) && !is_interstitial {
            // Wait for the content itself rather than for the network: Obscura
            // reports idle before an app's data request lands, and a page's
            // navigation text alone made the whole body look rendered (note.com).
            let content_deadline = (tokio::time::Instant::now()
                + Duration::from_millis(CONTENT_WAIT_MS))
            .min(deadline);
            let mut stillness = if after_solve {
                Some(Stillness::new(page, initial_text).await)
            } else {
                None
            };
            let poll = if after_solve {
                SOLVED_CONTENT_POLL
            } else {
                CONTENT_POLL
            };
            while tokio::time::Instant::now() < content_deadline {
                sleep(poll.min(remaining_until(content_deadline))).await;
                if after_solve && page.is_main_navigating() {
                    if let Some(stillness) = stillness.as_mut() {
                        stillness.mark_active();
                    }
                    continue;
                }
                let text = main_text(page).await;
                if text.is_some_and(|len| len >= THIN_PAGE_TEXT) {
                    break;
                }
                if let Some(stillness) = stillness.as_mut() {
                    if stillness.still_for(text) >= SOLVED_PAGE_QUIET {
                        break;
                    }
                }
            }
        }
    }
    if let Some(selector) = &wait.wait_selector {
        let remaining = remaining_until(deadline);
        if remaining.is_zero() {
            return Err(BrowserError::Timeout(format!(
                "waiting for selector `{selector}`: deadline exceeded"
            )));
        }
        page.run_actions(
            &[BrowserAction::WaitElement {
                target: selector.clone(),
                state: ElementState::Visible,
                timeout_ms: remaining.as_secs_f64() * 1000.0,
            }],
            false,
        )
        .await
        .map_err(|error| {
            BrowserError::Timeout(format!("waiting for selector `{selector}`: {error}"))
        })?;
    }
    if let Some(milliseconds) = wait.wait_ms.filter(|&ms| ms > 0) {
        let remaining = remaining_until(deadline);
        if !remaining.is_zero() {
            sleep(Duration::from_millis(milliseconds).min(remaining)).await;
        }
    }
    Ok(())
}

/// Tracks how long a page has been still: no data-bearing request
/// (`Document`/`XHR`/`Fetch`/`EventSource`), `Script`, or `Stylesheet` in
/// flight, no navigation, and no change in the main text. Static subresources
/// (`Image`/`Font`/`Ping`, completed `Stylesheet`s, and quick completed
/// `Script`s) and empty telemetry responses (`204`/`205`/`304` or zero-length
/// bodies such as `/g/collect` and `/cdn-cgi/rum`) do not reset the quiet
/// clock. Any in-flight `Script` or `Stylesheet` pauses stillness while
/// downloading, and a long-running non-empty `Script` resets the quiet clock
/// once it completes so any XHR or DOM render it starts is observed.
struct Stillness<'a> {
    events: tokio::sync::MutexGuard<'a, tokio::sync::broadcast::Receiver<CdpEvent>>,
    session_id: &'a str,
    in_flight: HashMap<String, InFlightResource>,
    text: Option<u64>,
    quiet: Duration,
    last_tick: tokio::time::Instant,
}

impl<'a> Stillness<'a> {
    async fn new(page: &'a BrowserPage, initial_text: Option<u64>) -> Self {
        let mut events = page.events.lock().await;
        // Events of the navigation and the solve are already accounted for.
        while events.try_recv().is_ok() {}
        let mut in_flight = if page.network_enabled {
            page.wait_network_caught_up(Duration::from_millis(50)).await;
            page.snapshot_in_flight().await
        } else {
            HashMap::new()
        };
        for resource in in_flight.values_mut() {
            if let InFlightResource::Script { blocking, .. } = resource {
                *blocking = true;
            }
        }
        Self {
            events,
            session_id: &page.session_id,
            in_flight,
            text: initial_text,
            quiet: Duration::ZERO,
            last_tick: tokio::time::Instant::now(),
        }
    }

    fn mark_active(&mut self) {
        self.quiet = Duration::ZERO;
        self.last_tick = tokio::time::Instant::now();
    }

    /// How long the page has been still, given the main text just measured.
    /// `None` means `main_text` could not be read (e.g. execution context torn
    /// down during navigation) and is treated as active rather than rendered.
    fn still_for(&mut self, text: Option<u64>) -> Duration {
        let mut moved = match text {
            Some(len) => {
                let changed = self.text != Some(len);
                self.text = Some(len);
                changed
            }
            None => true,
        };
        let was_in_flight = !self.in_flight.is_empty();
        loop {
            match self.events.try_recv() {
                Ok(event) if event.session_id.as_deref() == Some(self.session_id) => {
                    let id = event.params.get("requestId").and_then(Value::as_str);
                    let kind = event.params.get("type").and_then(Value::as_str);
                    match (event.method.as_str(), id) {
                        ("Network.requestWillBeSent", Some(id)) => {
                            if let Some(resource) = classify_request_type(kind) {
                                self.in_flight.insert(id.to_owned(), resource);
                            }
                        }
                        ("Network.responseReceived", Some(id)) => {
                            let empty = is_empty_response(&event.params);
                            if let Some(slot) = self.in_flight.get_mut(id) {
                                match slot {
                                    InFlightResource::Data { empty: flag }
                                    | InFlightResource::Script { empty: flag, .. } => *flag = empty,
                                    InFlightResource::Stylesheet => {}
                                }
                            } else if matches!(
                                classify_request_type(kind),
                                Some(InFlightResource::Data { .. })
                            ) && !empty
                            {
                                moved = true;
                            }
                        }
                        ("Network.loadingFinished", Some(id)) => {
                            if let Some(resource) = self.in_flight.remove(id) {
                                let encoded = event
                                    .params
                                    .get("encodedDataLength")
                                    .and_then(Value::as_f64);
                                match resource {
                                    InFlightResource::Data { empty } => {
                                        if !empty && encoded != Some(0.0) {
                                            moved = true;
                                        }
                                    }
                                    InFlightResource::Script { empty, blocking } => {
                                        if blocking && !empty && encoded != Some(0.0) {
                                            moved = true;
                                        }
                                    }
                                    InFlightResource::Stylesheet => {}
                                }
                            }
                        }
                        ("Network.loadingFailed", Some(id)) => {
                            self.in_flight.remove(id);
                        }
                        ("Page.frameStartedNavigating" | "Page.frameNavigated", _) => {
                            moved = true;
                        }
                        _ => {}
                    }
                }
                Ok(_) => {}
                // Missed events may have started a request: not still.
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => moved = true,
                Err(_) => break,
            }
        }
        let now = tokio::time::Instant::now();
        let dt = now.saturating_duration_since(self.last_tick);
        self.last_tick = now;
        for resource in self.in_flight.values_mut() {
            if let InFlightResource::Script { blocking, .. } = resource {
                *blocking = true;
            }
        }
        if moved {
            self.quiet = Duration::ZERO;
        }
        if text.is_none() || !self.in_flight.is_empty() {
            return Duration::ZERO;
        }
        if !moved && !was_in_flight {
            self.quiet += dt;
        }
        self.quiet
    }
}

/// Rendered text length of the page's main region (`<main>` or
/// `role=main`), or of the body when it has none. Navigation and footers sit
/// outside `<main>`, so an app still loading its content reads as thin.
async fn main_text(page: &BrowserPage) -> Option<u64> {
    page.evaluate(
        "(() => { const m = document.querySelector('main, [role=main]'); \
         const t = (m || document.body || {}).innerText || ''; \
         return t.replace(/\\s+/g, '').length; })()",
    )
    .await
    .ok()?
    // Obscura answers numbers as floats (`1505.0`), Chrome as integers.
    .as_f64()
    .map(|length| length as u64)
}

impl BrowserClient {
    /// Launch Chrome/Chrome for Testing with a private ephemeral profile and
    /// a random loopback CDP port. No shared personal browser profiles.
    pub async fn launch(options: LaunchOptions) -> Result<Self, BrowserError> {
        if !options.chrome_path.is_file() {
            return Err(BrowserError::InvalidArgument(format!(
                "Chrome executable not found: {}",
                options.chrome_path.display()
            )));
        }
        validate_proxy(options.proxy.as_deref())?;
        if options.proxy_auth.is_some() && options.proxy.is_none() {
            return Err(BrowserError::InvalidArgument(
                "proxy credentials need a proxy server to answer for".into(),
            ));
        }
        if options.proxy_auth.is_some() && options.net_guard.is_some() {
            // The guard is the browser's only egress and needs no credential;
            // a credential that answered for a different proxy would be a
            // second egress the guard cannot police.
            return Err(BrowserError::InvalidArgument(
                "a destination guard cannot be combined with a proxy credential".into(),
            ));
        }
        if options.net_guard.is_some() {
            // D-027 review: a caller that passes `--proxy-server` (or a QUIC /
            // bypass switch) through `extra_args` would otherwise disable the
            // guard without an error.
            if let Some(switch) = guard_overriding_switch(&options.extra_args) {
                return Err(BrowserError::InvalidArgument(format!(
                    "extra_args may not override the destination guard's egress switches ({switch})"
                )));
            }
        }
        let net_guard = start_net_guard(&options.net_guard, options.proxy.as_deref()).await?;
        let mut profile_guard = ProfileCleanupGuard(Some(private_temp_dir().await?));
        let profile = profile_guard.path().to_path_buf();
        let mut cmd = Command::new(&options.chrome_path);
        cmd.kill_on_drop(true);
        // Extra switches go here and the guard's switches after them: Chrome
        // keeps the last occurrence of a switch, so the guard wins a duplicate.
        // `guard_overriding_switch` already refused the switches that would
        // replace the proxy outright (D-027 review).
        for arg in chrome_launch_args(&options, &profile) {
            cmd.arg(arg);
        }
        if let Some(guard) = &net_guard {
            // D-027: the guard's loopback proxy is the browser's only egress.
            cmd.arg(format!("--proxy-server={}", guard.address()))
                // Chrome bypasses a proxy for loopback by default; `<-loopback>`
                // removes that rule so internal destinations reach the guard
                // instead of dialling directly.
                .arg("--proxy-bypass-list=<-loopback>")
                // Transports that would otherwise leave without the proxy.
                .arg("--disable-quic")
                .arg("--dns-prefetch-disable")
                .arg("--webrtc-ip-handling-policy=disable_non_proxied_udp")
                .arg("--force-webrtc-ip-handling-policy");
        }
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        // With a session bus, Chrome moves itself into its own systemd scope
        // (`app-org.chromium.Chromium-<pid>.scope`) shortly after start. It
        // then leaves the caller's cgroup, so a service's MemoryMax no longer
        // counts it and stopping the service does not stop it. Chrome needs no
        // session bus here (`--password-store=basic`), so it gets none.
        cmd.env("DBUS_SESSION_BUS_ADDRESS", "disabled:");
        die_with_parent(&mut cmd);
        // A spawn that never started leaves an unused profile behind; remove it
        // before returning, or repeated failures fill the temp directory with
        // empty rustscrapling-cdp-* directories.
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(error) => {
                if let Some(dir) = profile_guard.take() {
                    discard_profile(&dir).await;
                }
                return Err(BrowserError::Io(error.to_string()));
            }
        };
        let stderr_tail = StderrTail::drain(child.stderr.take());
        let endpoint = match read_debugging_endpoint(&profile, &mut child).await {
            Ok(endpoint) => endpoint,
            Err(error) => {
                let _ = child.kill().await;
                if let Some(dir) = profile_guard.take() {
                    discard_profile(&dir).await;
                }
                return Err(stderr_tail.annotate(error).await);
            }
        };
        let connection = match Connection::connect(&endpoint).await {
            Ok(connection) => connection,
            Err(error) => {
                let _ = child.kill().await;
                if let Some(dir) = profile_guard.take() {
                    discard_profile(&dir).await;
                }
                return Err(error);
            }
        };
        let tracker = OriginTracker::spawn(&connection);
        Ok(Self {
            connection,
            endpoint,
            default_page: Mutex::new(None),
            owned_child: Some(child),
            owned_profile: profile_guard.take(),
            net_guard,
            init_script: options.init_script,
            proxy_auth: options.proxy_auth,
            recorded: tracker.origins,
            origin_tracker: tracker.task,
        })
    }

    /// Launch `obscura serve` on a kernel-assigned loopback port with a
    /// private temporary storage directory. The server is killed when the
    /// client is shut down or dropped, and the directory is removed like a
    /// Chrome profile: the readiness wait and the connect below both discard
    /// it (and the child) before returning an error.
    pub async fn launch_obscura(options: ObscuraOptions) -> Result<Self, BrowserError> {
        if !options.obscura_path.is_file() {
            return Err(BrowserError::InvalidArgument(format!(
                "Obscura executable not found: {}",
                options.obscura_path.display()
            )));
        }
        validate_proxy(options.proxy.as_deref())?;
        let net_guard = start_net_guard(&options.net_guard, options.proxy.as_deref()).await?;
        let profile = private_temp_dir().await?;
        let storage = profile.join("storage");
        if let Err(error) = tokio::fs::create_dir(&storage).await {
            discard_profile(&profile).await;
            return Err(BrowserError::Io(error.to_string()));
        }
        let ready = profile.join("ready.json");
        let mut cmd = Command::new(&options.obscura_path);
        if options.stealth {
            cmd.arg("--stealth");
        }
        if options.allow_private_network || net_guard.is_some() {
            // The guard's proxy is a loopback listener, and Obscura refuses
            // loopback destinations (its own SSRF guard) unless this is set.
            // With a guard the proxy is the authority for what may be dialled
            // (D-027), so Obscura's guard is not a second line of defence here.
            cmd.arg("--allow-private-network");
        }
        cmd.arg("serve")
            .arg("--host")
            .arg("127.0.0.1")
            .arg("--port")
            .arg("0")
            .arg("--quiet")
            .arg("--storage-dir")
            .arg(&storage)
            .arg("--ready-file")
            .arg(&ready)
            .kill_on_drop(true);
        if let Some(proxy) = &options.proxy {
            cmd.arg("--proxy").arg(proxy);
        }
        if let Some(guard) = &net_guard {
            // `endpoint()` carries credentials only for a guard started with
            // `with_proxy_token`; the launch path above does not, because the
            // pinned Obscura build does not send `Proxy-Authorization` for
            // plain-http requests (D-027).
            cmd.arg("--proxy").arg(guard.endpoint());
        }
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        die_with_parent(&mut cmd);
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(error) => {
                discard_profile(&profile).await;
                return Err(BrowserError::Io(error.to_string()));
            }
        };
        let endpoint = match read_obscura_ready_file(&ready, &mut child).await {
            Ok(endpoint) => endpoint,
            Err(error) => {
                let _ = child.kill().await;
                discard_profile(&profile).await;
                return Err(error);
            }
        };
        let connection = match Connection::connect(&endpoint).await {
            Ok(connection) => connection,
            Err(error) => {
                let _ = child.kill().await;
                discard_profile(&profile).await;
                return Err(error);
            }
        };
        let tracker = OriginTracker::spawn(&connection);
        Ok(Self {
            connection,
            endpoint,
            default_page: Mutex::new(None),
            owned_child: Some(child),
            owned_profile: Some(profile),
            net_guard,
            init_script: options.init_script,
            // Obscura has no `Fetch.authRequired` hook, so its options carry
            // no credentials; the MCP layer refuses one instead of dropping it.
            proxy_auth: None,
            recorded: tracker.origins,
            origin_tracker: tracker.task,
        })
    }

    /// Attach to a browser-level DevTools WebSocket endpoint. The caller
    /// retains ownership of the externally managed browser.
    /// Attach to an existing browser-level DevTools websocket. Only `ws`/`wss`
    /// endpoints without embedded credentials are accepted, on loopback or on
    /// a host listed in `RUSTSCRAPLING_CDP_ALLOWED_HOSTS` (Plan 7.1: external
    /// CDP connections only to allowed endpoints).
    pub async fn connect(ws_endpoint: &str) -> Result<Self, BrowserError> {
        check_cdp_endpoint(
            ws_endpoint,
            std::env::var("RUSTSCRAPLING_CDP_ALLOWED_HOSTS")
                .ok()
                .as_deref(),
        )?;
        let connection = Connection::connect(ws_endpoint).await?;
        let tracker = OriginTracker::spawn(&connection);
        Ok(Self {
            connection,
            endpoint: ws_endpoint.to_owned(),
            default_page: Mutex::new(None),
            owned_child: None,
            owned_profile: None,
            net_guard: None,
            init_script: None,
            proxy_auth: None,
            recorded: tracker.origins,
            origin_tracker: tracker.task,
        })
    }

    /// Register `init_script` on every page this client opens, for a client
    /// that attaches to a browser somebody else started ([`Self::connect`] has
    /// no launch options to carry it). Upstream applies `init_script` to the
    /// context it creates for a `cdp_url` connection too (`_base.py`
    /// `_initialize_context`), so an attached browser is no exception.
    pub fn with_init_script(mut self, script: Option<InitScript>) -> Self {
        self.init_script = script;
        self
    }

    /// Answer `Fetch.authRequired` on every page of an attached browser with
    /// these proxy credentials (upstream Playwright does this inside the
    /// browser; over CDP it is the `Fetch` domain).
    pub fn with_proxy_auth(mut self, auth: Option<ProxyAuth>) -> Self {
        self.proxy_auth = auth;
        self
    }

    /// The browser closed its DevTools connection: it exited, crashed or was
    /// killed (for example by the OOM killer). Nothing sent through this
    /// client can succeed any more; launch or connect a new one.
    pub fn is_disconnected(&self) -> bool {
        self.connection.is_closed()
    }

    /// Process id of a browser this client launched (none when attached).
    pub fn process_id(&self) -> Option<u32> {
        self.owned_child.as_ref().and_then(Child::id)
    }

    /// Browser-level DevTools WebSocket, suitable for attaching a second client.
    pub fn cdp_endpoint(&self) -> &str {
        &self.endpoint
    }

    /// D-027: hosts the guard refused since the last
    /// [`Self::take_blocked_destinations`], oldest first.
    pub fn blocked_destinations(&self) -> Vec<String> {
        self.net_guard
            .as_ref()
            .map(RunningNetGuard::blocked_hosts)
            .unwrap_or_default()
    }

    /// D-027: take the refused host names, leaving the record empty.
    pub fn take_blocked_destinations(&self) -> Vec<String> {
        self.net_guard
            .as_ref()
            .map(RunningNetGuard::take_blocked_hosts)
            .unwrap_or_default()
    }

    /// The guard's loopback proxy (`host:port`), when this client has one.
    ///
    /// An attached browser ([`Self::connect`]) has none: the guard is applied
    /// at launch, because it has to be the browser's only egress.
    pub fn net_guard_address(&self) -> Option<String> {
        self.net_guard.as_ref().map(RunningNetGuard::address)
    }

    pub async fn open_page(&self, capture_network: bool) -> Result<BrowserPage, BrowserError> {
        let created = self
            .connection
            .send_typed(target::CreateTargetParams::new("about:blank"), None)
            .await?;
        let id = created.target_id.inner().clone();
        let mut attach = target::AttachToTargetParams::new(created.target_id);
        attach.flatten = Some(true);
        let attached = self.connection.send_typed(attach, None).await?;
        let session_id = attached.session_id.inner().clone();
        let events = self.connection.subscribe();
        // For page targets the main frame id equals the target id.
        let (monitor, monitor_guard) =
            actions::spawn_monitor(&self.connection, session_id.clone(), id.clone());
        let network = Arc::new(Mutex::new(NetworkCapture::default()));
        let network_feed = capture_network
            .then(|| spawn_network_feed(&self.connection, session_id.clone(), &network));
        let page = BrowserPage {
            connection: self.connection.clone(),
            main_frame: id.clone(),
            target_id: id,
            session_id,
            events: Mutex::new(events),
            network,
            network_feed,
            network_enabled: capture_network,
            monitor,
            _monitor_guard: monitor_guard,
            child_overrides: std::sync::Mutex::new(None),
        };
        page.raw("Page.enable", json!({})).await?;
        // Upstream's Playwright answers the proxy's `407` inside the browser.
        // Over CDP that is the `Fetch` domain, so it is enabled here — before
        // this page can navigate — and only when the launch carried proxy
        // credentials: an ordinary proxy never sees an interception.
        if let Some(auth) = &self.proxy_auth {
            if let Err(error) = page.enable_proxy_auth(auth.clone()).await {
                let _ = page.close().await;
                return Err(error);
            }
        }
        // Upstream registers `init_script` on the context before any page
        // navigates (`_base.py`: `ctx.add_init_script(path=...)`); the CDP
        // command is per page, so it is sent here, before the caller can
        // navigate this one. A refusal is reported, never skipped: a session
        // that silently lost its script would look like success.
        if let Some(script) = &self.init_script {
            if let Err(error) = page
                .raw(INIT_SCRIPT_CDP_METHOD, json!({ "source": script.source() }))
                .await
            {
                // A page that lost the session's script must not be handed
                // back, and the half-configured target must not stay open.
                let _ = page.close().await;
                return Err(match error {
                    BrowserError::Protocol(message) => BrowserError::Protocol(format!(
                        "init_script: {INIT_SCRIPT_CDP_METHOD} was refused: {message}"
                    )),
                    other => other,
                });
            }
        }
        // Pipeline independent setup commands concurrently over the multiplexed
        // CDP transport to eliminate 1-2 sequential round-trips per page open.
        // Like Playwright/patchright: keep document.hasFocus() and focus events
        // consistent even when the tab is in the background.
        let lifecycle = page.raw("Page.setLifecycleEventsEnabled", json!({"enabled": true}));
        let focus = page.raw(
            "Emulation.setFocusEmulationEnabled",
            json!({"enabled": true}),
        );
        if capture_network {
            let network = page.raw("Network.enable", json!({}));
            tokio::try_join!(lifecycle, focus, network)?;
        } else {
            tokio::try_join!(lifecycle, focus)?;
        }
        Ok(page)
    }

    /// Fetch through the reusable default page. Calls on the same client are
    /// serialized to avoid concurrent navigations racing in one tab.
    pub async fn get(
        &self,
        url: &str,
        options: BrowserGetOptions,
    ) -> Result<BrowserResponse, BrowserError> {
        self.get_on_default_page(url, options, None).await
    }

    /// [`Self::get`] that clears a Cloudflare challenge on the same navigation,
    /// as upstream `solve_cloudflare` does: the page is read once the solver
    /// has finished, with the status of the document that replaced the
    /// interstitial. A challenge that stays is a typed
    /// [`BrowserError::Blocked`]; any other block is returned as it is, with
    /// `blocked` set, for the caller to judge.
    pub async fn get_solving_cloudflare(
        &self,
        url: &str,
        options: BrowserGetOptions,
        solve_timeout_ms: f64,
    ) -> Result<BrowserResponse, BrowserError> {
        self.get_solving_waf(
            url,
            options,
            WafChallengeVendor::Cloudflare,
            WafChallengeVendor::Cloudflare.default_strategy(),
            solve_timeout_ms,
        )
        .await
    }

    /// [`Self::get`] with a per-vendor Chrome WAF challenge strategy (#129).
    ///
    /// Runs the vendor's settle/interaction strategy on the same navigation
    /// and strictly verifies the rendered DOM afterward: if the page still
    /// matches a WAF block/challenge, returns [`BrowserError::Blocked`].
    pub async fn get_solving_waf(
        &self,
        url: &str,
        options: BrowserGetOptions,
        vendor: WafChallengeVendor,
        strategy: WafSolveStrategy,
        solve_timeout_ms: f64,
    ) -> Result<BrowserResponse, BrowserError> {
        self.get_on_default_page(url, options, Some((vendor, strategy, solve_timeout_ms)))
            .await
    }

    /// `navigator.userAgent` of the default page: the agent the cookies it
    /// collected were issued to. `None` before the first [`Self::get`].
    pub async fn default_page_user_agent(&self) -> Result<Option<String>, BrowserError> {
        let page = self.default_page.lock().await;
        let Some(tab) = page.as_ref() else {
            return Ok(None);
        };
        if let Some(agent) = tab.applied_user_agent() {
            return Ok(Some(agent));
        }
        Ok(tab
            .evaluate("navigator.userAgent")
            .await?
            .as_str()
            .map(str::to_owned))
    }

    /// Last top-level document response observed on the default page for `url`,
    /// including status/headers captured before a mid-response CDP disconnect or
    /// EOF (#149). When the connection is still open and no body was captured,
    /// attempts a short best-effort DOM read.
    pub async fn last_observed_document(&self, url: &str) -> Option<ObservedDocument> {
        let page = self.default_page.lock().await;
        let tab = page.as_ref()?;
        let mut observed = tab.last_observed_document(url).await;
        if !self.is_disconnected() && observed.as_ref().is_none_or(|doc| doc.body.is_none()) {
            if let Ok(Ok(html)) =
                tokio::time::timeout(Duration::from_millis(250), tab.source()).await
            {
                if !html.is_empty() {
                    match observed.as_mut() {
                        Some(doc) => doc.body = Some(html),
                        None => {
                            observed = Some(ObservedDocument {
                                url: redact_network_url(url),
                                status: None,
                                headers: BTreeMap::new(),
                                body: Some(html),
                                failed: None,
                            });
                        }
                    }
                }
            }
        }
        observed
    }

    async fn ensure_default_page<'a>(
        &self,
        page: &'a mut tokio::sync::MutexGuard<'_, Option<BrowserPage>>,
        capture_network: bool,
        settings: Option<&PageSettings>,
    ) -> Result<&'a BrowserPage, BrowserError> {
        if page.is_none() {
            let created = self.open_page(capture_network).await?;
            if let Some(settings) = settings {
                created.apply_settings(settings).await?;
            }
            **page = Some(created);
        }
        Ok(page.as_ref().expect("initialized above"))
    }

    /// Open and configure the reusable default tab ahead of the first
    /// navigation, so a warm daemon avoids tab creation and UA/viewport setup
    /// on the request critical path (D-059). Idempotent once initialized.
    pub async fn prepare_default_page(
        &self,
        capture_network: bool,
        settings: Option<&PageSettings>,
    ) -> Result<(), BrowserError> {
        let mut page = self.default_page.lock().await;
        let _ = self
            .ensure_default_page(&mut page, capture_network, settings)
            .await?;
        Ok(())
    }

    async fn get_on_default_page(
        &self,
        url: &str,
        options: BrowserGetOptions,
        solve_waf: Option<(WafChallengeVendor, WafSolveStrategy, f64)>,
    ) -> Result<BrowserResponse, BrowserError> {
        let mut page = self.default_page.lock().await;
        let tab = self
            .ensure_default_page(
                &mut page,
                options.capture_network,
                options.settings.as_ref(),
            )
            .await?;
        if options.capture_network && !tab.network_enabled {
            tab.raw("Network.enable", json!({})).await?;
        }
        let effective_filter = SmartResourceFilter {
            disable_resources: options.resource_filter.disable_resources
                || options
                    .settings
                    .as_ref()
                    .is_some_and(|s| s.resource_filter.disable_resources),
            block_trackers: options.resource_filter.block_trackers
                || options
                    .settings
                    .as_ref()
                    .is_some_and(|s| s.resource_filter.block_trackers),
        };
        if tab.resource_filter() != effective_filter {
            tab.set_resource_filter(effective_filter).await?;
        }
        tab.set_max_recorded_requests(options.max_recorded_requests)
            .await?;
        let overall_deadline = tokio::time::Instant::now()
            .checked_add(options.navigation_timeout)
            .ok_or_else(|| BrowserError::InvalidArgument("navigation timeout too large".into()))?;
        tab.navigate_with_options(
            url,
            remaining_until(overall_deadline),
            options.referrer.as_deref(),
            solve_waf.is_none(),
        )
        .await?;
        let mut solved = false;
        if let Some((vendor, strategy, timeout_ms)) = solve_waf {
            let remaining = remaining_until(overall_deadline);
            if remaining.is_zero() {
                return Err(BrowserError::Timeout("waf solve: deadline exceeded".into()));
            }
            let remaining_ms = remaining.as_secs_f64() * 1000.0;
            let solve_budget_ms = if timeout_ms > 0.0 && timeout_ms.is_finite() {
                timeout_ms.min(remaining_ms)
            } else {
                remaining_ms
            };
            solved = waf::solve_waf_challenge(tab, vendor, strategy, solve_budget_ms).await?;
        }
        wait_after_load(tab, &options.wait, solved, overall_deadline).await?;
        let actions = if options.pre_extract.enabled {
            pre_extract::run_pre_extract(tab, &options.pre_extract).await
        } else {
            Vec::new()
        };
        let body = tab.source().await?;
        if solve_waf.is_some() {
            if let Some(still_waf) = waf::detect_waf_body(&body) {
                return Err(BrowserError::Blocked(format!(
                    "{} WAF challenge/block remained after Chrome render",
                    still_waf.as_str()
                )));
            }
        }
        let final_url = match tab.monitored_url() {
            Some(monitored) => monitored,
            None => tab.current_url().await.unwrap_or_else(|_| url.to_owned()),
        };
        // The document response is read out of the ring's companion list: a
        // burst of sub-resource events must not evict the navigation's own
        // status and headers before the caller asks for them.
        let (network, documents) = if options.capture_network {
            tab.take_network_and_documents_with_bodies(options.capture_network_bodies)
                .await
        } else {
            (Vec::new(), Vec::new())
        };
        let matching_url = redact_network_url(&final_url);
        let response = documents
            .iter()
            .rev()
            .find(|entry| entry.url == matching_url)
            .or_else(|| documents.last());
        let status = response.and_then(|entry| entry.status);
        let headers = response
            .map(|entry| entry.headers.clone())
            .unwrap_or_default();
        let js_exceptions = tab.take_js_exceptions().await;
        let blocked = detect_block(&body, status, &headers);
        Ok(BrowserResponse {
            status,
            final_url,
            body,
            headers,
            blocked,
            network,
            actions,
            js_exceptions,
        })
    }

    pub async fn commands(&self) -> Vec<String> {
        self.connection.history().await
    }
    /// Cookie-only state, the part of Playwright's `storage_state` that never
    /// needs a document. Used by the MCP fallback when the engine has no
    /// storage domains.
    pub async fn save_cookies(&self) -> Result<BrowserState, BrowserError> {
        let result = self
            .connection
            .send("Storage.getCookies", json!({}), None)
            .await?;
        let cookies = result
            .get("cookies")
            .and_then(Value::as_array)
            .map(|cookies| cookies.iter().map(playwright_cookie).collect())
            .unwrap_or_default();
        Ok(BrowserState {
            cookies,
            origins: Vec::new(),
        })
    }

    /// Origins this client's pages committed, in visit order (upstream
    /// `context._origins`, which `storage_state` walks).
    pub async fn recorded_origins(&self) -> Vec<String> {
        self.recorded.lock().await.clone()
    }

    /// Playwright `context.storage_state(indexed_db=True)`: cookies plus every
    /// recorded origin's `localStorage` and IndexedDB.
    pub async fn save_state(&self) -> Result<BrowserState, BrowserError> {
        self.save_state_excluding(None).await
    }

    /// [`Self::save_state`] without `skip`: the session tab reads its own
    /// origin through its own document, so it must not be navigated twice.
    async fn save_state_excluding(&self, skip: Option<&str>) -> Result<BrowserState, BrowserError> {
        let mut state = self.save_cookies().await?;
        let origins: Vec<String> = self
            .recorded_origins()
            .await
            .into_iter()
            .filter(|origin| Some(origin.as_str()) != skip)
            .collect();
        state.origins = self.read_origins(&origins).await?;
        validate_state(&state)?;
        Ok(state)
    }

    /// Capture cookies plus the current tab's origin and every origin this
    /// client recorded. The active tab is read through its own document; other
    /// origins need a local-document page because `DOMStorage` can only address
    /// an origin that a frame is currently showing (measured on Chrome 159).
    pub async fn save_state_for_page(
        &self,
        page: &BrowserPage,
    ) -> Result<BrowserState, BrowserError> {
        self.check_page(page)?;
        if page.current_origin().await?.is_none() {
            return self.save_state().await;
        }
        // `storage_context` doubles as the capability probe: an engine without
        // `Storage.getStorageKeyForFrame` (Obscura v0.2.7) fails here with the
        // message the MCP fallback recognises, before a page is opened.
        let context = page.storage_context().await?;
        let collected = BrowserOriginState {
            origin: context.origin.clone(),
            local_storage: page.get_local_storage(&context.storage_key).await?,
            indexed_db: page.collect_indexed_db().await?,
        };
        let mut state = self.save_state_excluding(Some(&context.origin)).await?;
        state
            .origins
            .retain(|origin| origin.origin != collected.origin);
        state.origins.push(collected);
        validate_state(&state)?;
        Ok(state)
    }

    fn check_page(&self, page: &BrowserPage) -> Result<(), BrowserError> {
        if Arc::ptr_eq(&self.connection, &page.connection) {
            Ok(())
        } else {
            Err(BrowserError::InvalidArgument(
                "page does not belong to this browser connection".into(),
            ))
        }
    }

    /// Upstream `context.set_storage_state`: replace cookies and the storage of
    /// every origin in the file. Every origin is validated before the first
    /// cookie is cleared, so a malformed file changes nothing.
    pub async fn restore_state(&self, state: &BrowserState) -> Result<(), BrowserError> {
        let origins = state::prepare_restore(state)?;
        self.restore_cookies(state).await?;
        if origins.is_empty() {
            return Ok(());
        }
        self.restore_origins(None, &origins, None).await
    }

    /// Replace cookies and every origin in the file, using the session's own
    /// tab for its origin (no second navigation) and local-document pages for
    /// the rest.
    ///
    /// An engine without the CDP storage domains keeps the MCP
    /// `Runtime.evaluate` fallback: it answers with the `missing storage key`
    /// protocol error the fallback matches (D-035).
    pub async fn restore_state_for_page(
        &self,
        page: &BrowserPage,
        state: &BrowserState,
    ) -> Result<(), BrowserError> {
        self.check_page(page)?;
        let origins = state::prepare_restore(state)?;
        let active = if origins.is_empty() {
            None
        } else if self.storage_domains_supported(page).await? {
            page.storage_context().await.ok()
        } else {
            return Err(BrowserError::Protocol(
                "missing storage key for main frame".into(),
            ));
        };
        self.restore_cookies(state).await?;
        if origins.is_empty() {
            return Ok(());
        }
        self.restore_origins(Some(page), &origins, active.as_ref())
            .await
    }

    async fn restore_cookies(&self, state: &BrowserState) -> Result<(), BrowserError> {
        if state.cookies.len() > MAX_STATE_COOKIES {
            return Err(BrowserError::InvalidArgument(
                "too many cookies in browser state".into(),
            ));
        }
        let mut cookies = Vec::new();
        for value in &state.cookies {
            let mut cookie = serde_json::Map::new();
            for field in [
                "name",
                "value",
                "domain",
                "path",
                "secure",
                "httpOnly",
                "sameSite",
                "expires",
                "priority",
                "sameParty",
                "sourceScheme",
                "sourcePort",
                "partitionKey",
            ] {
                if let Some(field_value) = value.get(field) {
                    cookie.insert(field.to_owned(), field_value.clone());
                }
            }
            // Playwright writes the top-level site as a string; accept both
            // that and the raw CDP object this build used to write.
            if let Some(partition) = cookie.get("partitionKey") {
                let top_level = match partition {
                    Value::String(site) => Some(Value::String(site.clone())),
                    Value::Object(object) => object.get("topLevelSite").cloned(),
                    _ => None,
                };
                let Some(top_level) = top_level else {
                    return Err(BrowserError::InvalidArgument(
                        "invalid cookie partition key in browser state".into(),
                    ));
                };
                cookie.insert(
                    "partitionKey".to_owned(),
                    json!({ "topLevelSite": top_level }),
                );
            }
            if ["name", "value", "domain"]
                .iter()
                .any(|field| !cookie.get(*field).is_some_and(Value::is_string))
            {
                return Err(BrowserError::InvalidArgument(
                    "invalid cookie in browser state".into(),
                ));
            }
            cookies.push(Value::Object(cookie));
        }
        self.connection
            .send("Storage.clearCookies", json!({}), None)
            .await?;
        if !cookies.is_empty() {
            self.connection
                .send("Storage.setCookies", json!({"cookies":cookies}), None)
                .await?;
        }
        Ok(())
    }

    /// Write every prepared origin's storage, reusing `page` for `active`.
    async fn restore_origins(
        &self,
        page: Option<&BrowserPage>,
        origins: &[state::RestoreOrigin],
        active: Option<&StorageContext>,
    ) -> Result<(), BrowserError> {
        let mut deferred: Vec<&state::RestoreOrigin> = Vec::with_capacity(origins.len());
        for origin in origins {
            match (page, active) {
                (Some(page), Some(context)) if context.origin == origin.origin => {
                    page.replace_local_storage(&context.storage_key, &origin.local_storage)
                        .await?;
                    page.restore_indexed_db(&origin.indexed_db).await?;
                }
                _ => deferred.push(origin),
            }
        }
        if deferred.is_empty() {
            return Ok(());
        }
        let scratch = self.storage_page().await?;
        let outcome: Result<(), BrowserError> = async {
            for origin in deferred {
                let key = scratch.visit_origin(&origin.origin).await?;
                scratch
                    .replace_local_storage(&key, &origin.local_storage)
                    .await?;
                scratch.restore_indexed_db(&origin.indexed_db).await?;
            }
            Ok(())
        }
        .await;
        let _ = scratch.close().await;
        outcome
    }

    /// Read localStorage and IndexedDB for origins no frame can reach from a
    /// single document, through one local-document page.
    async fn read_origins(
        &self,
        origins: &[String],
    ) -> Result<Vec<BrowserOriginState>, BrowserError> {
        if origins.is_empty() {
            return Ok(Vec::new());
        }
        let scratch = self.storage_page().await?;
        let outcome: Result<Vec<BrowserOriginState>, BrowserError> = async {
            let mut collected = Vec::with_capacity(origins.len());
            for origin in origins {
                let key = scratch.visit_origin(origin).await?;
                collected.push(BrowserOriginState {
                    origin: origin.clone(),
                    local_storage: scratch.get_local_storage(&key).await?,
                    indexed_db: scratch.collect_indexed_db().await?,
                });
            }
            Ok(collected)
        }
        .await;
        let _ = scratch.close().await;
        outcome
    }

    /// Open a tab whose documents are produced by this process: every request
    /// is paused, the top-level document of the origin being visited is served
    /// from memory and everything else is aborted. A state file can therefore
    /// address an origin no tab shows without one byte leaving the machine
    /// (D-035 keeps `set_storage_state`'s cross-origin writes but not its
    /// network traffic).
    async fn storage_page(&self) -> Result<BrowserPage, BrowserError> {
        let page = self.open_page(false).await?;
        if let Err(error) = page.enable_local_documents().await {
            let _ = page.close().await;
            return Err(error);
        }
        Ok(page)
    }

    /// Whether this engine implements the CDP storage domain at all. Chrome
    /// refuses the key of an opaque (`about:blank`) frame, which still proves
    /// the domain exists; Obscura answers `{}` for every frame.
    async fn storage_domains_supported(&self, page: &BrowserPage) -> Result<bool, BrowserError> {
        let frame_id = page.main_frame_id().await?;
        match page
            .raw(
                "Storage.getStorageKeyForFrame",
                json!({"frameId": frame_id}),
            )
            .await
        {
            Ok(value) => Ok(value
                .get("storageKey")
                .and_then(Value::as_str)
                .is_some_and(|key| !key.is_empty())),
            Err(BrowserError::Protocol(message)) if message.contains("opaque origin") => Ok(true),
            Err(error) => Err(error),
        }
    }

    pub async fn save_state_file(&self, path: impl AsRef<Path>) -> Result<(), BrowserError> {
        write_state_file(path.as_ref(), &self.save_state().await?).await
    }

    pub async fn save_state_file_for_page(
        &self,
        page: &BrowserPage,
        path: impl AsRef<Path>,
    ) -> Result<(), BrowserError> {
        write_state_file(path.as_ref(), &self.save_state_for_page(page).await?).await
    }

    pub async fn restore_state_file_for_page(
        &self,
        page: &BrowserPage,
        path: impl AsRef<Path>,
    ) -> Result<(), BrowserError> {
        let state = read_state_file(path.as_ref()).await?;
        self.restore_state_for_page(page, &state).await
    }

    pub async fn restore_state_file(&self, path: impl AsRef<Path>) -> Result<(), BrowserError> {
        let state = read_state_file(path.as_ref()).await?;
        self.restore_state(&state).await
    }

    pub async fn shutdown(mut self) -> Result<(), BrowserError> {
        self.default_page.lock().await.take();
        // The kill and the profile removal are independent: a client that
        // connected to an external endpoint owns no child process but can still
        // own a throwaway profile, and nesting the removal under the child check
        // left those behind.
        if let Some(mut child) = self.owned_child.take() {
            let _ = child.kill().await;
        }
        if let Some(profile) = self.owned_profile.take() {
            discard_profile(&profile).await;
        }
        Ok(())
    }
}

/// Validate a CDP websocket endpoint (see [`BrowserClient::connect`]).
pub fn check_cdp_endpoint(endpoint: &str, allowed_hosts: Option<&str>) -> Result<(), BrowserError> {
    let invalid = |message: &str| Err(BrowserError::InvalidArgument(message.to_owned()));
    if endpoint
        .chars()
        .any(|c| c.is_control() || c.is_whitespace())
    {
        return invalid("cdp_url must not contain whitespace or control characters");
    }
    let Ok(url) = url::Url::parse(endpoint) else {
        return invalid("cdp_url must be a ws:// or wss:// URL");
    };
    if !matches!(url.scheme(), "ws" | "wss") {
        return invalid("cdp_url must be a ws:// or wss:// URL");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return invalid("cdp_url must not embed credentials");
    }
    let host = match url.host() {
        Some(url::Host::Domain(name)) => name.to_ascii_lowercase(),
        Some(url::Host::Ipv4(address)) if address.is_loopback() => return Ok(()),
        Some(url::Host::Ipv6(address)) if address.is_loopback() => return Ok(()),
        Some(url::Host::Ipv4(address)) => address.to_string(),
        Some(url::Host::Ipv6(address)) => address.to_string(),
        None => return invalid("cdp_url needs a host"),
    };
    if host == "localhost" {
        return Ok(());
    }
    let allowed = allowed_hosts.unwrap_or_default().split(',').any(|entry| {
        let entry = entry.trim().trim_start_matches('[').trim_end_matches(']');
        !entry.is_empty() && entry.eq_ignore_ascii_case(&host)
    });
    if allowed {
        Ok(())
    } else {
        invalid(&format!(
            "cdp_url host {host} is not loopback; add it to RUSTSCRAPLING_CDP_ALLOWED_HOSTS to allow it"
        ))
    }
}

/// Playwright's `Cookie` shape. CDP adds `size`, `session`, `priority`,
/// `sameParty`, `sourceScheme` and `sourcePort`; upstream's `storage_state`
/// writes none of them, and `partitionKey` is the top-level site as a string
/// rather than CDP's object.
fn playwright_cookie(cookie: &Value) -> Value {
    let mut normalized = serde_json::Map::new();
    for field in [
        "name", "value", "domain", "path", "expires", "httpOnly", "secure", "sameSite",
    ] {
        if let Some(value) = cookie.get(field) {
            normalized.insert(field.to_owned(), value.clone());
        }
    }
    if let Some(top_level_site) = cookie
        .get("partitionKey")
        .and_then(|partition| partition.get("topLevelSite"))
        .and_then(Value::as_str)
    {
        normalized.insert("partitionKey".to_owned(), json!(top_level_site));
    }
    Value::Object(normalized)
}

impl Drop for BrowserClient {
    fn drop(&mut self) {
        self.origin_tracker.abort();
        if let Some(child) = &mut self.owned_child {
            let _ = child.start_kill();
        }
        // An abandoned client still owns a throwaway profile. Chrome's helper
        // processes release the files shortly after the parent dies, so retry
        // briefly instead of leaking a rustscrapling-cdp-* directory.
        if let Some(profile) = self.owned_profile.take() {
            remove_profile_blocking(&profile);
        }
    }
}

/// The `--window-size` switch every launch starts with. Chrome reports the
/// window, not the emulated viewport, through `window.outerWidth`/
/// `outerHeight`, so a window smaller than the 1920x1080 `screen` upstream
/// fixes is a contradiction a detector can read. Each page still resizes it to
/// its own viewport (`BrowserPage::align_window_with_screen`).
fn window_size_switch() -> String {
    format!(
        "--window-size={},{}",
        UPSTREAM_VIEWPORT.0, UPSTREAM_VIEWPORT.1
    )
}

/// Removes a throwaway profile if a launch future is cancelled before
/// `BrowserClient` takes ownership (e.g. a daemon stopping mid-warmup).
struct ProfileCleanupGuard(Option<PathBuf>);

impl ProfileCleanupGuard {
    fn path(&self) -> &Path {
        self.0.as_deref().expect("profile guard active")
    }

    fn take(&mut self) -> Option<PathBuf> {
        self.0.take()
    }
}

impl Drop for ProfileCleanupGuard {
    fn drop(&mut self) {
        if let Some(profile) = self.0.take() {
            std::thread::spawn(move || remove_profile_blocking(&profile));
        }
    }
}

/// A launch that never produced a client has no owner, so it cannot rely on
/// `Drop`; it deletes the profile with the same patience and then renames what
/// is left, which is what stopped failed launches from accumulating.
async fn discard_profile(profile: &Path) {
    for attempt in 0..30 {
        match tokio::fs::remove_dir_all(profile).await {
            Ok(()) => return,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) if attempt < 29 => sleep(Duration::from_millis(100)).await,
            Err(_) => break,
        }
    }
    let _ = tokio::fs::rename(profile, abandoned_name(profile)).await;
}

/// Chrome's renderer and utility processes release profile files well after
/// the browser process is reaped, so a short fixed budget left roughly a
/// quarter of one-shot clients behind. Three seconds of 100 ms attempts covers
/// the observed latency; anything still stuck is renamed so the daemon sweep
/// can collect it later instead of being mistaken for a live profile.
fn remove_profile_blocking(profile: &Path) {
    for attempt in 0..30 {
        match std::fs::remove_dir_all(profile) {
            Ok(()) => return,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) if attempt < 29 => std::thread::sleep(Duration::from_millis(100)),
            Err(_) => break,
        }
    }
    let _ = std::fs::rename(profile, abandoned_name(profile));
}

/// Marks a profile that outlived its owner, so the sweep can remove it without
/// waiting for the six-hour staleness window.
fn abandoned_name(profile: &Path) -> std::path::PathBuf {
    let mut name = profile.file_name().unwrap_or_default().to_os_string();
    name.push(".abandoned");
    profile.with_file_name(name)
}

pub struct BrowserPage {
    connection: Arc<Connection>,
    target_id: String,
    main_frame: String,
    monitor: Arc<actions::PageMonitor>,
    _monitor_guard: actions::MonitorGuard,
    /// Applies this page's User-Agent override to its out-of-process
    /// iframes as they attach (`BrowserPage::override_child_frames`).
    child_overrides: std::sync::Mutex<Option<actions::MonitorGuard>>,
    session_id: String,
    events: Mutex<tokio::sync::broadcast::Receiver<CdpEvent>>,
    /// Fed by [`spawn_network_feed`] while the page lives, not when the page
    /// is read: a Cloudflare solve keeps a page busy for seconds, and a heavy
    /// page's events overflowed the broadcast buffer in between, losing the
    /// document response that carries the page's status (D-043).
    network: Arc<Mutex<NetworkCapture>>,
    network_feed: Option<NetworkFeed>,
    network_enabled: bool,
}

/// The task that records this page's network events as they arrive.
struct NetworkFeed {
    _guard: actions::MonitorGuard,
    /// Set when the feed has read every event the transport has delivered.
    caught_up: Arc<std::sync::atomic::AtomicBool>,
}

fn spawn_network_feed(
    connection: &Arc<Connection>,
    session_id: String,
    capture: &Arc<Mutex<NetworkCapture>>,
) -> NetworkFeed {
    use std::sync::atomic::Ordering;
    let mut events = connection.subscribe();
    let capture = Arc::clone(capture);
    let caught_up = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let flag = Arc::clone(&caught_up);
    let task = tokio::spawn(async move {
        loop {
            let event = match events.recv().await {
                Ok(event) => event,
                // Events lost to an overflow cannot be replayed; the feed
                // keeps reading so the rest of the page is still recorded.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            };
            flag.store(false, Ordering::Release);
            if event.session_id.as_deref() == Some(session_id.as_str()) {
                capture.lock().await.observe(&event);
            }
            if events.is_empty() {
                flag.store(true, Ordering::Release);
            }
        }
    });
    NetworkFeed {
        _guard: actions::MonitorGuard(task.abort_handle()),
        caught_up,
    }
}

struct StorageContext {
    origin: String,
    storage_key: String,
}

/// How much CDP interception one page has done.
///
/// `Fetch.enable` is only sent for a resource block (upstream
/// `disable_resources`) or for proxy credentials. Chrome refuses an empty
/// pattern list together with `handleAuthRequests` ("Can't specify empty
/// patterns with handleAuth set", measured in CI), so a credential makes the
/// domain pause every request and the page monitor continue it — the cost
/// Playwright pays too. `requests_paused` measures that cost, and
/// `auth_challenges`/`credentials_provided` prove the hook ran.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InterceptionCounts {
    /// `Fetch.authRequired` events seen.
    pub auth_challenges: u64,
    /// Of those, the ones answered with the launch's proxy credentials.
    pub credentials_provided: u64,
    /// `Fetch.requestPaused` events seen.
    pub requests_paused: u64,
}

impl BrowserPage {
    pub fn target_id(&self) -> &str {
        &self.target_id
    }

    pub(crate) fn is_main_navigating(&self) -> bool {
        self.monitor.lock().navigation.is_navigating()
    }

    pub(crate) async fn snapshot_in_flight(&self) -> HashMap<String, InFlightResource> {
        self.network.lock().await.in_flight.clone()
    }

    /// Drain uncaught JS exceptions captured via `Runtime.exceptionThrown`.
    pub async fn take_js_exceptions(&self) -> Vec<String> {
        let mut state = self.network.lock().await;
        std::mem::take(&mut state.js_exceptions)
    }

    pub(crate) fn main_loader_id(&self) -> Option<String> {
        self.monitor.lock().loader_id.clone()
    }

    pub(crate) fn monitored_url(&self) -> Option<String> {
        self.monitor.lock().navigated_url.clone()
    }

    pub(crate) fn applied_user_agent(&self) -> Option<String> {
        self.monitor.lock().applied_user_agent.clone()
    }

    pub(crate) fn monitor_notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.monitor.changed.notified()
    }

    pub(crate) async fn wait_network_caught_up(&self, max_wait: Duration) {
        use std::sync::atomic::Ordering;
        let Some(feed) = &self.network_feed else {
            return;
        };
        tokio::task::yield_now().await;
        let deadline = tokio::time::Instant::now() + max_wait;
        while !feed.caught_up.load(Ordering::Acquire) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    pub(crate) async fn latest_document_status(&self, url: &str) -> Option<u16> {
        let matching_url = redact_network_url(url);
        let state = self.network.lock().await;
        state
            .documents
            .iter()
            .rev()
            .find(|entry| entry.url == matching_url)
            .or_else(|| state.documents.back())
            .and_then(|entry| entry.status)
    }

    /// Inspect the most recent top-level document response captured by this
    /// page's network feed without draining it (#149).
    pub async fn last_observed_document(&self, url: &str) -> Option<ObservedDocument> {
        let matching_url = redact_network_url(url);
        self.wait_network_caught_up(Duration::from_millis(50)).await;
        for attempt in 0..2 {
            {
                let state = self.network.lock().await;
                let entry = state
                    .documents
                    .iter()
                    .rev()
                    .find(|entry| entry.url == matching_url)
                    .or_else(|| state.documents.back())
                    .or_else(|| {
                        state.records.iter().rev().find(|entry| {
                            entry.resource_type.as_deref() == Some("Document")
                                || entry.url == matching_url
                        })
                    });
                if let Some(entry) = entry {
                    return Some(ObservedDocument {
                        url: entry.url.clone(),
                        status: entry.status,
                        headers: entry.headers.clone(),
                        body: entry.body.clone(),
                        failed: entry.failed.clone(),
                    });
                }
            }
            if attempt == 0 {
                sleep(Duration::from_millis(5)).await;
                self.wait_network_caught_up(Duration::from_millis(20)).await;
            }
        }
        None
    }

    /// Interception counters for this page (D-027 measurement and the proxy
    /// auth regression test).
    pub fn interception_counts(&self) -> InterceptionCounts {
        let state = self.monitor.lock();
        InterceptionCounts {
            auth_challenges: state.auth_challenges,
            credentials_provided: state.credentials_provided,
            requests_paused: state.requests_paused,
        }
    }

    /// Answer proxy authentication challenges with `auth`
    /// (upstream Playwright's `proxy.username`/`password`).
    ///
    /// The credentials stay in this process: they reach Chrome only inside the
    /// `Fetch.continueWithAuth` response to a challenge the proxy itself sent.
    pub async fn enable_proxy_auth(&self, auth: ProxyAuth) -> Result<(), BrowserError> {
        self.monitor.lock().proxy_auth = Some(auth);
        self.sync_fetch_interception().await
    }

    /// One `Fetch.enable` for both interception users, so neither can reset
    /// the other's state: `Fetch.enable` replaces the pattern list and the
    /// `handleAuthRequests` flag wholesale, and `Fetch.disable` clears both.
    pub(crate) async fn sync_fetch_interception(&self) -> Result<(), BrowserError> {
        let (block, auth, local, was_enabled) = {
            let state = self.monitor.lock();
            (
                state.resource_filter.is_active(),
                state.proxy_auth.is_some(),
                state.local_documents,
                state.fetch_enabled,
            )
        };
        if !block && !auth && !local {
            if !was_enabled {
                return Ok(());
            }
            self.raw("Fetch.disable", json!({})).await?;
            self.monitor.lock().fetch_enabled = false;
            return Ok(());
        }
        // Chrome refuses an empty pattern list while `handleAuthRequests` is
        // set ("Can't specify empty patterns with handleAuth set"), so the
        // domain has to pause every request and the page monitor continues
        // each one; Playwright enables the same pattern for auth. The paused
        // requests are counted (`requests_paused`) rather than hidden.
        self.raw(
            "Fetch.enable",
            json!({
                "patterns": [{"urlPattern": "*", "requestStage": "Request"}],
                "handleAuthRequests": auth,
            }),
        )
        .await?;
        self.monitor.lock().fetch_enabled = true;
        Ok(())
    }

    async fn raw(&self, method: &str, params: Value) -> Result<Value, BrowserError> {
        self.connection
            .send(method, params, Some(&self.session_id))
            .await
    }

    /// A command that may legitimately take longer than the transport default.
    /// `Page.navigate` is synchronous on some CDP servers (Obscura resolves the
    /// document before replying), so the caller's navigation budget must reach
    /// the transport; a fixed 20 s cut would abort a 30 s navigation.
    async fn raw_within(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, BrowserError> {
        self.connection
            .send_with_timeout(method, params, Some(&self.session_id), timeout)
            .await
    }

    /// `document.readyState` with Runtime left disabled (D-007), for servers
    /// that report the commit but never emit the main frame's `load`.
    async fn ready_state(&self) -> Option<String> {
        let value = self
            .raw(
                "Runtime.evaluate",
                json!({
                    "expression": "document.readyState",
                    "returnByValue": true,
                    "awaitPromise": false
                }),
            )
            .await
            .ok()?;
        if value.get("exceptionDetails").is_some() {
            return None;
        }
        value
            .pointer("/result/value")
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    /// Navigate without injecting JavaScript or enabling Runtime.
    pub async fn navigate(
        &self,
        url: &str,
        navigation_timeout: Duration,
    ) -> Result<(), BrowserError> {
        self.navigate_with_referrer(url, navigation_timeout, None)
            .await
    }

    /// [`Self::navigate`] with an explicit `Referer` (upstream
    /// `google_search=True` uses `https://www.google.com/`).
    pub async fn navigate_with_referrer(
        &self,
        url: &str,
        navigation_timeout: Duration,
        referrer: Option<&str>,
    ) -> Result<(), BrowserError> {
        self.navigate_with_options(url, navigation_timeout, referrer, true)
            .await
    }

    async fn navigate_with_options(
        &self,
        url: &str,
        navigation_timeout: Duration,
        referrer: Option<&str>,
        settle_after_load: bool,
    ) -> Result<(), BrowserError> {
        let parsed =
            url::Url::parse(url).map_err(|e| BrowserError::InvalidArgument(e.to_string()))?;
        if !matches!(
            parsed.scheme(),
            "http" | "https" | "file" | "about" | "data"
        ) {
            return Err(BrowserError::InvalidArgument(
                "unsupported navigation URL scheme".into(),
            ));
        }
        // Upstream `StealthyFetcher.fetch` retries the whole navigation up to
        // `retries` (3) times when `page.goto` raises, so one timeout on the
        // load event is not the end of a fetch. A *load* timeout after the
        // document committed is the common cold-cache case (a tracker request
        // keeps the event pending); retrying once on the same tab lets the
        // cached navigation finish, which is what upstream's second attempt
        // does. Two attempts also stay inside the corpus' per-URL budget.
        let mut attempt = 0;
        loop {
            match self
                .navigate_once(url, navigation_timeout, referrer, settle_after_load)
                .await
            {
                Ok(()) => return Ok(()),
                Err(BrowserError::Timeout(command))
                    if command == "Page.loadEventFired" && attempt == 0 =>
                {
                    attempt += 1;
                    // Upstream `retry_delay` (1 s). Stop the stuck load first so
                    // the next Page.navigate is not rejected as ERR_ABORTED.
                    let _ = self.raw("Page.stopLoading", json!({})).await;
                    sleep(Duration::from_secs(1)).await;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// One navigation attempt. Each attempt owns a fresh deadline for the
    /// command acknowledgment and the subsequent load events; otherwise a
    /// stalled Page.navigate can spend the transport's full fixed timeout
    /// before the configured navigation timeout even starts.
    async fn navigate_once(
        &self,
        url: &str,
        navigation_timeout: Duration,
        referrer: Option<&str>,
        settle_after_load: bool,
    ) -> Result<(), BrowserError> {
        let deadline = tokio::time::Instant::now()
            .checked_add(navigation_timeout)
            .ok_or_else(|| BrowserError::InvalidArgument("navigation timeout too large".into()))?;
        let prior_url = {
            let prior = self.monitor.lock().navigated_url.take();
            let mut capture = self.network.lock().await;
            capture.clear();
            capture.navigation_url = Some(redact_network_url(url));
            prior
        };
        let mut receiver = self.events.lock().await;
        while receiver.try_recv().is_ok() {} // discard prior-page events
        let mut params = json!({ "url": url });
        if let Some(referrer) = referrer {
            // As Playwright does, send the referrer verbatim even on
            // HTTPS -> HTTP navigations.
            params["referrer"] = referrer.into();
            params["referrerPolicy"] = "unsafeUrl".into();
        }
        // A slow or synchronous Page.navigate (Obscura on heavy pages like
        // Reddit, #85) must not stop event consumption: an ad-heavy page
        // can emit more events than the broadcast buffer holds while the
        // command is pending, and the oldest one is the navigation's own
        // Document response. After a grace window, probe readiness via
        // Runtime.evaluate (Runtime.enable stays off, D-007) so a page
        // whose body is already rendered (D-048) returns early instead of
        // waiting out a 22-30 s synchronous Page.navigate stall.
        let result = match self
            .await_navigate_or_ready(
                url,
                params,
                navigation_timeout,
                deadline,
                prior_url.as_deref(),
                &mut receiver,
            )
            .await?
        {
            nav_ready::PendingNavOutcome::Acknowledged(value) => value,
            nav_ready::PendingNavOutcome::EarlyReady => return Ok(()),
        };
        if let Some(error) = result.get("errorText").and_then(Value::as_str) {
            return Err(BrowserError::Protocol(error.into()));
        }
        // `Page.loadEventFired` carries no frame or loader identity. Matching
        // only `parentId` let the new tab's own about:blank commit (or a late
        // old-document load event) satisfy the wait, so the caller read a
        // half-parsed document and could miss the navigation's
        // Network.responseReceived. Correlate with the loader Page.navigate
        // reported: the commit is the frameNavigated whose loaderId matches.
        // An empty loader id means the document was served by a worker; it
        // cannot identify the commit, so fall back to the frame event.
        let expected_loader = result
            .get("loaderId")
            .and_then(Value::as_str)
            .filter(|loader| !loader.is_empty())
            .map(str::to_owned);
        let wait = async {
            let mut committed = false;
            let mut saw_lifecycle = false;
            // A bare load event after a lifecycle-enabled commit may come from
            // a subframe. Wait for the main frame's lifecycle "load"; if this
            // browser emits lifecycle events but no "load", accept the bare
            // event after a bounded grace so a minimal CDP server still works.
            let mut fallback: Option<tokio::time::Instant> = None;
            // A committed document whose main-frame `load` never arrives still
            // has a readable DOM once the parser ended. `document.readyState`
            // is polled from the commit onward (Runtime stays disabled, D-007):
            // "complete" ends the wait, "interactive" twice confirms that the
            // deferred scripts have run. The navigation deadline is unchanged,
            // so a document stuck in "loading" still times out.
            let mut ready_poll: Option<tokio::time::Instant> = None;
            let mut saw_interactive = false;
            loop {
                let received = {
                    let recv = receiver.recv();
                    tokio::pin!(recv);
                    let wake = match (fallback, ready_poll) {
                        (Some(grace), Some(poll)) => Some(grace.min(poll)),
                        (grace, poll) => grace.or(poll),
                    };
                    match wake {
                        Some(at) => tokio::select! {
                            result = &mut recv => Some(result),
                            _ = tokio::time::sleep_until(at) => None,
                        },
                        None => Some(recv.await),
                    }
                };
                let Some(received) = received else {
                    let now = tokio::time::Instant::now();
                    if ready_poll.is_some_and(|at| at <= now) {
                        let state = self.ready_state().await;
                        if state.as_deref() == Some("complete")
                            || (saw_interactive && state.as_deref() == Some("interactive"))
                        {
                            return Ok(());
                        }
                        saw_interactive = state.as_deref() == Some("interactive");
                        ready_poll = Some(now + READY_POLL_INTERVAL);
                        continue;
                    }
                    // The lifecycle grace expired: this server emits only the
                    // bare load event, which is its completion signal.
                    return Ok(());
                };
                match received {
                    Ok(event) if event.session_id.as_deref() == Some(&self.session_id) => {
                        match event.method.as_str() {
                            "Page.frameNavigated" => {
                                let frame = event.params.get("frame");
                                let loader = frame
                                    .and_then(|frame| frame.get("loaderId"))
                                    .and_then(Value::as_str);
                                let same_loader = match (expected_loader.as_deref(), loader) {
                                    (Some(expected), Some(actual)) => expected == actual,
                                    // Browsers that omit loader ids (and mock
                                    // CDP servers) keep the old behaviour.
                                    _ => true,
                                };
                                if same_loader && event.params.pointer("/frame/parentId").is_none()
                                {
                                    committed = true;
                                    ready_poll.get_or_insert_with(|| {
                                        tokio::time::Instant::now() + READY_LOAD_GRACE
                                    });
                                }
                            }
                            "Page.lifecycleEvent" => {
                                let frame = event.params.get("frameId").and_then(Value::as_str);
                                let loader = event.params.get("loaderId").and_then(Value::as_str);
                                let name = event
                                    .params
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default();
                                // Only the document we navigated to can report
                                // its load; a stale about:blank lifecycle event
                                // belongs to a different loader.
                                let same_loader = match (expected_loader.as_deref(), loader) {
                                    (Some(expected), Some(actual)) => expected == actual,
                                    _ => true,
                                };
                                if same_loader && frame == Some(self.main_frame.as_str()) {
                                    saw_lifecycle = true;
                                    // Some CDP servers report the navigation's
                                    // loader id on the lifecycle stream but a
                                    // different one on `frameNavigated`
                                    // (Obscura on a Cloudflare challenge page).
                                    // The loader-matched main-frame `commit`
                                    // is the commit just as much as the frame
                                    // event; without it the whole wait hung
                                    // until the deadline on such pages.
                                    if matches!(name, "commit" | "DOMContentLoaded") {
                                        committed = true;
                                        ready_poll.get_or_insert_with(|| {
                                            tokio::time::Instant::now() + READY_LOAD_GRACE
                                        });
                                    }
                                    if committed && name == "load" {
                                        return Ok(());
                                    }
                                }
                            }
                            "Page.navigatedWithinDocument" => return Ok(()),
                            "Page.loadEventFired" if committed => {
                                if !saw_lifecycle {
                                    return Ok(());
                                }
                                fallback.get_or_insert_with(|| {
                                    tokio::time::Instant::now() + Duration::from_millis(300)
                                });
                            }
                            _ => {}
                        }
                    }
                    // The transport drops high-volume events it does not use
                    // (Network.dataReceived and *ExtraInfo), so a lag here
                    // means a genuinely overloaded tab. It cannot be replayed;
                    // the loader-matched commit above still bounds the wait.
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(_) => return Err(BrowserError::Disconnected),
                }
            }
        };
        tokio::time::timeout_at(deadline, wait)
            .await
            .map_err(|_| BrowserError::Timeout("Page.loadEventFired".into()))??;
        if !settle_after_load {
            return Ok(());
        }
        // Late XHR/fetch responses often render the body after the load event
        // (single-page apps). Upstream's Playwright overhead gives those a
        // moment before page.content(); waiting for a short quiet period makes
        // the same document available without holding ads open indefinitely.
        const SETTLE_QUIET: Duration = Duration::from_millis(50);
        const SETTLE_MAX: Duration = Duration::from_millis(500);
        let mut quiet_until = tokio::time::Instant::now() + SETTLE_QUIET;
        let settle_deadline = tokio::time::Instant::now() + SETTLE_MAX;
        loop {
            let now = tokio::time::Instant::now();
            if now >= settle_deadline {
                break;
            }
            let wait_until = quiet_until.min(settle_deadline);
            match tokio::time::timeout_at(wait_until, receiver.recv()).await {
                Ok(Ok(event)) if event.session_id.as_deref() == Some(&self.session_id) => {
                    if event.method == "Page.lifecycleEvent" {
                        let frame = event.params.get("frameId").and_then(Value::as_str);
                        let loader = event.params.get("loaderId").and_then(Value::as_str);
                        let name = event
                            .params
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let same_loader = match (expected_loader.as_deref(), loader) {
                            (Some(expected), Some(actual)) => expected == actual,
                            _ => true,
                        };
                        if same_loader
                            && frame == Some(self.main_frame.as_str())
                            && matches!(name, "networkAlmostIdle" | "networkIdle")
                        {
                            break;
                        }
                    }
                    if matches!(
                        event.method.as_str(),
                        "Network.requestWillBeSent"
                            | "Network.responseReceived"
                            | "Network.loadingFinished"
                            | "Network.loadingFailed"
                    ) {
                        quiet_until = tokio::time::Instant::now() + SETTLE_QUIET;
                    }
                }
                Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) | Err(_) => break,
            }
        }
        Ok(())
    }

    /// HTML source via DOM.getDocument/getOuterHTML, including open Shadow
    /// DOM where the browser protocol supports includeShadowDOM.
    pub async fn source(&self) -> Result<String, BrowserError> {
        self.source_with_shadow(true).await
    }

    /// Document HTML; `include_shadow` serializes open shadow roots as
    /// declarative `<template shadowrootmode>` (upstream `pierce_shadow`).
    pub async fn source_with_shadow(&self, include_shadow: bool) -> Result<String, BrowserError> {
        // DOM node ids belong to one document. A page that replaces its document
        // between DOM.getDocument and DOM.getOuterHTML (a client-side redirect
        // right after load, as ocw.mit.edu does) invalidates the root id. That is
        // a race, not a fetch failure: resolve the new root and read again.
        let mut attempt = 0;
        loop {
            match self.outer_html_once(include_shadow).await {
                Ok(html) => return Ok(html),
                Err(BrowserError::Protocol(message))
                    if attempt < 2 && is_stale_node_error(&message) =>
                {
                    attempt += 1;
                    sleep(Duration::from_millis(50 * attempt)).await;
                }
                Err(error) => return Err(error),
            }
        }
    }

    async fn outer_html_once(&self, include_shadow: bool) -> Result<String, BrowserError> {
        // Only the root `#document` node id is needed for `DOM.getOuterHTML`;
        // `depth: -1` serializes the entire DOM tree over CDP and discards it.
        let document = self
            .connection
            .send_typed(
                dom::GetDocumentParams {
                    depth: Some(0),
                    pierce: Some(false),
                },
                Some(&self.session_id),
            )
            .await?;
        let response = self
            .connection
            .send_typed(
                dom::GetOuterHtmlParams::builder()
                    .node_id(document.root.node_id)
                    .include_shadow_dom(include_shadow)
                    .build(),
                Some(&self.session_id),
            )
            .await?;
        Ok(response.outer_html)
    }

    pub async fn current_url(&self) -> Result<String, BrowserError> {
        let result = self.raw("Page.getFrameTree", json!({})).await?;
        result
            .pointer("/frameTree/frame/url")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| BrowserError::Protocol("Page.getFrameTree has no URL".into()))
    }

    /// Locate a CSS element through DOM CDP commands, without Runtime.enable
    /// or JavaScript injection. This currently targets the main document only.
    async fn css_node(&self, selector: &str) -> Result<u64, BrowserError> {
        if selector.trim().is_empty() || selector.len() > 2048 || selector.contains('\0') {
            return Err(BrowserError::InvalidArgument(
                "CSS selector must be 1..=2048 bytes and contain no NUL".into(),
            ));
        }
        let root = self.raw("DOM.getDocument", json!({"depth":0})).await?;
        let root_id = root
            .pointer("/root/nodeId")
            .and_then(Value::as_u64)
            .filter(|id| *id > 0)
            .ok_or_else(|| BrowserError::Protocol("DOM root node missing".into()))?;
        let queried = self
            .raw(
                "DOM.querySelector",
                json!({"nodeId":root_id,"selector":selector}),
            )
            .await?;
        queried
            .get("nodeId")
            .and_then(Value::as_u64)
            .filter(|id| *id > 0)
            .ok_or_else(|| BrowserError::InvalidArgument("CSS selector matched no element".into()))
    }

    /// Click the center of the first matching element using real CDP mouse
    /// events, not a DOM-dispatched synthetic click. Does not enter iframes.
    pub async fn click_css(&self, selector: &str) -> Result<(), BrowserError> {
        let node = self.css_node(selector).await?;
        self.raw("DOM.scrollIntoViewIfNeeded", json!({"nodeId":node}))
            .await?;
        let model = self.raw("DOM.getBoxModel", json!({"nodeId":node})).await?;
        let quad = model
            .pointer("/model/content")
            .and_then(Value::as_array)
            .filter(|points| points.len() == 8)
            .ok_or_else(|| BrowserError::Protocol("element has no usable box model".into()))?;
        let mut position = [0.0_f64; 2];
        for pair in quad.as_chunks::<2>().0 {
            for (index, value) in pair.iter().enumerate() {
                position[index] += value
                    .as_f64()
                    .filter(|v| v.is_finite() && v.abs() <= 65536.0)
                    .ok_or_else(|| BrowserError::Protocol("invalid element coordinates".into()))?
                    / 4.0;
            }
        }
        if position[0] < 0.0 || position[1] < 0.0 {
            return Err(BrowserError::InvalidArgument(
                "element is outside the visible viewport".into(),
            ));
        }
        let [x, y] = position;
        self.raw(
            "Input.dispatchMouseEvent",
            json!({"type":"mousePressed","x":x,"y":y,
                "button":"left","clickCount":1}),
        )
        .await?;
        self.raw(
            "Input.dispatchMouseEvent",
            json!({"type":"mouseReleased","x":x,"y":y,
                "button":"left","clickCount":1}),
        )
        .await?;
        Ok(())
    }

    /// Focus the first CSS match and append UTF-8 text via Chrome's input
    /// domain. Deliberately not called `fill`: it does not clear existing text.
    pub async fn type_text_css(&self, selector: &str, text: &str) -> Result<(), BrowserError> {
        if text.len() > 65536 || text.contains('\0') {
            return Err(BrowserError::InvalidArgument(
                "input text exceeds 64 KiB or contains NUL".into(),
            ));
        }
        let node = self.css_node(selector).await?;
        self.raw("DOM.focus", json!({"nodeId":node})).await?;
        if !text.is_empty() {
            self.raw("Input.insertText", json!({"text":text})).await?;
        }
        Ok(())
    }

    /// Replace the value of a native input/textarea with UTF-8 text.
    /// Uses a focused Ctrl+A / Backspace / insertText sequence on the actual
    /// CDP Input domain, so ordinary input/change handlers can observe input.
    /// Rich contenteditable widgets and platform-specific shortcuts remain
    /// outside this contract.
    pub async fn fill_text_css(&self, selector: &str, text: &str) -> Result<(), BrowserError> {
        if text.len() > 65536 || text.contains('\0') {
            return Err(BrowserError::InvalidArgument(
                "input text exceeds 64 KiB or contains NUL".into(),
            ));
        }
        let node = self.css_node(selector).await?;
        let description = self.raw("DOM.describeNode", json!({"nodeId":node})).await?;
        let node_name = description
            .pointer("/node/nodeName")
            .and_then(Value::as_str)
            .ok_or_else(|| BrowserError::Protocol("element type unavailable".into()))?;
        if !matches!(node_name, "INPUT" | "TEXTAREA") {
            return Err(BrowserError::InvalidArgument(
                "fill_text_css only supports native input and textarea elements".into(),
            ));
        }
        if node_name == "INPUT" {
            let attributes = description
                .pointer("/node/attributes")
                .and_then(Value::as_array);
            let input_type = attributes
                .and_then(|attributes| {
                    attributes
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .find(|pair| {
                            pair[0]
                                .as_str()
                                .is_some_and(|key| key.eq_ignore_ascii_case("type"))
                        })
                        .and_then(|pair| pair[1].as_str())
                })
                .unwrap_or("text");
            if ![
                "text", "search", "email", "password", "url", "tel", "number",
            ]
            .iter()
            .any(|allowed| input_type.eq_ignore_ascii_case(allowed))
            {
                return Err(BrowserError::InvalidArgument(
                    "fill_text_css supports only editable text-like input types".into(),
                ));
            }
        }
        self.raw("DOM.focus", json!({"nodeId":node})).await?;
        for event_type in ["keyDown", "keyUp"] {
            self.raw(
                "Input.dispatchKeyEvent",
                json!({"type":event_type,"modifiers":2,"key":"a","code":"KeyA",
                    "windowsVirtualKeyCode":65,"nativeVirtualKeyCode":65}),
            )
            .await?;
        }
        self.press_key("Backspace").await?;
        if !text.is_empty() {
            self.raw("Input.insertText", json!({"text":text})).await?;
        }
        Ok(())
    }

    /// Press and release a supported physical key in the current page.
    pub async fn press_key(&self, key: &str) -> Result<(), BrowserError> {
        let (code, virtual_key) = match key {
            "Enter" => ("Enter", 13),
            "Tab" => ("Tab", 9),
            "Escape" => ("Escape", 27),
            "Backspace" => ("Backspace", 8),
            "Delete" => ("Delete", 46),
            "ArrowUp" => ("ArrowUp", 38),
            "ArrowDown" => ("ArrowDown", 40),
            "ArrowLeft" => ("ArrowLeft", 37),
            "ArrowRight" => ("ArrowRight", 39),
            _ => {
                return Err(BrowserError::InvalidArgument(
                    "unsupported key; use Enter/Tab/Escape/Backspace/Delete/Arrow keys".into(),
                ))
            }
        };
        for event_type in ["keyDown", "keyUp"] {
            self.raw(
                "Input.dispatchKeyEvent",
                json!({"type":event_type,"key":key,"code":code,
                    "windowsVirtualKeyCode":virtual_key,"nativeVirtualKeyCode":virtual_key}),
            )
            .await?;
        }
        Ok(())
    }

    /// The main frame's canonical HTTP(S) origin and CDP frame id, or `None`
    /// for a document without one (`about:blank`, `file:`, `data:`).
    ///
    /// `securityOrigin` is cross-checked so a frame cannot claim an origin it
    /// does not have; the server-supplied state origin is never trusted.
    async fn current_origin(&self) -> Result<Option<(String, String)>, BrowserError> {
        let tree = self.raw("Page.getFrameTree", json!({})).await?;
        let frame = tree
            .pointer("/frameTree/frame")
            .ok_or_else(|| BrowserError::Protocol("missing main frame".into()))?;
        let url = frame
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| BrowserError::Protocol("missing main frame URL".into()))?;
        let frame_id = frame
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| BrowserError::Protocol("missing main frame ID".into()))?;
        // `about:blank` parses as a URL but has an opaque origin.
        let Ok(parsed) = url::Url::parse(url) else {
            return Ok(None);
        };
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return Ok(None);
        }
        let origin = parsed.origin().ascii_serialization();
        if frame
            .get("securityOrigin")
            .and_then(Value::as_str)
            .is_some_and(|security| security != origin)
        {
            return Err(BrowserError::InvalidArgument(
                "main frame security origin mismatch".into(),
            ));
        }
        Ok(Some((origin, frame_id.to_owned())))
    }

    /// The main frame id from the frame tree (the target id on real Chrome,
    /// but a mock or a remote server may report another one).
    async fn main_frame_id(&self) -> Result<String, BrowserError> {
        let tree = self.raw("Page.getFrameTree", json!({})).await?;
        tree.pointer("/frameTree/frame/id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| BrowserError::Protocol("missing main frame ID".into()))
    }

    /// Resolve the first-party storage key for one frame.
    async fn storage_key(&self, frame_id: &str) -> Result<String, BrowserError> {
        let key_response = self
            .raw("Storage.getStorageKeyForFrame", json!({"frameId":frame_id}))
            .await?;
        key_response
            .get("storageKey")
            .and_then(Value::as_str)
            .filter(|key| !key.is_empty() && key.len() <= 4096)
            .map(str::to_owned)
            .ok_or_else(|| BrowserError::Protocol("missing storage key for main frame".into()))
    }

    /// Resolve the first-party storage key from the *current page session*.
    /// The server-supplied state origin is never passed as a CDP storage target.
    async fn storage_context(&self) -> Result<StorageContext, BrowserError> {
        let Some((origin, frame_id)) = self.current_origin().await? else {
            return Err(BrowserError::InvalidArgument(
                "localStorage requires an HTTP(S) top-level page".into(),
            ));
        };
        let storage_key = self.storage_key(&frame_id).await?;
        Ok(StorageContext {
            origin,
            storage_key,
        })
    }

    /// Serve this page's documents from memory instead of the network: only
    /// the top-level document of the origin being visited is fulfilled and
    /// every other request is aborted (see `BrowserClient::storage_page`).
    async fn enable_local_documents(&self) -> Result<(), BrowserError> {
        self.monitor.lock().local_documents = true;
        self.sync_fetch_interception().await
    }

    /// Navigate to `origin` through the local-document hook and return the
    /// committed document's storage key.
    async fn visit_origin(&self, origin: &str) -> Result<String, BrowserError> {
        self.monitor.lock().local_origin = Some(origin.to_owned());
        let outcome: Result<String, BrowserError> = async {
            self.navigate(&format!("{origin}/"), LOCAL_DOCUMENT_TIMEOUT)
                .await?;
            match self.current_origin().await? {
                Some((current, frame_id)) if current == origin => self.storage_key(&frame_id).await,
                Some((current, _)) => Err(BrowserError::Protocol(format!(
                    "local document committed at {current} instead of {origin}"
                ))),
                None => Err(BrowserError::Protocol(
                    "local document has no HTTP(S) origin".into(),
                )),
            }
        }
        .await;
        self.monitor.lock().local_origin = None;
        outcome
    }

    /// This origin's IndexedDB in Playwright's shape.
    ///
    /// Chrome's experimental CDP `IndexedDB` domain can enumerate a database
    /// (`requestDatabaseNames`/`requestDatabase`/`requestData`) but has no
    /// command that writes a record, and `requestData` hands back
    /// `Runtime.RemoteObject` values. Collection and restore therefore both run
    /// through the page's own IndexedDB API, which is also what Playwright's
    /// injected storage script does.
    async fn collect_indexed_db(&self) -> Result<Vec<Value>, BrowserError> {
        let value = self
            .evaluate_expression(state::INDEXED_DB_COLLECT_SCRIPT, None, true)
            .await?;
        if let Some(error) = value.get("error").and_then(Value::as_str) {
            return Err(BrowserError::InvalidArgument(error.to_owned()));
        }
        let databases = value
            .get("databases")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                BrowserError::Protocol("IndexedDB collector returned no databases".into())
            })?;
        Ok(databases.clone())
    }

    /// Replace this origin's IndexedDB with Playwright's snapshot.
    async fn restore_indexed_db(&self, databases: &[Value]) -> Result<(), BrowserError> {
        if databases.is_empty() {
            return Ok(());
        }
        let payload = Value::Array(databases.to_vec());
        let outcome = self
            .evaluate_expression(state::INDEXED_DB_RESTORE_SCRIPT, Some(&payload), true)
            .await?;
        match outcome.as_str() {
            None => Ok(()),
            Some(message) => Err(BrowserError::InvalidArgument(message.to_owned())),
        }
    }

    async fn get_local_storage(&self, key: &str) -> Result<Vec<LocalStorageItem>, BrowserError> {
        let storage_id = json!({"storageKey":key,"isLocalStorage":true});
        let result = self
            .raw(
                "DOMStorage.getDOMStorageItems",
                json!({"storageId":storage_id}),
            )
            .await?;
        let entries = result
            .get("entries")
            .and_then(Value::as_array)
            .ok_or_else(|| BrowserError::Protocol("DOMStorage returned no entries array".into()))?;
        if entries.len() > MAX_LOCAL_STORAGE_ITEMS {
            return Err(BrowserError::InvalidArgument(
                "too many localStorage items".into(),
            ));
        }
        let mut items = Vec::with_capacity(entries.len());
        for entry in entries {
            let pair = entry
                .as_array()
                .filter(|pair| pair.len() == 2)
                .ok_or_else(|| BrowserError::Protocol("invalid DOMStorage entry".into()))?;
            let name = pair[0]
                .as_str()
                .ok_or_else(|| BrowserError::Protocol("invalid DOMStorage name".into()))?;
            let value = pair[1]
                .as_str()
                .ok_or_else(|| BrowserError::Protocol("invalid DOMStorage value".into()))?;
            items.push(LocalStorageItem {
                name: name.to_owned(),
                value: value.to_owned(),
            });
        }
        items.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(items)
    }

    async fn replace_local_storage(
        &self,
        key: &str,
        items: &[LocalStorageItem],
    ) -> Result<(), BrowserError> {
        let storage_id = json!({"storageKey":key,"isLocalStorage":true});
        self.raw("DOMStorage.clear", json!({"storageId":storage_id}))
            .await?;
        for item in items {
            self.raw(
                "DOMStorage.setDOMStorageItem",
                json!({
                    "storageId":storage_id,"key":item.name,"value":item.value
                }),
            )
            .await?;
        }
        Ok(())
    }

    /// Let the network feed record what the transport has delivered, then
    /// give in-flight API responses a short grace window after the top-level
    /// load event.
    async fn collect_network_events(&self) {
        use std::sync::atomic::Ordering;
        let Some(feed) = &self.network_feed else {
            return;
        };
        tokio::task::yield_now().await;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(200);
        while !feed.caught_up.load(Ordering::Acquire) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let deadline = tokio::time::Instant::now() + Duration::from_millis(120);
        while self.network.lock().await.awaiting_api_completion()
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn refresh_network(&self) {
        self.collect_network_events().await;
        let ready = self.network.lock().await.take_ready();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        for id in ready {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let result = self
                .connection
                .send_with_timeout(
                    "Network.getResponseBody",
                    json!({"requestId":id}),
                    Some(&self.session_id),
                    remaining,
                )
                .await;
            let Ok(response) = result else {
                continue;
            };
            if response.get("base64Encoded").and_then(Value::as_bool) != Some(false) {
                continue; // CDP binary or unknown encoding must not be retained.
            }
            let Some(raw) = response
                .get("body")
                .and_then(Value::as_str)
                .filter(|body| body.len() <= MAX_NETWORK_BODY_BYTES)
            else {
                continue;
            };
            let mime = self
                .network
                .lock()
                .await
                .records
                .iter()
                .rev()
                .find(|record| record.request_id.as_deref() == Some(id.as_str()))
                .and_then(|record| {
                    record.mime_type.clone().or_else(|| {
                        record
                            .headers
                            .iter()
                            .find(|(key, _)| key.eq_ignore_ascii_case("content-type"))
                            .map(|(_, value)| value.clone())
                    })
                });
            if let Some(body) = sanitized_api_body(raw, mime.as_deref()) {
                self.network.lock().await.store_body(&id, body);
            }
        }
        // Chrome omits `request.postData` for streams and large uploads and
        // flags them with `hasPostData`. Upstream's Playwright request always
        // carries the buffer, so ask CDP for it; a transport that does not
        // implement the command simply leaves the body absent.
        let pending = self.network.lock().await.take_pending_request_bodies();
        for id in pending {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let content_type = self.network.lock().await.request_content_type(&id);
            let result = self
                .connection
                .send_with_timeout(
                    "Network.getRequestPostData",
                    json!({"requestId":id}),
                    Some(&self.session_id),
                    remaining,
                )
                .await;
            let Ok(response) = result else {
                continue;
            };
            let Some(raw) = response
                .get("postData")
                .and_then(Value::as_str)
                .filter(|body| body.len() <= MAX_NETWORK_BODY_BYTES)
            else {
                continue;
            };
            if let Some(body) = sanitized_request_body(raw, content_type.as_deref()) {
                self.network.lock().await.store_request_body(&id, body);
            }
        }
    }

    /// Snapshot of a page's bounded network history, including captured API bodies.
    pub async fn network_records(&self) -> Vec<NetworkRecord> {
        self.refresh_network().await;
        self.network.lock().await.records.iter().cloned().collect()
    }

    /// Upstream `max_recorded_requests` (`_network.py` `NetworkRecorder`): how
    /// many responses this page keeps. Upstream rejects a value below 1 with
    /// `ValueError("max_requests must be greater than zero.")`; the port answers
    /// with a typed `InvalidArgument` and leaves the ring unchanged.
    pub async fn set_max_recorded_requests(
        &self,
        max_recorded_requests: usize,
    ) -> Result<(), BrowserError> {
        if max_recorded_requests == 0 {
            return Err(BrowserError::InvalidArgument(
                "max_recorded_requests must be greater than zero".into(),
            ));
        }
        let mut capture = self.network.lock().await;
        capture.max_records = max_recorded_requests;
        while capture.records.len() > max_recorded_requests {
            capture.evict_oldest();
        }
        Ok(())
    }

    /// The ring capacity in force, for callers that report the recording range.
    pub async fn max_recorded_requests(&self) -> usize {
        self.network.lock().await.max_records
    }

    /// Search captured textual API response bodies (case-sensitive).
    pub async fn search_network_bodies(&self, needle: &str) -> Vec<NetworkRecord> {
        if needle.is_empty() || needle.len() > 256 {
            return Vec::new();
        }
        self.network_records()
            .await
            .into_iter()
            .filter(|record| {
                record
                    .body
                    .as_ref()
                    .is_some_and(|body| body.contains(needle))
            })
            .collect()
    }

    /// Preserve the existing take-and-clear contract for BrowserClient and MCP.
    /// The bounded ring can evict the navigation's Document response under a
    /// burst of subresources, but MCP derives the HTTP status from this list.
    /// Put the separately held documents first (the caller's default filters
    /// start after them), with the oldest navigation document last so the
    /// reverse status scan sees it before later iframe documents.
    pub async fn take_network(&self) -> Vec<NetworkRecord> {
        let (mut records, documents) = self.take_network_and_documents().await;
        let document_ids: HashSet<String> = documents
            .iter()
            .filter_map(|record| record.request_id.clone())
            .collect();
        records.retain(|record| {
            record
                .request_id
                .as_deref()
                .is_none_or(|id| !document_ids.contains(id))
        });
        let mut merged: Vec<NetworkRecord> = documents.into_iter().rev().collect();
        merged.extend(records);
        merged
    }

    /// Take the bounded ring together with the navigation's document responses,
    /// in a single lock so a late `Network.responseReceived` cannot land between
    /// the two reads.
    async fn take_network_and_documents(&self) -> (Vec<NetworkRecord>, Vec<NetworkRecord>) {
        self.take_network_and_documents_with_bodies(true).await
    }

    async fn take_network_and_documents_with_bodies(
        &self,
        fetch_bodies: bool,
    ) -> (Vec<NetworkRecord>, Vec<NetworkRecord>) {
        if fetch_bodies {
            self.refresh_network().await;
        } else {
            self.wait_network_caught_up(Duration::from_millis(200))
                .await;
        }
        let mut state = self.network.lock().await;
        let records = state.records.drain(..).collect();
        let documents = state.documents.drain(..).collect();
        state.clear();
        (records, documents)
    }

    /// Explicit JavaScript evaluation, never called from `get`/`source`.
    /// Runtime stays disabled: only the `Runtime.evaluate` command response
    /// (`exceptionDetails` / `result.value`) is used, and no Runtime event is
    /// subscribed, so `Runtime.enable` would only leak the domain to the page.
    pub async fn evaluate(&self, expression: &str) -> Result<Value, BrowserError> {
        let value = self
            .raw(
                "Runtime.evaluate",
                json!({
                    "expression": expression, "returnByValue": true, "awaitPromise": true
                }),
            )
            .await?;
        if let Some(error) = value.get("exceptionDetails") {
            return Err(BrowserError::Protocol(error.to_string()));
        }
        Ok(value
            .pointer("/result/value")
            .cloned()
            .unwrap_or(Value::Null))
    }

    /// Returns an encoded PNG/JPEG CDP screenshot; limits page size and response size.
    /// This does not initialize Runtime or execute page JavaScript.
    pub async fn screenshot(
        &self,
        image_type: &str,
        quality: Option<u8>,
        full_page: bool,
    ) -> Result<String, BrowserError> {
        if !matches!(image_type, "png" | "jpeg") || (image_type == "png" && quality.is_some()) {
            return Err(BrowserError::InvalidArgument(
                "invalid screenshot format or quality".into(),
            ));
        }
        let mut args = json!({"format": image_type, "fromSurface": true});
        if let Some(quality) = quality {
            if quality > 100 {
                return Err(BrowserError::InvalidArgument(
                    "JPEG quality must be 0-100".into(),
                ));
            }
            args["quality"] = json!(quality);
        }
        if full_page {
            let layout = self.raw("Page.getLayoutMetrics", json!({})).await?;
            let size = layout
                .get("cssContentSize")
                .or_else(|| layout.get("contentSize"))
                .ok_or_else(|| BrowserError::Protocol("CDP layout metrics missing".into()))?;
            let width = size["width"].as_f64().unwrap_or(0.0);
            let height = size["height"].as_f64().unwrap_or(0.0);
            if !(width.is_finite()
                && height.is_finite()
                && width > 0.0
                && height > 0.0
                && width <= 8192.0
                && height <= 8192.0
                && width * height <= 32_000_000.0)
            {
                return Err(BrowserError::InvalidArgument(
                    "full-page screenshot exceeds 8192px or 32MP limits".into(),
                ));
            }
            args["captureBeyondViewport"] = json!(true);
            args["clip"] = json!({"x":0,"y":0,"width":width,"height":height,"scale":1});
        }
        self.capture_screenshot(args).await
    }

    /// Run `Page.captureScreenshot` and validate the encoded result size.
    pub(crate) async fn capture_screenshot(&self, args: Value) -> Result<String, BrowserError> {
        // Large viewports on a busy host can exceed the transport's 20 s
        // default; callers bound the operation with the tool's own timeout.
        let response = self
            .connection
            .send_with_timeout(
                "Page.captureScreenshot",
                args,
                Some(&self.session_id),
                Duration::from_secs(120),
            )
            .await?;
        let encoded = response
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| BrowserError::Protocol("screenshot data missing".into()))?;
        if encoded.is_empty()
            || encoded.len() > MAX_SCREENSHOT_BASE64_BYTES
            || encoded.len() % 4 != 0
            || !encoded
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'=')
        {
            return Err(BrowserError::Protocol(
                "invalid or oversized screenshot data".into(),
            ));
        }
        Ok(encoded.to_owned())
    }

    pub async fn close(self) -> Result<(), BrowserError> {
        self.connection
            .send(
                "Target.closeTarget",
                json!({"targetId":self.target_id}),
                None,
            )
            .await?;
        Ok(())
    }
}

/// First `document.readyState` probe after the document committed. A browser
/// that emits lifecycle `load` does so well inside this window, so the normal
/// path never pays for a probe.
const READY_LOAD_GRACE: Duration = Duration::from_millis(750);

/// Spacing between readiness probes while the main-frame `load` is missing.
const READY_POLL_INTERVAL: Duration = Duration::from_millis(400);

/// Slack after the caller's navigation deadline before the transport gives up
/// on the command itself. The caller's deadline stays authoritative; this only
/// stops the transport's fixed 20 s from cutting a longer configured budget.
const NAVIGATION_COMMAND_GRACE: Duration = Duration::from_secs(5);

fn navigation_command_budget(navigation_timeout: Duration) -> Duration {
    navigation_timeout.saturating_add(NAVIGATION_COMMAND_GRACE)
}

/// True when a DOM command named a node from a document that has since been
/// replaced. Only this specific race is retried; other protocol errors are
/// returned unchanged.
fn is_stale_node_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("could not find node with given id")
        || lower.contains("no node with given id")
        || lower.contains("node with given id does not belong to the document")
}

pub fn detect_block(
    body: &str,
    status: Option<u16>,
    headers: &BTreeMap<String, String>,
) -> Option<BlockKind> {
    // A page with its own substantial body is not an interstitial, whatever
    // scripts it embeds. This is the "return the page when it has content"
    // rule upstream follows by never inspecting the body at all. Challenge
    // pages carry a few hundred characters at most.
    if visible_text_chars(body) >= MIN_BLOCK_PAGE_TEXT {
        return None;
    }
    let lower = body.to_ascii_lowercase();
    // A Cloudflare-protected site injects `/cdn-cgi/challenge-platform/`
    // scripts (Bot Fight Mode's jsd/main.js) into ordinary pages, and any form
    // can embed Turnstile. Those URLs alone are not evidence of an
    // interstitial: upstream only looks at the challenge's own cType field and
    // returns the page. The markers below belong to the challenge document.
    let ctype = [
        "ctype: 'non-interactive'",
        "ctype: 'managed'",
        "ctype: 'interactive'",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    if ctype
        || lower.contains("_cf_chl_opt")
        || (lower.contains("<title>just a moment") && lower.contains("cloudflare"))
        || lower.contains("checking your browser before accessing")
        || (status == Some(403)
            && headers.iter().any(|(key, value)| {
                key.eq_ignore_ascii_case("server")
                    && value.to_ascii_lowercase().contains("cloudflare")
            }))
    {
        return Some(BlockKind::CloudflareChallenge);
    }
    let captcha_widget = lower.contains("g-recaptcha")
        || lower.contains("h-captcha")
        || lower.contains("hcaptcha.com/1/api.js");
    let captcha_prompt = lower.contains("verify you are human")
        || lower.contains("please verify you are a human")
        || lower.contains("checking if the site connection is secure");
    if captcha_widget && captcha_prompt {
        return Some(BlockKind::Captcha);
    }
    None
}

/// Minimum visible text for a page to be treated as a document rather than a
/// challenge interstitial. Cloudflare's page is short ("Just a moment...",
/// "Checking your browser...", a Ray ID); real content is far longer.
const MIN_BLOCK_PAGE_TEXT: usize = 500;

/// Count non-whitespace characters outside tags and `script`/`style` bodies.
/// Entities are counted as written: this only has to separate an interstitial
/// from a real document, not to reproduce the extractor.
fn visible_text_chars(html: &str) -> usize {
    let lower = html.to_ascii_lowercase();
    let bytes = html.as_bytes();
    let mut count = 0;
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'<' {
            let rest = &lower[index..];
            let closing = if rest.starts_with("<script") {
                Some("</script")
            } else if rest.starts_with("<style") {
                Some("</style")
            } else {
                None
            };
            if let Some(closing) = closing {
                index = rest
                    .find(closing)
                    .map(|end| index + end + closing.len())
                    .and_then(|after| lower[after..].find('>').map(|end| after + end + 1))
                    .unwrap_or(bytes.len());
                continue;
            }
            if let Some(end) = rest.find('>') {
                index += end + 1;
                continue;
            }
        }
        let ch = html[index..].chars().next().expect("index is a boundary");
        if !ch.is_whitespace() {
            count += 1;
        }
        index += ch.len_utf8();
    }
    count
}

/// A launched browser (Chrome, or Obscura and, on Linux, its workers) must not
/// outlive the process that owns it. `kill_on_drop` only runs when this
/// process unwinds normally; a caller's timeout (SIGTERM), a crash or a test
/// binary that exits with the client still alive would leave the browser
/// running, so on Linux the kernel kills it when the spawning thread exits.
/// The thread that launches a browser is the runtime thread that owns the
/// client, which lives as long as the client.
fn die_with_parent(cmd: &mut Command) {
    #[cfg(target_os = "linux")]
    {
        const PR_SET_PDEATHSIG: std::os::raw::c_int = 1;
        const SIGKILL: std::os::raw::c_ulong = 9;
        let parent = std::process::id() as std::os::raw::c_int;
        // SAFETY: between fork and exec only async-signal-safe calls happen
        // (prctl, getppid, _exit).
        unsafe {
            cmd.pre_exec(move || {
                if prctl(PR_SET_PDEATHSIG, SIGKILL) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // The parent may have died before prctl took effect.
                if getppid() != parent {
                    _exit(1);
                }
                Ok(())
            });
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = cmd;
    }
}

// Declared directly instead of through the `libc` crate: adding a dependency
// would change Cargo.lock for three functions that are already linked by std.
#[cfg(target_os = "linux")]
extern "C" {
    fn prctl(option: std::os::raw::c_int, ...) -> std::os::raw::c_int;
    fn getppid() -> std::os::raw::c_int;
    fn _exit(status: std::os::raw::c_int) -> !;
}

/// The `--proxy-server` value itself must be credential-free: it is a command
/// line, readable by every process of this user. Credentials travel separately
/// ([`LaunchOptions::proxy_auth`]) and are answered over CDP.
fn validate_proxy(proxy: Option<&str>) -> Result<(), BrowserError> {
    if proxy.is_some_and(|proxy| {
        proxy.contains('@')
            || proxy
                .chars()
                .any(|ch| ch.is_control() || ch.is_whitespace())
    }) {
        return Err(BrowserError::InvalidArgument(
            "proxy must be a host:port or proxy URL without credentials; pass them as username/password".into(),
        ));
    }
    Ok(())
}

/// Start the D-027 egress guard for a launch.
///
/// A caller-supplied proxy is refused in combination with the guard: the proxy
/// resolves the destination itself, so the checked addresses would not be the
/// ones dialled (D-024). The launched browsers use the guard's peer-owner gate:
/// Chrome's `--proxy-server` cannot carry credentials, and the pinned Obscura
/// build does not send `Proxy-Authorization` for plain-http requests (see
/// `docs/DECISIONS.md` D-027). [`NetGuard::with_proxy_token`] stays available
/// for callers whose client can send proxy credentials.
async fn start_net_guard(
    guard: &Option<NetGuard>,
    proxy: Option<&str>,
) -> Result<Option<RunningNetGuard>, BrowserError> {
    match guard {
        None => Ok(None),
        Some(_) if proxy.is_some() => Err(BrowserError::InvalidArgument(
            "a destination guard cannot be combined with a proxy: the proxy would resolve the destination itself".into(),
        )),
        Some(guard) => Ok(Some(guard.clone().start().await?)),
    }
}

/// Switches that would replace the guard's proxy in a Chrome launch.
///
/// `--no-proxy-server`, a PAC URL and auto-detect win over `--proxy-server` by
/// Chrome's own precedence rules, so appending the guard's switches later
/// cannot neutralise them; the rest are refused as well because no caller needs
/// them behind a guard. WebRTC switches are *not* here: upstream's
/// `block_webrtc` legitimately passes them, and the guard appends its own
/// values afterwards, which is the one Chrome keeps.
const GUARD_OVERRIDING_SWITCHES: &[&str] = &[
    "--proxy-server",
    "--proxy-bypass-list",
    "--proxy-pac-url",
    "--no-proxy-server",
    "--proxy-auto-detect",
    "--enable-quic",
];

/// The first `extra_args` switch that would override the destination guard.
///
/// Chrome keeps the last occurrence of a switch, so silently appending the
/// guard's flags is not enough: a caller that passes `--proxy-server` would
/// otherwise disable the guard without an error.
fn guard_overriding_switch(args: &[String]) -> Option<&str> {
    args.iter().find_map(|arg| {
        let name = arg.split_once('=').map_or(arg.as_str(), |(name, _)| name);
        GUARD_OVERRIDING_SWITCHES
            .iter()
            .any(|switch| name.eq_ignore_ascii_case(switch))
            .then_some(name)
    })
}

async fn private_temp_dir() -> Result<PathBuf, BrowserError> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("rustscrapling-cdp-{}-{nanos}", std::process::id()));
    tokio::fs::create_dir(&dir)
        .await
        .map_err(|e| BrowserError::Io(e.to_string()))?;
    Ok(dir)
}

/// `obscura serve --ready-file` atomically writes
/// `{"pid":..,"host":"127.0.0.1","port":N,"websocket_path":"/devtools/browser"}`
/// once V8 is initialized and the port is bound.
/// Startup polling backoff shared by the Obscura / Chrome ready waits:
/// start at 10 ms and double up to the 100 ms cadence the fixed-interval
/// loops used before, so a ready endpoint is noticed quickly without
/// busy-spinning for the whole wait.
fn startup_poll_interval(attempt: usize) -> Duration {
    let shift = attempt.min(4) as u32;
    Duration::from_millis((10u64 << shift).min(100))
}

async fn read_obscura_ready_file(path: &Path, child: &mut Child) -> Result<String, BrowserError> {
    for attempt in 0..160 {
        if let Ok(contents) = tokio::fs::read_to_string(path).await {
            if let Some(endpoint) = parse_obscura_ready(&contents) {
                return Ok(endpoint);
            }
        }
        if child
            .try_wait()
            .map_err(|e| BrowserError::Io(e.to_string()))?
            .is_some()
        {
            return Err(BrowserError::Io(
                "Obscura exited before opening a CDP port".into(),
            ));
        }
        sleep(startup_poll_interval(attempt)).await;
    }
    Err(BrowserError::Timeout("Obscura ready file".into()))
}

fn parse_obscura_ready(contents: &str) -> Option<String> {
    let ready: Value = serde_json::from_str(contents).ok()?;
    let port = u16::try_from(ready.get("port")?.as_u64()?).ok()?;
    let path = ready
        .get("websocket_path")
        .and_then(Value::as_str)
        .unwrap_or("/devtools/browser");
    if port == 0 || !path.starts_with("/devtools/browser") {
        return None;
    }
    // Always connect over loopback; the server was told to bind there.
    Some(format!("ws://127.0.0.1:{port}{path}"))
}

/// The last bytes Chrome wrote to stderr, kept so a launch that never opens
/// its CDP port says why (sandbox, D-Bus, missing library) instead of only
/// "timeout". The pipe is drained for the whole life of the process: an
/// unread pipe would block Chrome once the kernel buffer fills.
struct StderrTail(Arc<std::sync::Mutex<std::collections::VecDeque<u8>>>);

impl StderrTail {
    const LIMIT: usize = 4096;

    fn drain(stderr: Option<tokio::process::ChildStderr>) -> Self {
        let tail = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
        if let Some(mut stderr) = stderr {
            let sink = Arc::clone(&tail);
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let mut buf = [0u8; 4096];
                while let Ok(n) = stderr.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let mut tail = sink.lock().unwrap_or_else(|e| e.into_inner());
                    tail.extend(&buf[..n]);
                    let excess = tail.len().saturating_sub(Self::LIMIT);
                    tail.drain(..excess);
                }
            });
        }
        Self(tail)
    }

    /// Append the captured stderr to a launch error. Waits briefly so output
    /// written just before a crash is not lost to the reader task.
    async fn annotate(&self, error: BrowserError) -> BrowserError {
        sleep(Duration::from_millis(100)).await;
        let bytes: Vec<u8> = {
            let tail = self.0.lock().unwrap_or_else(|e| e.into_inner());
            tail.iter().copied().collect()
        };
        let text = String::from_utf8_lossy(&bytes);
        classify_launch_stderr(error, &text)
    }
}

/// Annotate a Chrome launch error with captured stderr, upgrading sandbox
/// refusal diagnostics (`Running as root without --no-sandbox` / `No usable
/// sandbox`) into [`BrowserError::SandboxUnavailable`] (Issue #148).
pub fn classify_launch_stderr(error: BrowserError, stderr: &str) -> BrowserError {
    let text = stderr.trim();
    if text.is_empty() {
        return error;
    }
    let with = |message: String| {
        format!(
            "{message}; Chrome stderr (last {} bytes): {text}",
            stderr.len()
        )
    };
    if is_sandbox_launch_failure(text) {
        let base = match error {
            BrowserError::Timeout(message)
            | BrowserError::Io(message)
            | BrowserError::SandboxUnavailable(message) => message,
            other => other.to_string(),
        };
        return BrowserError::SandboxUnavailable(with(base));
    }
    match error {
        BrowserError::Timeout(message) => BrowserError::Timeout(with(message)),
        BrowserError::Io(message) => BrowserError::Io(with(message)),
        other => other,
    }
}

async fn read_debugging_endpoint(
    profile: &Path,
    child: &mut Child,
) -> Result<String, BrowserError> {
    let path = profile.join("DevToolsActivePort");
    let started = std::time::Instant::now();
    for attempt in 0.. {
        if let Ok(contents) = tokio::fs::read_to_string(&path).await {
            let mut lines = contents.lines();
            if let (Some(port), Some(path)) = (lines.next(), lines.next()) {
                if port.parse::<u16>().is_ok() && path.starts_with("/devtools/browser/") {
                    return Ok(format!("ws://127.0.0.1:{port}{path}"));
                }
            }
        }
        if child
            .try_wait()
            .map_err(|e| BrowserError::Io(e.to_string()))?
            .is_some()
        {
            return Err(BrowserError::Io(
                "Chrome exited before opening a CDP port".into(),
            ));
        }
        if started.elapsed() >= CHROME_STARTUP_TIMEOUT {
            break;
        }
        sleep(startup_poll_interval(attempt)).await;
    }
    Err(BrowserError::Timeout(format!(
        "Chrome DevToolsActivePort after {:.1} s",
        started.elapsed().as_secs_f64()
    )))
}

/// How long a launched Chrome may take to write `DevToolsActivePort`:
/// Playwright's launch `timeout` default, 30 s. The former budget of 130 polls
/// (about 12.75 s) was shorter, and on a cold CI runner Chrome was still
/// starting — logging to stderr — when it ran out (issue #49).
const CHROME_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(test)]
mod cdp_endpoint_tests {
    use super::check_cdp_endpoint;

    #[test]
    fn only_loopback_or_allowlisted_websocket_endpoints() {
        for ok in [
            "ws://127.0.0.1:9222/devtools/browser/x",
            "ws://localhost:9222/devtools/browser/x",
            "ws://[::1]:9222/devtools/browser/x",
            "wss://127.0.0.2:1/devtools/browser/x",
        ] {
            assert!(check_cdp_endpoint(ok, None).is_ok(), "{ok}");
        }
        for bad in [
            "ws://10.0.0.5:9222/devtools/browser/x",
            "ws://browser.example:9222/devtools/browser/x",
            "http://127.0.0.1:9222/json/version",
            "ws://user:pass@127.0.0.1:9222/devtools/browser/x",
            "ws://127.0.0.1:9222/devtools/browser/x\n",
            "file:///tmp/socket",
            "not a url",
        ] {
            assert!(check_cdp_endpoint(bad, None).is_err(), "{bad}");
        }
        let allow = Some("browser.example, 10.0.0.5");
        assert!(check_cdp_endpoint("wss://Browser.Example/devtools/browser/x", allow).is_ok());
        assert!(check_cdp_endpoint("ws://10.0.0.5:9222/devtools/browser/x", allow).is_ok());
        assert!(check_cdp_endpoint("ws://10.0.0.6:9222/devtools/browser/x", allow).is_err());
        assert!(check_cdp_endpoint("ws://evil.browser.example/x", allow).is_err());
    }
}

/// State files are credentials: reading and writing them keeps D-035's
/// protections. These two tests live with the crate API because the evidence
/// table pins them here; the format rules themselves are covered by
/// `crate::state::tests`.
#[cfg(test)]
mod state_file_tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rs-state-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn invalid(result: Result<BrowserState, BrowserError>) -> String {
        match result {
            Err(BrowserError::InvalidArgument(message)) => message,
            other => panic!("expected InvalidArgument, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn malicious_state_files_are_refused() {
        let dir = dir("read");
        let valid = dir.join("ok.json");
        std::fs::write(
            &valid,
            r#"{"version":1,"cookies":[{"name":"a","value":"b"}]}"#,
        )
        .unwrap();
        assert_eq!(read_state_file(&valid).await.unwrap().cookies.len(), 1);

        // Oversized (sparse file, no 4 MiB write needed).
        let big = dir.join("big.json");
        std::fs::File::create(&big)
            .unwrap()
            .set_len(MAX_STATE_BYTES as u64 + 1)
            .unwrap();
        assert!(invalid(read_state_file(&big).await).contains("4 MiB"));
        // Deep nesting is a JSON error, not a stack overflow.
        let deep = dir.join("deep.json");
        std::fs::write(
            &deep,
            format!(
                r#"{{"version":1,"cookies":{}{}}}"#,
                "[".repeat(100_000),
                "]".repeat(100_000)
            ),
        )
        .unwrap();
        assert_eq!(
            invalid(read_state_file(&deep).await),
            "invalid browser state JSON"
        );
        // Wrong schema, garbage and an unknown IndexedDB field.
        for (name, body, message) in [
            (
                "schema.json",
                r#"{"version":"x","cookies":{}}"#,
                "invalid browser state JSON",
            ),
            (
                "garbage.json",
                "\u{0}not json",
                "invalid browser state JSON",
            ),
            (
                "idb.json",
                r#"{"version":2,"cookies":[],"indexedDB":[]}"#,
                "invalid browser state JSON",
            ),
        ] {
            let path = dir.join(name);
            std::fs::write(&path, body).unwrap();
            assert_eq!(invalid(read_state_file(&path).await), message, "{name}");
        }
        // Directories and symlinks (even to a valid state) are refused.
        assert!(invalid(read_state_file(&dir).await).contains("regular file"));
        #[cfg(unix)]
        {
            let link = dir.join("link.json");
            std::os::unix::fs::symlink(&valid, &link).unwrap();
            assert!(invalid(read_state_file(&link).await).contains("regular file"));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn state_writes_are_private_and_never_overwrite_or_follow_links() {
        let dir = dir("write");
        let state = BrowserState {
            cookies: vec![json!({"name":"sid","value":"secret"})],
            origins: Vec::new(),
        };
        let path = dir.join("s.json");
        write_state_file(&path, &state).await.unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Existing file: refused, content unchanged.
        assert!(write_state_file(&path, &state).await.is_err());
        assert_eq!(read_state_file(&path).await.unwrap(), state);
        #[cfg(unix)]
        {
            // A dangling symlink pointing outside: refused, target not created.
            let target = dir.join("outside-target");
            let link = dir.join("link.json");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(write_state_file(&link, &state).await.is_err());
            assert!(!target.exists());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}

mod nav_ready;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::{
        record_network, sanitized_request_headers, MAX_DOCUMENT_RECORDS,
        MAX_NETWORK_TOTAL_BODY_BYTES,
    };

    /// G-03's measurement had `window.outerWidth`/`outerHeight` at 1280x960
    /// while `screen` was the upstream 1920x1080. The launch window is the
    /// screen size, and every page resizes it to its own viewport.
    #[test]
    fn the_launch_window_matches_the_upstream_viewport() {
        assert_eq!(
            window_size_switch(),
            format!(
                "--window-size={},{}",
                UPSTREAM_VIEWPORT.0, UPSTREAM_VIEWPORT.1
            )
        );
        assert_eq!(window_size_switch(), "--window-size=1920,1080");
    }

    #[test]
    fn the_navigation_command_budget_follows_the_caller_and_beats_the_old_default() {
        // A synchronous `Page.navigate` (Obscura) must be allowed the whole
        // caller budget; the transport's former fixed 20 s cut it early.
        assert_eq!(
            navigation_command_budget(Duration::from_secs(30)),
            Duration::from_secs(35)
        );
        assert!(navigation_command_budget(Duration::from_secs(30)) > Duration::from_secs(20));
        // A short budget stays short: the caller's deadline, not a floor.
        assert_eq!(
            navigation_command_budget(Duration::from_secs(5)),
            Duration::from_secs(10)
        );
    }

    #[test]
    fn network_history_is_bounded_and_old_ids_are_not_reused() {
        let mut capture = NetworkCapture::default();
        let capacity = capture.max_records;
        assert_eq!(capacity, UPSTREAM_MAX_RECORDED_REQUESTS);
        for number in 0..(capacity + 30) {
            capture.observe(&CdpEvent {
                method: "Network.responseReceived".into(),
                session_id: Some("session-a".into()),
                params: json!({
                    "requestId":format!("id-{number}"),
                    "type":"XHR",
                    "response":{"url":format!("https://example.test/api/{number}"),
                        "status":200,"mimeType":"application/json","headers":{}}
                }),
            });
            capture.observe(&CdpEvent {
                method: "Network.loadingFinished".into(),
                session_id: Some("session-a".into()),
                params: json!({"requestId":format!("id-{number}"),"encodedDataLength":12}),
            });
        }
        assert_eq!(capture.records.len(), capacity);
        assert!(capture.documents.len() <= MAX_DOCUMENT_RECORDS);
        assert_eq!(capture.ready.len(), capacity);
        assert!(!capture.finished.contains("id-0"));
        assert_eq!(
            capture.records.front().unwrap().request_id.as_deref(),
            Some("id-30")
        );
        capture.store_body("id-0", "should never attach to a later request".into());
        assert!(capture.records.iter().all(|record| record.body.is_none()));
    }

    #[test]
    fn aggregate_body_size_and_single_body_size_remain_bounded() {
        let mut capture = NetworkCapture::default();
        for number in 0..24 {
            let id = format!("id-{number}");
            capture.observe(&CdpEvent {
                method: "Network.responseReceived".into(),
                session_id: Some("session-a".into()),
                params: json!({"requestId":id.clone(),"type":"XHR","response":{
                    "url":"http://example.test/api","status":200,"mimeType":"text/plain"
                }}),
            });
            capture.store_body(&id, "a".repeat(MAX_NETWORK_BODY_BYTES));
        }
        let used: usize = capture
            .records
            .iter()
            .filter_map(|record| record.body.as_ref())
            .map(String::len)
            .sum();
        assert!(used <= MAX_NETWORK_TOTAL_BODY_BYTES);
        assert!(capture.records.iter().any(|record| record.body.is_none()));
        let id = capture.records.front().unwrap().request_id.clone().unwrap();
        capture.store_body(&id, "b".repeat(MAX_NETWORK_BODY_BYTES + 1));
        assert_eq!(
            capture
                .records
                .front()
                .unwrap()
                .body
                .as_ref()
                .unwrap()
                .len(),
            MAX_NETWORK_BODY_BYTES
        );
    }

    #[test]
    fn the_record_cap_follows_max_recorded_requests() {
        // A smaller cap keeps only the newest responses, like upstream's
        // `max_requests`; a zero cap never empties the ring into a loop.
        let mut capture = NetworkCapture {
            max_records: 2,
            ..NetworkCapture::default()
        };
        for number in 0..5 {
            capture.observe(&CdpEvent {
                method: "Network.responseReceived".into(),
                session_id: Some("session-a".into()),
                params: json!({"requestId":format!("id-{number}"),"type":"XHR",
                    "response":{"url":format!("https://example.test/{number}"),"status":200,"headers":{}}}),
            });
        }
        assert_eq!(capture.records.len(), 2);
        assert_eq!(
            capture.records.front().unwrap().request_id.as_deref(),
            Some("id-3")
        );
    }

    #[test]
    fn credential_values_in_json_and_urls_are_redacted() {
        let parsed = sanitized_api_body(
            r#"{"name":"safe","access_token":"abc","nested":{"password":"pass"},"note":"Bearer a-secret"}"#,
            Some("application/json"),
        ).unwrap();
        assert!(parsed.contains("safe"));
        assert!(!parsed.contains("abc"));
        assert!(!parsed.contains("\"pass\""));
        assert!(!parsed.contains("Bearer a-secret"));
        assert_eq!(
            redact_network_url("https://user:pw@example.test/api?q=secret#secret"),
            "https://example.test/api"
        );
        assert!(sanitized_api_body("Bearer secret", Some("text/plain")).is_none());
    }

    #[test]
    fn request_headers_keep_only_non_credential_names() {
        let headers = sanitized_request_headers(Some(&json!({
            "Accept": "application/json",
            "Authorization": "Bearer raw-secret",
            "Cookie": "sid=private-cookie",
            "X-Api-Key": "private-key",
            "Referer": "https://example.test/from?token=raw-secret#fragment",
            "Sec-Fetch-Mode": "cors",
            "User-Agent": "upstream-agent",
            "X-Custom": "value",
        })));
        assert_eq!(
            headers.get("Accept").map(String::as_str),
            Some("application/json")
        );
        assert_eq!(
            headers.get("Sec-Fetch-Mode").map(String::as_str),
            Some("cors")
        );
        assert_eq!(
            headers.get("User-Agent").map(String::as_str),
            Some("upstream-agent")
        );
        // A Referer can carry the same query string the URL redaction strips.
        assert_eq!(
            headers.get("Referer").map(String::as_str),
            Some("https://example.test/from")
        );
        for absent in ["Authorization", "Cookie", "X-Api-Key", "X-Custom"] {
            assert!(
                !headers.contains_key(absent),
                "{absent} must not be recorded"
            );
        }
        let serialized = serde_json::to_string(&headers).unwrap();
        assert!(!serialized.contains("raw-secret"));
        assert!(!serialized.contains("private-cookie"));
        assert!(!serialized.contains("private-key"));
        // A credential-looking value is replaced even under a safe name.
        let redacted = sanitized_request_headers(Some(&json!({"Accept":"Bearer hidden"})));
        assert_eq!(
            redacted.get("Accept").map(String::as_str),
            Some("[REDACTED]")
        );
    }

    #[test]
    fn request_bodies_are_redacted_and_limited_to_text() {
        let json_body = sanitized_request_body(
            r#"{"user":"safe","access_token":"raw-secret","note":"Bearer hidden"}"#,
            Some("application/json; charset=utf-8"),
        )
        .unwrap();
        assert!(json_body.contains("safe"));
        assert!(json_body.contains("[REDACTED]"));
        assert!(!json_body.contains("raw-secret"));
        assert!(!json_body.contains("Bearer hidden"));

        let form = sanitized_request_body(
            "user=safe&password=private&api_key=private-key&confirm=safe",
            Some("application/x-www-form-urlencoded"),
        )
        .unwrap();
        assert!(form.contains("user=safe"));
        assert!(form.contains("password=[REDACTED]"));
        assert!(form.contains("api_key=[REDACTED]"));
        assert!(form.contains("confirm=safe"));
        assert!(!form.contains("private"));

        assert_eq!(
            sanitized_request_body("hello", Some("text/plain")),
            Some("hello".into())
        );
        assert_eq!(
            sanitized_request_body("Bearer secret", Some("text/plain")),
            None
        );
        assert_eq!(
            sanitized_request_body(r#"{"a":1}"#, Some("image/png")),
            None
        );
        assert_eq!(sanitized_request_body(r#"{"a":1}"#, None), None);
        assert_eq!(
            sanitized_request_body(&"a".repeat(MAX_NETWORK_BODY_BYTES + 1), Some("text/plain")),
            None
        );
    }

    #[test]
    fn url_pattern_filtering_uses_the_raw_url_without_exposing_it() {
        let record = record_network(&CdpEvent {
            method: "Network.responseReceived".into(),
            session_id: Some("page-a".into()),
            params: json!({"requestId":"api-1","type":"XHR","response":{
                "url":"http://user:password@example.test/api/list?token=raw-secret#fragment",
                "status":200,"mimeType":"application/json"}}),
        });
        assert_eq!(record.url, "http://example.test/api/list");
        assert_eq!(
            record.filter_url(),
            "http://user:password@example.test/api/list?token=raw-secret#fragment"
        );
        assert!(!serde_json::to_string(&record)
            .unwrap()
            .contains("raw-secret"));
        assert!(!format!("{record:?}").contains("raw-secret"));
        // Anything that is not an absolute http(s) URL filters on the redacted
        // value, so a data: URL can never grow the record.
        let data = record_network(&CdpEvent {
            method: "Network.responseReceived".into(),
            session_id: Some("page-a".into()),
            params: json!({"requestId":"data-1","type":"Image","response":{
                "url":"data:image/png;base64,raw-secret","status":200}}),
        });
        assert_eq!(data.url, "data:[redacted]");
        assert_eq!(data.filter_url(), "data:[redacted]");
    }

    #[test]
    fn request_bodies_stay_inside_the_total_budget() {
        // Upstream `MAX_TOTAL_BODY_BYTES` bounds response bodies; request
        // bodies get their own copy of the same budget, and taking a body out
        // of the request ring must not charge it twice.
        let mut capture = NetworkCapture {
            max_records: 4,
            ..NetworkCapture::default()
        };
        for number in 0..6 {
            let id = format!("post-{number}");
            capture.observe(&CdpEvent {
                method: "Network.requestWillBeSent".into(),
                session_id: Some("page-a".into()),
                params: json!({"requestId":id,"type":"XHR","request":{
                    "method":"POST","url":"http://example.test/api",
                    "headers":{"Content-Type":"text/plain"},"postData":"body"}}),
            });
            capture.observe(&CdpEvent {
                method: "Network.responseReceived".into(),
                session_id: Some("page-a".into()),
                params: json!({"requestId":id,"type":"XHR","response":{
                    "url":"http://example.test/api","status":200,"mimeType":"text/plain"}}),
            });
        }
        // Every request keeps its ring entry; the response ring is capped at 4.
        assert_eq!(capture.requests.len(), 6);
        assert_eq!(capture.request_bytes, 0);
        assert_eq!(capture.recorded_request_body_bytes(), 4 * 4);
        assert!(capture
            .records
            .iter()
            .all(|record| record.request_body.as_deref() == Some("body")));
    }

    #[test]
    fn document_response_survives_subresource_burst() {
        let mut capture = NetworkCapture::default();
        let response = |id: String, kind: &str, url: String| CdpEvent {
            method: "Network.responseReceived".into(),
            session_id: Some("session-a".into()),
            params: json!({"requestId":id,"type":kind,
                "response":{"url":url,"status":200,"headers":{}}}),
        };
        capture.observe(&response(
            "doc".into(),
            "Document",
            "https://example.test/".into(),
        ));
        for number in 0..(capture.max_records * 3) {
            capture.observe(&response(
                format!("img-{number}"),
                "Image",
                format!("https://example.test/{number}.png"),
            ));
        }
        assert!(capture
            .records
            .iter()
            .all(|record| record.resource_type.as_deref() != Some("Document")));
        assert_eq!(capture.documents.len(), 1);
        assert_eq!(capture.documents[0].status, Some(200));
        assert_eq!(capture.documents[0].url, "https://example.test/");
        // A navigation clears both collections, so a stale document response
        // can never supply the next page's status and headers.
        capture.clear();
        assert!(capture.documents.is_empty());
        assert!(capture.records.is_empty());
    }

    #[test]
    fn obscura_ready_file_is_parsed() {
        assert_eq!(
            parse_obscura_ready(
                r#"{"pid":1,"host":"127.0.0.1","port":42619,"websocket_path":"/devtools/browser"}"#
            )
            .as_deref(),
            Some("ws://127.0.0.1:42619/devtools/browser")
        );
        assert_eq!(
            parse_obscura_ready(r#"{"port":42619}"#).as_deref(),
            Some("ws://127.0.0.1:42619/devtools/browser")
        );
        assert!(parse_obscura_ready(r#"{"port":0}"#).is_none());
        assert!(parse_obscura_ready(r#"{"port":42619,"websocket_path":"/json"}"#).is_none());
        assert!(parse_obscura_ready("{\"po").is_none());
    }

    #[tokio::test]
    async fn launch_obscura_rejects_a_missing_executable() {
        let missing = std::env::temp_dir().join("rustscrapling-no-such-obscura-binary");
        let error = match BrowserClient::launch_obscura(ObscuraOptions::new(missing)).await {
            Ok(_) => panic!("a missing executable must be refused before spawning"),
            Err(error) => error,
        };
        assert!(
            matches!(error, BrowserError::InvalidArgument(_)),
            "{error:?}"
        );
    }

    /// A binary that exits before the ready file appears must not leave the
    /// private temporary directory (or a child process) behind.
    #[cfg(unix)]
    #[tokio::test]
    async fn launch_obscura_failure_removes_its_temporary_directory() {
        let before = private_temp_dir_names();
        let error = match BrowserClient::launch_obscura(ObscuraOptions::new("/bin/false")).await {
            Ok(_) => panic!("an executable that never binds a port must fail the launch"),
            Err(error) => error,
        };
        assert!(matches!(error, BrowserError::Io(_)), "{error:?}");
        assert_eq!(private_temp_dir_names(), before);
    }

    #[cfg(unix)]
    fn private_temp_dir_names() -> Vec<String> {
        let prefix = format!("rustscrapling-cdp-{}-abandoned", std::process::id());
        let ours = format!("rustscrapling-cdp-{}-", std::process::id());
        let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.starts_with(&ours) && !name.starts_with(&prefix))
            .collect();
        names.sort();
        names
    }

    #[test]
    fn block_markers_are_specific() {
        assert_eq!(
            detect_block(
                "This article explains Cloudflare and its CDN",
                None,
                &BTreeMap::new()
            ),
            None
        );
        assert_eq!(
            detect_block(
                "<title>Just a moment...</title> Cloudflare",
                Some(403),
                &BTreeMap::new()
            ),
            Some(BlockKind::CloudflareChallenge)
        );
        assert_eq!(
            detect_block(
                "<script src='https://hcaptcha.com/1/api.js'></script>\
                 <p>Verify you are human</p>",
                Some(403),
                &BTreeMap::new()
            ),
            Some(BlockKind::Captcha)
        );
    }

    #[test]
    fn a_cloudflare_protected_article_is_not_a_challenge() {
        // Bot Fight Mode injects this exact script into ordinary pages.
        let article = r#"<html><head><title>NIH research news</title>
            <script src="/cdn-cgi/challenge-platform/scripts/jsd/main.js"></script>
            </head><body><main><h1>National Institutes of Health</h1>
            <p>A substantial article body that must be returned as-is.</p>
            </main></body></html>"#;
        assert_eq!(detect_block(article, Some(200), &BTreeMap::new()), None);
        // An embedded Turnstile form widget is a page control, not an
        // interstitial, even though upstream calls this flavour "embedded".
        let form = r#"<html><body><h1>Contact the Census Bureau</h1>
            <p>Office hours, addresses and telephone numbers for the public.</p>
            <form><script src="https://challenges.cloudflare.com/turnstile/v0/api.js">
            </script></form></body></html>"#;
        assert_eq!(detect_block(form, Some(200), &BTreeMap::new()), None);
        let recaptcha_form = r#"<html><body><article><h1>Sign up</h1>
            <p>Create an account to receive the monthly newsletter.</p></article>
            <form><div class="g-recaptcha"></div></form></body></html>"#;
        assert_eq!(
            detect_block(recaptcha_form, Some(200), &BTreeMap::new()),
            None
        );
    }

    #[test]
    fn page_text_wins_over_challenge_markers() {
        // A real article can quote the interstitial's words or carry a
        // challenge script; it is still the page the caller asked for.
        let prose = "Cloudflare injects scripts into ordinary pages. ".repeat(20);
        let body = format!(
            "<html><head><title>Just a moment...</title></head><body>\
             <script src=\"/cdn-cgi/challenge-platform/scripts/jsd/main.js\"></script>\
             <article><p>{prose}</p></article></body></html>"
        );
        assert_eq!(detect_block(&body, Some(403), &BTreeMap::new()), None);
        assert!(
            visible_text_chars(&format!(
                "<style>{}</style><script>{}</script><p>ab cd</p>",
                "x".repeat(1000),
                "y".repeat(1000)
            )) == 4
        );
    }

    #[test]
    fn a_real_interstitial_is_still_blocked() {
        let managed = r#"<html><head><title>Just a moment...</title></head>
            <body><script>window._cf_chl_opt={cvId:'3'};</script>
            <script src="/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1"></script>
            <div id="cf-chl-widget-abc"></div></body></html>"#;
        assert_eq!(
            detect_block(managed, Some(403), &BTreeMap::new()),
            Some(BlockKind::CloudflareChallenge)
        );
        // Interactive/managed pages can answer 200 but carry the cType field
        // upstream reads to pick the solve path.
        assert_eq!(
            detect_block(
                "<script>{cType: 'managed'}</script>",
                Some(200),
                &BTreeMap::new()
            ),
            Some(BlockKind::CloudflareChallenge)
        );
        let body_only = r#"<html><body><div id="cf-chl-widget"></div>
            <script>window._cf_chl_opt={};</script></body></html>"#;
        assert_eq!(
            detect_block(body_only, Some(200), &BTreeMap::new()),
            Some(BlockKind::CloudflareChallenge)
        );
    }
}

#[cfg(test)]
mod solved_page_wait_tests {
    //! The content wait after a solved challenge (real Chrome, `--ignored`;
    //! set RUSTSCRAPLING_CHROME_FOR_TESTING).
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// `/still` is short and never changes. `/slow` asks for `/data` one
    /// second after the load, and `/data` answers after two and a half
    /// seconds: longer than the stillness window, so only the request in
    /// flight keeps the wait going.
    async fn serve() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buffer = [0u8; 4096];
                    let read = socket.read(&mut buffer).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                    let path = request.split_whitespace().nth(1).unwrap_or("/").to_owned();
                    let (kind, body) = match path.as_str() {
                        "/still" => (
                            "text/html",
                            "<html><body><main>You passed the check.</main></body></html>"
                                .to_owned(),
                        ),
                        "/slow" => (
                            "text/html",
                            "<html><body><main id=root>Loading</main><script>\
                             setTimeout(()=>fetch('/data').then(r=>r.text()).then(t=>{\
                             document.getElementById('root').textContent=t;}),1000);\
                             </script></body></html>"
                                .to_owned(),
                        ),
                        "/data" => {
                            tokio::time::sleep(Duration::from_millis(2500)).await;
                            ("text/plain", "Rendered after the load: ".repeat(10))
                        }
                        _ => ("text/plain", String::new()),
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        base
    }

    async fn chrome_page(url: &str) -> (BrowserClient, BrowserPage) {
        let chrome = PathBuf::from(
            std::env::var_os("RUSTSCRAPLING_CHROME_FOR_TESTING")
                .expect("set RUSTSCRAPLING_CHROME_FOR_TESTING to an existing Chrome binary"),
        );
        let mut options = LaunchOptions::new(chrome);
        options.extra_args.push("--no-proxy-server".into());
        let client = BrowserClient::launch(options).await.unwrap();
        let page = client.open_page(true).await.unwrap();
        page.navigate(url, Duration::from_secs(10)).await.unwrap();
        (client, page)
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires an explicitly configured Chrome for Testing binary"]
    async fn a_still_page_after_a_solve_ends_the_content_wait_early() {
        let base = serve().await;
        let (client, page) = chrome_page(&format!("{base}/still")).await;
        let started = tokio::time::Instant::now();
        wait_after_load(
            &page,
            &PageWait::default(),
            true,
            tokio::time::Instant::now() + Duration::from_secs(30),
        )
        .await
        .unwrap();
        let after_solve = started.elapsed();
        let started = tokio::time::Instant::now();
        wait_after_load(
            &page,
            &PageWait::default(),
            false,
            tokio::time::Instant::now() + Duration::from_secs(30),
        )
        .await
        .unwrap();
        let without_solve = started.elapsed();
        client.shutdown().await.unwrap();
        assert!(
            after_solve < Duration::from_secs(4),
            "a still page waited {after_solve:?} after a solve"
        );
        assert!(
            without_solve >= Duration::from_millis(CONTENT_WAIT_MS),
            "without a solve the full wait applies, took {without_solve:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires an explicitly configured Chrome for Testing binary"]
    async fn a_request_in_flight_after_a_solve_is_still_waited_for() {
        let base = serve().await;
        let (client, page) = chrome_page(&format!("{base}/slow")).await;
        wait_after_load(
            &page,
            &PageWait::default(),
            true,
            tokio::time::Instant::now() + Duration::from_secs(30),
        )
        .await
        .unwrap();
        let body = page.source().await.unwrap();
        client.shutdown().await.unwrap();
        assert!(body.contains("Rendered after the load"), "{body}");
    }
}

#[cfg(test)]
mod sandbox_launch_tests {
    use super::{
        chrome_launch_args, classify_launch_stderr, upstream_launch_args, BrowserError,
        LaunchOptions,
    };
    use std::path::Path;

    #[test]
    fn default_launch_args_never_include_no_sandbox() {
        let mut options = LaunchOptions::new("/usr/bin/chromium");
        options.extra_args = upstream_launch_args(true);
        assert!(!options.no_sandbox);
        let args = chrome_launch_args(&options, Path::new("/tmp/profile"));
        assert!(!args.iter().any(|a| a == "--no-sandbox"));
    }

    #[test]
    fn explicit_no_sandbox_opt_in_adds_flag_once() {
        let mut options = LaunchOptions::new("/usr/bin/chromium");
        options.extra_args = upstream_launch_args(true);
        options.no_sandbox = true;
        let args = chrome_launch_args(&options, Path::new("/tmp/profile"));
        assert_eq!(
            args.iter().filter(|a| a.as_str() == "--no-sandbox").count(),
            1
        );
    }

    #[test]
    fn classify_launch_stderr_maps_sandbox_failures() {
        let root_err = classify_launch_stderr(
            BrowserError::Io("Chrome exited before opening a CDP port".into()),
            "ERROR:zygote_host_impl_linux.cc(100)] Running as root without --no-sandbox is not supported.",
        );
        assert!(matches!(root_err, BrowserError::SandboxUnavailable(_)));
        assert!(root_err
            .to_string()
            .contains("Running as root without --no-sandbox"));

        let no_ns_err = classify_launch_stderr(
            BrowserError::Timeout("Chrome DevToolsActivePort after 30.0 s".into()),
            "FATAL:zygote_host_impl_linux.cc(127)] No usable sandbox!",
        );
        assert!(matches!(no_ns_err, BrowserError::SandboxUnavailable(_)));

        let other_err = classify_launch_stderr(
            BrowserError::Io("Chrome exited before opening a CDP port".into()),
            "libnss3.so: cannot open shared object file",
        );
        assert!(matches!(other_err, BrowserError::Io(_)));
    }
}
