//! Shared acquisition policy: pooled HTTP, optional CDP browser fallback,
//! and a 24-hour per-host success memory. This is a library for the daemon
//! and CLI, not an HTTP server.

pub mod clearance;
mod content;
pub use content::{content_defect, ContentInput, DecodedContent};

use rustscrapling_http::{
    ErrorKind as HttpErrorKind, HttpClient, HttpError, HttpRequest, HttpResponse,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, Semaphore};
use url::Url;

pub type BrowserFuture<'a> =
    Pin<Box<dyn Future<Output = Result<FetchResponse, FetchError>> + Send + 'a>>;

pub mod handoff;
pub mod learning;
pub mod plugins;
mod private_file;
pub mod response;
pub mod vault;

pub use clearance::Clearance;
pub use handoff::{HandoffCookie, SessionHandoff};
pub use learning::{LearnedExport, LearningStore, TierStats};
pub use plugins::{
    PlaybookSpec, PluginKind, PluginManifest, PluginRegistry, PluginRequest, PluginResponse,
    PLUGIN_CONTRACT_VERSION,
};
pub use vault::{LocalVault, VaultAuditRecord, VaultConfig};

pub use response::{
    AdaptiveConfig, FollowOptions, FollowRequest, RelocateTarget, RequestContext, Response,
    ResponseError, ResponseInit, Selected, SimilarOptions,
};

/// A CDP backend can implement this without owning the fetch policy.
pub trait BrowserBackend: Send + Sync {
    fn fetch<'a>(&'a self, url: &'a str, headed: bool) -> BrowserFuture<'a>;

    /// Fetch a page already seen behind a Cloudflare challenge. A backend with
    /// several engines sends it straight to the one that can clear the
    /// challenge (D-041); a single engine fetches it as any other page.
    fn fetch_cloudflare<'a>(&'a self, url: &'a str, headed: bool) -> BrowserFuture<'a> {
        self.fetch(url, headed)
    }

    /// Fetch using only the primary (lightweight) browser engine, never
    /// escalating to the Cloudflare fallback engine (Chrome, D-041). Used for
    /// speculative HTTP + browser hedging (#93).
    fn fetch_primary<'a>(&'a self, url: &'a str, headed: bool) -> BrowserFuture<'a> {
        self.fetch(url, headed)
    }

    /// Whether this backend has a distinct Cloudflare fallback engine (Chrome)
    /// behind its primary engine (Obscura).
    fn has_cloudflare_fallback(&self) -> bool {
        false
    }

