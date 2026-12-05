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
use tokio::sync::Mutex;
use url::Url;

pub type BrowserFuture<'a> =
    Pin<Box<dyn Future<Output = Result<FetchResponse, FetchError>> + Send + 'a>>;

pub mod handoff;
pub mod learning;
pub mod limitbreak;
pub mod playbook;
pub mod plugins;
mod private_file;
pub mod response;
pub mod vault;
pub mod waf;

pub use clearance::Clearance;
pub use handoff::{HandoffCookie, SessionHandoff};
pub use learning::{AlternateStats, LearnedExport, LearningStore, TierStats};
pub use limitbreak::{
    ChallengeResolution, CompiledPlaybook, LimitBreakConfig, LimitBreakError, LimitBreakProfile,
    LimitBreakReceipt, LimitBreakRuntime, LimitBreakStatus, PlaybookIndex, ProfileSpec,
    ProxySelection, ProxyStats, WeightedProxyRotator,
};
pub use playbook::{AlternateFormat, AlternateRule, AlternateTrigger, ResponseSource};
pub use plugins::{
    PlaybookSpec, PluginKind, PluginManifest, PluginRegistry, PluginRequest, PluginResponse,
    PLUGIN_CONTRACT_VERSION,
};
pub use response::{
    AdaptiveConfig, FollowOptions, FollowRequest, RelocateTarget, RequestContext, Response,
    ResponseError, ResponseInit, Selected, SimilarOptions,
};
pub use vault::{LocalVault, VaultAuditRecord, VaultConfig};
pub use waf::{classify_waf, WafVendor};

/// A CDP backend can implement this without owning the fetch policy.
pub trait BrowserBackend: Send + Sync {
    fn fetch<'a>(&'a self, url: &'a str, headed: bool) -> BrowserFuture<'a>;

