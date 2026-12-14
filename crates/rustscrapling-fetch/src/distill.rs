//! Auto-API Distiller and Ladder Rung 0 promotion (#287).
//!
//! Observes XHR / Fetch / GraphQL JSON exchanges captured during a browser
//! render, scores them against the rendered DOM text (or an explicit query /
//! selector target), distills the primary backing API into a minimal,
//! secret-free [`DistilledPlaybook`], and replays it over pure HTTP/2 at
//! **Rung 0** with automatic fallback and self-healing re-distillation when
//! the endpoint breaks (`401`/`403`, schema drift, or empty output).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rustscrapling_http::{HttpClient, HttpRequest};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::clearance::ClearanceStore;
use crate::playbook::ResponseSource;
use crate::rate_limit::HostRateController;
use crate::types::{FetchResponse, FetchTier};

/// Schema version for serialized [`DistilledPlaybook`] files.
pub const DISTILL_SCHEMA_VERSION: u32 = 1;

/// Environment variable overriding the default distilled playbook store directory.
pub const DISTILL_DIR_ENV: &str = "RUSTSCRAPLING_DISTILL_DIR";

/// Default minimum distillation score required to accept a candidate API.
pub const DEFAULT_MIN_DISTILL_SCORE: f64 = 0.12;

/// Maximum consecutive Rung 0 failures before a playbook is marked stale.
pub const MAX_CONSECUTIVE_FAILURES: u32 = 1;

/// Non-essential tracking / cache-busting query parameter names stripped during
/// query minimization.
const TRACKING_QUERY_KEYS: &[&str] = &[
    "utm_source",
    "utm_medium",
    "utm_campaign",
    "utm_term",
    "utm_content",
    "fbclid",
    "gclid",
    "mc_cid",
    "mc_eid",
    "_ga",
    "_gid",
    "_",
    "cb",
    "cachebuster",
    "cache_bust",
    "timestamp",
    "ts",
    "rand",
    "nonce",
];

/// Known analytics / telemetry host suffixes excluded from API distillation.
const TELEMETRY_HOST_SUFFIXES: &[&str] = &[
    "google-analytics.com",
    "googletagmanager.com",
    "doubleclick.net",
    "googlesyndication.com",
    "segment.io",
    "segment.com",
    "sentry.io",
    "datadoghq.com",
    "hotjar.com",
    "mixpanel.com",
    "amplitude.com",
    "clarity.ms",
    "facebook.net",
    "connect.facebook.net",
    "bat.bing.com",
];

/// Allowed minimal request headers preserved when replaying a distilled API.
const ALLOWED_REPLAY_HEADERS: &[&str] = &[
    "accept",
    "accept-language",
    "content-type",
    "origin",
    "referer",
    "x-requested-with",
    "apollo-require-preflight",
];

/// A single XHR / Fetch / GraphQL exchange captured from CDP `Network` events.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CapturedExchange {
    pub url: String,
    #[serde(default = "default_method")]
    pub method: String,
    #[serde(default)]
    pub status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub request_headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_body: Option<String>,
    #[serde(default)]
    pub response_headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_body: Option<String>,
    /// Cookie names present during capture (names only; values are never stored).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cookie_names: Vec<String>,
}

fn default_method() -> String {
    "GET".to_owned()
}

/// Options controlling API distillation scoring and filtering.
#[derive(Debug, Clone)]
pub struct DistillOptions {
    /// Optional explicit focus text (`--query`) to match against JSON responses.
    pub query: Option<String>,
    /// Optional text extracted from a CSS `--selector` target.
    pub selector_text: Option<String>,
    /// Minimum relevance score (`0.0..=1.0+`) required to accept a candidate.
    pub min_score: f64,
    /// Maximum number of ranked candidates returned in [`DistillResult`].
    pub max_candidates: usize,
}

impl Default for DistillOptions {
    fn default() -> Self {
        Self {
            query: None,
            selector_text: None,
            min_score: DEFAULT_MIN_DISTILL_SCORE,
            max_candidates: 5,
        }
    }
}

/// Minimized, secret-free HTTP/2 endpoint specification distilled from a page.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DistilledEndpoint {
    pub method: String,
    /// Endpoint URL or template (supports `{seg0}`, `{seg1}`, ... from page path).
    pub url_template: String,
    /// Minimized non-secret query parameters.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub query_params: BTreeMap<String, String>,
    /// Minimal non-secret request headers required for replay.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Optional non-secret request body (e.g., GraphQL query payload).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_body: Option<String>,
    /// Expected top-level JSON object keys (empty if root is an array).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expected_root_keys: Vec<String>,
    /// Whether the JSON root is expected to be an array.
    #[serde(default)]
    pub expects_array_root: bool,
    /// Sample JSON paths where primary textual content was observed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub content_paths: Vec<String>,
    /// Whether `cf_clearance` (or similar clearance cookie) was observed.
    #[serde(default)]
    pub requires_clearance: bool,
    /// Non-sensitive cookie names observed during capture (values never stored).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_cookie_names: Vec<String>,
    /// Whether the endpoint appears to be GraphQL.
    #[serde(default)]
    pub is_graphql: bool,
}

/// Persisted distilled API playbook eligible for Ladder Rung 0 promotion.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DistilledPlaybook {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub id: String,
    pub host: String,
    /// Page path prefix or template (e.g. `"/posts/{seg1}"` or `"/"`).
    pub page_path_pattern: String,
    /// Redacted origin/path of the page used to distill this playbook.
    pub source_page_url: String,
    pub endpoint: DistilledEndpoint,
    pub score: f64,
    #[serde(default)]
    pub redacted_secrets_count: usize,
    #[serde(default)]
    pub consecutive_failures: u32,
    #[serde(default)]
    pub stale: bool,
    #[serde(default)]
    pub created_at_epoch_s: u64,
    #[serde(default)]
    pub last_success_epoch_s: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failure_reason: Option<String>,
}

fn default_schema_version() -> u32 {
    DISTILL_SCHEMA_VERSION
}

/// Ranked candidate API endpoint considered during distillation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DistillCandidate {
    pub url: String,
    pub method: String,
    pub score: f64,
    pub overlap_tokens: usize,
    pub coverage_ratio: f64,
    pub is_graphql: bool,
    pub redacted_secrets_count: usize,
    pub endpoint: DistilledEndpoint,
}

/// Output of [`distill_from_exchanges`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DistillResult {
    pub playbook: DistilledPlaybook,
    pub candidates: Vec<DistillCandidate>,
    pub total_exchanges: usize,
    pub considered_json_exchanges: usize,
    pub redacted_secrets_count: usize,
}

