//! Opt-in Mobile App Client Layer (Issue #313).
//!
//! Learns reusable mobile-app API adapters from proxy-captured HAR 1.2 JSON
//! traffic, isolates all credentials and signing material into vault references
//! (never persisted in plaintext in adapter definitions, logs, or outputs),
//! detects TLS certificate pinning as a structured typed error, and tracks
//! per-adapter freshness and health with structured fallback signals to
//! Web/HTTP/browser tiers when endpoints break or drift.
//!
//! Strictly opt-in: standard HTTP and browser fetch paths never load or invoke
//! this module.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rustscrapling_http::{HttpClient, HttpRequest};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::learning::{now_unix_ms, AlternateStats, LearningStore};
use crate::private_file;

/// Schema version for persisted `AppClientAdapter` files.
pub const APP_ADAPTER_SCHEMA_VERSION: u32 = 1;

/// Environment variable overriding the default app adapter store directory.
pub const APP_STORE_DIR_ENV: &str = "RUSTSCRAPLING_APP_STORE_DIR";

/// Default number of consecutive failures before an adapter is marked `broken`.
pub const DEFAULT_BROKEN_THRESHOLD: u32 = 3;

/// Marker used when redacting secret values from text or JSON outputs.
pub const REDACTED_MARKER: &str = "[REDACTED]";

const SECRET_HEADER_EXACT: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
    "x-auth-token",
    "x-api-key",
    "x-csrf-token",
    "x-xsrf-token",
    "x-access-token",
    "x-session-token",
    "x-signature",
    "x-sign",
    "x-hmac",
    "x-hmac-signature",
    "x-signing-key",
    "x-secret",
    "x-client-secret",
];

const SECRET_HEADER_SUBSTRINGS: &[&str] = &[
    "auth",
    "token",
    "cookie",
    "secret",
    "signature",
    "signing",
    "apikey",
    "api-key",
    "password",
    "passwd",
    "credential",
    "private-key",
    "hmac",
];

const SECRET_QUERY_SUBSTRINGS: &[&str] = &[
    "token",
    "secret",
    "auth",
    "apikey",
    "api_key",
    "sig",
    "signature",
    "signing",
    "key",
    "password",
    "passwd",
    "session",
    "cookie",
];

const CERT_PINNING_INDICATORS: &[&str] = &[
    "certificate pinning",
    "cert_pinned",
    "cert-pinned",
    "ssl_pinning",
    "ssl pinning",
    "pinning",
    "err_ssl_pinned_key_not_in_cert_chain",
    "certificate_unknown",
    "bad_certificate",
    "sslpeerunverifiedexception",
    "nsurlerrordomain -1202",
    "trust anchor",
    "proxy_tls_rejected",
    "tls handshake failed",
    "ssl handshake failed",
    "untrusted_cert",
    "net::err_cert",
    "pkix path validation failed",
    "certificate verify failed",
];

/// Headers that are transport/hop-by-hop noise and should not be copied into
/// learned mobile app adapters.
const SKIPPED_TRANSPORT_HEADERS: &[&str] = &[
    "host",
    "content-length",
    "connection",
    "keep-alive",
    "transfer-encoding",
    "upgrade",
    "proxy-connection",
    "te",
    "trailer",
    "accept-encoding",
    "content-encoding",
    "user-agent",
    ":authority",
    ":method",
    ":path",
    ":scheme",
];

/// Target mobile platform for an `AppClientAdapter`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AppPlatform {
    Ios,
    Android,
}

impl AppPlatform {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ios => "ios",
            Self::Android => "android",
        }
    }

    pub fn from_label(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ios" | "iphone" | "ipad" | "apple" => Ok(Self::Ios),
            "android" | "aos" => Ok(Self::Android),
            other => Err(format!(
                "unsupported app platform '{other}' (expected 'ios' or 'android')"
            )),
        }
    }
}

impl fmt::Display for AppPlatform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Health status of a learned mobile app adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppHealthStatus {
    Healthy,
    Degraded,
    Broken,
}

impl AppHealthStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::Degraded => "degraded",
            Self::Broken => "broken",
        }
    }
}

impl fmt::Display for AppHealthStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured error returned when capturing or probing mobile app traffic fails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AppCaptureError {
    /// Target app enforces TLS certificate pinning or rejects proxy capture.
    CertPinned {
        host: String,
        reason: String,
        hint: String,
    },
    /// Input HAR JSON is malformed or missing required HAR 1.2 fields.
    InvalidHar { reason: String },
    /// No suitable JSON API endpoint could be extracted from the capture.
    NoApiEndpointFound { reason: String },
    /// Filesystem or transport I/O failure.
    Io { reason: String },
}

impl fmt::Display for AppCaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CertPinned { host, reason, hint } => {
                write!(f, "cert_pinned for host '{host}': {reason} (hint: {hint})")
            }
            Self::InvalidHar { reason } => write!(f, "invalid HAR capture: {reason}"),
            Self::NoApiEndpointFound { reason } => {
                write!(f, "no API endpoint found in capture: {reason}")
            }
            Self::Io { reason } => write!(f, "app client I/O error: {reason}"),
        }
    }
}

impl std::error::Error for AppCaptureError {}

/// Mobile app client identity metadata learned from HAR headers (secret-free).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppIdentity {
    pub app_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
    pub platform: AppPlatform,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    /// Non-secret custom app headers (e.g. `X-App-Version`, `X-Client-Id`, `Accept-Language`).
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

/// Reference to a secret stored in the encrypted local vault.
/// Never carries the raw secret value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultSecretRef {
    /// Target HTTP header name (or query parameter name when `location == "query"`).
    pub header_name: String,
    /// Where the secret is injected (`"header"` or `"query"`).
    #[serde(default = "default_secret_location")]
    pub location: String,
    /// Vault scope (e.g. `app:<adapter_name>` or `auth:<domain>`).
    pub vault_scope: String,
    /// Vault key identifier within `vault_scope`.
    pub vault_key: String,
    /// Optional Read-Only Auth Vault profile name (`--vault-profile`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault_profile: Option<String>,
    /// Optional auth scheme metadata (e.g. `"Bearer"`, `"HMAC"`), never the secret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheme: Option<String>,
}

fn default_secret_location() -> String {
    "header".to_owned()
}

/// Learned API endpoint template (secret query parameters stripped).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointTemplate {
    pub method: String,
    pub url_template: String,
    pub host: String,
    #[serde(default)]
    pub query_defaults: BTreeMap<String, String>,
}

/// Mapping from JSON API response fields to structured items & Markdown.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseFieldMapping {
    /// Dot-separated path to an array of items (empty/None for root object or root array).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url_field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_field: Option<String>,
    /// Observed JSON keys used to detect upstream schema drift.
    #[serde(default)]
    pub expected_keys: Vec<String>,
}

/// Per-adapter freshness and health tracking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppAdapterHealth {
    pub status: AppHealthStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_attempt_at: Option<u64>,
    #[serde(default)]
    pub consecutive_failures: u32,
    #[serde(default)]
    pub total_successes: u64,
    #[serde(default)]
    pub total_failures: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_status_code: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

impl Default for AppAdapterHealth {
    fn default() -> Self {
        Self {
            status: AppHealthStatus::Healthy,
            last_success_at: None,
            last_attempt_at: None,
            consecutive_failures: 0,
            total_successes: 0,
            total_failures: 0,
            last_status_code: None,
            last_error: None,
        }
    }
}

/// Human-editable, secret-free Mobile App Client Adapter definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppClientAdapter {
    pub schema_version: u32,
    pub name: String,
    pub identity: AppIdentity,
    pub endpoint: EndpointTemplate,
    #[serde(default)]
    pub vault_refs: Vec<VaultSecretRef>,
    #[serde(default)]
    pub mapping: ResponseFieldMapping,
    #[serde(default)]
    pub health: AppAdapterHealth,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_url: Option<String>,
    pub created_at: u64,
    pub updated_at: u64,
}

