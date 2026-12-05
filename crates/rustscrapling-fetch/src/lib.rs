//! Shared acquisition policy: pooled HTTP, optional CDP browser fallback,
//! and a 24-hour per-host success memory. This is a library for the daemon
//! and CLI, not an HTTP server.

// `FetchError` carries public diagnostic fields from #127, #134, and #147
// (`final_url`, `attempts`, `retry_after_s`, `deadline`) and now spans 144 bytes.
#![allow(clippy::result_large_err)]

pub mod clearance;
mod content;
pub use content::{
    content_defect, effective_text_score, is_cjk_char, is_interstitial, useful_text_threshold,
    ContentInput, DecodedContent, THIN_CONTENT_WARNING_CHARS,
};

use rustscrapling_http::{HttpClient, HttpRequest};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;
use url::Url;

pub mod fingerprint;
pub mod frameset;
pub mod handoff;
mod ladder;
pub mod learning;
pub mod limitbreak;
pub mod login_wall;
pub mod playbook;
pub mod plugins;
mod private_file;
pub mod rate_limit;
pub mod response;
mod types;
pub mod vault;
pub mod waf;
mod warmup;

pub(crate) use ladder::{blocked_page, NO_BROWSER_HINT};
pub use ladder::{
    cloudflare_challenge, fallback_note, ladder_page_improves, ladder_page_reason, BrowserLadder,
    FallbackNote, FallbackReason, FALLBACK_PROTOCOL_KEY,
};
pub use types::{
    auto_http_tier_budget, AttemptMetadata, BrowserBackend, BrowserFuture, DegradedInfo,
    FetchAttempt, FetchAttemptKind, FetchError, FetchErrorKind, FetchOptions, FetchResponse,
    FetchTier, PerformedAction, PerformedActionKind, TierAttempt, TierAttemptTrace,
    AUTO_HTTP_TIER_CAP, DEADLINE_NAVIGATION, DEADLINE_OVERALL, DEADLINE_TIER_HTTP,
};

pub use clearance::Clearance;
pub use fingerprint::{
    FingerprintMetadata, FingerprintOverrides, FingerprintProfile, OfflineGeoIp, OsEnvironment,
    ResolvedGeoIp, GEOIP_DB_ENV,
};
pub use frameset::{
    extract_same_origin_frame_urls, fetch_frameset_html, FrameSummary, FramesetResult, MAX_FRAMES,
    MAX_FRAME_DEPTH,
};
pub use handoff::{HandoffCookie, SessionHandoff};
pub use learning::{
    AlternateStats, LearnedExport, LearningStore, TierStats, WarmupPreference, WarmupStats,
};
pub use limitbreak::{
    ChallengeResolution, CompiledPlaybook, LimitBreakConfig, LimitBreakError, LimitBreakProfile,
    LimitBreakReceipt, LimitBreakRuntime, LimitBreakStatus, PlaybookIndex, ProfileSpec,
    ProxySelection, ProxyStats, WeightedProxyRotator,
};
pub use login_wall::{detect_login_wall, is_login_url, LoginWallReason};
pub use playbook::{AlternateFormat, AlternateRule, AlternateTrigger, ResponseSource};
pub use plugins::{
    PlaybookScrollSpec, PlaybookSpec, PluginKind, PluginManifest, PluginProtocol, PluginRegistry,
    PluginRequest, PluginResponse, PLUGIN_CONTRACT_VERSION,
};
pub use rate_limit::{
    parse_retry_after, parse_retry_after_value, AimdConfig, HostAimdSnapshot, HostRateController,
};
pub use response::{
    AdaptiveConfig, FollowOptions, FollowRequest, RelocateTarget, RequestContext, Response,
    ResponseError, ResponseInit, Selected, SimilarOptions,
};
pub use rustscrapling_http::IpFamily;
pub use vault::{LocalVault, VaultAuditRecord, VaultConfig};
pub use waf::{
    classify_waf, classify_waf_mid_response, classify_waf_with_url, WafStrategy, WafVendor,
};