/// Result of replaying a [`DistilledPlaybook`] over pure HTTP/2 (Rung 0).
#[derive(Debug, Clone)]
pub struct DistillReplayOutput {
    pub playbook_id: String,
    pub endpoint_url: String,
    pub elapsed_ms: u64,
    pub text_chars: usize,
    pub response: FetchResponse,
}

/// Errors produced by distillation, store I/O, or Rung 0 replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DistillError {
    NoCandidate { reason: String },
    InvalidUrl { message: String },
    Io { path: String, message: String },
    InvalidFormat { message: String },
    ReplayAuthFailed { status: u16, url: String },
    ReplayHttpError { status: u16, url: String },
    ReplayTransport { message: String },
    ReplaySchemaDrift { reason: String },
    ReplayEmpty { reason: String },
}

impl fmt::Display for DistillError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoCandidate { reason } => write!(f, "no distillable JSON API found: {reason}"),
            Self::InvalidUrl { message } => write!(f, "invalid URL: {message}"),
            Self::Io { path, message } => {
                write!(f, "distill store I/O error at '{path}': {message}")
            }
            Self::InvalidFormat { message } => {
                write!(f, "invalid distilled playbook format: {message}")
            }
            Self::ReplayAuthFailed { status, url } => {
                write!(
                    f,
                    "distilled API auth/block failure HTTP {status} for {url}"
                )
            }
            Self::ReplayHttpError { status, url } => {
                write!(f, "distilled API HTTP {status} for {url}")
            }
            Self::ReplayTransport { message } => {
                write!(f, "distilled API transport error: {message}")
            }
            Self::ReplaySchemaDrift { reason } => {
                write!(f, "distilled API schema drift detected: {reason}")
            }
            Self::ReplayEmpty { reason } => {
                write!(f, "distilled API returned empty content: {reason}")
            }
        }
    }
}

impl std::error::Error for DistillError {}

impl DistilledPlaybook {
    pub fn to_json_pretty(&self) -> Result<String, DistillError> {
        serde_json::to_string_pretty(self).map_err(|e| DistillError::InvalidFormat {
            message: e.to_string(),
        })
    }

    pub fn from_json_str(raw: &str) -> Result<Self, DistillError> {
        serde_json::from_str(raw).map_err(|e| DistillError::InvalidFormat {
            message: e.to_string(),
        })
    }

    pub fn to_toml_string(&self) -> Result<String, DistillError> {
        toml::to_string_pretty(self).map_err(|e| DistillError::InvalidFormat {
            message: e.to_string(),
        })
    }

    pub fn from_toml_str(raw: &str) -> Result<Self, DistillError> {
        toml::from_str(raw).map_err(|e| DistillError::InvalidFormat {
            message: e.to_string(),
        })
    }

    pub fn save_to_file(&self, path: &Path) -> Result<(), DistillError> {
        let is_toml = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"));
        let serialized = if is_toml {
            self.to_toml_string()?
        } else {
            self.to_json_pretty()?
        };
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| DistillError::Io {
                path: parent.display().to_string(),
                message: e.to_string(),
            })?;
        }
        std::fs::write(path, serialized).map_err(|e| DistillError::Io {
            path: path.display().to_string(),
            message: e.to_string(),
        })
    }

    pub fn load_from_file(path: &Path) -> Result<Self, DistillError> {
        let content = std::fs::read_to_string(path).map_err(|e| DistillError::Io {
            path: path.display().to_string(),
            message: e.to_string(),
        })?;
        let is_toml = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"));
        let pb = if is_toml {
            Self::from_toml_str(&content)?
        } else {
            Self::from_json_str(&content).or_else(|_| Self::from_toml_str(&content))?
        };
        if pb.schema_version != DISTILL_SCHEMA_VERSION {
            return Err(DistillError::InvalidFormat {
                message: format!(
                    "unsupported distilled playbook schema_version {}",
                    pb.schema_version
                ),
            });
        }
        Ok(pb)
    }

    /// Check if this playbook matches a target page URL (host + path pattern).
    pub fn matches_page_url(&self, page_url: &str) -> bool {
        let Ok(parsed) = Url::parse(page_url) else {
            return false;
        };
        let Some(host) = parsed.host_str() else {
            return false;
        };
        if !host.eq_ignore_ascii_case(&self.host) {
            return false;
        }
        match_path_pattern(&self.page_path_pattern, parsed.path()).is_some()
    }

    /// Resolve the concrete API endpoint URL for a given page URL, substituting
    /// any `{segN}` placeholders captured from the page path and attaching
    /// minimized query parameters.
    pub fn resolve_endpoint_url(&self, page_url: &str) -> Result<String, DistillError> {
        let parsed_page = Url::parse(page_url).map_err(|e| DistillError::InvalidUrl {
            message: e.to_string(),
        })?;
        let captures =
            match_path_pattern(&self.page_path_pattern, parsed_page.path()).unwrap_or_default();
        let mut resolved = self.endpoint.url_template.clone();
        for (key, value) in &captures {
            resolved = resolved.replace(&format!("{{{key}}}"), value);
        }
        let mut api_url = Url::parse(&resolved).map_err(|e| DistillError::InvalidUrl {
            message: e.to_string(),
        })?;
        if !matches!(api_url.scheme(), "http" | "https") {
            return Err(DistillError::InvalidUrl {
                message: format!(
                    "unsupported distilled endpoint scheme: {}",
                    api_url.scheme()
                ),
            });
        }
        if !self.endpoint.query_params.is_empty() {
            let mut pairs = api_url.query_pairs_mut();
            pairs.clear();
            for (k, v) in &self.endpoint.query_params {
                let mut val = v.clone();
                for (ck, cv) in &captures {
                    val = val.replace(&format!("{{{ck}}}"), cv);
                }
                pairs.append_pair(k, &val);
            }
        }
        Ok(api_url.to_string())
    }
}

/// Persistent directory-backed store for distilled API playbooks.
#[derive(Debug, Clone)]
pub struct DistillStore {
    dir: PathBuf,
}

