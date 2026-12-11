//! HAR-to-API compiler, declarative `SiteAdapter` format, secret isolation,
//! paginated execution, and schema-drift detection (#309).
//!
//! Compiles standard HAR 1.2 browser recordings (`log.entries[]`) into
//! human-editable TOML/JSON `SiteAdapter` definitions while isolating all
//! credentials (`Cookie`, `Authorization`, `X-Api-Key`, CSRF/session tokens,
//! and sensitive query parameters) into symbolic vault references so plaintext
//! secrets never appear in adapter files, logs, or structured output.

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use rustscrapling_http::{HttpClient, HttpRequest};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use url::Url;
use zeroize::Zeroizing;

pub const ADAPTER_SCHEMA_VERSION: u32 = 1;
pub const ADAPTER_DIR_ENV: &str = "RUSTSCRAPLING_ADAPTER_DIR";

const STATIC_EXTENSIONS: &[&str] = &[
    ".js", ".mjs", ".cjs", ".css", ".png", ".jpg", ".jpeg", ".gif", ".webp", ".svg", ".ico",
    ".woff", ".woff2", ".ttf", ".eot", ".otf", ".map", ".mp4", ".webm", ".mp3", ".wav", ".ogg",
    ".avif", ".bmp", ".tiff", ".wasm", ".pdf",
];

const ANALYTICS_HOST_PATTERNS: &[&str] = &[
    "google-analytics.com",
    "googletagmanager.com",
    "doubleclick.net",
    "googlesyndication.com",
    "googleadservices.com",
    "sentry.io",
    "datadoghq.com",
    "segment.io",
    "segment.com",
    "mixpanel.com",
    "amplitude.com",
    "hotjar.com",
    "clarity.ms",
    "connect.facebook.net",
    "facebook.net",
    "newrelic.com",
    "nr-data.net",
    "intercom.io",
    "fullstory.com",
    "bugsnag.com",
    "plausible.io",
    "posthog.com",
    "branch.io",
    "appsflyer.com",
    "optimizely.com",
    "adservice.google.com",
    "pagead2.googlesyndication.com",
];

const ANALYTICS_HOST_PREFIXES: &[&str] = &[
    "analytics.",
    "telemetry.",
    "metrics.",
    "ads.",
    "ad.",
    "pixel.",
    "beacon.",
    "tracking.",
    "matomo.",
];

const ANALYTICS_PATH_PATTERNS: &[&str] = &[
    "/analytics",
    "/telemetry",
    "/metrics",
    "/beacon",
    "/collect",
    "/pixel",
    "/track",
    "/tracking",
    "/events/log",
    "/log_event",
    "/ads/",
    "/ad/impression",
    "/csp-report",
    "/ping",
    "/health",
    "/favicon.ico",
    "/robots.txt",
    "/manifest.json",
    "/sw.js",
    "/service-worker.js",
];

const SENSITIVE_HEADER_NAMES: &[&str] = &[
    "cookie",
    "authorization",
    "proxy-authorization",
    "x-api-key",
    "api-key",
    "x-auth-token",
    "x-access-token",
    "x-session-token",
    "x-csrf-token",
    "x-xsrf-token",
    "csrf-token",
    "xsrf-token",
    "x-token",
    "x-secret",
    "x-amz-security-token",
    "x-goog-api-key",
    "ocp-apim-subscription-key",
];

const SENSITIVE_QUERY_PARAMS: &[&str] = &[
    "api_key",
    "apikey",
    "token",
    "access_token",
    "auth",
    "authorization",
    "secret",
    "key",
    "session",
    "session_id",
    "sid",
    "sig",
    "signature",
    "password",
    "passwd",
    "jwt",
    "bearer",
    "csrf",
    "xsrf",
];

const IGNORED_TRANSPORT_HEADERS: &[&str] = &[
    "host",
    "content-length",
    "connection",
    "keep-alive",
    "transfer-encoding",
    "accept-encoding",
    "upgrade-insecure-requests",
    "priority",
    "te",
    "pragma",
    "cache-control",
    "dnt",
    "sec-fetch-dest",
    "sec-fetch-mode",
    "sec-fetch-site",
    "sec-fetch-user",
    "sec-ch-ua",
    "sec-ch-ua-mobile",
    "sec-ch-ua-platform",
];

const CURSOR_QUERY_PARAMS: &[&str] = &[
    "cursor",
    "after",
    "next_cursor",
    "page_token",
    "pagetoken",
    "next_token",
    "continuation",
    "max_id",
    "since_id",
];

const PAGE_QUERY_PARAMS: &[&str] = &["page", "p", "page_num", "pagenumber", "page_number"];
const OFFSET_QUERY_PARAMS: &[&str] = &["offset", "start", "skip"];
const LIMIT_QUERY_PARAMS: &[&str] = &["limit", "per_page", "page_size", "pagesize", "count"];

const CURSOR_RESPONSE_PATHS: &[&str] = &[
    "next_cursor",
    "nextCursor",
    "next_page_token",
    "nextPageToken",
    "end_cursor",
    "endCursor",
    "cursor",
    "after",
    "continuation",
    "pagination.next_cursor",
    "pagination.nextCursor",
    "pagination.cursor",
    "meta.next_cursor",
    "meta.next_token",
    "pageInfo.endCursor",
    "paging.cursors.after",
    "data.after",
    "data.next_cursor",
];

// ---------------------------------------------------------------------------
// HAR 1.2 wire types
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct HarArchive {
    log: HarLog,
}

#[derive(Debug, Deserialize)]
struct HarLog {
    #[serde(default)]
    entries: Vec<HarEntry>,
}

#[derive(Debug, Deserialize)]
struct HarEntry {
    request: HarRequest,
    response: HarResponse,
}

#[derive(Debug, Deserialize)]
struct HarRequest {
    method: String,
    url: String,
    #[serde(default)]
    headers: Vec<HarNameValue>,
    #[serde(default, rename = "queryString")]
    query_string: Vec<HarNameValue>,
    #[serde(default)]
    cookies: Vec<HarNameValue>,
}

#[derive(Debug, Deserialize)]
struct HarResponse {
    status: u16,
    #[serde(default)]
    headers: Vec<HarNameValue>,
    #[serde(default)]
    content: HarContent,
}

#[derive(Debug, Default, Deserialize)]
struct HarContent {
    #[serde(default, rename = "mimeType")]
    mime_type: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    encoding: Option<String>,
}

#[derive(Debug, Deserialize)]
struct HarNameValue {
    name: String,
    value: String,
}

