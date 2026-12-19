//! Browser fetching using Chromium DevTools Protocol (CDP).
//!
//! D-007: the stealth path sends commands directly through the WebSocket
//! transport with chromiumoxide_cdp 0.9 types. It never initializes
//! chromiumoxide's Page/FrameManager, which unconditionally enables Runtime.
//! Runtime is never enabled, not even by the explicit `evaluate` operation:
//! `Runtime.evaluate` returns its result without the domain being enabled.

mod actions;
mod ad_domains;
pub mod ax_snapshot;
pub mod backend;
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
pub use ad_domains::{ad_domains, is_ad_domain, resolve_blocked_domains, AD_DOMAINS};
pub use ax_snapshot::{
    build_ax_snapshot, diff_ax_snapshots, parse_cdp_ax_tree, parse_cdp_ax_tree_str, AxDiffEntry,
    AxDiffKind, AxNodeEntry, AxProperty, AxRefMap, AxSnapshot, AxSnapshotDiff, AxSnapshotOptions,
    AxValue, RawAxNode, DEFAULT_MAX_LABEL_CHARS,
};
pub use backend::{
    default_browser_backend, emit_obscura_deprecation_notice_once,
    format_obscura_deprecation_notice, is_obscura_fallback_enabled, obscura_fallback_allowed,
    obscura_fallback_allowed_for, BackendCapabilities, BrowserBackend,
    CHROME_PENDING_NAV_PROBE_GRACE, CHROME_THIN_PAGE_QUIET, CHROME_UNRESPONSIVE_PROBE_LIMIT,
    OBSCURA_ALLOW_FALLBACK_ENV, OBSCURA_DEPRECATION_EVENT,
};
pub use cloudflare::{detect_cloudflare, solve_cloudflare, CloudflareChallenge};
pub use init_script::{InitScript, InitScriptError, INIT_SCRIPT_CDP_METHOD};
pub use net_guard::{
    is_ad_domain_or_subdomain, AddressPolicy, DestinationResolver, GuardResolving, NetGuard,
    RelayLimits, RunningNetGuard, SystemResolver, MAX_CONCURRENT_CONNECTIONS, RELAY_IDLE_TIMEOUT,
    RELAY_MAX_LIFETIME,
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
    extract_webmcp_forms, PerformedAction, PerformedActionKind, PreExtractOptions, WebMcpFormTool,
    WebMcpParam, DEFAULT_MAX_EXPAND_CLICKS, DEFAULT_MAX_SCROLL_STEPS,
    DEFAULT_MAX_UNFOLD_ACCORDIONS, DEFAULT_MAX_UNFOLD_DETAILS, DEFAULT_MAX_UNFOLD_EXPAND_CLICKS,
    DEFAULT_MAX_UNFOLD_TABS,
};
pub use proxy::{construct_proxy_dict, ProxyAuth, ProxyConfig, ProxyError, ProxySecret};
pub use sandbox::{
    check_sandbox_availability, chrome_no_sandbox_from_env, evaluate_sandbox_status,
    is_sandbox_launch_failure, parse_env_opt_in, SandboxCheck, CHROME_NO_SANDBOX_ENV,
    CHROME_SANDBOX_DISABLED_WARNING, CHROME_SANDBOX_HINT,
};
pub use settings::{
    auth_chrome_launch_args, fingerprint_for, host_matches_domain, is_tracker_url,
    is_waf_challenge_url, merge_feature_switches, navigator_languages_for_accept_language,
    upstream_launch_args, Fingerprint, PageSettings, SmartResourceFilter, DISABLED_RESOURCE_TYPES,
    DNS_OVER_HTTPS_FLAG, FINGERPRINTS, PLAYWRIGHT_HEADLESS_SWITCHES, PLAYWRIGHT_SWITCHES,
    TRACKER_BLOCKLIST_HOSTS, TRACKER_BLOCKLIST_HOST_PATHS, UPSTREAM_LAUNCH_ARGS, UPSTREAM_VIEWPORT,
    WAF_ALLOWLIST_HOSTS, WAF_ALLOWLIST_HOST_PATHS, WAF_ALLOWLIST_PATH_PREFIXES,
};
pub use state::{
    canonical_origin, parse_state, read_state_file, validate_state, write_state_file,
    BrowserOriginState, BrowserState, LocalStorageItem, MAX_LOCAL_STORAGE_ITEMS,
    MAX_LOCAL_STORAGE_NAME_BYTES, MAX_ORIGIN_BYTES, MAX_STATE_BYTES, MAX_STATE_COOKIES,
    MAX_STATE_ORIGINS,
};
pub use transport::{BrowserError, CdpEvent};
pub use waf::{
    detect_waf_body, has_aws_waf_challenge_markers, solve_waf_challenge, WafChallengeVendor,
    WafSolveStrategy,
};

pub(crate) use network::{
    classify_request, forget_detached_document, is_empty_response, redact_network_url,
    sanitized_api_body, sanitized_request_body, InFlightResource, NetworkCapture,
    MAX_NETWORK_BODY_BYTES,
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
    /// Optional persistent Chromium profile directory (`--user-data-dir`).
    /// When set, [`BrowserClient::launch`] uses this directory directly instead
    /// of creating a `/tmp` throwaway profile, and sets `owned_profile: None`
    /// so [`BrowserClient`] never deletes it on shutdown or drop (Issue #122 §3.1, D-063).
    pub user_data_dir: Option<PathBuf>,
    /// Explicitly permit `--password-store=basic` when [`Self::user_data_dir`]
    /// is set. Defaults to `false` so persistent auth profiles use the OS
    /// keyring unless the caller opts in (Issue #122 §3.1, D-063).
    pub allow_plain_store: bool,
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
            user_data_dir: None,
            allow_plain_store: false,
        }
    }
}

/// Set to `1` to see the window of a headed browser on the desktop.
pub const SHOW_BROWSER_ENV: &str = "RUSTSCRAPLING_SHOW_BROWSER";

/// Whether a launch keeps its window off the desktop. The headed tier exists
/// for sites that turn headless Chrome away, not for someone to watch: agents
/// start it on their own, and a window that takes the focus interrupts the
/// person at the machine. Chrome without `--headless` on the headless Ozone
/// platform is the same headed browser drawing to no display, so it also runs
/// where there is none. Linux only: other systems have no such platform.
fn offscreen(headless: bool, show: Option<&std::ffi::OsStr>) -> bool {
    cfg!(target_os = "linux") && !headless && show.is_none_or(|value| value != "1")
}

/// Chromium background-subsystem diet switches applied by default to cut
/// cold-launch latency and Peak RSS while preserving 100% stealth parity
/// (never adding bot-flagged switches such as `--disable-web-security` or
/// `--enable-automation`, and never weakening sandbox or `headless=new`).
pub const CHROME_DIET_BASE_FLAGS: &[&str] = &[
    "--no-first-run",
    "--no-default-browser-check",
    "--disable-background-networking",
    "--disable-component-update",
    "--disable-default-apps",
    "--disable-domain-reliability",
    "--disable-sync",
    "--metrics-recording-only",
    "--mute-audio",
    "--disable-extensions",
    "--disable-hang-monitor",
    "--disable-client-side-phishing-detection",
    "--disable-popup-blocking",
    "--disable-prompt-on-repost",
];

/// Default renderer process cap to bound multi-process Peak RSS without
/// breaking OOPIF/Turnstile iframes (callers may override via `extra_args`).
pub const CHROME_DEFAULT_RENDERER_PROCESS_LIMIT: &str = "--renderer-process-limit=2";