impl DistillStore {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// Resolve the default store directory (`$RUSTSCRAPLING_DISTILL_DIR`, or
    /// `$XDG_CONFIG_HOME/rustscrapling/distilled`, or `~/.config/rustscrapling/distilled`).
    pub fn default_dir() -> PathBuf {
        if let Ok(env_dir) = std::env::var(DISTILL_DIR_ENV) {
            let trimmed = env_dir.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            let trimmed = xdg.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed)
                    .join("rustscrapling")
                    .join("distilled");
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home)
                .join(".config")
                .join("rustscrapling")
                .join("distilled");
        }
        std::env::temp_dir().join("rustscrapling-distilled")
    }

    pub fn open_default() -> Self {
        Self::new(Self::default_dir())
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn playbook_path(&self, id: &str) -> PathBuf {
        let safe_id: String = id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        self.dir.join(format!("{safe_id}.json"))
    }

    /// Save (or overwrite) a playbook in the store.
    pub fn save(&self, playbook: &DistilledPlaybook) -> Result<PathBuf, DistillError> {
        let path = self.playbook_path(&playbook.id);
        playbook.save_to_file(&path)?;
        Ok(path)
    }

    /// List all valid playbooks in the store, sorted by ID.
    pub fn list(&self) -> Result<Vec<DistilledPlaybook>, DistillError> {
        if !self.dir.exists() {
            return Ok(Vec::new());
        }
        let entries = std::fs::read_dir(&self.dir).map_err(|e| DistillError::Io {
            path: self.dir.display().to_string(),
            message: e.to_string(),
        })?;
        let mut playbooks = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if ext != "json" && ext != "toml" {
                continue;
            }
            if let Ok(pb) = DistilledPlaybook::load_from_file(&path) {
                playbooks.push(pb);
            }
        }
        playbooks.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(playbooks)
    }

    /// Find the best active (non-stale) playbook matching a page URL.
    pub fn find_active_for_url(&self, page_url: &str) -> Option<DistilledPlaybook> {
        let playbooks = self.list().ok()?;
        playbooks
            .into_iter()
            .filter(|pb| !pb.stale && pb.matches_page_url(page_url))
            .max_by(|a, b| {
                // Prefer more specific path patterns, then higher score.
                a.page_path_pattern
                    .len()
                    .cmp(&b.page_path_pattern.len())
                    .then_with(|| {
                        a.score
                            .partial_cmp(&b.score)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
            })
    }

    /// Look up a playbook by exact ID or host.
    pub fn get(&self, id_or_host: &str) -> Result<Option<DistilledPlaybook>, DistillError> {
        let playbooks = self.list()?;
        if let Some(exact) = playbooks.iter().find(|p| p.id == id_or_host) {
            return Ok(Some(exact.clone()));
        }
        Ok(playbooks
            .into_iter()
            .find(|p| p.host.eq_ignore_ascii_case(id_or_host)))
    }

    /// Remove a playbook by exact ID or host. Returns `true` if deleted.
    pub fn remove(&self, id_or_host: &str) -> Result<bool, DistillError> {
        let Some(pb) = self.get(id_or_host)? else {
            return Ok(false);
        };
        let json_path = self.playbook_path(&pb.id);
        let toml_path = json_path.with_extension("toml");
        let mut removed = false;
        for p in [json_path, toml_path] {
            if p.exists() {
                std::fs::remove_file(&p).map_err(|e| DistillError::Io {
                    path: p.display().to_string(),
                    message: e.to_string(),
                })?;
                removed = true;
            }
        }
        Ok(removed)
    }

    /// Record a successful Rung 0 replay.
    pub fn record_success(&self, id: &str) -> Result<(), DistillError> {
        let Some(mut pb) = self.get(id)? else {
            return Ok(());
        };
        pb.consecutive_failures = 0;
        pb.stale = false;
        pb.last_failure_reason = None;
        pb.last_success_epoch_s = now_epoch_s();
        self.save(&pb)?;
        Ok(())
    }

    /// Record a Rung 0 replay failure and mark the playbook stale when the
    /// failure threshold is reached so subsequent calls fall back cleanly.
    pub fn record_failure(&self, id: &str, reason: &str) -> Result<(), DistillError> {
        let Some(mut pb) = self.get(id)? else {
            return Ok(());
        };
        pb.consecutive_failures = pb.consecutive_failures.saturating_add(1);
        pb.last_failure_reason = Some(redact_secrets_in_text(reason));
        if pb.consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
            pb.stale = true;
        }
        self.save(&pb)?;
        Ok(())
    }

    /// Self-heal a broken or stale playbook using newly captured browser
    /// exchanges and rendered DOM text, replacing the stored entry with a fresh
    /// active playbook.
    pub fn self_heal_from_exchanges(
        &self,
        page_url: &str,
        rendered_text: &str,
        exchanges: &[CapturedExchange],
        options: &DistillOptions,
    ) -> Result<DistillResult, DistillError> {
        let mut result = distill_from_exchanges(page_url, rendered_text, exchanges, options)?;
        // Preserve existing playbook ID if one already existed for this page pattern.
        if let Ok(existing) = self.list() {
            if let Some(prev) = existing.iter().find(|p| {
                p.host.eq_ignore_ascii_case(&result.playbook.host) && p.matches_page_url(page_url)
            }) {
                result.playbook.id = prev.id.clone();
            }
        }
        result.playbook.stale = false;
        result.playbook.consecutive_failures = 0;
        result.playbook.last_failure_reason = None;
        self.save(&result.playbook)?;
        Ok(result)
    }
}