    /// Whether `url`'s host is already known to require the Cloudflare engine,
    /// so a speculative primary-browser hedge would only hit the challenge.
    fn is_known_cloudflare(&self, _url: &str) -> bool {
        false
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FetchTier {
    Auto,
    Http,
    Browser,
    Headed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FetchResponse {
    pub status: u16,
    pub final_url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub tier: FetchTier,
    pub protocol: Option<String>,
    /// Cloudflare clearance the browser tier collected (D-049). The fetcher
    /// keeps it and takes it off the response: it is never serialized or
    /// handed back.
    #[serde(skip)]
    pub clearance: Option<Clearance>,
}
impl FetchResponse {
    pub fn blocked(&self) -> bool {
        blocked_page(self.status, &self.body)
    }
    pub fn success(&self) -> bool {
        content_defect(
            self.status,
            &self.headers,
            &self.body,
            self.tier,
            &self.final_url,
        )
        .is_none()
    }
    /// Decoded text of this response. The browser tiers hand back text that
    /// CDP already decoded, so only the HTTP tier applies the declared charset.
    pub fn text(&self) -> (String, &'static str) {
        match self.tier {
            FetchTier::Http => {
                rustscrapling_http::decode_body(&self.headers, &self.body, &self.final_url)
            }
            FetchTier::Browser | FetchTier::Headed | FetchTier::Auto => {
                (String::from_utf8_lossy(&self.body).into_owned(), "utf-8")
            }
        }
    }
}
impl From<HttpResponse> for FetchResponse {
    fn from(r: HttpResponse) -> Self {
        Self {
            status: r.status,
            final_url: r.final_url,
            headers: r.headers,
            body: r.body,
            tier: FetchTier::Http,
            protocol: Some(r.http_version),
            clearance: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FetchErrorKind {
    InvalidRequest,
    Timeout,
    Dns,
    Tls,
    Proxy,
    Blocked,
    HttpStatus,
    BodyTooLarge,
    BrowserUnavailable,
    Browser,
    Transport,
    Empty,
    NeedsRendering,
    DecodeFailed,
}
impl FetchErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::Timeout => "stage_timeout",
            Self::Dns | Self::Proxy | Self::Browser | Self::Transport => "transport",
            Self::Tls => "tls_rejected",
            Self::Blocked => "source_refused",
            Self::HttpStatus => "source_http",
            Self::BodyTooLarge => "output_too_large",
            Self::BrowserUnavailable => "unavailable",
            Self::Empty => "empty",
            Self::NeedsRendering => "needs_rendering",
            Self::DecodeFailed => "decode_failed",
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FetchError {
    pub kind: FetchErrorKind,
    pub message: String,
    pub hint: String,
    pub status: Option<u16>,
}
impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for FetchError {}
impl From<HttpError> for FetchError {
    fn from(err: HttpError) -> Self {
        let kind = match err.kind {
            HttpErrorKind::InvalidRequest => FetchErrorKind::InvalidRequest,
            HttpErrorKind::Timeout => FetchErrorKind::Timeout,
            HttpErrorKind::Dns => FetchErrorKind::Dns,
            HttpErrorKind::Tls => FetchErrorKind::Tls,
            HttpErrorKind::Proxy => FetchErrorKind::Proxy,
            HttpErrorKind::HttpStatus => FetchErrorKind::HttpStatus,
            HttpErrorKind::Blocked => FetchErrorKind::Blocked,
            HttpErrorKind::BodyTooLarge => FetchErrorKind::BodyTooLarge,
            HttpErrorKind::UnsupportedProtocol | HttpErrorKind::Transport => {
                FetchErrorKind::Transport
            }
        };
        Self {
            kind,
            message: err.to_string(),
            hint: match kind {
                FetchErrorKind::Blocked => "respect the source access restrictions",
                FetchErrorKind::Timeout => "increase --timeout",
                FetchErrorKind::Tls => "check trusted CA bundle",
                FetchErrorKind::Proxy => "check proxy URL and credentials",
                _ => "check request and network",
            }
            .into(),
            status: err.status,
        }
    }
}

/// Default delay before an unknown host speculatively starts the primary
/// browser alongside an in-flight HTTP request (#93).
pub const DEFAULT_HEDGE_DELAY: Duration = Duration::from_millis(500);
/// Default cap on simultaneous speculative HTTP + primary-browser races (#93).
pub const DEFAULT_MAX_CONCURRENT_HEDGES: usize = 2;
const MAX_CONFIGURED_HEDGES: usize = 8;
const MAX_HEDGE_DELAY_MS: u64 = 10_000;

/// How `auto` may overlap HTTP with the primary browser (Obscura) (#93).
#[derive(Debug, Clone, Copy, Eq, PartialEq, Default)]
pub enum HedgeMode {
    /// Never start the browser speculatively; escalate only after HTTP ends.
    Disabled,
    /// Start the primary browser after [`FetchOptions::hedge_delay`] if HTTP
    /// has not yet returned a usable page.
    #[default]
    Delayed,
    /// Start HTTP and the primary browser immediately in parallel (for hosts
    /// whose history says HTTP is usually thin or refused, such as a daemon
    /// D-050 reprobe).
    Immediate,
}

#[derive(Debug, Clone)]
pub struct FetchOptions {
    pub learning_ttl: Duration,
    pub detect_blocks: bool,
    /// Delay before a cold/unknown host speculatively launches the primary
    /// browser alongside an in-flight HTTP request (#93). `None` disables
    /// delayed hedging while keeping [`HedgeMode::Immediate`] available when
    /// [`Self::max_concurrent_hedges`] is positive.
    pub hedge_delay: Option<Duration>,
    /// Maximum concurrent speculative HTTP + primary-browser races. `0`
    /// disables all speculative hedging.
    pub max_concurrent_hedges: usize,
}
impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            learning_ttl: Duration::from_secs(86400),
            detect_blocks: true,
            hedge_delay: Some(DEFAULT_HEDGE_DELAY),
            max_concurrent_hedges: DEFAULT_MAX_CONCURRENT_HEDGES,
        }
    }
}

impl FetchOptions {
    /// Default options with `RUSTSCRAPLING_HEDGE_DELAY_MS` and
    /// `RUSTSCRAPLING_MAX_HEDGES` applied when present.
    pub fn from_env() -> Self {
        let mut options = Self::default();
        if let Ok(raw) = std::env::var("RUSTSCRAPLING_HEDGE_DELAY_MS") {
            let trimmed = raw.trim();
            if matches!(
                trimmed.to_ascii_lowercase().as_str(),
                "off" | "none" | "false"
            ) {
                options.hedge_delay = None;
            } else if let Ok(ms) = trimmed.parse::<u64>() {
                options.hedge_delay = Some(Duration::from_millis(ms.min(MAX_HEDGE_DELAY_MS)));
            }
        }
        if let Ok(raw) = std::env::var("RUSTSCRAPLING_MAX_HEDGES") {
            if let Ok(limit) = raw.trim().parse::<usize>() {
                options.max_concurrent_hedges = limit.min(MAX_CONFIGURED_HEDGES);
            }
        }
        options
    }
}
#[derive(Clone)]
struct Learned {
    tiers: BTreeMap<FetchTier, TierStats>,
    expires: Instant,
}

impl Learned {
    fn best_tier(&self) -> Option<FetchTier> {
        self.tiers
            .iter()
            .filter(|(_, st)| st.successes > 0)
            .max_by(|(t_a, a), (t_b, b)| {
                a.score()
                    .partial_cmp(&b.score())
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| t_b.cmp(t_a))
            })
            .map(|(tier, _)| *tier)
    }
}

#[derive(Clone)]
pub struct Fetcher {
    http: HttpClient,
    browser: Option<Arc<dyn BrowserBackend>>,
    options: FetchOptions,
    learned: Arc<Mutex<HashMap<String, Learned>>>,
    /// One SQLite connection for the fetcher's lifetime; reopening it for
    /// every outcome cost a file open and schema check per request.
    learning_db: Option<Arc<std::sync::Mutex<LearningStore>>>,
    /// Cloudflare clearances replayed over HTTP (D-049).
    clearances: Arc<std::sync::Mutex<clearance::ClearanceStore>>,
    /// Bounds concurrent speculative HTTP + primary-browser races (#93).
    hedge_permits: Arc<Semaphore>,
}
impl Fetcher {
    pub fn new(http: HttpClient, options: FetchOptions) -> Self {
        let hedge_permits = Arc::new(Semaphore::new(options.max_concurrent_hedges));
        Self {
            http,
            browser: None,
            options,
            learned: Arc::new(Mutex::new(HashMap::new())),
            learning_db: None,
            clearances: Arc::default(),
            hedge_permits,
        }
    }
    pub fn with_browser(mut self, backend: Arc<dyn BrowserBackend>) -> Self {
        self.browser = Some(backend);
        self
    }
    /// Attach a SQLite database for persistent tier learning (§4.3).
    ///
    /// Fails when the database cannot be opened or read, instead of running
    /// without the persistence the caller asked for.
    pub fn with_learning_db(mut self, path: impl Into<PathBuf>) -> Result<Self, String> {
        let path: PathBuf = path.into();
        let store = LearningStore::open(&path)?;
        let export = store.load_all()?;
        {
            let mut map = self.learned.try_lock().map_err(|_| {
                "tier learning is in use; attach the database before fetching".to_string()
            })?;
            let now = Instant::now();
            for (dom, tiers) in export.domains {
                map.insert(
                    dom,
                    Learned {
                        tiers,
                        expires: now + self.options.learning_ttl,
                    },
                );
            }
        }
        self.learning_db = Some(Arc::new(std::sync::Mutex::new(store)));
        Ok(self)
    }
    /// Persist one domain's statistics. Learning is advisory: a write error
    /// must not fail the fetch it describes, so it is dropped here.
    fn persist(&self, domain: &str, tier: FetchTier, stats: &TierStats) {
        if let Some(store) = &self.learning_db {
            if let Ok(store) = store.lock() {
                let _ = store.upsert(domain, tier, stats);
            }
        }
    }
    pub async fn learned_tier(&self, url: &str) -> Option<FetchTier> {
        let domain = domain(url).ok()?;
        let mut map = self.learned.lock().await;
        match map.get(&domain) {
            Some(entry) if entry.expires > Instant::now() => entry.best_tier(),
            Some(_) => {
                map.remove(&domain);
                None
            }
            None => None,
        }
    }
    pub async fn record_outcome(&self, url: &str, tier: FetchTier, success: bool, elapsed_ms: u64) {
        if let Ok(domain) = domain(url) {
            let now = Instant::now();
            let now_ms = learning::now_unix_ms();
            let updated_stats = {
                let mut map = self.learned.lock().await;
                let entry = map.entry(domain.clone()).or_insert_with(|| Learned {
                    tiers: BTreeMap::new(),
                    expires: now + self.options.learning_ttl,
                });
                if entry.expires <= now {
                    entry.tiers.clear();
                }
                entry.expires = now + self.options.learning_ttl;
                let stats = entry.tiers.entry(tier).or_default();
                stats.record(success, elapsed_ms, now_ms);
                stats.clone()
            };
            self.persist(&domain, tier, &updated_stats);
        }
    }
    /// Record whether a browser-to-HTTP session handoff succeeded for this domain (§5.4).
    pub async fn record_handoff_outcome(&self, url: &str, success: bool) {
        if let Ok(domain) = domain(url) {
            let now = Instant::now();
            let now_ms = learning::now_unix_ms();
            let updated_stats = {
                let mut map = self.learned.lock().await;
                let entry = map.entry(domain.clone()).or_insert_with(|| Learned {
                    tiers: BTreeMap::new(),
                    expires: now + self.options.learning_ttl,
                });
                entry.expires = now + self.options.learning_ttl;
                let stats = entry.tiers.entry(FetchTier::Http).or_default();
                stats.record_handoff(success, now_ms);
                stats.clone()
            };
            self.persist(&domain, FetchTier::Http, &updated_stats);
        }
    }
    #[cfg(test)]
    async fn remember(&self, url: &str, tier: FetchTier) {
        self.record_outcome(url, tier, true, 0).await;
    }
    pub async fn export_learning(&self) -> LearnedExport {
        let now = Instant::now();
        let map = self.learned.lock().await;
        let domains = map
            .iter()
            .filter(|(_, v)| v.expires > now)
            .map(|(k, v)| (k.clone(), v.tiers.clone()))
            .collect();
        LearnedExport {
            schema_version: 1,
            domains,
        }
    }
    pub async fn export_learning_json(&self) -> Result<String, String> {
        let data = self.export_learning().await;
        serde_json::to_string_pretty(&data).map_err(|e| format!("exporting learning data: {e}"))
    }
    pub async fn import_learning(&self, export: &LearnedExport) {
        let now = Instant::now();
        {
            let mut map = self.learned.lock().await;
            for (domain, tiers) in &export.domains {
                map.insert(
                    domain.clone(),
                    Learned {
                        tiers: tiers.clone(),
                        expires: now + self.options.learning_ttl,
                    },
                );
            }
        }
        if let Some(store) = &self.learning_db {
            if let Ok(store) = store.lock() {
                let _ = store.import_all(export);
            }
        }
    }
    /// Execute an HTTP fetch using a browser `SessionHandoff` and record handoff
    /// success/failure in per-domain tier learning (§5.4 + §4.3).
    pub async fn fetch_with_handoff(
        &self,
        mut request: HttpRequest,
        handoff: &SessionHandoff,
    ) -> Result<FetchResponse, FetchError> {
        let _ = handoff.apply_to_http_request(&mut request);
        let url = request.url.clone();
        match self.fetch(request, FetchTier::Http).await {
            Ok(resp) if resp.success() => {
                self.record_handoff_outcome(&url, true).await;
                Ok(resp)
            }
            Ok(resp) => {
                self.record_handoff_outcome(&url, false).await;
                Ok(resp)
            }
            Err(err) => {
                self.record_handoff_outcome(&url, false).await;
                Err(err)
            }
        }
    }
    pub async fn import_learning_json(&self, json: &str) -> Result<usize, String> {
        let parsed: LearnedExport =
            serde_json::from_str(json).map_err(|e| format!("parsing learning export: {e}"))?;
        let count = parsed.domains.len();
        self.import_learning(&parsed).await;
        Ok(count)
    }
    pub async fn fetch(
        &self,
        request: HttpRequest,
        tier: FetchTier,
    ) -> Result<FetchResponse, FetchError> {
        let _ = domain(&request.url)?;
        if tier != FetchTier::Auto {
            return self.attempt(&request, tier, &mut false).await;
        }
        let learned = self.learned_tier(&request.url).await;
        let (start, hedge) = match learned {
            Some(tier) => (tier, HedgeMode::Disabled),
            None => (FetchTier::Http, HedgeMode::Delayed),
        };
        self.fetch_auto(request, start, hedge).await
    }

    /// The automatic ladder from `start` rather than from the tier this
    /// fetcher learned, for a caller that keeps its own routes (the daemon).
    /// `start` is where the ladder begins, not the only tier it may use.
    pub async fn fetch_from(
        &self,
        request: HttpRequest,
        start: FetchTier,
    ) -> Result<FetchResponse, FetchError> {
        self.fetch_from_with_hedge(request, start, HedgeMode::Disabled)
            .await
    }

    /// [`Self::fetch_from`] with an explicit HTTP + primary-browser hedging
    /// policy (#93). Used by the daemon to overlap HTTP and Obscura during a
    /// D-050 reprobe of a learned browser host.
    pub async fn fetch_from_with_hedge(
        &self,
        request: HttpRequest,
        start: FetchTier,
        hedge: HedgeMode,
    ) -> Result<FetchResponse, FetchError> {
        let _ = domain(&request.url)?;
        if start == FetchTier::Auto {
            return self.fetch(request, FetchTier::Auto).await;
        }
        self.fetch_auto(request, start, hedge).await
    }

    async fn fetch_auto(
        &self,
        request: HttpRequest,
        mut initial: FetchTier,
        hedge: HedgeMode,
    ) -> Result<FetchResponse, FetchError> {
        // Only a Cloudflare host is ever learned on the headed tier (D-044);
        // without this a ladder that starts there would skip it.
        let mut cloudflare = initial == FetchTier::Headed;
        // A host whose challenge Chrome already cleared is read over HTTP with
        // that clearance first (D-049). When that is not the page, the plain
        // HTTP tier would only be challenged: the ladder starts at the browser.
        match self.replay_clearance(&request).await {
            Some(Replay::Page(response)) => return Ok(*response),
            Some(Replay::NeedsBrowser) => {
                cloudflare = true;
                if initial == FetchTier::Http {
                    initial = FetchTier::Browser;
                }
            }
            None => {}
        }
        let mut first_error = None;
        // Failures of the tiers after the first error, reported with it: a
        // browser that cannot start must not hide behind the HTTP refusal.
        let mut later_errors: Vec<String> = Vec::new();
        // The most complete thin page seen so far. A page with less visible
        // text than [`MIN_USEFUL_TEXT`] is escalated rather than returned (a
        // JavaScript shell keeps its navigation text), but it still beats an
        // error when no later tier does better.
        let mut best_thin: Option<(usize, FetchResponse, FetchTier, u64)> = None;

        // Speculatively overlap HTTP and the primary (Obscura) browser when
        // eligible (#93). Chrome is never launched during a hedge (D-041).
        let hedge_delay = match hedge {
            HedgeMode::Disabled => None,
            HedgeMode::Immediate => Some(Duration::ZERO),
            HedgeMode::Delayed => self.options.hedge_delay,
        };
        let candidates: &[FetchTier] = if initial == FetchTier::Http
            && hedge_delay.is_some()
            && self.options.detect_blocks
            && self.options.max_concurrent_hedges > 0
            && request.method == "GET"
            && request.body.is_none()
            && !cloudflare
            && self
                .browser
                .as_ref()
                .is_some_and(|browser| !browser.is_known_cloudflare(&request.url))
        {
            match self
                .hedge_http_and_primary(
                    &request,
                    hedge_delay.expect("checked is_some"),
                    &mut cloudflare,
                    &mut first_error,
                    &mut later_errors,
                    &mut best_thin,
                )
                .await
            {
                HedgeOutcome::Done(result) => return result,
                HedgeOutcome::Continue(remaining) => remaining,
            }
        } else {
            match initial {
                FetchTier::Http => &[FetchTier::Http, FetchTier::Browser, FetchTier::Headed][..],
                FetchTier::Browser => &[FetchTier::Browser, FetchTier::Headed][..],
                FetchTier::Headed => &[FetchTier::Headed][..],
                FetchTier::Auto => unreachable!(),
            }
        };
        // `cloudflare` is set when a tier (or the clearance replay) answered
        // with a Cloudflare challenge: the browser tier then goes straight to
        // the engine that can clear it (D-041).
        for &choice in candidates {
            if choice != FetchTier::Http && self.browser.is_none() {
                break;
            }
            // A headed window is Chrome's last try at a Cloudflare challenge
            // (D-041, D-044). Any other failure, or a thin page already in
            // hand, is not worth opening a window for.
            if choice == FetchTier::Headed && (!cloudflare || best_thin.is_some()) {
                break;
            }
            let started = Instant::now();
            match self.attempt(&request, choice, &mut cloudflare).await {
                Ok(response) => {
                    // HEAD carries no body by definition, so a 2xx answer is
                    // usable without a content check.
                    if request.method == "HEAD" {
                        if (200..300).contains(&response.status) {
                            let ms = started.elapsed().as_millis() as u64;
                            self.record_outcome(&request.url, choice, true, ms).await;
                        }
                        return Ok(response);
                    }
                    let Some(error) = content_defect(
                        response.status,
                        &response.headers,
                        &response.body,
                        response.tier,
                        &response.final_url,
                    ) else {
                        let ms = started.elapsed().as_millis() as u64;
                        let content = content_text_len(&response.body);
                        let thin = (200..300).contains(&response.status)
                            && self.options.detect_blocks
                            && content.is_some_and(|visible| visible < MIN_USEFUL_TEXT);
                        // Only a thin HTTP page that runs scripts is rendered: a
                        // short static page is what the page is, a thin browser
                        // page too, and no headed window is opened for either.
                        if thin
                            && choice == FetchTier::Http
                            && self.browser.is_some()
                            && content::has_executable_script(&String::from_utf8_lossy(
                                &response.body,
                            ))
                        {
                            let visible = content.unwrap_or_default();
                            if best_thin.as_ref().is_none_or(|(seen, ..)| visible > *seen) {
                                best_thin = Some((visible, response, choice, ms));
                            }
                            continue;
                        }
                        if thin {
                            let visible = content.unwrap_or_default();
                            if let Some((seen, earlier, tier, earlier_ms)) = best_thin.take() {
                                if seen > visible {
                                    self.record_outcome(&request.url, tier, true, earlier_ms)
                                        .await;
                                    return Ok(earlier);
                                }
                            }
                        }
                        if (200..300).contains(&response.status) {
                            self.record_outcome(&request.url, choice, true, ms).await;
                        }
                        return Ok(response);
                    };
                    // A definitive non-2xx answer is not a success, but it is
                    // still the answer: callers (robots.txt, a 404 page) need
                    // the status rather than a transport error.
                    if !(200..300).contains(&response.status)
                        && error.kind != FetchErrorKind::Blocked
                    {
                        return Ok(best_thin.map_or(response, |(_, thin, ..)| thin));
                    }
                    // A refusal stays a failure, but the next tier may still
                    // serve the page. `detect_blocks=false` keeps the old
                    // "return the refusal without escalating" contract.
                    if error.kind == FetchErrorKind::Blocked && !self.options.detect_blocks {
                        return Ok(response);
                    }
                    if !escalatable(error.kind, self.options.detect_blocks) {
                        return best_thin.map(|(_, thin, ..)| thin).ok_or(error);
                    }
                    let ms = started.elapsed().as_millis() as u64;
                    self.record_outcome(&request.url, choice, false, ms).await;
                    note_failure(&mut first_error, &mut later_errors, choice, error);
                }
                Err(err) => {
                    if !escalatable(err.kind, self.options.detect_blocks) {
                        return best_thin.map(|(_, thin, ..)| thin).ok_or(err);
                    }
                    let ms = started.elapsed().as_millis() as u64;
                    self.record_outcome(&request.url, choice, false, ms).await;
                    note_failure(&mut first_error, &mut later_errors, choice, err);
                }
            }
        }
        if let Some((_, response, tier, ms)) = best_thin {
            // No later tier produced more; the thin page is still the answer.
            self.record_outcome(&request.url, tier, true, ms).await;
            return Ok(response);
        }
        if let Some(error) = first_error.as_mut() {
            if !later_errors.is_empty() {
                error.message = format!("{}; then {}", error.message, later_errors.join("; "));
            }
        }
        Err(first_error.unwrap_or(FetchError {
            kind: FetchErrorKind::BrowserUnavailable,
            message: "no acquisition backend available".into(),
            hint: "configure a browser backend".into(),
            status: None,
        }))
    }
    /// The page over HTTP with a kept Cloudflare clearance, when one applies
    /// (`None` when none does). A challenge, a refusal or a transport error
    /// drops the clearance. A page the browser rendered more of keeps it: the
    /// clearance worked, the page needs the browser.
    async fn replay_clearance(&self, request: &HttpRequest) -> Option<Replay> {
        let (prepared, rendered_text) = self
            .clearances
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .prepare(request)?;
        let (outcome, accepted) = match self.http.request(prepared).await {
            Ok(response) => {
                let response = FetchResponse::from(response);
                let defect = content_defect(
                    response.status,
                    &response.headers,
                    &response.body,
                    response.tier,
                    &response.final_url,
                );
                let two_xx = (200..300).contains(&response.status);
                if cloudflare_challenge(&response.headers, &response.body) {
                    (Replay::NeedsBrowser, false)
                } else if let Some(defect) = defect {
                    if !two_xx && defect.kind != FetchErrorKind::Blocked {
                        // A definitive answer (a 404) is the answer, as on
                        // the ladder.
                        (Replay::Page(Box::new(response)), true)
                    } else {
                        (Replay::NeedsBrowser, two_xx)
                    }
                } else if thinner_than_rendered(&response.body, rendered_text) {
                    (Replay::NeedsBrowser, true)
                } else {
                    (Replay::Page(Box::new(response)), true)
                }
            }
            Err(_) => (Replay::NeedsBrowser, false),
        };
        let mut clearances = self
            .clearances
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if accepted {
            clearances.confirm(&request.url);
        } else {
            clearances.refuse(&request.url);
        }
        Some(outcome)
    }

    /// Speculatively overlap HTTP and the primary (Obscura) browser (#93).
    ///
    /// Never launches the Cloudflare fallback engine (Chrome, D-041) and never
    /// returns a thin page or challenge screen early just because one leg
    /// finished first. Concurrency is bounded by [`Self::hedge_permits`]; when
    /// all permits are busy, the request falls back to serial HTTP -> Browser.
    async fn hedge_http_and_primary(
        &self,
        request: &HttpRequest,
        delay: Duration,
        cloudflare: &mut bool,
        first_error: &mut Option<FetchError>,
        later_errors: &mut Vec<String>,
        best_thin: &mut Option<(usize, FetchResponse, FetchTier, u64)>,
    ) -> HedgeOutcome {
        let Some(browser) = self.browser.as_ref() else {
            return HedgeOutcome::Continue(&[FetchTier::Http][..]);
        };
        let http_started = Instant::now();
        let http_fut = self.attempt_raw(request, FetchTier::Http, false, false);
        tokio::pin!(http_fut);

        // Delayed hedge: let fast HTTP requests finish before touching Obscura.
        if !delay.is_zero() {
            let early_http = tokio::select! {
                biased;
                res = &mut http_fut => Some(res),
                _ = tokio::time::sleep(delay) => None,
            };
            if let Some((res, saw_cf)) = early_http {
                let leg = classify_leg(
                    res,
                    saw_cf,
                    &request.method,
                    self.options.detect_blocks,
                    http_started.elapsed().as_millis() as u64,
                );
                return self
                    .finish_http_only(
                        request,
                        leg,
                        cloudflare,
                        first_error,
                        later_errors,
                        best_thin,
                    )
                    .await;
            }
        }

        // Enforce the global speculative hedge concurrency limit without
        // queueing: if permits are exhausted, finish HTTP serially.
        let Ok(_permit) = self.hedge_permits.try_acquire() else {
            let (res, saw_cf) = http_fut.await;
            let leg = classify_leg(
                res,
                saw_cf,
                &request.method,
                self.options.detect_blocks,
                http_started.elapsed().as_millis() as u64,
            );
            return self
                .finish_http_only(
                    request,
                    leg,
                    cloudflare,
                    first_error,
                    later_errors,
                    best_thin,
                )
                .await;
        };

        let browser_started = Instant::now();
        let browser_fut = self.attempt_raw(request, FetchTier::Browser, false, true);
        tokio::pin!(browser_fut);

        enum FirstDone {
            Http(Result<FetchResponse, FetchError>, bool),
            Browser(Result<FetchResponse, FetchError>, bool),
        }
        let first = tokio::select! {
            (res, cf) = &mut http_fut => FirstDone::Http(res, cf),
            (res, cf) = &mut browser_fut => FirstDone::Browser(res, cf),
        };

        match first {
            FirstDone::Http(res, saw_cf) => {
                let http_leg = classify_leg(
                    res,
                    saw_cf,
                    &request.method,
                    self.options.detect_blocks,
                    http_started.elapsed().as_millis() as u64,
                );
                match http_leg {
                    Leg::Usable {
                        response,
                        ms,
                        record_success,
                    } => {
                        if record_success {
                            self.record_outcome(&request.url, FetchTier::Http, true, ms)
                                .await;
                        }
                        return HedgeOutcome::Done(Ok(response));
                    }
                    Leg::DefinitiveStatus { response } => {
                        return HedgeOutcome::Done(Ok(response));
                    }
                    Leg::Terminal { error } => {
                        return HedgeOutcome::Done(Err(error));
                    }
                    Leg::Failed {
                        error,
                        ms,
                        cloudflare: cf,
                    } => {
                        self.record_outcome(&request.url, FetchTier::Http, false, ms)
                            .await;
                        note_failure(first_error, later_errors, FetchTier::Http, error);
                        if cf {
                            *cloudflare = true;
                            // HTTP already saw a Cloudflare challenge and a
                            // dedicated Cloudflare engine (Chrome) exists:
                            // cancel Obscura immediately and go straight to it.
                            if browser.has_cloudflare_fallback() {
                                return HedgeOutcome::Continue(
                                    &[FetchTier::Browser, FetchTier::Headed][..],
                                );
                            }
                        }
                    }
                    Leg::Thin {
                        visible,
                        response,
                        ms,
                    } => {
                        if best_thin.as_ref().is_none_or(|(seen, ..)| visible > *seen) {
                            *best_thin = Some((visible, response, FetchTier::Http, ms));
                        }
                    }
                }
                let (b_res, b_cf) = browser_fut.await;
                let browser_leg = classify_leg(
                    b_res,
                    b_cf,
                    &request.method,
                    self.options.detect_blocks,
                    browser_started.elapsed().as_millis() as u64,
                );
                self.finish_browser_leg(
                    request,
                    browser_leg,
                    browser.has_cloudflare_fallback(),
                    cloudflare,
                    first_error,
                    later_errors,
                    best_thin,
                )
                .await
            }
            FirstDone::Browser(b_res, b_cf) => {
                let browser_leg = classify_leg(
                    b_res,
                    b_cf,
                    &request.method,
                    self.options.detect_blocks,
                    browser_started.elapsed().as_millis() as u64,
                );
                // Only a genuinely usable, non-thin browser response may short-
                // circuit the still-running HTTP request; thin pages, errors
                // and challenges must wait for HTTP so we never return a fake
                // success or miss a clean HTTP response.
                if let Leg::Usable {
                    response,
                    ms,
                    record_success,
                } = browser_leg
                {
                    if record_success {
                        self.record_outcome(&request.url, FetchTier::Browser, true, ms)
                            .await;
                    }
                    return HedgeOutcome::Done(Ok(response));
                }

                let (h_res, h_cf) = http_fut.await;
                let http_leg = classify_leg(
                    h_res,
                    h_cf,
                    &request.method,
                    self.options.detect_blocks,
                    http_started.elapsed().as_millis() as u64,
                );
                match http_leg {
                    Leg::Usable {
                        response,
                        ms,
                        record_success,
                    } => {
                        if record_success {
                            self.record_outcome(&request.url, FetchTier::Http, true, ms)
                                .await;
                        }
                        return HedgeOutcome::Done(Ok(response));
                    }
                    Leg::DefinitiveStatus { response } => {
                        return HedgeOutcome::Done(Ok(response));
                    }
                    Leg::Terminal { error } => {
                        return HedgeOutcome::Done(Err(error));
                    }
                    Leg::Failed {
                        error,
                        ms,
                        cloudflare: cf,
                    } => {
                        self.record_outcome(&request.url, FetchTier::Http, false, ms)
                            .await;
                        note_failure(first_error, later_errors, FetchTier::Http, error);
                        *cloudflare |= cf;
                    }
                    Leg::Thin {
                        visible,
                        response,
                        ms,
                    } => {
                        if best_thin.as_ref().is_none_or(|(seen, ..)| visible > *seen) {
                            *best_thin = Some((visible, response, FetchTier::Http, ms));
                        }
                    }
                }
                self.finish_browser_leg(
                    request,
                    browser_leg,
                    browser.has_cloudflare_fallback(),
                    cloudflare,
                    first_error,
                    later_errors,
                    best_thin,
                )
                .await
            }
        }
    }

    async fn finish_http_only(
        &self,
        request: &HttpRequest,
        leg: Leg,
        cloudflare: &mut bool,
        first_error: &mut Option<FetchError>,
        later_errors: &mut Vec<String>,
        best_thin: &mut Option<(usize, FetchResponse, FetchTier, u64)>,
    ) -> HedgeOutcome {
        match leg {
            Leg::Usable {
                response,
                ms,
                record_success,
            } => {
                if record_success {
                    self.record_outcome(&request.url, FetchTier::Http, true, ms)
                        .await;
                }
                HedgeOutcome::Done(Ok(response))
            }
            Leg::DefinitiveStatus { response } => HedgeOutcome::Done(Ok(response)),
            Leg::Terminal { error } => HedgeOutcome::Done(Err(error)),
            Leg::Thin {
                visible,
                response,
                ms,
            } => {
                if best_thin.as_ref().is_none_or(|(seen, ..)| visible > *seen) {
                    *best_thin = Some((visible, response, FetchTier::Http, ms));
                }
                HedgeOutcome::Continue(&[FetchTier::Browser, FetchTier::Headed][..])
            }
            Leg::Failed {
                error,
                ms,
                cloudflare: cf,
            } => {
                self.record_outcome(&request.url, FetchTier::Http, false, ms)
                    .await;
                note_failure(first_error, later_errors, FetchTier::Http, error);
                *cloudflare |= cf;
                HedgeOutcome::Continue(&[FetchTier::Browser, FetchTier::Headed][..])
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_browser_leg(
        &self,
        request: &HttpRequest,
        leg: Leg,
        has_cf_fallback: bool,
        cloudflare: &mut bool,
        first_error: &mut Option<FetchError>,
        later_errors: &mut Vec<String>,
        best_thin: &mut Option<(usize, FetchResponse, FetchTier, u64)>,
    ) -> HedgeOutcome {
        match leg {
            Leg::Usable {
                response,
                ms,
                record_success,
            } => {
                if record_success {
                    self.record_outcome(&request.url, FetchTier::Browser, true, ms)
                        .await;
                }
                HedgeOutcome::Done(Ok(response))
            }
            Leg::Thin {
                visible,
                response,
                ms,
            } => {
                if let Some((seen, earlier, tier, earlier_ms)) = best_thin.take() {
                    if seen > visible {
                        self.record_outcome(&request.url, tier, true, earlier_ms)
                            .await;
                        return HedgeOutcome::Done(Ok(earlier));
                    }
                }
                if *cloudflare && has_cf_fallback {
                    *best_thin = Some((visible, response, FetchTier::Browser, ms));
                    return HedgeOutcome::Continue(&[FetchTier::Browser, FetchTier::Headed][..]);
                }
                self.record_outcome(&request.url, FetchTier::Browser, true, ms)
                    .await;
                HedgeOutcome::Done(Ok(response))
            }
            Leg::DefinitiveStatus { response } => {
                HedgeOutcome::Done(Ok(best_thin.take().map_or(response, |(_, thin, ..)| thin)))
            }
            Leg::Terminal { error } => {
                HedgeOutcome::Done(best_thin.take().map(|(_, thin, ..)| thin).ok_or(error))
            }
            Leg::Failed {
                error,
                ms,
                cloudflare: cf,
            } => {
                self.record_outcome(&request.url, FetchTier::Browser, false, ms)
                    .await;
                note_failure(first_error, later_errors, FetchTier::Browser, error);
                *cloudflare |= cf;
                if *cloudflare && has_cf_fallback {
                    HedgeOutcome::Continue(&[FetchTier::Browser, FetchTier::Headed][..])
                } else {
                    HedgeOutcome::Continue(&[FetchTier::Headed][..])
                }
            }
        }
    }

    /// One tier's attempt. `cloudflare` carries what earlier tiers saw: when
    /// set, the browser is asked through [`BrowserBackend::fetch_cloudflare`];
    /// when this tier's own answer is a Cloudflare challenge, it is set for the
    /// tiers after it.
    async fn attempt(
        &self,
        req: &HttpRequest,
        tier: FetchTier,
        cloudflare: &mut bool,
    ) -> Result<FetchResponse, FetchError> {
        let (result, saw_cf) = self.attempt_raw(req, tier, *cloudflare, false).await;
        if saw_cf {
            *cloudflare = true;
        }
        result
    }

    async fn attempt_raw(
        &self,
        req: &HttpRequest,
        tier: FetchTier,
        use_cloudflare: bool,
        primary_only: bool,
    ) -> (Result<FetchResponse, FetchError>, bool) {
        let fetched: Result<FetchResponse, FetchError> = match tier {
            FetchTier::Http => self
                .http
                .request(req.clone())
                .await
                .map(FetchResponse::from)
                .map_err(FetchError::from),
            FetchTier::Browser | FetchTier::Headed => {
                if req.method != "GET" || req.body.is_some() {
                    return (
                        Err(FetchError {
                            kind: FetchErrorKind::InvalidRequest,
                            message: "browser tier only supports GET requests".into(),
                            hint: "use HTTP for POST or PUT".into(),
                            status: None,
                        }),
                        false,
                    );
                }
                let Some(browser) = self.browser.as_ref() else {
                    return (
                        Err(FetchError {
                            kind: FetchErrorKind::BrowserUnavailable,
                            message: "browser backend not configured".into(),
                            hint: "install and configure browser support".into(),
                            status: None,
                        }),
                        false,
                    );
                };
                let headed = tier == FetchTier::Headed;
                let res = if primary_only {
                    browser.fetch_primary(&req.url, headed).await
                } else if use_cloudflare {
                    browser.fetch_cloudflare(&req.url, headed).await
                } else {
                    browser.fetch(&req.url, headed).await
                };
                res.map(|mut result| {
                    result.tier = tier;
                    result
                })
            }
            FetchTier::Auto => unreachable!(),
        };
        let mut response = match fetched {
            Ok(response) => response,
            Err(error) => return (Err(error), false),
        };
        // The clearance stays with the fetcher, whatever the page (D-049).
        let clearance = response.clearance.take();
        let saw_cf = cloudflare_challenge(&response.headers, &response.body);
        if !saw_cf {
            if let Some(clearance) = clearance {
                if (200..300).contains(&response.status) {
                    let rendered = content_text_len(&response.body).unwrap_or_default();
                    self.clearances
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .store(clearance, &req.url, rendered);
                }
            }
        }
        // A HEAD response has no body by definition; every other 2xx candidate
        // must carry content the caller can actually use.
        if req.method != "HEAD" && (200..300).contains(&response.status) {
            if let Some(error) = content_defect(
                response.status,
                &response.headers,
                &response.body,
                response.tier,
                &response.final_url,
            ) {
                return (Err(error), saw_cf);
            }
        }
        (Ok(response), saw_cf)
    }
}

enum HedgeOutcome {
    Done(Result<FetchResponse, FetchError>),
    Continue(&'static [FetchTier]),
}

enum Leg {
    Usable {
        response: FetchResponse,
        ms: u64,
        record_success: bool,
    },
    Thin {
        visible: usize,
        response: FetchResponse,
        ms: u64,
    },
    DefinitiveStatus {
        response: FetchResponse,
    },
    Failed {
        error: FetchError,
        ms: u64,
        cloudflare: bool,
    },
    Terminal {
        error: FetchError,
    },
}

fn classify_leg(
    outcome: Result<FetchResponse, FetchError>,
    saw_cf: bool,
    method: &str,
    detect_blocks: bool,
    ms: u64,
) -> Leg {
    match outcome {
        Ok(response) => {
            if method == "HEAD" {
                let record_success = (200..300).contains(&response.status);
                return Leg::Usable {
                    response,
                    ms,
                    record_success,
                };
            }
            if let Some(error) = content_defect(
                response.status,
                &response.headers,
                &response.body,
                response.tier,
                &response.final_url,
            ) {
                if !(200..300).contains(&response.status) && error.kind != FetchErrorKind::Blocked {
                    return Leg::DefinitiveStatus { response };
                }
                if error.kind == FetchErrorKind::Blocked && !detect_blocks {
                    return Leg::Usable {
                        response,
                        ms,
                        record_success: false,
                    };
                }
                if !escalatable(error.kind, detect_blocks) {
                    return Leg::Terminal { error };
                }
                return Leg::Failed {
                    error,
                    ms,
                    cloudflare: saw_cf,
                };
            }
            let two_xx = (200..300).contains(&response.status);
            let content = content_text_len(&response.body);
            let thin = two_xx
                && detect_blocks
                && content.is_some_and(|visible| visible < MIN_USEFUL_TEXT);
            if thin && content::has_executable_script(&String::from_utf8_lossy(&response.body)) {
                return Leg::Thin {
                    visible: content.unwrap_or_default(),
                    response,
                    ms,
                };
            }
            Leg::Usable {
                response,
                ms,
                record_success: two_xx,
            }
        }
        Err(error) => {
            if !escalatable(error.kind, detect_blocks) {
                Leg::Terminal { error }
            } else {
                Leg::Failed {
                    error,
                    ms,
                    cloudflare: saw_cf,
                }
            }
        }
    }
}

/// Keep the first failure as the typed answer and describe the later ones.
fn note_failure(
    first: &mut Option<FetchError>,
    later: &mut Vec<String>,
    tier: FetchTier,
    error: FetchError,
) {
    if first.is_none() {
        *first = Some(error);
    } else {
        let tier = serde_json::to_value(tier)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "tier".into());
        later.push(format!(
            "{tier} tier failed ({}): {}",
            error.kind.as_str(),
            error.message
        ));
    }
}

fn escalatable(kind: FetchErrorKind, detect_blocks: bool) -> bool {
    match kind {
        FetchErrorKind::Blocked => detect_blocks,
        FetchErrorKind::Timeout
        | FetchErrorKind::Dns
        | FetchErrorKind::Proxy
        | FetchErrorKind::Transport
        | FetchErrorKind::Browser
        | FetchErrorKind::BrowserUnavailable
        | FetchErrorKind::Empty
        | FetchErrorKind::NeedsRendering
        | FetchErrorKind::DecodeFailed => true,
        _ => false,
    }
}

/// Why a [`BrowserLadder`] left its first browser.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackReason {
    /// The page was an interstitial, a 403/429 refusal, or a CAPTCHA.
    Blocked,
    /// The document rendered less than a usable article (JavaScript shell).
    ThinContent,
    /// The primary browser did not answer within its budget.
    Timeout,
    /// Any other browser or transport failure.
    Error,
    /// The primary browser could not be started at all.
    Unavailable,
}

impl FallbackReason {
    /// The word this reason carries in a `protocol` note.
    pub fn label(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::ThinContent => "thin_content",
            Self::Timeout => "timeout",
            Self::Error => "error",
            Self::Unavailable => "unavailable",
        }
    }
}

/// The engine switch a [`BrowserLadder`] recorded on a response.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct FallbackNote {
    /// Engine that produced the returned page.
    pub browser: String,
    pub reason: FallbackReason,
    /// Status the primary engine reported, when it produced a page at all.
    pub primary_status: Option<u16>,
}

/// Marker that separates the fallback note from the transport name in
/// [`FetchResponse::protocol`]. The response shape is shared with callers that
/// build it literally, so the note travels in the existing transport field
/// rather than a new member nobody can see.
pub const FALLBACK_PROTOCOL_KEY: &str = "fallback=";

impl FallbackNote {
    /// Read the note back out of a response's `protocol` value.
    pub fn from_protocol(protocol: &str) -> Option<Self> {
        let mut browser = None;
        let mut reason = None;
        let mut primary_status = None;
        for part in protocol.split("; ") {
            let Some((key, value)) = part.split_once('=') else {
                continue;
            };
            match key {
                "fallback" => browser = Some(value.to_owned()),
                "reason" => {
                    reason = Some(match value {
                        "blocked" => FallbackReason::Blocked,
                        "thin_content" => FallbackReason::ThinContent,
                        "timeout" => FallbackReason::Timeout,
                        "unavailable" => FallbackReason::Unavailable,
                        _ => FallbackReason::Error,
                    })
                }
                "status" => primary_status = value.parse::<u16>().ok(),
                _ => {}
            }
        }
        Some(Self {
            browser: browser?,
            reason: reason?,
            primary_status,
        })
    }

    /// Render this note into a `protocol` value, keeping the transport name in
    /// `base` (e.g. `CDP`) when there is one. Callers that own the browser
    /// themselves — the MCP executor — record a switch in the same field the
    /// CLI receipt prints.
    pub fn to_protocol(&self, base: Option<&str>) -> String {
        self.render(base)
    }

    fn render(&self, base: Option<&str>) -> String {
        let mut value = match base {
            Some(base) if !base.is_empty() => base.to_owned(),
            _ => "CDP".to_owned(),
        };
        value.push_str("; fallback=");
        value.push_str(&self.browser);
        value.push_str("; reason=");
        value.push_str(self.reason.label());
        if let Some(status) = self.primary_status {
            value.push_str("; status=");
            value.push_str(&status.to_string());
        }
        value
    }
}

/// The recorded engine switch of a response, when a ladder served it.
pub fn fallback_note(response: &FetchResponse) -> Option<FallbackNote> {
    let protocol = response.protocol.as_deref()?;
    FallbackNote::from_protocol(protocol)
}

/// Whether a captured page is worth a second engine, and why.
///
/// This is the rule [`BrowserLadder`] applies, exposed for callers that own the
/// browser session themselves (the MCP executor navigates one long-lived page
/// and cannot hand the ladder a [`BrowserBackend`]). Only a Cloudflare
/// challenge escalates, as [`FallbackReason::Blocked`] (D-041): Chrome is the
/// engine for Cloudflare, and every other page stays on the primary. The
/// status is kept in the signature for the callers; a bare 403 is not a
/// Cloudflare challenge.
pub fn ladder_page_reason(_status: u16, body: &[u8]) -> Option<FallbackReason> {
    is_challenge(body).then_some(FallbackReason::Blocked)
}

/// Whether a response is a Cloudflare challenge: the interstitial's own
/// markers, or Cloudflare's `cf-mitigated: challenge` header (D-041).
pub fn cloudflare_challenge(headers: &[(String, String)], body: &[u8]) -> bool {
    headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("cf-mitigated") && value.trim().eq_ignore_ascii_case("challenge")
    }) || is_challenge(body)
}

