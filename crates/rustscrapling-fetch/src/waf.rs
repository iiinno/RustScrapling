//! Typed WAF vendor classification and per-vendor Chrome escalation strategy (#66, #129).
//!
//! Identifies common WAF/bot-management vendors from HTTP status codes,
//! response headers, cookies, and challenge body signatures. All 6 recognized
//! vendors (Cloudflare, DataDome, Akamai, PerimeterX, AWS WAF, Incapsula) can
//! escalate to Chrome via [`WafVendor::strategy`], with strict post-render
//! verification ensuring unresolved WAF pages always return a typed `Blocked`
//! error with `waf_vendor: Some(...)`.

use crate::util::{contains_ascii_ci, count_ascii_ci_up_to, starts_with_ascii_ci};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::fmt;

/// Recognized WAF / bot-management vendor that refused or challenged a request.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WafVendor {
    Cloudflare,
    DataDome,
    Akamai,
    PerimeterX,
    AwsWaf,
    Incapsula,
    Vercel,
    Google,
}

/// Confidence tier of a WAF/bot-wall classification (#393).
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WafConfidence {
    /// Authoritative WAF mitigation header, or refused HTTP status paired with vendor headers/cookies.
    High,
    /// Unambiguous challenge/interstitial DOM or script signature on a non-article page.
    Medium,
}

/// Detailed WAF/bot-wall classification verdict with confidence and matched signals (#393).
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct WafClassification {
    pub vendor: WafVendor,
    pub confidence: WafConfidence,
    pub signals: Vec<String>,
}

impl WafClassification {
    fn new(vendor: WafVendor, confidence: WafConfidence, signals: &[&str]) -> Self {
        Self {
            vendor,
            confidence,
            signals: signals.iter().map(|s| (*s).to_owned()).collect(),
        }
    }
}

/// Structured classification of a challenge, access-wall, or refusal response (L6-03).
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChallengeKind {
    /// Interactive human verification (CAPTCHA, Turnstile, Press & Hold, Google `/sorry/`).
    InteractiveChallenge,
    /// Authentication or login wall (HTTP 401/407, `WWW-Authenticate`, login/SSO redirect, or password form).
    AuthRequired,
    /// Rate-limiting or throttling response (HTTP 429 or `Retry-After` backoff without interactive challenge).
    RateLimited,
    /// Geographic or legal access restriction (HTTP 451 or explicit region/country unavailability).
    GeoBlocked,
    /// JavaScript-required interstitial or thin JS-gated verification shell.
    JsRequired,
}

impl ChallengeKind {
    /// Canonical snake_case identifier for diagnostics and structured logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InteractiveChallenge => "interactive_challenge",
            Self::AuthRequired => "auth_required",
            Self::RateLimited => "rate_limited",
            Self::GeoBlocked => "geo_blocked",
            Self::JsRequired => "js_required",
        }
    }

    /// Whether a user can legitimately resolve this gate via a headed browser
    /// session and hand off the authorized cookies via `SessionHandoffJar`.
    pub const fn hitl_actionable(self) -> bool {
        matches!(
            self,
            Self::InteractiveChallenge | Self::AuthRequired | Self::JsRequired
        )
    }

    /// Concise, policy-compliant human-in-the-loop recovery hint for this gate kind.
    pub const fn default_hitl_hint(self) -> &'static str {
        match self {
            Self::InteractiveChallenge => {
                "Complete the interactive verification in a headed browser and reuse the authorized session via SessionHandoffJar."
            }
            Self::AuthRequired => {
                "Sign in via a headed browser and persist the authorized session cookies with SessionHandoffJar::save_to_path for reuse."
            }
            Self::RateLimited => "Honor Retry-After and reduce request rate before retrying.",
            Self::GeoBlocked => {
                "Access is restricted in the current geographic region or jurisdiction."
            }
            Self::JsRequired => {
                "Load the page in a JavaScript-capable browser and reuse any resulting authorized session via SessionHandoffJar."
            }
        }
    }
}

impl fmt::Display for ChallengeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured challenge / access-wall diagnostic with actionable HITL recovery guidance (L6-03).
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct ChallengeDiagnostic {
    pub kind: ChallengeKind,
    pub provider_hint: Option<WafVendor>,
    pub retry_after_secs: Option<u64>,
    pub hitl_actionable: bool,
    pub hitl_hint: Cow<'static, str>,
}

impl ChallengeDiagnostic {
    /// Construct a zero-allocation [`ChallengeDiagnostic`] using the default HITL hint for `kind`.
    #[inline]
    pub const fn new(
        kind: ChallengeKind,
        provider_hint: Option<WafVendor>,
        retry_after_secs: Option<u64>,
    ) -> Self {
        Self {
            kind,
            provider_hint,
            retry_after_secs,
            hitl_actionable: kind.hitl_actionable(),
            hitl_hint: Cow::Borrowed(kind.default_hitl_hint()),
        }
    }

    /// Override the recovery hint text.
    pub fn with_hitl_hint(mut self, hint: impl Into<Cow<'static, str>>) -> Self {
        self.hitl_hint = hint.into();
        self
    }
}

/// Per-vendor Chrome escalation and challenge-settle strategy (#129).
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct WafStrategy {
    /// Whether this WAF vendor is eligible to escalate to Chrome.
    pub browser_bypassable: bool,
    /// Whether a headed Chrome window may be tried as a final escalation tier.
    pub allow_headed: bool,
    /// Whether Chrome should run the interactive Cloudflare Turnstile solver.
    pub run_cloudflare_solver: bool,
    /// Maximum time (ms) to wait for a JS challenge / interstitial to settle or reload.
    pub challenge_settle_timeout_ms: u64,
    /// Bounded passive interaction / sensor completion wait (ms) per settle cycle.
    pub passive_wait_ms: u64,
    /// Maximum number of challenge reload/redirect settle cycles to observe.
    pub max_settle_cycles: u32,
}

impl WafVendor {
    /// Every recognized WAF vendor in canonical order.
    pub const ALL: [WafVendor; 7] = [
        Self::Cloudflare,
        Self::DataDome,
        Self::Akamai,
        Self::PerimeterX,
        Self::AwsWaf,
        Self::Incapsula,
        Self::Vercel,
    ];

    /// Canonical snake_case identifier for diagnostics and structured errors.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cloudflare => "cloudflare",
            Self::DataDome => "datadome",
            Self::Akamai => "akamai",
            Self::PerimeterX => "perimeterx",
            Self::AwsWaf => "aws_waf",
            Self::Incapsula => "incapsula",
            Self::Vercel => "vercel",
            Self::Google => "google",
        }
    }

    /// Per-vendor Chrome escalation and challenge-settle configuration (#129).
    pub const fn strategy(self) -> WafStrategy {
        match self {
            Self::Cloudflare => WafStrategy {
                browser_bypassable: true,
                allow_headed: true,
                run_cloudflare_solver: true,
                challenge_settle_timeout_ms: 30_000,
                passive_wait_ms: 1_500,
                max_settle_cycles: 3,
            },
            Self::DataDome => WafStrategy {
                browser_bypassable: true,
                allow_headed: true,
                run_cloudflare_solver: false,
                challenge_settle_timeout_ms: 15_000,
                passive_wait_ms: 2_500,
                max_settle_cycles: 2,
            },
            Self::Akamai => WafStrategy {
                browser_bypassable: true,
                allow_headed: true,
                run_cloudflare_solver: false,
                challenge_settle_timeout_ms: 12_000,
                passive_wait_ms: 2_000,
                max_settle_cycles: 2,
            },
            Self::PerimeterX => WafStrategy {
                browser_bypassable: true,
                allow_headed: true,
                run_cloudflare_solver: false,
                challenge_settle_timeout_ms: 15_000,
                passive_wait_ms: 3_000,
                max_settle_cycles: 2,
            },
            Self::AwsWaf => WafStrategy {
                browser_bypassable: true,
                allow_headed: true,
                run_cloudflare_solver: false,
                challenge_settle_timeout_ms: 15_000,
                passive_wait_ms: 1_500,
                max_settle_cycles: 3,
            },
            Self::Incapsula => WafStrategy {
                browser_bypassable: true,
                allow_headed: true,
                run_cloudflare_solver: false,
                challenge_settle_timeout_ms: 12_000,
                passive_wait_ms: 1_500,
                max_settle_cycles: 2,
            },
            Self::Vercel => WafStrategy {
                browser_bypassable: true,
                allow_headed: true,
                run_cloudflare_solver: false,
                challenge_settle_timeout_ms: 12_000,
                passive_wait_ms: 1_500,
                max_settle_cycles: 2,
            },
            Self::Google => WafStrategy {
                browser_bypassable: false,
                allow_headed: false,
                run_cloudflare_solver: false,
                challenge_settle_timeout_ms: 0,
                passive_wait_ms: 0,
                max_settle_cycles: 0,
            },
        }
    }

    /// Whether RustScrapling's browser ladder has a supported Chrome escalation
    /// strategy for this vendor (#129).
    pub const fn browser_bypassable(self) -> bool {
        self.strategy().browser_bypassable
    }
}

impl fmt::Display for WafVendor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Maximum collapsed visible body text length before a 200 HTML page is
/// considered a rich content document rather than a WAF interstitial (#393).
const RICH_CONTENT_TEXT_LIMIT: usize = 1_200;