/// Distill the primary backing JSON API endpoint from a page's rendered text
/// and captured XHR / Fetch / GraphQL exchanges.
pub fn distill_from_exchanges(
    page_url: &str,
    rendered_text: &str,
    exchanges: &[CapturedExchange],
    options: &DistillOptions,
) -> Result<DistillResult, DistillError> {
    let parsed_page = Url::parse(page_url).map_err(|e| DistillError::InvalidUrl {
        message: e.to_string(),
    })?;
    let page_host = parsed_page
        .host_str()
        .ok_or_else(|| DistillError::InvalidUrl {
            message: "page URL missing host".into(),
        })?
        .to_ascii_lowercase();

    let focus_text = options
        .selector_text
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| options.query.as_deref().filter(|s| !s.trim().is_empty()))
        .unwrap_or(rendered_text);
    let target_tokens = extract_tokens(focus_text);
    if target_tokens.is_empty() {
        return Err(DistillError::NoCandidate {
            reason: "rendered DOM / focus text contained no indexable tokens".into(),
        });
    }

    let mut candidates = Vec::new();
    let mut considered_json = 0usize;
    let mut total_redacted = 0usize;
    let mut json_tokens: HashSet<String> = HashSet::with_capacity(256);
    let mut path_buf = String::with_capacity(64);
    let mut ascii_buf = String::with_capacity(32);
    let mut cjk_buf = String::with_capacity(16);

    for ex in exchanges {
        if !is_candidate_exchange(ex) {
            continue;
        }
        let Some(body) = ex.response_body.as_deref() else {
            continue;
        };
        let Ok(json_val) = serde_json::from_str::<Value>(body) else {
            continue;
        };
        if is_trivial_json(&json_val) {
            continue;
        }
        considered_json += 1;

        json_tokens.clear();
        path_buf.clear();
        path_buf.push('$');
        let mut scan = JsonTokenScan {
            target_tokens: &target_tokens,
            json_tokens: &mut json_tokens,
            matched_paths: Vec::new(),
            overlap: 0,
            string_count: 0,
            total_text_len: 0,
            ascii_buf: &mut ascii_buf,
            cjk_buf: &mut cjk_buf,
        };
        scan_json_strings(&json_val, &mut path_buf, &mut scan, 0);
        if scan.string_count == 0 || scan.overlap == 0 {
            continue;
        }

        let overlap = scan.overlap;
        let matched_paths = scan.matched_paths;
        let total_text_len = scan.total_text_len;
        let coverage = overlap as f64 / target_tokens.len().max(1) as f64;
        let precision = overlap as f64 / json_tokens.len().max(1) as f64;
        let f1 = if coverage + precision > 0.0 {
            2.0 * coverage * precision / (coverage + precision)
        } else {
            0.0
        };

        let is_graphql = is_graphql_exchange(ex);
        let api_path_bonus = if is_graphql
            || ex.url.contains("/api/")
            || ex.url.contains("/v1/")
            || ex.url.contains("/v2/")
            || ex.url.ends_with(".json")
        {
            0.08
        } else {
            0.0
        };
        let rich_text_bonus = if total_text_len >= 120 { 0.07 } else { 0.0 };
        let score = (coverage * 0.65 + f1 * 0.35 + api_path_bonus + rich_text_bonus).min(1.0);

        let (endpoint, redacted_count, _) =
            build_distilled_endpoint(&parsed_page, ex, &json_val, matched_paths, is_graphql)?;
        total_redacted += redacted_count;

        let redacted_url = redact_url_for_display(&ex.url);
        candidates.push(DistillCandidate {
            url: redacted_url,
            method: ex.method.to_ascii_uppercase(),
            score,
            overlap_tokens: overlap,
            coverage_ratio: coverage,
            is_graphql,
            redacted_secrets_count: redacted_count,
            endpoint,
        });
    }

    candidates.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.overlap_tokens.cmp(&a.overlap_tokens))
    });

    let Some(best) = candidates.first().cloned() else {
        return Err(DistillError::NoCandidate {
            reason: format!(
                "checked {} exchanges ({} JSON) with zero overlapping content tokens",
                exchanges.len(),
                considered_json
            ),
        });
    };

    if best.score < options.min_score {
        return Err(DistillError::NoCandidate {
            reason: format!(
                "top candidate '{}' scored {:.3} below threshold {:.3}",
                best.url, best.score, options.min_score
            ),
        });
    }

    // Re-derive the page path pattern aligned with the winning endpoint template.
    let best_exchange = exchanges.iter().find(|ex| {
        redact_url_for_display(&ex.url) == best.url && ex.method.eq_ignore_ascii_case(&best.method)
    });
    let page_path_pattern = best_exchange
        .and_then(|ex| Url::parse(&ex.url).ok())
        .map(|api_url| infer_page_path_pattern(&parsed_page, &api_url).0)
        .unwrap_or_else(|| normalize_static_path_pattern(parsed_page.path()));

    let id = build_playbook_id(&page_host, &page_path_pattern);
    let now = now_epoch_s();
    let playbook = DistilledPlaybook {
        schema_version: DISTILL_SCHEMA_VERSION,
        id,
        host: page_host,
        page_path_pattern,
        source_page_url: redact_url_for_display(page_url),
        endpoint: best.endpoint.clone(),
        score: best.score,
        redacted_secrets_count: best.redacted_secrets_count,
        consecutive_failures: 0,
        stale: false,
        created_at_epoch_s: now,
        last_success_epoch_s: now,
        last_failure_reason: None,
    };

    candidates.truncate(options.max_candidates.max(1));

    Ok(DistillResult {
        playbook,
        candidates,
        total_exchanges: exchanges.len(),
        considered_json_exchanges: considered_json,
        redacted_secrets_count: total_redacted,
    })
}

/// Replay a [`DistilledPlaybook`] over pure HTTP/2 (Ladder Rung 0) without
/// launching a browser. Validates HTTP status, JSON syntax, expected root
/// schema keys, and non-empty extracted text.
pub async fn execute_distilled_playbook(
    http: &HttpClient,
    rate_limiter: &HostRateController,
    playbook: &DistilledPlaybook,
    page_url: &str,
    extra_headers: &BTreeMap<String, String>,
) -> Result<DistillReplayOutput, DistillError> {
    execute_distilled_playbook_with_clearances(
        http,
        rate_limiter,
        None,
        playbook,
        page_url,
        extra_headers,
    )
    .await
}