/// Whether the second engine's page should replace the primary's: it is a
/// usable page, it got past a refusal the primary's page still shows, or it
/// carries more of the document than the primary's did. A cleared challenge
/// wins even when the page behind it is short: the interstitial often has
/// more text than that page, and keeping it returned the challenge's 403
/// (D-045).
pub fn ladder_page_improves(fallback: (u16, &[u8]), primary: (u16, &[u8])) -> bool {
    usable_page(fallback.0, fallback.1)
        || (blocked_page(primary.0, primary.1) && !blocked_page(fallback.0, fallback.1))
        || visible_text_len(fallback.1).unwrap_or_default()
            > visible_text_len(primary.1).unwrap_or_default()
}

/// Two browsers in priority order, used as a single [`BrowserBackend`].
///
/// The primary is asked first. The secondary is the Cloudflare engine (D-041):
/// it is asked once when the primary answers with a Cloudflare challenge or
/// cannot start, and its result is kept when it is at least as usable. A host
/// seen behind Cloudflare is remembered, and its later pages go to the
/// secondary directly. The switch is recorded on the response `protocol`
/// ([`FALLBACK_PROTOCOL_KEY`]) so a caller can tell that the configured default
/// browser did not produce the page. When the secondary is absent from the
/// deployment, nothing changes: the primary's typed error is returned as it was.
pub struct BrowserLadder {
    primary: Arc<dyn BrowserBackend>,
    secondary: Arc<dyn BrowserBackend>,
    primary_name: String,
    secondary_name: String,
    /// Hosts seen behind Cloudflare, with when they were last seen.
    cloudflare_hosts: std::sync::Mutex<HashMap<String, Instant>>,
}