/// Minimum collapsed visible body text inside a semantic `<article>`/`<main>`
/// or multi-paragraph page to suppress body-only WAF heuristics on HTTP 200 (#393).
const RICH_SEMANTIC_MIN_TEXT: usize = 350;

#[inline]
fn utf8_cow(bytes: &[u8]) -> Cow<'_, str> {
    match std::str::from_utf8(bytes) {
        Ok(s) => Cow::Borrowed(s),
        Err(_) => String::from_utf8_lossy(bytes),
    }
}

pub(crate) fn is_rich_content_from_collapsed(slice: &[u8], visible: &str, too_long: bool) -> bool {
    if too_long {
        return true;
    }
    if visible.chars().count() < RICH_SEMANTIC_MIN_TEXT {
        return false;
    }
    let has_semantic_container = (contains_ascii_ci(slice, b"<article")
        && contains_ascii_ci(slice, b"</article>"))
        || (contains_ascii_ci(slice, b"<main") && contains_ascii_ci(slice, b"</main>"));
    if has_semantic_container {
        return true;
    }
    let p_open = count_ascii_ci_up_to(slice, b"<p>", 3);
    if p_open >= 3 {
        return true;
    }
    p_open + count_ascii_ci_up_to(slice, b"<p ", 3 - p_open) >= 3
}

/// Returns `true` when `body` resembles a normal article or documentation page
/// (rich prose body or semantic `<article>`/`<main>` content) rather than a
/// bot-wall interstitial (#393).
pub(crate) fn is_rich_content_html(body: &[u8]) -> bool {
    let slice = &body[..body.len().min(AKAMAI_BODY_SCAN_CAP)];
    let source = utf8_cow(slice);
    // Zero-allocation fast path: if meaningful visible text already reaches
    // `RICH_CONTENT_TEXT_LIMIT`, collapsed visible text is guaranteed to exceed
    // the limit without allocating a `String`.
    if crate::content::content_text_len_bounded(&source, RICH_CONTENT_TEXT_LIMIT)
        >= RICH_CONTENT_TEXT_LIMIT
    {
        return true;
    }
    let (visible, too_long) =
        crate::content::extract_collapsed_body_text(&source, RICH_CONTENT_TEXT_LIMIT);
    is_rich_content_from_collapsed(slice, &visible, too_long)
}

/// Classify a response as a challenge or refusal from a specific WAF vendor.
///
/// Returns `None` for normal content responses (even when served behind a CDN
/// such as Cloudflare, Akamai, or Vercel, or when rich article prose merely
/// mentions WAF/CAPTCHA keywords) and for generic refusals without recognizable
/// vendor markers.
pub fn classify_waf(status: u16, headers: &[(String, String)], body: &[u8]) -> Option<WafVendor> {
    classify_waf_core(status, headers, body).map(|(vendor, _, _)| vendor)
}

/// Detailed, confidence-gated WAF / bot-wall classification (#393).
///
/// Evaluates authoritative mitigation headers and refused-status vendor
/// headers/cookies at [`WafConfidence::High`] first, then applies body-based
/// challenge heuristics at [`WafConfidence::Medium`] only when the response is
/// not a rich normal content document (HTTP 200 article/documentation page).
pub fn classify_waf_detailed(
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
) -> Option<WafClassification> {
    classify_waf_core(status, headers, body)
        .map(|(vendor, confidence, signals)| WafClassification::new(vendor, confidence, signals))
}

/// Zero-allocation Phase 1: high-confidence header/status WAF checks.
fn classify_waf_headers(
    status: u16,
    headers: &[(String, String)],
    body_prefix: &[u8],
) -> Option<(WafVendor, WafConfidence, &'static [&'static str])> {
    let refused_status = matches!(status, 403 | 429 | 503);

    // 1a. Cloudflare
    if has_header_eq(headers, "cf-mitigated", "challenge") {
        return Some((
            WafVendor::Cloudflare,
            WafConfidence::High,
            &["header:cf-mitigated=challenge"],
        ));
    }
    if refused_status
        && (has_header_containing(headers, "server", "cloudflare") || has_header(headers, "cf-ray"))
        && (contains_ascii_ci(body_prefix, b"cloudflare")
            || contains_ascii_ci(body_prefix, b"attention required")
            || contains_ascii_ci(body_prefix, b"cf-error")
            || contains_ascii_ci(body_prefix, b"ray id")
            || contains_ascii_ci(body_prefix, b"just a moment")
            || contains_ascii_ci(body_prefix, b"cf-turnstile"))
    {
        return Some((
            WafVendor::Cloudflare,
            WafConfidence::High,
            &[
                "status:refused",
                "header:cloudflare",
                "body:cloudflare_block",
            ],
        ));
    }

    // 2a. DataDome
    if has_header_eq(headers, "x-datadome", "protected") {
        return Some((
            WafVendor::DataDome,
            WafConfidence::High,
            &["header:x-datadome=protected"],
        ));
    }
    if refused_status
        && (has_header(headers, "x-datadome")
            || has_header(headers, "x-dd-b")
            || has_header(headers, "x-dd-type")
            || has_set_cookie_containing(headers, "datadome="))
    {
        return Some((
            WafVendor::DataDome,
            WafConfidence::High,
            &["status:refused", "header:datadome"],
        ));
    }

    // 3a. AWS WAF
    if has_header_value_in(
        headers,
        "x-amzn-waf-action",
        &["challenge", "captcha", "block"],
    ) {
        return Some((
            WafVendor::AwsWaf,
            WafConfidence::High,
            &["header:x-amzn-waf-action"],
        ));
    }

    // 4a. PerimeterX / HUMAN
    if refused_status
        && (has_header_prefix(headers, "x-px-")
            || has_set_cookie_containing(headers, "_pxhd=")
            || has_set_cookie_containing(headers, "_pxvid=")
            || has_set_cookie_containing(headers, "_px3=")
            || has_set_cookie_containing(headers, "_px2=")
            || has_set_cookie_containing(headers, "_px="))
    {
        return Some((
            WafVendor::PerimeterX,
            WafConfidence::High,
            &["status:refused", "header:perimeterx"],
        ));
    }

    // 5a. Incapsula / Imperva
    if refused_status
        && (has_header(headers, "x-iinfo")
            || has_header_containing(headers, "x-cdn", "imperva")
            || has_header_containing(headers, "x-cdn", "incapsula")
            || has_set_cookie_containing(headers, "incap_ses_")
            || has_set_cookie_containing(headers, "visid_incap_")
            || has_set_cookie_containing(headers, "reese84="))
    {
        return Some((
            WafVendor::Incapsula,
            WafConfidence::High,
            &["status:refused", "header:incapsula"],
        ));
    }

    // 6a. Akamai Bot Manager / Kona Site Defender
    if matches!(status, 403 | 429) && has_akamai_headers(headers) {
        return Some((
            WafVendor::Akamai,
            WafConfidence::High,
            &["status:refused", "header:akamai"],
        ));
    }

    // 7a. Vercel Security Checkpoint
    if has_header_value_in(
        headers,
        "x-vercel-mitigated",
        &["challenge", "deny", "block"],
    ) || has_header(headers, "x-vercel-challenge-token")
        || (refused_status
            && (has_header(headers, "x-vercel-mitigated")
                || has_set_cookie_containing(headers, "_vc_rcs=")))
    {
        return Some((
            WafVendor::Vercel,
            WafConfidence::High,
            &["header:vercel_mitigated"],
        ));
    }

    None
}

/// Phase 2 helper: returns `None` when a 2xx (non-202) response is a clean
/// non-HTML API/Markdown payload or a rich HTML document, or `Some(cache)` when
/// body-based challenge heuristics should proceed.
fn check_thin_content_or_skip(
    can_be_rich: bool,
    headers: &[(String, String)],
    body: &[u8],
) -> Option<Option<(String, bool)>> {
    if !can_be_rich {
        return Some(None);
    }
    if crate::content::is_non_html_api_or_markdown(headers) {
        return None;
    }
    let slice = &body[..body.len().min(AKAMAI_BODY_SCAN_CAP)];
    let source = utf8_cow(slice);
    if crate::content::content_text_len_bounded(&source, RICH_CONTENT_TEXT_LIMIT)
        >= RICH_CONTENT_TEXT_LIMIT
    {
        return None;
    }
    let (visible, too_long) =
        crate::content::extract_collapsed_body_text(&source, RICH_CONTENT_TEXT_LIMIT);
    if is_rich_content_from_collapsed(slice, &visible, too_long) {
        return None;
    }
    Some(Some((visible, too_long)))
}