#[derive(Clone)]
struct Learned {
    tiers: BTreeMap<FetchTier, TierStats>,
    warmup: Option<WarmupStats>,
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
    learned_ip_families: Arc<Mutex<HashMap<String, IpFamily>>>,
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
    /// Per-IP-family pooled HTTP clients built lazily when a host learns an IPv4/IPv6 preference (Issue #135).
    ip_family_clients: Arc<std::sync::Mutex<HashMap<IpFamily, HttpClient>>>,
    speculative_permits: Arc<tokio::sync::Semaphore>,
    rate_limiter: HostRateController,
}
impl Fetcher {
    pub fn new(http: HttpClient, options: FetchOptions) -> Self {
        let max_hedges = options.max_speculative_hedges;
        let rate_limiter = HostRateController::new(options.aimd.clone());
        Self {
            http: http.without_rate_limit_retries(),
            browser: None,
            options,
            learned: Arc::new(Mutex::new(HashMap::new())),
            learned_ip_families: Arc::new(Mutex::new(HashMap::new())),
            learned_alternates: Arc::new(Mutex::new(HashMap::new())),
            learning_db: None,
            clearances: Arc::default(),
            playbooks: None,
            limitbreak: None,
            proxy_clients: None,
            ip_family_clients: Arc::default(),
            speculative_permits: Arc::new(tokio::sync::Semaphore::new(max_hedges)),
            rate_limiter,
        }
    }
    pub fn rate_limiter(&self) -> &HostRateController {
        &self.rate_limiter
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
    /// Attach an explicit resolved geo-locale fingerprint profile (#137).
    pub fn with_fingerprint(mut self, profile: FingerprintProfile) -> Self {
        self.options.fingerprint = Some(profile);
        self
    }
    /// Return the configured fingerprint profile, if any.
    pub fn fingerprint(&self) -> Option<&FingerprintProfile> {
        self.options.fingerprint.as_ref()
    }
    /// Resolve the effective fingerprint profile for this fetcher's current HTTP
    /// transport (configured profile if set, otherwise derived from proxy/OS).
    fn effective_fingerprint(&self) -> FingerprintProfile {
        if let Some(profile) = &self.options.fingerprint {
            return profile.clone();
        }
        let opts = self.http.options();
        let proxy = if opts.direct {
            None
        } else {
            opts.proxy.as_deref()
        };
        FingerprintProfile::resolve(proxy, &FingerprintOverrides::default())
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
            let mut warmup_domains = export.warmup_domains;
            for (dom, tiers) in export.domains {
                let warmup = warmup_domains.remove(&dom);
                map.insert(
                    dom,
                    Learned {
                        tiers,
                        warmup,
                        expires: now + self.options.learning_ttl,
                    },
                );
            }
            for (dom, warmup) in warmup_domains {
                map.insert(
                    dom,
                    Learned {
                        tiers: BTreeMap::new(),
                        warmup: Some(warmup),
                        expires: now + self.options.learning_ttl,
                    },
                );
            }
        }
        {
            let mut families = self.learned_ip_families.try_lock().map_err(|_| {
                "ip family learning is in use; attach the database before fetching".to_string()
            })?;
            for (dom, family) in export.ip_families {
                families.insert(dom, family);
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
    /// Persist one domain's homepage warmup statistics. Advisory only.
    pub(crate) fn persist_warmup(&self, domain: &str, stats: &WarmupStats) {
        if let Some(store) = &self.learning_db {
            if let Ok(store) = store.lock() {
                let _ = store.upsert_warmup(domain, stats);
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
    /// Return the learned preferred IP address family (`ipv4` / `ipv6`) for `url`'s host (Issue #135).
    pub async fn learned_ip_family(&self, url: &str) -> Option<IpFamily> {
        let dom = domain(url).ok()?;
        self.learned_ip_families.lock().await.get(&dom).copied()
    }
    /// Record and persist the working IP address family (`ipv4` / `ipv6`) for `url`'s host (Issue #135).
    pub async fn record_ip_family(&self, url: &str, family: IpFamily) {
        if let Ok(dom) = domain(url) {
            self.learned_ip_families
                .lock()
                .await
                .insert(dom.clone(), family);
            if let Some(store) = &self.learning_db {
                if let Ok(store) = store.lock() {
                    let _ = store.upsert_ip_family(&dom, family, learning::now_unix_ms());
                }
            }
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
                    warmup: None,
                    expires: now + self.options.learning_ttl,
                });
                if entry.expires <= now {
                    entry.tiers.clear();
                    entry.warmup = None;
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
                    warmup: None,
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
            .filter(|(_, v)| v.expires > now && !v.tiers.is_empty())
            .map(|(k, v)| (k.clone(), v.tiers.clone()))
            .collect();
        let warmup_domains = map
            .iter()
            .filter(|(_, v)| v.expires > now)
            .filter_map(|(k, v)| v.warmup.clone().map(|w| (k.clone(), w)))
            .collect();
        drop(map);
        let ip_families = self
            .learned_ip_families
            .lock()
            .await
            .iter()
            .map(|(k, &v)| (k.clone(), v))
            .collect();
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
            warmup_domains,
            ip_families,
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
                let warmup = export.warmup_domains.get(domain).cloned();
                map.insert(
                    domain.clone(),
                    Learned {
                        tiers: tiers.clone(),
                        warmup,
                        expires: now + self.options.learning_ttl,
                    },
                );
            }
            for (domain, warmup) in &export.warmup_domains {
                map.entry(domain.clone())
                    .and_modify(|entry| {
                        entry.warmup = Some(warmup.clone());
                        entry.expires = now + self.options.learning_ttl;
                    })
                    .or_insert_with(|| Learned {
                        tiers: BTreeMap::new(),
                        warmup: Some(warmup.clone()),
                        expires: now + self.options.learning_ttl,
                    });
            }
        }
        {
            let mut families = self.learned_ip_families.lock().await;
            for (domain, &family) in &export.ip_families {
                families.insert(domain.clone(), family);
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
    pub(crate) fn overall_budget(&self) -> Duration {
        self.options
            .timeout
            .or(self.options.request_budget)
            .unwrap_or_else(|| self.http.options().timeout)
    }

    pub async fn fetch(
        &self,
        mut request: HttpRequest,
        tier: FetchTier,
    ) -> Result<FetchResponse, FetchError> {
        let host = domain(&request.url)?;
        let fingerprint = self.effective_fingerprint();
        fingerprint.apply_to_http_request(&mut request);
        let playbook_tier = self.apply_limitbreak_playbook(&host, &mut request);
        // Learned-first alternate shortcut: when a host has a proven alternate,
        // try it directly before spending time on the primary URL (Issue #132).
        let mut tried_alternate: Option<String> = None;
        if request.method == "GET" && request.body.is_none() {
            if let Some(learned_id) = self.learned_alternate(&request.url).await {
                if let Some(mut resp) = self
                    .try_learned_alternate(&request, &host, &learned_id)
                    .await
                {
                    if resp.fingerprint.is_none() {
                        resp.fingerprint = Some(fingerprint.metadata());
                    }
                    return Ok(resp);
                }
                tried_alternate = Some(learned_id);
            }
        }

        let mut response = if tier != FetchTier::Auto {
            let budget = self.overall_budget();
            let deadline = tokio::time::Instant::now() + budget;
            let outcome = match tokio::time::timeout_at(deadline, async {
                if tier == FetchTier::Http {
                    self.attempt_http_with_warmup(&request, &mut None).await
                } else {
                    self.attempt_within(&request, tier, &mut None, Some(deadline))
                        .await
                }
            })
            .await
            {
                Ok(result) => result,
                Err(_) => Err(overall_timeout_error(budget)),
            };
            self.maybe_fallback_alternates(&request, &host, outcome, tried_alternate.as_deref())
                .await?
        } else {
            let start = match playbook_tier {
                Some(preferred) if preferred != FetchTier::Auto => preferred,
                _ => self
                    .learned_tier(&request.url)
                    .await
                    .unwrap_or(FetchTier::Http),
            };
            self.fetch_auto_internal(request, start, false, tried_alternate.as_deref())
                .await?
        };
        if response.fingerprint.is_none() {
            response.fingerprint = Some(fingerprint.metadata());
        }
        Ok(response)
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
        let fingerprint = self.effective_fingerprint();
        fingerprint.apply_to_http_request(&mut request);
        let _ = self.apply_limitbreak_playbook(&host, &mut request);
        let mut tried_alternate: Option<String> = None;
        if request.method == "GET" && request.body.is_none() {
            if let Some(learned_id) = self.learned_alternate(&request.url).await {
                if let Some(mut resp) = self
                    .try_learned_alternate(&request, &host, &learned_id)
                    .await
                {
                    if resp.fingerprint.is_none() {
                        resp.fingerprint = Some(fingerprint.metadata());
                    }
                    return Ok(resp);
                }
                tried_alternate = Some(learned_id);
            }
        }
        let mut response = self
            .fetch_auto_internal(request, start, false, tried_alternate.as_deref())
            .await?;
        if response.fingerprint.is_none() {
            response.fingerprint = Some(fingerprint.metadata());
        }
        Ok(response)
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
                    final_url: Some(resp.final_url.clone()),
                    attempts: Vec::new(),
                    waf_vendor: None,
                    retry_after_s: None,
                    deadline: None,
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
        let client = self
            .http
            .with_proxy(proxy)
            .map_err(FetchError::from)?
            .without_rate_limit_retries();
        if let Some(cache) = &self.proxy_clients {
            if let Ok(mut map) = cache.lock() {
                map.entry(proxy.to_owned())
                    .or_insert_with(|| client.clone());
            }
        }
        Ok(client)
    }

    fn http_client_for_ip_family(&self, family: IpFamily) -> Result<HttpClient, FetchError> {
        if let Ok(map) = self.ip_family_clients.lock() {
            if let Some(client) = map.get(&family) {
                return Ok(client.clone());
            }
        }
        let client = self.http.with_ip_family(family).map_err(FetchError::from)?;
        if let Ok(mut map) = self.ip_family_clients.lock() {
            map.entry(family).or_insert_with(|| client.clone());
        }
        Ok(client)
    }

    async fn send_direct_http(&self, req: &HttpRequest) -> Result<FetchResponse, FetchError> {
        let opts = self.http.options();
        let has_proxy =
            opts.proxy.is_some() || !opts.proxies.is_empty() || opts.proxy_rotator.is_some();
        let preferred = if !has_proxy && opts.ip_family.is_none() {
            self.learned_ip_family(&req.url).await
        } else {
            None
        };
        let client = match preferred {
            Some(family) => self.http_client_for_ip_family(family)?,
            None => self.http.clone(),
        };
        let resp = client
            .request(req.clone())
            .await
            .map_err(FetchError::from)?;
        if resp.ip_family_failed_over {
            if let Some(working) = resp.ip_family {
                self.record_ip_family(&req.url, working).await;
            }
        }
        Ok(FetchResponse::from(resp))
    }

    async fn http_request_once(&self, req: &HttpRequest) -> Result<FetchResponse, FetchError> {
        let Some(lb) = &self.limitbreak else {
            return self.send_direct_http(req).await;
        };
        let opts = self.http.options();
        if lb.proxies().is_empty()
            || opts.direct
            || opts.block_internal_destinations
            || opts.proxy.is_some()
        {
            return self.send_direct_http(req).await;
        }
        let Some(selection) = lb.select_proxy().map_err(FetchError::from)? else {
            return self.send_direct_http(req).await;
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
                            | FetchErrorKind::ConnectionRefused
                            | FetchErrorKind::ConnectionReset
                            | FetchErrorKind::UnexpectedEof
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
            final_url: None,
            attempts: Vec::new(),
            waf_vendor: None,
            retry_after_s: None,
            deadline: None,
        }))
    }

    async fn http_request(&self, req: &HttpRequest) -> Result<FetchResponse, FetchError> {
        let host = domain(&req.url)?;
        let budget = self
            .options
            .request_budget
            .unwrap_or_else(|| self.http.options().timeout);
        let deadline = Instant::now() + budget;
        let retry_allowed = self.http.options().retry_non_idempotent
            || matches!(
                req.method.to_ascii_uppercase().as_str(),
                "GET" | "HEAD" | "OPTIONS" | "PUT" | "DELETE"
            );
        let max_retries = self.options.max_rate_limit_retries;

        let mut total_attempts: u32 = 0;
        let mut rate_limit_waits: u32 = 0;
        let mut rate_limit_wait_ms: u64 = 0;

        for rl_attempt in 0..=max_retries {
            let (permit, pace_waits, pace_wait_ms) = self
                .rate_limiter
                .acquire(&host, deadline)
                .await
                .map_err(|exceeded| {
                    rate_limited_error(
                        None,
                        Some(rate_limit::duration_to_retry_after_secs(
                            exceeded.required_wait,
                        )),
                        "rate-limit wait exceeds remaining request deadline",
                    )
                })?;
            rate_limit_waits = rate_limit_waits.saturating_add(pace_waits);
            rate_limit_wait_ms = rate_limit_wait_ms.saturating_add(pace_wait_ms);

            let result = self.http_request_once(req).await;
            drop(permit);

            let mut resp = result?;
            total_attempts = total_attempts.saturating_add(resp.attempt_metadata.total.max(1));

            if matches!(resp.status, 429 | 503) {
                // Keep WAF-triggered 429/503 responses classified as Blocked
                // with `waf_vendor` rather than treating them as plain rate limits.
                if waf::classify_waf(resp.status, &resp.headers, &resp.body).is_some() {
                    resp.attempt_metadata = AttemptMetadata {
                        total: total_attempts,
                        rate_limit_waits,
                        rate_limit_wait_ms,
                    };
                    return Ok(resp);
                }

                let retry_after = rate_limit::parse_retry_after(&resp.headers);
                let retry_after_s = retry_after.map(rate_limit::duration_to_retry_after_secs);
                let aimd_wait = self.rate_limiter.record_rate_limited(&host, retry_after);
                let required_wait = retry_after.unwrap_or(aimd_wait);
                let remaining = deadline.saturating_duration_since(Instant::now());

                if required_wait > remaining {
                    return Err(rate_limited_error(
                        Some(resp.status),
                        retry_after_s,
                        format!(
                            "HTTP {} Retry-After ({}s) exceeds remaining request deadline",
                            resp.status,
                            rate_limit::duration_to_retry_after_secs(required_wait)
                        ),
                    ));
                }

                if rl_attempt < max_retries && retry_allowed {
                    if !required_wait.is_zero() {
                        let wait_started = Instant::now();
                        tokio::time::sleep(required_wait).await;
                        let waited =
                            wait_started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                        rate_limit_wait_ms = rate_limit_wait_ms.saturating_add(waited);
                    }
                    rate_limit_waits = rate_limit_waits.saturating_add(1);
                    continue;
                }

                if resp.status == 429 || retry_after.is_some() {
                    return Err(rate_limited_error(
                        Some(resp.status),
                        retry_after_s,
                        format!("Source rate-limited the request (HTTP {})", resp.status),
                    ));
                }

                resp.attempt_metadata = AttemptMetadata {
                    total: total_attempts,
                    rate_limit_waits,
                    rate_limit_wait_ms,
                };
                return Ok(resp);
            }

            if (200..400).contains(&resp.status) {
                self.rate_limiter.record_success(&host);
            }
            resp.attempt_metadata = AttemptMetadata {
                total: total_attempts,
                rate_limit_waits,
                rate_limit_wait_ms,
            };
            return Ok(resp);
        }

        Err(rate_limited_error(
            Some(429),
            None,
            "Source rate-limited the request after retries",
        ))
    }

    /// Follow immediate/short-delay `<meta http-equiv="refresh">` and trivial
    /// redirect-only JS stubs directly on the HTTP tier (up to
    /// [`MAX_CLIENT_REDIRECT_HOPS`]), enforcing D-042 SSRF / `safe_redirects`
    /// checks and loop detection.
    async fn http_request_following_client_redirects(
        &self,
        req: &HttpRequest,
    ) -> Result<FetchResponse, FetchError> {
        let mut current_req = req.clone();
        let origin = Url::parse(&req.url).ok();
        let mut visited = HashSet::new();
        if let Some(norm) = normalize_redirect_url(&current_req.url) {
            visited.insert(norm);
        }

        let mut response = self.http_request(&current_req).await?;
        if !self.http.options().follow_redirects || !current_req.method.eq_ignore_ascii_case("GET")
        {
            return Ok(response);
        }

        for hop in 0..=MAX_CLIENT_REDIRECT_HOPS {
            if let Some(norm) = normalize_redirect_url(&response.final_url) {
                visited.insert(norm);
            }
            if !(200..300).contains(&response.status)
                || blocked_page(response.status, &response.body)
                || challenge_detected(&response.headers, &response.body)
            {
                return Ok(response);
            }
            let Some(raw_target) = content::detect_client_redirect(
                &response.headers,
                &response.body,
                &response.final_url,
            ) else {
                return Ok(response);
            };
            let Ok(base) = Url::parse(&response.final_url) else {
                return Ok(response);
            };
            let Ok(next) = base.join(raw_target.trim()) else {
                return Ok(response);
            };
            if !matches!(next.scheme(), "http" | "https")
                || !next.username().is_empty()
                || next.password().is_some()
            {
                return Err(FetchError::new(
                    FetchErrorKind::Blocked,
                    "client-side redirect to a non-HTTP or credential-bearing URL was refused",
                    "respect the source access restrictions",
                ));
            }
            if hop >= MAX_CLIENT_REDIRECT_HOPS {
                return Err(FetchError::new(
                    FetchErrorKind::InvalidRequest,
                    format!("maximum of {MAX_CLIENT_REDIRECT_HOPS} client-side redirects exceeded"),
                    "Check for a client-side redirect loop",
                ));
            }
            let next_norm = strip_fragment(&next);
            if visited.contains(&next_norm) {
                return Err(FetchError::new(
                    FetchErrorKind::InvalidRequest,
                    "client-side redirect loop detected",
                    "Check for a circular meta refresh or JavaScript redirect",
                ));
            }
            self.check_client_redirect_target(&next).await?;
            if origin.as_ref().map(Url::origin) != Some(next.origin()) {
                current_req.headers.retain(|name, _| {
                    !name.eq_ignore_ascii_case("authorization")
                        && !name.eq_ignore_ascii_case("cookie")
                });
            }
            visited.insert(next_norm);
            current_req.url = next.to_string();
            response = self.http_request(&current_req).await?;
        }
        Ok(response)
    }

    async fn check_client_redirect_target(&self, next: &Url) -> Result<(), FetchError> {
        let opts = self.http.options();
        if opts.block_internal_destinations {
            return self
                .http
                .check_destination(next.as_str())
                .await
                .map_err(FetchError::from);
        }
        if !opts.safe_redirects {
            return Ok(());
        }
        let raw_host = next.host_str().ok_or_else(|| {
            FetchError::new(
                FetchErrorKind::InvalidRequest,
                "URL has no host",
                "provide an absolute HTTP(S) URL",
            )
        })?;
        let host = raw_host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .trim_end_matches('.')
            .to_ascii_lowercase();
        let allowed = opts.allowed_internal_hosts.iter().any(|allowed_host| {
            allowed_host
                .trim_end_matches('.')
                .eq_ignore_ascii_case(&host)
        });
        let refusal = || {
            FetchError::new(FetchErrorKind::Blocked, "redirect to an internal or private address was refused (follow_redirects=\"safe\")"
                    , "respect the source access restrictions")
        };
        if let Ok(ip) = host.parse::<std::net::IpAddr>() {
            if !allowed && rustscrapling_http::is_internal_address(ip) {
                return Err(refusal());
            }
            return Ok(());
        }
        let port = next.port_or_known_default().unwrap_or(443);
        let addresses: Vec<std::net::SocketAddr> =
            if let Some(resolver) = &opts.destination_resolver {
                resolver
                    .resolve(&host, port)
                    .await
                    .map_err(FetchError::from)?
            } else {
                tokio::net::lookup_host((host.as_str(), port))
                    .await
                    .map_err(|_| {
                        FetchError::new(
                            FetchErrorKind::Dns,
                            format!("could not resolve {host}"),
                            "check request and network",
                        )
                    })?
                    .collect()
            };
        if addresses.is_empty() {
            return Err(FetchError::new(
                FetchErrorKind::Dns,
                format!("could not resolve {host}"),
                "check request and network",
            ));
        }
        if !allowed
            && addresses
                .iter()
                .any(|addr| rustscrapling_http::is_internal_address(addr.ip()))
        {
            return Err(refusal());
        }
        Ok(())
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
        .map_err(|err| {
            FetchError::new(
                FetchErrorKind::Plugin,
                format!("challenge hook task failed: {err}"),
                "Check the LimitBreak challenge_hook plugin",
            )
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
                attempts: Vec::new(),
                source: None,
                actions: Vec::new(),
                clearance: None,
                frames: Vec::new(),
                warnings: Vec::new(),
                degraded: None,
                attempt_metadata: response.attempt_metadata,
                tier_attempts: Vec::new(),
                fingerprint: None,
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
        // A host learned on the headed tier starts with Cloudflare WAF routing
        // (D-044, D-061); without this a ladder starting at Headed would skip it.
        let mut waf_vendor = (initial == FetchTier::Headed).then_some(WafVendor::Cloudflare);
        // A host whose challenge a browser already cleared is read over HTTP
        // with that clearance first (D-049, #130). When that is not the page,
        // the plain HTTP tier would only be challenged: the ladder starts at
        // the browser.
        match self.replay_clearance(&request).await {
            Some(Replay::Page(response)) => return Ok(*response),
            Some(Replay::NeedsBrowser { cloudflare: is_cf }) => {
                if is_cf {
                    waf_vendor = Some(WafVendor::Cloudflare);
                }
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
        let overall_budget = self.overall_budget();
        let overall_deadline = tokio::time::Instant::now() + overall_budget;
        let mut first_error = None;
        let mut later_errors: Vec<String> = Vec::new();
        let mut attempts: Vec<TierAttempt> = Vec::new();
        let mut tier_attempts: Vec<TierAttemptTrace> = Vec::new();
        let mut last_url: Option<String> = Some(request.url.clone());
        let mut best_thin: Option<(usize, FetchResponse, FetchTier, u64)> = None;
        let mut last_html: Option<String> = None;
        let mut degraded_reason: Option<(String, FetchTier)> = None;
        if initial == FetchTier::Http {
            if let Some(outcome) = self
                .try_hedged_http_browser(
                    &request,
                    &mut waf_vendor,
                    &mut first_error,
                    &mut later_errors,
                    &mut attempts,
                    &mut tier_attempts,
                    &mut best_thin,
                    force_hedge,
                    overall_budget,
                    overall_deadline,
                )
                .await
            {
                match outcome {
                    hedge::HedgeResult::Finished(result) => return *result,
                    hedge::HedgeResult::Continue(next) => candidates = next,
                }
            }
        }
        // `waf_vendor` is set when a tier (or clearance replay) answered with a
        // recognized WAF challenge/block: the browser tier then goes straight
        // to Chrome with the vendor's strategy (D-041, D-061).
        for &choice in candidates {
            if choice != FetchTier::Http && self.browser.is_none() {
                break;
            }
            // A headed window is Chrome's last try at a WAF challenge whose
            // vendor strategy allows headed escalation (D-044, D-061). Any
            // other failure, or a thin page already in hand, is not worth
            // opening a window for.
            if choice == FetchTier::Headed
                && (!waf_vendor.is_some_and(|v| v.strategy().allow_headed) || best_thin.is_some())
            {
                break;
            }
            let remaining = overall_deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                let err = overall_timeout_error(overall_budget);
                if let Some((_, mut response, tier, ms)) = best_thin {
                    self.record_outcome(&request.url, tier, true, ms).await;
                    response.tier_attempts = tier_attempts;
                    return Ok(response);
                }
                return Err(err);
            }
            let started = Instant::now();
            let tier_result = if choice == FetchTier::Http {
                let http_budget =
                    auto_http_tier_budget(overall_budget, self.browser.is_some()).min(remaining);
                let tier_deadline = tokio::time::Instant::now() + http_budget;
                match tokio::time::timeout_at(
                    tier_deadline,
                    self.attempt_http_with_warmup(&request, &mut waf_vendor),
                )
                .await
                {
                    Ok(res) => res,
                    Err(_) => Err(FetchError {
                        kind: FetchErrorKind::Timeout,
                        message: format!("HTTP tier timed out after {}ms", http_budget.as_millis()),
                        hint: "increase --timeout".into(),
                        status: None,
                        final_url: None,
                        attempts: Vec::new(),
                        waf_vendor: None,
                        retry_after_s: None,
                        deadline: Some(DEADLINE_TIER_HTTP.to_owned()),
                    }),
                }
            } else {
                match tokio::time::timeout_at(
                    overall_deadline,
                    self.attempt_within(&request, choice, &mut waf_vendor, Some(overall_deadline)),
                )
                .await
                {
                    Ok(res) => res,
                    Err(_) => Err(overall_timeout_error(overall_budget)),
                }
            };
            match tier_result {
                Ok(mut response) => {
                    // HEAD carries no body by definition, so a 2xx answer is
                    // usable without a content check.
                    if request.method == "HEAD" {
                        let ms = started.elapsed().as_millis() as u64;
                        tier_attempts.push(TierAttemptTrace {
                            tier: choice,
                            outcome: "ok".into(),
                            deadline: None,
                            elapsed_ms: ms,
                        });
                        if (200..300).contains(&response.status) {
                            self.record_outcome(&request.url, choice, true, ms).await;
                        }
                        response.tier_attempts = tier_attempts;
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
                        let metrics =
                            content_metrics(&response.headers, &response.body, &response.final_url);
                        let thin = (200..300).contains(&response.status)
                            && self.options.detect_blocks
                            && metrics.is_some_and(|(visible, threshold)| visible < threshold);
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
                            tier_attempts.push(TierAttemptTrace {
                                tier: choice,
                                outcome: "thin".into(),
                                deadline: None,
                                elapsed_ms: ms,
                            });
                            let visible = metrics.map_or(0, |(v, _)| v);
                            if best_thin.as_ref().is_none_or(|(seen, ..)| visible > *seen) {
                                best_thin = Some((visible, response, choice, ms));
                            }
                            continue;
                        }
                        if thin {
                            let visible = metrics.map_or(0, |(v, _)| v);
                            if let Some((seen, mut earlier, tier, earlier_ms)) = best_thin.take() {
                                if seen > visible {
                                    tier_attempts.push(TierAttemptTrace {
                                        tier: choice,
                                        outcome: "thin".into(),
                                        deadline: None,
                                        elapsed_ms: ms,
                                    });
                                    self.record_outcome(&request.url, tier, true, earlier_ms)
                                        .await;
                                    earlier.tier_attempts = tier_attempts;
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
                        tier_attempts.push(TierAttemptTrace {
                            tier: choice,
                            outcome: "ok".into(),
                            deadline: None,
                            elapsed_ms: ms,
                        });
                        if (200..300).contains(&response.status) {
                            self.record_outcome(&request.url, choice, true, ms).await;
                        }
                        response.tier_attempts = tier_attempts;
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
                        let mut chosen = best_thin.map_or(response, |(_, thin, ..)| thin);
                        chosen.tier_attempts = tier_attempts;
                        return Ok(chosen);
                    }
                    // A refusal stays a failure, but the next tier may still
                    // serve the page. `detect_blocks=false` keeps the old
                    // "return the refusal without escalating" contract.
                    if error.kind == FetchErrorKind::Blocked && !self.options.detect_blocks {
                        response.tier_attempts = tier_attempts;
                        return Ok(response);
                    }
                    last_url = Some(response.final_url.clone());
                    let ms = started.elapsed().as_millis() as u64;
                    attempts.push(TierAttempt {
                        tier: tier_name(choice).into(),
                        ms,
                        kind: error.kind.as_str().into(),
                    });
                    if !escalatable(&error, self.options.detect_blocks) {
                        let mut error = error;
                        if error.final_url.is_none() {
                            error.final_url = last_url;
                        }
                        error.attempts = attempts;
                        return best_thin
                            .map(|(_, mut thin, ..)| {
                                if matches!(choice, FetchTier::Browser | FetchTier::Headed) {
                                    thin.degraded = Some(DegradedInfo {
                                        reason: degraded_reason_for(&error),
                                        tier_tried: tier_name(choice).into(),
                                    });
                                }
                                thin.tier_attempts = tier_attempts;
                                thin
                            })
                            .ok_or(error);
                    }
                    tier_attempts.push(TierAttemptTrace {
                        tier: choice,
                        outcome: error.kind.as_str().into(),
                        deadline: error.deadline.clone(),
                        elapsed_ms: ms,
                    });
                    if best_thin.is_some()
                        && matches!(choice, FetchTier::Browser | FetchTier::Headed)
                    {
                        degraded_reason = Some((degraded_reason_for(&error), choice));
                    }
                    self.record_outcome(&request.url, choice, false, ms).await;
                    note_failure(&mut first_error, &mut later_errors, choice, error);
                }
                Err(err) => {
                    if let Some(url) = &err.final_url {
                        last_url = Some(url.clone());
                    }
                    let ms = started.elapsed().as_millis() as u64;
                    attempts.push(TierAttempt {
                        tier: tier_name(choice).into(),
                        ms,
                        kind: err.kind.as_str().into(),
                    });
                    tier_attempts.push(TierAttemptTrace {
                        tier: choice,
                        outcome: err.kind.as_str().into(),
                        deadline: err.deadline.clone(),
                        elapsed_ms: ms,
                    });
                    if err.kind == FetchErrorKind::ThinContent {
                        self.record_outcome(&request.url, choice, false, ms).await;
                        let mut err = err;
                        if err.final_url.is_none() {
                            err.final_url = last_url;
                        }
                        err.attempts = attempts;
                        return Err(err);
                    }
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
                        let mut err = err;
                        if err.final_url.is_none() {
                            err.final_url = last_url;
                        }
                        err.attempts = attempts;
                        return best_thin
                            .map(|(_, mut thin, ..)| {
                                if matches!(choice, FetchTier::Browser | FetchTier::Headed) {
                                    thin.degraded = Some(DegradedInfo {
                                        reason: degraded_reason_for(&err),
                                        tier_tried: tier_name(choice).into(),
                                    });
                                }
                                thin.tier_attempts = tier_attempts;
                                thin
                            })
                            .ok_or(err);
                    }
                    if best_thin.is_some()
                        && matches!(choice, FetchTier::Browser | FetchTier::Headed)
                    {
                        degraded_reason = Some((degraded_reason_for(&err), choice));
                    }
                    self.record_outcome(&request.url, choice, false, ms).await;
                    note_failure(&mut first_error, &mut later_errors, choice, err);
                }
            }
        }
        if let Some((_, mut response, tier, ms)) = best_thin {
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
            if let Some((reason, tried)) = degraded_reason {
                response.degraded = Some(DegradedInfo {
                    reason,
                    tier_tried: tier_name(tried).into(),
                });
            }
            self.record_outcome(&request.url, tier, true, ms).await;
            response.tier_attempts = tier_attempts;
            return Ok(response);
        }
        if let Some(error) = first_error.as_mut() {
            if !later_errors.is_empty() {
                error.message = format!("{}; then {}", error.message, later_errors.join("; "));
            }
            if error.final_url.is_none() {
                error.final_url = last_url.clone();
            }
            error.attempts = attempts.clone();
        }
        let primary_err = first_error.unwrap_or(FetchError {
            kind: FetchErrorKind::BrowserUnavailable,
            message: "no acquisition backend available".into(),
            hint: NO_BROWSER_HINT.into(),
            status: None,
            final_url: last_url,
            attempts,
            waf_vendor: None,
            retry_after_s: None,
            deadline: None,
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
    /// The page over HTTP with a kept multi-WAF clearance, when one applies
    /// (`None` when none does). A challenge, a refusal (403/429/WAF block) or
    /// a transport error immediately evicts the clearance. A page the browser
    /// rendered more of keeps it: the clearance worked, the page needs the
    /// browser.
    async fn replay_clearance(&self, request: &HttpRequest) -> Option<Replay> {
        let egress = self.http.options().proxy.as_deref();
        let ip_family = self.learned_ip_family(&request.url).await;
        let (prepared, rendered_text, vendor) = self
            .clearances
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .prepare_for_egress_and_family(request, egress, ip_family)?;
        let client = match ip_family {
            Some(family) => self.http_client_for_ip_family(family).ok()?,
            None => self.http.clone(),
        };
        let (outcome, accepted) = match client.request(prepared).await {
            Ok(response) => {
                let response = FetchResponse::from(response);
                let waf_blocked =
                    waf::classify_waf(response.status, &response.headers, &response.body);
                let refused_status = matches!(response.status, 403 | 429);
                let defect = content_defect(
                    response.status,
                    &response.headers,
                    &response.body,
                    response.tier,
                    &response.final_url,
                );
                let two_xx = (200..300).contains(&response.status);
                if cloudflare_challenge(&response.headers, &response.body) {
                    (Replay::NeedsBrowser { cloudflare: true }, false)
                } else if refused_status || waf_blocked.is_some() {
                    let is_cf = waf_blocked == Some(WafVendor::Cloudflare)
                        || vendor == WafVendor::Cloudflare;
                    (Replay::NeedsBrowser { cloudflare: is_cf }, false)
                } else if let Some(defect) = defect {
                    if !two_xx && defect.kind != FetchErrorKind::Blocked {
                        // A definitive answer (a 404) is the answer, as on
                        // the ladder.
                        (Replay::Page(Box::new(response)), true)
                    } else {
                        let is_cf = defect.waf_vendor == Some(WafVendor::Cloudflare)
                            || vendor == WafVendor::Cloudflare;
                        (Replay::NeedsBrowser { cloudflare: is_cf }, two_xx)
                    }
                } else if thinner_than_rendered(&response.body, rendered_text) {
                    (
                        Replay::NeedsBrowser {
                            cloudflare: vendor == WafVendor::Cloudflare,
                        },
                        true,
                    )
                } else {
                    let mut response = response;
                    attach_warnings(&mut response);
                    (Replay::Page(Box::new(response)), true)
                }
            }
            Err(_) => (
                Replay::NeedsBrowser {
                    cloudflare: vendor == WafVendor::Cloudflare,
                },
                false,
            ),
        };
        let mut clearances = self
            .clearances
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if accepted {
            clearances.confirm_for_egress_and_family(&request.url, egress, ip_family);
        } else {
            clearances.refuse_for_egress_and_family(&request.url, egress, ip_family);
        }
        Some(outcome)
    }

    async fn attempt(
        &self,
        req: &HttpRequest,
        tier: FetchTier,
        waf_vendor: &mut Option<WafVendor>,
    ) -> Result<FetchResponse, FetchError> {
        self.attempt_within(req, tier, waf_vendor, None).await
    }

    /// One tier's attempt. `waf_vendor` carries what earlier tiers saw: when
    /// set, the browser is asked through [`BrowserBackend::fetch_waf`]; when
    /// this tier's own answer matches a WAF vendor, it is set for the tiers
    /// after it.
    async fn attempt_within(
        &self,
        req: &HttpRequest,
        tier: FetchTier,
        waf_vendor: &mut Option<WafVendor>,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<FetchResponse, FetchError> {
        let response: FetchResponse = match tier {
            FetchTier::Http => self.http_request_following_client_redirects(req).await,
            FetchTier::Browser | FetchTier::Headed => {
                if req.method != "GET" || req.body.is_some() {
                    return Err(FetchError {
                        kind: FetchErrorKind::InvalidRequest,
                        message: "browser tier only supports GET requests".into(),
                        hint: "use HTTP for POST or PUT".into(),
                        status: None,
                        final_url: None,
                        attempts: Vec::new(),
                        waf_vendor: None,
                        retry_after_s: None,
                        deadline: None,
                    });
                }
                let browser = self.browser.as_ref().ok_or_else(|| {
                    FetchError::new(
                        FetchErrorKind::BrowserUnavailable,
                        "browser backend not configured",
                        NO_BROWSER_HINT,
                    )
                })?;
                let headed = tier == FetchTier::Headed;
                let remaining =
                    deadline.map(|d| d.saturating_duration_since(tokio::time::Instant::now()));
                let effective_timeout = match (remaining, self.options.browser_timeout) {
                    (Some(r), Some(bt)) => Some(r.min(bt)),
                    (Some(r), None) => Some(r),
                    (None, Some(bt)) => Some(bt),
                    (None, None) => None,
                };
                let browser_fut = async {
                    match (effective_timeout, *waf_vendor) {
                        (Some(timeout), Some(vendor)) => {
                            browser
                                .fetch_waf_with_timeout(&req.url, headed, vendor, timeout)
                                .await
                        }
                        (Some(timeout), None) => {
                            browser.fetch_with_timeout(&req.url, headed, timeout).await
                        }
                        (None, Some(vendor)) => browser.fetch_waf(&req.url, headed, vendor).await,
                        (None, None) => browser.fetch(&req.url, headed).await,
                    }
                };
                let fetched = if let Some(budget) = self.options.browser_timeout {
                    tokio::time::timeout(budget, browser_fut)
                        .await
                        .map_err(|_| FetchError {
                            kind: FetchErrorKind::Timeout,
                            message: format!(
                                "browser tier timed out after {}ms",
                                budget.as_millis()
                            ),
                            hint: "increase --timeout or retry later".into(),
                            status: None,
                            final_url: None,
                            attempts: Vec::new(),
                            waf_vendor: None,
                            retry_after_s: None,
                            deadline: Some(DEADLINE_NAVIGATION.to_owned()),
                        })?
                } else {
                    browser_fut.await
                };
                let mut result = fetched.map_err(|mut err| {
                    if err.kind == FetchErrorKind::Blocked && err.waf_vendor.is_none() {
                        err.waf_vendor = *waf_vendor;
                    }
                    err
                })?;
                result.tier = tier;
                Ok(result)
            }
            FetchTier::Auto => unreachable!(),
        }?;
        // The clearance stays with the fetcher, whatever the page (D-049).
        let mut response = response;
        let clearance = response.clearance.take();
        let detected_waf = classify_waf(response.status, &response.headers, &response.body);
        let detected_challenge =
            detected_waf.is_some() || challenge_detected(&response.headers, &response.body);
        if let Some(vendor) = detected_waf {
            *waf_vendor = Some(vendor);
        } else if let Some(clearance) = clearance {
            if (200..300).contains(&response.status)
                && waf::classify_waf(response.status, &response.headers, &response.body).is_none()
            {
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
            if let Ok(decoded) = ContentInput::from(&response).decode_source() {
                if let Some(fs) =
                    frameset::fetch_frameset_html(&self.http, &decoded, &response.final_url).await
                {
                    response.body = fs.combined_html.into_bytes();
                    response
                        .headers
                        .retain(|(k, _)| !k.eq_ignore_ascii_case("content-type"));
                    response
                        .headers
                        .push(("Content-Type".into(), "text/html; charset=utf-8".into()));
                    response.frames = fs.frames;
                }
            }
            if let Some(error) = content_defect(
                response.status,
                &response.headers,
                &response.body,
                response.tier,
                &response.final_url,
            ) {
                return Err(error);
            }
            attach_warnings(&mut response);
        }
        Ok(response)
    }
}

mod hedge;
pub use hedge::DEFAULT_MAX_SPECULATIVE_HEDGES;

fn tier_name(tier: FetchTier) -> &'static str {
    match tier {
        FetchTier::Auto => "auto",
        FetchTier::Http => "http",
        FetchTier::Browser => "browser",
        FetchTier::Headed => "headed",
    }
}

pub(crate) fn overall_timeout_error(budget: Duration) -> FetchError {
    FetchError {
        kind: FetchErrorKind::Timeout,
        message: format!("fetch did not finish within {}ms", budget.as_millis()),
        hint: "increase --timeout".into(),
        status: None,
        final_url: None,
        attempts: Vec::new(),
        waf_vendor: None,
        retry_after_s: None,
        deadline: Some(DEADLINE_OVERALL.to_owned()),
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

fn attach_warnings(response: &mut FetchResponse) {
    for warning in ContentInput::from(&*response).warnings() {
        if !response.warnings.contains(&warning) {
            response.warnings.push(warning);
        }
    }
}

pub(crate) fn degraded_reason_for(error: &FetchError) -> String {
    match error.kind {
        FetchErrorKind::Timeout => "browser_timeout".into(),
        FetchErrorKind::BrowserUnavailable => "browser_unavailable".into(),
        _ => format!("browser_{}", error.kind.as_str()),
    }
}

fn is_connection_refused(message: &str) -> bool {
    rustscrapling_http::is_connection_refused_message(&message.to_ascii_lowercase())
}

fn is_tls_certificate_error(message: &str) -> bool {
    rustscrapling_http::is_tls_cert_verification_error(&message.to_ascii_lowercase())
}

fn rate_limited_error(
    status: Option<u16>,
    retry_after_s: Option<u64>,
    message: impl Into<String>,
) -> FetchError {
    FetchError {
        kind: FetchErrorKind::RateLimited,
        message: message.into(),
        hint: "Wait for Retry-After or lower request rate".into(),
        status,
        final_url: None,
        attempts: Vec::new(),
        waf_vendor: None,
        retry_after_s,
        deadline: None,
    }
}
fn escalatable(error: &FetchError, detect_blocks: bool) -> bool {
    match error.kind {
        FetchErrorKind::Blocked => {
            detect_blocks
                && error.status.is_some()
                && error.waf_vendor.is_none_or(WafVendor::browser_bypassable)
        }
        // DNS failures, TLS certificate verification failures, and connection
        // refused will fail in the browser tier too; return the HTTP error
        // immediately (#124). TLS handshake failures (alert, EOF, reset,
        // fingerprint rejection) remain escalatable so real Chrome TLS can
        // succeed (#151).
        FetchErrorKind::Dns | FetchErrorKind::ConnectionRefused => false,
        FetchErrorKind::Tls | FetchErrorKind::TlsHandshake => {
            !is_tls_certificate_error(&error.message)
        }
        FetchErrorKind::Transport => !is_connection_refused(&error.message),
        FetchErrorKind::Timeout
        | FetchErrorKind::ConnectionReset
        | FetchErrorKind::UnexpectedEof
        | FetchErrorKind::Proxy
        | FetchErrorKind::Browser
        | FetchErrorKind::BrowserUnavailable
        | FetchErrorKind::Empty
        | FetchErrorKind::NeedsRendering
        | FetchErrorKind::RenderFailed
        | FetchErrorKind::DecodeFailed => true,
        _ => false,
    }
}

fn domain(input: &str) -> Result<String, FetchError> {
    let parsed = Url::parse(input).map_err(|_| {
        FetchError::new(
            FetchErrorKind::InvalidRequest,
            "invalid URL",
            "provide an absolute HTTP(S) URL",
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(FetchError::new(
            FetchErrorKind::InvalidRequest,
            "unsupported URL scheme",
            "only HTTP and HTTPS are supported",
        ));
    }
    parsed
        .host_str()
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| {
            FetchError::new(
                FetchErrorKind::InvalidRequest,
                "missing hostname",
                "provide a URL hostname",
            )
        })
}

/// Maximum client-side (`<meta http-equiv="refresh">` / trivial JS redirect)
/// hops followed directly on the HTTP tier.
const MAX_CLIENT_REDIRECT_HOPS: usize = 3;

/// Minimum visible text an HTML page must carry before the HTTP tier is
/// trusted. A JavaScript shell or an unrecognised interstitial renders far
/// less, so the browser is tried; if the browser also finds little, the HTTP
/// response is still returned rather than turning a usable page into an error.
const MIN_USEFUL_TEXT: usize = content::MIN_USEFUL_TEXT_LATIN;

fn strip_fragment(url: &Url) -> String {
    let mut normalized = url.clone();
    normalized.set_fragment(None);
    normalized.into()
}

fn normalize_redirect_url(raw: &str) -> Option<String> {
    Url::parse(raw).ok().map(|u| strip_fragment(&u))
}

/// What a replay with a WAF clearance gave (D-049, #130).
enum Replay {
    /// The page, to return as it is.
    Page(Box<FetchResponse>),
    /// Not the page; plain HTTP would not get it either.
    NeedsBrowser { cloudflare: bool },
}

/// A replayed page that runs scripts and reads less than its calibrated useful
/// threshold, or less than the browser read on this same page when that was
/// shorter: rendering filled it, and HTTP cannot stand in for it. The
/// browser's measure is the page's own; another page of the host is judged by
/// the general threshold.
fn thinner_than_rendered(body: &[u8], rendered_text: Option<usize>) -> bool {
    let Some((text, threshold)) = content_metrics(&[], body, "") else {
        return false;
    };
    let needed = rendered_text.map_or(threshold, |rendered| threshold.min(rendered * 9 / 10));
    text < needed && content::has_executable_script(&String::from_utf8_lossy(body))
}

/// Information-weighted content score and calibrated usability threshold for
/// an HTML body, or `None` when the body is not HTML.
///
/// Decodes with declared charset when headers are available so Shift_JIS/EUC-JP
/// Japanese pages are scored accurately alongside UTF-8 pages.
pub(crate) fn content_metrics(
    headers: &[(String, String)],
    body: &[u8],
    url: &str,
) -> Option<(usize, usize)> {
    let visible = visible_text_len(body)?;
    if visible >= MIN_USEFUL_TEXT * 10 {
        return Some((visible, MIN_USEFUL_TEXT));
    }
    let decoded = ContentInput::new(200, headers, body, FetchTier::Http, url)
        .decode_source()
        .ok();
    let source = decoded
        .as_deref()
        .map(std::borrow::Cow::Borrowed)
        .unwrap_or_else(|| String::from_utf8_lossy(body));
    let (score, threshold) =
        rustscrapling_extract::extract(&source, rustscrapling_extract::ExtractOptions::default())
            .map(|page| {
                let weighted = content::effective_text_score(&page.markdown);
                let score = weighted.max(page.stats.page_chars);
                let threshold = content::useful_text_threshold(&page.markdown);
                (score, threshold)
            })
            .unwrap_or((visible, MIN_USEFUL_TEXT));
    Some((score, threshold))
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
    content_metrics(&[], body, "").map(|(score, _)| score)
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
    let source = String::from_utf8_lossy(body);
    let bytes = source.as_bytes();
    const SCRIPT: &[u8] = b"<script";
    const SCRIPT_END: &[u8] = b"</script";
    const STYLE: &[u8] = b"<style";
    const STYLE_END: &[u8] = b"</style";
    let mut count = 0usize;
    let mut skipping: u8 = 0;
    let mut index = 0;
    let mut text_start = 0;
    while index < bytes.len() {
        let rest = &bytes[index..];
        let starts_ci = |needle: &[u8]| {
            rest.len() >= needle.len() && rest[..needle.len()].eq_ignore_ascii_case(needle)
        };
        if starts_ci(SCRIPT) {
            if skipping == 0 && text_start < index {
                count += content::meaningful_char_count(&source[text_start..index]);
            }
            skipping = 2;
            index += SCRIPT.len();
            text_start = index;
            continue;
        }
        if starts_ci(SCRIPT_END) {
            skipping = 0;
            index += SCRIPT_END.len();
            text_start = index;
            continue;
        }
        if starts_ci(STYLE) {
            if skipping == 0 && text_start < index {
                count += content::meaningful_char_count(&source[text_start..index]);
            }
            skipping = 3;
            index += STYLE.len();
            text_start = index;
            continue;
        }
        if starts_ci(STYLE_END) {
            skipping = 0;
            index += STYLE_END.len();
            text_start = index;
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
            if skipping == 0 && text_start < index {
                count += content::meaningful_char_count(&source[text_start..index]);
            }
            skipping = 1;
        } else if byte == b'>' {
            skipping = 0;
            text_start = index + 1;
        }
        index += 1;
    }
    if skipping == 0 && text_start < bytes.len() {
        count += content::meaningful_char_count(&source[text_start..]);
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
mod tests;
