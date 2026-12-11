//! Public acquisition types, traits, options, and ergonomic constructors.

use crate::blocked_page;
use crate::clearance::Clearance;
use crate::content::content_defect;
use crate::fingerprint::{FingerprintMetadata, FingerprintProfile};
use crate::frameset::FrameSummary;
use crate::hedge::env_max_speculative_hedges;
use crate::playbook::ResponseSource;
use crate::rate_limit::AimdConfig;
use crate::waf::WafVendor;
use rustscrapling_http::{ErrorKind as HttpErrorKind, HttpError, HttpResponse};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

pub type BrowserFuture<'a> =
    Pin<Box<dyn Future<Output = Result<FetchResponse, FetchError>> + Send + 'a>>;

/// Deadline label emitted on timeout errors when browser navigation or
/// post-load selector wait expires (#147).
pub const DEADLINE_NAVIGATION: &str = "navigation";
/// Deadline label emitted on timeout errors when the HTTP tier's share of an
/// `auto` fetch (or a direct HTTP request) expires (#147).
pub const DEADLINE_TIER_HTTP: &str = "tier_http";
/// Deadline label emitted on timeout errors when the overall command/fetch
/// deadline expires (#147).
pub const DEADLINE_OVERALL: &str = "overall";
/// Maximum share of the overall budget given to the HTTP tier in `auto` mode
/// when a browser fallback is available (#147).
pub const AUTO_HTTP_TIER_CAP: Duration = Duration::from_secs(15);

/// Compute the HTTP tier's bounded timeout budget in `auto` mode (#147).
///
/// When a browser backend is available, HTTP receives at most 1/3 of the
/// overall budget, capped at [`AUTO_HTTP_TIER_CAP`] (15 s), so a hung HTTP
/// server cannot consume the entire deadline before the browser tier runs.
/// When no browser is available, HTTP gets the full overall budget.
pub fn auto_http_tier_budget(overall: Duration, has_browser: bool) -> Duration {
    if !has_browser {
        return overall;
    }
    let share = overall / 3;
    let bounded = share.min(AUTO_HTTP_TIER_CAP);
    if bounded.is_zero() && !overall.is_zero() {
        Duration::from_millis(1)
    } else {
        bounded
    }
}

/// Resolve the effective HTTP tier budget in `auto` mode, honoring an optional
/// caller-specified `http_tier_timeout` cap while still respecting `overall` (#285).
pub fn effective_auto_http_tier_budget(
    overall: Duration,
    has_browser: bool,
    http_tier_timeout: Option<Duration>,
) -> Duration {
    if !has_browser {
        return overall;
    }
    match http_tier_timeout {
        Some(custom) => {
            let bounded = custom.min(overall);
            if bounded.is_zero() && !overall.is_zero() {
                Duration::from_millis(1)
            } else {
                bounded
            }
        }
        None => auto_http_tier_budget(overall, true),
    }
}

/// Record of one tier attempt during an acquisition (#147).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TierAttemptTrace {
    pub tier: FetchTier,
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<String>,
    pub elapsed_ms: u64,
}

/// A CDP backend can implement this without owning the fetch policy.
pub trait BrowserBackend: Send + Sync {
    fn fetch<'a>(&'a self, url: &'a str, headed: bool) -> BrowserFuture<'a>;

    /// Fetch a page already seen behind a Cloudflare challenge. A backend with
    /// several engines sends it straight to the one that can clear the
    /// challenge (D-041); a single engine fetches it as any other page.
    fn fetch_cloudflare<'a>(&'a self, url: &'a str, headed: bool) -> BrowserFuture<'a> {
        self.fetch(url, headed)
    }

    /// Fetch a page already seen behind a specific WAF vendor (#129). A backend
    /// with several engines routes it straight to Chrome with the vendor's
    /// challenge-settle strategy; single-engine or legacy backends fall back to
    /// [`Self::fetch_cloudflare`].
    fn fetch_waf<'a>(&'a self, url: &'a str, headed: bool, vendor: WafVendor) -> BrowserFuture<'a> {
        let _ = vendor;
        self.fetch_cloudflare(url, headed)
    }