/// Phase 3: medium-confidence body challenge signatures (called only after the
/// rich-content fast-miss guard has cleared).
fn classify_waf_body(
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
    body_prefix: &[u8],
    collapsed_cache: Option<&(String, bool)>,
) -> Option<(WafVendor, WafConfidence, &'static [&'static str])> {
    // 1b. Cloudflare
    if crate::escalate::has_challenge_markers(body) {
        return Some((
            WafVendor::Cloudflare,
            WafConfidence::Medium,
            &["body:cloudflare_challenge"],
        ));
    }

    // 2b. DataDome
    if contains_ascii_ci(body_prefix, b"captcha-delivery.com")
        || (contains_ascii_ci(body_prefix, b"datadome")
            && (contains_ascii_ci(body_prefix, b"dd.js")
                || contains_ascii_ci(body_prefix, b"interstitial")
                || contains_ascii_ci(body_prefix, b"captcha")))
    {
        return Some((
            WafVendor::DataDome,
            WafConfidence::Medium,
            &["body:datadome_interstitial"],
        ));
    }

    // 3b. AWS WAF
    if contains_ascii_ci(body_prefix, b"aws-waf-captcha")
        || contains_ascii_ci(body_prefix, b"token.awswaf.com")
        || (matches!(status, 202 | 403 | 405 | 429) && contains_ascii_ci(body_prefix, b"awswaf"))
    {
        return Some((
            WafVendor::AwsWaf,
            WafConfidence::Medium,
            &["body:aws_waf_challenge"],
        ));
    }

    // 4b. PerimeterX / HUMAN
    if contains_ascii_ci(body_prefix, b"px-captcha")
        || contains_ascii_ci(body_prefix, b"captcha.px-cdn.net")
        || contains_ascii_ci(body_prefix, b"client.perimeterx.net")
        || ((contains_ascii_ci(body_prefix, b"perimeterx")
            || contains_ascii_ci(body_prefix, b"human security"))
            && (contains_ascii_ci(body_prefix, b"blocked")
                || contains_ascii_ci(body_prefix, b"captcha")
                || contains_ascii_ci(body_prefix, b"press & hold")))
        || (contains_ascii_ci(body_prefix, b"press & hold to confirm you are")
            && (contains_ascii_ci(body_prefix, b"_px") || contains_ascii_ci(body_prefix, b"px-")))
    {
        return Some((
            WafVendor::PerimeterX,
            WafConfidence::Medium,
            &["body:perimeterx_challenge"],
        ));
    }

    // 5b. Incapsula / Imperva
    if contains_ascii_ci(body_prefix, b"incapsula incident id")
        || contains_ascii_ci(body_prefix, b"/_incapsula_resource")
        || (contains_ascii_ci(body_prefix, b"imperva")
            && contains_ascii_ci(body_prefix, b"incident id"))
    {
        return Some((
            WafVendor::Incapsula,
            WafConfidence::Medium,
            &["body:incapsula_interstitial"],
        ));
    }

    // 6b. Akamai Edge (`Access Denied` + `Reference #` + `edgesuite`/`akamaiedge`)
    let akamai_hdr = has_akamai_headers(headers);
    let akamai_prefix_hit = contains_ascii_ci(body_prefix, b"access denied")
        && contains_ascii_ci(body_prefix, b"reference #")
        && (contains_ascii_ci(body_prefix, b"edgesuite")
            || contains_ascii_ci(body_prefix, b"akamaiedge")
            || contains_ascii_ci(body_prefix, b"akamaitechnologies")
            || contains_ascii_ci(body_prefix, b"akamai"));
    let akamai_ref_hit = akamai_prefix_hit
        || match collapsed_cache {
            Some((visible, too_long)) => {
                is_akamai_error_reference_from_collapsed(visible, *too_long, akamai_hdr)
            }
            None => is_akamai_error_reference_body(body, akamai_hdr),
        };
    if akamai_ref_hit {
        return Some((
            WafVendor::Akamai,
            WafConfidence::Medium,
            &["body:akamai_reference_error"],
        ));
    }

    // 7b. Vercel Security Checkpoint
    if contains_ascii_ci(body_prefix, b"vercel security checkpoint")
        || contains_ascii_ci(body_prefix, b"/_vercel/security/challenge")
        || contains_ascii_ci(body_prefix, b"/_vercel/security/")
        || contains_ascii_ci(body_prefix, b"/.well-known/vercel/security/")
        || (contains_ascii_ci(body_prefix, b"verifying your browser")
            && contains_ascii_ci(body_prefix, b"vercel"))
        || (contains_ascii_ci(body_prefix, b"_vc_rcs")
            && (contains_ascii_ci(body_prefix, b"vercel")
                || contains_ascii_ci(body_prefix, b"security checkpoint")
                || contains_ascii_ci(body_prefix, b"verifying your browser")))
    {
        return Some((
            WafVendor::Vercel,
            WafConfidence::Medium,
            &["body:vercel_security_checkpoint"],
        ));
    }

    // 8. Google /sorry/ unusual-traffic block page (#123)
    if contains_ascii_ci(body_prefix, b"our systems have detected unusual traffic")
        || (contains_ascii_ci(body_prefix, b"/sorry/")
            && (contains_ascii_ci(body_prefix, b"unusual traffic")
                || contains_ascii_ci(body_prefix, b"g-recaptcha")
                || contains_ascii_ci(body_prefix, b"google")))
    {
        return Some((
            WafVendor::Google,
            WafConfidence::Medium,
            &["body:google_sorry"],
        ));
    }

    None
}

/// Zero-allocation core WAF classifier returning static signal slices.
fn classify_waf_core(
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
) -> Option<(WafVendor, WafConfidence, &'static [&'static str])> {
    let body_prefix = &body[..body.len().min(32 * 1024)];
    if let Some(hit) = classify_waf_headers(status, headers, body_prefix) {
        return Some(hit);
    }
    let can_be_rich = (200..300).contains(&status) && status != 202;
    let collapsed_cache = check_thin_content_or_skip(can_be_rich, headers, body)?;
    classify_waf_body(status, headers, body, body_prefix, collapsed_cache.as_ref())
}

/// Fast, zero-allocation structured classification of challenge-gated,
/// authenticated, rate-limited, geo-blocked, and JavaScript-required responses (L6-03).
///
/// Returns `None` for normal content responses (including 2xx JSON/Markdown APIs
/// and rich 2xx HTML articles that merely mention CAPTCHA, login, or JavaScript).
pub fn classify_challenge(
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
) -> Option<ChallengeDiagnostic> {
    let retry_after_secs = crate::rate_limit::parse_retry_after(headers).map(|d| d.as_secs());
    let body_prefix = &body[..body.len().min(32 * 1024)];
    let can_be_rich = (200..300).contains(&status) && status != 202;

    // 1. Unambiguous status-code walls (zero body scan).
    if matches!(status, 401 | 407) {
        return Some(ChallengeDiagnostic::new(
            ChallengeKind::AuthRequired,
            None,
            retry_after_secs,
        ));
    }
    if status == 451 {
        return Some(ChallengeDiagnostic::new(
            ChallengeKind::GeoBlocked,
            None,
            retry_after_secs,
        ));
    }

    // 2. High-confidence authoritative WAF headers (zero body allocation).
    if let Some((vendor, _, _)) = classify_waf_headers(status, headers, body_prefix) {
        let kind =
            classify_vendor_challenge_kind(vendor, status, headers, body_prefix, retry_after_secs);
        return Some(ChallengeDiagnostic::new(
            kind,
            Some(vendor),
            retry_after_secs,
        ));
    }

    // 3. Explicit HTTP rate limiting / throttling (non-vendor).
    if status == 429 || (status == 503 && retry_after_secs.is_some()) {
        return Some(ChallengeDiagnostic::new(
            ChallengeKind::RateLimited,
            None,
            retry_after_secs,
        ));
    }

    // 4. Single-pass fast-miss guard for clean 2xx APIs/Markdown & rich 2xx HTML articles.
    let collapsed_cache = check_thin_content_or_skip(can_be_rich, headers, body)?;

    // 5. Medium-confidence WAF body signatures (reusing `collapsed_cache`).
    if let Some((vendor, _, _)) =
        classify_waf_body(status, headers, body, body_prefix, collapsed_cache.as_ref())
    {
        let kind =
            classify_vendor_challenge_kind(vendor, status, headers, body_prefix, retry_after_secs);
        return Some(ChallengeDiagnostic::new(
            kind,
            Some(vendor),
            retry_after_secs,
        ));
    }

    // 6. Non-vendor access-wall scanning on error statuses or thin HTML (zero-alloc).
    if has_geo_block_markers(body_prefix) {
        return Some(ChallengeDiagnostic::new(
            ChallengeKind::GeoBlocked,
            None,
            retry_after_secs,
        ));
    }
    if has_generic_interactive_challenge_markers(body_prefix) {
        return Some(ChallengeDiagnostic::new(
            ChallengeKind::InteractiveChallenge,
            None,
            retry_after_secs,
        ));
    }
    if has_header(headers, "www-authenticate") || has_auth_wall_markers(status, body_prefix) {
        return Some(ChallengeDiagnostic::new(
            ChallengeKind::AuthRequired,
            None,
            retry_after_secs,
        ));
    }
    if has_generic_js_required_markers(body_prefix) {
        return Some(ChallengeDiagnostic::new(
            ChallengeKind::JsRequired,
            None,
            retry_after_secs,
        ));
    }
    if matches!(status, 403 | 503) && has_rate_limit_body_markers(body_prefix) {
        return Some(ChallengeDiagnostic::new(
            ChallengeKind::RateLimited,
            None,
            retry_after_secs,
        ));
    }

    None
}