#[inline]
fn is_chrome_diet_base_flag(arg: &str) -> bool {
    matches!(
        arg,
        "--no-first-run"
            | "--no-default-browser-check"
            | "--disable-background-networking"
            | "--disable-component-update"
            | "--disable-default-apps"
            | "--disable-domain-reliability"
            | "--disable-sync"
            | "--metrics-recording-only"
            | "--mute-audio"
            | "--disable-extensions"
            | "--disable-hang-monitor"
            | "--disable-client-side-phishing-detection"
            | "--disable-popup-blocking"
            | "--disable-prompt-on-repost"
            | "about:blank"
    )
}

/// Build the Chromium command-line arguments for a [`LaunchOptions`] launch
/// (excluding destination-guard switches appended right after). `--no-sandbox`
/// is never added unless `options.no_sandbox` is explicitly `true` (D-011).
///
/// When `options.user_data_dir` is `Some(dir)`, `dir` is used directly as
/// `--user-data-dir`, throwaway keychain bypass flags (`--use-mock-keychain`,
/// `--disable-cookie-encryption`) are stripped, and `--password-store=basic` is
/// filtered out unless `options.allow_plain_store` is explicitly `true` (D-063).
pub fn chrome_launch_args(options: &LaunchOptions, profile: &Path) -> Vec<String> {
    let effective_profile = options.user_data_dir.as_deref().unwrap_or(profile);
    let persistent = options.user_data_dir.is_some();
    let merged_extra = merge_feature_switches(&options.extra_args);
    let mut args = Vec::with_capacity(CHROME_DIET_BASE_FLAGS.len() + 10 + merged_extra.len());
    args.push(format!("--user-data-dir={}", effective_profile.display()));
    args.push("--remote-debugging-port=0".to_owned());
    for &flag in CHROME_DIET_BASE_FLAGS {
        args.push(flag.to_owned());
    }
    args.push(window_size_switch().to_owned());
    args.push("about:blank".to_owned());
    if options.headless {
        args.push("--headless=new".to_owned());
    }
    if let Some(proxy) = &options.proxy {
        args.push(format!("--proxy-server={proxy}"));
    }
    let mut has_blink_automation = false;
    let mut has_no_sandbox = false;
    let mut has_renderer_limit = false;
    let mut has_password_store = false;
    let mut has_mock_keychain = false;
    for arg in merged_extra {
        if arg == "--enable-automation" {
            continue;
        }
        if is_chrome_diet_base_flag(&arg) || (options.headless && arg == "--headless=new") {
            continue;
        }
        if persistent {
            if settings::is_throwaway_keychain_flag(&arg) {
                continue;
            }
            if !options.allow_plain_store && settings::is_plain_password_store_flag(&arg) {
                continue;
            }
        }
        if arg == "--no-sandbox" {
            has_no_sandbox = true;
        } else if arg.starts_with("--renderer-process-limit=") {
            has_renderer_limit = true;
        } else if arg.starts_with("--password-store=") {
            has_password_store = true;
        } else if arg == "--use-mock-keychain" {
            has_mock_keychain = true;
        }
        if let Some(rest) = arg.strip_prefix("--disable-blink-features=") {
            has_blink_automation = true;
            if rest.split(',').any(|f| f.trim() == "AutomationControlled") {
                args.push(arg);
            } else {
                let mut merged = String::with_capacity(arg.len() + ",AutomationControlled".len());
                merged.push_str(&arg);
                if !rest.is_empty() {
                    merged.push(',');
                }
                merged.push_str("AutomationControlled");
                args.push(merged);
            }
            continue;
        }
        args.push(arg);
    }
    if !has_renderer_limit {
        args.push(CHROME_DEFAULT_RENDERER_PROCESS_LIMIT.to_owned());
    }
    if !persistent {
        if !has_password_store {
            args.push("--password-store=basic".to_owned());
        }
        if !has_mock_keychain {
            args.push("--use-mock-keychain".to_owned());
        }
    }
    if !has_blink_automation {
        args.push("--disable-blink-features=AutomationControlled".to_owned());
    }
    if options.no_sandbox && !has_no_sandbox {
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

/// Options for launching a user-installed Lightpanda (`lightpanda serve`) as a
/// separate process. It is AGPL-3.0: RustScrapling only talks CDP to it and
/// never bundles, links or downloads it.
#[derive(Debug, Clone)]
pub struct LightpandaOptions {
    pub lightpanda_path: PathBuf,
    /// Passed to `lightpanda serve --http-proxy`.
    pub proxy: Option<String>,
    /// D-027 destination guard, passed as the HTTP proxy (a caller-supplied
    /// `proxy` is refused).
    pub net_guard: Option<NetGuard>,
    pub init_script: Option<InitScript>,
}

impl LightpandaOptions {
    pub fn new(lightpanda_path: impl Into<PathBuf>) -> Self {
        Self {
            lightpanda_path: lightpanda_path.into(),
            proxy: None,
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

/// Budget of the DOM read behind `last_observed_document`.
const LAST_SOURCE_TIMEOUT: Duration = Duration::from_millis(250);

/// Bounds the navigation of [`BrowserPage::park`]. Only the next fetch on the
/// same tab waits for it.
const PARK_TIMEOUT: Duration = Duration::from_millis(500);

/// The default tab, held for one fetch. However the fetch ends (a cancelled
/// future included), dropping the lease parks the tab on a background task
/// that keeps the tab's lock: the caller gets its result at once, and the next
/// fetch starts after the tab has settled on `about:blank` (D-066).
struct DefaultPageLease {
    page: Option<tokio::sync::OwnedMutexGuard<Option<BrowserPage>>>,
    failed: bool,
}

impl Drop for DefaultPageLease {
    fn drop(&mut self) {
        let Some(page) = self.page.take().filter(|page| page.is_some()) else {
            return;
        };
        let failed = self.failed;
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Some(tab) = page.as_ref() {
                    tab.park(failed).await;
                }
            });
        }
    }
}

/// An independent browser connection with a single reusable default tab.
/// Use `open_page` to create additional tabs in the same browser context.
pub struct BrowserClient {
    connection: Arc<Connection>,
    endpoint: String,
    backend: BrowserBackend,
    default_page: Arc<Mutex<Option<BrowserPage>>>,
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

mod content_wait;
use content_wait::{
    page_activity_snapshot, should_stop_embedded_turnstile_wait, MAX_ACTIVE_CONTENT_WAIT_MS,
};

fn remaining_until(deadline: tokio::time::Instant) -> Duration {
    deadline.saturating_duration_since(tokio::time::Instant::now())
}

/// Pure decision function for whether to keep waiting past the base 8 s window (#98).
/// Always keeps the full base `CONTENT_WAIT_MS` window for Obscura (D-048), then extends
/// up to `MAX_ACTIVE_CONTENT_WAIT_MS` only while in-flight requests or recent DOM/text
/// activity remain (without monkey-patching `setTimeout`).
#[cfg(test)]
pub(crate) fn should_extend_wait(elapsed: Duration, in_flight: bool, quiet: Duration) -> bool {
    BrowserBackend::Obscura
        .capabilities()
        .should_extend_content_wait(Some(0), elapsed, in_flight, quiet)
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
        let initial = page_activity_snapshot(page).await;
        if initial.text.is_none_or(|len| len < THIN_PAGE_TEXT) {
            let initial_challenge = if after_solve {
                None
            } else {
                cloudflare::detect_cloudflare(&page.source_with_shadow(false).await?)
            };
            let is_interstitial = matches!(
                initial_challenge,
                Some(challenge) if challenge != cloudflare::CloudflareChallenge::Embedded
            );
            let embedded_turnstile =
                initial_challenge == Some(cloudflare::CloudflareChallenge::Embedded);
            if !is_interstitial {
                // Wait for the content itself rather than for the network: Obscura
                // reports idle before an app's data request lands, and a page's
                // navigation text alone made the whole body look rendered (note.com).
                let started = tokio::time::Instant::now();
                let max_deadline =
                    (started + Duration::from_millis(MAX_ACTIVE_CONTENT_WAIT_MS)).min(deadline);
                let mut stillness = Stillness::new(page, initial.text).await;
                let mut last_nodes = initial.nodes;
                let mut logged_extension: Option<&'static str> = None;
                let poll = if after_solve {
                    SOLVED_CONTENT_POLL
                } else if page.capabilities().thin_page_quiet_exit.is_some() {
                    content_wait::CHROME_CONTENT_POLL
                } else {
                    CONTENT_POLL
                };
                while tokio::time::Instant::now() < max_deadline {
                    sleep(poll.min(remaining_until(max_deadline))).await;
                    if page.is_main_navigating() {
                        stillness.mark_active();
                        if started.elapsed() >= Duration::from_millis(CONTENT_WAIT_MS)
                            && logged_extension != Some("navigation")
                        {
                            logged_extension = Some("navigation");
                            transport::trace(format_args!(
                                "content_wait extended past {}ms reason=navigation",
                                CONTENT_WAIT_MS
                            ));
                        }
                        continue;
                    }
                    let snap = page_activity_snapshot(page).await;
                    if snap.text.is_some_and(|len| len >= THIN_PAGE_TEXT) {
                        break;
                    }
                    if snap.nodes != last_nodes {
                        last_nodes = snap.nodes;
                        stillness.mark_active();
                    }
                    let quiet = stillness.still_for(snap.text);
                    let in_flight = stillness.is_in_flight();
                    if after_solve && quiet >= SOLVED_PAGE_QUIET {
                        break;
                    }
                    if should_stop_embedded_turnstile_wait(
                        embedded_turnstile,
                        snap.text,
                        in_flight,
                        quiet,
                    ) {
                        transport::trace(format_args!(
                            "content_wait stopped early reason=embedded_turnstile_quiet elapsed={}ms quiet={}ms",
                            started.elapsed().as_millis(),
                            quiet.as_millis()
                        ));
                        break;
                    }
                    let elapsed = started.elapsed();
                    let caps = page.capabilities();
                    if !caps.should_extend_content_wait(snap.text, elapsed, in_flight, quiet) {
                        break;
                    }
                    if let Some(reason) =
                        caps.content_wait_extension_reason(elapsed, in_flight, quiet)
                    {
                        if logged_extension != Some(reason) {
                            logged_extension = Some(reason);
                            transport::trace(format_args!(
                                "content_wait extended past {}ms elapsed={}ms reason={reason}",
                                CONTENT_WAIT_MS,
                                elapsed.as_millis()
                            ));
                        }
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
/// flight, no navigation, and no change in the main text.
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

    fn is_in_flight(&self) -> bool {
        !self.in_flight.is_empty()
    }

    fn mark_active(&mut self) {
        self.quiet = Duration::ZERO;
        self.last_tick = tokio::time::Instant::now();
    }

    /// How long the page has been still, given the main text just measured.
    /// `None` means main text could not be read (e.g. execution context torn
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
                    match (event.method.as_str(), id) {
                        ("Network.requestWillBeSent", Some(id)) => {
                            if let Some(resource) = classify_request(&event.params) {
                                self.in_flight.insert(id.to_owned(), resource);
                            }
                        }
                        ("Network.responseReceived", Some(id)) => {
                            let empty = is_empty_response(&event.params);
                            if let Some(slot) = self.in_flight.get_mut(id) {
                                match slot {
                                    InFlightResource::Data { empty: flag, .. }
                                    | InFlightResource::Script { empty: flag, .. } => *flag = empty,
                                    InFlightResource::Stylesheet => {}
                                }
                            } else if matches!(
                                classify_request(&event.params),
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
                                    InFlightResource::Data { empty, .. } => {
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
                        ("Page.frameDetached", _) => {
                            forget_detached_document(&mut self.in_flight, &event.params);
                        }
                        ("Page.frameStartedNavigating" | "Page.frameNavigated", _) => {
                            moved = true;
                        }
                        _ => {}
                    }
                }
                Ok(_) => {}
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
        let (mut profile_guard, profile) = match options.user_data_dir.clone() {
            Some(dir) => {
                // Clear any stale `DevToolsActivePort` left behind by a killed
                // run on this persistent profile so we never dial an old port.
                let _ = tokio::fs::remove_file(dir.join("DevToolsActivePort")).await;
                (ProfileCleanupGuard(None), dir)
            }
            None => {
                let dir = private_temp_dir().await?;
                (ProfileCleanupGuard(Some(dir.clone())), dir)
            }
        };
        let mut cmd = Command::new(&options.chrome_path);
        cmd.kill_on_drop(true);
        // Extra switches go here and the guard's switches after them: Chrome
        // keeps the last occurrence of a switch, so the guard wins a duplicate.
        // `guard_overriding_switch` already refused the switches that would
        // replace the proxy outright (D-027 review).
        let launch_args = chrome_launch_args(&options, &profile);
        let uses_basic_store = launch_args
            .iter()
            .any(|arg| settings::is_plain_password_store_flag(arg));
        for arg in launch_args {
            cmd.arg(arg);
        }
        if offscreen(
            options.headless,
            std::env::var_os(SHOW_BROWSER_ENV).as_deref(),
        ) {
            cmd.arg("--ozone-platform=headless");
            for name in ["DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY"] {
                cmd.env_remove(name);
            }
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
        // counts it and stopping the service does not stop it. Throwaway
        // launches and explicit `--password-store=basic` runs need no session
        // bus, so disable it there; persistent OS-keyring profiles keep it so
        // libsecret / KWallet remain accessible (Issue #122 §3.1, D-063).
        if options.user_data_dir.is_none() || uses_basic_store {
            cmd.env("DBUS_SESSION_BUS_ADDRESS", "disabled:");
        }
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
            backend: BrowserBackend::Chrome,
            default_page: Arc::new(Mutex::new(None)),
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
        backend::emit_obscura_deprecation_notice_once("launch_obscura");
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
            backend: BrowserBackend::Obscura,
            default_page: Arc::new(Mutex::new(None)),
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

    /// Launch `lightpanda serve` on a kernel-assigned loopback port. It keeps
    /// its state in memory, so there is no profile directory to remove.
    pub async fn launch_lightpanda(options: LightpandaOptions) -> Result<Self, BrowserError> {
        if !options.lightpanda_path.is_file() {
            return Err(BrowserError::InvalidArgument(format!(
                "Lightpanda executable not found: {}",
                options.lightpanda_path.display()
            )));
        }
        validate_proxy(options.proxy.as_deref())?;
        let net_guard = start_net_guard(&options.net_guard, options.proxy.as_deref()).await?;
        let mut cmd = Command::new(&options.lightpanda_path);
        // One process serves one client, so the process-wide time zone
        // override cannot leak into another session.
        cmd.args([
            "serve",
            "--host",
            "127.0.0.1",
            "--port",
            "0",
            "--cdp-allow-timezone-override",
            "--disable-metrics",
            "--log-format",
            "logfmt",
            "--log-level",
            "warn",
        ])
        .env("LIGHTPANDA_DISABLE_TELEMETRY", "true")
        .kill_on_drop(true);
        // A proxy or proxy exception inherited from the environment would let
        // requests leave without the guard.
        for name in ["NO_PROXY", "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
            cmd.env_remove(name).env_remove(name.to_ascii_lowercase());
        }
        if let Some(guard) = &net_guard {
            cmd.arg("--http-proxy").arg(guard.endpoint());
        } else if let Some(proxy) = &options.proxy {
            cmd.arg("--http-proxy").arg(proxy);
        }
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        die_with_parent(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|error| BrowserError::Io(error.to_string()))?;
        // `kill_on_drop` stops the child on every early return below.
        let endpoint = read_lightpanda_endpoint(&mut child).await?;
        let connection = Connection::connect(&endpoint).await?;
        let tracker = OriginTracker::spawn(&connection);
        Ok(Self {
            connection,
            endpoint,
            backend: BrowserBackend::Lightpanda,
            default_page: Arc::new(Mutex::new(None)),
            owned_child: Some(child),
            owned_profile: None,
            net_guard,
            init_script: options.init_script,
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
        Self::connect_with_backend(ws_endpoint, BrowserBackend::External).await
    }

    /// Attach to a browser-level DevTools WebSocket endpoint with an explicit
    /// [`BrowserBackend`] descriptor (e.g. [`BrowserBackend::Chrome`] for a
    /// known remote Chrome instance to unlock Chrome fast paths).
    pub async fn connect_with_backend(
        ws_endpoint: &str,
        backend: BrowserBackend,
    ) -> Result<Self, BrowserError> {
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
            backend,
            default_page: Arc::new(Mutex::new(None)),
            owned_child: None,
            owned_profile: None,
            net_guard: None,
            init_script: None,
            proxy_auth: None,
            recorded: tracker.origins,
            origin_tracker: tracker.task,
        })
    }

    /// Which browser backend this client is driving.
    #[inline]
    pub fn backend(&self) -> BrowserBackend {
        self.backend
    }

    /// Static capability descriptor for this client's backend.
    #[inline]
    pub fn capabilities(&self) -> BackendCapabilities {
        self.backend.capabilities()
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
            backend: self.backend,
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
                .raw_json_params(INIT_SCRIPT_CDP_METHOD, script.cdp_params_json())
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
    /// attempts a short best-effort DOM read, or uses the one made before a
    /// failed fetch's tab was parked (D-066).
    pub async fn last_observed_document(&self, url: &str) -> Option<ObservedDocument> {
        let page = self.default_page.lock().await;
        let tab = page.as_ref()?;
        let mut observed = tab.last_observed_document(url).await;
        if !self.is_disconnected() && observed.as_ref().is_none_or(|doc| doc.body.is_none()) {
            let parked = tab.network.lock().await.parked.clone();
            let html = match parked {
                Some(parked) => parked.source,
                None => tab.source_within(LAST_SOURCE_TIMEOUT).await,
            };
            if let Some(html) = html {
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
        page: &'a mut Option<BrowserPage>,
        capture_network: bool,
        settings: Option<&PageSettings>,
    ) -> Result<&'a BrowserPage, BrowserError> {
        if page.is_none() {
            let created = self.open_page(capture_network).await?;
            if let Some(settings) = settings {
                created.apply_settings(settings).await?;
            }
            *page = Some(created);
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
        let mut page = Arc::clone(&self.default_page).lock_owned().await;
        // An attached browser is the user's own: its tab keeps the page, which
        // they may be looking at or solving by hand.
        if self.owned_child.is_none() {
            return self
                .fetch_on_default_page(&mut page, url, options, solve_waf)
                .await;
        }
        let mut lease = DefaultPageLease {
            page: Some(page),
            failed: true,
        };
        let page = lease.page.as_mut().expect("taken only on drop");
        let result = self
            .fetch_on_default_page(page, url, options, solve_waf)
            .await;
        lease.failed = result.is_err();
        result
    }

    async fn fetch_on_default_page(
        &self,
        page: &mut Option<BrowserPage>,
        url: &str,
        options: BrowserGetOptions,
        solve_waf: Option<(WafChallengeVendor, WafSolveStrategy, f64)>,
    ) -> Result<BrowserResponse, BrowserError> {
        let tab = self
            .ensure_default_page(page, options.capture_network, options.settings.as_ref())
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
            !options.wait.is_requested(),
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
        let mut result = self
            .connection
            .send("Storage.getCookies", json!({}), None)
            .await?;
        let cookies = match result.as_object_mut().and_then(|o| o.remove("cookies")) {
            Some(Value::Array(cookies)) => {
                cookies.into_iter().map(playwright_cookie_owned).collect()
            }
            _ => Vec::new(),
        };
        Ok(BrowserState {
            cookies,
            origins: Vec::new(),
        })
    }

    /// Retrieve raw structured cookies from the browser profile via CDP
    /// `Storage.getCookies` (Issue #122 §3.4). Cookie values are redacted in
    /// [`CdpCookie`]'s [`std::fmt::Debug`] implementation.
    pub async fn get_cookies(&self) -> Result<Vec<CdpCookie>, BrowserError> {
        let result = self
            .connection
            .send("Storage.getCookies", json!({}), None)
            .await?;
        let cookies = result
            .get("cookies")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(parse_cdp_cookie).collect())
            .unwrap_or_default();
        Ok(cookies)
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
        // The kill and the profile removal are independent: a client that
        // connected to an external endpoint owns no child process but can still
        // own a throwaway profile, and nesting the removal under the child check
        // left those behind.
        if let Some(mut child) = self.owned_child.take() {
            // Lightpanda has no profile either, and nothing to flush.
            if self.owned_profile.is_none() && self.backend != BrowserBackend::Lightpanda {
                // Persistent profiles (Issue #122): request graceful close so
                // Chrome flushes SQLite cookie/storage databases and clears
                // `SingletonLock` before falling back to SIGKILL.
                let _ = tokio::time::timeout(
                    Duration::from_secs(3),
                    self.connection.send("Browser.close", json!({}), None),
                )
                .await;
                if tokio::time::timeout(Duration::from_secs(3), child.wait())
                    .await
                    .is_err()
                {
                    let _ = child.kill().await;
                }
            } else {
                let _ = child.kill().await;
            }
        }
        // After the kill: a tab still being parked then fails at once, while
        // an attached browser's tab is simply released.
        self.default_page.lock().await.take();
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

/// Structured cookie returned by CDP `Storage.getCookies`.
///
/// [`std::fmt::Debug`] always redacts `value` so cookie secrets cannot leak
/// into logs, errors, or assertion diagnostics.
#[derive(Clone, PartialEq)]
pub struct CdpCookie {
    pub domain: String,
    pub name: String,
    pub value: String,
    pub path: String,
    pub secure: bool,
    /// Expiration timestamp in Unix seconds, or `None` for session cookies.
    pub expires: Option<f64>,
}

impl std::fmt::Debug for CdpCookie {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CdpCookie")
            .field("domain", &self.domain)
            .field("name", &self.name)
            .field("value", &"<redacted>")
            .field("path", &self.path)
            .field("secure", &self.secure)
            .field("expires", &self.expires)
            .finish()
    }
}

fn parse_cdp_cookie(raw: &Value) -> Option<CdpCookie> {
    let obj = raw.as_object()?;
    let domain = obj.get("domain").and_then(Value::as_str)?.to_owned();
    let name = obj.get("name").and_then(Value::as_str)?.to_owned();
    let value = obj
        .get("value")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let path = obj
        .get("path")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .unwrap_or("/")
        .to_owned();
    let secure = obj.get("secure").and_then(Value::as_bool).unwrap_or(false);
    let is_session = obj.get("session").and_then(Value::as_bool).unwrap_or(false);
    let expires = if is_session {
        None
    } else {
        obj.get("expires")
            .and_then(Value::as_f64)
            .filter(|e| e.is_finite() && *e > 0.0)
    };
    Some(CdpCookie {
        domain,
        name,
        value,
        path,
        secure,
        expires,
    })
}

/// Playwright's `Cookie` shape. CDP adds `size`, `session`, `priority`,
/// `sameParty`, `sourceScheme` and `sourcePort`; upstream's `storage_state`
/// writes none of them, and `partitionKey` is the top-level site as a string
/// rather than CDP's object.
fn playwright_cookie(cookie: &Value) -> Value {
    let Some(obj) = cookie.as_object() else {
        return Value::Object(serde_json::Map::new());
    };
    let mut normalized = serde_json::Map::with_capacity(9);
    for field in [
        "name", "value", "domain", "path", "expires", "httpOnly", "secure", "sameSite",
    ] {
        if let Some(value) = obj.get(field) {
            normalized.insert(field.to_owned(), value.clone());
        }
    }
    if let Some(top_level_site) = obj
        .get("partitionKey")
        .and_then(|partition| partition.get("topLevelSite"))
        .and_then(Value::as_str)
    {
        normalized.insert(
            "partitionKey".to_owned(),
            Value::String(top_level_site.to_owned()),
        );
    }
    Value::Object(normalized)
}

fn playwright_cookie_owned(cookie: Value) -> Value {
    let Value::Object(mut obj) = cookie else {
        return Value::Object(serde_json::Map::new());
    };
    let mut normalized = serde_json::Map::with_capacity(9);
    for field in [
        "name", "value", "domain", "path", "expires", "httpOnly", "secure", "sameSite",
    ] {
        if let Some(value) = obj.remove(field) {
            normalized.insert(field.to_owned(), value);
        }
    }
    if let Some(Value::Object(mut partition)) = obj.remove("partitionKey") {
        if let Some(top_level_site @ Value::String(_)) = partition.remove("topLevelSite") {
            normalized.insert("partitionKey".to_owned(), top_level_site);
        }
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
    backend: BrowserBackend,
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

    /// Post-commit readiness probe with Runtime left disabled (D-007), for
    /// servers that report the commit but never emit the main frame's `load`
    /// or stall in `loading` while substantial content has already stabilized
    /// (#85). Accepts either a full [`nav_ready::NavProbe`] object or a bare
    /// `document.readyState` string.
    async fn probe_post_commit_readiness(
        &self,
        timeout: Duration,
    ) -> Option<Result<nav_ready::NavProbe, String>> {
        let value = self
            .raw_within(
                "Runtime.evaluate",
                json!({
                    "expression": nav_ready::PROBE_EXPRESSION,
                    "returnByValue": true,
                    "awaitPromise": false
                }),
                timeout,
            )
            .await
            .ok()?;
        if value.get("exceptionDetails").is_some() {
            return None;
        }
        if let Some(probe) = nav_ready::parse_nav_probe(&value) {
            return Some(Ok(probe));
        }
        value
            .pointer("/result/value")
            .and_then(Value::as_str)
            .map(|state| Err(state.to_owned()))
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
        self.navigate_with_options(url, navigation_timeout, referrer, true, true)
            .await
    }

    async fn navigate_with_options(
        &self,
        url: &str,
        navigation_timeout: Duration,
        referrer: Option<&str>,
        settle_after_load: bool,
        allow_early_ready: bool,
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
                .navigate_once(
                    url,
                    navigation_timeout,
                    referrer,
                    settle_after_load,
                    allow_early_ready,
                )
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
        allow_early_ready: bool,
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
                allow_early_ready,
            )
            .await?
        {
            nav_ready::PendingNavOutcome::Acknowledged(value) => value,
            nav_ready::PendingNavOutcome::EarlyReady => return Ok(()),
        };
        if let Some(error) = result
            .get("errorText")
            .and_then(Value::as_str)
            .filter(|error| !error.is_empty())
        {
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
            // has a readable DOM once the parser ended (or once substantial
            // non-challenge text stabilizes while stuck in "loading", #85).
            // Readiness is polled from the commit onward (Runtime stays
            // disabled, D-007): "complete" ends the wait, "interactive" twice
            // confirms that deferred scripts have run, and stable substantial
            // text across consecutive "loading" probes exits early with a
            // best-effort Page.stopLoading. A thin or unparsed document stuck
            // in "loading" still times out at the caller's deadline.
            let mut ready_poll: Option<tokio::time::Instant> = None;
            let mut tracker = nav_ready::NavReadinessTracker::default();
            let chrome_fast_exit = self.capabilities().supports_isolated_world;
            let ready_load_grace = if chrome_fast_exit {
                nav_ready::CHROME_READY_LOAD_GRACE
            } else {
                READY_LOAD_GRACE
            };
            let ready_poll_interval = if chrome_fast_exit {
                nav_ready::CHROME_READY_POLL_INTERVAL
            } else {
                READY_POLL_INTERVAL
            };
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
                        let probe_budget = deadline
                            .saturating_duration_since(now)
                            .min(nav_ready::PENDING_NAV_PROBE_TIMEOUT);
                        let stable_loading_probes = if allow_early_ready {
                            nav_ready::STABLE_LOADING_PROBES
                        } else {
                            0
                        };
                        let readiness = match self.probe_post_commit_readiness(probe_budget).await {
                            Some(Ok(probe)) => {
                                if chrome_fast_exit && allow_early_ready {
                                    let in_flight = if self.network_enabled {
                                        !self.snapshot_in_flight().await.is_empty()
                                    } else {
                                        false
                                    };
                                    tracker.observe_chrome_fast_exit(
                                        &probe,
                                        url,
                                        prior_url.as_deref(),
                                        in_flight,
                                    )
                                } else {
                                    tracker.observe_post_commit(
                                        &probe,
                                        url,
                                        prior_url.as_deref(),
                                        stable_loading_probes,
                                    )
                                }
                            }
                            Some(Err(state)) => tracker.observe_ready_state_only(Some(&state)),
                            None => {
                                tracker.reset();
                                nav_ready::PostCommitReadiness::NotReady
                            }
                        };
                        match readiness {
                            nav_ready::PostCommitReadiness::ReadyState => return Ok(false),
                            nav_ready::PostCommitReadiness::StableLoading => return Ok(true),
                            nav_ready::PostCommitReadiness::NotReady => {
                                ready_poll =
                                    Some(tokio::time::Instant::now() + ready_poll_interval);
                                continue;
                            }
                        }
                    }
                    // The lifecycle grace expired: this server emits only the
                    // bare load event, which is its completion signal.
                    return Ok(false);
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
                                        tokio::time::Instant::now() + ready_load_grace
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
                                            tokio::time::Instant::now() + ready_load_grace
                                        });
                                    }
                                    if committed && name == "load" {
                                        return Ok(false);
                                    }
                                }
                            }
                            "Page.navigatedWithinDocument" => return Ok(false),
                            "Page.loadEventFired" if committed => {
                                if !saw_lifecycle {
                                    return Ok(false);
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
        let exited_early_loading = tokio::time::timeout_at(deadline, wait)
            .await
            .map_err(|_| BrowserError::Timeout("Page.loadEventFired".into()))??;
        if exited_early_loading {
            let _ = self
                .raw_within(
                    "Page.stopLoading",
                    json!({}),
                    nav_ready::EARLY_STOP_LOADING_TIMEOUT,
                )
                .await;
            return Ok(());
        }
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

    /// Leave a fetched page for `about:blank`, so its scripts, timers and
    /// requests stop while the tab waits for the next fetch (D-066). Best
    /// effort. Returns once the monitor has seen the blank document load, so
    /// none of its events are left for the next navigation.
    async fn park(&self, failed: bool) {
        // `last_observed_document` reads the DOM after a failed fetch, and the
        // blank page would replace it.
        let source = if failed {
            self.source_within(LAST_SOURCE_TIMEOUT).await
        } else {
            None
        };
        self.wait_network_caught_up(Duration::from_millis(50)).await;
        self.network.lock().await.parked = Some(network::ParkedPage { source });
        let settled = async {
            let navigated = self
                .raw("Page.navigate", json!({"url": "about:blank"}))
                .await
                .ok()?;
            let loader = navigated.get("loaderId")?.as_str()?.to_owned();
            loop {
                let changed = self.monitor_notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                {
                    let state = self.monitor.lock();
                    if state.loader_id.as_ref() == Some(&loader) && state.lifecycle.contains("load")
                    {
                        return Some(());
                    }
                }
                changed.await;
            }
        };
        let _ = tokio::time::timeout(PARK_TIMEOUT, settled).await;
    }

    async fn source_within(&self, timeout: Duration) -> Option<String> {
        tokio::time::timeout(timeout, self.source())
            .await
            .ok()?
            .ok()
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

    /// Which browser backend this page belongs to.
    #[inline]
    pub fn backend(&self) -> BrowserBackend {
        self.backend
    }

    /// Static capability descriptor for this page's backend.
    #[inline]
    pub fn capabilities(&self) -> BackendCapabilities {
        self.backend.capabilities()
    }

    pub(crate) async fn raw_params_within<P: Serialize + ?Sized>(
        &self,
        method: &str,
        params: &P,
        timeout: Duration,
    ) -> Result<Value, BrowserError> {
        self.connection
            .send_params(method, params, Some(&self.session_id), timeout)
            .await
    }

    pub(crate) async fn raw_json_params(
        &self,
        method: &str,
        params_json: &str,
    ) -> Result<Value, BrowserError> {
        self.connection
            .send_raw_params(
                method,
                params_json,
                Some(&self.session_id),
                Duration::from_secs(20),
            )
            .await
    }

    /// Create or reuse a lightweight anonymous isolated world
    /// (`Page.createIsolatedWorld` with empty `worldName` and zero injected
    /// Playwright script) keyed by the current main-frame `loader_id`.
    async fn isolated_probe_world(&self, timeout: Duration) -> Result<i64, BrowserError> {
        let loader = {
            let state = self.monitor.lock();
            if let Some((cached_loader, id)) = &state.probe_world {
                if *cached_loader == state.loader_id {
                    return Ok(*id);
                }
            }
            state.loader_id.clone()
        };
        #[derive(Serialize)]
        struct CreateIsolatedWorldParams<'a> {
            #[serde(rename = "frameId")]
            frame_id: &'a str,
            #[serde(rename = "worldName")]
            world_name: &'a str,
            #[serde(rename = "grantUniveralAccess")]
            grant_universal_access: bool,
        }
        let created = self
            .raw_params_within(
                "Page.createIsolatedWorld",
                &CreateIsolatedWorldParams {
                    frame_id: &self.main_frame,
                    world_name: "",
                    grant_universal_access: true,
                },
                timeout,
            )
            .await?;
        let id = created
            .get("executionContextId")
            .and_then(Value::as_i64)
            .ok_or_else(|| BrowserError::Protocol("isolated world has no context id".into()))?;
        self.monitor.lock().probe_world = Some((loader, id));
        Ok(id)
    }

    fn clear_isolated_probe_world(&self) {
        self.monitor.lock().probe_world = None;
    }

    #[inline]
    fn is_stale_context_error(err: &BrowserError) -> bool {
        match err {
            BrowserError::Protocol(msg) => {
                msg.contains("Cannot find context")
                    || msg.contains("Execution context was destroyed")
                    || msg.contains("Invalid execution context")
                    || msg.contains("uniqueContextId")
            }
            _ => false,
        }
    }

    pub(crate) async fn evaluate_main_raw_within(
        &self,
        expression: &str,
        await_promise: bool,
        timeout: Duration,
    ) -> Result<Value, BrowserError> {
        #[derive(Serialize)]
        struct EvaluateParams<'a> {
            expression: &'a str,
            #[serde(rename = "returnByValue")]
            return_by_value: bool,
            #[serde(rename = "awaitPromise")]
            await_promise: bool,
        }
        self.raw_params_within(
            "Runtime.evaluate",
            &EvaluateParams {
                expression,
                return_by_value: true,
                await_promise,
            },
            timeout,
        )
        .await
    }

    /// Evaluate `expression` inside a cached anonymous isolated world
    /// (`Page.createIsolatedWorld` + `Runtime.evaluate` with `contextId`),
    /// falling back to main-world evaluation only if `Page.createIsolatedWorld`
    /// is refused by the CDP server. Never sends `Runtime.enable`.
    pub(crate) async fn evaluate_isolated_raw_within(
        &self,
        expression: &str,
        await_promise: bool,
        timeout: Duration,
    ) -> Result<Value, BrowserError> {
        #[derive(Serialize)]
        struct IsolatedEvaluateParams<'a> {
            expression: &'a str,
            #[serde(rename = "contextId")]
            context_id: i64,
            #[serde(rename = "returnByValue")]
            return_by_value: bool,
            #[serde(rename = "awaitPromise")]
            await_promise: bool,
        }
        for attempt in 0..2 {
            let context_id = match self.isolated_probe_world(timeout).await {
                Ok(id) => id,
                Err(BrowserError::Protocol(_)) => {
                    return self
                        .evaluate_main_raw_within(expression, await_promise, timeout)
                        .await;
                }
                Err(other) => return Err(other),
            };
            match self
                .raw_params_within(
                    "Runtime.evaluate",
                    &IsolatedEvaluateParams {
                        expression,
                        context_id,
                        return_by_value: true,
                        await_promise,
                    },
                    timeout,
                )
                .await
            {
                Ok(value) => return Ok(value),
                Err(err) if attempt == 0 && Self::is_stale_context_error(&err) => {
                    self.clear_isolated_probe_world();
                }
                Err(err) => return Err(err),
            }
        }
        self.evaluate_main_raw_within(expression, await_promise, timeout)
            .await
    }

    /// Evaluate `expression` in an anonymous isolated world, unwrapping
    /// `result.value` and falling back to main-world evaluation if the CDP
    /// server does not implement `Page.createIsolatedWorld`.
    pub(crate) async fn evaluate_isolated_or_fallback(
        &self,
        expression: &str,
    ) -> Result<Value, BrowserError> {
        let value = self
            .evaluate_isolated_raw_within(expression, true, Duration::from_secs(20))
            .await?;
        if let Some(error) = value.get("exceptionDetails") {
            return Err(BrowserError::Protocol(error.to_string()));
        }
        Ok(value
            .pointer("/result/value")
            .cloned()
            .unwrap_or(Value::Null))
    }

    /// Stealth JavaScript evaluation inside a cached anonymous isolated world
    /// (`Page.createIsolatedWorld` + `Runtime.evaluate` with `contextId`).
    ///
    /// Avoids enabling `Runtime.enable`, avoids touching main-world globals,
    /// and isolates DOM/metadata probes from page-defined getter traps or
    /// `Error.prepareStackTrace` detectors.
    pub async fn evaluate_isolated(&self, expression: &str) -> Result<Value, BrowserError> {
        #[derive(Serialize)]
        struct IsolatedEvaluateParams<'a> {
            expression: &'a str,
            #[serde(rename = "contextId")]
            context_id: i64,
            #[serde(rename = "returnByValue")]
            return_by_value: bool,
            #[serde(rename = "awaitPromise")]
            await_promise: bool,
        }
        let timeout = Duration::from_secs(20);
        for attempt in 0..2 {
            let context_id = self.isolated_probe_world(timeout).await?;
            match self
                .raw_params_within(
                    "Runtime.evaluate",
                    &IsolatedEvaluateParams {
                        expression,
                        context_id,
                        return_by_value: true,
                        await_promise: true,
                    },
                    timeout,
                )
                .await
            {
                Ok(value) => {
                    if let Some(error) = value.get("exceptionDetails") {
                        return Err(BrowserError::Protocol(error.to_string()));
                    }
                    return Ok(value
                        .pointer("/result/value")
                        .cloned()
                        .unwrap_or(Value::Null));
                }
                Err(err) if attempt == 0 && Self::is_stale_context_error(&err) => {
                    self.clear_isolated_probe_world();
                }
                Err(err) => return Err(err),
            }
        }
        Err(BrowserError::Protocol(
            "isolated world context became stale after retry".into(),
        ))
    }

    /// Explicit JavaScript evaluation, never called from `get`/`source`.
    /// Runtime stays disabled: only the `Runtime.evaluate` command response
    /// (`exceptionDetails` / `result.value`) is used, and no Runtime event is
    /// subscribed, so `Runtime.enable` would only leak the domain to the page.
    pub async fn evaluate(&self, expression: &str) -> Result<Value, BrowserError> {
        let value = self
            .evaluate_main_raw_within(expression, true, Duration::from_secs(20))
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
    if has_at_least_visible_text_chars(body, MIN_BLOCK_PAGE_TEXT) {
        return None;
    }
    let body_bytes = body.as_bytes();
    let has = |needle: &[u8]| network::contains_ascii_ignore_case(body_bytes, needle);
    // A Cloudflare-protected site injects `/cdn-cgi/challenge-platform/`
    // scripts (Bot Fight Mode's jsd/main.js) into ordinary pages, and any form
    // can embed Turnstile. Those URLs alone are not evidence of an
    // interstitial: upstream only looks at the challenge's own cType field and
    // returns the page. The markers below belong to the challenge document.
    let ctype = [
        b"ctype: 'non-interactive'".as_slice(),
        b"ctype: 'managed'".as_slice(),
        b"ctype: 'interactive'".as_slice(),
    ]
    .iter()
    .any(|needle| has(needle));
    if ctype
        || has(b"_cf_chl_opt")
        || (has(b"<title>just a moment") && has(b"cloudflare"))
        || has(b"checking your browser before accessing")
        || (status == Some(403)
            && headers.iter().any(|(key, value)| {
                key.eq_ignore_ascii_case("server")
                    && network::contains_ascii_ignore_case(value.as_bytes(), b"cloudflare")
            }))
    {
        return Some(BlockKind::CloudflareChallenge);
    }
    let captcha_widget = has(b"g-recaptcha") || has(b"h-captcha") || has(b"hcaptcha.com/1/api.js");
    let captcha_prompt = has(b"verify you are human")
        || has(b"please verify you are a human")
        || has(b"checking if the site connection is secure");
    if captcha_widget && captcha_prompt {
        return Some(BlockKind::Captcha);
    }
    None
}

/// Minimum visible text for a page to be treated as a document rather than a
/// challenge interstitial. Cloudflare's page is short ("Just a moment...",
/// "Checking your browser...", a Ray ID); real content is far longer.
const MIN_BLOCK_PAGE_TEXT: usize = 500;

/// Zero-allocation bounded visible-text counter: stops as soon as `limit`
/// non-whitespace characters are observed outside tags and `<script>`/`<style>`
/// bodies.
fn count_visible_text_chars(html: &str, limit: usize) -> usize {
    let bytes = html.as_bytes();
    let mut count = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'<' {
            let rest = &bytes[index..];
            let closing: Option<&[u8]> =
                if rest.len() >= 7 && rest[..7].eq_ignore_ascii_case(b"<script") {
                    Some(b"</script")
                } else if rest.len() >= 6 && rest[..6].eq_ignore_ascii_case(b"<style") {
                    Some(b"</style")
                } else {
                    None
                };
            if let Some(closing) = closing {
                let mut j = 1usize;
                let mut found_end = None;
                while j + closing.len() <= rest.len() {
                    if let Some(rel) = rest[j..].iter().position(|&b| b == b'<') {
                        j += rel;
                        if j + closing.len() <= rest.len()
                            && rest[j..j + closing.len()].eq_ignore_ascii_case(closing)
                        {
                            let after = j + closing.len();
                            if let Some(gt) = rest[after..].iter().position(|&b| b == b'>') {
                                found_end = Some(index + after + gt + 1);
                            }
                            break;
                        }
                        j += 1;
                    } else {
                        break;
                    }
                }
                index = found_end.unwrap_or(bytes.len());
                continue;
            }
            if let Some(end) = rest.iter().position(|&b| b == b'>') {
                index += end + 1;
                continue;
            }
        }
        // Scan text run up to the next `<` (or end of document).
        let text_end = bytes[index..]
            .iter()
            .position(|&b| b == b'<')
            .map_or(bytes.len(), |rel| index + rel);
        let chunk = &bytes[index..text_end];
        if chunk.is_ascii() {
            for &b in chunk {
                if !b.is_ascii_whitespace() {
                    count += 1;
                    if count >= limit {
                        return count;
                    }
                }
            }
        } else {
            for ch in html[index..text_end].chars() {
                if !ch.is_whitespace() {
                    count += 1;
                    if count >= limit {
                        return count;
                    }
                }
            }
        }
        index = text_end;
    }
    count
}

fn has_at_least_visible_text_chars(html: &str, min_chars: usize) -> bool {
    count_visible_text_chars(html, min_chars) >= min_chars
}

#[cfg(test)]
fn visible_text_chars(html: &str) -> usize {
    count_visible_text_chars(html, usize::MAX)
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
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let base = std::env::temp_dir();
    let pid = std::process::id();
    for _ in 0..16 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("rustscrapling-cdp-{pid}-{nanos}-{seq}"));
        match tokio::fs::create_dir(&dir).await {
            Ok(()) => return Ok(dir),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(BrowserError::Io(error.to_string())),
        }
    }
    Err(BrowserError::Io(
        "failed to create a unique temporary browser profile directory".into(),
    ))
}

/// `obscura serve --ready-file` atomically writes
/// `{"pid":..,"host":"127.0.0.1","port":N,"websocket_path":"/devtools/browser"}`
/// once V8 is initialized and the port is bound.
/// Startup polling backoff shared by the Obscura / Chrome ready waits:
/// start at 5 ms and double up to the 100 ms cadence (5, 10, 20, 40, 80, 100 ms)
/// so a ready `DevToolsActivePort` / `ready.json` is detected faster on cold
/// launch without busy-spinning for the whole wait.
fn startup_poll_interval(attempt: usize) -> Duration {
    let shift = attempt.min(5) as u32;
    Duration::from_millis((5u64 << shift).min(100))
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

/// Lightpanda names the port it bound in its `server running` log line. The
/// rest of its stderr is discarded, so a chatty page cannot fill the pipe.
async fn read_lightpanda_endpoint(child: &mut Child) -> Result<String, BrowserError> {
    use tokio::io::AsyncBufReadExt;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| BrowserError::Io("Lightpanda stderr is not captured".into()))?;
    let mut lines = tokio::io::BufReader::new(stderr).lines();
    let mut last = String::new();
    let endpoint = tokio::time::timeout(LIGHTPANDA_STARTUP_TIMEOUT, async {
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(endpoint) = parse_lightpanda_ready(&line) {
                return Some(endpoint);
            }
            last = line;
        }
        None
    })
    .await
    .map_err(|_| BrowserError::Timeout("Lightpanda startup".into()))?
    .ok_or_else(|| {
        BrowserError::Io(format!(
            "Lightpanda exited before opening a CDP port: {last}"
        ))
    })?;
    tokio::spawn(async move {
        let _ = tokio::io::copy(&mut lines.into_inner(), &mut tokio::io::sink()).await;
    });
    Ok(endpoint)
}

const LIGHTPANDA_STARTUP_TIMEOUT: Duration = Duration::from_secs(5);

fn parse_lightpanda_ready(line: &str) -> Option<String> {
    if !line.contains("server running") {
        return None;
    }
    let address = line
        .split_whitespace()
        .find_map(|field| field.strip_prefix("address="))?;
    let address: std::net::SocketAddr = address.parse().ok()?;
    (address.port() != 0).then(|| format!("ws://{address}/"))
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

#[doc(hidden)]
pub mod nav_ready;

#[doc(hidden)]
pub mod bench_support {
    use crate::{actions, network, settings, transport, CdpCookie, CdpEvent};
    use serde_json::Value;

    pub fn build_playwright_bootstrap(frame_seq: u64) -> std::borrow::Cow<'static, str> {
        actions::build_playwright_bootstrap(frame_seq)
    }

    pub fn build_ua_override_params(
        agent: &str,
        accept_language: Option<&str>,
        own_metadata: bool,
    ) -> Value {
        settings::build_ua_override_params(agent, accept_language, own_metadata)
    }

    pub fn is_unused_event_text(text: &str) -> bool {
        transport::is_unused_event_text(text)
    }

    pub fn format_cdp_command_raw_params(
        id: u64,
        method: &str,
        params_json: &str,
        session_id: Option<&str>,
    ) -> String {
        transport::format_cdp_command_raw_params(id, method, params_json, session_id)
    }

    pub fn format_init_script_command(
        id: u64,
        script: &crate::InitScript,
        session_id: Option<&str>,
    ) -> String {
        transport::format_cdp_command_raw_params(
            id,
            crate::INIT_SCRIPT_CDP_METHOD,
            script.cdp_params_json(),
            session_id,
        )
    }

    pub fn format_isolated_eval_command(
        id: u64,
        expression: &str,
        context_id: i64,
        session_id: Option<&str>,
    ) -> String {
        #[derive(serde::Serialize)]
        struct IsolatedEval<'a> {
            expression: &'a str,
            #[serde(rename = "contextId")]
            context_id: i64,
            #[serde(rename = "returnByValue")]
            return_by_value: bool,
            #[serde(rename = "awaitPromise")]
            await_promise: bool,
        }
        transport::format_cdp_command_params(
            id,
            "Runtime.evaluate",
            &IsolatedEval {
                expression,
                context_id,
                return_by_value: true,
                await_promise: false,
            },
            session_id,
        )
        .unwrap_or_default()
    }

    pub fn parse_cdp_cookie(raw: &Value) -> Option<CdpCookie> {
        crate::parse_cdp_cookie(raw)
    }

    pub fn playwright_cookie(raw: &Value) -> Value {
        crate::playwright_cookie(raw)
    }

    #[derive(Default)]
    pub struct NetworkCaptureBench {
        inner: network::NetworkCapture,
    }

    impl NetworkCaptureBench {
        pub fn observe(&mut self, event: &CdpEvent) {
            self.inner.observe(event);
        }

        pub fn record_count(&self) -> usize {
            self.inner.records.len()
        }

        pub fn document_count(&self) -> usize {
            self.inner.documents.len()
        }

        pub fn clear(&mut self) {
            self.inner.clear();
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod launch_diet_tests {
    use super::*;

    #[test]
    fn chrome_launch_args_applies_memory_diet_flags_without_duplicates_or_stealth_regressions() {
        let mut options = LaunchOptions::new("/usr/bin/chromium");
        options.extra_args = upstream_launch_args(true);
        let args = chrome_launch_args(&options, Path::new("/tmp/ephemeral-diet"));

        for &flag in CHROME_DIET_BASE_FLAGS {
            assert_eq!(
                args.iter().filter(|a| a.as_str() == flag).count(),
                1,
                "expected diet flag {flag} exactly once"
            );
        }
        assert_eq!(
            args.iter()
                .filter(|a| a.as_str() == CHROME_DEFAULT_RENDERER_PROCESS_LIMIT)
                .count(),
            1
        );
        assert!(args.iter().any(|a| a == "--password-store=basic"));
        assert!(args.iter().any(|a| a == "--use-mock-keychain"));
        assert!(args.iter().any(|a| a == "--headless=new"));
        assert!(args
            .iter()
            .any(|a| a.starts_with("--disable-blink-features=")
                && a.contains("AutomationControlled")));
        // Never add bot-flagged or sandbox-weakening switches by default.
        assert!(!args.iter().any(|a| a == "--disable-web-security"));
        assert!(!args.iter().any(|a| a == "--enable-automation"));
        assert!(!args.iter().any(|a| a == "--no-sandbox"));

        // Caller-provided --renderer-process-limit overrides the default cleanly.
        let mut custom = LaunchOptions::new("/usr/bin/chromium");
        custom.extra_args = vec!["--renderer-process-limit=4".to_owned()];
        let custom_args = chrome_launch_args(&custom, Path::new("/tmp/ephemeral-custom"));
        assert_eq!(
            custom_args
                .iter()
                .filter(|a| a.starts_with("--renderer-process-limit="))
                .count(),
            1
        );
        assert!(custom_args
            .iter()
            .any(|a| a == "--renderer-process-limit=4"));

        // Startup poll backoff starts at 5 ms and caps at 100 ms.
        assert_eq!(startup_poll_interval(0), Duration::from_millis(5));
        assert_eq!(startup_poll_interval(1), Duration::from_millis(10));
        assert_eq!(startup_poll_interval(5), Duration::from_millis(100));
        assert_eq!(startup_poll_interval(20), Duration::from_millis(100));
    }
}