/// How long a host stays on the Cloudflare engine after its last challenge.
const CLOUDFLARE_HOST_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// Bound on remembered Cloudflare hosts; the oldest is forgotten first.
const MAX_CLOUDFLARE_HOSTS: usize = 4096;

impl BrowserLadder {
    /// Wrap a primary and a fallback backend under the labels used in the note.
    pub fn with_fallback(
        primary: Arc<dyn BrowserBackend>,
        primary_name: &str,
        secondary: Arc<dyn BrowserBackend>,
        secondary_name: &str,
    ) -> Arc<Self> {
        Arc::new(Self {
            primary,
            secondary,
            primary_name: primary_name.to_owned(),
            secondary_name: secondary_name.to_owned(),
            cloudflare_hosts: std::sync::Mutex::new(HashMap::new()),
        })
    }

    fn remember_cloudflare(&self, url: &str) {
        let Ok(host) = domain(url) else {
            return;
        };
        let mut hosts = self
            .cloudflare_hosts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        hosts.retain(|_, seen| now.duration_since(*seen) < CLOUDFLARE_HOST_TTL);
        if hosts.len() >= MAX_CLOUDFLARE_HOSTS && !hosts.contains_key(&host) {
            if let Some(oldest) = hosts
                .iter()
                .min_by_key(|(_, seen)| **seen)
                .map(|(host, _)| host.clone())
            {
                hosts.remove(&oldest);
            }
        }
        hosts.insert(host, now);
    }