    /// Fetch with an explicit remaining budget from the unified overall
    /// deadline (#147). Backends that do not override this fall back to
    /// [`Self::fetch`].
    fn fetch_with_timeout<'a>(
        &'a self,
        url: &'a str,
        headed: bool,
        _timeout: Duration,
    ) -> BrowserFuture<'a> {
        self.fetch(url, headed)
    }

    /// Fetch a Cloudflare-challenged page with an explicit remaining budget
    /// from the unified overall deadline (#147).
    fn fetch_cloudflare_with_timeout<'a>(
        &'a self,
        url: &'a str,
        headed: bool,
        _timeout: Duration,
    ) -> BrowserFuture<'a> {
        self.fetch_cloudflare(url, headed)
    }

    /// Fetch a WAF-challenged page with an explicit remaining budget from the
    /// unified overall deadline (#147, #129).
    fn fetch_waf_with_timeout<'a>(
        &'a self,
        url: &'a str,
        headed: bool,
        vendor: WafVendor,
        _timeout: Duration,
    ) -> BrowserFuture<'a> {
        self.fetch_waf(url, headed, vendor)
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

/// Kind of attempt recorded in [`FetchResponse::attempts`] (Issue #131).
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FetchAttemptKind {
    Initial,
    HomepageWarmup,
    TrustWarmup,
    WarmupRetry,
    Escalation,
}

