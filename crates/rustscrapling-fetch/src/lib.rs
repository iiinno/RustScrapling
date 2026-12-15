//! Shared acquisition policy: pooled HTTP, optional CDP browser fallback,
//! and a 24-hour per-host success memory. This is a library for the daemon
//! and CLI, not an HTTP server.

// `FetchError` carries public diagnostic fields from #127, #134, and #147
// (`final_url`, `attempts`, `retry_after_s`, `deadline`) and now spans 144 bytes.
#![allow(clippy::result_large_err)]

pub mod app_client;
pub mod archive;
pub mod auth;
pub mod auth_runtime;
pub mod auth_sso;
pub mod clearance;
mod content;
pub use content::{
    content_defect, detect_client_redirect, effective_text_score, is_cjk_char,
    is_direct_markdown_response, is_interstitial, useful_text_threshold, ContentInput,
    DecodedContent, THIN_CONTENT_WARNING_CHARS,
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

pub mod distill;
pub mod fingerprint;
pub mod frameset;
pub mod handoff;
pub mod har_adapter;
mod ladder;
pub mod learning;
pub mod limitbreak;
pub mod login_wall;
pub mod mirror_router;
pub mod persona;
pub mod playbook;
pub mod plugins;
mod private_file;
pub mod rate_limit;
pub mod response;
pub mod ssr;
pub mod sticky_proxy;
pub mod transport_profile;
mod types;
pub(crate) mod util;
pub mod vault;
pub mod waf;
pub mod warmup;

pub(crate) use ladder::{blocked_page, NO_BROWSER_HINT};
pub use ladder::{
    cloudflare_challenge, fallback_note, ladder_page_improves, ladder_page_reason, BrowserLadder,
    FallbackNote, FallbackReason, FALLBACK_PROTOCOL_KEY,
};
pub use types::{
    auto_http_tier_budget, effective_auto_http_tier_budget, AttemptMetadata, BrowserBackend,
    BrowserFuture, DegradedInfo, FetchAttempt, FetchAttemptKind, FetchError, FetchErrorKind,
    FetchOptions, FetchResponse, FetchTier, PerformedAction, PerformedActionKind, TierAttempt,
    TierAttemptTrace, AUTO_HTTP_TIER_CAP, DEADLINE_NAVIGATION, DEADLINE_OVERALL,
    DEADLINE_TIER_HTTP,
};

pub use app_client::{
    classify_http_status_fallback, detect_cert_pinning_from_probe_error, execute_app_fetch,
    extract_structured_and_markdown, infer_response_mapping, is_secret_header,
    is_secret_query_param, learn_from_har_str, record_app_outcome_in_learning,
    redact_secrets_from_json, redact_secrets_from_str, AppAdapterHealth, AppAdapterStore,
    AppCaptureError, AppClientAdapter, AppExtractedContent, AppFallbackReason, AppFallbackSignal,
    AppFetchOutcome, AppHealthStatus, AppIdentity, AppPlatform, EndpointTemplate, ExtractedSecret,
    LearnOptions, LearnResult, ResponseFieldMapping, SchemaDriftError, VaultSecretRef,
    APP_ADAPTER_SCHEMA_VERSION, APP_STORE_DIR_ENV,
};
pub use archive::{
    ArchiveMetadata, WAYBACK_BASE_URL_ENV, WAYBACK_CDX_URL_ENV, WAYBACK_WEB_BASE_ENV,
};
pub use auth::{
    AuthCookie, AuthGrant, AuthMetadata, AuthProfileLock, AuthProvider, AuthStore,
    PlaybookAuthSpec, AUTH_DIR_ENV, AUTH_ENABLED_ENV, DEFAULT_AUTH_SESSION,
};
pub use auth_runtime::{
    auth_learning_key, build_cookie_header, AuthBrowserProvider, AuthCookiesFuture,
    AuthFetchFuture, AuthRuntime, AuthRuntimeConfig, AuthSsoFuture, SsoAttemptOutcome,
    DEFAULT_AUTH_MAX_CONCURRENT, DEFAULT_AUTH_MIN_INTERVAL,
};
pub use auth_sso::{
    classify_provider_page, extract_sso_action_url, sso_button_candidates, sso_outcome_for_page,
    ProviderPageState, SsoButtonCandidate, SsoCandidateSource,
};
pub use clearance::Clearance;
pub use distill::{
    distill_from_exchanges, execute_distilled_playbook, CapturedExchange, DistillCandidate,
    DistillError, DistillOptions, DistillReplayOutput, DistillResult, DistillStore,
    DistilledEndpoint, DistilledPlaybook, DEFAULT_MIN_DISTILL_SCORE, DISTILL_DIR_ENV,
    DISTILL_SCHEMA_VERSION,
};
pub use fingerprint::{
    FingerprintMetadata, FingerprintOverrides, FingerprintProfile, OfflineGeoIp, OsEnvironment,
    ResolvedGeoIp, GEOIP_DB_ENV,
};
pub use frameset::{
    extract_same_origin_frame_urls, fetch_frameset_html, FrameSummary, FramesetResult, MAX_FRAMES,
    MAX_FRAME_DEPTH,
};
pub use handoff::{HandoffCookie, SessionHandoff};
pub use har_adapter::{
    compile_har, execute_adapter, is_noise_url, is_sensitive_header_name, is_sensitive_query_param,
    map_item, parse_link_header_rel, render_items_html, render_items_markdown, resolve_dot_path,
    validate_response_schema, AdapterAuthRef, AdapterBroken, AdapterItem, AdapterRunOptions,
    AdapterRunResult, AdapterStore, CompiledHarAdapter, DriftDetail, DriftKind, ExtractedSecrets,
    FieldMapping, HarCompileOptions, HarCompileStats, JsonValueType, PaginationStrategy,
    SchemaFingerprint, SecretSlot, SecretSlotKind, SiteAdapter, ADAPTER_DIR_ENV,
    ADAPTER_SCHEMA_VERSION,
};
pub use learning::{
    AlternateStats, BanditRecommendation, LearnedExport, LearningStore, TierStats, Ucb1ArmScore,
    WarmupPreference, WarmupStats,
};
pub use limitbreak::{
    ChallengeResolution, CompiledPlaybook, LimitBreakConfig, LimitBreakError, LimitBreakProfile,
    LimitBreakReceipt, LimitBreakRuntime, LimitBreakStatus, PlaybookIndex, ProfileSpec,
    ProxySelection, ProxyStats, WeightedProxyRotator,
};
pub use login_wall::{detect_login_wall, is_login_url, LoginWallReason};
pub use mirror_router::{
    api_pacing_profile_for_url, builtin_mirror_rules, MirrorAttempt, MirrorConfig, MirrorFormat,
    MirrorHealthSnapshot, MirrorMetadata, MirrorRouter, MirrorRule, ResolvedMirrorCandidate,
    DEFAULT_POLITE_MAILTO, MIRROR_CONFIG_ENV, POLITE_MAILTO_ENV,
};
pub use persona::{
    diff_personas, BrowserFamily, ClientHints, HardwareSignals, OsFamily, Persona,
    PersonaAuditReport, PersonaError, PersonaIssue, PersonaLayerSummary, PersonaMetadata,
    PersonaSeverity, PersonaSignalDiff, Viewport, BUILTIN_PRESET_NAMES,
};
pub use playbook::{AlternateFormat, AlternateRule, AlternateTrigger, ResponseSource};
pub use plugins::{
    FetchHandlerError, FetchHandlerErrorKind, FetchHandlerOutput, FetchHandlerWhen,
    PlaybookScrollSpec, PlaybookSpec, PluginKind, PluginManifest, PluginProtocol, PluginRegistry,
    PluginRequest, PluginResponse, PLUGIN_CONTRACT_VERSION,
};
pub use rate_limit::{
    parse_retry_after, parse_retry_after_value, parse_robots_crawl_delay, AimdConfig,
    HostAimdSnapshot, HostRateController,
};
pub use response::{
    AdaptiveConfig, FollowOptions, FollowRequest, RelocateTarget, RequestContext, Response,
    ResponseError, ResponseInit, Selected, SimilarOptions,
};
pub use rustscrapling_http::IpFamily;
pub use ssr::{
    extract_primary_source_meta, extract_rsc_flight, extract_ssr_hydration,
    has_academic_citation_markers, has_rsc_flight_markers, has_ssr_markers, AlternateLink,
    PrimarySourceMeta, SsrHydrationResult, SsrPayloadKind,
};
pub use sticky_proxy::{
    ProxyClass, StickyBindingInfo, StickyProxyRouter, DEFAULT_STICKY_TTL, STICKY_PROXIES_ENV,
};
pub use transport_profile::{
    audit_transport_alignment, h2_setting_name, is_grease_u16, parse_http2_client_frames,
    parse_tls_client_hello, Http2Setting, Http2TransportProfile, Http3TransportFlags,
    ObservedHttp2Signals, ObservedTlsSignals, ObservedTransportSignals, TlsTransportProfile,
    TransportAuditIssue, TransportAuditReport, TransportProfile, TransportProfileError,
    H2_SETTING_ENABLE_PUSH, H2_SETTING_HEADER_TABLE_SIZE, H2_SETTING_INITIAL_WINDOW_SIZE,
    H2_SETTING_MAX_CONCURRENT_STREAMS, H2_SETTING_MAX_FRAME_SIZE, H2_SETTING_MAX_HEADER_LIST_SIZE,
    H2_SETTING_NO_RFC7540_PRIORITIES, HTTP2_CLIENT_PREFACE, TRANSPORT_PROFILE_SCHEMA_VERSION,
};
pub use vault::{LocalVault, VaultAuditRecord, VaultConfig};
pub use waf::{
    classify_challenge, classify_challenge_with_url, classify_waf, classify_waf_detailed,
    classify_waf_mid_response, classify_waf_with_url, ChallengeDiagnostic, ChallengeKind,
    WafClassification, WafConfidence, WafStrategy, WafVendor,
};
pub use warmup::{
    TrustWarmupHop, TrustWarmupMetadata, TRUST_WARMUP_MAX_DELAY_MS, TRUST_WARMUP_MAX_HOPS,
    TRUST_WARMUP_MIN_DELAY_MS,
};

#[derive(Clone)]
pub(crate) struct Learned {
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
    /// Opt-in authenticated acquisition runtime (#122 M1/M2). `None` by default.
    auth: Option<Arc<AuthRuntime>>,
    /// Opt-in public mirror & native endpoint router (#303). `None` by default.
    mirror_router: Option<Arc<MirrorRouter>>,
    /// Opt-in Auto-API Distiller store for Ladder Rung 0 promotion (#287). `None` by default.
    distill_store: Option<Arc<DistillStore>>,
    /// Opt-in HAR-to-API compiled adapter store (#309). `None` by default.
    adapter_store: Option<Arc<AdapterStore>>,
}
impl Fetcher {
    pub fn new(http: HttpClient, options: FetchOptions) -> Self {
        let max_hedges = options.max_speculative_hedges;
        let rate_limiter = HostRateController::new(options.aimd.clone());
        let mirror_router = options
            .mirror_routing
            .then(|| Arc::new(MirrorRouter::default()));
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
            auth: None,
            mirror_router,
            distill_store: None,
            adapter_store: None,
        }
    }
    pub fn rate_limiter(&self) -> &HostRateController {
        &self.rate_limiter
    }
    /// Attach a shared [`HostRateController`] so multiple fetchers (e.g. batch
    /// workers) coordinate per-host AIMD pacing and backoff state.
    pub fn with_rate_limiter(mut self, rate_limiter: HostRateController) -> Self {
        self.rate_limiter = rate_limiter;
        self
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
        let needs_proxy_pool =
            !runtime.proxies().is_empty() || runtime.sticky_router().is_configured();
        self.limitbreak = Some(runtime);
        if needs_proxy_pool {
            self.proxy_clients = Some(Arc::new(std::sync::Mutex::new(HashMap::new())));
        }
        self
    }
    pub fn limitbreak(&self) -> Option<&Arc<LimitBreakRuntime>> {
        self.limitbreak.as_ref()
    }
    /// Attach an opt-in authenticated acquisition runtime (#122 M1/M2).
    /// Ungranted domains bypass it completely with zero overhead.
    pub fn with_auth(mut self, runtime: Arc<AuthRuntime>) -> Self {
        self.auth = Some(runtime);
        self
    }
    pub fn auth_runtime(&self) -> Option<&Arc<AuthRuntime>> {
        self.auth.as_ref()
    }
    /// Attach an explicit [`MirrorRouter`] for login-free public mirror & native
    /// endpoint routing (#303).
    pub fn with_mirror_router(mut self, router: Arc<MirrorRouter>) -> Self {
        self.mirror_router = Some(router);
        self
    }
    pub fn mirror_router(&self) -> Option<&Arc<MirrorRouter>> {
        self.mirror_router.as_ref()
    }
    /// Attach an Auto-API Distiller [`DistillStore`] to enable Ladder Rung 0
    /// pure-HTTP/2 API replay with automatic fallback (#287).
    pub fn with_distill_store(mut self, store: Arc<DistillStore>) -> Self {
        self.distill_store = Some(store);
        self
    }
    pub fn distill_store(&self) -> Option<&Arc<DistillStore>> {
        self.distill_store.as_ref()
    }
    /// Attach a HAR-to-API [`AdapterStore`] to enable API-layer site adapter
    /// execution ahead of HTTP/browser tiers with learning stats & fallback (#309).
    pub fn with_adapter_store(mut self, store: Arc<AdapterStore>) -> Self {
        self.adapter_store = Some(store);
        self
    }
    pub fn adapter_store(&self) -> Option<&Arc<AdapterStore>> {
        self.adapter_store.as_ref()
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
    pub(crate) fn effective_fingerprint(&self) -> FingerprintProfile {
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
    pub(crate) fn overall_budget(&self) -> Duration {
        self.options
            .timeout
            .or(self.options.request_budget)
            .unwrap_or_else(|| self.http.options().timeout)
    }
}

mod escalate;
mod fetcher_auto;
mod fetcher_http;
mod fetcher_learning;
mod hedge;

pub use escalate::challenge_detected;
pub(crate) use escalate::{
    content_metrics, content_text_len, degraded_reason_for, domain, escalatable, is_challenge,
    note_failure, overall_timeout_error, tier_name, visible_text_len, MIN_USEFUL_TEXT,
};
pub use hedge::DEFAULT_MAX_SPECULATIVE_HEDGES;

#[cfg(test)]
mod tests;