    fn known_cloudflare(&self, url: &str) -> bool {
        let Ok(host) = domain(url) else {
            return false;
        };
        self.cloudflare_hosts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&host)
            .is_some_and(|seen| seen.elapsed() < CLOUDFLARE_HOST_TTL)
    }

    /// Fetch on the Cloudflare engine. If it cannot start, the primary still
    /// answers, so a deployment without Chrome keeps working as before.
    async fn fetch_on_secondary(
        &self,
        url: &str,
        headed: bool,
    ) -> Result<FetchResponse, FetchError> {
        match self.secondary.fetch_cloudflare(url, headed).await {
            Err(error) if error.kind == FetchErrorKind::BrowserUnavailable => {
                self.primary.fetch(url, headed).await
            }
            Ok(mut page) => {
                // The configured default browser did not produce this page.
                let note = self.switch_note(FallbackReason::Blocked, None);
                page.protocol = Some(note.render(page.protocol.as_deref()));
                Ok(page)
            }
            Err(error) => Err(error),
        }
    }

    fn switch_note(&self, reason: FallbackReason, status: Option<u16>) -> FallbackNote {
        FallbackNote {
            browser: self.secondary_name.clone(),
            reason,
            primary_status: status,
        }
    }

    fn describe_primary(&self, reason: FallbackReason) -> String {
        format!(
            "{} after {} {}",
            self.secondary_name,
            self.primary_name,
            reason.label()
        )
    }
}