pub(crate) async fn execute_distilled_playbook_with_clearances(
    http: &HttpClient,
    rate_limiter: &HostRateController,
    clearances: Option<&std::sync::Mutex<ClearanceStore>>,
    playbook: &DistilledPlaybook,
    page_url: &str,
    extra_headers: &BTreeMap<String, String>,
) -> Result<DistillReplayOutput, DistillError> {
    let started = Instant::now();
    let endpoint_url = playbook.resolve_endpoint_url(page_url)?;
    let parsed_endpoint = Url::parse(&endpoint_url).map_err(|e| DistillError::InvalidUrl {
        message: e.to_string(),
    })?;
    let endpoint_host = parsed_endpoint
        .host_str()
        .ok_or_else(|| DistillError::InvalidUrl {
            message: "endpoint URL missing host".into(),
        })?
        .to_ascii_lowercase();

    let mut request = HttpRequest::new(&playbook.endpoint.method, &endpoint_url);
    for (k, v) in &playbook.endpoint.headers {
        request = request.header(k, v);
    }
    if !playbook
        .endpoint
        .headers
        .keys()
        .any(|k| k.eq_ignore_ascii_case("accept"))
    {
        request = request.header("accept", "application/json, text/plain, */*");
    }
    for (k, v) in extra_headers {
        if !is_sensitive_header_name(k)
            && !playbook
                .endpoint
                .headers
                .keys()
                .any(|existing| existing.eq_ignore_ascii_case(k))
        {
            request = request.header(k, v);
        }
    }
    if let Some(body) = &playbook.endpoint.request_body {
        request = request.body(body.as_bytes().to_vec());
    }
    // Reuse cached clearance cookie (e.g. cf_clearance) if present for this host.
    if let Some(store_mutex) = clearances {
        if let Ok(mut store) = store_mutex.lock() {
            if let Some((prepared, _, _)) = store.prepare(&request) {
                request = prepared;
            }
        }
    }

    let deadline = Instant::now() + http.options().timeout;
    let _permit = rate_limiter.acquire(&endpoint_host, deadline).await;
    let resp = http
        .request(request)
        .await
        .map_err(|e| DistillError::ReplayTransport { message: e.message })?;

    if matches!(resp.status, 401 | 403 | 429) {
        return Err(DistillError::ReplayAuthFailed {
            status: resp.status,
            url: redact_url_for_display(&endpoint_url),
        });
    }
    if !(200..300).contains(&resp.status) {
        return Err(DistillError::ReplayHttpError {
            status: resp.status,
            url: redact_url_for_display(&endpoint_url),
        });
    }

    let json_val: Value =
        serde_json::from_slice(&resp.body).map_err(|e| DistillError::ReplaySchemaDrift {
            reason: format!("response is not valid JSON: {e}"),
        })?;

    validate_json_schema(&playbook.endpoint, &json_val)?;

    let (html_doc, text_chars) = render_json_as_html(&playbook.id, &endpoint_url, &json_val);
    if text_chars == 0 {
        return Err(DistillError::ReplayEmpty {
            reason: "distilled JSON contained zero extractable text".into(),
        });
    }

    let elapsed_ms = started.elapsed().as_millis() as u64;
    let mut headers = resp.headers.clone();
    headers.retain(|(k, _)| !k.eq_ignore_ascii_case("content-type"));
    headers.push((
        "content-type".to_owned(),
        "text/html; charset=utf-8".to_owned(),
    ));

    let mut fetch_response = FetchResponse::new(
        resp.status,
        page_url.to_owned(),
        headers,
        html_doc.into_bytes(),
        FetchTier::Http,
    );
    fetch_response.protocol = Some(format!("{} (distilled_api)", resp.http_version));
    fetch_response.source = Some(ResponseSource {
        url: redact_url_for_display(&endpoint_url),
        via: "distilled_api".to_owned(),
        alternate_id: Some(playbook.id.clone()),
    });

    Ok(DistillReplayOutput {
        playbook_id: playbook.id.clone(),
        endpoint_url: redact_url_for_display(&endpoint_url),
        elapsed_ms,
        text_chars,
        response: fetch_response,
    })
}

fn validate_json_schema(endpoint: &DistilledEndpoint, value: &Value) -> Result<(), DistillError> {
    if endpoint.expects_array_root {
        let Some(arr) = value.as_array() else {
            return Err(DistillError::ReplaySchemaDrift {
                reason: "expected JSON array root, got non-array".into(),
            });
        };
        if arr.is_empty() {
            return Err(DistillError::ReplayEmpty {
                reason: "expected non-empty JSON array root".into(),
            });
        }
        return Ok(());
    }
    if !endpoint.expected_root_keys.is_empty() {
        let Some(obj) = value.as_object() else {
            return Err(DistillError::ReplaySchemaDrift {
                reason: "expected JSON object root, got non-object".into(),
            });
        };
        let missing: Vec<&str> = endpoint
            .expected_root_keys
            .iter()
            .filter(|k| !obj.contains_key(k.as_str()))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            return Err(DistillError::ReplaySchemaDrift {
                reason: format!("missing expected root JSON keys: {}", missing.join(", ")),
            });
        }
    }
    Ok(())
}

fn is_candidate_exchange(ex: &CapturedExchange) -> bool {
    if let Some(status) = ex.status {
        if !(200..300).contains(&status) {
            return false;
        }
    }
    if !ex.method.eq_ignore_ascii_case("GET") && !ex.method.eq_ignore_ascii_case("POST") {
        return false;
    }
    let Ok(parsed) = Url::parse(&ex.url) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    if let Some(host) = parsed.host_str() {
        let host_bytes = host.as_bytes();
        if TELEMETRY_HOST_SUFFIXES.iter().any(|suffix| {
            host.eq_ignore_ascii_case(suffix)
                || (host_bytes.len() > suffix.len()
                    && host_bytes[host_bytes.len() - suffix.len() - 1] == b'.'
                    && crate::util::ends_with_ascii_ci(host_bytes, suffix.as_bytes()))
        }) {
            return false;
        }
    }
    if let Some(rt) = ex.resource_type.as_deref() {
        if !rt.is_empty()
            && !rt.eq_ignore_ascii_case("xhr")
            && !rt.eq_ignore_ascii_case("fetch")
            && !rt.eq_ignore_ascii_case("other")
        {
            return false;
        }
    }
    if let Some(mime) = ex.mime_type.as_deref() {
        let mime_bytes = mime.as_bytes();
        if !crate::util::contains_ascii_ci(mime_bytes, b"json")
            && !crate::util::contains_ascii_ci(mime_bytes, b"graphql")
            && !crate::util::contains_ascii_ci(mime_bytes, b"text/plain")
        {
            return false;
        }
    }
    ex.response_body
        .as_deref()
        .is_some_and(|b| b.trim_start().starts_with('{') || b.trim_start().starts_with('['))
}

fn is_graphql_exchange(ex: &CapturedExchange) -> bool {
    let url_bytes = ex.url.as_bytes();
    if crate::util::contains_ascii_ci(url_bytes, b"graphql")
        || crate::util::contains_ascii_ci(url_bytes, b"/gql")
    {
        return true;
    }
    ex.request_body
        .as_deref()
        .is_some_and(|b| b.contains("\"query\"") || b.contains("\"operationName\""))
}

fn is_trivial_json(val: &Value) -> bool {
    match val {
        Value::Null | Value::Bool(_) | Value::Number(_) => true,
        Value::String(s) => s.trim().is_empty(),
        Value::Array(arr) => arr.is_empty(),
        Value::Object(map) => map.is_empty(),
    }
}