/// Ordered attempt record attached to [`FetchResponse::attempts`].
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct FetchAttempt {
    pub kind: FetchAttemptKind,
    pub tier: FetchTier,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    pub success: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Kind of pre-extraction browser interaction performed before DOM capture (#133).
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PerformedActionKind {
    Consent,
    Expand,
    Scroll,
}

/// One pre-extraction browser interaction recorded in output metadata (#133).
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct PerformedAction {
    pub kind: PerformedActionKind,
    pub target: String,
}

/// Recorded on a [`FetchResponse`] when an upper tier (such as the browser)
/// timed out or failed and the fetcher carried over an earlier usable HTTP
/// result (#124).
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct DegradedInfo {
    pub reason: String,
    pub tier_tried: String,
}

/// Summary of acquisition attempts and rate-limit waits recorded on a fetch (#134).
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
pub struct AttemptMetadata {
    /// Total number of attempts performed (1 for a first-try success).
    pub total: u32,
    /// Number of waits performed due to `Retry-After` or AIMD pacing.
    pub rate_limit_waits: u32,
    /// Cumulative milliseconds spent waiting due to `Retry-After` or AIMD pacing.
    pub rate_limit_wait_ms: u64,
}

impl Default for AttemptMetadata {
    fn default() -> Self {
        Self {
            total: 1,
            rate_limit_waits: 0,
            rate_limit_wait_ms: 0,
        }
    }
}

/// Structured result returned by a fetch tier.
///
/// Construct via [`FetchResponse::new`] and its `with_*` builders rather than a
/// struct literal (`#[non_exhaustive]` enforces this outside `rustscrapling-fetch`).
/// When adding a new field, update this struct, default it in [`FetchResponse::new`],
/// and expose a `with_*` builder here so call sites across the workspace stay untouched (#184).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct FetchResponse {
    pub status: u16,
    pub final_url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub tier: FetchTier,
    pub protocol: Option<String>,
    /// Ordered record of fetch and homepage-warmup attempts made for this response.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attempts: Vec<FetchAttempt>,
    /// Populated whenever content was served from an alternate endpoint (#132).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ResponseSource>,
    /// Pre-extraction browser actions performed before final DOM capture (#133).
    /// Omitted when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<PerformedAction>,
    /// Cloudflare clearance the browser tier collected (D-049). The fetcher
    /// keeps it and takes it off the response: it is never serialized or
    /// handed back.
    #[serde(skip)]
    pub clearance: Option<Clearance>,
    /// Per-frame attribution when a `<frameset>`-only page was expanded (#126).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frames: Vec<FrameSummary>,
    /// Non-fatal quality warnings observed on an accepted response (e.g.
    /// `"thin_content"`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Present when an upper tier failed or timed out and an earlier usable
    /// lower-tier response was carried over (#124).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degraded: Option<DegradedInfo>,
    /// Attempt count and rate-limit wait metadata for this response (#134).
    #[serde(default)]
    pub attempt_metadata: AttemptMetadata,
    /// Ordered trace of tier attempts made to produce this response (#147).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tier_attempts: Vec<TierAttemptTrace>,
    /// Resolved geo-locale fingerprint metadata applied to this fetch (#137).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<FingerprintMetadata>,
    /// Bounded XHR/fetch JSON payloads captured during browser navigation for
    /// Dual-Path extraction (#67).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub captured_json: Vec<rustscrapling_extract::CapturedJson>,
    /// Cookie-value-free metadata emitted on authenticated fetches (#122 §4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<crate::auth::AuthMetadata>,
    /// Archive provenance metadata when served via `--archive-fallback` (#300).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<crate::archive::ArchiveMetadata>,
    /// Trust warm-up multi-hop trail metadata when `--warmup` is enabled (#308).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warmup: Option<crate::warmup::TrustWarmupMetadata>,
    /// Mirror provenance metadata when served via `--mirror` / `MirrorRouter` (#303).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror: Option<crate::mirror_router::MirrorMetadata>,
}
impl FetchResponse {
    /// Construct a [`FetchResponse`] with optional diagnostic/metadata fields
    /// initialized to defaults (see `AGENTS.md`: prefer constructors over
    /// struct literals so future fields do not break downstream call sites).
    pub fn new(
        status: u16,
        final_url: impl Into<String>,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        tier: FetchTier,
    ) -> Self {
        Self {
            status,
            final_url: final_url.into(),
            headers,
            body,
            tier,
            protocol: None,
            attempts: Vec::new(),
            source: None,
            actions: Vec::new(),
            clearance: None,
            frames: Vec::new(),
            warnings: Vec::new(),
            degraded: None,
            attempt_metadata: AttemptMetadata::default(),
            tier_attempts: Vec::new(),
            fingerprint: None,
            captured_json: Vec::new(),
            auth: None,
            archive: None,
            warmup: None,
            mirror: None,
        }
    }

    pub fn with_protocol(mut self, protocol: impl Into<String>) -> Self {
        self.protocol = Some(protocol.into());
        self
    }

    pub fn with_optional_protocol(mut self, protocol: Option<String>) -> Self {
        self.protocol = protocol;
        self
    }

    pub fn with_clearance(mut self, clearance: Option<Clearance>) -> Self {
        self.clearance = clearance;
        self
    }

    pub fn with_attempts(mut self, attempts: Vec<FetchAttempt>) -> Self {
        self.attempts = attempts;
        self
    }

    pub fn with_source(mut self, source: Option<ResponseSource>) -> Self {
        self.source = source;
        self
    }

    pub fn with_actions(mut self, actions: Vec<PerformedAction>) -> Self {
        self.actions = actions;
        self
    }

    pub fn with_frames(mut self, frames: Vec<FrameSummary>) -> Self {
        self.frames = frames;
        self
    }

    pub fn with_warnings(mut self, warnings: Vec<String>) -> Self {
        self.warnings = warnings;
        self
    }

    pub fn with_degraded(mut self, degraded: Option<DegradedInfo>) -> Self {
        self.degraded = degraded;
        self
    }

    pub fn with_attempt_metadata(mut self, attempt_metadata: AttemptMetadata) -> Self {
        self.attempt_metadata = attempt_metadata;
        self
    }

    pub fn with_tier_attempts(mut self, tier_attempts: Vec<TierAttemptTrace>) -> Self {
        self.tier_attempts = tier_attempts;
        self
    }

    pub fn with_fingerprint(mut self, fingerprint: Option<FingerprintMetadata>) -> Self {
        self.fingerprint = fingerprint;
        self
    }

    pub fn with_captured_json(
        mut self,
        captured_json: Vec<rustscrapling_extract::CapturedJson>,
    ) -> Self {
        self.captured_json = captured_json;
        self
    }

    pub fn with_auth(mut self, auth: Option<crate::auth::AuthMetadata>) -> Self {
        self.auth = auth;
        self
    }

    pub fn with_archive(mut self, archive: Option<crate::archive::ArchiveMetadata>) -> Self {
        self.archive = archive;
        self
    }

    pub fn with_warmup(mut self, warmup: Option<crate::warmup::TrustWarmupMetadata>) -> Self {
        self.warmup = warmup;
        self
    }
    pub fn with_mirror(mut self, mirror: Option<crate::mirror_router::MirrorMetadata>) -> Self {
        self.mirror = mirror;
        self
    }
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
        Self::new(r.status, r.final_url, r.headers, r.body, FetchTier::Http)
            .with_protocol(r.http_version)
            .with_attempt_metadata(AttemptMetadata {
                total: r.attempts.max(1),
                rate_limit_waits: 0,
                rate_limit_wait_ms: 0,
            })
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FetchErrorKind {
    InvalidRequest,
    Timeout,
    Dns,
    Tls,
    TlsHandshake,
    ConnectionRefused,
    ConnectionReset,
    UnexpectedEof,
    Proxy,
    Blocked,
    RateLimited,
    HttpStatus,
    BodyTooLarge,
    BrowserUnavailable,
    BrowserSandboxUnavailable,
    Browser,
    Transport,
    Empty,
    NeedsRendering,
    ThinContent,
    LoginRequired,
    RenderFailed,
    DecodeFailed,
    PdfEncrypted,
    PdfImageOnly,
    UnsupportedContent,
    Plugin,
    AuthRequired,
    AuthConsentRequired,
    AuthScope,
    AuthBusy,
    AuthStore,
}
impl FetchErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::Timeout => "stage_timeout",
            Self::Dns => "dns",
            Self::Proxy | Self::Browser | Self::Transport => "transport",
            Self::Tls => "tls_rejected",
            Self::TlsHandshake => "tls_handshake",
            Self::ConnectionRefused => "connection_refused",
            Self::ConnectionReset => "connection_reset",
            Self::UnexpectedEof => "unexpected_eof",
            Self::Blocked => "source_refused",
            Self::RateLimited => "rate_limited",
            Self::HttpStatus => "source_http",
            Self::BodyTooLarge => "output_too_large",
            Self::BrowserUnavailable => "unavailable",
            Self::BrowserSandboxUnavailable => "browser_sandbox_unavailable",
            Self::Empty => "empty",
            Self::NeedsRendering => "needs_rendering",
            Self::ThinContent => "thin",
            Self::LoginRequired => "login_required",
            Self::RenderFailed => "render_failed",
            Self::DecodeFailed => "decode_failed",
            Self::PdfEncrypted => "pdf_encrypted",
            Self::PdfImageOnly => "pdf_image_only",
            Self::UnsupportedContent => "unsupported_content",
            Self::Plugin => "plugin",
            Self::AuthRequired => "auth_required",
            Self::AuthConsentRequired => "auth_consent_required",
            Self::AuthScope => "auth_scope",
            Self::AuthBusy => "auth_busy",
            Self::AuthStore => "auth_store",
        }
    }
}
/// One tier attempt recorded on a failed [`FetchError`] (#127).
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct TierAttempt {
    pub tier: String,
    pub ms: u64,
    pub kind: String,
}