// ---------------------------------------------------------------------------
// Declarative SiteAdapter schema
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SecretSlotKind {
    Cookie,
    Bearer,
    Header,
    QueryParam,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SecretSlot {
    pub kind: SecretSlotKind,
    pub name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AdapterAuthRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secret_slots: Vec<SecretSlot>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PaginationStrategy {
    None,
    Cursor {
        param: String,
        response_path: String,
    },
    Offset {
        param: String,
        step: usize,
        start: usize,
        is_page_number: bool,
    },
    LinkHeader {
        rel: String,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct FieldMapping {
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
    pub date_field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id_field: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_fields: Vec<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JsonValueType {
    Null,
    Bool,
    Number,
    String,
    Array,
    Object,
}

impl JsonValueType {
    pub fn of(val: &Value) -> Self {
        match val {
            Value::Null => Self::Null,
            Value::Bool(_) => Self::Bool,
            Value::Number(_) => Self::Number,
            Value::String(_) => Self::String,
            Value::Array(_) => Self::Array,
            Value::Object(_) => Self::Object,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Bool => "bool",
            Self::Number => "number",
            Self::String => "string",
            Self::Array => "array",
            Self::Object => "object",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SchemaFingerprint {
    pub root_type: JsonValueType,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_top_keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items_path: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub expected_item_keys: BTreeMap<String, JsonValueType>,
    #[serde(default)]
    pub min_items: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SiteAdapter {
    pub schema_version: u32,
    pub id: String,
    pub domain: String,
    #[serde(default)]
    pub url_patterns: Vec<String>,
    pub method: String,
    pub endpoint_template: String,
    #[serde(default)]
    pub required_headers: BTreeMap<String, String>,
    #[serde(default)]
    pub auth: AdapterAuthRef,
    pub pagination: PaginationStrategy,
    pub mapping: FieldMapping,
    pub schema_fingerprint: SchemaFingerprint,
}

impl SiteAdapter {
    pub fn to_toml_string(&self) -> Result<String, String> {
        toml::to_string_pretty(self).map_err(|e| format!("serializing adapter TOML: {e}"))
    }

    pub fn from_toml_str(raw: &str) -> Result<Self, String> {
        toml::from_str(raw).map_err(|e| format!("parsing adapter TOML: {e}"))
    }

    pub fn to_json_string(&self) -> Result<String, String> {
        serde_json::to_string_pretty(self).map_err(|e| format!("serializing adapter JSON: {e}"))
    }

    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        serde_json::from_str(raw).map_err(|e| format!("parsing adapter JSON: {e}"))
    }

    /// Parse either TOML or JSON automatically.
    pub fn from_str_auto(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim_start();
        if trimmed.starts_with('{') {
            Self::from_json_str(raw)
        } else {
            Self::from_toml_str(raw)
        }
    }

    /// Returns true if `url` matches this adapter's domain or URL patterns.
    pub fn matches_url(&self, target_url: &str) -> bool {
        let Ok(parsed) = Url::parse(target_url) else {
            return false;
        };
        let Some(host) = parsed.host_str() else {
            return false;
        };
        let host_lower = host.to_ascii_lowercase();
        let domain_lower = self.domain.to_ascii_lowercase();
        let host_matches =
            host_lower == domain_lower || host_lower.ends_with(&format!(".{domain_lower}"));
        if !host_matches {
            return false;
        }
        if self.url_patterns.is_empty() {
            return true;
        }
        for pat in &self.url_patterns {
            if glob_match(pat, target_url) {
                return true;
            }
        }
        // Fallback: domain match is still valid if target is a page URL on the same site.
        true
    }

    /// Verify that none of the provided plaintext secret values appear anywhere
    /// in the serialized adapter definition.
    pub fn contains_any_secret(&self, secrets: &[&str]) -> bool {
        let toml_text = self.to_toml_string().unwrap_or_default();
        let json_text = self.to_json_string().unwrap_or_default();
        secrets
            .iter()
            .filter(|s| !s.is_empty())
            .any(|s| toml_text.contains(s) || json_text.contains(s))
    }
}

/// Extracted secret material from HAR entries. Held in memory with `Zeroizing`
/// wrappers and redacted `Debug` output so plaintext values never leak to logs.
#[derive(Clone, Default)]
pub struct ExtractedSecrets {
    pub cookie: Option<Zeroizing<String>>,
    pub bearer: Option<Zeroizing<String>>,
    pub headers: Vec<(String, Zeroizing<String>)>,
    pub query_params: Vec<(String, Zeroizing<String>)>,
    pub slots: Vec<SecretSlot>,
}

impl fmt::Debug for ExtractedSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExtractedSecrets")
            .field("has_cookie", &self.cookie.is_some())
            .field("has_bearer", &self.bearer.is_some())
            .field("header_count", &self.headers.len())
            .field("query_param_count", &self.query_params.len())
            .field("slots", &self.slots)
            .finish()
    }
}

impl ExtractedSecrets {
    pub fn has_secrets(&self) -> bool {
        self.cookie.is_some()
            || self.bearer.is_some()
            || !self.headers.is_empty()
            || !self.query_params.is_empty()
    }

    pub fn plaintext_values(&self) -> Vec<&str> {
        let mut out = Vec::new();
        if let Some(ref c) = self.cookie {
            if !c.is_empty() {
                out.push(c.as_str());
            }
        }
        if let Some(ref b) = self.bearer {
            if !b.is_empty() {
                out.push(b.as_str());
            }
        }
        for (_, v) in &self.headers {
            if !v.is_empty() {
                out.push(v.as_str());
            }
        }
        for (_, v) in &self.query_params {
            if !v.is_empty() {
                out.push(v.as_str());
            }
        }
        out
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HarCompileStats {
    pub entries_total: usize,
    pub entries_filtered_noise: usize,
    pub entries_json_candidates: usize,
    pub selected_group_entries: usize,
    pub secret_slots_extracted: usize,
}

#[derive(Debug, Clone, Default)]
pub struct HarCompileOptions {
    pub name: Option<String>,
    pub vault_profile: Option<String>,
}

#[derive(Debug)]
pub struct CompiledHarAdapter {
    pub adapter: SiteAdapter,
    pub extracted_secrets: ExtractedSecrets,
    pub stats: HarCompileStats,
}

// ---------------------------------------------------------------------------
// Schema-drift & execution types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DriftKind {
    HttpAuthError,
    HttpServerError,
    HttpClientError,
    InvalidJson,
    RootTypeMismatch,
    MissingTopKey,
    ItemsPathMissing,
    EmptyPayload,
    MissingItemKey,
    ItemFieldTypeMismatch,
    TransportError,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DriftDetail {
    pub kind: DriftKind,
    pub path: String,
    pub expected: String,
    pub observed: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AdapterBroken {
    pub adapter_id: String,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    pub reason: String,
    pub drifts: Vec<DriftDetail>,
    pub fallback_recommended: bool,
}

impl fmt::Display for AdapterBroken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "adapter '{}' broken at {}: {} ({} drift detail(s))",
            self.adapter_id,
            self.url,
            self.reason,
            self.drifts.len()
        )
    }
}

impl std::error::Error for AdapterBroken {}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AdapterItem {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default)]
pub struct AdapterRunOptions {
    pub target_url: Option<String>,
    pub max_pages: usize,
    pub extra_headers: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdapterRunResult {
    pub adapter_id: String,
    pub final_url: String,
    pub pages_fetched: usize,
    pub items: Vec<AdapterItem>,
    pub markdown: String,
}

// ---------------------------------------------------------------------------
// HAR compilation logic
// ---------------------------------------------------------------------------

pub fn is_sensitive_header_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    SENSITIVE_HEADER_NAMES.contains(&lower.as_str())
        || lower.contains("token")
        || lower.contains("secret")
        || lower.contains("api-key")
        || lower.contains("apikey")
        || lower.contains("auth")
}

pub fn is_sensitive_query_param(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    SENSITIVE_QUERY_PARAMS.contains(&lower.as_str())
        || lower.contains("token")
        || lower.contains("secret")
        || lower.contains("apikey")
        || lower.contains("api_key")
        || lower.contains("password")
}

fn is_ignored_transport_header(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower.starts_with(':') || IGNORED_TRANSPORT_HEADERS.contains(&lower.as_str())
}

pub fn is_noise_url(url: &Url) -> bool {
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    if ANALYTICS_HOST_PATTERNS
        .iter()
        .any(|p| host == *p || host.ends_with(&format!(".{p}")))
    {
        return true;
    }
    if ANALYTICS_HOST_PREFIXES.iter().any(|p| host.starts_with(p)) {
        return true;
    }
    let path_lower = url.path().to_ascii_lowercase();
    if STATIC_EXTENSIONS
        .iter()
        .any(|ext| path_lower.ends_with(ext))
    {
        return true;
    }
    if ANALYTICS_PATH_PATTERNS
        .iter()
        .any(|p| path_lower.contains(p))
    {
        return true;
    }
    false
}

fn is_static_mime(mime: &str) -> bool {
    let lower = mime.to_ascii_lowercase();
    lower.starts_with("image/")
        || lower.starts_with("font/")
        || lower.starts_with("audio/")
        || lower.starts_with("video/")
        || lower.starts_with("text/css")
        || lower.starts_with("text/javascript")
        || lower.starts_with("application/javascript")
        || lower.starts_with("application/x-javascript")
        || lower.starts_with("application/font")
        || lower.starts_with("application/octet-stream")
}

fn decode_har_content_text(content: &HarContent) -> Option<String> {
    let raw = content.text.as_deref()?;
    if raw.trim().is_empty() {
        return None;
    }
    if content
        .encoding
        .as_deref()
        .is_some_and(|e| e.eq_ignore_ascii_case("base64"))
    {
        let bytes = B64.decode(raw.trim()).ok()?;
        String::from_utf8(bytes).ok()
    } else {
        Some(raw.to_owned())
    }
}

fn parse_json_response(response: &HarResponse) -> Option<Value> {
    let mime = response
        .content
        .mime_type
        .as_deref()
        .or_else(|| find_header_ci(&response.headers, "content-type"))
        .unwrap_or("");
    if !mime.is_empty() && is_static_mime(mime) {
        return None;
    }
    let text = decode_har_content_text(&response.content)?;
    let trimmed = text.trim();
    let looks_json_mime = mime.to_ascii_lowercase().contains("json");
    let looks_json_body = trimmed.starts_with('{') || trimmed.starts_with('[');
    if !looks_json_mime && !looks_json_body {
        return None;
    }
    let val: Value = serde_json::from_str(trimmed).ok()?;
    match &val {
        Value::Object(map) if map.is_empty() => None,
        Value::Array(arr) if arr.is_empty() => None,
        Value::Object(_) | Value::Array(_) => Some(val),
        _ => None,
    }
}

fn find_header_ci<'a>(headers: &'a [HarNameValue], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str())
}

struct ParsedCandidate<'a> {
    entry: &'a HarEntry,
    url: Url,
    json: Value,
    items_path: Option<String>,
    items_count: usize,
    score: usize,
}

fn endpoint_group_key(method: &str, url: &Url) -> String {
    let host = url.host_str().unwrap_or("");
    let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
    format!(
        "{}://{}{}{}",
        method.to_ascii_uppercase(),
        host,
        port,
        url.path()
    )
}

/// Compile a HAR 1.2 JSON string into a declarative `SiteAdapter` plus isolated
/// `ExtractedSecrets` (which are never written into the `SiteAdapter`).
pub fn compile_har(
    har_json: &str,
    options: &HarCompileOptions,
) -> Result<CompiledHarAdapter, String> {
    let archive: HarArchive =
        serde_json::from_str(har_json).map_err(|e| format!("parsing HAR 1.2 JSON: {e}"))?;
    let entries_total = archive.log.entries.len();
    if entries_total == 0 {
        return Err("HAR file contains no entries in log.entries".into());
    }

    let mut entries_filtered_noise = 0usize;
    let mut candidates: Vec<ParsedCandidate<'_>> = Vec::new();

    for entry in &archive.log.entries {
        let method = entry.request.method.to_ascii_uppercase();
        if method != "GET" && method != "POST" {
            entries_filtered_noise += 1;
            continue;
        }
        if !(200..300).contains(&entry.response.status) {
            entries_filtered_noise += 1;
            continue;
        }
        let Ok(parsed_url) = Url::parse(&entry.request.url) else {
            entries_filtered_noise += 1;
            continue;
        };
        if !matches!(parsed_url.scheme(), "http" | "https") || is_noise_url(&parsed_url) {
            entries_filtered_noise += 1;
            continue;
        }
        let Some(json) = parse_json_response(&entry.response) else {
            entries_filtered_noise += 1;
            continue;
        };

        let (items_path, items_count) = detect_items_array(&json);
        let score = score_candidate(&method, &parsed_url, &json, items_count);
        candidates.push(ParsedCandidate {
            entry,
            url: parsed_url,
            json,
            items_path,
            items_count,
            score,
        });
    }

    let entries_json_candidates = candidates.len();
    if candidates.is_empty() {
        return Err(
            "no content-bearing JSON API requests found in HAR (all entries were static assets, analytics, or non-JSON)"
                .into(),
        );
    }

    // Group candidates by endpoint key and pick the highest-scoring group.
    let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (idx, c) in candidates.iter().enumerate() {
        let key = endpoint_group_key(&c.entry.request.method, &c.url);
        groups.entry(key).or_default().push(idx);
    }

    let best_group_indices = groups
        .into_values()
        .max_by_key(|indices| {
            let max_score = indices
                .iter()
                .map(|&i| candidates[i].score)
                .max()
                .unwrap_or(0);
            let multi_bonus = indices.len().saturating_sub(1) * 40;
            max_score + multi_bonus
        })
        .ok_or_else(|| "failed to select candidate API endpoint group".to_string())?;

    let group: Vec<&ParsedCandidate<'_>> =
        best_group_indices.iter().map(|&i| &candidates[i]).collect();
    let primary = group[0];

    let host = primary
        .url
        .host_str()
        .ok_or_else(|| "selected HAR request URL has no host".to_string())?
        .to_ascii_lowercase();

    let adapter_id = match &options.name {
        Some(n) if !n.trim().is_empty() => sanitize_adapter_id(n),
        _ => sanitize_adapter_id(&host),
    };

    // Extract secrets & non-secret headers from the primary entry.
    let (required_headers, extracted_secrets, sanitized_endpoint) =
        extract_headers_and_secrets(primary.entry, &primary.url);

    // Detect pagination across the group.
    let pagination = detect_pagination(&group);

    // Build clean endpoint template (stripping dynamic cursor/page/offset params if cursor pagination).
    let endpoint_template = build_endpoint_template(&sanitized_endpoint, &pagination);

    // Build URL match pattern (scheme://host[:port]/path*).
    let port_suffix = primary
        .url
        .port()
        .map(|p| format!(":{p}"))
        .unwrap_or_default();
    let url_patterns = vec![format!(
        "{}://{}{}{}*",
        primary.url.scheme(),
        host,
        port_suffix,
        primary.url.path()
    )];

    // Infer field mapping and schema fingerprint.
    let items_slice = extract_items_from_json(&primary.json, primary.items_path.as_deref());
    let mapping = infer_field_mapping(primary.items_path.clone(), &items_slice);
    let schema_fingerprint = build_schema_fingerprint(
        &primary.json,
        primary.items_path.clone(),
        &items_slice,
        &mapping,
    );

    let auth = AdapterAuthRef {
        vault_profile: options.vault_profile.clone(),
        secret_slots: extracted_secrets.slots.clone(),
    };

    let adapter = SiteAdapter {
        schema_version: ADAPTER_SCHEMA_VERSION,
        id: adapter_id,
        domain: host,
        url_patterns,
        method: primary.entry.request.method.to_ascii_uppercase(),
        endpoint_template,
        required_headers,
        auth,
        pagination,
        mapping,
        schema_fingerprint,
    };

    // Hard safety invariant: plaintext secrets MUST NEVER appear in the compiled adapter.
    let secret_vals = extracted_secrets.plaintext_values();
    if adapter.contains_any_secret(&secret_vals) {
        return Err(
            "internal safety check failed: plaintext secret detected in compiled SiteAdapter"
                .into(),
        );
    }

    let stats = HarCompileStats {
        entries_total,
        entries_filtered_noise,
        entries_json_candidates,
        selected_group_entries: group.len(),
        secret_slots_extracted: extracted_secrets.slots.len(),
    };

    Ok(CompiledHarAdapter {
        adapter,
        extracted_secrets,
        stats,
    })
}

fn sanitize_adapter_id(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-').to_owned();
    if trimmed.is_empty() {
        "site-adapter".to_owned()
    } else {
        trimmed
    }
}

fn score_candidate(method: &str, url: &Url, json: &Value, items_count: usize) -> usize {
    let mut score = 0usize;
    if method == "GET" {
        score += 50;
    }
    if items_count > 0 {
        score += 100 + items_count.min(50) * 4;
    }
    let path_lower = url.path().to_ascii_lowercase();
    if path_lower.contains("/api/")
        || path_lower.contains("/v1/")
        || path_lower.contains("/v2/")
        || path_lower.contains("graphql")
        || path_lower.ends_with(".json")
    {
        score += 30;
    }
    // Bonus for rich text content in JSON.
    let serialized_len = json.to_string().len();
    score += (serialized_len / 200).min(80);
    score
}

fn extract_headers_and_secrets(
    entry: &HarEntry,
    url: &Url,
) -> (BTreeMap<String, String>, ExtractedSecrets, Url) {
    let mut required_headers = BTreeMap::new();
    let mut secrets = ExtractedSecrets::default();
    let mut seen_slots: HashSet<(String, String)> = HashSet::new();

    for h in &entry.request.headers {
        let name = h.name.trim();
        let value = h.value.trim();
        if name.is_empty() || value.is_empty() {
            continue;
        }
        let lower = name.to_ascii_lowercase();
        if is_ignored_transport_header(&lower) {
            continue;
        }
        if is_sensitive_header_name(&lower) {
            if lower == "cookie" {
                secrets.cookie = Some(Zeroizing::new(value.to_owned()));
                if seen_slots.insert(("cookie".into(), "cookie".into())) {
                    secrets.slots.push(SecretSlot {
                        kind: SecretSlotKind::Cookie,
                        name: "Cookie".into(),
                    });
                }
            } else if lower == "authorization" {
                if let Some(token) = value
                    .strip_prefix("Bearer ")
                    .or_else(|| value.strip_prefix("bearer "))
                {
                    secrets.bearer = Some(Zeroizing::new(token.trim().to_owned()));
                    if seen_slots.insert(("bearer".into(), "authorization".into())) {
                        secrets.slots.push(SecretSlot {
                            kind: SecretSlotKind::Bearer,
                            name: "Authorization".into(),
                        });
                    }
                } else {
                    secrets
                        .headers
                        .push((name.to_owned(), Zeroizing::new(value.to_owned())));
                    if seen_slots.insert(("header".into(), lower.clone())) {
                        secrets.slots.push(SecretSlot {
                            kind: SecretSlotKind::Header,
                            name: name.to_owned(),
                        });
                    }
                }
            } else {
                secrets
                    .headers
                    .push((name.to_owned(), Zeroizing::new(value.to_owned())));
                if seen_slots.insert(("header".into(), lower.clone())) {
                    secrets.slots.push(SecretSlot {
                        kind: SecretSlotKind::Header,
                        name: name.to_owned(),
                    });
                }
            }
            continue;
        }
        // Scrub sensitive query params from Referer if present.
        let clean_val = if lower == "referer" {
            scrub_url_query_secrets(value)
        } else {
            value.to_owned()
        };
        required_headers.insert(name.to_owned(), clean_val);
    }

    // Also inspect HAR request.cookies if no Cookie header was captured.
    if secrets.cookie.is_none() && !entry.request.cookies.is_empty() {
        let joined: Vec<String> = entry
            .request
            .cookies
            .iter()
            .filter(|c| !c.name.trim().is_empty())
            .map(|c| format!("{}={}", c.name.trim(), c.value.trim()))
            .collect();
        if !joined.is_empty() {
            secrets.cookie = Some(Zeroizing::new(joined.join("; ")));
            if seen_slots.insert(("cookie".into(), "cookie".into())) {
                secrets.slots.push(SecretSlot {
                    kind: SecretSlotKind::Cookie,
                    name: "Cookie".into(),
                });
            }
        }
    }

    // Scrub sensitive query parameters from the URL itself.
    let mut sanitized_url = url.clone();
    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if !pairs.is_empty() {
        let mut kept: Vec<(String, String)> = Vec::new();
        for (k, v) in pairs {
            if is_sensitive_query_param(&k) {
                secrets.query_params.push((k.clone(), Zeroizing::new(v)));
                if seen_slots.insert(("query_param".into(), k.to_ascii_lowercase())) {
                    secrets.slots.push(SecretSlot {
                        kind: SecretSlotKind::QueryParam,
                        name: k,
                    });
                }
            } else {
                kept.push((k, v));
            }
        }
        if kept.is_empty() {
            sanitized_url.set_query(None);
        } else {
            let mut ser = url::form_urlencoded::Serializer::new(String::new());
            for (k, v) in kept {
                ser.append_pair(&k, &v);
            }
            sanitized_url.set_query(Some(&ser.finish()));
        }
    }

    // Also check HAR queryString array for any extra sensitive params not in URL.
    for q in &entry.request.query_string {
        if is_sensitive_query_param(&q.name)
            && !q.value.is_empty()
            && seen_slots.insert(("query_param".into(), q.name.to_ascii_lowercase()))
        {
            secrets
                .query_params
                .push((q.name.clone(), Zeroizing::new(q.value.clone())));
            secrets.slots.push(SecretSlot {
                kind: SecretSlotKind::QueryParam,
                name: q.name.clone(),
            });
        }
    }

    (required_headers, secrets, sanitized_url)
}

fn scrub_url_query_secrets(raw: &str) -> String {
    let Ok(mut u) = Url::parse(raw) else {
        return raw.to_owned();
    };
    let pairs: Vec<(String, String)> = u
        .query_pairs()
        .filter(|(k, _)| !is_sensitive_query_param(k))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if pairs.is_empty() {
        u.set_query(None);
    } else {
        let mut ser = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in pairs {
            ser.append_pair(&k, &v);
        }
        u.set_query(Some(&ser.finish()));
    }
    u.to_string()
}

fn detect_pagination(group: &[&ParsedCandidate<'_>]) -> PaginationStrategy {
    // 1. Check Link header with rel="next".
    for c in group {
        if let Some(link) = find_header_ci(&c.entry.response.headers, "link") {
            if parse_link_header_rel(link, "next").is_some() {
                return PaginationStrategy::LinkHeader {
                    rel: "next".to_owned(),
                };
            }
        }
    }

    // 2. Check cursor pagination (response JSON cursor path and/or query param).
    let mut detected_cursor_path: Option<String> = None;
    for c in group {
        for &path in CURSOR_RESPONSE_PATHS {
            if let Some(v) = resolve_dot_path(&c.json, path) {
                if v.as_str().is_some_and(|s| !s.is_empty()) || v.is_number() {
                    detected_cursor_path = Some(path.to_owned());
                    break;
                }
            }
        }
        if detected_cursor_path.is_some() {
            break;
        }
    }
    let mut detected_cursor_param: Option<String> = None;
    for c in group {
        for (k, _) in c.url.query_pairs() {
            if CURSOR_QUERY_PARAMS.contains(&k.to_ascii_lowercase().as_str()) {
                detected_cursor_param = Some(k.into_owned());
                break;
            }
        }
        if detected_cursor_param.is_some() {
            break;
        }
    }
    if let Some(resp_path) = detected_cursor_path {
        let param = detected_cursor_param.unwrap_or_else(|| {
            if resp_path.ends_with("after") {
                "after".to_owned()
            } else if resp_path.to_ascii_lowercase().contains("token") {
                "page_token".to_owned()
            } else {
                "cursor".to_owned()
            }
        });
        return PaginationStrategy::Cursor {
            param,
            response_path: resp_path,
        };
    }

    // 3. Check page-number pagination.
    for c in group {
        for (k, v) in c.url.query_pairs() {
            if PAGE_QUERY_PARAMS.contains(&k.to_ascii_lowercase().as_str()) {
                let start = v.parse::<usize>().unwrap_or(1).min(1);
                return PaginationStrategy::Offset {
                    param: k.into_owned(),
                    step: 1,
                    start: if start == 0 { 0 } else { 1 },
                    is_page_number: true,
                };
            }
        }
    }

    // 4. Check offset pagination.
    let mut offset_param: Option<String> = None;
    let mut offsets: Vec<usize> = Vec::new();
    let mut limit_val: Option<usize> = None;
    for c in group {
        for (k, v) in c.url.query_pairs() {
            let kl = k.to_ascii_lowercase();
            if OFFSET_QUERY_PARAMS.contains(&kl.as_str()) {
                offset_param = Some(k.into_owned());
                if let Ok(n) = v.parse::<usize>() {
                    offsets.push(n);
                }
            } else if LIMIT_QUERY_PARAMS.contains(&kl.as_str()) {
                if let Ok(n) = v.parse::<usize>() {
                    if n > 0 {
                        limit_val = Some(n);
                    }
                }
            }
        }
    }
    if let Some(param) = offset_param {
        offsets.sort_unstable();
        offsets.dedup();
        let delta = if offsets.len() >= 2 {
            offsets[1].saturating_sub(offsets[0])
        } else {
            0
        };
        let step = if delta > 0 {
            delta
        } else if let Some(l) = limit_val {
            l
        } else if group[0].items_count > 0 {
            group[0].items_count
        } else {
            20
        };
        let start = offsets.first().copied().unwrap_or(0);
        return PaginationStrategy::Offset {
            param,
            step,
            start,
            is_page_number: false,
        };
    }

    PaginationStrategy::None
}

fn build_endpoint_template(url: &Url, pagination: &PaginationStrategy) -> String {
    match pagination {
        PaginationStrategy::Cursor { param, .. } => remove_query_param(url, param).to_string(),
        _ => url.to_string(),
    }
}

fn remove_query_param(url: &Url, param: &str) -> Url {
    let mut u = url.clone();
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| k.as_ref() != param)
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept.is_empty() {
        u.set_query(None);
    } else {
        let mut ser = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in kept {
            ser.append_pair(&k, &v);
        }
        u.set_query(Some(&ser.finish()));
    }
    u
}

fn set_query_param(url: &Url, param: &str, value: &str) -> Url {
    let mut u = url.clone();
    let mut pairs: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| k.as_ref() != param)
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    pairs.push((param.to_owned(), value.to_owned()));
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        ser.append_pair(&k, &v);
    }
    u.set_query(Some(&ser.finish()));
    u
}