fn build_distilled_endpoint(
    parsed_page: &Url,
    ex: &CapturedExchange,
    json_val: &Value,
    content_paths: Vec<String>,
    is_graphql: bool,
) -> Result<(DistilledEndpoint, usize, String), DistillError> {
    let api_url = Url::parse(&ex.url).map_err(|e| DistillError::InvalidUrl {
        message: e.to_string(),
    })?;
    let (page_pattern, url_template, seg_map) = infer_page_path_pattern(parsed_page, &api_url);

    let mut redacted_count = 0usize;

    // 1. Minimize & sanitize query parameters.
    let mut query_params = BTreeMap::new();
    for (k, v) in api_url.query_pairs() {
        let kl = k.to_ascii_lowercase();
        if is_sensitive_query_param(&kl, &v) {
            redacted_count += 1;
            continue;
        }
        if TRACKING_QUERY_KEYS.contains(&kl.as_str()) {
            continue;
        }
        let mut templated_val = v.into_owned();
        for (seg_val, placeholder) in &seg_map {
            if templated_val == *seg_val {
                templated_val = placeholder.clone();
            }
        }
        query_params.insert(k.into_owned(), templated_val);
    }

    // 2. Minimize & sanitize request headers (zero credentials persisted).
    let mut headers = BTreeMap::new();
    let mut requires_clearance = false;
    let mut required_cookie_names: BTreeSet<String> = BTreeSet::new();

    for cookie_name in &ex.cookie_names {
        let trimmed = cookie_name.trim();
        if trimmed.eq_ignore_ascii_case("cf_clearance") {
            requires_clearance = true;
        }
        if !trimmed.is_empty() && !is_sensitive_header_name(trimmed) {
            required_cookie_names.insert(trimmed.to_owned());
        }
    }

    for (k, v) in &ex.request_headers {
        let kl = k.to_ascii_lowercase();
        if kl == "cookie" {
            redacted_count += 1;
            for part in v.split(';') {
                if let Some((name, _)) = part.split_once('=') {
                    let n = name.trim();
                    if n.eq_ignore_ascii_case("cf_clearance") {
                        requires_clearance = true;
                    }
                }
            }
            continue;
        }
        if is_sensitive_header_name(&kl) || looks_like_secret_value(v) {
            redacted_count += 1;
            continue;
        }
        if ALLOWED_REPLAY_HEADERS.contains(&kl.as_str()) {
            headers.insert(kl, v.clone());
        }
    }

    // 3. Sanitize optional request body (GraphQL / POST JSON).
    let request_body = if ex.method.eq_ignore_ascii_case("POST") {
        ex.request_body.as_deref().map(|raw| {
            let (clean, count) = sanitize_request_body(raw);
            redacted_count += count;
            clean
        })
    } else {
        None
    };

    // 4. Record expected root JSON structure for drift detection.
    let (expects_array_root, expected_root_keys) = match json_val {
        Value::Array(_) => (true, Vec::new()),
        Value::Object(map) => {
            let mut keys: Vec<String> = map.keys().take(6).cloned().collect();
            keys.sort();
            (false, keys)
        }
        _ => (false, Vec::new()),
    };

    Ok((
        DistilledEndpoint {
            method: ex.method.to_ascii_uppercase(),
            url_template,
            query_params,
            headers,
            request_body,
            expected_root_keys,
            expects_array_root,
            content_paths,
            requires_clearance,
            required_cookie_names: required_cookie_names.into_iter().collect(),
            is_graphql,
        },
        redacted_count,
        page_pattern,
    ))
}

fn infer_page_path_pattern(
    page_url: &Url,
    api_url: &Url,
) -> (String, String, Vec<(String, String)>) {
    let page_segs: Vec<&str> = page_url
        .path()
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let api_segs: Vec<&str> = api_url
        .path()
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let api_query_vals: Vec<String> = api_url.query_pairs().map(|(_, v)| v.into_owned()).collect();

    let mut page_pattern_parts = Vec::with_capacity(page_segs.len());
    let mut seg_map: Vec<(String, String)> = Vec::new();

    for (idx, seg) in page_segs.iter().enumerate() {
        let is_dynamic_candidate = seg.len() >= 2
            && (seg.chars().all(|c| c.is_ascii_digit())
                || seg.contains('-')
                || seg.chars().any(|c| c.is_ascii_digit()));
        let appears_in_api =
            api_segs.iter().any(|a| a == seg) || api_query_vals.iter().any(|v| v == seg);
        if is_dynamic_candidate && appears_in_api {
            let placeholder = format!("{{seg{idx}}}");
            page_pattern_parts.push(placeholder.clone());
            seg_map.push(((*seg).to_owned(), placeholder));
        } else {
            page_pattern_parts.push((*seg).to_owned());
        }
    }

    let page_pattern = if page_pattern_parts.is_empty() {
        "/".to_owned()
    } else {
        format!("/{}", page_pattern_parts.join("/"))
    };

    let mut api_base = api_url.clone();
    api_base.set_query(None);
    api_base.set_fragment(None);
    let _ = api_base.set_username("");
    let _ = api_base.set_password(None);

    let api_path_parts: Vec<String> = api_segs
        .iter()
        .map(|seg| {
            seg_map
                .iter()
                .find(|(raw, _)| raw == seg)
                .map(|(_, ph)| ph.clone())
                .unwrap_or_else(|| (*seg).to_owned())
        })
        .collect();
    let templated_api_path = if api_path_parts.is_empty() {
        "/".to_owned()
    } else {
        format!("/{}", api_path_parts.join("/"))
    };

    let origin = api_base.origin().ascii_serialization();
    let url_template = format!("{origin}{templated_api_path}");
    (page_pattern, url_template, seg_map)
}

fn normalize_static_path_pattern(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn match_path_pattern(pattern: &str, actual_path: &str) -> Option<BTreeMap<String, String>> {
    let pat_segs: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let act_segs: Vec<&str> = actual_path.split('/').filter(|s| !s.is_empty()).collect();
    if pat_segs.len() != act_segs.len() {
        return None;
    }
    let mut captures = BTreeMap::new();
    for (p, a) in pat_segs.iter().zip(act_segs.iter()) {
        if p.starts_with('{') && p.ends_with('}') && p.len() > 2 {
            let key = &p[1..p.len() - 1];
            captures.insert(key.to_owned(), (*a).to_owned());
        } else if p != a {
            return None;
        }
    }
    Some(captures)
}

fn build_playbook_id(host: &str, page_path_pattern: &str) -> String {
    let host_part: String = host
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let path_part: String = page_path_pattern
        .trim_matches('/')
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let path_clean = path_part.trim_matches('-');
    if path_clean.is_empty() {
        format!("{host_part}--root")
    } else {
        format!("{host_part}--{path_clean}")
    }
}

use crate::util::{
    is_sensitive_header_name, looks_like_secret_value, redact_json_secrets, redact_secrets_in_text,
};

fn is_sensitive_query_param(key_lower: &str, value: &str) -> bool {
    crate::util::is_sensitive_query_param(key_lower) || looks_like_secret_value(value)
}

fn sanitize_request_body(raw: &str) -> (String, usize) {
    let Ok(mut val) = serde_json::from_str::<Value>(raw) else {
        return (raw.to_owned(), 0);
    };
    let mut count = 0usize;
    redact_json_secrets(&mut val, &mut count);
    let out = serde_json::to_string(&val).unwrap_or_else(|_| raw.to_owned());
    (out, count)
}

fn redact_url_for_display(raw: &str) -> String {
    let Ok(mut u) = Url::parse(raw) else {
        return raw.to_owned();
    };
    let _ = u.set_username("");
    let _ = u.set_password(None);
    let kept_query: Vec<(String, String)> = u
        .query_pairs()
        .filter(|(k, v)| !is_sensitive_query_param(&k.to_ascii_lowercase(), v))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept_query.is_empty() {
        u.set_query(None);
    } else {
        let mut pairs = u.query_pairs_mut();
        pairs.clear();
        for (k, v) in kept_query {
            pairs.append_pair(&k, &v);
        }
    }
    u.set_fragment(None);
    u.to_string()
}

struct JsonTokenScan<'a> {
    target_tokens: &'a HashSet<String>,
    json_tokens: &'a mut HashSet<String>,
    matched_paths: Vec<String>,
    overlap: usize,
    string_count: usize,
    total_text_len: usize,
    ascii_buf: &'a mut String,
    cjk_buf: &'a mut String,
}