impl AppClientAdapter {
    /// Record a successful live app-tier fetch, resetting consecutive failures
    /// and updating `last_success_at`.
    pub fn record_success(&mut self, now_unix: u64, status_code: u16) {
        self.health.status = AppHealthStatus::Healthy;
        self.health.last_success_at = Some(now_unix);
        self.health.last_attempt_at = Some(now_unix);
        self.health.consecutive_failures = 0;
        self.health.total_successes = self.health.total_successes.saturating_add(1);
        self.health.last_status_code = Some(status_code);
        self.health.last_error = None;
        self.updated_at = now_unix;
    }

    /// Record a failed app-tier fetch or schema drift.
    /// When `hard_break` is true (e.g. HTTP 410/426 or schema drift) or
    /// `consecutive_failures >= DEFAULT_BROKEN_THRESHOLD`, status transitions
    /// directly to `Broken`; otherwise `Degraded`.
    pub fn record_failure(
        &mut self,
        now_unix: u64,
        status_code: Option<u16>,
        reason: impl Into<String>,
        hard_break: bool,
    ) {
        self.health.last_attempt_at = Some(now_unix);
        self.health.consecutive_failures = self.health.consecutive_failures.saturating_add(1);
        self.health.total_failures = self.health.total_failures.saturating_add(1);
        self.health.last_status_code = status_code;
        self.health.last_error = Some(reason.into());
        self.health.status =
            if hard_break || self.health.consecutive_failures >= DEFAULT_BROKEN_THRESHOLD {
                AppHealthStatus::Broken
            } else {
                AppHealthStatus::Degraded
            };
        self.updated_at = now_unix;
    }

    /// Returns `true` when the adapter has not succeeded within `max_age_secs`.
    pub fn is_stale(&self, now_unix: u64, max_age_secs: u64) -> bool {
        match self.health.last_success_at {
            Some(ts) => now_unix.saturating_sub(ts) > max_age_secs,
            None => false,
        }
    }

    /// Verify that no secret header names leaked into `identity.headers`.
    pub fn audit_secret_isolation(&self) -> Vec<String> {
        let mut violations = Vec::new();
        for header_name in self.identity.headers.keys() {
            if is_secret_header(header_name) {
                violations.push(format!(
                    "secret header '{header_name}' present in plaintext adapter headers"
                ));
            }
        }
        for param_name in self.endpoint.query_defaults.keys() {
            if is_secret_query_param(param_name) {
                violations.push(format!(
                    "secret query parameter '{param_name}' present in plaintext query_defaults"
                ));
            }
        }
        violations
    }

    /// Serialize to human-editable TOML.
    pub fn to_toml_string(&self) -> Result<String, String> {
        toml::to_string_pretty(self).map_err(|e| format!("serializing app adapter TOML: {e}"))
    }

    /// Parse from TOML or JSON.
    pub fn from_str_auto(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim_start();
        if trimmed.starts_with('{') {
            serde_json::from_str(trimmed).map_err(|e| format!("parsing app adapter JSON: {e}"))
        } else {
            toml::from_str(raw).map_err(|e| format!("parsing app adapter TOML: {e}"))
        }
    }
}

/// Reason why an app-tier request should fall back to Web/HTTP/browser tiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppFallbackReason {
    AuthRejected,
    EndpointGone,
    UpgradeRequired,
    SchemaDrift,
    CertPinned,
    AdapterBroken,
    HttpError,
}

impl AppFallbackReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AuthRejected => "auth_rejected",
            Self::EndpointGone => "endpoint_gone",
            Self::UpgradeRequired => "upgrade_required",
            Self::SchemaDrift => "schema_drift",
            Self::CertPinned => "cert_pinned",
            Self::AdapterBroken => "adapter_broken",
            Self::HttpError => "http_error",
        }
    }
}

/// Structured fallback signal telling callers / orchestrators to fall back to
/// Web, HTTP, or browser tiers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppFallbackSignal {
    pub should_fallback: bool,
    pub reason: AppFallbackReason,
    pub recommended_tiers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_url: Option<String>,
}

/// Extracted secret value held ONLY in memory during `learn_from_har_str` so
/// the caller can seal it into `LocalVault`. Never serialized to disk.
#[derive(Debug, Clone)]
pub struct ExtractedSecret {
    pub vault_ref: VaultSecretRef,
    pub raw_value: String,
}

/// Options for learning an `AppClientAdapter` from a HAR 1.2 capture.
#[derive(Debug, Clone)]
pub struct LearnOptions {
    pub name: String,
    pub platform_override: Option<AppPlatform>,
    pub vault_profile: Option<String>,
    pub fallback_url: Option<String>,
}

/// Result of learning an adapter from a HAR 1.2 capture.
#[derive(Debug, Clone)]
pub struct LearnResult {
    pub adapter: AppClientAdapter,
    /// Raw secret values extracted from the HAR for immediate sealing into
    /// `LocalVault`. Never serialized into the adapter file or stdout.
    pub extracted_secrets: Vec<ExtractedSecret>,
    /// Names of headers/query params stripped into vault references.
    pub stripped_secret_headers: Vec<String>,
}

/// Extracted structured items + Markdown produced from a mobile app JSON response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppExtractedContent {
    pub items: Vec<Value>,
    pub markdown: String,
    pub matched_keys: Vec<String>,
}

/// Schema drift diagnostic returned when a live response no longer matches the
/// learned `ResponseFieldMapping`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaDriftError {
    pub expected_keys: Vec<String>,
    pub observed_keys: Vec<String>,
    pub detail: String,
}

/// Outcome of executing a live `AppClientAdapter` request.
#[derive(Debug, Clone)]
pub enum AppFetchOutcome {
    Success {
        status: u16,
        final_url: String,
        extracted: AppExtractedContent,
        raw_json: Value,
    },
    FallbackRequired {
        signal: AppFallbackSignal,
        body_excerpt: Option<String>,
    },
    CertPinned(AppCaptureError),
}

/// Returns current Unix timestamp in seconds.
pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Validate an adapter name so it is safe as a filename without path traversal.
pub fn validate_adapter_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("adapter name cannot be empty".into());
    }
    if trimmed == "." || trimmed == ".." || trimmed.contains("..") {
        return Err(format!("invalid adapter name '{trimmed}'"));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(format!(
            "adapter name '{trimmed}' must contain only ASCII letters, digits, '-', '_', or '.'"
        ));
    }
    Ok(trimmed.to_owned())
}

/// Returns `true` when an HTTP header name carries credentials, tokens, cookies,
/// or signing material that must be isolated into the vault.
pub fn is_secret_header(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if SECRET_HEADER_EXACT.contains(&lower.as_str()) {
        return true;
    }
    SECRET_HEADER_SUBSTRINGS
        .iter()
        .any(|needle| lower.contains(needle))
}

/// Returns `true` when a URL query parameter name looks like a credential or signature.
pub fn is_secret_query_param(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    SECRET_QUERY_SUBSTRINGS
        .iter()
        .any(|needle| lower == *needle || lower.contains(needle))
}

/// Replace any occurrence of `secrets` in `text` with `[REDACTED]`.
pub fn redact_secrets_from_str(text: &str, secrets: &[String]) -> String {
    if text.is_empty() || secrets.is_empty() {
        return text.to_owned();
    }
    let mut sorted: Vec<&str> = secrets
        .iter()
        .map(String::as_str)
        .filter(|s| s.len() >= 4)
        .collect();
    sorted.sort_by_key(|s| std::cmp::Reverse(s.len()));
    sorted.dedup();
    let mut out = text.to_owned();
    for secret in sorted {
        if out.contains(secret) {
            out = out.replace(secret, REDACTED_MARKER);
        }
    }
    out
}