impl BrowserBackend for BrowserLadder {
    fn fetch_cloudflare<'a>(&'a self, url: &'a str, headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.remember_cloudflare(url);
            self.fetch_on_secondary(url, headed).await
        })
    }

    fn fetch_primary<'a>(&'a self, url: &'a str, headed: bool) -> BrowserFuture<'a> {
        // Strictly primary (Obscura) only; never launches Chrome during a
        // speculative hedge (D-041).
        self.primary.fetch(url, headed)
    }

    fn has_cloudflare_fallback(&self) -> bool {
        true
    }

    fn is_known_cloudflare(&self, url: &str) -> bool {
        self.known_cloudflare(url)
    }

    fn fetch<'a>(&'a self, url: &'a str, headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            if self.known_cloudflare(url) {
                return self.fetch_on_secondary(url, headed).await;
            }
            let primary = self.primary.fetch(url, headed).await;
            let reason = match &primary {
                Ok(response) => ladder_defect(response),
                Err(error) => ladder_error_reason(error.kind),
            };
            let Some(reason) = reason else {
                return primary;
            };
            if reason == FallbackReason::Blocked {
                self.remember_cloudflare(url);
            }
            let primary_status = match &primary {
                Ok(response) => response.status.into(),
                Err(error) => error.status,
            };
            let secondary = self.secondary.fetch(url, headed).await;
            let note = self.switch_note(reason, primary_status);
            match (primary, secondary) {
                // Both answered: keep the fallback when it is usable or simply
                // carries more of the document than the challenged page did.
                (Ok(primary), Ok(mut page)) => {
                    let improved = ladder_page_improves(
                        (page.status, &page.body),
                        (primary.status, &primary.body),
                    );
                    if !improved {
                        return Ok(primary);
                    }
                    page.protocol = Some(note.render(page.protocol.as_deref()));
                    Ok(page)
                }
                // The fallback failed: the primary's answer is still better
                // than an error, and it keeps its challenge status for callers.
                (Ok(primary), Err(_)) => Ok(primary),
                // Only the fallback answered: return its page, marked.
                (Err(_), Ok(mut page)) => {
                    page.protocol = Some(note.render(page.protocol.as_deref()));
                    Ok(page)
                }
                // Neither engine produced a page: report the fallback's typed
                // error, naming the primary failure so the log is not silent.
                (Err(primary_error), Err(mut error)) => {
                    let described = self.describe_primary(reason);
                    error.message = format!(
                        "{} [{}; primary: {}]",
                        error.message, described, primary_error.message
                    );
                    if error.status.is_none() {
                        error.status = primary_error.status;
                    }
                    Err(error)
                }
            }
        })
    }
}

/// The defect that makes a primary browser result worth a second engine: a
/// Cloudflare challenge (D-041).
fn ladder_defect(response: &FetchResponse) -> Option<FallbackReason> {
    cloudflare_challenge(&response.headers, &response.body).then_some(FallbackReason::Blocked)
}

/// A page a caller can work with: not a refusal, and not a JavaScript shell.
fn usable_page(status: u16, body: &[u8]) -> bool {
    !blocked_page(status, body)
        && visible_text_len(body).is_none_or(|visible| visible >= MIN_USEFUL_TEXT)
}

/// A refusal: a 403/429 status or a challenge document.
fn blocked_page(status: u16, body: &[u8]) -> bool {
    status == 403 || status == 429 || is_challenge(body)
}

/// A primary failure worth the second engine: only an engine that cannot
/// start. A timeout or a navigation error stays the primary's answer (D-041).
fn ladder_error_reason(kind: FetchErrorKind) -> Option<FallbackReason> {
    (kind == FetchErrorKind::BrowserUnavailable).then_some(FallbackReason::Unavailable)
}