fn scan_json_strings(
    val: &Value,
    path_buf: &mut String,
    scan: &mut JsonTokenScan<'_>,
    depth: usize,
) {
    if depth > 12 || scan.string_count >= 512 {
        return;
    }
    match val {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.len() >= 3
                && !trimmed.starts_with("http://")
                && !trimmed.starts_with("https://")
            {
                scan.string_count += 1;
                scan.total_text_len += trimmed.len();
                let mut path_hit = false;
                for_each_token(trimmed, scan.ascii_buf, scan.cjk_buf, |tok| {
                    let is_target = scan.target_tokens.contains(tok);
                    if is_target {
                        path_hit = true;
                    }
                    if !scan.json_tokens.contains(tok) {
                        scan.json_tokens.insert(tok.to_owned());
                        if is_target {
                            scan.overlap += 1;
                        }
                    }
                });
                if path_hit
                    && scan.matched_paths.len() < 8
                    && !scan.matched_paths.iter().any(|p| p == path_buf)
                {
                    scan.matched_paths.push(path_buf.clone());
                }
            }
        }
        Value::Array(arr) => {
            let base_len = path_buf.len();
            path_buf.push_str("[]");
            for item in arr.iter().take(64) {
                if scan.string_count >= 512 {
                    break;
                }
                scan_json_strings(item, path_buf, scan, depth + 1);
            }
            path_buf.truncate(base_len);
        }
        Value::Object(map) => {
            let base_len = path_buf.len();
            for (k, v) in map {
                if scan.string_count >= 512 {
                    break;
                }
                if is_sensitive_header_name(k) {
                    continue;
                }
                path_buf.push('.');
                path_buf.push_str(k);
                scan_json_strings(v, path_buf, scan, depth + 1);
                path_buf.truncate(base_len);
            }
        }
        _ => {}
    }
}

fn for_each_token(
    text: &str,
    ascii_buf: &mut String,
    cjk_buf: &mut String,
    mut emit: impl FnMut(&str),
) {
    ascii_buf.clear();
    cjk_buf.clear();
    let mut cjk_len = 0usize;

    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            if cjk_len >= 2 {
                emit(cjk_buf.as_str());
            }
            cjk_buf.clear();
            cjk_len = 0;
            ascii_buf.push(ch.to_ascii_lowercase());
        } else if crate::is_cjk_char(ch) {
            if ascii_buf.len() >= 3 {
                emit(ascii_buf.as_str());
            }
            ascii_buf.clear();
            cjk_buf.push(ch);
            cjk_len += 1;
            if cjk_len >= 4 {
                emit(cjk_buf.as_str());
                cjk_buf.clear();
                cjk_len = 0;
            }
        } else {
            if ascii_buf.len() >= 3 {
                emit(ascii_buf.as_str());
            }
            ascii_buf.clear();
            if cjk_len >= 2 {
                emit(cjk_buf.as_str());
            }
            cjk_buf.clear();
            cjk_len = 0;
        }
    }
    if ascii_buf.len() >= 3 {
        emit(ascii_buf.as_str());
    }
    if cjk_len >= 2 {
        emit(cjk_buf.as_str());
    }
}

fn extract_tokens(text: &str) -> HashSet<String> {
    let mut tokens = HashSet::with_capacity((text.len() / 16).clamp(16, 4096));
    let mut ascii_buf = String::with_capacity(32);
    let mut cjk_buf = String::with_capacity(16);
    for_each_token(text, &mut ascii_buf, &mut cjk_buf, |tok| {
        if !tokens.contains(tok) {
            tokens.insert(tok.to_owned());
        }
    });
    tokens
}

fn render_json_as_html(playbook_id: &str, endpoint_url: &str, val: &Value) -> (String, usize) {
    let mut html = String::with_capacity(4096);
    html.push_str("<!doctype html><html><head><meta charset=\"utf-8\"><title>");
    crate::util::push_html_escaped(&mut html, playbook_id);
    html.push_str("</title></head><body><main data-distilled-api=\"");
    crate::util::push_html_escaped(&mut html, &redact_url_for_display(endpoint_url));
    html.push_str("\">");
    let mut total_chars = 0usize;
    let mut section_count = 0usize;
    render_json_node(
        val,
        None,
        &mut html,
        &mut section_count,
        &mut total_chars,
        0,
    );
    html.push_str("</main></body></html>");
    (html, total_chars)
}