/// Like [`classify_challenge`], also considering the final URL (e.g. Google
/// `/sorry/` redirects and thin-content login/SSO gate URLs).
pub fn classify_challenge_with_url(
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
    url: &str,
) -> Option<ChallengeDiagnostic> {
    if let Some(diag) = classify_challenge(status, headers, body) {
        return Some(diag);
    }
    let retry_after_secs = crate::rate_limit::parse_retry_after(headers).map(|d| d.as_secs());
    if let Ok(parsed) = url::Url::parse(url) {
        let path = parsed.path();
        if starts_with_ascii_ci(path.as_bytes(), b"/sorry/") || path.eq_ignore_ascii_case("/sorry")
        {
            return Some(ChallengeDiagnostic::new(
                ChallengeKind::InteractiveChallenge,
                Some(WafVendor::Google),
                retry_after_secs,
            ));
        }
    }
    let can_be_rich = (200..300).contains(&status) && status != 202;
    if (!can_be_rich
        || (!crate::content::is_non_html_api_or_markdown(headers) && !is_rich_content_html(body)))
        && crate::login_wall::is_login_url(url)
    {
        return Some(ChallengeDiagnostic::new(
            ChallengeKind::AuthRequired,
            None,
            retry_after_secs,
        ));
    }
    None
}

#[inline]
fn classify_vendor_challenge_kind(
    vendor: WafVendor,
    status: u16,
    headers: &[(String, String)],
    body_prefix: &[u8],
    retry_after_secs: Option<u64>,
) -> ChallengeKind {
    if vendor == WafVendor::Google
        || has_header_eq(headers, "x-amzn-waf-action", "captcha")
        || has_generic_interactive_challenge_markers(body_prefix)
        || contains_ascii_ci(body_prefix, b"captcha-delivery.com")
        || contains_ascii_ci(body_prefix, b"px-captcha")
        || contains_ascii_ci(body_prefix, b"captcha.px-cdn.net")
        || contains_ascii_ci(body_prefix, b"aws-waf-captcha")
        || contains_ascii_ci(body_prefix, b"press & hold")
        || contains_ascii_ci(body_prefix, b"ctype: 'interactive'")
    {
        return ChallengeKind::InteractiveChallenge;
    }
    if has_geo_block_markers(body_prefix) {
        return ChallengeKind::GeoBlocked;
    }
    let explicit_js_challenge = status == 202
        || has_header_eq(headers, "cf-mitigated", "challenge")
        || has_header_eq(headers, "x-amzn-waf-action", "challenge")
        || has_header_eq(headers, "x-vercel-mitigated", "challenge")
        || has_header(headers, "x-vercel-challenge-token")
        || contains_ascii_ci(body_prefix, b"just a moment")
        || contains_ascii_ci(body_prefix, b"checking your browser")
        || contains_ascii_ci(body_prefix, b"verifying your browser")
        || contains_ascii_ci(body_prefix, b"_cf_chl_opt")
        || contains_ascii_ci(body_prefix, b"ctype: 'non-interactive'")
        || contains_ascii_ci(body_prefix, b"token.awswaf.com")
        || has_generic_js_required_markers(body_prefix);
    if status == 429
        && !explicit_js_challenge
        && (retry_after_secs.is_some() || has_rate_limit_body_markers(body_prefix))
    {
        return ChallengeKind::RateLimited;
    }
    if explicit_js_challenge {
        return ChallengeKind::JsRequired;
    }
    if status == 429 {
        return ChallengeKind::RateLimited;
    }
    ChallengeKind::InteractiveChallenge
}

#[inline]
fn has_geo_block_markers(body_prefix: &[u8]) -> bool {
    contains_ascii_ci(body_prefix, b"not available in your country")
        || contains_ascii_ci(body_prefix, b"not available in your region")
        || contains_ascii_ci(body_prefix, b"unavailable in your country")
        || contains_ascii_ci(body_prefix, b"unavailable in your region")
        || contains_ascii_ci(body_prefix, b"restricted in your region")
        || contains_ascii_ci(body_prefix, b"restricted in your country")
        || contains_ascii_ci(body_prefix, b"not available in this country")
        || contains_ascii_ci(body_prefix, b"blocked in your country")
        || contains_ascii_ci(body_prefix, b"outside your country")
        || contains_ascii_ci(body_prefix, b"geo-blocked")
        || contains_ascii_ci(body_prefix, b"geoblocked")
}

#[inline]
fn has_generic_interactive_challenge_markers(body_prefix: &[u8]) -> bool {
    contains_ascii_ci(body_prefix, b"cf-turnstile")
        || contains_ascii_ci(body_prefix, b"g-recaptcha")
        || contains_ascii_ci(body_prefix, b"h-captcha")
        || contains_ascii_ci(body_prefix, b"hcaptcha.com")
        || contains_ascii_ci(body_prefix, b"verify you are human")
        || contains_ascii_ci(body_prefix, b"are you a robot")
        || contains_ascii_ci(body_prefix, b"complete the captcha")
        || contains_ascii_ci(body_prefix, b"solve the captcha")
        || contains_ascii_ci(body_prefix, b"security check to access")
        || contains_ascii_ci(body_prefix, b"checking your browser - recaptcha")
        || (contains_ascii_ci(body_prefix, b"checking your browser before accessing")
            && contains_ascii_ci(body_prefix, b"automatically redirected"))
}

#[inline]
fn has_auth_wall_markers(status: u16, body_prefix: &[u8]) -> bool {
    let has_password_input =
        contains_ascii_ci(body_prefix, b"<input") && contains_ascii_ci(body_prefix, b"password");
    if has_password_input {
        return true;
    }
    let has_auth_phrase = contains_ascii_ci(body_prefix, b"login required")
        || contains_ascii_ci(body_prefix, b"authentication required")
        || contains_ascii_ci(body_prefix, b"please log in")
        || contains_ascii_ci(body_prefix, b"please sign in")
        || contains_ascii_ci(body_prefix, b"sign in to continue")
        || contains_ascii_ci(body_prefix, b"log in to continue");
    has_auth_phrase && (status == 403 || contains_ascii_ci(body_prefix, b"<form"))
}

#[inline]
fn has_generic_js_required_markers(body_prefix: &[u8]) -> bool {
    contains_ascii_ci(body_prefix, b"enable javascript")
        || contains_ascii_ci(body_prefix, b"javascript is required")
        || contains_ascii_ci(body_prefix, b"requires javascript")
        || contains_ascii_ci(body_prefix, b"javascript must be enabled")
        || contains_ascii_ci(body_prefix, b"turn on javascript")
        || contains_ascii_ci(body_prefix, b"browser does not support javascript")
}

#[inline]
fn has_rate_limit_body_markers(body_prefix: &[u8]) -> bool {
    contains_ascii_ci(body_prefix, b"too many requests")
        || contains_ascii_ci(body_prefix, b"rate limit exceeded")
        || contains_ascii_ci(body_prefix, b"rate-limit exceeded")
        || contains_ascii_ci(body_prefix, b"request limit exceeded")
}

/// Like [`classify_waf`], also considering the final URL (e.g. Google `/sorry/`
/// redirects).
pub fn classify_waf_with_url(
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
    url: &str,
) -> Option<WafVendor> {
    if let Some(vendor) = classify_waf(status, headers, body) {
        return Some(vendor);
    }
    if let Ok(parsed) = url::Url::parse(url) {
        let path = parsed.path();
        if starts_with_ascii_ci(path.as_bytes(), b"/sorry/") || path.eq_ignore_ascii_case("/sorry")
        {
            return Some(WafVendor::Google);
        }
    }
    None
}

/// Classify a WAF block from a partial or mid-response browser observation
/// (e.g., when Obscura/CDP disconnects or returns EOF after receiving challenge
/// response headers but before the DOM body can be read, #149).
pub fn classify_waf_mid_response(
    status: Option<u16>,
    headers: &[(String, String)],
    body: &[u8],
) -> Option<WafVendor> {
    if let Some(vendor) = classify_waf(status.unwrap_or(0), headers, body) {
        return Some(vendor);
    }
    if body.is_empty()
        && matches!(status, Some(403 | 429 | 503))
        && (has_header_containing(headers, "server", "cloudflare") || has_header(headers, "cf-ray"))
    {
        return Some(WafVendor::Cloudflare);
    }
    None
}

fn has_header(headers: &[(String, String)], name: &str) -> bool {
    headers
        .iter()
        .any(|(key, value)| key.eq_ignore_ascii_case(name) && !value.trim().is_empty())
}

fn has_header_eq(headers: &[(String, String)], name: &str, expected: &str) -> bool {
    headers.iter().any(|(key, value)| {
        key.eq_ignore_ascii_case(name) && value.trim().eq_ignore_ascii_case(expected)
    })
}

fn has_header_value_in(headers: &[(String, String)], name: &str, expected: &[&str]) -> bool {
    headers.iter().any(|(key, value)| {
        key.eq_ignore_ascii_case(name)
            && expected
                .iter()
                .any(|candidate| value.trim().eq_ignore_ascii_case(candidate))
    })
}

fn has_header_containing(headers: &[(String, String)], name: &str, needle: &str) -> bool {
    headers.iter().any(|(key, value)| {
        key.eq_ignore_ascii_case(name) && contains_ascii_ci(value.as_bytes(), needle.as_bytes())
    })
}