fn domain(input: &str) -> Result<String, FetchError> {
    let parsed = Url::parse(input).map_err(|_| FetchError {
        kind: FetchErrorKind::InvalidRequest,
        message: "invalid URL".into(),
        hint: "provide an absolute HTTP(S) URL".into(),
        status: None,
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(FetchError {
            kind: FetchErrorKind::InvalidRequest,
            message: "unsupported URL scheme".into(),
            hint: "only HTTP and HTTPS are supported".into(),
            status: None,
        });
    }
    parsed
        .host_str()
        .map(str::to_ascii_lowercase)
        .ok_or(FetchError {
            kind: FetchErrorKind::InvalidRequest,
            message: "missing hostname".into(),
            hint: "provide a URL hostname".into(),
            status: None,
        })
}

/// Minimum visible text an HTML page must carry before the HTTP tier is
/// trusted. A JavaScript shell or an unrecognised interstitial renders far
/// less, so the browser is tried; if the browser also finds little, the HTTP
/// response is still returned rather than turning a usable page into an error.
const MIN_USEFUL_TEXT: usize = 200;

/// What a replay with a Cloudflare clearance gave (D-049).
enum Replay {
    /// The page, to return as it is.
    Page(Box<FetchResponse>),
    /// Not the page; plain HTTP would not get it either.
    NeedsBrowser,
}

/// A replayed page that runs scripts and reads less than [`MIN_USEFUL_TEXT`],
/// or less than the browser read on this same page when that was shorter:
/// rendering filled it, and HTTP cannot stand in for it. The browser's
/// measure is the page's own; another page of the host is judged by the
/// general threshold.
fn thinner_than_rendered(body: &[u8], rendered_text: Option<usize>) -> bool {
    let needed = rendered_text.map_or(MIN_USEFUL_TEXT, |rendered| {
        MIN_USEFUL_TEXT.min(rendered * 9 / 10)
    });
    content_text_len(body).is_some_and(|text| text < needed)
        && content::has_executable_script(&String::from_utf8_lossy(body))
}

/// Visible text length of an HTML body, or `None` when the body is not HTML and
/// must never be judged by length. Script and style bodies are excluded because
/// a JavaScript shell can carry more code than prose.
/// Text of the page a caller would get: the visible text outside navigation,
/// headers, footers and the document head, as the extractor counts it. A JS
/// app's server HTML can carry enough menu and footer text to pass
/// [`MIN_USEFUL_TEXT`] while its content is still a spinner (note.com: 202
/// visible characters, 13 of them outside the page chrome). `None` for
/// non-HTML bodies. A page with plenty of visible text is not parsed.
fn content_text_len(body: &[u8]) -> Option<usize> {
    let visible = visible_text_len(body)?;
    if visible >= MIN_USEFUL_TEXT * 10 {
        return Some(visible);
    }
    let source = String::from_utf8_lossy(body);
    Some(
        rustscrapling_extract::extract(&source, rustscrapling_extract::ExtractOptions::default())
            .map(|page| page.stats.page_chars)
            .unwrap_or(visible),
    )
}

fn visible_text_len(body: &[u8]) -> Option<usize> {
    // Markup is recognised from the head, but the text is counted over the
    // whole document: news and app pages carry more than 64 KiB of inline CSS,
    // JSON and scripts before the first paragraph, and counting only the head
    // called those pages thin and sent them to the browser.
    let head = String::from_utf8_lossy(&body[..body.len().min(65_536)]).to_ascii_lowercase();
    let head = head.as_bytes();
    // Partial documents often omit <html> and <!doctype>, so any tag pair is
    // enough evidence that this is markup rather than JSON or an image.
    let markup = head.windows(5).any(|w| w == b"<html")
        || head.windows(9).any(|w| w == b"<!doctype")
        || head.windows(5).any(|w| w == b"<body")
        || (head.windows(4).any(|w| w == b"<div") && head.windows(5).any(|w| w == b"</div"));
    if !markup {
        return None;
    }
    let lowered = body.to_ascii_lowercase();
    let bytes = lowered.as_slice();
    const SCRIPT: &[u8] = b"<script";
    const SCRIPT_END: &[u8] = b"</script";
    const STYLE: &[u8] = b"<style";
    const STYLE_END: &[u8] = b"</style";
    let mut count = 0usize;
    let mut skipping: u8 = 0;
    let mut index = 0;
    while index < bytes.len() {
        let rest = &bytes[index..];
        if rest.starts_with(SCRIPT) {
            skipping = 2;
            index += SCRIPT.len();
            continue;
        }
        if rest.starts_with(SCRIPT_END) {
            skipping = 0;
            index += SCRIPT_END.len();
            continue;
        }
        if rest.starts_with(STYLE) {
            skipping = 3;
            index += STYLE.len();
            continue;
        }
        if rest.starts_with(STYLE_END) {
            skipping = 0;
            index += STYLE_END.len();
            continue;
        }
        let byte = bytes[index];
        // Inside <script> or <style>, a '<' is code, not a tag opener; letting it
        // reset the state leaked the whole script body into the visible count.
        if skipping == 2 || skipping == 3 {
            index += 1;
            continue;
        }
        if byte == b'<' {
            skipping = 1;
        } else if byte == b'>' {
            skipping = 0;
        } else if skipping == 0 && !byte.is_ascii_whitespace() {
            count += 1;
        }
        index += 1;
    }
    Some(count)
}

fn is_challenge(body: &[u8]) -> bool {
    let prefix = &body[..body.len().min(16384)];
    let page = String::from_utf8_lossy(prefix).to_ascii_lowercase();
    // `/cdn-cgi/challenge-platform/` and `cf-chl-` appear in ordinary pages of
    // Cloudflare-protected sites (Bot Fight Mode's jsd/main.js, an embedded
    // Turnstile form). Only the interstitial's own markers are evidence; the
    // status-based 403/429 check in `blocked()` still covers real refusals.
    (page.contains("<title>just a moment") && page.contains("cloudflare"))
        || (page.contains("<title>attention required") && page.contains("cloudflare"))
        || page.contains("checking your browser before accessing")
        || page.contains("_cf_chl_opt")
        || [
            "ctype: 'non-interactive'",
            "ctype: 'managed'",
            "ctype: 'interactive'",
        ]
        .iter()
        .any(|needle| page.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustscrapling_http::HttpOptions;

    struct Mock {
        calls: Arc<Mutex<Vec<bool>>>,
    }
    impl BrowserBackend for Mock {
        fn fetch<'a>(&'a self, url: &'a str, headed: bool) -> BrowserFuture<'a> {
            Box::pin(async move {
                self.calls.lock().await.push(headed);
                Ok(FetchResponse {
                    status: 200,
                    final_url: url.into(),
                    headers: vec![],
                    body: b"actual content".to_vec(),
                    tier: FetchTier::Browser,
                    protocol: None,
                    clearance: None,
                })
            })
        }
    }

    /// A browser that always answers with one prepared outcome.
    struct Scripted {
        outcome: Result<(u16, Vec<u8>), FetchError>,
        calls: Arc<Mutex<usize>>,
    }
    impl Scripted {
        fn new(outcome: Result<(u16, Vec<u8>), FetchError>) -> Arc<Self> {
            Arc::new(Self {
                outcome,
                calls: Arc::new(Mutex::new(0)),
            })
        }
    }
    impl BrowserBackend for Scripted {
        fn fetch<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
            Box::pin(async move {
                *self.calls.lock().await += 1;
                let (status, body) = self.outcome.clone()?;
                Ok(FetchResponse {
                    status,
                    final_url: url.into(),
                    headers: vec![],
                    body,
                    tier: FetchTier::Browser,
                    protocol: Some("CDP".into()),
                    clearance: None,
                })
            })
        }
    }
    fn article() -> Vec<u8> {
        let prose = "This article explains how a crawler resolves links. ".repeat(20);
        format!("<html><body><article><p>{prose}</p></article></body></html>").into_bytes()
    }
    fn challenge() -> Vec<u8> {
        b"<html><head><title>Just a moment...</title></head><body>\
          <script>window._cf_chl_opt={};</script></body></html>"
            .to_vec()
    }
    fn shell() -> Vec<u8> {
        b"<html><body><div id=app></div><script src=/app.js></script></body></html>".to_vec()
    }
    fn failure(kind: FetchErrorKind) -> FetchError {
        FetchError {
            kind,
            message: format!("{kind:?}").to_lowercase(),
            hint: String::new(),
            status: None,
        }
    }
    #[test]
    fn a_javascript_shell_is_not_usable_content() {
        let response = FetchResponse {
            status: 200,
            final_url: "https://quotes.toscrape.com/js/".into(),
            headers: vec![],
            body: shell(),
            tier: FetchTier::Http,
            protocol: None,
            clearance: None,
        };
        assert_eq!(
            content_defect(
                response.status,
                &response.headers,
                &response.body,
                response.tier,
                &response.final_url
            )
            .map(|error| error.kind),
            Some(FetchErrorKind::NeedsRendering)
        );
    }

    #[test]
    fn a_real_article_is_usable_content() {
        let response = FetchResponse {
            status: 200,
            final_url: "https://example.com/article".into(),
            headers: vec![],
            body: article(),
            tier: FetchTier::Http,
            protocol: None,
            clearance: None,
        };
        assert!(response.success());
    }

    #[test]
    fn a_json_body_is_never_judged_by_length() {
        assert_eq!(visible_text_len(br#"{"total":0,"quotes":[]}"#), None);
    }

    #[test]
    fn block_detector_does_not_confuse_articles_with_challenges() {
        assert!(is_challenge(b"<title>Just a moment</title> Cloudflare"));
        assert!(!is_challenge(b"<article>How CAPTCHA works</article>"));
        // Bot Fight Mode's script and a Turnstile form live on normal pages.
        assert!(!is_challenge(
            b"<html><body><article>Research news</article>\
              <script src=\"/cdn-cgi/challenge-platform/scripts/jsd/main.js\"></script>\
              <script src=\"https://challenges.cloudflare.com/turnstile/v0/api.js\"></script>\
              </body></html>"
        ));
        assert!(is_challenge(
            b"<html><head><title>Just a moment...</title></head><body>\
              <script>window._cf_chl_opt={};</script></body></html>"
        ));
    }
    #[tokio::test]
    async fn explicit_browser_and_learned_auto() {
        let client = HttpClient::new(HttpOptions {
            direct: true,
            ..Default::default()
        })
        .unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let fetcher = Fetcher::new(client, FetchOptions::default()).with_browser(Arc::new(Mock {
            calls: calls.clone(),
        }));
        let req = HttpRequest::get("https://example.com/p");
        assert!(fetcher
            .fetch(req.clone(), FetchTier::Browser)
            .await
            .unwrap()
            .success());
        assert_eq!(fetcher.learned_tier("https://example.com").await, None);
        fetcher
            .remember("https://example.com", FetchTier::Browser)
            .await;
        assert_eq!(
            fetcher.fetch(req, FetchTier::Auto).await.unwrap().tier,
            FetchTier::Browser
        );
        assert_eq!(&*calls.lock().await, &[false, false]);
        let err = fetcher
            .fetch(
                HttpRequest::new("POST", "https://example.com"),
                FetchTier::Browser,
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind, FetchErrorKind::InvalidRequest);
    }
    #[tokio::test]
    async fn learned_tiers_survive_a_restart_through_the_database() {
        let db = std::env::temp_dir().join(format!(
            "rustscrapling-learning-restart-{}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&db);
        let client = || {
            HttpClient::new(HttpOptions {
                direct: true,
                ..Default::default()
            })
            .unwrap()
        };
        let first = Fetcher::new(client(), FetchOptions::default())
            .with_learning_db(&db)
            .unwrap();
        first
            .record_outcome("https://js.example/a", FetchTier::Http, false, 40)
            .await;
        first
            .record_outcome("https://js.example/b", FetchTier::Browser, true, 900)
            .await;
        drop(first);

        let second = Fetcher::new(client(), FetchOptions::default())
            .with_learning_db(&db)
            .unwrap();
        assert_eq!(
            second.learned_tier("https://js.example/c").await,
            Some(FetchTier::Browser)
        );
        let _ = std::fs::remove_file(&db);
    }
    #[tokio::test]
    async fn an_unopenable_learning_database_is_an_error() {
        let client = HttpClient::new(HttpOptions {
            direct: true,
            ..Default::default()
        })
        .unwrap();
        let dir =
            std::env::temp_dir().join(format!("rustscrapling-learning-dir-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // A directory is not a database file.
        assert!(Fetcher::new(client, FetchOptions::default())
            .with_learning_db(&dir)
            .is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[tokio::test]
    async fn expired_learning_is_ignored() {
        let client = HttpClient::new(HttpOptions {
            direct: true,
            ..Default::default()
        })
        .unwrap();
        let fetcher = Fetcher::new(
            client,
            FetchOptions {
                learning_ttl: Duration::ZERO,
                ..Default::default()
            },
        );
        fetcher
            .remember("http://example.com", FetchTier::Headed)
            .await;
        assert_eq!(fetcher.learned_tier("http://EXAMPLE.COM").await, None);
    }

    #[tokio::test]
    async fn a_host_learned_on_the_headed_tier_is_still_fetched_there() {
        let client = HttpClient::new(HttpOptions {
            direct: true,
            ..Default::default()
        })
        .unwrap();
        let chrome = Scripted::new(Ok((200, article())));
        let fetcher = Fetcher::new(client, FetchOptions::default()).with_browser(chrome.clone());
        fetcher
            .remember("https://example.com/", FetchTier::Headed)
            .await;
        let page = fetcher
            .fetch(
                HttpRequest::get("https://example.com/page"),
                FetchTier::Auto,
            )
            .await
            .unwrap();
        assert_eq!(page.tier, FetchTier::Headed);
        assert_eq!(*chrome.calls.lock().await, 1);
    }

    #[tokio::test]
    async fn a_challenged_primary_page_is_refetched_on_the_fallback() {
        let obscura = Scripted::new(Ok((403, challenge())));
        let chrome = Scripted::new(Ok((200, article())));
        let ladder =
            BrowserLadder::with_fallback(obscura.clone(), "obscura", chrome.clone(), "chrome");
        let page = ladder
            .fetch("https://example.com/protected", false)
            .await
            .unwrap();
        assert!(page.success());
        assert_eq!(*obscura.calls.lock().await, 1);
        assert_eq!(*chrome.calls.lock().await, 1);
        let note = fallback_note(&page).expect("the switch must be recorded");
        assert_eq!(note.browser, "chrome");
        assert_eq!(note.reason, FallbackReason::Blocked);
        assert_eq!(note.primary_status, Some(403));
        assert_eq!(
            page.protocol.as_deref(),
            Some("CDP; fallback=chrome; reason=blocked; status=403")
        );
    }

    #[tokio::test]
    async fn a_short_page_behind_a_cleared_challenge_replaces_the_interstitial() {
        // Obscura's interstitial has more visible text than the short page
        // Chrome reaches behind it; the 403 must not win (D-045).
        let interstitial = format!(
            "<html><head><title>Just a moment...</title></head><body><p>{}</p>\
<script>window._cf_chl_opt={{}};</script></body></html>",
            "Verifying you are human. This may take a few seconds. ".repeat(3)
        )
        .into_bytes();
        let cleared = b"<html><body><h1>You bypassed the challenge</h1></body></html>".to_vec();
        let obscura = Scripted::new(Ok((403, interstitial)));
        let chrome = Scripted::new(Ok((200, cleared.clone())));
        let ladder =
            BrowserLadder::with_fallback(obscura.clone(), "obscura", chrome.clone(), "chrome");
        let page = ladder
            .fetch("https://example.com/protected", false)
            .await
            .unwrap();
        assert_eq!(page.status, 200);
        assert_eq!(page.body, cleared);
        assert_eq!(*chrome.calls.lock().await, 1);
    }

    #[tokio::test]
    async fn a_javascript_shell_stays_on_the_primary() {
        let primary = Scripted::new(Ok((200, shell())));
        let fallback = Scripted::new(Ok((200, article())));
        let ladder = BrowserLadder::with_fallback(primary, "obscura", fallback.clone(), "chrome");
        let page = ladder
            .fetch("https://example.com/app", false)
            .await
            .unwrap();
        assert!(fallback_note(&page).is_none());
        assert_eq!(*fallback.calls.lock().await, 0);
    }

    #[tokio::test]
    async fn a_bare_refusal_is_not_sent_to_chrome() {
        let primary = Scripted::new(Ok((403, b"<html><body><p>no</p></body></html>".to_vec())));
        let fallback = Scripted::new(Ok((200, article())));
        let ladder = BrowserLadder::with_fallback(primary, "obscura", fallback.clone(), "chrome");
        let page = ladder.fetch("https://example.com/r", false).await.unwrap();
        assert_eq!(page.status, 403);
        assert_eq!(*fallback.calls.lock().await, 0);
    }

    #[tokio::test]
    async fn a_cloudflare_host_goes_straight_to_chrome_after_its_first_challenge() {
        let obscura = Scripted::new(Ok((403, challenge())));
        let chrome = Scripted::new(Ok((200, article())));
        let ladder =
            BrowserLadder::with_fallback(obscura.clone(), "obscura", chrome.clone(), "chrome");
        ladder.fetch("https://cf.example/a", false).await.unwrap();
        let page = ladder.fetch("https://CF.example/b", false).await.unwrap();
        assert!(page.success());
        assert_eq!(
            *obscura.calls.lock().await,
            1,
            "the second page skips Obscura"
        );
        assert_eq!(*chrome.calls.lock().await, 2);
        assert_eq!(
            page.protocol.as_deref(),
            Some("CDP; fallback=chrome; reason=blocked")
        );
        // Another host is not affected.
        ladder.fetch("https://plain.example/", false).await.unwrap();
        assert_eq!(*obscura.calls.lock().await, 2);
    }

    #[tokio::test]
    async fn a_cloudflare_hint_skips_the_primary() {
        let obscura = Scripted::new(Ok((200, article())));
        let chrome = Scripted::new(Ok((200, article())));
        let ladder =
            BrowserLadder::with_fallback(obscura.clone(), "obscura", chrome.clone(), "chrome");
        ladder
            .fetch_cloudflare("https://cf.example/", false)
            .await
            .unwrap();
        ladder
            .fetch("https://cf.example/next", false)
            .await
            .unwrap();
        assert_eq!(*obscura.calls.lock().await, 0);
        assert_eq!(*chrome.calls.lock().await, 2);
    }

    #[tokio::test]
    async fn without_a_startable_chrome_the_hint_falls_back_to_the_primary() {
        let obscura = Scripted::new(Ok((200, article())));
        let chrome = Scripted::new(Err(failure(FetchErrorKind::BrowserUnavailable)));
        let ladder =
            BrowserLadder::with_fallback(obscura.clone(), "obscura", chrome.clone(), "chrome");
        let page = ladder
            .fetch_cloudflare("https://cf.example/", false)
            .await
            .unwrap();
        assert!(page.success());
        assert!(fallback_note(&page).is_none());
        assert_eq!(*obscura.calls.lock().await, 1);
    }

    /// One local HTTP answer: a Cloudflare challenge flagged by its header.
    async fn serve_cloudflare_challenge() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buffer = [0u8; 4096];
                let _ = stream.read(&mut buffer).await;
                let body = "<html><body>one moment</body></html>";
                let response = format!(
                    "HTTP/1.1 403 Forbidden\r\ncf-mitigated: challenge\r\n\
                     content-type: text/html\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        format!("http://{address}/")
    }

    /// Records which entry point the fetcher used.
    struct Routes {
        plain: Arc<Mutex<usize>>,
        cloudflare: Arc<Mutex<usize>>,
    }
    impl BrowserBackend for Routes {
        fn fetch<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
            Box::pin(async move {
                *self.plain.lock().await += 1;
                Err(FetchError {
                    kind: FetchErrorKind::Timeout,
                    message: format!("{url} timed out"),
                    hint: String::new(),
                    status: None,
                })
            })
        }
        fn fetch_cloudflare<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
            Box::pin(async move {
                *self.cloudflare.lock().await += 1;
                Ok(FetchResponse {
                    status: 200,
                    final_url: url.into(),
                    headers: vec![],
                    body: article(),
                    tier: FetchTier::Browser,
                    protocol: Some("CDP".into()),
                    clearance: None,
                })
            })
        }
    }

    #[tokio::test]
    async fn auto_sends_an_http_cloudflare_challenge_to_the_cloudflare_engine() {
        let url = serve_cloudflare_challenge().await;
        let client = HttpClient::new(HttpOptions {
            direct: true,
            ..Default::default()
        })
        .unwrap();
        let routes = Arc::new(Routes {
            plain: Arc::new(Mutex::new(0)),
            cloudflare: Arc::new(Mutex::new(0)),
        });
        let fetcher = Fetcher::new(client, FetchOptions::default()).with_browser(routes.clone());
        let page = fetcher
            .fetch(HttpRequest::get(&url), FetchTier::Auto)
            .await
            .unwrap();
        assert!(page.success());
        assert_eq!(*routes.cloudflare.lock().await, 1);
        assert_eq!(*routes.plain.lock().await, 0);
    }

    #[test]
    fn the_cloudflare_header_alone_marks_a_challenge() {
        let header = vec![("CF-Mitigated".to_owned(), "challenge".to_owned())];
        assert!(cloudflare_challenge(&header, b"<html></html>"));
        assert!(!cloudflare_challenge(&[], b"<html><body>403</body></html>"));
        assert!(cloudflare_challenge(&[], &challenge()));
    }

    #[tokio::test]
    async fn a_usable_primary_page_never_touches_the_fallback() {
        let primary = Scripted::new(Ok((200, article())));
        let fallback = Scripted::new(Ok((200, article())));
        let ladder =
            BrowserLadder::with_fallback(primary.clone(), "obscura", fallback.clone(), "chrome");
        let page = ladder.fetch("https://example.com/a", false).await.unwrap();
        assert!(page.success());
        assert_eq!(*fallback.calls.lock().await, 0);
        assert!(fallback_note(&page).is_none());
        assert_eq!(page.protocol.as_deref(), Some("CDP"));
    }

    #[tokio::test]
    async fn a_primary_timeout_stays_the_answer() {
        let primary = Scripted::new(Err(failure(FetchErrorKind::Timeout)));
        let fallback = Scripted::new(Ok((200, article())));
        let ladder = BrowserLadder::with_fallback(primary, "obscura", fallback.clone(), "chrome");
        let error = ladder
            .fetch("https://example.com/slow", false)
            .await
            .unwrap_err();
        assert_eq!(error.kind, FetchErrorKind::Timeout);
        assert_eq!(*fallback.calls.lock().await, 0);
    }

    #[tokio::test]
    async fn an_unstartable_primary_is_refetched_and_recorded() {
        let primary = Scripted::new(Err(failure(FetchErrorKind::BrowserUnavailable)));
        let fallback = Scripted::new(Ok((200, article())));
        let ladder = BrowserLadder::with_fallback(primary, "obscura", fallback, "chrome");
        let page = ladder.fetch("https://example.com/", false).await.unwrap();
        assert!(page
            .protocol
            .unwrap()
            .contains("fallback=chrome; reason=unavailable"));
    }

    #[tokio::test]
    async fn a_challenged_fallback_page_is_not_a_success() {
        let primary = Scripted::new(Err(failure(FetchErrorKind::BrowserUnavailable)));
        let fallback = Scripted::new(Ok((403, challenge())));
        let ladder = BrowserLadder::with_fallback(primary, "obscura", fallback, "chrome");
        let page = ladder.fetch("https://example.com/x", false).await.unwrap();
        assert!(!page.success(), "a refusal must never look like a success");
        assert!(fallback_note(&page).is_some());
    }

    #[tokio::test]
    async fn when_every_engine_fails_the_typed_error_names_both() {
        let primary = Scripted::new(Err(failure(FetchErrorKind::BrowserUnavailable)));
        let fallback = Scripted::new(Err(failure(FetchErrorKind::Browser)));
        let ladder = BrowserLadder::with_fallback(primary, "obscura", fallback, "chrome");
        let error = ladder
            .fetch("https://example.com/y", false)
            .await
            .unwrap_err();
        assert_eq!(error.kind, FetchErrorKind::Browser);
        assert!(
            error.message.contains("chrome after obscura unavailable"),
            "{}",
            error.message
        );
    }

    #[test]
    fn a_fallback_note_round_trips_through_the_protocol_field() {
        let note = FallbackNote {
            browser: "chrome".into(),
            reason: FallbackReason::ThinContent,
            primary_status: Some(200),
        };
        let rendered = note.to_protocol(Some("CDP"));
        assert_eq!(FallbackNote::from_protocol(&rendered), Some(note.clone()));
        assert!(FallbackNote::from_protocol("CDP (h2)").is_none());
        assert_eq!(FallbackReason::Blocked.label(), "blocked");
    }

    /// The MCP executor owns its browser and applies the same policy through
    /// these two functions; they must agree with the ladder's own decisions.
    #[test]
    fn session_owners_share_the_ladder_policy() {
        // A bare refusal is not Cloudflare: it stays on the primary (D-041).
        assert_eq!(
            ladder_page_reason(403, b"<html><body><p>refused</p></body></html>"),
            None
        );
        assert_eq!(
            ladder_page_reason(200, &challenge()),
            Some(FallbackReason::Blocked)
        );
        assert_eq!(ladder_page_reason(200, &shell()), None);
        assert_eq!(ladder_page_reason(200, &article()), None);
        // JSON is never judged by length, so it never escalates on thinness.
        assert_eq!(ladder_page_reason(200, br#"{"total":0}"#), None);
        let prose = article();
        let interstitial = challenge();
        assert!(ladder_page_improves(
            (200, prose.as_slice()),
            (403, interstitial.as_slice())
        ));
        assert!(!ladder_page_improves(
            (403, interstitial.as_slice()),
            (200, prose.as_slice())
        ));
        // A short page behind a cleared challenge still replaces the
        // interstitial, which has more visible text (D-045).
        let cleared = b"<html><head><title>Cloudflare Challenge</title></head><body>\
<h1>You bypassed the Cloudflare challenge! :D</h1></body></html>";
        let wordy_interstitial = format!(
            "<html><head><title>Just a moment...</title></head><body><p>{}</p>\
<p>Performance and security by Cloudflare</p></body></html>",
            "Verifying you are human. This may take a few seconds. ".repeat(3)
        );
        assert!(
            visible_text_len(wordy_interstitial.as_bytes()) > visible_text_len(cleared),
            "the fixture must reproduce the shorter cleared page"
        );
        assert!(ladder_page_improves(
            (200, cleared),
            (403, wordy_interstitial.as_bytes())
        ));
        // Two refusals: the second engine's is not preferred for being one.
        assert!(!ladder_page_improves(
            (403, b"<html><body>denied</body></html>"),
            (403, wordy_interstitial.as_bytes())
        ));
    }
}