fn render_json_node(
    val: &Value,
    key: Option<&str>,
    out: &mut String,
    section_count: &mut usize,
    total_chars: &mut usize,
    depth: usize,
) {
    if depth > 10 || *section_count >= 400 {
        return;
    }
    match val {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return;
            }
            *total_chars += trimmed.chars().count();
            if *section_count > 0 {
                out.push('\n');
            }
            let is_heading = depth <= 3
                && key.is_some_and(|k| {
                    k.eq_ignore_ascii_case("title")
                        || k.eq_ignore_ascii_case("headline")
                        || k.eq_ignore_ascii_case("name")
                });
            if is_heading {
                out.push_str("<h2>");
                crate::util::push_html_escaped(out, trimmed);
                out.push_str("</h2>");
            } else {
                out.push_str("<p>");
                crate::util::push_html_escaped(out, trimmed);
                out.push_str("</p>");
            }
            *section_count += 1;
        }
        Value::Array(arr) => {
            for item in arr.iter().take(100) {
                if *section_count >= 400 {
                    break;
                }
                if item.is_object() {
                    if *section_count > 0 {
                        out.push('\n');
                    }
                    out.push_str("<article>");
                    *section_count += 1;
                    render_json_node(item, None, out, section_count, total_chars, depth + 1);
                    if *section_count < 400 {
                        out.push_str("\n</article>");
                        *section_count += 1;
                    }
                } else {
                    render_json_node(item, None, out, section_count, total_chars, depth + 1);
                }
            }
        }
        Value::Object(map) => {
            // Render title/name first if present for cleaner document structure.
            for preferred in [
                "title",
                "headline",
                "name",
                "summary",
                "description",
                "body",
                "content",
                "text",
            ] {
                if let Some(v) = map.get(preferred) {
                    render_json_node(
                        v,
                        Some(preferred),
                        out,
                        section_count,
                        total_chars,
                        depth + 1,
                    );
                }
            }
            for (k, v) in map {
                if matches!(
                    k.as_str(),
                    "title"
                        | "headline"
                        | "name"
                        | "summary"
                        | "description"
                        | "body"
                        | "content"
                        | "text"
                ) || is_sensitive_header_name(k)
                {
                    continue;
                }
                render_json_node(v, Some(k), out, section_count, total_chars, depth + 1);
            }
        }
        Value::Number(n) => {
            if let Some(k) = key {
                if *section_count > 0 {
                    out.push('\n');
                }
                let start_len = out.len();
                out.push_str("<p>");
                crate::util::push_html_escaped(out, k);
                out.push_str(": ");
                let _ = write!(out, "{n}");
                *total_chars += out[start_len + 3..].chars().count();
                out.push_str("</p>");
                *section_count += 1;
            }
        }
        _ => {}
    }
}

fn now_epoch_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distills_primary_json_api_and_strips_telemetry_and_secrets() {
        let dom_text =
            "RustScrapling Auto API Distiller accelerates dynamic SPA scraping over HTTP/2.";
        let exchanges = vec![
            CapturedExchange {
                url: "https://www.google-analytics.com/g/collect?v=2".into(),
                method: "POST".into(),
                status: Some(200),
                resource_type: Some("Fetch".into()),
                mime_type: Some("application/json".into()),
                response_body: Some(r#"{"ok":true}"#.into()),
                ..Default::default()
            },
            CapturedExchange {
                url: "https://spa.example.test/api/v1/articles/42?lang=en&utm_source=web&api_key=SUPER_SECRET_123".into(),
                method: "GET".into(),
                status: Some(200),
                resource_type: Some("Fetch".into()),
                mime_type: Some("application/json".into()),
                request_headers: BTreeMap::from([
                    ("Accept".into(), "application/json".into()),
                    ("Authorization".into(), "Bearer eyJhbGciOiJIUzI1NiJ9.secret".into()),
                    ("Cookie".into(), "cf_clearance=abc123; session_id=topsecret".into()),
                    ("X-Requested-With".into(), "XMLHttpRequest".into()),
                ]),
                response_body: Some(
                    r#"{"article":{"id":42,"title":"RustScrapling Auto API Distiller","body":"RustScrapling Auto API Distiller accelerates dynamic SPA scraping over HTTP/2."}}"#
                        .into(),
                ),
                ..Default::default()
            },
        ];

        let res = distill_from_exchanges(
            "https://spa.example.test/articles/42",
            dom_text,
            &exchanges,
            &DistillOptions::default(),
        )
        .expect("should distill primary API");

        let pb = &res.playbook;
        assert_eq!(pb.host, "spa.example.test");
        assert_eq!(pb.page_path_pattern, "/articles/{seg1}");
        assert_eq!(
            pb.endpoint.url_template,
            "https://spa.example.test/api/v1/articles/{seg1}"
        );
        assert_eq!(
            pb.endpoint.query_params.get("lang").map(String::as_str),
            Some("en")
        );
        assert!(!pb.endpoint.query_params.contains_key("utm_source"));
        assert!(!pb.endpoint.query_params.contains_key("api_key"));
        assert!(pb.endpoint.requires_clearance);
        assert!(pb.redacted_secrets_count >= 3);

        // Verify zero secret leakage in JSON and TOML outputs.
        let json_out = pb.to_json_pretty().unwrap();
        let toml_out = pb.to_toml_string().unwrap();
        for serialized in [&json_out, &toml_out] {
            assert!(!serialized.contains("SUPER_SECRET_123"));
            assert!(!serialized.contains("eyJhbGciOiJIUzI1NiJ9"));
            assert!(!serialized.contains("topsecret"));
            assert!(!serialized.contains("abc123"));
        }

        // Dynamic path resolution works for a different article ID.
        let resolved = pb
            .resolve_endpoint_url("https://spa.example.test/articles/99")
            .unwrap();
        assert_eq!(
            resolved,
            "https://spa.example.test/api/v1/articles/99?lang=en"
        );
    }

    #[test]
    fn playbook_roundtrips_json_and_toml_files() {
        let dir = std::env::temp_dir().join(format!("rscr_distill_unit_{}", std::process::id()));
        let store = DistillStore::new(dir.clone());
        let pb = DistilledPlaybook {
            schema_version: DISTILL_SCHEMA_VERSION,
            id: "spa-example-test--posts-seg1".into(),
            host: "spa.example.test".into(),
            page_path_pattern: "/posts/{seg1}".into(),
            source_page_url: "https://spa.example.test/posts/7".into(),
            endpoint: DistilledEndpoint {
                method: "GET".into(),
                url_template: "https://spa.example.test/api/posts/{seg1}".into(),
                query_params: BTreeMap::from([("format".into(), "full".into())]),
                headers: BTreeMap::from([("accept".into(), "application/json".into())]),
                request_body: None,
                expected_root_keys: vec!["data".into()],
                expects_array_root: false,
                content_paths: vec!["$.data.body".into()],
                requires_clearance: false,
                required_cookie_names: Vec::new(),
                is_graphql: false,
            },
            score: 0.88,
            redacted_secrets_count: 1,
            consecutive_failures: 0,
            stale: false,
            created_at_epoch_s: 1_700_000_000,
            last_success_epoch_s: 1_700_000_000,
            last_failure_reason: None,
        };
        let saved = store.save(&pb).unwrap();
        assert!(saved.exists());
        let loaded = store
            .find_active_for_url("https://spa.example.test/posts/99")
            .unwrap();
        assert_eq!(loaded.id, pb.id);

        let toml_path = dir.join("export.toml");
        pb.save_to_file(&toml_path).unwrap();
        let reloaded_toml = DistilledPlaybook::load_from_file(&toml_path).unwrap();
        assert_eq!(reloaded_toml, pb);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