fn has_header_prefix(headers: &[(String, String)], prefix: &str) -> bool {
    headers
        .iter()
        .any(|(key, _)| starts_with_ascii_ci(key.as_bytes(), prefix.as_bytes()))
}

fn has_set_cookie_containing(headers: &[(String, String)], needle: &str) -> bool {
    headers.iter().any(|(key, value)| {
        key.eq_ignore_ascii_case("set-cookie")
            && contains_ascii_ci(value.as_bytes(), needle.as_bytes())
    })
}

/// Maximum collapsed visible body text length considered an Akamai error
/// reference page rather than a full article quoting a reference ID (#236).
const AKAMAI_ERROR_MAX_TEXT: usize = 1_000;

/// Maximum remaining alphanumeric characters outside the Akamai `Reference #...`
/// token for a bare reference-only body to be treated as a block page (#236).
const AKAMAI_REF_ONLY_MAX_RESIDUAL_ALNUM: usize = 48;

/// Maximum raw body bytes scanned directly by [`classify_waf`] when looking for
/// an Akamai error reference hidden after large inline `<script>` / `<style>` blocks.
const AKAMAI_BODY_SCAN_CAP: usize = 512 * 1024;

const AKAMAI_ERROR_PHRASES: &[&str] = &[
    "access denied",
    "you don't have permission to access",
    "an error occurred while processing your request",
    "service unavailable",
    "the requested url could not be retrieved",
    "invalid url",
    "errors.edgesuite.net",
    "edgesuite",
    "akamaiedge",
    "akamaitechnologies",
    "akamai",
    "アクセスが拒否",
    "アクセスできません",
    "アクセスが制限",
    "エラーが発生しました",
    "表示できません",
    "しばらく時間をおいて",
];

pub(crate) fn has_akamai_headers(headers: &[(String, String)]) -> bool {
    has_header_containing(headers, "server", "akamai")
        || has_header_prefix(headers, "x-akamai-")
        || has_set_cookie_containing(headers, "_abck=")
        || has_set_cookie_containing(headers, "bm_sz=")
        || has_set_cookie_containing(headers, "ak_bmsc=")
}

fn is_akamai_error_reference_body(body: &[u8], has_akamai_hdr: bool) -> bool {
    let slice = &body[..body.len().min(AKAMAI_BODY_SCAN_CAP)];
    let source = utf8_cow(slice);
    is_akamai_error_reference_source(&source, has_akamai_hdr)
}

/// Returns `true` when `source` (HTML or plain text) is an Akamai edge block /
/// error reference page such as `Reference #18.30153b17.1764945123.1a2b3c4d`
/// rather than a genuine content page (#236).
pub(crate) fn is_akamai_error_reference_source(source: &str, has_akamai_hdr: bool) -> bool {
    let (visible, too_long) =
        crate::content::extract_collapsed_body_text(source, AKAMAI_ERROR_MAX_TEXT);
    is_akamai_error_reference_from_collapsed(&visible, too_long, has_akamai_hdr)
}

/// Same as [`is_akamai_error_reference_source`] when collapsed visible body text
/// has already been extracted (fuses body scans across WAF and content checks).
pub(crate) fn is_akamai_error_reference_from_collapsed(
    visible: &str,
    too_long: bool,
    has_akamai_hdr: bool,
) -> bool {
    if too_long || visible.is_empty() || visible.chars().count() > AKAMAI_ERROR_MAX_TEXT {
        return false;
    }
    let bytes = visible.as_bytes();
    if contains_ascii_ci(bytes, b"errors.edgesuite.net/") {
        return true;
    }
    if !contains_ascii_ci(bytes, b"reference") {
        return false;
    }
    let lower = normalize_apostrophes_and_lowercase(visible);
    let Some((ref_start, ref_end)) = find_akamai_reference_span(&lower) else {
        return false;
    };
    if has_akamai_hdr
        || AKAMAI_ERROR_PHRASES
            .iter()
            .any(|phrase| lower.contains(phrase))
    {
        return true;
    }
    let residual_alnum = lower[..ref_start]
        .chars()
        .chain(lower[ref_end..].chars())
        .filter(|ch| ch.is_alphanumeric())
        .count();
    residual_alnum <= AKAMAI_REF_ONLY_MAX_RESIDUAL_ALNUM
}