/// Recursively redact `secrets` from a `serde_json::Value`.
pub fn redact_secrets_from_json(value: &mut Value, secrets: &[String]) {
    if secrets.is_empty() {
        return;
    }
    match value {
        Value::String(s) => {
            let redacted = redact_secrets_from_str(s, secrets);
            if redacted != *s {
                *s = redacted;
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                redact_secrets_from_json(item, secrets);
            }
        }
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if is_secret_header(k) && v.is_string() {
                    *v = Value::String(REDACTED_MARKER.to_owned());
                } else {
                    redact_secrets_from_json(v, secrets);
                }
            }
        }
        _ => {}
    }
}

/// Check if a text string indicates TLS certificate pinning or proxy capture rejection.
pub fn contains_cert_pinning_indicator(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    CERT_PINNING_INDICATORS
        .iter()
        .any(|needle| lower.contains(needle))
}

/// Convert a live probe or transport error message into `AppCaptureError::CertPinned`
/// if it indicates TLS certificate pinning.
pub fn detect_cert_pinning_from_probe_error(host: &str, err_msg: &str) -> Option<AppCaptureError> {
    if contains_cert_pinning_indicator(err_msg) {
        Some(AppCaptureError::CertPinned {
            host: host.to_owned(),
            reason: err_msg.trim().to_owned(),
            hint: "Target app enforces TLS certificate pinning or rejected TLS interception. Fall back to Web, HTTP, or browser tiers (`rscr auto <url>`).".to_owned(),
        })
    } else {
        None
    }
}

/// Classify an HTTP status code into a structured `AppFallbackSignal` when the
/// app endpoint rejects the client or requires an upgrade.
pub fn classify_http_status_fallback(
    status: u16,
    fallback_url: Option<&str>,
) -> Option<AppFallbackSignal> {
    let fallback_url = fallback_url.map(str::to_owned);
    match status {
        401 | 403 => Some(AppFallbackSignal {
            should_fallback: true,
            reason: AppFallbackReason::AuthRejected,
            recommended_tiers: vec!["web".into(), "http".into(), "browser".into()],
            status_code: Some(status),
            detail: format!(
                "App API rejected credentials (HTTP {status}); refresh vault token or fall back to Web/browser tiers"
            ),
            fallback_url,
        }),
        410 => Some(AppFallbackSignal {
            should_fallback: true,
            reason: AppFallbackReason::EndpointGone,
            recommended_tiers: vec!["web".into(), "http".into(), "browser".into()],
            status_code: Some(status),
            detail: "App API endpoint returned HTTP 410 Gone (deprecated/removed); re-learn adapter or fall back to Web tier".into(),
            fallback_url,
        }),
        426 => Some(AppFallbackSignal {
            should_fallback: true,
            reason: AppFallbackReason::UpgradeRequired,
            recommended_tiers: vec!["web".into(), "http".into(), "browser".into()],
            status_code: Some(status),
            detail: "App API returned HTTP 426 Upgrade Required (app version outdated); re-capture with newer app version or fall back to Web tier".into(),
            fallback_url,
        }),
        400..=599 => Some(AppFallbackSignal {
            should_fallback: true,
            reason: AppFallbackReason::HttpError,
            recommended_tiers: vec!["http".into(), "browser".into()],
            status_code: Some(status),
            detail: format!("App API returned HTTP {status}; falling back to Web/HTTP tiers"),
            fallback_url,
        }),
        _ => None,
    }
}

/// Extract header pairs from a HAR headers array `[{"name": "...", "value": "..."}]`.
fn parse_har_headers(val: Option<&Value>) -> Vec<(String, String)> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        if let (Some(name), Some(value)) = (
            item.get("name").and_then(Value::as_str),
            item.get("value").and_then(Value::as_str),
        ) {
            out.push((name.to_owned(), value.to_owned()));
        }
    }
    out
}

/// Detect whether a HAR entry represents a certificate-pinning failure.
fn detect_entry_cert_pinning(entry: &Value) -> Option<(String, String)> {
    let url_str = entry
        .pointer("/request/url")
        .and_then(Value::as_str)
        .unwrap_or("");
    let host = Url::parse(url_str)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned());

    let candidate_texts = [
        entry.get("_error").and_then(Value::as_str),
        entry.get("comment").and_then(Value::as_str),
        entry.pointer("/response/_error").and_then(Value::as_str),
        entry
            .pointer("/response/statusText")
            .and_then(Value::as_str),
        entry.pointer("/response/comment").and_then(Value::as_str),
        entry.get("_tlsError").and_then(Value::as_str),
        entry
            .pointer("/_securityDetails/error")
            .and_then(Value::as_str),
    ];

    for text in candidate_texts.into_iter().flatten() {
        if contains_cert_pinning_indicator(text) {
            return Some((host, text.trim().to_owned()));
        }
    }

    let status = entry
        .pointer("/response/status")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let security_state = entry
        .get("_securityState")
        .and_then(Value::as_str)
        .unwrap_or("");
    if status == 0 && security_state.eq_ignore_ascii_case("broken") {
        return Some((
            host,
            "TLS connection failed with broken security state (status=0)".to_owned(),
        ));
    }

    None
}

fn infer_platform(user_agent: Option<&str>, headers: &[(String, String)]) -> AppPlatform {
    for (k, v) in headers {
        let kl = k.to_ascii_lowercase();
        if matches!(
            kl.as_str(),
            "x-platform" | "x-os" | "x-os-name" | "x-client-platform"
        ) {
            let vl = v.to_ascii_lowercase();
            if vl.contains("android") {
                return AppPlatform::Android;
            }
            if vl.contains("ios") || vl.contains("iphone") || vl.contains("ipad") {
                return AppPlatform::Ios;
            }
        }
    }
    if let Some(ua) = user_agent {
        let ual = ua.to_ascii_lowercase();
        if ual.contains("android") || ual.contains("dalvik") || ual.contains("okhttp") {
            return AppPlatform::Android;
        }
        if ual.contains("ios")
            || ual.contains("iphone")
            || ual.contains("ipad")
            || ual.contains("cfnetwork")
            || ual.contains("darwin")
        {
            return AppPlatform::Ios;
        }
    }
    AppPlatform::Ios
}