    /// Fetch a page already seen behind a Cloudflare challenge. A backend with
    /// several engines sends it straight to the one that can clear the
    /// challenge (D-041); a single engine fetches it as any other page.
    fn fetch_cloudflare<'a>(&'a self, url: &'a str, headed: bool) -> BrowserFuture<'a> {
        self.fetch(url, headed)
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
    /// Populated whenever content was served from an alternate endpoint (#132).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ResponseSource>,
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
            source: None,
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
    Plugin,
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
            Self::Plugin => "plugin",
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FetchError {
    pub kind: FetchErrorKind,
    pub message: String,
    pub hint: String,
    pub status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waf_vendor: Option<WafVendor>,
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
            waf_vendor: None,
        }
    }
}
#[derive(Debug, Clone)]
pub struct FetchOptions {
    pub learning_ttl: Duration,
    pub detect_blocks: bool,
    pub max_speculative_hedges: usize,
}
impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            learning_ttl: Duration::from_secs(86400),
            detect_blocks: true,
            max_speculative_hedges: DEFAULT_MAX_SPECULATIVE_HEDGES,
        }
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
    learned_alternates: Arc<Mutex<HashMap<String, BTreeMap<String, AlternateStats>>>>,
    learning_db: Option<Arc<std::sync::Mutex<LearningStore>>>,
    clearances: Arc<std::sync::Mutex<clearance::ClearanceStore>>,
    /// Optional explicit playbook index (e.g., custom alternates without full LimitBreak).
    playbooks: Option<Arc<PlaybookIndex>>,
    /// Opt-in LimitBreak runtime (D-060). `None` by default for zero overhead.
    limitbreak: Option<Arc<LimitBreakRuntime>>,
    /// Per-proxy pooled HTTP clients built lazily only when LimitBreak proxy
    /// rotation is active.
    proxy_clients: Option<Arc<std::sync::Mutex<HashMap<String, HttpClient>>>>,
    speculative_permits: Arc<tokio::sync::Semaphore>,
}
impl Fetcher {
    pub fn new(http: HttpClient, options: FetchOptions) -> Self {
        let max_hedges = options.max_speculative_hedges;
        Self {
            http,
            browser: None,
            options,
            learned: Arc::new(Mutex::new(HashMap::new())),
            learned_alternates: Arc::new(Mutex::new(HashMap::new())),
            learning_db: None,
            clearances: Arc::default(),
            playbooks: None,
            limitbreak: None,
            proxy_clients: None,
            speculative_permits: Arc::new(tokio::sync::Semaphore::new(max_hedges)),
        }
    }
    pub fn with_browser(mut self, backend: Arc<dyn BrowserBackend>) -> Self {
        self.browser = Some(backend);
        self
    }
    /// Attach a custom [`PlaybookIndex`] for alternate endpoint resolution.
    pub fn with_playbooks(mut self, playbooks: PlaybookIndex) -> Self {
        self.playbooks = Some(Arc::new(playbooks));
        self
    }
    /// Attach an opt-in LimitBreak runtime (D-060). When not called, the
    /// fetcher does zero playbook, proxy-rotator, or challenge-hook work.
    pub fn with_limitbreak(mut self, runtime: Arc<LimitBreakRuntime>) -> Self {
        let needs_proxy_pool = !runtime.proxies().is_empty();
        self.limitbreak = Some(runtime);
        if needs_proxy_pool {
            self.proxy_clients = Some(Arc::new(std::sync::Mutex::new(HashMap::new())));
        }
        self
    }
    pub fn limitbreak(&self) -> Option<&Arc<LimitBreakRuntime>> {
        self.limitbreak.as_ref()
    }
    /// Attach a SQLite database for persistent tier learning (§4.3).
    /// Fails when the database cannot be opened or read.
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
        {
            let mut alt_map = self.learned_alternates.try_lock().map_err(|_| {
                "alternate learning is in use; attach the database before fetching".to_string()
            })?;
            for (dom, alts) in export.alternates {
                alt_map.insert(dom, alts);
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
    pub async fn learned_alternate(&self, url: &str) -> Option<String> {
        let dom = domain(url).ok()?;
        let map = self.learned_alternates.lock().await;
        map.get(&dom).and_then(learning::best_alternate_id)
    }
    pub async fn record_alternate_outcome(
        &self,
        url: &str,
        alternate_id: &str,
        success: bool,
        elapsed_ms: u64,
    ) {
        if let Ok(dom) = domain(url) {
            let now_ms = learning::now_unix_ms();
            let updated = {
                let mut map = self.learned_alternates.lock().await;
                let entry = map.entry(dom.clone()).or_default();
                let stats = entry.entry(alternate_id.to_owned()).or_default();
                stats.record(success, elapsed_ms, now_ms);
                stats.clone()
            };
            if let Some(store) = &self.learning_db {
                if let Ok(store) = store.lock() {
                    let _ = store.upsert_alternate(&dom, alternate_id, &updated);
                }
            }
        }
    }
    pub async fn export_learning(&self) -> LearnedExport {
        let now = Instant::now();
        let map = self.learned.lock().await;
        let domains = map
            .iter()
            .filter(|(_, v)| v.expires > now)
            .map(|(k, v)| (k.clone(), v.tiers.clone()))
            .collect();
        drop(map);
        let alternates = self
            .learned_alternates
            .lock()
            .await
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        LearnedExport {
            schema_version: 1,
            domains,
            alternates,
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
        {
            let mut alt_map = self.learned_alternates.lock().await;
            for (domain, alts) in &export.alternates {
                alt_map.insert(domain.clone(), alts.clone());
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
        mut request: HttpRequest,
        tier: FetchTier,
    ) -> Result<FetchResponse, FetchError> {
        let host = domain(&request.url)?;
        let playbook_tier = self.apply_limitbreak_playbook(&host, &mut request);

        // Learned-first alternate shortcut: when a host has a proven alternate,
        // try it directly before spending time on the primary URL (Issue #132).
        let mut tried_alternate: Option<String> = None;
        if request.method == "GET" && request.body.is_none() {
            if let Some(learned_id) = self.learned_alternate(&request.url).await {
                if let Some(resp) = self
                    .try_learned_alternate(&request, &host, &learned_id)
                    .await
                {
                    return Ok(resp);
                }
                tried_alternate = Some(learned_id);
            }
        }

        if tier != FetchTier::Auto {
            let outcome = self.attempt(&request, tier, &mut false).await;
            return self
                .maybe_fallback_alternates(&request, &host, outcome, tried_alternate.as_deref())
                .await;
        }
        let start = match playbook_tier {
            Some(preferred) if preferred != FetchTier::Auto => preferred,
            _ => self
                .learned_tier(&request.url)
                .await
                .unwrap_or(FetchTier::Http),
        };
        self.fetch_auto_internal(request, start, false, tried_alternate.as_deref())
            .await
    }

    /// The automatic ladder from `start` rather than from the tier this
    /// fetcher learned, for a caller that keeps its own routes (the daemon).
    /// `start` is where the ladder begins, not the only tier it may use.
    pub async fn fetch_from(
        &self,
        mut request: HttpRequest,
        start: FetchTier,
    ) -> Result<FetchResponse, FetchError> {
        let host = domain(&request.url)?;
        if start == FetchTier::Auto {
            return self.fetch(request, FetchTier::Auto).await;
        }
        let _ = self.apply_limitbreak_playbook(&host, &mut request);
        let mut tried_alternate: Option<String> = None;
        if request.method == "GET" && request.body.is_none() {
            if let Some(learned_id) = self.learned_alternate(&request.url).await {
                if let Some(resp) = self
                    .try_learned_alternate(&request, &host, &learned_id)
                    .await
                {
                    return Ok(resp);
                }
                tried_alternate = Some(learned_id);
            }
        }
        self.fetch_auto_internal(request, start, false, tried_alternate.as_deref())
            .await
    }

    /// Match a playbook for alternate resolution: LimitBreak playbooks take
    /// precedence, then explicit `with_playbooks`, then bundled built-ins.
    fn match_playbook_for_alternates(&self, host: &str) -> Option<&CompiledPlaybook> {
        if let Some(lb) = &self.limitbreak {
            if let Some(pb) = lb.match_playbook_host(host) {
                return Some(pb);
            }
        }
        if let Some(pb_idx) = &self.playbooks {
            if let Some(pb) = pb_idx.match_host(host) {
                return Some(pb);
            }
        }
        playbook::builtin_playbook_index().match_host(host)
    }

    async fn try_learned_alternate(
        &self,
        request: &HttpRequest,
        host: &str,
        learned_id: &str,
    ) -> Option<FetchResponse> {
        let pb = self.match_playbook_for_alternates(host)?;
        let (idx, rule) = pb
            .spec
            .alternates
            .iter()
            .enumerate()
            .find(|(idx, r)| r.effective_id(*idx) == learned_id)?;
        let alt_id = rule.effective_id(idx);
        let alt_url = playbook::rewrite_alternate_url(rule, &request.url, None)?;
        self.fetch_alternate_candidate(request, rule, &alt_id, &alt_url)
            .await
    }

    async fn maybe_fallback_alternates(
        &self,
        request: &HttpRequest,
        host: &str,
        outcome: Result<FetchResponse, FetchError>,
        skip_alternate_id: Option<&str>,
    ) -> Result<FetchResponse, FetchError> {
        if request.method != "GET" || request.body.is_some() {
            return outcome;
        }
        match outcome {
            Ok(resp) => {
                let blocked = self.options.detect_blocks && resp.blocked();
                let thin = (200..300).contains(&resp.status)
                    && self.options.detect_blocks
                    && content_text_len(&resp.body).is_some_and(|v| v < MIN_USEFUL_TEXT);
                if !blocked && !thin {
                    return Ok(resp);
                }
                let html_hint = String::from_utf8_lossy(&resp.body).into_owned();
                let synthetic_err = blocked.then(|| FetchError {
                    kind: FetchErrorKind::Blocked,
                    message: format!("HTTP {} blocked", resp.status),
                    hint: String::new(),
                    status: Some(resp.status),
                    waf_vendor: None,
                });
                if let Some(alt) = self
                    .try_playbook_alternates(
                        request,
                        host,
                        synthetic_err.as_ref(),
                        thin,
                        Some(&html_hint),
                        skip_alternate_id,
                    )
                    .await
                {
                    return Ok(alt);
                }
                Ok(resp)
            }
            Err(err) => {
                if let Some(alt) = self
                    .try_playbook_alternates(
                        request,
                        host,
                        Some(&err),
                        false,
                        None,
                        skip_alternate_id,
                    )
                    .await
                {
                    return Ok(alt);
                }
                Err(err)
            }
        }
    }

    async fn try_playbook_alternates(
        &self,
        request: &HttpRequest,
        host: &str,
        primary_error: Option<&FetchError>,
        primary_thin: bool,
        primary_html: Option<&str>,
        skip_alternate_id: Option<&str>,
    ) -> Option<FetchResponse> {
        if request.method != "GET" || request.body.is_some() {
            return None;
        }
        let mut candidates: Vec<(String, AlternateRule, String)> = Vec::new();
        let mut has_amp_rule = false;
        if let Some(pb) = self.match_playbook_for_alternates(host) {
            for (idx, rule) in pb.spec.alternates.iter().enumerate() {
                if rule.format == AlternateFormat::AmpHtml
                    || rule.rewrite.eq_ignore_ascii_case("amphtml")
                {
                    has_amp_rule = true;
                }
                if !rule.when.matches(primary_error, primary_thin) {
                    continue;
                }
                let alt_id = rule.effective_id(idx);
                if skip_alternate_id == Some(alt_id.as_str()) {
                    continue;
                }
                if let Some(alt_url) =
                    playbook::rewrite_alternate_url(rule, &request.url, primary_html)
                {
                    candidates.push((alt_id, rule.clone(), alt_url));
                }
            }
        }
        if !has_amp_rule && skip_alternate_id != Some("amphtml") {
            if let Some(html) = primary_html {
                if let Some(amp_url) = playbook::discover_amphtml_url(html, &request.url) {
                    let rule = AlternateRule {
                        id: "amphtml".to_owned(),
                        rewrite: "amphtml".to_owned(),
                        format: AlternateFormat::AmpHtml,
                        when: AlternateTrigger::BlockedOrTimeout,
                    };
                    if rule.when.matches(primary_error, primary_thin) {
                        candidates.push(("amphtml".to_owned(), rule, amp_url));
                    }
                }
            }
        }
        for (alt_id, rule, alt_url) in candidates {
            if let Some(resp) = self
                .fetch_alternate_candidate(request, &rule, &alt_id, &alt_url)
                .await
            {
                return Some(resp);
            }
        }
        None
    }

    async fn fetch_alternate_candidate(
        &self,
        original: &HttpRequest,
        rule: &AlternateRule,
        alt_id: &str,
        alt_url: &str,
    ) -> Option<FetchResponse> {
        let mut alt_req = HttpRequest::get(alt_url);
        for (k, v) in &original.headers {
            if k.eq_ignore_ascii_case("user-agent") || k.eq_ignore_ascii_case("accept-language") {
                alt_req.headers.insert(k.clone(), v.clone());
            }
        }
        if matches!(rule.format, AlternateFormat::Json | AlternateFormat::Oembed) {
            alt_req
                .headers
                .insert("Accept".to_owned(), "application/json".to_owned());
        }
        let started = Instant::now();
        let outcome = self.http_request(&alt_req).await;
        let ms = started.elapsed().as_millis() as u64;
        let Ok(mut resp) = outcome else {
            self.record_alternate_outcome(&original.url, alt_id, false, ms)
                .await;
            return None;
        };
        if !(200..300).contains(&resp.status) || (self.options.detect_blocks && resp.blocked()) {
            self.record_alternate_outcome(&original.url, alt_id, false, ms)
                .await;
            return None;
        }
        let Ok((formatted_body, formatted_headers)) = playbook::format_alternate_payload(
            rule.format,
            &resp.body,
            &resp.headers,
            &resp.final_url,
            alt_id,
        ) else {
            self.record_alternate_outcome(&original.url, alt_id, false, ms)
                .await;
            return None;
        };
        if content_defect(
            resp.status,
            &formatted_headers,
            &formatted_body,
            resp.tier,
            &resp.final_url,
        )
        .is_some()
        {
            self.record_alternate_outcome(&original.url, alt_id, false, ms)
                .await;
            return None;
        }
        resp.body = formatted_body;
        resp.headers = formatted_headers;
        resp.source = Some(ResponseSource::alternate(resp.final_url.clone(), alt_id));
        self.record_alternate_outcome(&original.url, alt_id, true, ms)
            .await;
        Some(resp)
    }

    /// Apply matched LimitBreak playbook headers and return its `preferred_tier`
    /// when LimitBreak is enabled. Does zero work when LimitBreak is disabled.
    fn apply_limitbreak_playbook(
        &self,
        host: &str,
        request: &mut HttpRequest,
    ) -> Option<FetchTier> {
        let lb = self.limitbreak.as_ref()?;
        let playbook = lb.match_playbook_host(host)?;
        for (name, value) in &playbook.spec.headers {
            if !request
                .headers
                .keys()
                .any(|existing| existing.eq_ignore_ascii_case(name))
            {
                request.headers.insert(name.clone(), value.clone());
            }
        }
        playbook.preferred_tier
    }

    fn http_client_for_proxy(&self, proxy: &str) -> Result<HttpClient, FetchError> {
        if let Some(cache) = &self.proxy_clients {
            if let Ok(map) = cache.lock() {
                if let Some(client) = map.get(proxy) {
                    return Ok(client.clone());
                }
            }
        }
        let client = self.http.with_proxy(proxy).map_err(FetchError::from)?;
        if let Some(cache) = &self.proxy_clients {
            if let Ok(mut map) = cache.lock() {
                map.entry(proxy.to_owned())
                    .or_insert_with(|| client.clone());
            }
        }
        Ok(client)
    }

    async fn http_request(&self, req: &HttpRequest) -> Result<FetchResponse, FetchError> {
        let Some(lb) = &self.limitbreak else {
            return self
                .http
                .request(req.clone())
                .await
                .map(FetchResponse::from)
                .map_err(FetchError::from);
        };
        let opts = self.http.options();
        if lb.proxies().is_empty()
            || opts.direct
            || opts.block_internal_destinations
            || opts.proxy.is_some()
        {
            return self
                .http
                .request(req.clone())
                .await
                .map(FetchResponse::from)
                .map_err(FetchError::from);
        }
        let Some(selection) = lb.select_proxy().map_err(FetchError::from)? else {
            return self
                .http
                .request(req.clone())
                .await
                .map(FetchResponse::from)
                .map_err(FetchError::from);
        };
        let max_attempts = lb.profile_spec().max_blocked_retries.unwrap_or(1).max(1) as usize;
        let candidates = &selection.ranked[..selection.ranked.len().min(max_attempts)];
        let mut last_error: Option<FetchError> = None;
        for (idx, proxy) in candidates.iter().enumerate() {
            let is_last = idx + 1 == candidates.len();
            let client = self.http_client_for_proxy(proxy)?;
            let started = Instant::now();
            match client.request(req.clone()).await {
                Ok(resp) => {
                    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                    let ok = (200..400).contains(&resp.status)
                        && !blocked_page(resp.status, &resp.body)
                        && !challenge_detected(&resp.headers, &resp.body);
                    lb.report_proxy(proxy, ok, elapsed_ms)
                        .map_err(FetchError::from)?;
                    if ok || is_last {
                        return Ok(FetchResponse::from(resp));
                    }
                }
                Err(err) => {
                    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                    lb.report_proxy(proxy, false, elapsed_ms)
                        .map_err(FetchError::from)?;
                    let fetch_err = FetchError::from(err);
                    let retryable = matches!(
                        fetch_err.kind,
                        FetchErrorKind::Proxy
                            | FetchErrorKind::Timeout
                            | FetchErrorKind::Transport
                            | FetchErrorKind::Dns
                            | FetchErrorKind::Blocked
                    );
                    if !retryable || is_last {
                        return Err(fetch_err);
                    }
                    last_error = Some(fetch_err);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| FetchError {
            kind: FetchErrorKind::Proxy,
            message: "all LimitBreak proxy candidates failed".into(),
            hint: "Check configured LimitBreak proxies".into(),
            status: None,
            waf_vendor: None,
        }))
    }

    async fn try_challenge_hook(
        &self,
        req: &HttpRequest,
        tier: FetchTier,
        response: &FetchResponse,
    ) -> Result<Option<FetchResponse>, FetchError> {
        let Some(lb) = &self.limitbreak else {
            return Ok(None);
        };
        if lb.challenge_hook().is_none() {
            return Ok(None);
        }
        // The hook is an external process: run it off the async workers so a
        // slow solver does not stall other fetches on this runtime.
        let runtime = Arc::clone(lb);
        let url = req.url.clone();
        let status = response.status;
        let resolution = tokio::task::spawn_blocking(move || {
            runtime.invoke_challenge_hook(&url, Some(status), tier)
        })
        .await
        .map_err(|err| FetchError {
            kind: FetchErrorKind::Plugin,
            message: format!("challenge hook task failed: {err}"),
            hint: "Check the LimitBreak challenge_hook plugin".into(),
            status: None,
            waf_vendor: None,
        })?
        .map_err(FetchError::from)?;
        let Some(resolution) = resolution else {
            return Ok(None);
        };
        if !resolution.headers.is_empty() {
            let mut replayed = req.clone();
            for (name, value) in resolution.headers {
                replayed
                    .headers
                    .retain(|existing, _| !existing.eq_ignore_ascii_case(&name));
                replayed.headers.insert(name, value);
            }
            let next = self.http_request(&replayed).await?;
            return Ok(Some(next));
        }
        if let Some(html) = resolution.html {
            return Ok(Some(FetchResponse {
                status: 200,
                final_url: response.final_url.clone(),
                headers: vec![("content-type".into(), "text/html; charset=utf-8".into())],
                body: html.into_bytes(),
                tier,
                protocol: Some(format!("challenge_hook:{}", resolution.plugin_id)),
                source: None,
                clearance: None,
            }));
        }
        Ok(None)
    }

    pub(crate) async fn fetch_auto_with_hedge(
        &self,
        request: HttpRequest,
        initial: FetchTier,
        force_hedge: bool,
    ) -> Result<FetchResponse, FetchError> {
        self.fetch_auto_internal(request, initial, force_hedge, None)
            .await
    }

    async fn fetch_auto_internal(
        &self,
        request: HttpRequest,
        mut initial: FetchTier,
        force_hedge: bool,
        skip_alternate_id: Option<&str>,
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
        let mut candidates = match initial {
            FetchTier::Http => &[FetchTier::Http, FetchTier::Browser, FetchTier::Headed][..],
            FetchTier::Browser => &[FetchTier::Browser, FetchTier::Headed][..],
            FetchTier::Headed => &[FetchTier::Headed][..],
            FetchTier::Auto => unreachable!(),
        };
        let mut first_error = None;
        let mut later_errors: Vec<String> = Vec::new();
        let mut best_thin: Option<(usize, FetchResponse, FetchTier, u64)> = None;
        let mut last_html: Option<String> = None;
        if initial == FetchTier::Http {
            if let Some(outcome) = self
                .try_hedged_http_browser(
                    &request,
                    &mut cloudflare,
                    &mut first_error,
                    &mut later_errors,
                    &mut best_thin,
                    force_hedge,
                )
                .await
            {
                match outcome {
                    hedge::HedgeResult::Finished(result) => return *result,
                    hedge::HedgeResult::Continue(next) => candidates = next,
                }
            }
        }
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
                        if choice != FetchTier::Http {
                            if let Some((_, _, FetchTier::Http, thin_ms)) = best_thin.take() {
                                self.record_outcome(&request.url, FetchTier::Http, false, thin_ms)
                                    .await;
                            }
                        }
                        if (200..300).contains(&response.status) {
                            self.record_outcome(&request.url, choice, true, ms).await;
                        }
                        return Ok(response);
                    };
                    if !response.body.is_empty() {
                        let candidate = String::from_utf8_lossy(&response.body).into_owned();
                        if last_html.is_none()
                            || playbook::discover_amphtml_url(&candidate, &request.url).is_some()
                        {
                            last_html = Some(candidate);
                        }
                    }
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
                    if !escalatable(&error, self.options.detect_blocks) {
                        return best_thin.map(|(_, thin, ..)| thin).ok_or(error);
                    }
                    let ms = started.elapsed().as_millis() as u64;
                    self.record_outcome(&request.url, choice, false, ms).await;
                    note_failure(&mut first_error, &mut later_errors, choice, error);
                }
                Err(err) => {
                    if !escalatable(&err, self.options.detect_blocks) {
                        if let Ok(host) = domain(&request.url) {
                            if let Some(alt) = self
                                .try_playbook_alternates(
                                    &request,
                                    &host,
                                    Some(&err),
                                    false,
                                    last_html.as_deref(),
                                    skip_alternate_id,
                                )
                                .await
                            {
                                return Ok(alt);
                            }
                        }
                        return best_thin.map(|(_, thin, ..)| thin).ok_or(err);
                    }
                    let ms = started.elapsed().as_millis() as u64;
                    self.record_outcome(&request.url, choice, false, ms).await;
                    note_failure(&mut first_error, &mut later_errors, choice, err);
                }
            }
        }
        if let Some((_, response, tier, ms)) = best_thin {
            // Try playbook alternates (including `<link rel="amphtml">`) when
            // primary produced only a thin page.
            if let Ok(host) = domain(&request.url) {
                let html_hint = String::from_utf8_lossy(&response.body).into_owned();
                if let Some(alt) = self
                    .try_playbook_alternates(
                        &request,
                        &host,
                        None,
                        true,
                        Some(&html_hint),
                        skip_alternate_id,
                    )
                    .await
                {
                    return Ok(alt);
                }
            }
            // No later tier or alternate produced more; the thin page is still the answer.
            self.record_outcome(&request.url, tier, true, ms).await;
            return Ok(response);
        }
        if let Some(error) = first_error.as_mut() {
            if !later_errors.is_empty() {
                error.message = format!("{}; then {}", error.message, later_errors.join("; "));
            }
        }
        let primary_err = first_error.unwrap_or(FetchError {
            kind: FetchErrorKind::BrowserUnavailable,
            message: "no acquisition backend available".into(),
            hint: NO_BROWSER_HINT.into(),
            status: None,
            waf_vendor: None,
        });
        if let Ok(host) = domain(&request.url) {
            if let Some(alt) = self
                .try_playbook_alternates(
                    &request,
                    &host,
                    Some(&primary_err),
                    false,
                    last_html.as_deref(),
                    skip_alternate_id,
                )
                .await
            {
                return Ok(alt);
            }
        }
        Err(primary_err)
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
        let response: FetchResponse = match tier {
            FetchTier::Http => self.http_request(req).await,
            FetchTier::Browser | FetchTier::Headed => {
                if req.method != "GET" || req.body.is_some() {
                    return Err(FetchError {
                        kind: FetchErrorKind::InvalidRequest,
                        message: "browser tier only supports GET requests".into(),
                        hint: "use HTTP for POST or PUT".into(),
                        status: None,
                        waf_vendor: None,
                    });
                }
                let browser = self.browser.as_ref().ok_or_else(|| FetchError {
                    kind: FetchErrorKind::BrowserUnavailable,
                    message: "browser backend not configured".into(),
                    hint: NO_BROWSER_HINT.into(),
                    status: None,
                    waf_vendor: None,
                })?;
                let headed = tier == FetchTier::Headed;
                let mut result = if *cloudflare {
                    browser.fetch_cloudflare(&req.url, headed).await?
                } else {
                    browser.fetch(&req.url, headed).await?
                };
                result.tier = tier;
                Ok(result)
            }
            FetchTier::Auto => unreachable!(),
        }?;
        // The clearance stays with the fetcher, whatever the page (D-049).
        let mut response = response;
        let clearance = response.clearance.take();
        let detected_challenge = challenge_detected(&response.headers, &response.body);
        if cloudflare_challenge(&response.headers, &response.body) {
            *cloudflare = true;
        } else if let Some(clearance) = clearance {
            if (200..300).contains(&response.status) {
                let rendered = content_text_len(&response.body).unwrap_or_default();
                self.clearances
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .store(clearance, &req.url, rendered);
            }
        }
        // LimitBreak challenge_hook runs ONLY when a challenge is detected (#47, #106).
        if detected_challenge {
            if let Some(solved) = self.try_challenge_hook(req, tier, &response).await? {
                response = solved;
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
                return Err(error);
            }
        }
        Ok(response)
    }
}

mod hedge;
pub use hedge::DEFAULT_MAX_SPECULATIVE_HEDGES;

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

fn escalatable(error: &FetchError, detect_blocks: bool) -> bool {
    match error.kind {
        FetchErrorKind::Blocked => {
            detect_blocks && error.waf_vendor.is_none_or(WafVendor::browser_bypassable)
        }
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

/// Shown when a browser tier is asked for and no browser was found.
const NO_BROWSER_HINT: &str =
    "run `rustscrapling install obscura`, or pass --obscura-path, --chrome-path or --cdp-url";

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
        waf_vendor: None,
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(FetchError {
            kind: FetchErrorKind::InvalidRequest,
            message: "unsupported URL scheme".into(),
            hint: "only HTTP and HTTPS are supported".into(),
            status: None,
            waf_vendor: None,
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
            waf_vendor: None,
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

/// Whether the response headers or body indicate an anti-bot challenge
/// (Cloudflare challenge, Turnstile, CAPTCHA/bot interstitial). Ordinary 200
/// pages and plain non-challenge 403/404 refusals return `false`.
pub fn challenge_detected(headers: &[(String, String)], body: &[u8]) -> bool {
    if cloudflare_challenge(headers, body) || is_challenge(body) {
        return true;
    }
    let prefix = &body[..body.len().min(65_536)];
    let source = String::from_utf8_lossy(prefix);
    content::is_interstitial(&source)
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
                    source: None,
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
                    source: None,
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
            waf_vendor: None,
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
            source: None,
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
            source: None,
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
    async fn a_missing_browser_is_typed_and_names_the_installer() {
        let client = HttpClient::new(HttpOptions {
            direct: true,
            ..Default::default()
        })
        .unwrap();
        let fetcher = Fetcher::new(client, FetchOptions::default());
        let error = fetcher
            .fetch(
                HttpRequest::get("https://example.com/p"),
                FetchTier::Browser,
            )
            .await
            .unwrap_err();
        assert_eq!(error.kind, FetchErrorKind::BrowserUnavailable);
        assert!(
            error.hint.contains("rustscrapling install obscura"),
            "{}",
            error.hint
        );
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
                    waf_vendor: None,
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
                    source: None,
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