/// Typed failure returned by fetch tiers and content validation.
///
/// Construct via [`FetchError::new`] and its `with_*` builders rather than a
/// struct literal (`#[non_exhaustive]` enforces this outside `rustscrapling-fetch`).
/// When adding a new field, update this struct, default it in [`FetchError::new`],
/// and expose a `with_*` builder here so call sites across the workspace stay untouched (#184).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct FetchError {
    pub kind: FetchErrorKind,
    pub message: String,
    pub hint: String,
    pub status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attempts: Vec<TierAttempt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waf_vendor: Option<WafVendor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_s: Option<u64>,
    /// Which deadline expired on timeout errors: `"navigation"`, `"tier_http"`,
    /// or `"overall"` (#147).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<String>,
    /// Short, sanitized plain-text excerpt of non-2xx HTTP error bodies (e.g.
    /// 404/410 redirect hints) so AI agents can recover without falling back to
    /// raw HTTP clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_excerpt: Option<String>,
}
impl FetchError {
    /// Construct a typed [`FetchError`] with optional diagnostic fields set to
    /// `None` / empty (see `AGENTS.md`: prefer constructors over struct literals).
    pub fn new(kind: FetchErrorKind, message: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            hint: hint.into(),
            status: None,
            final_url: None,
            attempts: Vec::new(),
            waf_vendor: None,
            retry_after_s: None,
            deadline: None,
            body_excerpt: None,
        }
    }

    pub fn with_body_excerpt(mut self, excerpt: Option<String>) -> Self {
        self.body_excerpt = excerpt.filter(|s| !s.trim().is_empty());
        self
    }

    pub fn with_kind(mut self, kind: FetchErrorKind) -> Self {
        self.kind = kind;
        self
    }

    pub fn with_status(mut self, status: u16) -> Self {
        self.status = Some(status);
        self
    }

    pub fn with_optional_status(mut self, status: Option<u16>) -> Self {
        self.status = status;
        self
    }

    pub fn with_final_url(mut self, final_url: impl Into<String>) -> Self {
        self.final_url = Some(final_url.into());
        self
    }

    pub fn with_optional_final_url(mut self, final_url: Option<String>) -> Self {
        self.final_url = final_url;
        self
    }

    pub fn with_attempts(mut self, attempts: Vec<TierAttempt>) -> Self {
        self.attempts = attempts;
        self
    }

    pub fn with_waf_vendor(mut self, vendor: WafVendor) -> Self {
        self.waf_vendor = Some(vendor);
        self
    }

    pub fn with_optional_waf_vendor(mut self, vendor: Option<WafVendor>) -> Self {
        self.waf_vendor = vendor;
        self
    }

    pub fn with_retry_after_s(mut self, retry_after_s: Option<u64>) -> Self {
        self.retry_after_s = retry_after_s;
        self
    }

    pub fn with_deadline(mut self, deadline: impl Into<String>) -> Self {
        self.deadline = Some(deadline.into());
        self
    }

    pub fn with_optional_deadline(mut self, deadline: Option<String>) -> Self {
        self.deadline = deadline;
        self
    }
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
            HttpErrorKind::TlsHandshake => FetchErrorKind::TlsHandshake,
            HttpErrorKind::ConnectionRefused => FetchErrorKind::ConnectionRefused,
            HttpErrorKind::ConnectionReset => FetchErrorKind::ConnectionReset,
            HttpErrorKind::UnexpectedEof => FetchErrorKind::UnexpectedEof,
            HttpErrorKind::Proxy => FetchErrorKind::Proxy,
            HttpErrorKind::HttpStatus => FetchErrorKind::HttpStatus,
            HttpErrorKind::Blocked => FetchErrorKind::Blocked,
            HttpErrorKind::BodyTooLarge => FetchErrorKind::BodyTooLarge,
            HttpErrorKind::UnsupportedProtocol | HttpErrorKind::Transport => {
                FetchErrorKind::Transport
            }
        };
        let tls_cert_error = err.is_tls_certificate_error();
        let hint = match kind {
            FetchErrorKind::Blocked => "respect the source access restrictions",
            FetchErrorKind::Timeout => "increase --timeout",
            FetchErrorKind::Tls | FetchErrorKind::TlsHandshake if tls_cert_error => {
                "check trusted CA bundle"
            }
            FetchErrorKind::Tls => "check TLS compatibility or retry with browser tier",
            FetchErrorKind::Proxy => "check proxy URL and credentials",
            FetchErrorKind::TlsHandshake
            | FetchErrorKind::ConnectionRefused
            | FetchErrorKind::ConnectionReset
            | FetchErrorKind::UnexpectedEof => err.hint(),
            _ => "check request and network",
        };
        Self::new(kind, err.to_string(), hint)
            .with_optional_status(err.status)
            .with_optional_deadline(
                (kind == FetchErrorKind::Timeout).then(|| DEADLINE_TIER_HTTP.to_owned()),
            )
    }
}
#[derive(Debug, Clone)]
pub struct FetchOptions {
    pub learning_ttl: Duration,
    pub detect_blocks: bool,
    pub max_speculative_hedges: usize,
    /// Optional override for the HTTP tier's share of the overall budget in
    /// `auto` mode when a browser fallback is available (#285). When `None`,
    /// [`auto_http_tier_budget`] (1/3 of overall, capped at 15 s) is used.
    pub http_tier_timeout: Option<Duration>,
    /// Optional per-attempt budget for browser tiers so `auto` can stop an
    /// unresponsive browser before the caller's overall deadline and carry
    /// over a usable HTTP result with `degraded` metadata (#124).
    pub browser_timeout: Option<Duration>,
    /// Overall deadline budget for a fetch (including `Retry-After` waits).
    /// Defaults to the HTTP client's configured `timeout` when `None`.
    pub request_budget: Option<Duration>,
    /// Maximum rate-limit (429/503) retries per HTTP fetch attempt.
    pub max_rate_limit_retries: u32,
    /// Per-host AIMD concurrency and pacing configuration.
    pub aimd: AimdConfig,
    /// Overall deadline budget for a single `fetch` call (#147). When `None`,
    /// defaults to `request_budget` or the underlying `HttpClient`'s configured timeout.
    pub timeout: Option<Duration>,
    /// Optional resolved geo-locale fingerprint applied to HTTP requests and
    /// attached to [`FetchResponse::fingerprint`] (#137).
    pub fingerprint: Option<FingerprintProfile>,
    /// Opt-in Wayback Machine fallback on 404/410/DNS/connection-refused (#300).
    /// Disabled by default so no external archive queries occur unexpectedly.
    pub archive_fallback: bool,
    /// Opt-in multi-hop same-origin trust warm-up before fetching the target (#308).
    /// Disabled by default so standard fetch latency and behavior are unchanged.
    pub trust_warmup: bool,
    /// Opt-in login-free public mirror & native endpoint routing (#303).
    /// Disabled by default unless explicitly enabled via `--mirror` / `MirrorRouter`.
    pub mirror_routing: bool,
}
impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            learning_ttl: Duration::from_secs(86400),
            detect_blocks: true,
            max_speculative_hedges: env_max_speculative_hedges(),
            http_tier_timeout: None,
            browser_timeout: None,
            request_budget: None,
            max_rate_limit_retries: 3,
            aimd: AimdConfig::default(),
            timeout: None,
            fingerprint: None,
            archive_fallback: false,
            trust_warmup: false,
            mirror_routing: false,
        }
    }
}