pub fn parse_link_header_rel(header: &str, target_rel: &str) -> Option<String> {
    for part in header.split(',') {
        let mut segments = part.split(';');
        let Some(url_part) = segments.next() else {
            continue;
        };
        let trimmed = url_part.trim();
        let Some(inner) = trimmed.strip_prefix('<').and_then(|s| s.strip_suffix('>')) else {
            continue;
        };
        for param in segments {
            let param = param.trim();
            if let Some(rel_val) = param.strip_prefix("rel=") {
                let rel_clean = rel_val.trim().trim_matches('"').trim_matches('\'');
                if rel_clean
                    .split_whitespace()
                    .any(|r| r.eq_ignore_ascii_case(target_rel))
                {
                    return Some(inner.to_owned());
                }
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// JSON path & schema inference
// ---------------------------------------------------------------------------

pub fn resolve_dot_path<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    if path.is_empty() {
        return Some(root);
    }
    let mut cur = root;
    for seg in path.split('.') {
        cur = cur.get(seg)?;
    }
    Some(cur)
}

fn detect_items_array(json: &Value) -> (Option<String>, usize) {
    if let Some(arr) = json.as_array() {
        let obj_count = arr.iter().filter(|v| v.is_object()).count();
        if obj_count > 0 {
            return (None, obj_count);
        }
        return (None, arr.len());
    }
    let Some(obj) = json.as_object() else {
        return (None, 0);
    };
    const PREFERRED_KEYS: &[&str] = &[
        "items", "results", "posts", "data", "entries", "articles", "records", "nodes", "list",
        "stories", "hits", "messages", "statuses", "children", "feed", "docs",
    ];
    let mut best: Option<(String, usize, bool)> = None;

    for (k, v) in obj {
        if let Some(arr) = v.as_array() {
            let count = arr.iter().filter(|x| x.is_object()).count();
            if count > 0 {
                let preferred = PREFERRED_KEYS.contains(&k.to_ascii_lowercase().as_str());
                let better = match &best {
                    None => true,
                    Some((_, b_count, b_pref)) => {
                        (preferred && !*b_pref) || (preferred == *b_pref && count > *b_count)
                    }
                };
                if better {
                    best = Some((k.clone(), count, preferred));
                }
            }
        } else if let Some(nested) = v.as_object() {
            for (nk, nv) in nested {
                if let Some(arr) = nv.as_array() {
                    let count = arr.iter().filter(|x| x.is_object()).count();
                    if count > 0 {
                        let preferred = PREFERRED_KEYS.contains(&nk.to_ascii_lowercase().as_str());
                        let full_path = format!("{k}.{nk}");
                        let better = match &best {
                            None => true,
                            Some((_, b_count, b_pref)) => {
                                (preferred && !*b_pref)
                                    || (preferred == *b_pref && count > *b_count)
                            }
                        };
                        if better {
                            best = Some((full_path, count, preferred));
                        }
                    }
                }
            }
        }
    }

    match best {
        Some((path, count, _)) => (Some(path), count),
        None => (None, 1),
    }
}

fn extract_items_from_json(json: &Value, items_path: Option<&str>) -> Vec<Value> {
    match items_path {
        Some(path) => resolve_dot_path(json, path)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        None => match json {
            Value::Array(arr) => arr.clone(),
            Value::Object(_) => vec![json.clone()],
            _ => Vec::new(),
        },
    }
}

fn infer_field_mapping(items_path: Option<String>, items: &[Value]) -> FieldMapping {
    let mut mapping = FieldMapping {
        items_path,
        ..FieldMapping::default()
    };
    let Some(sample_obj) = items.iter().find_map(Value::as_object) else {
        return mapping;
    };
    let keys: Vec<&str> = sample_obj.keys().map(String::as_str).collect();
    let pick = |candidates: &[&str]| -> Option<String> {
        for &cand in candidates {
            if let Some(&found) = keys.iter().find(|k| k.eq_ignore_ascii_case(cand)) {
                return Some(found.to_owned());
            }
        }
        None
    };
    mapping.title_field = pick(&["title", "name", "headline", "subject", "heading"]);
    mapping.body_field = pick(&[
        "body",
        "text",
        "content",
        "description",
        "summary",
        "selftext",
        "excerpt",
        "message",
    ]);
    mapping.url_field = pick(&["url", "link", "href", "permalink", "html_url", "web_url"]);
    mapping.author_field = pick(&["author", "user", "username", "creator", "by"]);
    mapping.date_field = pick(&[
        "created_at",
        "published_at",
        "updated_at",
        "date",
        "timestamp",
        "created",
    ]);
    mapping.id_field = pick(&["id", "uid", "slug", "key", "_id"]);

    let mapped: HashSet<&str> = [
        mapping.title_field.as_deref(),
        mapping.body_field.as_deref(),
        mapping.url_field.as_deref(),
        mapping.author_field.as_deref(),
        mapping.date_field.as_deref(),
        mapping.id_field.as_deref(),
    ]
    .into_iter()
    .flatten()
    .collect();

    for (k, v) in sample_obj {
        if !mapped.contains(k.as_str())
            && matches!(v, Value::String(_) | Value::Number(_) | Value::Bool(_))
            && mapping.extra_fields.len() < 8
        {
            mapping.extra_fields.push(k.clone());
        }
    }
    mapping
}

fn build_schema_fingerprint(
    root: &Value,
    items_path: Option<String>,
    items: &[Value],
    mapping: &FieldMapping,
) -> SchemaFingerprint {
    let root_type = JsonValueType::of(root);
    let mut required_top_keys = Vec::new();
    if let Some(obj) = root.as_object() {
        if let Some(ref ip) = items_path {
            if let Some(first_seg) = ip.split('.').next() {
                if obj.contains_key(first_seg) {
                    required_top_keys.push(first_seg.to_owned());
                }
            }
        }
        for k in obj.keys() {
            if !required_top_keys.contains(k) && required_top_keys.len() < 6 {
                required_top_keys.push(k.clone());
            }
        }
    }

    let mut expected_item_keys = BTreeMap::new();
    let object_items: Vec<&serde_json::Map<String, Value>> =
        items.iter().filter_map(Value::as_object).collect();
    if !object_items.is_empty() {
        let mut key_counts: BTreeMap<String, usize> = BTreeMap::new();
        for item in &object_items {
            for k in item.keys() {
                *key_counts.entry(k.clone()).or_insert(0) += 1;
            }
        }
        let threshold = object_items.len();
        let priority_fields: BTreeSet<&str> = [
            mapping.title_field.as_deref(),
            mapping.body_field.as_deref(),
            mapping.url_field.as_deref(),
            mapping.id_field.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect();

        for (k, count) in key_counts {
            if count == threshold || priority_fields.contains(k.as_str()) {
                if let Some(val) = object_items.iter().find_map(|o| o.get(&k)) {
                    if !val.is_null() {
                        expected_item_keys.insert(k, JsonValueType::of(val));
                    }
                }
            }
        }
    }

    SchemaFingerprint {
        root_type,
        required_top_keys,
        items_path,
        expected_item_keys,
        min_items: usize::from(!items.is_empty()),
    }
}

// ---------------------------------------------------------------------------
// Schema-drift validation & item rendering
// ---------------------------------------------------------------------------

pub fn validate_response_schema(
    adapter: &SiteAdapter,
    value: &Value,
    enforce_min_items: bool,
) -> Result<Vec<Value>, Vec<DriftDetail>> {
    let fp = &adapter.schema_fingerprint;
    let mut drifts = Vec::new();

    let observed_root = JsonValueType::of(value);
    if observed_root != fp.root_type {
        drifts.push(DriftDetail {
            kind: DriftKind::RootTypeMismatch,
            path: "$".into(),
            expected: fp.root_type.as_str().into(),
            observed: observed_root.as_str().into(),
        });
        return Err(drifts);
    }

    if let Some(obj) = value.as_object() {
        for key in &fp.required_top_keys {
            if !obj.contains_key(key) {
                drifts.push(DriftDetail {
                    kind: DriftKind::MissingTopKey,
                    path: format!("$.{key}"),
                    expected: "present".into(),
                    observed: "missing".into(),
                });
            }
        }
    }

    let items: Vec<Value> = if let Some(ref ip) = fp.items_path {
        match resolve_dot_path(value, ip) {
            Some(Value::Array(arr)) => arr.clone(),
            Some(other) => {
                drifts.push(DriftDetail {
                    kind: DriftKind::ItemsPathMissing,
                    path: format!("$.{ip}"),
                    expected: "array".into(),
                    observed: JsonValueType::of(other).as_str().into(),
                });
                return Err(drifts);
            }
            None => {
                drifts.push(DriftDetail {
                    kind: DriftKind::ItemsPathMissing,
                    path: format!("$.{ip}"),
                    expected: "array".into(),
                    observed: "missing".into(),
                });
                return Err(drifts);
            }
        }
    } else {
        match value {
            Value::Array(arr) => arr.clone(),
            Value::Object(_) => vec![value.clone()],
            _ => Vec::new(),
        }
    };

    if enforce_min_items && items.len() < fp.min_items {
        drifts.push(DriftDetail {
            kind: DriftKind::EmptyPayload,
            path: fp
                .items_path
                .as_deref()
                .map(|p| format!("$.{p}"))
                .unwrap_or_else(|| "$".into()),
            expected: format!(">= {} item(s)", fp.min_items),
            observed: format!("{} item(s)", items.len()),
        });
    }

    if !items.is_empty() && !fp.expected_item_keys.is_empty() {
        let obj_items: Vec<&serde_json::Map<String, Value>> =
            items.iter().filter_map(Value::as_object).collect();
        if obj_items.is_empty() {
            drifts.push(DriftDetail {
                kind: DriftKind::ItemFieldTypeMismatch,
                path: "$[0]".into(),
                expected: "object".into(),
                observed: JsonValueType::of(&items[0]).as_str().into(),
            });
        } else {
            for (expected_key, expected_type) in &fp.expected_item_keys {
                let any_present = obj_items.iter().any(|o| o.contains_key(expected_key));
                if !any_present {
                    drifts.push(DriftDetail {
                        kind: DriftKind::MissingItemKey,
                        path: format!("$[0].{expected_key}"),
                        expected: expected_type.as_str().into(),
                        observed: "missing".into(),
                    });
                    continue;
                }
                if let Some(first_non_null) = obj_items
                    .iter()
                    .filter_map(|o| o.get(expected_key))
                    .find(|v| !v.is_null())
                {
                    let obs = JsonValueType::of(first_non_null);
                    if obs != *expected_type {
                        drifts.push(DriftDetail {
                            kind: DriftKind::ItemFieldTypeMismatch,
                            path: format!("$[0].{expected_key}"),
                            expected: expected_type.as_str().into(),
                            observed: obs.as_str().into(),
                        });
                    }
                }
            }
        }
    }

    if !drifts.is_empty() {
        return Err(drifts);
    }
    Ok(items)
}

fn value_to_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

pub fn map_item(mapping: &FieldMapping, raw: &Value) -> AdapterItem {
    let field_str = |opt: &Option<String>| -> Option<String> {
        let path = opt.as_deref()?;
        resolve_dot_path(raw, path).and_then(value_to_string)
    };
    let mut fields = BTreeMap::new();
    for extra in &mapping.extra_fields {
        if let Some(v) = resolve_dot_path(raw, extra) {
            fields.insert(extra.clone(), v.clone());
        }
    }
    AdapterItem {
        id: field_str(&mapping.id_field),
        title: field_str(&mapping.title_field),
        body: field_str(&mapping.body_field),
        url: field_str(&mapping.url_field),
        author: field_str(&mapping.author_field),
        date: field_str(&mapping.date_field),
        fields,
    }
}

pub fn render_items_markdown(adapter: &SiteAdapter, items: &[AdapterItem]) -> String {
    let mut out = String::new();
    out.push_str(&format!("# {} ({} items)\n\n", adapter.id, items.len()));
    for (idx, item) in items.iter().enumerate() {
        let heading = item
            .title
            .as_deref()
            .or(item.id.as_deref())
            .unwrap_or("Item");
        if let Some(ref url) = item.url {
            out.push_str(&format!("## {}. [{}]({})\n", idx + 1, heading, url));
        } else {
            out.push_str(&format!("## {}. {}\n", idx + 1, heading));
        }
        let mut meta = Vec::new();
        if let Some(ref author) = item.author {
            meta.push(format!("Author: {author}"));
        }
        if let Some(ref date) = item.date {
            meta.push(format!("Date: {date}"));
        }
        if !meta.is_empty() {
            out.push_str(&format!("_{}_\n\n", meta.join(" · ")));
        }
        if let Some(ref body) = item.body {
            out.push_str(body);
            out.push_str("\n\n");
        } else if !item.fields.is_empty() {
            for (k, v) in &item.fields {
                if let Some(s) = value_to_string(v) {
                    out.push_str(&format!("- **{k}**: {s}\n"));
                }
            }
            out.push('\n');
        }
    }
    out.trim_end().to_owned() + "\n"
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// Render mapped adapter items into semantic HTML suitable for downstream
/// `FetchResponse` extraction pipelines (`rscr auto`, `--md`, `--query`, etc.).
pub fn render_items_html(adapter: &SiteAdapter, items: &[AdapterItem]) -> String {
    let mut out = String::from("<!doctype html><html><head><meta charset=\"utf-8\"><title>");
    out.push_str(&escape_html(&adapter.id));
    out.push_str("</title></head><body><main><h1>");
    out.push_str(&escape_html(&adapter.id));
    out.push_str("</h1>");
    for item in items {
        let heading = item
            .title
            .as_deref()
            .or(item.id.as_deref())
            .unwrap_or("Item");
        out.push_str("<article><h2>");
        if let Some(ref url) = item.url {
            out.push_str(&format!(
                "<a href=\"{}\">{}</a>",
                escape_html(url),
                escape_html(heading)
            ));
        } else {
            out.push_str(&escape_html(heading));
        }
        out.push_str("</h2>");
        let mut meta = Vec::new();
        if let Some(ref author) = item.author {
            meta.push(format!("Author: {}", escape_html(author)));
        }
        if let Some(ref date) = item.date {
            meta.push(format!("Date: {}", escape_html(date)));
        }
        if !meta.is_empty() {
            out.push_str(&format!("<p><em>{}</em></p>", meta.join(" &middot; ")));
        }
        if let Some(ref body) = item.body {
            out.push_str(&format!("<p>{}</p>", escape_html(body)));
        } else if !item.fields.is_empty() {
            out.push_str("<ul>");
            for (k, v) in &item.fields {
                if let Some(s) = value_to_string(v) {
                    out.push_str(&format!(
                        "<li><strong>{}</strong>: {}</li>",
                        escape_html(k),
                        escape_html(&s)
                    ));
                }
            }
            out.push_str("</ul>");
        }
        out.push_str("</article>");
    }
    out.push_str("</main></body></html>");
    out
}

// ---------------------------------------------------------------------------
// Live HTTP execution with pagination
// ---------------------------------------------------------------------------

pub async fn execute_adapter(
    client: &HttpClient,
    adapter: &SiteAdapter,
    options: &AdapterRunOptions,
) -> Result<AdapterRunResult, AdapterBroken> {
    let max_pages = options.max_pages.max(1);
    let initial_url_str = options
        .target_url
        .as_deref()
        .unwrap_or(&adapter.endpoint_template)
        .to_owned();
    let mut current_url = Url::parse(&initial_url_str).map_err(|e| AdapterBroken {
        adapter_id: adapter.id.clone(),
        url: initial_url_str.clone(),
        status: None,
        reason: format!("invalid adapter target URL: {e}"),
        drifts: vec![DriftDetail {
            kind: DriftKind::TransportError,
            path: "$.url".into(),
            expected: "valid http/https URL".into(),
            observed: e.to_string(),
        }],
        fallback_recommended: true,
    })?;

    let mut visited: HashSet<String> = HashSet::new();
    let mut all_items: Vec<AdapterItem> = Vec::new();
    let mut pages_fetched = 0usize;
    let mut final_url = current_url.to_string();

    for page_idx in 0..max_pages {
        if !visited.insert(current_url.to_string()) {
            break;
        }
        final_url = current_url.to_string();

        let mut req = HttpRequest::new(&adapter.method, final_url.clone());
        for (k, v) in &adapter.required_headers {
            req = req.header(k.clone(), v.clone());
        }
        for (k, v) in &options.extra_headers {
            req = req.header(k.clone(), v.clone());
        }

        let resp = client.request(req).await.map_err(|e| AdapterBroken {
            adapter_id: adapter.id.clone(),
            url: final_url.clone(),
            status: None,
            reason: format!("HTTP transport error: {}", e.message),
            drifts: vec![DriftDetail {
                kind: DriftKind::TransportError,
                path: "$".into(),
                expected: "HTTP 2xx JSON response".into(),
                observed: e.message,
            }],
            fallback_recommended: true,
        })?;

        if resp.status == 401 || resp.status == 403 {
            return Err(AdapterBroken {
                adapter_id: adapter.id.clone(),
                url: final_url,
                status: Some(resp.status),
                reason: format!("authentication rejected with HTTP {}", resp.status),
                drifts: vec![DriftDetail {
                    kind: DriftKind::HttpAuthError,
                    path: "$.status".into(),
                    expected: "200..299".into(),
                    observed: resp.status.to_string(),
                }],
                fallback_recommended: true,
            });
        }
        if resp.status >= 500 {
            return Err(AdapterBroken {
                adapter_id: adapter.id.clone(),
                url: final_url,
                status: Some(resp.status),
                reason: format!("upstream server error HTTP {}", resp.status),
                drifts: vec![DriftDetail {
                    kind: DriftKind::HttpServerError,
                    path: "$.status".into(),
                    expected: "200..299".into(),
                    observed: resp.status.to_string(),
                }],
                fallback_recommended: true,
            });
        }
        if !(200..300).contains(&resp.status) {
            return Err(AdapterBroken {
                adapter_id: adapter.id.clone(),
                url: final_url,
                status: Some(resp.status),
                reason: format!("unexpected HTTP status {}", resp.status),
                drifts: vec![DriftDetail {
                    kind: DriftKind::HttpClientError,
                    path: "$.status".into(),
                    expected: "200..299".into(),
                    observed: resp.status.to_string(),
                }],
                fallback_recommended: true,
            });
        }

        let body_str = String::from_utf8_lossy(&resp.body);
        let json_val: Value = serde_json::from_str(&body_str).map_err(|e| AdapterBroken {
            adapter_id: adapter.id.clone(),
            url: final_url.clone(),
            status: Some(resp.status),
            reason: format!("response is not valid JSON: {e}"),
            drifts: vec![DriftDetail {
                kind: DriftKind::InvalidJson,
                path: "$".into(),
                expected: "JSON payload".into(),
                observed: e.to_string(),
            }],
            fallback_recommended: true,
        })?;

        // Only page 0 enforces min_items; subsequent pages returning [] terminate pagination cleanly.
        let raw_items =
            validate_response_schema(adapter, &json_val, page_idx == 0).map_err(|drifts| {
                AdapterBroken {
                    adapter_id: adapter.id.clone(),
                    url: final_url.clone(),
                    status: Some(resp.status),
                    reason: format!(
                        "response schema drift detected ({} mismatch(es))",
                        drifts.len()
                    ),
                    drifts,
                    fallback_recommended: true,
                }
            })?;

        pages_fetched += 1;
        let page_item_count = raw_items.len();
        for item in &raw_items {
            all_items.push(map_item(&adapter.mapping, item));
        }

        if page_idx + 1 >= max_pages || page_item_count == 0 {
            break;
        }

        let next_url = compute_next_page_url(
            &adapter.pagination,
            &current_url,
            &resp.headers,
            &json_val,
            page_idx,
        );
        match next_url {
            Some(u) => current_url = u,
            None => break,
        }
    }

    let markdown = render_items_markdown(adapter, &all_items);
    Ok(AdapterRunResult {
        adapter_id: adapter.id.clone(),
        final_url,
        pages_fetched,
        items: all_items,
        markdown,
    })
}

fn compute_next_page_url(
    pagination: &PaginationStrategy,
    current_url: &Url,
    response_headers: &[(String, String)],
    json_val: &Value,
    page_idx: usize,
) -> Option<Url> {
    match pagination {
        PaginationStrategy::None => None,
        PaginationStrategy::LinkHeader { rel } => {
            let link_val = response_headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("link"))
                .map(|(_, v)| v.as_str())?;
            let raw_next = parse_link_header_rel(link_val, rel)?;
            current_url.join(&raw_next).ok()
        }
        PaginationStrategy::Cursor {
            param,
            response_path,
        } => {
            let cursor_val = resolve_dot_path(json_val, response_path)?;
            let cursor_str = value_to_string(cursor_val)?;
            if cursor_str.is_empty() {
                return None;
            }
            Some(set_query_param(current_url, param, &cursor_str))
        }
        PaginationStrategy::Offset {
            param,
            step,
            start,
            is_page_number,
        } => {
            let cur_val = current_url
                .query_pairs()
                .find(|(k, _)| k.as_ref() == param)
                .and_then(|(_, v)| v.parse::<usize>().ok())
                .unwrap_or_else(|| start + page_idx * (*step).max(1));
            let next_val = if *is_page_number {
                cur_val + 1
            } else {
                cur_val + (*step).max(1)
            };
            Some(set_query_param(current_url, param, &next_val.to_string()))
        }
    }
}

// ---------------------------------------------------------------------------
// AdapterStore (filesystem persistence)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct AdapterStore {
    dir: PathBuf,
}

impl AdapterStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn open_default() -> Self {
        Self::new(Self::default_dir())
    }

    pub fn default_dir() -> PathBuf {
        if let Ok(env_dir) = std::env::var(ADAPTER_DIR_ENV) {
            if !env_dir.trim().is_empty() {
                return PathBuf::from(env_dir);
            }
        }
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            if !xdg.trim().is_empty() {
                return PathBuf::from(xdg).join("rustscrapling").join("adapters");
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home)
                .join(".config")
                .join("rustscrapling")
                .join("adapters");
        }
        PathBuf::from(".rustscrapling-adapters")
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn save_adapter(&self, adapter: &SiteAdapter, as_json: bool) -> Result<PathBuf, String> {
        std::fs::create_dir_all(&self.dir)
            .map_err(|e| format!("creating adapter store {}: {e}", self.dir.display()))?;
        let ext = if as_json { "json" } else { "toml" };
        let path = self.dir.join(format!("{}.{ext}", adapter.id));
        let content = if as_json {
            adapter.to_json_string()?
        } else {
            adapter.to_toml_string()?
        };
        std::fs::write(&path, content)
            .map_err(|e| format!("writing adapter {}: {e}", path.display()))?;
        Ok(path)
    }

    pub fn load_adapter(&self, id_or_path: &str) -> Result<(SiteAdapter, PathBuf), String> {
        let direct = PathBuf::from(id_or_path);
        if direct.is_file() {
            let raw = std::fs::read_to_string(&direct)
                .map_err(|e| format!("reading adapter {}: {e}", direct.display()))?;
            let adapter = SiteAdapter::from_str_auto(&raw)?;
            return Ok((adapter, direct));
        }
        for ext in ["toml", "json"] {
            let candidate = self.dir.join(format!("{id_or_path}.{ext}"));
            if candidate.is_file() {
                let raw = std::fs::read_to_string(&candidate)
                    .map_err(|e| format!("reading adapter {}: {e}", candidate.display()))?;
                let adapter = SiteAdapter::from_str_auto(&raw)?;
                return Ok((adapter, candidate));
            }
        }
        Err(format!(
            "adapter '{}' not found in {}",
            id_or_path,
            self.dir.display()
        ))
    }

    pub fn list_adapters(&self) -> Result<Vec<(SiteAdapter, PathBuf)>, String> {
        if !self.dir.exists() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let entries = std::fs::read_dir(&self.dir)
            .map_err(|e| format!("reading adapter store {}: {e}", self.dir.display()))?;
        for entry in entries.flatten() {
            let path = entry.path();
            let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
            if ext != "toml" && ext != "json" {
                continue;
            }
            if let Ok(raw) = std::fs::read_to_string(&path) {
                if let Ok(adapter) = SiteAdapter::from_str_auto(&raw) {
                    out.push((adapter, path));
                }
            }
        }
        out.sort_by(|a, b| a.0.id.cmp(&b.0.id));
        Ok(out)
    }

    pub fn remove_adapter(&self, id: &str) -> Result<PathBuf, String> {
        for ext in ["toml", "json"] {
            let candidate = self.dir.join(format!("{id}.{ext}"));
            if candidate.is_file() {
                std::fs::remove_file(&candidate)
                    .map_err(|e| format!("removing adapter {}: {e}", candidate.display()))?;
                return Ok(candidate);
            }
        }
        Err(format!(
            "adapter '{}' not found in {}",
            id,
            self.dir.display()
        ))
    }

    pub fn find_for_url(&self, url: &str) -> Result<Option<(SiteAdapter, PathBuf)>, String> {
        let all = self.list_adapters()?;
        Ok(all.into_iter().find(|(a, _)| a.matches_url(url)))
    }
}

fn glob_match(pattern: &str, text: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix('*') {
        text.starts_with(prefix)
    } else {
        text == pattern
    }
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_har_with_noise_and_cursor() -> String {
        json!({
            "log": {
                "version": "1.2",
                "entries": [
                    {
                        "request": {
                            "method": "GET",
                            "url": "https://cdn.example.com/static/app.bundle.js",
                            "headers": []
                        },
                        "response": {
                            "status": 200,
                            "headers": [{"name": "Content-Type", "value": "application/javascript"}],
                            "content": {"mimeType": "application/javascript", "text": "console.log(1);"}
                        }
                    },
                    {
                        "request": {
                            "method": "GET",
                            "url": "https://www.google-analytics.com/g/collect?v=2",
                            "headers": []
                        },
                        "response": {
                            "status": 200,
                            "headers": [{"name": "Content-Type", "value": "application/json"}],
                            "content": {"mimeType": "application/json", "text": "{\"ok\":true}"}
                        }
                    },
                    {
                        "request": {
                            "method": "GET",
                            "url": "https://api.example.com/v1/posts?limit=2&api_key=SUPER_SECRET_QUERY_KEY_999",
                            "headers": [
                                {"name": "Accept", "value": "application/json"},
                                {"name": "X-Client-Version", "value": "2.1"},
                                {"name": "Authorization", "value": "Bearer SUPER_SECRET_BEARER_TOKEN_123"},
                                {"name": "Cookie", "value": "session_id=SUPER_SECRET_COOKIE_456; theme=dark"},
                                {"name": "X-Api-Key", "value": "SUPER_SECRET_HEADER_KEY_789"},
                                {"name": "X-CSRF-Token", "value": "SUPER_SECRET_CSRF_000"}
                            ]
                        },
                        "response": {
                            "status": 200,
                            "headers": [{"name": "Content-Type", "value": "application/json"}],
                            "content": {
                                "mimeType": "application/json",
                                "text": "{\"items\":[{\"id\":\"p1\",\"title\":\"First Post\",\"body\":\"Hello world\",\"author\":\"alice\",\"url\":\"https://example.com/p1\"},{\"id\":\"p2\",\"title\":\"Second Post\",\"body\":\"More content\",\"author\":\"bob\",\"url\":\"https://example.com/p2\"}],\"next_cursor\":\"cur_page_2\"}"
                            }
                        }
                    }
                ]
            }
        })
        .to_string()
    }

    #[test]
    fn compile_har_filters_noise_isolates_secrets_and_detects_cursor_pagination() {
        let har = sample_har_with_noise_and_cursor();
        let compiled = compile_har(
            &har,
            &HarCompileOptions {
                name: Some("example-posts".into()),
                vault_profile: Some("example_ro".into()),
            },
        )
        .expect("compile HAR");

        assert_eq!(compiled.stats.entries_total, 3);
        assert_eq!(compiled.stats.entries_filtered_noise, 2);
        assert_eq!(compiled.stats.entries_json_candidates, 1);
        assert_eq!(compiled.adapter.id, "example-posts");
        assert_eq!(compiled.adapter.domain, "api.example.com");
        assert_eq!(
            compiled.adapter.pagination,
            PaginationStrategy::Cursor {
                param: "cursor".into(),
                response_path: "next_cursor".into(),
            }
        );
        assert_eq!(
            compiled.adapter.mapping.items_path.as_deref(),
            Some("items")
        );
        assert_eq!(
            compiled.adapter.mapping.title_field.as_deref(),
            Some("title")
        );
        assert_eq!(compiled.adapter.mapping.body_field.as_deref(), Some("body"));
        assert_eq!(
            compiled.adapter.auth.vault_profile.as_deref(),
            Some("example_ro")
        );
        assert!(compiled.adapter.required_headers.contains_key("Accept"));
        assert!(compiled
            .adapter
            .required_headers
            .contains_key("X-Client-Version"));

        // Plaintext secrets MUST NOT appear anywhere in TOML or JSON serialization.
        let toml_out = compiled.adapter.to_toml_string().unwrap();
        let json_out = compiled.adapter.to_json_string().unwrap();
        for secret in [
            "SUPER_SECRET_QUERY_KEY_999",
            "SUPER_SECRET_BEARER_TOKEN_123",
            "SUPER_SECRET_COOKIE_456",
            "SUPER_SECRET_HEADER_KEY_789",
            "SUPER_SECRET_CSRF_000",
        ] {
            assert!(!toml_out.contains(secret), "TOML leaked secret: {secret}");
            assert!(!json_out.contains(secret), "JSON leaked secret: {secret}");
        }
        assert!(!compiled
            .adapter
            .contains_any_secret(&compiled.extracted_secrets.plaintext_values()));
        assert!(compiled.extracted_secrets.has_secrets());

        // Round-trip TOML.
        let reparsed = SiteAdapter::from_toml_str(&toml_out).expect("parse TOML");
        assert_eq!(reparsed, compiled.adapter);
    }

    #[test]
    fn compile_har_detects_offset_and_link_header_pagination() {
        let offset_har = json!({
            "log": {
                "entries": [
                    {
                        "request": {
                            "method": "GET",
                            "url": "https://api.news.test/v1/feed?offset=0&limit=10",
                            "headers": []
                        },
                        "response": {
                            "status": 200,
                            "headers": [{"name": "Content-Type", "value": "application/json"}],
                            "content": {"text": "{\"results\":[{\"id\":1,\"title\":\"A\",\"body\":\"B\"}]}"}
                        }
                    },
                    {
                        "request": {
                            "method": "GET",
                            "url": "https://api.news.test/v1/feed?offset=10&limit=10",
                            "headers": []
                        },
                        "response": {
                            "status": 200,
                            "headers": [{"name": "Content-Type", "value": "application/json"}],
                            "content": {"text": "{\"results\":[{\"id\":2,\"title\":\"C\",\"body\":\"D\"}]}"}
                        }
                    }
                ]
            }
        })
        .to_string();
        let compiled_offset =
            compile_har(&offset_har, &HarCompileOptions::default()).expect("compile offset HAR");
        assert_eq!(
            compiled_offset.adapter.pagination,
            PaginationStrategy::Offset {
                param: "offset".into(),
                step: 10,
                start: 0,
                is_page_number: false,
            }
        );

        let link_har = json!({
            "log": {
                "entries": [
                    {
                        "request": {
                            "method": "GET",
                            "url": "https://api.repos.test/items?page=1",
                            "headers": []
                        },
                        "response": {
                            "status": 200,
                            "headers": [
                                {"name": "Content-Type", "value": "application/json"},
                                {"name": "Link", "value": "<https://api.repos.test/items?page=2>; rel=\"next\", <https://api.repos.test/items?page=5>; rel=\"last\""}
                            ],
                            "content": {"text": "[{\"id\":1,\"name\":\"Repo A\",\"description\":\"Desc A\"}]"}
                        }
                    }
                ]
            }
        })
        .to_string();
        let compiled_link =
            compile_har(&link_har, &HarCompileOptions::default()).expect("compile Link HAR");
        assert_eq!(
            compiled_link.adapter.pagination,
            PaginationStrategy::LinkHeader { rel: "next".into() }
        );
    }

    #[test]
    fn schema_drift_detection_catches_missing_keys_wrong_types_and_empty_payload() {
        let har = sample_har_with_noise_and_cursor();
        let compiled = compile_har(&har, &HarCompileOptions::default()).unwrap();

        // Missing items key
        let drift_missing =
            validate_response_schema(&compiled.adapter, &json!({"different_root": []}), true)
                .unwrap_err();
        assert!(drift_missing
            .iter()
            .any(|d| d.kind == DriftKind::ItemsPathMissing));

        // Empty payload
        let drift_empty = validate_response_schema(
            &compiled.adapter,
            &json!({"items": [], "next_cursor": ""}),
            true,
        )
        .unwrap_err();
        assert!(drift_empty
            .iter()
            .any(|d| d.kind == DriftKind::EmptyPayload));

        // Wrong field type (title became number)
        let drift_type = validate_response_schema(
            &compiled.adapter,
            &json!({"items": [{"id": "p1", "title": 12345, "body": "ok", "author": "a", "url": "https://x"}], "next_cursor": ""}),
            true,
        )
        .unwrap_err();
        assert!(drift_type
            .iter()
            .any(|d| d.kind == DriftKind::ItemFieldTypeMismatch && d.path.contains("title")));
    }

    #[tokio::test]
    async fn fetcher_uses_har_adapter_records_learning_stats_and_falls_back_on_drift() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        let break_api = Arc::new(AtomicBool::new(false));
        let break_api_bg = Arc::clone(&break_api);

        std::thread::spawn(move || {
            for _ in 0..8 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (status, ct, body) = if path.starts_with("/api/feed") {
                    if break_api_bg.load(Ordering::Relaxed) {
                        (
                            "200 OK",
                            "application/json",
                            json!({"broken_schema": [{"wrong": 123}]}).to_string(),
                        )
                    } else {
                        (
                            "200 OK",
                            "application/json",
                            json!({
                                "items": [
                                    {"id": "1", "title": "Rich API Title", "body": "Rich API body content from internal JSON endpoint."}
                                ]
                            })
                            .to_string(),
                        )
                    }
                } else {
                    (
                        "200 OK",
                        "text/html; charset=utf-8",
                        "<!doctype html><html><head><title>Page</title></head><body><main><article><h1>Fallback HTML Shell</h1><p>This is the fallback HTML page served after adapter drift detection.</p></article></main></body></html>".to_owned(),
                    )
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let base = format!("http://{addr}");
        let har = json!({
            "log": {
                "version": "1.2",
                "entries": [{
                    "request": {
                        "method": "GET",
                        "url": format!("{base}/api/feed"),
                        "headers": [{"name": "Accept", "value": "application/json"}]
                    },
                    "response": {
                        "status": 200,
                        "headers": [{"name": "Content-Type", "value": "application/json"}],
                        "content": {
                            "mimeType": "application/json",
                            "text": json!({
                                "items": [
                                    {"id": "1", "title": "Rich API Title", "body": "Rich API body content from internal JSON endpoint."}
                                ]
                            }).to_string()
                        }
                    }
                }]
            }
        })
        .to_string();

        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rscr-har-fetcher-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Arc::new(AdapterStore::new(&dir));
        let compiled = compile_har(
            &har,
            &HarCompileOptions {
                name: Some("local-feed".into()),
                vault_profile: None,
            },
        )
        .expect("compile HAR");
        store.save_adapter(&compiled.adapter, false).expect("save");

        let db_path = dir.join("learning.sqlite");
        let client = HttpClient::new(rustscrapling_http::HttpOptions {
            direct: true,
            retries: 0,
            ..Default::default()
        })
        .expect("http client");
        let fetcher = crate::Fetcher::new(client, crate::FetchOptions::default())
            .with_learning_db(&db_path)
            .expect("learning db")
            .with_adapter_store(Arc::clone(&store));

        // 1. Adapter succeeds ahead of HTML layer and records learning success.
        let page_url = format!("{base}/feed");
        let resp1 = fetcher
            .fetch(HttpRequest::get(page_url.clone()), crate::FetchTier::Auto)
            .await
            .expect("fetch via adapter");
        assert_eq!(
            resp1.source.as_ref().map(|s| s.via.as_str()),
            Some("har_adapter")
        );
        let body1 = String::from_utf8_lossy(&resp1.body);
        assert!(body1.contains("Rich API Title"));

        let learning_ro = crate::LearningStore::open(&db_path).expect("open learning db");
        let export_ok = learning_ro.load_all().expect("load_all");
        let http_stats_ok = export_ok
            .domains
            .get("127.0.0.1")
            .and_then(|t| t.get(&crate::FetchTier::Http))
            .expect("domain http stats");
        assert_eq!(http_stats_ok.successes, 1);
        assert_eq!(http_stats_ok.failures, 0);

        // 2. Adapter API drifts -> failure recorded in learning stats & automatic fallback to HTML layer.
        break_api.store(true, Ordering::Relaxed);
        let resp2 = fetcher
            .fetch(HttpRequest::get(page_url.clone()), crate::FetchTier::Auto)
            .await
            .expect("fetch fallback after drift");
        assert_ne!(
            resp2.source.as_ref().map(|s| s.via.as_str()),
            Some("har_adapter")
        );
        let body2 = String::from_utf8_lossy(&resp2.body);
        assert!(body2.contains("Fallback HTML Shell"));

        let export_fb = learning_ro.load_all().expect("load_all after fallback");
        let http_stats_fb = export_fb
            .domains
            .get("127.0.0.1")
            .and_then(|t| t.get(&crate::FetchTier::Http))
            .expect("domain http stats after fallback");
        assert!(http_stats_fb.failures >= 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