fn infer_app_version(user_agent: Option<&str>, headers: &[(String, String)]) -> Option<String> {
    for (k, v) in headers {
        let kl = k.to_ascii_lowercase();
        if matches!(
            kl.as_str(),
            "x-app-version" | "app-version" | "x-client-version" | "x-version"
        ) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    if let Some(ua) = user_agent {
        if let Some(first_token) = ua.split_whitespace().next() {
            if let Some((_, ver)) = first_token.split_once('/') {
                let trimmed = ver.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
        }
    }
    None
}

fn infer_app_id(headers: &[(String, String)], fallback_name: &str) -> String {
    for (k, v) in headers {
        let kl = k.to_ascii_lowercase();
        if matches!(
            kl.as_str(),
            "x-app-id" | "x-bundle-id" | "x-package-name" | "x-client-id"
        ) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    fallback_name.to_owned()
}

fn auth_scheme_hint(header_name: &str, value: &str) -> Option<String> {
    let lower = header_name.to_ascii_lowercase();
    if lower == "authorization" || lower == "proxy-authorization" {
        if let Some((scheme, _)) = value.trim().split_once(' ') {
            let s = scheme.trim();
            if !s.is_empty() && s.len() <= 24 {
                return Some(s.to_owned());
            }
        }
    }
    if lower.contains("hmac") || lower.contains("sign") {
        return Some("HMAC".to_owned());
    }
    None
}

fn sanitize_vault_key(raw: &str) -> String {
    raw.trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn is_static_asset_url(url: &Url) -> bool {
    let path = url.path().to_ascii_lowercase();
    [
        ".js", ".css", ".png", ".jpg", ".jpeg", ".gif", ".svg", ".webp", ".woff", ".woff2", ".ttf",
        ".ico", ".mp4", ".mp3",
    ]
    .iter()
    .any(|ext| path.ends_with(ext))
}

fn parse_entry_json_body(entry: &Value) -> Option<Value> {
    let text = entry
        .pointer("/response/content/text")
        .and_then(Value::as_str)?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    serde_json::from_str::<Value>(trimmed).ok()
}

/// Infer a `ResponseFieldMapping` from a sample JSON response payload.
pub fn infer_response_mapping(sample: &Value) -> ResponseFieldMapping {
    let (items_path, sample_obj) = locate_sample_object(sample);
    let mut mapping = ResponseFieldMapping {
        items_path,
        ..ResponseFieldMapping::default()
    };

    if let Some(obj) = sample_obj.and_then(Value::as_object) {
        let keys: Vec<String> = obj.keys().cloned().collect();
        mapping.title_field = pick_field(
            obj,
            &["title", "headline", "name", "subject", "label", "slug"],
        );
        mapping.body_field = pick_field(
            obj,
            &[
                "body",
                "content",
                "text",
                "selftext",
                "description",
                "summary",
                "excerpt",
                "message",
            ],
        );
        mapping.url_field = pick_field(
            obj,
            &[
                "url",
                "link",
                "permalink",
                "canonical_url",
                "web_url",
                "href",
            ],
        );
        mapping.author_field = pick_field(
            obj,
            &["author", "author_name", "username", "creator", "by", "user"],
        );
        mapping.published_field = pick_field(
            obj,
            &[
                "published_at",
                "created_at",
                "updated_at",
                "date",
                "timestamp",
                "published",
            ],
        );
        mapping.expected_keys = keys;
    }

    mapping
}

fn locate_sample_object(sample: &Value) -> (Option<String>, Option<&Value>) {
    if let Some(arr) = sample.as_array() {
        return (None, arr.iter().find(|v| v.is_object()));
    }
    if let Some(obj) = sample.as_object() {
        for container_key in [
            "items", "articles", "posts", "results", "entries", "feed", "records", "stories",
            "threads", "data",
        ] {
            if let Some(child) = obj.get(container_key) {
                if let Some(arr) = child.as_array() {
                    if let Some(first) = arr.iter().find(|v| v.is_object()) {
                        return (Some(container_key.to_owned()), Some(first));
                    }
                } else if let Some(nested) = child.as_object() {
                    for nested_key in ["items", "articles", "posts", "results", "entries", "list"] {
                        if let Some(arr) = nested.get(nested_key).and_then(Value::as_array) {
                            if let Some(first) = arr.iter().find(|v| v.is_object()) {
                                return (
                                    Some(format!("{container_key}.{nested_key}")),
                                    Some(first),
                                );
                            }
                        }
                    }
                }
            }
        }
        return (None, Some(sample));
    }
    (None, None)
}

fn pick_field(obj: &serde_json::Map<String, Value>, candidates: &[&str]) -> Option<String> {
    for cand in candidates {
        if let Some(v) = obj.get(*cand) {
            if v.is_string() || v.is_number() {
                return Some((*cand).to_owned());
            }
            if let Some(sub) = v.as_object() {
                if sub.get("name").and_then(Value::as_str).is_some() {
                    return Some(format!("{cand}.name"));
                }
                if sub.get("text").and_then(Value::as_str).is_some() {
                    return Some(format!("{cand}.text"));
                }
            }
        }
    }
    None
}

fn lookup_dot_path<'a>(val: &'a Value, path: &str) -> Option<&'a Value> {
    if path.trim().is_empty() {
        return Some(val);
    }
    let mut cur = val;
    for seg in path.split('.') {
        if seg.is_empty() {
            continue;
        }
        cur = cur.get(seg)?;
    }
    Some(cur)
}

fn value_as_display_string(val: &Value) -> Option<String> {
    match val {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Extract structured items and Markdown from a JSON response using the
/// learned `ResponseFieldMapping`, returning `Err(SchemaDriftError)` if the
/// response shape no longer matches the adapter's expectations.
pub fn extract_structured_and_markdown(
    body: &Value,
    mapping: &ResponseFieldMapping,
) -> Result<AppExtractedContent, SchemaDriftError> {
    let target = if let Some(path) = mapping.items_path.as_deref() {
        match lookup_dot_path(body, path) {
            Some(v) => v,
            None => {
                let observed = body
                    .as_object()
                    .map(|m| m.keys().cloned().collect())
                    .unwrap_or_default();
                return Err(SchemaDriftError {
                    expected_keys: mapping.expected_keys.clone(),
                    observed_keys: observed,
                    detail: format!(
                        "expected items_path '{path}' not found in mobile app JSON response"
                    ),
                });
            }
        }
    } else {
        body
    };

    let raw_items: Vec<&Value> = if let Some(arr) = target.as_array() {
        arr.iter().collect()
    } else if target.is_object() {
        vec![target]
    } else {
        return Err(SchemaDriftError {
            expected_keys: mapping.expected_keys.clone(),
            observed_keys: Vec::new(),
            detail: "mobile app response payload is neither a JSON object nor an array".into(),
        });
    };

    let first_obj_keys: Vec<String> = raw_items
        .iter()
        .find_map(|v| v.as_object())
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();

    let mut matched_keys = Vec::new();
    if !mapping.expected_keys.is_empty() && !raw_items.is_empty() {
        for key in &mapping.expected_keys {
            if first_obj_keys.iter().any(|k| k == key) {
                matched_keys.push(key.clone());
            }
        }
        let mapped_fields_present = [
            mapping.title_field.as_deref(),
            mapping.body_field.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|f| {
            let root = f.split('.').next().unwrap_or(f);
            first_obj_keys.iter().any(|k| k == root)
        });
        let ratio = matched_keys.len() as f64 / mapping.expected_keys.len() as f64;
        if !mapped_fields_present && ratio < 0.5 {
            return Err(SchemaDriftError {
                expected_keys: mapping.expected_keys.clone(),
                observed_keys: first_obj_keys,
                detail: format!(
                    "mobile app JSON schema drift detected ({}/{} expected keys matched)",
                    matched_keys.len(),
                    mapping.expected_keys.len()
                ),
            });
        }
    }

    let mut structured_items = Vec::new();
    let mut md_sections = Vec::new();

    for (idx, item) in raw_items.iter().enumerate() {
        let title = mapping
            .title_field
            .as_deref()
            .and_then(|p| lookup_dot_path(item, p))
            .and_then(value_as_display_string);
        let body_text = mapping
            .body_field
            .as_deref()
            .and_then(|p| lookup_dot_path(item, p))
            .and_then(value_as_display_string);
        let url = mapping
            .url_field
            .as_deref()
            .and_then(|p| lookup_dot_path(item, p))
            .and_then(value_as_display_string);
        let author = mapping
            .author_field
            .as_deref()
            .and_then(|p| lookup_dot_path(item, p))
            .and_then(value_as_display_string);
        let published = mapping
            .published_field
            .as_deref()
            .and_then(|p| lookup_dot_path(item, p))
            .and_then(value_as_display_string);

        let mut norm = serde_json::Map::new();
        if let Some(ref t) = title {
            norm.insert("title".into(), Value::String(t.clone()));
        }
        if let Some(ref b) = body_text {
            norm.insert("body".into(), Value::String(b.clone()));
        }
        if let Some(ref u) = url {
            norm.insert("url".into(), Value::String(u.clone()));
        }
        if let Some(ref a) = author {
            norm.insert("author".into(), Value::String(a.clone()));
        }
        if let Some(ref p) = published {
            norm.insert("published_at".into(), Value::String(p.clone()));
        }
        if norm.is_empty() {
            structured_items.push((*item).clone());
        } else {
            structured_items.push(Value::Object(norm));
        }

        let heading = title.unwrap_or_else(|| format!("Item {}", idx + 1));
        let mut block = String::new();
        if raw_items.len() == 1 {
            block.push_str(&format!("# {heading}\n"));
        } else {
            block.push_str(&format!("## {heading}\n"));
        }
        let mut meta = Vec::new();
        if let Some(a) = author {
            meta.push(format!("By {a}"));
        }
        if let Some(p) = published {
            meta.push(p);
        }
        if let Some(u) = url {
            meta.push(u);
        }
        if !meta.is_empty() {
            block.push_str(&format!("_{}_\n", meta.join(" · ")));
        }
        if let Some(b) = body_text {
            block.push('\n');
            block.push_str(&b);
            block.push('\n');
        }
        md_sections.push(block);
    }

    Ok(AppExtractedContent {
        items: structured_items,
        markdown: md_sections.join("\n").trim().to_owned(),
        matched_keys,
    })
}

/// Learn an `AppClientAdapter` from a HAR 1.2 JSON string.
///
/// - Detects TLS certificate pinning errors and returns `AppCaptureError::CertPinned`.
/// - Strips all credential/signing headers and sensitive query parameters into
///   `VaultSecretRef` entries (returned in `LearnResult::extracted_secrets` for
///   optional sealing into `LocalVault`, NEVER stored in plaintext in the adapter).
pub fn learn_from_har_str(
    har_json: &str,
    opts: LearnOptions,
) -> Result<LearnResult, AppCaptureError> {
    let name = validate_adapter_name(&opts.name)
        .map_err(|reason| AppCaptureError::InvalidHar { reason })?;

    let root: Value = serde_json::from_str(har_json).map_err(|e| AppCaptureError::InvalidHar {
        reason: format!("failed to parse HAR JSON: {e}"),
    })?;

    let log = root.get("log").ok_or_else(|| AppCaptureError::InvalidHar {
        reason: "missing top-level 'log' object in HAR 1.2 file".into(),
    })?;

    let entries = log
        .get("entries")
        .and_then(Value::as_array)
        .ok_or_else(|| AppCaptureError::InvalidHar {
            reason: "missing 'log.entries' array in HAR 1.2 file".into(),
        })?;

    // Check top-level HAR log comment for pinning failure if entries are empty.
    if let Some(comment) = log.get("comment").and_then(Value::as_str) {
        if entries.is_empty() && contains_cert_pinning_indicator(comment) {
            return Err(AppCaptureError::CertPinned {
                host: "unknown".into(),
                reason: comment.trim().to_owned(),
                hint: "App traffic could not be captured because the app enforces TLS certificate pinning. Use Web/HTTP/browser tiers instead.".into(),
            });
        }
    }

    let mut pinned_failure: Option<(String, String)> = None;
    let mut best_entry: Option<(i64, &Value, Url, Value)> = None;

    for entry in entries {
        if let Some(pin) = detect_entry_cert_pinning(entry) {
            if pinned_failure.is_none() {
                pinned_failure = Some(pin);
            }
            continue;
        }

        let Some(url_str) = entry.pointer("/request/url").and_then(Value::as_str) else {
            continue;
        };
        let Ok(parsed_url) = Url::parse(url_str) else {
            continue;
        };
        if !matches!(parsed_url.scheme(), "http" | "https") || is_static_asset_url(&parsed_url) {
            continue;
        }

        let status = entry
            .pointer("/response/status")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if !(200..300).contains(&status) {
            continue;
        }

        let Some(json_body) = parse_entry_json_body(entry) else {
            continue;
        };

        let mime = entry
            .pointer("/response/content/mimeType")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let mut score: i64 = 10;
        if mime.contains("json") {
            score += 30;
        }
        let path_lower = parsed_url.path().to_ascii_lowercase();
        if path_lower.contains("/api/")
            || path_lower.contains("/v1/")
            || path_lower.contains("/v2/")
        {
            score += 20;
        }
        let text_len = entry
            .pointer("/response/content/text")
            .and_then(Value::as_str)
            .map(str::len)
            .unwrap_or(0) as i64;
        score += text_len.min(10_000) / 100;

        if best_entry
            .as_ref()
            .is_none_or(|(best_score, _, _, _)| score > *best_score)
        {
            best_entry = Some((score, entry, parsed_url, json_body));
        }
    }

    let Some((_, entry, parsed_url, json_body)) = best_entry else {
        if let Some((host, reason)) = pinned_failure {
            return Err(AppCaptureError::CertPinned {
                host,
                reason,
                hint: "App enforces TLS certificate pinning and rejected proxy capture. Fall back to Web, HTTP, or browser tiers (`rscr auto <url>`).".into(),
            });
        }
        return Err(AppCaptureError::NoApiEndpointFound {
            reason: "no 2xx JSON API response found in HAR entries".into(),
        });
    };

    let method = entry
        .pointer("/request/method")
        .and_then(Value::as_str)
        .unwrap_or("GET")
        .to_ascii_uppercase();
    let host = parsed_url
        .host_str()
        .ok_or_else(|| AppCaptureError::InvalidHar {
            reason: "selected HAR request URL has no host".into(),
        })?
        .to_ascii_lowercase();

    let raw_headers = parse_har_headers(entry.pointer("/request/headers"));
    let user_agent = raw_headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("user-agent"))
        .map(|(_, v)| v.trim().to_owned())
        .filter(|v| !v.is_empty());

    let platform = opts
        .platform_override
        .unwrap_or_else(|| infer_platform(user_agent.as_deref(), &raw_headers));
    let app_version = infer_app_version(user_agent.as_deref(), &raw_headers);
    let app_id = infer_app_id(&raw_headers, &name);

    let vault_scope = if opts.vault_profile.is_some() {
        format!("auth:{host}")
    } else {
        format!("app:{name}")
    };

    let mut clean_headers = BTreeMap::new();
    let mut vault_refs = Vec::new();
    let mut extracted_secrets = Vec::new();
    let mut stripped_secret_headers = Vec::new();

    for (h_name, h_val) in &raw_headers {
        let lower = h_name.trim().to_ascii_lowercase();
        if lower.is_empty() || SKIPPED_TRANSPORT_HEADERS.contains(&lower.as_str()) {
            continue;
        }
        if is_secret_header(h_name) {
            let key_id = opts
                .vault_profile
                .clone()
                .unwrap_or_else(|| sanitize_vault_key(h_name));
            let vref = VaultSecretRef {
                header_name: h_name.clone(),
                location: "header".to_owned(),
                vault_scope: vault_scope.clone(),
                vault_key: key_id,
                vault_profile: opts.vault_profile.clone(),
                scheme: auth_scheme_hint(h_name, h_val),
            };
            stripped_secret_headers.push(h_name.clone());
            extracted_secrets.push(ExtractedSecret {
                vault_ref: vref.clone(),
                raw_value: h_val.clone(),
            });
            vault_refs.push(vref);
        } else {
            clean_headers.insert(h_name.clone(), h_val.clone());
        }
    }

    // Strip any secret query parameters from the URL template.
    let mut clean_url = parsed_url.clone();
    let mut query_defaults = BTreeMap::new();
    let mut kept_pairs: Vec<(String, String)> = Vec::new();
    for (qk, qv) in parsed_url.query_pairs() {
        let k = qk.into_owned();
        let v = qv.into_owned();
        if is_secret_query_param(&k) {
            let key_id = opts
                .vault_profile
                .clone()
                .unwrap_or_else(|| format!("query_{}", sanitize_vault_key(&k)));
            let vref = VaultSecretRef {
                header_name: k.clone(),
                location: "query".to_owned(),
                vault_scope: vault_scope.clone(),
                vault_key: key_id,
                vault_profile: opts.vault_profile.clone(),
                scheme: None,
            };
            stripped_secret_headers.push(format!("query:{k}"));
            extracted_secrets.push(ExtractedSecret {
                vault_ref: vref.clone(),
                raw_value: v,
            });
            vault_refs.push(vref);
        } else {
            query_defaults.insert(k.clone(), v.clone());
            kept_pairs.push((k, v));
        }
    }
    clean_url.set_query(None);
    if !kept_pairs.is_empty() {
        let mut ser = clean_url.query_pairs_mut();
        for (k, v) in &kept_pairs {
            ser.append_pair(k, v);
        }
    }

    let mapping = infer_response_mapping(&json_body);
    let now = now_unix_secs();

    let adapter = AppClientAdapter {
        schema_version: APP_ADAPTER_SCHEMA_VERSION,
        name,
        identity: AppIdentity {
            app_id,
            app_version,
            platform,
            user_agent,
            headers: clean_headers,
        },
        endpoint: EndpointTemplate {
            method,
            url_template: clean_url.to_string(),
            host,
            query_defaults,
        },
        vault_refs,
        mapping,
        health: AppAdapterHealth::default(),
        fallback_url: opts.fallback_url,
        created_at: now,
        updated_at: now,
    };

    Ok(LearnResult {
        adapter,
        extracted_secrets,
        stripped_secret_headers,
    })
}

/// Build an `HttpRequest` configured with the adapter's mobile identity headers
/// and in-memory vault credentials (never logged or written to disk).
pub fn build_app_http_request(
    adapter: &AppClientAdapter,
    target_url: &str,
    vault_headers: &[(String, String)],
    vault_query_params: &[(String, String)],
) -> Result<HttpRequest, String> {
    let mut parsed =
        Url::parse(target_url).map_err(|e| format!("invalid target URL '{target_url}': {e}"))?;
    if !vault_query_params.is_empty() {
        let mut pairs = parsed.query_pairs_mut();
        for (k, v) in vault_query_params {
            pairs.append_pair(k, v);
        }
    }

    let mut req = HttpRequest::new(&adapter.endpoint.method, parsed.to_string());
    if let Some(ref ua) = adapter.identity.user_agent {
        req = req.header("User-Agent", ua.clone());
    }
    for (k, v) in &adapter.identity.headers {
        if !is_secret_header(k) {
            req = req.header(k.clone(), v.clone());
        }
    }
    for (k, v) in vault_headers {
        req = req.header(k.clone(), v.clone());
    }
    Ok(req)
}

/// Execute a live mobile-app request using `adapter`, updating `adapter.health`
/// in place and returning structured content or a fallback/pinning signal.
pub async fn execute_app_fetch(
    client: &HttpClient,
    adapter: &mut AppClientAdapter,
    override_url: Option<&str>,
    vault_headers: &[(String, String)],
    vault_query_params: &[(String, String)],
    fallback_url_override: Option<&str>,
) -> Result<AppFetchOutcome, String> {
    let target_url = override_url.unwrap_or(&adapter.endpoint.url_template);
    let effective_fallback: Option<String> = fallback_url_override
        .map(str::to_owned)
        .or_else(|| adapter.fallback_url.clone());
    let req = build_app_http_request(adapter, target_url, vault_headers, vault_query_params)?;
    let now = now_unix_secs();

    let resp = match client.request(req).await {
        Ok(r) => r,
        Err(err) => {
            let msg = err.to_string();
            if let Some(pin_err) =
                detect_cert_pinning_from_probe_error(&adapter.endpoint.host, &msg)
            {
                adapter.record_failure(now, None, pin_err.to_string(), true);
                return Ok(AppFetchOutcome::CertPinned(pin_err));
            }
            adapter.record_failure(now, None, msg.clone(), false);
            return Ok(AppFetchOutcome::FallbackRequired {
                signal: AppFallbackSignal {
                    should_fallback: true,
                    reason: AppFallbackReason::HttpError,
                    recommended_tiers: vec!["http".into(), "browser".into()],
                    status_code: None,
                    detail: format!("App API transport error: {msg}"),
                    fallback_url: effective_fallback,
                },
                body_excerpt: None,
            });
        }
    };

    if let Some(signal) = classify_http_status_fallback(resp.status, effective_fallback.as_deref())
    {
        let hard_break = matches!(
            signal.reason,
            AppFallbackReason::EndpointGone | AppFallbackReason::UpgradeRequired
        );
        adapter.record_failure(now, Some(resp.status), signal.detail.clone(), hard_break);
        let excerpt = String::from_utf8_lossy(&resp.body)
            .chars()
            .take(300)
            .collect::<String>();
        return Ok(AppFetchOutcome::FallbackRequired {
            signal,
            body_excerpt: if excerpt.is_empty() {
                None
            } else {
                Some(excerpt)
            },
        });
    }

    let raw_text = String::from_utf8_lossy(&resp.body);
    let parsed_json: Value = match serde_json::from_str(&raw_text) {
        Ok(v) => v,
        Err(e) => {
            let detail = format!("App API returned non-JSON payload: {e}");
            adapter.record_failure(now, Some(resp.status), detail.clone(), true);
            return Ok(AppFetchOutcome::FallbackRequired {
                signal: AppFallbackSignal {
                    should_fallback: true,
                    reason: AppFallbackReason::SchemaDrift,
                    recommended_tiers: vec!["web".into(), "http".into(), "browser".into()],
                    status_code: Some(resp.status),
                    detail,
                    fallback_url: effective_fallback,
                },
                body_excerpt: Some(raw_text.chars().take(300).collect()),
            });
        }
    };

    match extract_structured_and_markdown(&parsed_json, &adapter.mapping) {
        Ok(extracted) => {
            adapter.record_success(now, resp.status);
            Ok(AppFetchOutcome::Success {
                status: resp.status,
                final_url: resp.final_url,
                extracted,
                raw_json: parsed_json,
            })
        }
        Err(drift) => {
            adapter.record_failure(now, Some(resp.status), drift.detail.clone(), true);
            Ok(AppFetchOutcome::FallbackRequired {
                signal: AppFallbackSignal {
                    should_fallback: true,
                    reason: AppFallbackReason::SchemaDrift,
                    recommended_tiers: vec!["web".into(), "http".into(), "browser".into()],
                    status_code: Some(resp.status),
                    detail: drift.detail,
                    fallback_url: effective_fallback,
                },
                body_excerpt: Some(raw_text.chars().take(300).collect()),
            })
        }
    }
}

/// Directory-backed store for human-editable `AppClientAdapter` TOML/JSON files.
#[derive(Debug, Clone)]
pub struct AppAdapterStore {
    dir: PathBuf,
}

impl AppAdapterStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn default_dir() -> PathBuf {
        if let Ok(env_dir) = std::env::var(APP_STORE_DIR_ENV) {
            let trimmed = env_dir.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            let trimmed = home.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed)
                    .join(".config")
                    .join("rustscrapling")
                    .join("app_adapters");
            }
        }
        PathBuf::from(".rustscrapling").join("app_adapters")
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn adapter_path(&self, name: &str) -> Result<PathBuf, String> {
        let clean = validate_adapter_name(name)?;
        Ok(self.dir.join(format!("{clean}.toml")))
    }

    pub fn save_adapter(&self, adapter: &AppClientAdapter) -> Result<PathBuf, String> {
        let violations = adapter.audit_secret_isolation();
        if !violations.is_empty() {
            return Err(format!(
                "refusing to save adapter '{}' with plaintext secrets: {}",
                adapter.name,
                violations.join("; ")
            ));
        }
        let path = self.adapter_path(&adapter.name)?;
        let content = adapter.to_toml_string()?;
        private_file::write_atomic(&path, content.as_bytes())?;
        Ok(path)
    }

    pub fn load(&self, name: &str) -> Result<AppClientAdapter, String> {
        let clean = validate_adapter_name(name)?;
        let toml_path = self.dir.join(format!("{clean}.toml"));
        let json_path = self.dir.join(format!("{clean}.json"));
        let target = if toml_path.exists() {
            toml_path
        } else if json_path.exists() {
            json_path
        } else {
            return Err(format!(
                "app adapter '{clean}' not found in {}",
                self.dir.display()
            ));
        };
        let raw = std::fs::read_to_string(&target)
            .map_err(|e| format!("reading adapter {}: {e}", target.display()))?;
        AppClientAdapter::from_str_auto(&raw)
    }

    pub fn list(&self) -> Result<Vec<AppClientAdapter>, String> {
        if !self.dir.exists() {
            return Ok(Vec::new());
        }
        let mut adapters = Vec::new();
        let entries = std::fs::read_dir(&self.dir)
            .map_err(|e| format!("reading adapter store {}: {e}", self.dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("iterating adapter store: {e}"))?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if ext != "toml" && ext != "json" {
                continue;
            }
            let raw = std::fs::read_to_string(&path)
                .map_err(|e| format!("reading adapter {}: {e}", path.display()))?;
            let adapter = AppClientAdapter::from_str_auto(&raw)?;
            adapters.push(adapter);
        }
        adapters.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(adapters)
    }

    pub fn remove_adapter(&self, name: &str) -> Result<bool, String> {
        let clean = validate_adapter_name(name)?;
        let mut removed = false;
        for ext in ["toml", "json"] {
            let path = self.dir.join(format!("{clean}.{ext}"));
            if path.exists() {
                std::fs::remove_file(&path)
                    .map_err(|e| format!("removing adapter {}: {e}", path.display()))?;
                removed = true;
            }
        }
        Ok(removed)
    }

    /// Find an adapter whose endpoint host matches the host of `url`.
    pub fn find_by_url(&self, url: &str) -> Result<Option<AppClientAdapter>, String> {
        let parsed = Url::parse(url).map_err(|e| format!("invalid URL '{url}': {e}"))?;
        let target_host = parsed
            .host_str()
            .ok_or_else(|| format!("URL '{url}' has no host"))?
            .to_ascii_lowercase();
        let adapters = self.list()?;
        Ok(adapters
            .into_iter()
            .find(|a| a.endpoint.host.eq_ignore_ascii_case(&target_host)))
    }
}

/// Record an app-tier fetch outcome and freshness timestamp into `LearningStore`
/// under `alternate_id = "app:<adapter.name>"` so per-domain tier priority can
/// compare Web / API / App / Browser tiers.
pub fn record_app_outcome_in_learning(
    learning: &LearningStore,
    adapter: &AppClientAdapter,
    success: bool,
    elapsed_ms: u64,
) -> Result<AlternateStats, String> {
    let alternate_id = format!("app:{}", adapter.name);
    let mut stats = learning
        .load_alternates()?
        .remove(&adapter.endpoint.host)
        .and_then(|mut m| m.remove(&alternate_id))
        .unwrap_or_default();
    stats.record(success, elapsed_ms, now_unix_ms());
    learning.upsert_alternate(&adapter.endpoint.host, &alternate_id, &stats)?;
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustscrapling_http::HttpOptions;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn sample_har(url: &str) -> String {
        json!({
            "log": {
                "version": "1.2",
                "entries": [
                    {
                        "request": {
                            "method": "GET",
                            "url": format!("{url}?limit=10&api_key=SUPER_SECRET_QUERY_KEY_999"),
                            "headers": [
                                {"name": "User-Agent", "value": "NewsApp/4.2.1 (iPhone; iOS 18.1; Scale/3.00) CFNetwork/1568"},
                                {"name": "X-App-Version", "value": "4.2.1"},
                                {"name": "X-Client-Id", "value": "com.example.news.ios"},
                                {"name": "Accept-Language", "value": "ja-JP"},
                                {"name": "Authorization", "value": "Bearer SECRET_TOKEN_ABC123"},
                                {"name": "Cookie", "value": "session_id=SECRET_COOKIE_XYZ"},
                                {"name": "X-Auth-Token", "value": "SECRET_AUTH_HEADER_777"},
                                {"name": "X-Signature", "value": "HMAC_SECRET_SIG_555"}
                            ]
                        },
                        "response": {
                            "status": 200,
                            "statusText": "OK",
                            "content": {
                                "mimeType": "application/json",
                                "text": json!({
                                    "data": {
                                        "items": [
                                            {
                                                "title": "Mobile API Headline",
                                                "body": "Rich content only available via mobile API.",
                                                "author": "Editor",
                                                "published_at": "2026-12-10T09:00:00Z",
                                                "url": "https://news.example.com/articles/1"
                                            }
                                        ]
                                    }
                                }).to_string()
                            }
                        }
                    }
                ]
            }
        })
        .to_string()
    }

    #[test]
    fn learn_from_har_isolates_all_secrets_and_infers_identity_and_mapping() {
        let har = sample_har("https://api.example.com/v2/feed");
        let res = learn_from_har_str(
            &har,
            LearnOptions {
                name: "news_ios".into(),
                platform_override: None,
                vault_profile: Some("news_prod".into()),
                fallback_url: Some("https://news.example.com/".into()),
            },
        )
        .expect("learn from valid HAR");

        assert_eq!(res.adapter.name, "news_ios");
        assert_eq!(res.adapter.identity.platform, AppPlatform::Ios);
        assert_eq!(res.adapter.identity.app_version.as_deref(), Some("4.2.1"));
        assert_eq!(res.adapter.identity.app_id, "com.example.news.ios");
        assert_eq!(
            res.adapter
                .identity
                .headers
                .get("Accept-Language")
                .map(String::as_str),
            Some("ja-JP")
        );
        assert_eq!(
            res.adapter.mapping.items_path.as_deref(),
            Some("data.items")
        );
        assert_eq!(res.adapter.mapping.title_field.as_deref(), Some("title"));
        assert_eq!(res.adapter.mapping.body_field.as_deref(), Some("body"));

        // Verify zero plaintext secrets in serialized TOML or JSON.
        let toml_text = res.adapter.to_toml_string().expect("serialize TOML");
        for leaked in [
            "SECRET_TOKEN_ABC123",
            "SECRET_COOKIE_XYZ",
            "SECRET_AUTH_HEADER_777",
            "HMAC_SECRET_SIG_555",
            "SUPER_SECRET_QUERY_KEY_999",
        ] {
            assert!(
                !toml_text.contains(leaked),
                "plaintext secret '{leaked}' leaked into adapter TOML:\n{toml_text}"
            );
        }
        assert!(res.adapter.audit_secret_isolation().is_empty());
        assert_eq!(res.adapter.vault_refs.len(), 5);
        assert_eq!(res.extracted_secrets.len(), 5);
        assert!(res.adapter.endpoint.url_template.contains("limit=10"));
        assert!(!res.adapter.endpoint.url_template.contains("api_key"));
    }

    #[test]
    fn cert_pinning_har_returns_structured_cert_pinned_error() {
        let pinned_har = json!({
            "log": {
                "version": "1.2",
                "entries": [
                    {
                        "_error": "ERR_SSL_PINNED_KEY_NOT_IN_CERT_CHAIN: TLS certificate pinning rejected proxy CA",
                        "request": {
                            "method": "GET",
                            "url": "https://pinned.example.com/v1/timeline",
                            "headers": []
                        },
                        "response": {
                            "status": 0,
                            "statusText": "TLS handshake failed",
                            "content": { "size": 0, "mimeType": "" }
                        }
                    }
                ]
            }
        })
        .to_string();

        let err = learn_from_har_str(
            &pinned_har,
            LearnOptions {
                name: "pinned_app".into(),
                platform_override: None,
                vault_profile: None,
                fallback_url: None,
            },
        )
        .expect_err("pinned HAR must return CertPinned error");

        match err {
            AppCaptureError::CertPinned { host, reason, hint } => {
                assert_eq!(host, "pinned.example.com");
                assert!(reason.contains("PINNED_KEY"));
                assert!(!hint.is_empty());
            }
            other => panic!("expected AppCaptureError::CertPinned, got {other:?}"),
        }
    }

    #[test]
    fn schema_drift_detection_and_health_transitions_work() {
        let har = sample_har("https://api.example.com/v2/feed");
        let mut adapter = learn_from_har_str(
            &har,
            LearnOptions {
                name: "drift_test".into(),
                platform_override: Some(AppPlatform::Android),
                vault_profile: None,
                fallback_url: Some("https://example.com/web".into()),
            },
        )
        .unwrap()
        .adapter;

        assert_eq!(adapter.identity.platform, AppPlatform::Android);

        // Drifted payload missing `data.items`
        let drifted = json!({"v3_records": [{"unexpected": 1}]});
        let drift_err = extract_structured_and_markdown(&drifted, &adapter.mapping)
            .expect_err("missing items_path should trigger schema drift");
        assert!(drift_err.detail.contains("data.items"));

        // Soft failure -> degraded; 3rd failure -> broken; success -> healthy
        adapter.record_failure(1000, Some(503), "upstream 503", false);
        assert_eq!(adapter.health.status, AppHealthStatus::Degraded);
        assert_eq!(adapter.health.consecutive_failures, 1);

        adapter.record_failure(1010, Some(426), "upgrade required", true);
        assert_eq!(adapter.health.status, AppHealthStatus::Broken);
        assert_eq!(adapter.health.consecutive_failures, 2);

        adapter.record_success(1020, 200);
        assert_eq!(adapter.health.status, AppHealthStatus::Healthy);
        assert_eq!(adapter.health.consecutive_failures, 0);
        assert_eq!(adapter.health.last_success_at, Some(1020));
    }

    #[tokio::test]
    async fn live_execute_app_fetch_tracks_last_success_and_426_fallback() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            // 1st request: 200 OK with expected JSON
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req_str = String::from_utf8_lossy(&buf[..n]);
                let req_lower = req_str.to_ascii_lowercase();
                assert!(req_lower.contains("x-app-version: 4.2.1"), "req={req_str}");
                assert!(
                    req_str.contains("Bearer LIVE_VAULT_SECRET"),
                    "req={req_str}"
                );
                let body = json!({
                    "data": {
                        "items": [{
                            "title": "Live Mobile Story",
                            "body": "Delivered over app client layer."
                        }]
                    }
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
            // 2nd request: 426 Upgrade Required
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"error":"please update your mobile app"}"#;
                let resp = format!(
                    "HTTP/1.1 426 Upgrade Required\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let endpoint_url = format!("http://{addr}/v2/feed");
        let har = sample_har(&endpoint_url);
        let mut adapter = learn_from_har_str(
            &har,
            LearnOptions {
                name: "live_mock".into(),
                platform_override: None,
                vault_profile: None,
                fallback_url: Some(format!("http://{addr}/web")),
            },
        )
        .unwrap()
        .adapter;

        let client = HttpClient::new(HttpOptions {
            direct: true,
            ..HttpOptions::default()
        })
        .unwrap();

        let vault_headers = vec![(
            "Authorization".to_owned(),
            "Bearer LIVE_VAULT_SECRET".to_owned(),
        )];
        let ok = execute_app_fetch(&client, &mut adapter, None, &vault_headers, &[], None)
            .await
            .unwrap();
        match ok {
            AppFetchOutcome::Success { extracted, .. } => {
                assert!(extracted.markdown.contains("Live Mobile Story"));
                assert!(adapter.health.last_success_at.is_some());
                assert_eq!(adapter.health.status, AppHealthStatus::Healthy);
            }
            other => panic!("expected Success, got {other:?}"),
        }

        let fb = execute_app_fetch(&client, &mut adapter, None, &vault_headers, &[], None)
            .await
            .unwrap();
        match fb {
            AppFetchOutcome::FallbackRequired { signal, .. } => {
                assert!(signal.should_fallback);
                assert_eq!(signal.reason, AppFallbackReason::UpgradeRequired);
                assert_eq!(signal.status_code, Some(426));
                assert_eq!(adapter.health.status, AppHealthStatus::Broken);
            }
            other => panic!("expected FallbackRequired, got {other:?}"),
        }

        let _ = server.await;
    }

    #[test]
    fn adapter_store_roundtrip_and_secret_guard() {
        let dir = std::env::temp_dir().join(format!(
            "rscr-app-store-test-{}-{}",
            std::process::id(),
            now_unix_secs()
        ));
        let store = AppAdapterStore::new(&dir);
        let har = sample_har("https://api.example.com/v2/feed");
        let adapter = learn_from_har_str(
            &har,
            LearnOptions {
                name: "store_demo".into(),
                platform_override: None,
                vault_profile: None,
                fallback_url: None,
            },
        )
        .unwrap()
        .adapter;

        let saved_path = store.save_adapter(&adapter).expect("save adapter");
        assert!(saved_path.exists());

        let loaded = store.load("store_demo").expect("load adapter");
        assert_eq!(loaded.name, "store_demo");
        assert_eq!(store.list().unwrap().len(), 1);
        assert!(store.remove_adapter("store_demo").unwrap());
        assert!(store.list().unwrap().is_empty());

        // Attempting to save an adapter with a plaintext secret header must fail.
        let mut tainted = adapter;
        tainted
            .identity
            .headers
            .insert("Authorization".into(), "Bearer LEAKED".into());
        assert!(store.save_adapter(&tainted).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn record_app_outcome_persists_freshness_in_learning_store() {
        let db_path = std::env::temp_dir().join(format!(
            "rscr-app-learning-{}-{}.sqlite",
            std::process::id(),
            now_unix_secs()
        ));
        let learning = LearningStore::open(&db_path).expect("open learning store");
        let har = sample_har("https://api.example.com/v2/feed");
        let adapter = learn_from_har_str(
            &har,
            LearnOptions {
                name: "news_ios".into(),
                platform_override: None,
                vault_profile: None,
                fallback_url: None,
            },
        )
        .unwrap()
        .adapter;

        let stats = record_app_outcome_in_learning(&learning, &adapter, true, 42)
            .expect("record app success");
        assert_eq!(stats.attempts, 1);
        assert_eq!(stats.successes, 1);
        assert_eq!(stats.failures, 0);
        assert!(stats.updated_at_unix_ms > 0);
        assert_eq!(
            learning
                .best_alternate_for_domain("api.example.com")
                .unwrap()
                .as_deref(),
            Some("app:news_ios")
        );

        let stats2 = record_app_outcome_in_learning(&learning, &adapter, false, 100)
            .expect("record app failure");
        assert_eq!(stats2.attempts, 2);
        assert_eq!(stats2.successes, 1);
        assert_eq!(stats2.failures, 1);

        let _ = std::fs::remove_file(&db_path);
    }

    #[test]
    fn redaction_strips_secrets_from_text_and_nested_json() {
        let secrets = vec!["SUPER_SECRET_TOKEN_999".to_owned()];
        let cleaned = redact_secrets_from_str("auth=SUPER_SECRET_TOKEN_999 ok", &secrets);
        assert!(!cleaned.contains("SUPER_SECRET_TOKEN_999"));
        assert!(cleaned.contains(REDACTED_MARKER));

        let mut payload = json!({
            "nested": {
                "note": "leaked SUPER_SECRET_TOKEN_999 here",
                "Authorization": "Bearer OTHER_SECRET"
            }
        });
        redact_secrets_from_json(&mut payload, &secrets);
        let serialized = payload.to_string();
        assert!(!serialized.contains("SUPER_SECRET_TOKEN_999"));
        assert!(!serialized.contains("OTHER_SECRET"));
        assert_eq!(payload["nested"]["Authorization"], REDACTED_MARKER);
    }
}