#[cfg(test)]
mod constructor_tests {
    use super::*;

    #[test]
    fn fetch_error_builders_initialize_defaults_and_chain_optional_fields() {
        let base = FetchError::new(FetchErrorKind::Transport, "boom", "retry");
        assert_eq!(base.kind, FetchErrorKind::Transport);
        assert_eq!(base.message, "boom");
        assert_eq!(base.hint, "retry");
        assert_eq!(base.status, None);
        assert_eq!(base.final_url, None);
        assert!(base.attempts.is_empty());
        assert_eq!(base.waf_vendor, None);
        assert_eq!(base.retry_after_s, None);
        assert_eq!(base.deadline, None);

        let full = base
            .with_kind(FetchErrorKind::Timeout)
            .with_status(504)
            .with_optional_final_url(Some("https://example.com/".to_owned()))
            .with_waf_vendor(WafVendor::Cloudflare)
            .with_retry_after_s(Some(12))
            .with_optional_deadline(Some(DEADLINE_OVERALL.to_owned()));
        assert_eq!(full.kind, FetchErrorKind::Timeout);
        assert_eq!(full.status, Some(504));
        assert_eq!(full.final_url.as_deref(), Some("https://example.com/"));
        assert_eq!(full.waf_vendor, Some(WafVendor::Cloudflare));
        assert_eq!(full.retry_after_s, Some(12));
        assert_eq!(full.deadline.as_deref(), Some(DEADLINE_OVERALL));
    }

    #[test]
    fn fetch_response_builders_initialize_defaults_and_chain_optional_fields() {
        let base = FetchResponse::new(
            200,
            "https://example.com/",
            vec![("content-type".into(), "text/html".into())],
            b"ok".to_vec(),
            FetchTier::Http,
        );
        assert_eq!(base.status, 200);
        assert_eq!(base.final_url, "https://example.com/");
        assert_eq!(base.protocol, None);
        assert!(base.attempts.is_empty());
        assert!(base.source.is_none());
        assert!(base.actions.is_empty());
        assert!(base.clearance.is_none());
        assert!(base.frames.is_empty());
        assert!(base.warnings.is_empty());
        assert!(base.degraded.is_none());
        assert_eq!(
            base.attempt_metadata.total,
            AttemptMetadata::default().total
        );
        assert!(base.tier_attempts.is_empty());
        assert!(base.fingerprint.is_none());

        let with_proto = base.with_optional_protocol(Some("HTTP/2".to_owned()));
        assert_eq!(with_proto.protocol.as_deref(), Some("HTTP/2"));
    }
}