fn normalize_apostrophes_and_lowercase(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if bytes[i..].starts_with(b"&#39;") {
                out.push('\'');
                i += 5;
                continue;
            }
            if starts_with_ascii_ci(&bytes[i..], b"&apos;") {
                out.push('\'');
                i += 6;
                continue;
            }
        }
        if bytes[i] == 0xE2 && i + 2 < bytes.len() && bytes[i + 1] == 0x80 && bytes[i + 2] == 0x99 {
            out.push('\'');
            i += 3;
            continue;
        }
        let b = bytes[i];
        if b.is_ascii() {
            out.push(b.to_ascii_lowercase() as char);
            i += 1;
        } else {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Find a lowercase `reference #<digits>.<hex4+>.<hex4+|edgesuite>(.<alnum>)*`
/// byte span inside `lower`.
fn find_akamai_reference_span(lower: &str) -> Option<(usize, usize)> {
    let bytes = lower.as_bytes();
    for (pos, _) in lower.match_indices("reference") {
        if pos > 0
            && lower[..pos]
                .chars()
                .next_back()
                .is_some_and(char::is_alphanumeric)
        {
            continue;
        }
        let mut cursor = pos + "reference".len();
        while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
            cursor += 1;
        }
        if cursor >= bytes.len() || bytes[cursor] != b'#' {
            continue;
        }
        cursor += 1;
        while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
            cursor += 1;
        }
        let token_start = cursor;
        while cursor < bytes.len()
            && (bytes[cursor].is_ascii_alphanumeric() || bytes[cursor] == b'.')
        {
            cursor += 1;
        }
        let mut token_end = cursor;
        while token_end > token_start && bytes[token_end - 1] == b'.' {
            token_end -= 1;
        }
        let token = &lower[token_start..token_end];
        let mut parts = token.split('.');
        let Some(seg1) = parts.next() else { continue };
        let Some(seg2) = parts.next() else { continue };
        let Some(seg3) = parts.next() else { continue };
        let seg1_ok = (1..=4).contains(&seg1.len()) && seg1.bytes().all(|b| b.is_ascii_digit());
        let seg2_ok = (4..=16).contains(&seg2.len()) && seg2.bytes().all(|b| b.is_ascii_hexdigit());
        let seg3_ok = ((4..=16).contains(&seg3.len())
            && seg3.bytes().all(|b| b.is_ascii_hexdigit()))
            || seg3 == "edgesuite";
        let rest_ok = parts.all(|p| !p.is_empty() && p.len() <= 24);
        if seg1_ok && seg2_ok && seg3_ok && rest_ok {
            return Some((pos, token_end));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hdrs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn normal_200_pages_behind_cdns_are_not_classified_as_waf_blocks() {
        let html = b"<html><body><main>Normal article content served via CDN.</main></body></html>";
        assert_eq!(
            classify_waf(
                200,
                &hdrs(&[("server", "cloudflare"), ("cf-ray", "8abc1234-NRT")]),
                html,
            ),
            None
        );
        assert_eq!(
            classify_waf(200, &hdrs(&[("server", "AkamaiGHost")]), html),
            None
        );
        assert_eq!(
            classify_waf(200, &hdrs(&[("x-iinfo", "12-34567890-0")]), html),
            None
        );
    }

    #[test]
    fn detects_cloudflare_challenge_and_marks_browser_bypassable() {
        let vendor = classify_waf(
            403,
            &hdrs(&[("cf-mitigated", "challenge"), ("server", "cloudflare")]),
            b"<html><title>Just a moment...</title>Cloudflare</html>",
        );
        assert_eq!(vendor, Some(WafVendor::Cloudflare));
        assert!(WafVendor::Cloudflare.browser_bypassable());
    }

    #[test]
    fn detects_all_waf_vendors_as_browser_bypassable_with_per_vendor_strategies() {
        type Case<'a> = (&'a str, u16, Vec<(String, String)>, &'a [u8], WafVendor);
        let cases: &[Case<'_>] = &[
            (
                "datadome header",
                403,
                hdrs(&[("x-datadome", "protected")]),
                b"<html>blocked</html>",
                WafVendor::DataDome,
            ),
            (
                "datadome body",
                200,
                hdrs(&[("content-type", "text/html")]),
                b"<html><script src='https://geo.captcha-delivery.com/c.js'></script></html>",
                WafVendor::DataDome,
            ),
            (
                "akamai 403",
                403,
                hdrs(&[("server", "AkamaiGHost"), ("set-cookie", "_abck=abc; Path=/")]),
                b"<html><title>Access Denied</title>Reference #18.abc</html>",
                WafVendor::Akamai,
            ),
            (
                "akamai rendered 200 block",
                200,
                hdrs(&[("content-type", "text/html")]),
                b"<html><title>Access Denied</title>Reference #18.abc.edgesuite.net</html>",
                WafVendor::Akamai,
            ),
            (
                "perimeterx captcha",
                403,
                hdrs(&[("content-type", "text/html")]),
                b"<html><div id='px-captcha'></div><script src='https://captcha.px-cdn.net/a.js'></script></html>",
                WafVendor::PerimeterX,
            ),
            (
                "aws waf challenge",
                202,
                hdrs(&[("x-amzn-waf-action", "challenge")]),
                b"<html><script src='https://token.awswaf.com/challenge.js'></script></html>",
                WafVendor::AwsWaf,
            ),
            (
                "incapsula interstitial",
                200,
                hdrs(&[("content-type", "text/html")]),
                b"<html><body>Request unsuccessful. Incapsula incident ID: 12345</body></html>",
                WafVendor::Incapsula,
            ),
            (
                "vercel security checkpoint",
                429,
                hdrs(&[
                    ("x-vercel-mitigated", "challenge"),
                    ("set-cookie", "_vc_rcs=abc123; Path=/"),
                ]),
                b"<html><title>Vercel Security Checkpoint</title><body>We're verifying your browser</body></html>",
                WafVendor::Vercel,
            ),
        ];

        for (label, status, headers, body, expected) in cases {
            assert_eq!(
                classify_waf(*status, headers, body),
                Some(*expected),
                "case {label}"
            );
            assert!(
                expected.browser_bypassable(),
                "WAF vendor {expected} must be eligible for Chrome escalation (#129)"
            );
            let strategy = expected.strategy();
            assert!(strategy.browser_bypassable);
            assert!(strategy.challenge_settle_timeout_ms > 0);
            assert!(strategy.passive_wait_ms > 0);
            assert!(strategy.max_settle_cycles > 0);
            assert_eq!(
                strategy.run_cloudflare_solver,
                *expected == WafVendor::Cloudflare
            );
        }
        assert_eq!(WafVendor::ALL.len(), 7);
        assert!(WafVendor::ALL.iter().all(|v| v.browser_bypassable()));
    }

    #[test]
    fn detects_akamai_error_reference_pages_even_on_http_200_without_edgesuite_text() {
        // Bare reference-only HTML (Rakuten-style #236 false success).
        let bare = b"<html><head><title>Error</title></head><body><p>Reference #18.30153b17.1764945123.1a2b3c4d</p></body></html>";
        assert_eq!(classify_waf(200, &[], bare), Some(WafVendor::Akamai));
        let err = crate::content::content_defect(
            200,
            &hdrs(&[("content-type", "text/html; charset=utf-8")]),
            bare,
            crate::FetchTier::Http,
            "https://www.rakuten.co.jp/",
        )
        .expect("bare Akamai reference page must not succeed");
        assert_eq!(err.kind, crate::FetchErrorKind::Blocked);
        assert_eq!(err.kind.as_str(), "source_refused");
        assert_eq!(err.waf_vendor, Some(WafVendor::Akamai));

        // Access Denied + Reference # without `edgesuite.net` or `akamai` substring.
        let access_denied = b"<html><head><title>Access Denied</title></head><body><h1>Access Denied</h1><p>You don't have permission to access \"https://www.rakuten.co.jp/\" on this server.</p><p>Reference #18.30153b17.1764945123.1a2b3c4d</p></body></html>";
        assert_eq!(
            classify_waf(200, &[], access_denied),
            Some(WafVendor::Akamai)
        );

        // Generic Akamai edge processing error.
        let edge_err = b"<html><body>An error occurred while processing your request.<p>Reference #30.30153b17.1764945123.abcdef01</p></body></html>";
        assert_eq!(classify_waf(200, &[], edge_err), Some(WafVendor::Akamai));

        // Plain-text reference-only response.
        assert_eq!(
            classify_waf(200, &[], b"Reference #18.30153b17.1764945123.1a2b3c4d"),
            Some(WafVendor::Akamai)
        );

        // Reference hidden after > 32 KiB inline script block.
        let mut scripted = format!(
            "<html><head><script>{}</script></head><body><p>Reference #18.30153b17.1764945123.1a2b3c4d</p></body></html>",
            "var x = 1;\n".repeat(4_000)
        )
        .into_bytes();
        assert!(scripted.len() > 32 * 1024);
        assert_eq!(classify_waf(200, &[], &scripted), Some(WafVendor::Akamai));
        scripted.clear();

        // Short Japanese custom error page with Akamai reference.
        let jp_err = "<html><body><p>現在アクセスできません。しばらく時間をおいて再度お試しください。</p><p>Reference #18.30153b17.1764945123.1a2b3c4d</p></body></html>".as_bytes();
        assert_eq!(classify_waf(200, &[], jp_err), Some(WafVendor::Akamai));

        // Long technical article quoting an Akamai Reference # must NOT be flagged.
        let filler = "This engineering postmortem explains how CDN edge diagnostics correlate log entries across distributed caches. ".repeat(14);
        let article = format!(
            "<html><body><article><h1>Debugging Access Denied errors</h1><p>{filler}</p><p>Example token: Reference #18.30153b17.1764945123.1a2b3c4d</p></article></body></html>"
        );
        assert_eq!(
            classify_waf(200, &hdrs(&[("server", "AkamaiGHost")]), article.as_bytes(),),
            None
        );

        // Ordinary prose with a non-Akamai reference number must NOT be flagged.
        let non_akamai =
            b"<html><body><p>See Reference #1.2 for the latest catalog.</p></body></html>";
        assert_eq!(classify_waf(200, &[], non_akamai), None);

        // Medium prose mentioning a reference ID without error phrasing or Akamai headers must NOT be flagged.
        let prose = b"<html><body><p>We recorded incident Reference #18.30153b17.1764945123.1a2b3c4d during our Tuesday morning migration rehearsal with the infrastructure engineering team.</p></body></html>";
        assert_eq!(classify_waf(200, &[], prose), None);
    }

    #[test]
    fn fixture_matrix_adversarial_botwalls_classify_with_expected_confidence() {
        struct Fixture<'a> {
            name: &'a str,
            status: u16,
            headers: &'a [(&'a str, &'a str)],
            body: &'a str,
            expected_vendor: WafVendor,
            expected_confidence: WafConfidence,
        }

        let fixtures = [
            Fixture {
                name: "cloudflare cf-mitigated header",
                status: 403,
                headers: &[("cf-mitigated", "challenge"), ("server", "cloudflare")],
                body: "<html><title>Just a moment...</title><body>Enable JavaScript</body></html>",
                expected_vendor: WafVendor::Cloudflare,
                expected_confidence: WafConfidence::High,
            },
            Fixture {
                name: "cloudflare turnstile interstitial body",
                status: 200,
                headers: &[("content-type", "text/html")],
                body: "<html><head><title>Just a moment...</title></head><body><div class='cf-turnstile'></div>Verify you are human before continuing.</body></html>",
                expected_vendor: WafVendor::Cloudflare,
                expected_confidence: WafConfidence::Medium,
            },
            Fixture {
                name: "cloudflare iuam _cf_chl_opt body",
                status: 200,
                headers: &[("content-type", "text/html")],
                body: "<html><script>window._cf_chl_opt={cType:'managed'};</script><body>Checking your browser before accessing example.com.</body></html>",
                expected_vendor: WafVendor::Cloudflare,
                expected_confidence: WafConfidence::Medium,
            },
            Fixture {
                name: "datadome x-datadome protected header",
                status: 403,
                headers: &[("x-datadome", "protected")],
                body: "<html><body>Access blocked</body></html>",
                expected_vendor: WafVendor::DataDome,
                expected_confidence: WafConfidence::High,
            },
            Fixture {
                name: "datadome interstitial body",
                status: 200,
                headers: &[("content-type", "text/html")],
                body: "<html><body><iframe src='https://geo.captcha-delivery.com/captcha/?initialCid=1'></iframe></body></html>",
                expected_vendor: WafVendor::DataDome,
                expected_confidence: WafConfidence::Medium,
            },
            Fixture {
                name: "akamai 403 with _abck cookie",
                status: 403,
                headers: &[("set-cookie", "_abck=12345~0~abc; Path=/")],
                body: "<html><body>Access Denied</body></html>",
                expected_vendor: WafVendor::Akamai,
                expected_confidence: WafConfidence::High,
            },
            Fixture {
                name: "akamai 200 reference error body",
                status: 200,
                headers: &[("content-type", "text/html")],
                body: "<html><title>Access Denied</title><body>Reference #18.30153b17.1764945123.1a2b3c4d</body></html>",
                expected_vendor: WafVendor::Akamai,
                expected_confidence: WafConfidence::Medium,
            },
            Fixture {
                name: "perimeterx 403 with _px3 cookie",
                status: 403,
                headers: &[("set-cookie", "_px3=token123; Path=/")],
                body: "<html><body>Access to this page has been denied.</body></html>",
                expected_vendor: WafVendor::PerimeterX,
                expected_confidence: WafConfidence::High,
            },
            Fixture {
                name: "perimeterx human px-captcha body",
                status: 200,
                headers: &[("content-type", "text/html")],
                body: "<html><body><div id='px-captcha'></div><p>Press & Hold to confirm you are a human.</p></body></html>",
                expected_vendor: WafVendor::PerimeterX,
                expected_confidence: WafConfidence::Medium,
            },
            Fixture {
                name: "imperva incapsula 403 with reese84 cookie",
                status: 403,
                headers: &[("set-cookie", "reese84=3:abc; Path=/")],
                body: "<html><body>Blocked</body></html>",
                expected_vendor: WafVendor::Incapsula,
                expected_confidence: WafConfidence::High,
            },
            Fixture {
                name: "imperva incapsula 200 incident body",
                status: 200,
                headers: &[("content-type", "text/html")],
                body: "<html><body>Request unsuccessful. Incapsula incident ID: 99887766</body></html>",
                expected_vendor: WafVendor::Incapsula,
                expected_confidence: WafConfidence::Medium,
            },
            Fixture {
                name: "aws waf x-amzn-waf-action challenge",
                status: 202,
                headers: &[("x-amzn-waf-action", "challenge")],
                body: "<html><body></body></html>",
                expected_vendor: WafVendor::AwsWaf,
                expected_confidence: WafConfidence::High,
            },
            Fixture {
                name: "aws waf captcha body",
                status: 200,
                headers: &[("content-type", "text/html")],
                body: "<html><body><div id='aws-waf-captcha'></div><script src='https://token.awswaf.com/c.js'></script></body></html>",
                expected_vendor: WafVendor::AwsWaf,
                expected_confidence: WafConfidence::Medium,
            },
            Fixture {
                name: "vercel x-vercel-mitigated challenge header",
                status: 429,
                headers: &[("x-vercel-mitigated", "challenge"), ("server", "Vercel")],
                body: "<html><body>Verifying your browser</body></html>",
                expected_vendor: WafVendor::Vercel,
                expected_confidence: WafConfidence::High,
            },
            Fixture {
                name: "vercel 403 with _vc_rcs cookie",
                status: 403,
                headers: &[("set-cookie", "_vc_rcs=xyz; Path=/; HttpOnly")],
                body: "<html><body>Forbidden</body></html>",
                expected_vendor: WafVendor::Vercel,
                expected_confidence: WafConfidence::High,
            },
            Fixture {
                name: "vercel 200 security checkpoint body",
                status: 200,
                headers: &[("content-type", "text/html")],
                body: "<html><head><title>Vercel Security Checkpoint</title></head><body>We're verifying your browser before granting access.</body></html>",
                expected_vendor: WafVendor::Vercel,
                expected_confidence: WafConfidence::Medium,
            },
        ];

        for fixture in fixtures {
            let verdict = classify_waf_detailed(
                fixture.status,
                &hdrs(fixture.headers),
                fixture.body.as_bytes(),
            )
            .unwrap_or_else(|| panic!("fixture '{}' must classify as WAF", fixture.name));
            assert_eq!(verdict.vendor, fixture.expected_vendor, "{}", fixture.name);
            assert_eq!(
                verdict.confidence, fixture.expected_confidence,
                "{}",
                fixture.name
            );
            assert!(!verdict.signals.is_empty(), "{}", fixture.name);
        }
    }

    #[test]
    fn fixture_matrix_normal_articles_mentioning_wafs_and_captchas_are_not_misclassified() {
        let rich_prose = "Modern web infrastructure relies on edge security layers, rate limiting, and bot protection to absorb volumetric abuse while keeping latency low for legitimate readers and API clients. Engineers debugging production traffic often inspect response headers, challenge tokens, and interstitial markup when verifying origin cache behavior across multiple regions.";
        type NormalArticleFixture<'a> = (&'a str, &'a [(&'a str, &'a str)], String);
        let fixtures: &[NormalArticleFixture<'_>] = &[
            (
                "article about cloudflare turnstile and _cf_chl_opt",
                &[("server", "cloudflare"), ("cf-ray", "90123456-NRT")],
                format!(
                    "<html><head><title>Understanding Cloudflare Turnstile</title></head><body><article><h1>Cloudflare Bot Protection</h1><p>{rich_prose}</p><p>During a managed challenge, Cloudflare injects _cf_chl_opt and displays Checking your browser before accessing the target domain, along with a cf-turnstile widget.</p></article></body></html>"
                ),
            ),
            (
                "article about datadome captcha-delivery interstitial",
                &[("content-type", "text/html")],
                format!(
                    "<html><body><main><h1>Analyzing DataDome Interstitials</h1><p>{rich_prose}</p><p>DataDome serves its CAPTCHA interstitial from geo.captcha-delivery.com and loads dd.js for client telemetry.</p></main></body></html>"
                ),
            ),
            (
                "article about perimeterx px-captcha and human security",
                &[("content-type", "text/html")],
                format!(
                    "<html><body><article><h1>PerimeterX / HUMAN Security Architecture</h1><p>{rich_prose}</p><p>When PerimeterX blocks automated requests it renders a px-captcha challenge via captcha.px-cdn.net with a Press & Hold prompt.</p></article></body></html>"
                ),
            ),
            (
                "aws waf documentation mentioning aws-waf-captcha and token.awswaf.com",
                &[("content-type", "text/html")],
                format!(
                    "<html><body><main><h1>AWS WAF Bot Control Guide</h1><p>{rich_prose}</p><p>Configure aws-waf-captcha integration so browsers fetch challenge scripts from token.awswaf.com before retrying.</p></main></body></html>"
                ),
            ),
            (
                "imperva incapsula troubleshooting doc",
                &[("x-iinfo", "12-34567890-0"), ("x-cdn", "Imperva")],
                format!(
                    "<html><body><article><h1>Imperva Incident ID Diagnostics</h1><p>{rich_prose}</p><p>Ask customers to share the Incapsula incident ID and inspect requests to /_incapsula_resource in browser developer tools.</p></article></body></html>"
                ),
            ),
            (
                "vercel docs explaining vercel security checkpoint",
                &[("server", "Vercel"), ("x-vercel-id", "hnd1::abc123")],
                format!(
                    "<html><body><main><h1>Vercel Security Checkpoint Documentation</h1><p>{rich_prose}</p><p>Attack Challenge Mode displays the Vercel Security Checkpoint and issues a _vc_rcs cookie once browser verification completes.</p></main></body></html>"
                ),
            ),
            (
                "blog post quoting google unusual traffic page",
                &[("content-type", "text/html")],
                format!(
                    "<html><body><article><h1>Handling Rate Limits</h1><p>{rich_prose}</p><p>Search engines may redirect to /sorry/ with the notice: Our systems have detected unusual traffic from your computer network.</p></article></body></html>"
                ),
            ),
        ];

        for (name, headers, html) in fixtures {
            let h = hdrs(headers);
            assert_eq!(
                classify_waf(200, &h, html.as_bytes()),
                None,
                "normal article '{name}' must not be classified as a WAF bot-wall"
            );
            assert!(
                !crate::challenge_detected(&h, html.as_bytes()),
                "normal article '{name}' must not trigger challenge_detected"
            );
            assert_eq!(
                classify_challenge(200, &h, html.as_bytes()),
                None,
                "normal article '{name}' must not trigger classify_challenge"
            );
        }
    }

    #[test]
    fn classify_challenge_covers_all_five_kinds_and_hitl_hints() {
        // 1. InteractiveChallenge (Cloudflare Turnstile + Retry-After)
        let turnstile = classify_challenge(
            403,
            &hdrs(&[
                ("cf-mitigated", "challenge"),
                ("server", "cloudflare"),
                ("retry-after", "30"),
            ]),
            b"<html><title>Just a moment...</title><div class='cf-turnstile'></div>Verify you are human</html>",
        )
        .expect("turnstile must classify");
        assert_eq!(turnstile.kind, ChallengeKind::InteractiveChallenge);
        assert_eq!(turnstile.provider_hint, Some(WafVendor::Cloudflare));
        assert_eq!(turnstile.retry_after_secs, Some(30));
        assert!(turnstile.hitl_actionable);
        assert!(turnstile.hitl_hint.contains("SessionHandoffJar"));

        // 2. AuthRequired (HTTP 401 + thin password form)
        let auth_401 = classify_challenge(
            401,
            &hdrs(&[("www-authenticate", "Bearer realm=\"api\"")]),
            b"Unauthorized",
        )
        .expect("401 must classify");
        assert_eq!(auth_401.kind, ChallengeKind::AuthRequired);
        assert_eq!(auth_401.provider_hint, None);
        assert!(auth_401.hitl_actionable);

        let auth_form = classify_challenge(
            200,
            &hdrs(&[("content-type", "text/html")]),
            b"<html><body><form><input type='email'><input type='password'><button>Sign in</button></form></body></html>",
        )
        .expect("thin password login form must classify");
        assert_eq!(auth_form.kind, ChallengeKind::AuthRequired);
        assert!(auth_form.hitl_actionable);

        // 3. RateLimited (HTTP 429 with Retry-After)
        let rate_limited = classify_challenge(
            429,
            &hdrs(&[("retry-after", "120"), ("content-type", "application/json")]),
            br#"{"error":"too many requests"}"#,
        )
        .expect("429 must classify");
        assert_eq!(rate_limited.kind, ChallengeKind::RateLimited);
        assert_eq!(rate_limited.provider_hint, None);
        assert_eq!(rate_limited.retry_after_secs, Some(120));
        assert!(!rate_limited.hitl_actionable);

        // 4. GeoBlocked (HTTP 451 + body geo restriction)
        let geo_451 = classify_challenge(
            451,
            &hdrs(&[("content-type", "text/html")]),
            b"<html><body>Unavailable For Legal Reasons</body></html>",
        )
        .expect("451 must classify");
        assert_eq!(geo_451.kind, ChallengeKind::GeoBlocked);
        assert!(!geo_451.hitl_actionable);

        let geo_body = classify_challenge(
            403,
            &hdrs(&[("content-type", "text/html")]),
            b"<html><body>Sorry, this content is not available in your country.</body></html>",
        )
        .expect("geo-blocked body must classify");
        assert_eq!(geo_body.kind, ChallengeKind::GeoBlocked);
        assert!(!geo_body.hitl_actionable);

        // 5. JsRequired (AWS WAF 202 JS challenge + generic noscript gate)
        let aws_js = classify_challenge(
            202,
            &hdrs(&[("x-amzn-waf-action", "challenge")]),
            b"<html><script src='https://token.awswaf.com/challenge.js'></script></html>",
        )
        .expect("aws waf 202 challenge must classify");
        assert_eq!(aws_js.kind, ChallengeKind::JsRequired);
        assert_eq!(aws_js.provider_hint, Some(WafVendor::AwsWaf));
        assert!(aws_js.hitl_actionable);

        let generic_js = classify_challenge(
            200,
            &hdrs(&[("content-type", "text/html")]),
            b"<html><body><noscript>Please enable JavaScript to view this site.</noscript></body></html>",
        )
        .expect("thin js-required shell must classify");
        assert_eq!(generic_js.kind, ChallengeKind::JsRequired);
        assert_eq!(generic_js.provider_hint, None);
        assert!(generic_js.hitl_actionable);
    }

    #[test]
    fn classify_challenge_with_url_detects_login_and_google_sorry_without_article_false_positives()
    {
        let sorry = classify_challenge_with_url(
            429,
            &hdrs(&[("retry-after", "60")]),
            b"<html><body>Please verify</body></html>",
            "https://www.google.com/sorry/index?continue=https://example.com",
        )
        .expect("google /sorry/ must classify");
        assert_eq!(sorry.kind, ChallengeKind::RateLimited);

        let sorry_200 = classify_challenge_with_url(
            200,
            &hdrs(&[("content-type", "text/html")]),
            b"<html><body>Please verify</body></html>",
            "https://www.google.com/sorry/index",
        )
        .expect("google /sorry/ 200 must classify");
        assert_eq!(sorry_200.kind, ChallengeKind::InteractiveChallenge);
        assert_eq!(sorry_200.provider_hint, Some(WafVendor::Google));
        assert!(sorry_200.hitl_actionable);

        let login_redirect = classify_challenge_with_url(
            200,
            &hdrs(&[("content-type", "text/html")]),
            b"<html><head><title>Account</title></head><body><p>Welcome back</p></body></html>",
            "https://app.example.com/auth/login?return_to=/dashboard",
        )
        .expect("thin login redirect must classify as auth_required");
        assert_eq!(login_redirect.kind, ChallengeKind::AuthRequired);
        assert!(login_redirect.hitl_actionable);

        // Rich 200 HTML article on normal URL mentioning geo-block, login, and JS must NOT classify.
        let rich = "Engineering documentation on HTTP status codes, authentication flows, regional licensing, and progressive enhancement. ".repeat(16);
        let article = format!(
            "<html><body><article><h1>Web Platform Guide</h1><p>{rich}</p><p>Sites may show 'Please enable JavaScript', 'not available in your country', or 'Login required' when a session expires.</p></article></body></html>"
        );
        assert_eq!(
            classify_challenge_with_url(
                200,
                &hdrs(&[("content-type", "text/html; charset=utf-8")]),
                article.as_bytes(),
                "https://docs.example.com/guide",
            ),
            None
        );

        // Clean 200 JSON API response must short-circuit with None.
        assert_eq!(
            classify_challenge(
                200,
                &hdrs(&[("content-type", "application/json")]),
                br#"{"message":"Please enable JavaScript or sign in"}"#,
            ),
            None
        );
    }

    #[test]
    fn challenge_diagnostic_json_round_trip() {
        let diag = ChallengeDiagnostic::new(
            ChallengeKind::InteractiveChallenge,
            Some(WafVendor::Cloudflare),
            Some(45),
        );
        let json = serde_json::to_string(&diag).unwrap();
        let decoded: ChallengeDiagnostic = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, diag);
        assert_eq!(
            ChallengeKind::InteractiveChallenge.to_string(),
            "interactive_challenge"
        );
        assert_eq!(ChallengeKind::AuthRequired.to_string(), "auth_required");
        assert_eq!(ChallengeKind::RateLimited.to_string(), "rate_limited");
        assert_eq!(ChallengeKind::GeoBlocked.to_string(), "geo_blocked");
        assert_eq!(ChallengeKind::JsRequired.to_string(), "js_required");
    }

    #[test]
    fn bench_10k_challenge_classification() {
        use std::hint::black_box;
        use std::time::Instant;

        const N: usize = 10_000;
        let rich_body = format!(
            "<html><body><article><h1>Release Notes</h1><p>{}</p></article></body></html>",
            "RustScrapling provides high-throughput structured web extraction with zero-copy scanning. "
                .repeat(20)
        );
        type BenchCase<'a> = (u16, Vec<(String, String)>, &'a [u8]);
        let cases: [BenchCase<'_>; 6] = [
            (
                403,
                hdrs(&[("cf-mitigated", "challenge"), ("server", "cloudflare"), ("retry-after", "30")]),
                b"<html><title>Just a moment...</title><div class='cf-turnstile'></div>Verify you are human</html>",
            ),
            (
                429,
                hdrs(&[("retry-after", "60"), ("content-type", "application/json")]),
                br#"{"error":"rate limit exceeded"}"#,
            ),
            (
                401,
                hdrs(&[("www-authenticate", "Bearer")]),
                b"Unauthorized",
            ),
            (
                451,
                hdrs(&[("content-type", "text/html")]),
                b"<html><body>Not available in your country</body></html>",
            ),
            (
                200,
                hdrs(&[("content-type", "application/json")]),
                br#"{"status":"ok","items":[1,2,3]}"#,
            ),
            (
                200,
                hdrs(&[("content-type", "text/html; charset=utf-8")]),
                rich_body.as_bytes(),
            ),
        ];

        // 1. Allocating classify_waf_detailed (before-style baseline on WAF hits)
        let start_detailed = Instant::now();
        let mut detailed_hits = 0usize;
        for i in 0..N {
            let (status, headers, body) = &cases[i % cases.len()];
            if classify_waf_detailed(black_box(*status), black_box(headers), black_box(body))
                .is_some()
            {
                detailed_hits += 1;
            }
        }
        let detailed_elapsed = start_detailed.elapsed();

        // 2. Zero-alloc classify_waf (after refactor)
        let start_waf = Instant::now();
        let mut waf_hits = 0usize;
        for i in 0..N {
            let (status, headers, body) = &cases[i % cases.len()];
            if classify_waf(black_box(*status), black_box(headers), black_box(body)).is_some() {
                waf_hits += 1;
            }
        }
        let waf_elapsed = start_waf.elapsed();
        assert_eq!(waf_hits, detailed_hits);

        // 3. Zero-alloc structured classify_challenge
        let start_challenge = Instant::now();
        let mut challenge_hits = 0usize;
        for i in 0..N {
            let (status, headers, body) = &cases[i % cases.len()];
            if classify_challenge(black_box(*status), black_box(headers), black_box(body)).is_some()
            {
                challenge_hits += 1;
            }
        }
        let challenge_elapsed = start_challenge.elapsed();
        assert!(challenge_hits > waf_hits);

        eprintln!(
            "\n[L6-03 challenge classification micro-benchmarks (N={N})]\n\
             | Benchmark | Total (ms) | ns/op | Throughput (ops/s) |\n\
             |---|---:|---:|---:|\n\
             | classify_waf_detailed (alloc signals) | {:.3} | {:.1} | {:.0} |\n\
             | classify_waf (zero-alloc core) | {:.3} | {:.1} | {:.0} |\n\
             | classify_challenge (structured zero-alloc) | {:.3} | {:.1} | {:.0} |",
            detailed_elapsed.as_secs_f64() * 1e3,
            detailed_elapsed.as_nanos() as f64 / N as f64,
            N as f64 / detailed_elapsed.as_secs_f64(),
            waf_elapsed.as_secs_f64() * 1e3,
            waf_elapsed.as_nanos() as f64 / N as f64,
            N as f64 / waf_elapsed.as_secs_f64(),
            challenge_elapsed.as_secs_f64() * 1e3,
            challenge_elapsed.as_nanos() as f64 / N as f64,
            N as f64 / challenge_elapsed.as_secs_f64(),
        );
    }

    #[test]
    fn classifies_http_200_checking_your_browser_recaptcha_interstitial() {
        let headers = vec![(
            "content-type".to_string(),
            "text/html; charset=utf-8".to_string(),
        )];
        let body = b"<!doctype html><html><head><title>Checking your browser - reCAPTCHA</title></head>\
            <body><h1>Checking your browser - reCAPTCHA</h1>\
            <p>Checking your browser before accessing ncbi.nlm.nih.gov ...</p>\
            <p>Click here if you are not automatically redirected after 5 seconds.</p></body></html>";
        let diag = classify_challenge(200, &headers, body)
            .expect("HTTP 200 browser-check reCAPTCHA interstitial must be classified");
        assert_eq!(diag.kind, ChallengeKind::InteractiveChallenge);
    }
}
