//! Mirror & Native Endpoint Router (Issue #303).
//!
//! Automatically routes URLs for login-gated or bot-protected platforms (X/Twitter,
//! Reddit, Hacker News, arXiv, GitHub, etc.) to login-free public mirrors and native
//! structured API endpoints without requiring user cookies or browser sessions.
//!
//! Key guarantees:
//! - Mirror endpoints, priorities, concurrency limits, and custom rules are data-driven
//!   and overridable via TOML configuration (`--mirror-config` / `RUSTSCRAPLING_MIRROR_CONFIG`).
//! - Per-mirror bounded concurrency (`Semaphore`) and AIMD host rate limiting (#302) prevent
//!   overloading third-party mirrors.
//! - Health-tracked automatic failover: consecutive failures or 429/5xx responses demote a
//!   mirror into a bounded cooldown window and advance to the next priority candidate.
//! - Structured JSON/Atom responses are rendered into clean semantic HTML so downstream
//!   extraction (`--md`, `--query`, `--outline`, JSON) works uniformly, with full provenance
//!   recorded in [`MirrorMetadata`].

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;
use rustscrapling_http::{HttpClient, HttpRequest};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Semaphore;
use url::Url;

use crate::rate_limit::HostRateController;
use crate::{FetchResponse, FetchTier};

/// Environment variable pointing to a TOML mirror router configuration file.
pub const MIRROR_CONFIG_ENV: &str = "RUSTSCRAPLING_MIRROR_CONFIG";

/// Environment variable overriding the `mailto` address sent to Crossref Polite
/// Pool and Wikimedia compliant User-Agent headers.
pub const POLITE_MAILTO_ENV: &str = "RUSTSCRAPLING_POLITE_MAILTO";

/// Default non-PII contact address used for Crossref Polite Pool and Wikimedia
/// User-Agent headers when [`POLITE_MAILTO_ENV`] is unset.
pub const DEFAULT_POLITE_MAILTO: &str = "polite@rustscrapling.dev";

const DEFAULT_MAX_CONCURRENT: usize = 2;
const DEFAULT_COOLDOWN_SECS: u64 = 120;
const DEFAULT_FAILURE_THRESHOLD: u32 = 2;
const DEFAULT_MAX_COMMENTS: usize = 40;
const DEFAULT_MAX_COMMENT_DEPTH: usize = 3;

/// Supported response formats returned by mirror / native API endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MirrorFormat {
    FxtwitterJson,
    SyndicationJson,
    OembedJson,
    RedditJson,
    HnAlgoliaJson,
    HnFirebaseJson,
    ArxivAtom,
    GithubJson,
    CrossrefJson,
    OpenAlexJson,
    WikipediaRestJson,
    AtomRss,
    Html,
    RawText,
    Json,
}

impl MirrorFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FxtwitterJson => "fxtwitter_json",
            Self::SyndicationJson => "syndication_json",
            Self::OembedJson => "oembed_json",
            Self::RedditJson => "reddit_json",
            Self::HnAlgoliaJson => "hn_algolia_json",
            Self::HnFirebaseJson => "hn_firebase_json",
            Self::ArxivAtom => "arxiv_atom",
            Self::GithubJson => "github_json",
            Self::CrossrefJson => "crossref_json",
            Self::OpenAlexJson => "openalex_json",
            Self::WikipediaRestJson => "wikipedia_rest_json",
            Self::AtomRss => "atom_rss",
            Self::Html => "html",
            Self::RawText => "raw_text",
            Self::Json => "json",
        }
    }

    fn default_accept_header(self) -> &'static str {
        match self {
            Self::FxtwitterJson
            | Self::SyndicationJson
            | Self::OembedJson
            | Self::RedditJson
            | Self::HnAlgoliaJson
            | Self::HnFirebaseJson
            | Self::GithubJson
            | Self::CrossrefJson
            | Self::OpenAlexJson
            | Self::WikipediaRestJson
            | Self::Json => "application/json",
            Self::ArxivAtom | Self::AtomRss => {
                "application/atom+xml, application/rss+xml, application/xml, text/xml"
            }
            Self::Html => "text/html,application/xhtml+xml",
            Self::RawText => "text/plain, text/markdown;q=0.9, */*;q=0.5",
        }
    }
}

/// One mirror/native endpoint rule in TOML or built-in defaults.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirrorRule {
    /// Unique identifier for this mirror route (e.g. `"fxtwitter"`, `"hn_algolia"`).
    /// Using an existing built-in `id` in TOML overrides that built-in rule.
    pub id: String,
    /// Platform group (`"x"`, `"reddit"`, `"hn"`, `"arxiv"`, `"github"`, or custom).
    pub platform: String,
    /// URL rewrite template supporting `{url}`, `{url_encoded}`, `{host}`, `{path}`,
    /// `{path_trimmed}`, `{query}`, `{user}`, `{id}`, `{owner}`, `{repo}`, `{ref}`,
    /// `{file_path}`, `{number}`, and numbered regex groups `{1}`, `{2}`, ...
    pub template: String,
    /// Expected payload format from the mirror endpoint.
    #[serde(default = "default_mirror_format")]
    pub format: MirrorFormat,
    /// Lower numbers are tried first.
    #[serde(default = "default_priority")]
    pub priority: u32,
    /// Set to `false` to disable a built-in or custom mirror without removing it.
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Maximum concurrent in-flight requests allowed for this mirror.
    #[serde(default)]
    pub max_concurrent: Option<usize>,
    /// Optional explicit hostnames (case-insensitive exact match). When empty,
    /// platform defaults apply.
    #[serde(default)]
    pub match_hosts: Vec<String>,
    /// Optional path regex (`^/...`) for custom URL matching. Named or numbered
    /// capture groups become template variables.
    #[serde(default)]
    pub match_path_regex: Option<String>,
    /// Optional sub-kind selector for multi-pattern platforms like GitHub
    /// (`"blob"`, `"repo"`, `"releases"`, `"issue"`).
    #[serde(default)]
    pub match_kind: Option<String>,
    /// Extra HTTP headers sent to the mirror endpoint.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

fn default_mirror_format() -> MirrorFormat {
    MirrorFormat::Html
}

fn default_priority() -> u32 {
    50
}

fn default_enabled() -> bool {
    true
}

/// Top-level TOML configuration for [`MirrorRouter`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirrorConfig {
    /// Default per-mirror concurrency cap when a rule omits `max_concurrent`.
    #[serde(default = "default_max_concurrent")]
    pub default_max_concurrent: usize,
    /// Cooldown duration in seconds after a mirror trips its failure threshold or hits 429.
    #[serde(default = "default_cooldown_secs")]
    pub cooldown_secs: u64,
    /// Consecutive failures required to demote a mirror into cooldown.
    #[serde(default = "default_failure_threshold")]
    pub failure_threshold: u32,
    /// When `true`, built-in mirror rules are omitted and only `[[mirrors]]` are active.
    #[serde(default)]
    pub replace_builtins: bool,
    /// User-defined mirror overrides and custom rules.
    #[serde(default)]
    pub mirrors: Vec<MirrorRule>,
}

fn default_max_concurrent() -> usize {
    DEFAULT_MAX_CONCURRENT
}

fn default_cooldown_secs() -> u64 {
    DEFAULT_COOLDOWN_SECS
}

fn default_failure_threshold() -> u32 {
    DEFAULT_FAILURE_THRESHOLD
}

impl Default for MirrorConfig {
    fn default() -> Self {
        Self {
            default_max_concurrent: DEFAULT_MAX_CONCURRENT,
            cooldown_secs: DEFAULT_COOLDOWN_SECS,
            failure_threshold: DEFAULT_FAILURE_THRESHOLD,
            replace_builtins: false,
            mirrors: Vec::new(),
        }
    }
}

impl MirrorConfig {
    /// Parse a TOML mirror configuration string.
    pub fn from_toml_str(raw: &str) -> Result<Self, String> {
        toml::from_str::<Self>(raw).map_err(|err| format!("invalid mirror config TOML: {err}"))
    }

    /// Load a TOML mirror configuration file from disk.
    pub fn from_toml_file(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|err| format!("failed to read mirror config '{}': {err}", path.display()))?;
        Self::from_toml_str(&raw)
    }
}

/// One mirror attempt recorded for provenance and failover transparency.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct MirrorAttempt {
    pub mirror_id: String,
    pub mirror_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    pub success: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Provenance metadata attached to a [`FetchResponse`] served via [`MirrorRouter`].
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct MirrorMetadata {
    pub mirror_id: String,
    pub platform: String,
    pub mirror_url: String,
    pub original_url: String,
    pub format: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attempts: Vec<MirrorAttempt>,
}

/// Resolved mirror candidate ready to fetch.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ResolvedMirrorCandidate {
    pub id: String,
    pub platform: String,
    pub mirror_url: String,
    pub format: MirrorFormat,
    pub priority: u32,
    pub headers: BTreeMap<String, String>,
}

/// Point-in-time health snapshot for a single mirror rule.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct MirrorHealthSnapshot {
    pub id: String,
    pub consecutive_failures: u32,
    pub in_cooldown: bool,
    pub total_successes: u64,
    pub total_failures: u64,
}

#[derive(Debug, Clone, Default)]
struct MirrorHealthState {
    consecutive_failures: u32,
    cooldown_until: Option<Instant>,
    last_failed_at: Option<Instant>,
    total_successes: u64,
    total_failures: u64,
}

#[derive(Debug)]
struct CompiledMirrorRule {
    rule: MirrorRule,
    path_regex: Option<Regex>,
    semaphore: Arc<Semaphore>,
}

/// Stateful mirror & native endpoint router with TOML overrides, per-mirror
/// concurrency caps, and health-tracked failover.
#[derive(Debug)]
pub struct MirrorRouter {
    rules: Vec<CompiledMirrorRule>,
    cooldown: Duration,
    failure_threshold: u32,
    health: Mutex<HashMap<String, MirrorHealthState>>,
}

impl Default for MirrorRouter {
    fn default() -> Self {
        Self::from_config(MirrorConfig::default()).expect("built-in mirror rules must compile")
    }
}

impl MirrorRouter {
    /// Build a router from a [`MirrorConfig`], merging TOML rules over built-in defaults
    /// unless `replace_builtins` is `true`.
    pub fn from_config(config: MirrorConfig) -> Result<Self, String> {
        let mut merged: Vec<MirrorRule> = if config.replace_builtins {
            Vec::new()
        } else {
            builtin_mirror_rules()
        };

        for override_rule in config.mirrors {
            if let Some(existing) = merged.iter_mut().find(|r| r.id == override_rule.id) {
                *existing = override_rule;
            } else {
                merged.push(override_rule);
            }
        }

        let default_cap = config.default_max_concurrent.max(1);
        let mut compiled = Vec::with_capacity(merged.len());
        for rule in merged {
            if !rule.enabled {
                continue;
            }
            let path_regex = match &rule.match_path_regex {
                Some(pat) if !pat.trim().is_empty() => {
                    Some(Regex::new(pat).map_err(|err| {
                        format!("invalid match_path_regex for '{}': {err}", rule.id)
                    })?)
                }
                _ => None,
            };
            let permits = rule.max_concurrent.unwrap_or(default_cap).max(1);
            compiled.push(CompiledMirrorRule {
                rule,
                path_regex,
                semaphore: Arc::new(Semaphore::new(permits)),
            });
        }
        compiled.sort_by(|a, b| {
            a.rule
                .priority
                .cmp(&b.rule.priority)
                .then_with(|| a.rule.id.cmp(&b.rule.id))
        });

        Ok(Self {
            rules: compiled,
            cooldown: Duration::from_secs(config.cooldown_secs),
            failure_threshold: config.failure_threshold.max(1),
            health: Mutex::new(HashMap::new()),
        })
    }

    /// Load a router from a TOML file on disk.
    pub fn from_toml_file(path: &Path) -> Result<Self, String> {
        let cfg = MirrorConfig::from_toml_file(path)?;
        Self::from_config(cfg)
    }

    /// Load a router from `RUSTSCRAPLING_MIRROR_CONFIG` if set, otherwise return `Ok(None)`.
    pub fn from_env() -> Result<Option<Self>, String> {
        let Ok(path_str) = std::env::var(MIRROR_CONFIG_ENV) else {
            return Ok(None);
        };
        let trimmed = path_str.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        Self::from_toml_file(Path::new(trimmed)).map(Some)
    }

    /// Return ordered mirror candidates for `raw_url` (without applying cooldown filtering).
    pub fn resolve_candidates(&self, raw_url: &str) -> Vec<ResolvedMirrorCandidate> {
        let Ok(parsed) = Url::parse(raw_url) else {
            return Vec::new();
        };
        if !matches!(parsed.scheme(), "http" | "https") {
            return Vec::new();
        }
        let Some(host) = parsed.host_str() else {
            return Vec::new();
        };
        let host_lower = host.to_ascii_lowercase();

        let mut out = Vec::new();
        for compiled in &self.rules {
            if let Some(vars) = match_rule(compiled, &parsed, &host_lower, raw_url) {
                let mirror_url = render_template(&compiled.rule.template, &vars);
                if mirror_url.is_empty() || mirror_url == raw_url {
                    continue;
                }
                if Url::parse(&mirror_url).is_err() {
                    continue;
                }
                out.push(ResolvedMirrorCandidate {
                    id: compiled.rule.id.clone(),
                    platform: compiled.rule.platform.clone(),
                    mirror_url,
                    format: compiled.rule.format,
                    priority: compiled.rule.priority,
                    headers: compiled.rule.headers.clone(),
                });
            }
        }
        out
    }

    /// Return candidates ordered with healthy mirrors first. If every candidate is
    /// currently in cooldown, returns the least-recently-failed candidate as a single
    /// recovery probe so routing can self-heal.
    pub fn ordered_candidates(&self, raw_url: &str) -> Vec<ResolvedMirrorCandidate> {
        let all = self.resolve_candidates(raw_url);
        if all.is_empty() {
            return all;
        }
        let now = Instant::now();
        let health = self.health.lock().unwrap_or_else(|e| e.into_inner());
        let mut healthy = Vec::new();
        let mut cooled: Vec<(Option<Instant>, ResolvedMirrorCandidate)> = Vec::new();
        for cand in all {
            let state = health.get(&cand.id);
            let in_cooldown = state
                .and_then(|s| s.cooldown_until)
                .is_some_and(|until| until > now);
            if in_cooldown {
                cooled.push((state.and_then(|s| s.last_failed_at), cand));
            } else {
                healthy.push(cand);
            }
        }
        if !healthy.is_empty() {
            return healthy;
        }
        // All candidates are in cooldown: probe the stalest failure once.
        cooled.sort_by_key(|(ts, _)| *ts);
        cooled
            .into_iter()
            .next()
            .map(|(_, cand)| vec![cand])
            .unwrap_or_default()
    }

    /// Record a successful fetch against mirror `id`.
    pub fn record_success(&self, id: &str) {
        let mut health = self.health.lock().unwrap_or_else(|e| e.into_inner());
        let entry = health.entry(id.to_owned()).or_default();
        entry.consecutive_failures = 0;
        entry.cooldown_until = None;
        entry.total_successes = entry.total_successes.saturating_add(1);
    }

    /// Record a failure against mirror `id`. Set `immediate_cooldown = true` for
    /// 429 / 5xx responses to demote the mirror immediately.
    pub fn record_failure(&self, id: &str, immediate_cooldown: bool) {
        let mut health = self.health.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let entry = health.entry(id.to_owned()).or_default();
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        entry.total_failures = entry.total_failures.saturating_add(1);
        entry.last_failed_at = Some(now);
        if immediate_cooldown || entry.consecutive_failures >= self.failure_threshold {
            entry.cooldown_until = Some(now + self.cooldown);
        }
    }

    /// Inspect current health snapshots for all configured mirrors.
    pub fn health_snapshots(&self) -> Vec<MirrorHealthSnapshot> {
        let now = Instant::now();
        let health = self.health.lock().unwrap_or_else(|e| e.into_inner());
        self.rules
            .iter()
            .map(|c| {
                let st = health.get(&c.rule.id);
                MirrorHealthSnapshot {
                    id: c.rule.id.clone(),
                    consecutive_failures: st.map_or(0, |s| s.consecutive_failures),
                    in_cooldown: st
                        .and_then(|s| s.cooldown_until)
                        .is_some_and(|until| until > now),
                    total_successes: st.map_or(0, |s| s.total_successes),
                    total_failures: st.map_or(0, |s| s.total_failures),
                }
            })
            .collect()
    }

    fn semaphore_for(&self, id: &str) -> Option<Arc<Semaphore>> {
        self.rules
            .iter()
            .find(|c| c.rule.id == id)
            .map(|c| Arc::clone(&c.semaphore))
    }

    /// Attempt to fetch `original_request` through matching mirror / native endpoints
    /// in priority order. Returns `Some(FetchResponse)` on first usable response, or
    /// `None` if no mirror matches or all candidates fail (allowing caller to fall back
    /// to the origin URL).
    pub async fn try_fetch(
        &self,
        http: &HttpClient,
        rate_limiter: &HostRateController,
        original_request: &HttpRequest,
    ) -> Option<FetchResponse> {
        if original_request.method != "GET" || original_request.body.is_some() {
            return None;
        }
        let candidates = self.ordered_candidates(&original_request.url);
        if candidates.is_empty() {
            return None;
        }

        let mut attempts = Vec::with_capacity(candidates.len());

        for cand in candidates {
            let mirror_host = Url::parse(&cand.mirror_url)
                .ok()
                .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
                .unwrap_or_default();

            let sem = self.semaphore_for(&cand.id);
            let _mirror_permit = match sem {
                Some(ref s) => s.acquire().await.ok(),
                None => None,
            };
            let _aimd_lease = if !mirror_host.is_empty() {
                let deadline = Instant::now() + Duration::from_secs(30);
                rate_limiter
                    .acquire(&mirror_host, deadline)
                    .await
                    .ok()
                    .map(|(permit, _, _)| permit)
            } else {
                None
            };

            let mut req = HttpRequest::get(&cand.mirror_url);
            req.headers.insert(
                "Accept".to_owned(),
                cand.format.default_accept_header().to_owned(),
            );
            // Copy User-Agent from original request if present so endpoints like
            // FxTwitter or GitHub API receive a valid UA.
            for (k, v) in &original_request.headers {
                if k.eq_ignore_ascii_case("user-agent") {
                    req.headers.insert("User-Agent".to_owned(), v.clone());
                }
            }
            for (k, v) in &cand.headers {
                req.headers.insert(k.clone(), v.clone());
            }

            match http.request(req).await {
                Ok(resp) => {
                    let status = resp.status;
                    if status == 429 || status >= 500 {
                        if !mirror_host.is_empty() {
                            let _ = rate_limiter.record_rate_limited(&mirror_host, None);
                        }
                        self.record_failure(&cand.id, true);
                        attempts.push(MirrorAttempt {
                            mirror_id: cand.id.clone(),
                            mirror_url: cand.mirror_url.clone(),
                            status: Some(status),
                            success: false,
                            note: Some(format!("http_{status}")),
                        });
                        continue;
                    }
                    if !(200..300).contains(&status) {
                        self.record_failure(&cand.id, false);
                        attempts.push(MirrorAttempt {
                            mirror_id: cand.id.clone(),
                            mirror_url: cand.mirror_url.clone(),
                            status: Some(status),
                            success: false,
                            note: Some(format!("http_{status}")),
                        });
                        continue;
                    }
                    if resp.body.is_empty() {
                        self.record_failure(&cand.id, false);
                        attempts.push(MirrorAttempt {
                            mirror_id: cand.id.clone(),
                            mirror_url: cand.mirror_url.clone(),
                            status: Some(status),
                            success: false,
                            note: Some("empty_body".to_owned()),
                        });
                        continue;
                    }

                    match render_mirror_payload(
                        cand.format,
                        &resp.body,
                        &original_request.url,
                        &cand.mirror_url,
                    ) {
                        Ok((body_bytes, content_type)) => {
                            if !mirror_host.is_empty() {
                                rate_limiter.record_success(&mirror_host);
                            }
                            self.record_success(&cand.id);
                            attempts.push(MirrorAttempt {
                                mirror_id: cand.id.clone(),
                                mirror_url: cand.mirror_url.clone(),
                                status: Some(status),
                                success: true,
                                note: None,
                            });
                            let mut headers = resp.headers;
                            headers.retain(|(k, _)| !k.eq_ignore_ascii_case("content-type"));
                            headers.push(("Content-Type".to_owned(), content_type.to_owned()));
                            let meta = MirrorMetadata {
                                mirror_id: cand.id.clone(),
                                platform: cand.platform.clone(),
                                mirror_url: cand.mirror_url.clone(),
                                original_url: original_request.url.clone(),
                                format: cand.format.as_str().to_owned(),
                                attempts,
                            };
                            let fetch_resp = FetchResponse::new(
                                200,
                                original_request.url.clone(),
                                headers,
                                body_bytes,
                                FetchTier::Http,
                            )
                            .with_protocol(format!("mirror:{}", cand.id))
                            .with_mirror(Some(meta));
                            return Some(fetch_resp);
                        }
                        Err(reason) => {
                            self.record_failure(&cand.id, false);
                            attempts.push(MirrorAttempt {
                                mirror_id: cand.id.clone(),
                                mirror_url: cand.mirror_url.clone(),
                                status: Some(status),
                                success: false,
                                note: Some(format!("parse_error:{reason}")),
                            });
                        }
                    }
                }
                Err(err) => {
                    self.record_failure(&cand.id, false);
                    attempts.push(MirrorAttempt {
                        mirror_id: cand.id.clone(),
                        mirror_url: cand.mirror_url.clone(),
                        status: err.status,
                        success: false,
                        note: Some(err.to_string()),
                    });
                }
            }
        }

        None
    }
}

/// Built-in default mirror and native endpoint routing table.
pub fn builtin_mirror_rules() -> Vec<MirrorRule> {
    vec![
        // --- X / Twitter ---
        MirrorRule {
            id: "fxtwitter".to_owned(),
            platform: "x".to_owned(),
            template: "https://api.fxtwitter.com/{user}/status/{id}".to_owned(),
            format: MirrorFormat::FxtwitterJson,
            priority: 10,
            enabled: true,
            max_concurrent: Some(2),
            match_hosts: Vec::new(),
            match_path_regex: None,
            match_kind: None,
            headers: BTreeMap::new(),
        },
        MirrorRule {
            id: "twitter_syndication".to_owned(),
            platform: "x".to_owned(),
            template: "https://cdn.syndication.twimg.com/tweet-result?id={id}&lang=en&token={syndication_token}"
                .to_owned(),
            format: MirrorFormat::SyndicationJson,
            priority: 20,
            enabled: true,
            max_concurrent: Some(2),
            match_hosts: Vec::new(),
            match_path_regex: None,
            match_kind: None,
            headers: BTreeMap::new(),
        },
        MirrorRule {
            id: "twitter_oembed".to_owned(),
            platform: "x".to_owned(),
            template: "https://publish.twitter.com/oembed?url={url_encoded}".to_owned(),
            format: MirrorFormat::OembedJson,
            priority: 30,
            enabled: true,
            max_concurrent: Some(2),
            match_hosts: Vec::new(),
            match_path_regex: None,
            match_kind: None,
            headers: BTreeMap::new(),
        },
        // --- Reddit ---
        MirrorRule {
            id: "reddit_json".to_owned(),
            platform: "reddit".to_owned(),
            template: "https://old.reddit.com{path_trimmed}.json{query}".to_owned(),
            format: MirrorFormat::RedditJson,
            priority: 10,
            enabled: true,
            max_concurrent: Some(2),
            match_hosts: Vec::new(),
            match_path_regex: None,
            match_kind: None,
            headers: BTreeMap::new(),
        },
        MirrorRule {
            id: "reddit_rss".to_owned(),
            platform: "reddit".to_owned(),
            template: "https://www.reddit.com{path_trimmed}.rss{query}".to_owned(),
            format: MirrorFormat::AtomRss,
            priority: 20,
            enabled: true,
            max_concurrent: Some(2),
            match_hosts: Vec::new(),
            match_path_regex: None,
            match_kind: None,
            headers: BTreeMap::new(),
        },
        // --- Hacker News ---
        MirrorRule {
            id: "hn_algolia".to_owned(),
            platform: "hn".to_owned(),
            template: "https://hn.algolia.com/api/v1/items/{id}".to_owned(),
            format: MirrorFormat::HnAlgoliaJson,
            priority: 10,
            enabled: true,
            max_concurrent: Some(4),
            match_hosts: Vec::new(),
            match_path_regex: None,
            match_kind: None,
            headers: BTreeMap::new(),
        },
        MirrorRule {
            id: "hn_firebase".to_owned(),
            platform: "hn".to_owned(),
            template: "https://hacker-news.firebaseio.com/v0/item/{id}.json".to_owned(),
            format: MirrorFormat::HnFirebaseJson,
            priority: 20,
            enabled: true,
            max_concurrent: Some(4),
            match_hosts: Vec::new(),
            match_path_regex: None,
            match_kind: None,
            headers: BTreeMap::new(),
        },
        // --- arXiv ---
        MirrorRule {
            id: "arxiv_api".to_owned(),
            platform: "arxiv".to_owned(),
            template: "https://export.arxiv.org/api/query?id_list={id}".to_owned(),
            format: MirrorFormat::ArxivAtom,
            priority: 10,
            enabled: true,
            max_concurrent: Some(1),
            match_hosts: Vec::new(),
            match_path_regex: None,
            match_kind: None,
            headers: BTreeMap::new(),
        },
        MirrorRule {
            id: "ar5iv".to_owned(),
            platform: "arxiv".to_owned(),
            template: "https://ar5iv.labs.arxiv.org/html/{id}".to_owned(),
            format: MirrorFormat::Html,
            priority: 20,
            enabled: true,
            max_concurrent: Some(2),
            match_hosts: Vec::new(),
            match_path_regex: None,
            match_kind: None,
            headers: BTreeMap::new(),
        },
        // --- DOI (Tier 0.5: Crossref Polite Pool + OpenAlex free tier fallback) ---
        MirrorRule {
            id: "crossref_doi".to_owned(),
            platform: "doi".to_owned(),
            template: "https://api.crossref.org/works/{doi}?mailto={polite_mailto}".to_owned(),
            format: MirrorFormat::CrossrefJson,
            priority: 10,
            enabled: true,
            max_concurrent: Some(2),
            match_hosts: Vec::new(),
            match_path_regex: None,
            match_kind: None,
            headers: BTreeMap::from([(
                "User-Agent".to_owned(),
                rustscrapling_http::WIKIPEDIA_COMPLIANT_USER_AGENT.to_owned(),
            )]),
        },
        MirrorRule {
            id: "openalex_doi".to_owned(),
            platform: "doi".to_owned(),
            template: "https://api.openalex.org/works/https://doi.org/{doi}".to_owned(),
            format: MirrorFormat::OpenAlexJson,
            priority: 20,
            enabled: true,
            max_concurrent: Some(2),
            match_hosts: Vec::new(),
            match_path_regex: None,
            match_kind: None,
            headers: BTreeMap::new(),
        },
        // --- Wikipedia (Tier 0.5: MediaWiki REST API, avoiding deprecated api.wikimedia.org) ---
        MirrorRule {
            id: "wikipedia_rest".to_owned(),
            platform: "wikipedia".to_owned(),
            template: "https://{lang}.wikipedia.org/w/rest.php/v1/page/{title}".to_owned(),
            format: MirrorFormat::WikipediaRestJson,
            priority: 10,
            enabled: true,
            max_concurrent: Some(1),
            match_hosts: Vec::new(),
            match_path_regex: None,
            match_kind: None,
            headers: BTreeMap::from([(
                "User-Agent".to_owned(),
                rustscrapling_http::WIKIPEDIA_COMPLIANT_USER_AGENT.to_owned(),
            )]),
        },
        // --- GitHub (Tier 0.5: REST Raw API primary + raw.githubusercontent.com fallback) ---
        MirrorRule {
            id: "github_raw".to_owned(),
            platform: "github".to_owned(),
            template: "https://api.github.com/repos/{owner}/{repo}/contents/{file_path}?ref={ref}"
                .to_owned(),
            format: MirrorFormat::RawText,
            priority: 10,
            enabled: true,
            max_concurrent: Some(2),
            match_hosts: Vec::new(),
            match_path_regex: None,
            match_kind: Some("blob".to_owned()),
            headers: BTreeMap::from([
                (
                    "Accept".to_owned(),
                    "application/vnd.github.raw+json".to_owned(),
                ),
                ("X-GitHub-Api-Version".to_owned(), "2022-11-28".to_owned()),
            ]),
        },
        MirrorRule {
            id: "github_raw_cdn".to_owned(),
            platform: "github".to_owned(),
            template: "https://raw.githubusercontent.com/{owner}/{repo}/{ref}/{file_path}"
                .to_owned(),
            format: MirrorFormat::RawText,
            priority: 20,
            enabled: true,
            max_concurrent: Some(4),
            match_hosts: Vec::new(),
            match_path_regex: None,
            match_kind: Some("blob".to_owned()),
            headers: BTreeMap::new(),
        },
        MirrorRule {
            id: "github_releases_atom".to_owned(),
            platform: "github".to_owned(),
            template: "https://github.com/{owner}/{repo}/releases.atom".to_owned(),
            format: MirrorFormat::AtomRss,
            priority: 10,
            enabled: true,
            max_concurrent: Some(2),
            match_hosts: Vec::new(),
            match_path_regex: None,
            match_kind: Some("releases".to_owned()),
            headers: BTreeMap::new(),
        },
        MirrorRule {
            id: "github_api_issue".to_owned(),
            platform: "github".to_owned(),
            template: "https://api.github.com/repos/{owner}/{repo}/issues/{number}".to_owned(),
            format: MirrorFormat::GithubJson,
            priority: 10,
            enabled: true,
            max_concurrent: Some(2),
            match_hosts: Vec::new(),
            match_path_regex: None,
            match_kind: Some("issue".to_owned()),
            headers: BTreeMap::new(),
        },
        MirrorRule {
            id: "github_api_repo".to_owned(),
            platform: "github".to_owned(),
            template: "https://api.github.com/repos/{owner}/{repo}".to_owned(),
            format: MirrorFormat::GithubJson,
            priority: 10,
            enabled: true,
            max_concurrent: Some(2),
            match_hosts: Vec::new(),
            match_path_regex: None,
            match_kind: Some("repo".to_owned()),
            headers: BTreeMap::new(),
        },
    ]
}

/// Return the primary-source API politeness pacing profile (`pacer.rs`) for
/// `raw_url` if its host matches a known Tier 0.5 API endpoint.
pub fn api_pacing_profile_for_url(raw_url: &str) -> Option<rustscrapling_http::HostPacerConfig> {
    let parsed = Url::parse(raw_url).ok()?;
    let host = parsed.host_str()?;
    rustscrapling_http::builtin_api_pacing_profile(host)
}

fn effective_polite_mailto() -> String {
    std::env::var(POLITE_MAILTO_ENV)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_whitespace))
        .unwrap_or_else(|| DEFAULT_POLITE_MAILTO.to_owned())
}

fn wikipedia_lang_from_host(host_lower: &str) -> Option<&str> {
    let prefix = host_lower
        .strip_suffix(".m.wikipedia.org")
        .or_else(|| host_lower.strip_suffix(".wikipedia.org"))?;
    if prefix.is_empty()
        || prefix.contains('.')
        || matches!(
            prefix,
            "www" | "meta" | "commons" | "upload" | "species" | "donate" | "login"
        )
        || !prefix
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return None;
    }
    Some(prefix)
}

fn host_matches(rule: &MirrorRule, host_lower: &str) -> bool {
    if !rule.match_hosts.is_empty() {
        return rule
            .match_hosts
            .iter()
            .any(|h| h.eq_ignore_ascii_case(host_lower));
    }
    match rule.platform.as_str() {
        "x" | "twitter" => matches!(
            host_lower,
            "x.com"
                | "www.x.com"
                | "mobile.x.com"
                | "twitter.com"
                | "www.twitter.com"
                | "mobile.twitter.com"
        ),
        "reddit" => matches!(
            host_lower,
            "reddit.com" | "www.reddit.com" | "old.reddit.com" | "np.reddit.com" | "m.reddit.com"
        ),
        "hn" | "hackernews" => host_lower == "news.ycombinator.com",
        "arxiv" => matches!(host_lower, "arxiv.org" | "www.arxiv.org"),
        "github" => matches!(host_lower, "github.com" | "www.github.com"),
        "doi" => matches!(host_lower, "doi.org" | "www.doi.org" | "dx.doi.org"),
        "wikipedia" => wikipedia_lang_from_host(host_lower).is_some(),
        _ => false,
    }
}

fn match_rule(
    compiled: &CompiledMirrorRule,
    parsed: &Url,
    host_lower: &str,
    raw_url: &str,
) -> Option<HashMap<String, String>> {
    if !host_matches(&compiled.rule, host_lower) {
        return None;
    }

    let mut vars = HashMap::new();
    let path = parsed.path();
    let path_trimmed = path.trim_end_matches('/');
    let query = parsed.query().map(|q| format!("?{q}")).unwrap_or_default();
    vars.insert("url".to_owned(), raw_url.to_owned());
    vars.insert("url_encoded".to_owned(), percent_encode_query(raw_url));
    vars.insert("host".to_owned(), host_lower.to_owned());
    vars.insert("path".to_owned(), path.to_owned());
    vars.insert("path_trimmed".to_owned(), path_trimmed.to_owned());
    vars.insert("query".to_owned(), query);

    if let Some(re) = &compiled.path_regex {
        let caps = re.captures(path)?;
        for idx in 1..caps.len() {
            if let Some(m) = caps.get(idx) {
                vars.insert(idx.to_string(), m.as_str().to_owned());
            }
        }
        for name in re.capture_names().flatten() {
            if let Some(m) = caps.name(name) {
                vars.insert(name.to_owned(), m.as_str().to_owned());
            }
        }
        return Some(vars);
    }

    match compiled.rule.platform.as_str() {
        "x" | "twitter" => extract_x_vars(path, &mut vars).then_some(vars),
        "reddit" => extract_reddit_vars(path, &mut vars).then_some(vars),
        "hn" | "hackernews" => extract_hn_vars(parsed, &mut vars).then_some(vars),
        "arxiv" => extract_arxiv_vars(path, &mut vars).then_some(vars),
        "github" => extract_github_vars(path, compiled.rule.match_kind.as_deref(), &mut vars)
            .then_some(vars),
        "doi" => extract_doi_vars(path, &mut vars).then_some(vars),
        "wikipedia" => extract_wikipedia_vars(host_lower, path, &mut vars).then_some(vars),
        _ => Some(vars),
    }
}

fn x_syndication_token(tweet_id: &str) -> String {
    if let Ok(id_num) = tweet_id.parse::<f64>() {
        let val = (id_num / 1e15) * std::f64::consts::PI;
        let scaled = (val * 1_000_000.0).round() as u64;
        format!("{scaled:x}")
    } else {
        "0".to_owned()
    }
}

fn extract_x_vars(path: &str, vars: &mut HashMap<String, String>) -> bool {
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    // /<user>/status/<id>
    let matched =
        if segs.len() >= 3 && segs[1].eq_ignore_ascii_case("status") && is_ascii_digits(segs[2]) {
            Some((segs[0], segs[2]))
        } else if segs.len() >= 4
        // /i/web/status/<id>
        && segs[0].eq_ignore_ascii_case("i")
        && segs[1].eq_ignore_ascii_case("web")
        && segs[2].eq_ignore_ascii_case("status")
        && is_ascii_digits(segs[3])
        {
            Some(("i", segs[3]))
        } else if segs.len() >= 3
        // /i/status/<id>
        && segs[0].eq_ignore_ascii_case("i")
        && segs[1].eq_ignore_ascii_case("status")
        && is_ascii_digits(segs[2])
        {
            Some(("i", segs[2]))
        } else {
            None
        };

    if let Some((user, id)) = matched {
        vars.insert("user".to_owned(), user.to_owned());
        vars.insert("id".to_owned(), id.to_owned());
        vars.insert("syndication_token".to_owned(), x_syndication_token(id));
        return true;
    }
    false
}

fn extract_reddit_vars(path: &str, vars: &mut HashMap<String, String>) -> bool {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".json") || lower.ends_with(".rss") || lower.ends_with(".xml") {
        return false;
    }
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segs.len() >= 2 && segs[0].eq_ignore_ascii_case("r") {
        vars.insert("subreddit".to_owned(), segs[1].to_owned());
        if segs.len() >= 4 && segs[2].eq_ignore_ascii_case("comments") {
            vars.insert("id".to_owned(), segs[3].to_owned());
        }
        return true;
    }
    false
}

fn extract_hn_vars(parsed: &Url, vars: &mut HashMap<String, String>) -> bool {
    if parsed.path().trim_end_matches('/') != "/item" {
        return false;
    }
    let Some((_, id)) = parsed.query_pairs().find(|(k, _)| k == "id") else {
        return false;
    };
    if !is_ascii_digits(&id) {
        return false;
    }
    vars.insert("id".to_owned(), id.into_owned());
    true
}

fn extract_arxiv_vars(path: &str, vars: &mut HashMap<String, String>) -> bool {
    let trimmed = path.trim_start_matches('/').trim_end_matches('/');
    let rest = if let Some(r) = trimmed.strip_prefix("abs/") {
        r
    } else if let Some(r) = trimmed.strip_prefix("pdf/") {
        r.strip_suffix(".pdf").unwrap_or(r)
    } else {
        return false;
    };
    if rest.is_empty() || rest.contains("..") {
        return false;
    }
    vars.insert("id".to_owned(), rest.to_owned());
    true
}

fn extract_github_vars(
    path: &str,
    match_kind: Option<&str>,
    vars: &mut HashMap<String, String>,
) -> bool {
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segs.len() < 2 {
        return false;
    }
    let owner = segs[0];
    let repo = segs[1];
    if matches!(
        owner.to_ascii_lowercase().as_str(),
        "login" | "signup" | "settings" | "orgs" | "explore" | "topics" | "search" | "marketplace"
    ) {
        return false;
    }
    vars.insert("owner".to_owned(), owner.to_owned());
    vars.insert("repo".to_owned(), repo.to_owned());

    match match_kind {
        Some("blob") => {
            if segs.len() >= 5 && segs[2] == "blob" {
                vars.insert("ref".to_owned(), segs[3].to_owned());
                vars.insert("file_path".to_owned(), segs[4..].join("/"));
                true
            } else {
                false
            }
        }
        Some("releases") => segs.len() == 3 && segs[2] == "releases",
        Some("issue") => {
            if segs.len() == 4
                && (segs[2] == "issues" || segs[2] == "pull")
                && is_ascii_digits(segs[3])
            {
                vars.insert("number".to_owned(), segs[3].to_owned());
                true
            } else {
                false
            }
        }
        Some("repo") => segs.len() == 2,
        _ => true,
    }
}

fn extract_doi_vars(path: &str, vars: &mut HashMap<String, String>) -> bool {
    let trimmed = path.trim_start_matches('/').trim_end_matches('/');
    // Standard DOI starts with `10.<registrant>/<suffix>`.
    let Some(after_prefix) = trimmed.strip_prefix("10.") else {
        return false;
    };
    let Some((registrant, suffix)) = after_prefix.split_once('/') else {
        return false;
    };
    if registrant.is_empty()
        || suffix.is_empty()
        || trimmed.contains("..")
        || trimmed.bytes().any(|b| b.is_ascii_whitespace())
    {
        return false;
    }
    vars.insert("doi".to_owned(), trimmed.to_owned());
    vars.insert("doi_encoded".to_owned(), percent_encode_query(trimmed));
    vars.insert("polite_mailto".to_owned(), effective_polite_mailto());
    true
}

fn extract_wikipedia_vars(
    host_lower: &str,
    path: &str,
    vars: &mut HashMap<String, String>,
) -> bool {
    let Some(lang) = wikipedia_lang_from_host(host_lower) else {
        return false;
    };
    let trimmed = path.trim_start_matches('/').trim_end_matches('/');
    let Some(title) = trimmed.strip_prefix("wiki/") else {
        return false;
    };
    if title.is_empty() || title.contains("..") || title.starts_with("Special:") {
        return false;
    }
    vars.insert("lang".to_owned(), lang.to_owned());
    vars.insert("title".to_owned(), title.to_owned());
    true
}

fn is_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn render_template(template: &str, vars: &HashMap<String, String>) -> String {
    let mut out = template.to_owned();
    for (key, value) in vars {
        let placeholder = format!("{{{key}}}");
        if out.contains(&placeholder) {
            out = out.replace(&placeholder, value);
        }
    }
    out
}

fn percent_encode_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
}

fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn wrap_html_document(title: &str, body_html: &str) -> Vec<u8> {
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{}</title></head><body><main>{}</main></body></html>",
        escape_html(title),
        body_html
    )
    .into_bytes()
}

/// Render a mirror endpoint payload into an extractable response body and Content-Type.
pub fn render_mirror_payload(
    format: MirrorFormat,
    body: &[u8],
    original_url: &str,
    mirror_url: &str,
) -> Result<(Vec<u8>, &'static str), String> {
    match format {
        MirrorFormat::Html => Ok((body.to_vec(), "text/html; charset=utf-8")),
        MirrorFormat::RawText => Ok((body.to_vec(), "text/plain; charset=utf-8")),
        MirrorFormat::Json => {
            let _: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
            Ok((body.to_vec(), "application/json; charset=utf-8"))
        }
        MirrorFormat::FxtwitterJson => {
            let val: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
            Ok((
                render_fxtwitter_html(&val, original_url)?,
                "text/html; charset=utf-8",
            ))
        }
        MirrorFormat::SyndicationJson => {
            let val: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
            Ok((
                render_syndication_html(&val, original_url)?,
                "text/html; charset=utf-8",
            ))
        }
        MirrorFormat::OembedJson => {
            let val: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
            Ok((
                render_oembed_html(&val, original_url)?,
                "text/html; charset=utf-8",
            ))
        }
        MirrorFormat::RedditJson => {
            let val: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
            Ok((
                render_reddit_json_html(&val, original_url)?,
                "text/html; charset=utf-8",
            ))
        }
        MirrorFormat::HnAlgoliaJson => {
            let val: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
            Ok((
                render_hn_algolia_html(&val, original_url)?,
                "text/html; charset=utf-8",
            ))
        }
        MirrorFormat::HnFirebaseJson => {
            let val: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
            Ok((
                render_hn_firebase_html(&val, original_url)?,
                "text/html; charset=utf-8",
            ))
        }
        MirrorFormat::ArxivAtom => {
            let text = std::str::from_utf8(body).map_err(|e| e.to_string())?;
            Ok((
                render_arxiv_atom_html(text, original_url)?,
                "text/html; charset=utf-8",
            ))
        }
        MirrorFormat::GithubJson => {
            let val: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
            Ok((
                render_github_json_html(&val, original_url)?,
                "text/html; charset=utf-8",
            ))
        }
        MirrorFormat::CrossrefJson => {
            let val: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
            Ok((
                render_crossref_json_html(&val, original_url)?,
                "text/html; charset=utf-8",
            ))
        }
        MirrorFormat::OpenAlexJson => {
            let val: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
            Ok((
                render_openalex_json_html(&val, original_url)?,
                "text/html; charset=utf-8",
            ))
        }
        MirrorFormat::WikipediaRestJson => {
            let val: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
            Ok((
                render_wikipedia_rest_json_html(&val, original_url)?,
                "text/html; charset=utf-8",
            ))
        }
        MirrorFormat::AtomRss => {
            let text = std::str::from_utf8(body).map_err(|e| e.to_string())?;
            Ok((
                render_atom_rss_html(text, mirror_url)?,
                "text/html; charset=utf-8",
            ))
        }
    }
}

fn render_fxtwitter_html(val: &Value, original_url: &str) -> Result<Vec<u8>, String> {
    let tweet = val.get("tweet").or_else(|| val.get("data")).unwrap_or(val);
    let text = tweet
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if text.is_empty() {
        return Err("fxtwitter payload missing tweet text".to_owned());
    }
    let author_name = tweet
        .pointer("/author/name")
        .and_then(Value::as_str)
        .unwrap_or("Unknown");
    let author_handle = tweet
        .pointer("/author/screen_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let created = tweet
        .get("created_at")
        .and_then(Value::as_str)
        .unwrap_or("");
    let likes = tweet.get("likes").and_then(Value::as_u64);
    let retweets = tweet.get("retweets").and_then(Value::as_u64);
    let replies = tweet.get("replies").and_then(Value::as_u64);

    let title = if author_handle.is_empty() {
        format!("Post by {author_name}")
    } else {
        format!("{author_name} (@{author_handle}) on X")
    };
    let mut body = format!(
        "<article><h1>{}</h1><p>{}</p>",
        escape_html(&title),
        escape_html(text)
    );
    let mut meta_parts = Vec::new();
    if !created.is_empty() {
        meta_parts.push(format!("Posted: {created}"));
    }
    if let Some(n) = likes {
        meta_parts.push(format!("Likes: {n}"));
    }
    if let Some(n) = retweets {
        meta_parts.push(format!("Reposts: {n}"));
    }
    if let Some(n) = replies {
        meta_parts.push(format!("Replies: {n}"));
    }
    if !meta_parts.is_empty() {
        body.push_str(&format!("<p>{}</p>", escape_html(&meta_parts.join(" | "))));
    }
    if let Some(quote_text) = tweet.pointer("/quote/text").and_then(Value::as_str) {
        let quote_author = tweet
            .pointer("/quote/author/screen_name")
            .and_then(Value::as_str)
            .unwrap_or("quoted");
        body.push_str(&format!(
            "<blockquote><p><strong>@{}</strong>: {}</p></blockquote>",
            escape_html(quote_author),
            escape_html(quote_text)
        ));
    }
    body.push_str(&format!(
        "<p><a href=\"{}\">Original Post</a></p></article>",
        escape_html(original_url)
    ));
    Ok(wrap_html_document(&title, &body))
}

fn render_syndication_html(val: &Value, original_url: &str) -> Result<Vec<u8>, String> {
    let text = val.get("text").and_then(Value::as_str).unwrap_or("").trim();
    if text.is_empty() {
        return Err("syndication payload missing text".to_owned());
    }
    let name = val
        .pointer("/user/name")
        .and_then(Value::as_str)
        .unwrap_or("Unknown");
    let handle = val
        .pointer("/user/screen_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let created = val.get("created_at").and_then(Value::as_str).unwrap_or("");
    let title = if handle.is_empty() {
        format!("Post by {name}")
    } else {
        format!("{name} (@{handle}) on X")
    };
    let mut body = format!(
        "<article><h1>{}</h1><p>{}</p>",
        escape_html(&title),
        escape_html(text)
    );
    if !created.is_empty() {
        body.push_str(&format!("<p>Posted: {}</p>", escape_html(created)));
    }
    body.push_str(&format!(
        "<p><a href=\"{}\">Original Post</a></p></article>",
        escape_html(original_url)
    ));
    Ok(wrap_html_document(&title, &body))
}

fn render_oembed_html(val: &Value, original_url: &str) -> Result<Vec<u8>, String> {
    let html_fragment = val.get("html").and_then(Value::as_str).unwrap_or("").trim();
    if html_fragment.is_empty() {
        return Err("oembed payload missing html".to_owned());
    }
    let author = val
        .get("author_name")
        .and_then(Value::as_str)
        .unwrap_or("Post");
    let title = format!("{author} on X");
    // Strip <script> tags from oEmbed HTML before embedding.
    let cleaned = strip_tag_block(html_fragment, "script");
    let body = format!(
        "<article><h1>{}</h1>{}<p><a href=\"{}\">Original Post</a></p></article>",
        escape_html(&title),
        cleaned,
        escape_html(original_url)
    );
    Ok(wrap_html_document(&title, &body))
}

fn render_reddit_json_html(val: &Value, original_url: &str) -> Result<Vec<u8>, String> {
    if let Some(arr) = val.as_array() {
        let post = arr
            .first()
            .and_then(|v| v.pointer("/data/children/0/data"))
            .ok_or_else(|| "reddit thread json missing post data".to_owned())?;
        let title = post
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Reddit Thread");
        let sub = post
            .get("subreddit_name_prefixed")
            .and_then(Value::as_str)
            .or_else(|| post.get("subreddit").and_then(Value::as_str))
            .unwrap_or("reddit");
        let author = post
            .get("author")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let score = post.get("score").and_then(Value::as_i64).unwrap_or(0);
        let selftext = post.get("selftext").and_then(Value::as_str).unwrap_or("");

        let mut body = format!(
            "<article><h1>{}</h1><p>{} | by u/{} | score: {}</p>",
            escape_html(title),
            escape_html(sub),
            escape_html(author),
            score
        );
        if !selftext.trim().is_empty() {
            body.push_str(&format!("<p>{}</p>", escape_html(selftext.trim())));
        }
        if let Some(comments) = arr
            .get(1)
            .and_then(|v| v.pointer("/data/children"))
            .and_then(Value::as_array)
        {
            let mut rendered = 0usize;
            let mut comments_html = String::new();
            render_reddit_comments(comments, 0, &mut rendered, &mut comments_html);
            if !comments_html.is_empty() {
                body.push_str("<section><h2>Comments</h2>");
                body.push_str(&comments_html);
                body.push_str("</section>");
            }
        }
        body.push_str(&format!(
            "<p><a href=\"{}\">Original Thread</a></p></article>",
            escape_html(original_url)
        ));
        return Ok(wrap_html_document(title, &body));
    }

    if let Some(children) = val.pointer("/data/children").and_then(Value::as_array) {
        let mut body = String::from("<article><h1>Reddit Listing</h1><ul>");
        let mut count = 0usize;
        for child in children.iter().take(25) {
            let Some(data) = child.get("data") else {
                continue;
            };
            let title = data.get("title").and_then(Value::as_str).unwrap_or("");
            if title.is_empty() {
                continue;
            }
            let author = data.get("author").and_then(Value::as_str).unwrap_or("");
            let score = data.get("score").and_then(Value::as_i64).unwrap_or(0);
            body.push_str(&format!(
                "<li><strong>{}</strong> (u/{}, score {})</li>",
                escape_html(title),
                escape_html(author),
                score
            ));
            count += 1;
        }
        body.push_str("</ul></article>");
        if count == 0 {
            return Err("reddit listing json contained no posts".to_owned());
        }
        return Ok(wrap_html_document("Reddit Listing", &body));
    }

    Err("unrecognized reddit json structure".to_owned())
}

fn render_reddit_comments(
    children: &[Value],
    depth: usize,
    rendered: &mut usize,
    out: &mut String,
) {
    if depth >= DEFAULT_MAX_COMMENT_DEPTH || *rendered >= DEFAULT_MAX_COMMENTS {
        return;
    }
    out.push_str("<ul>");
    for child in children {
        if *rendered >= DEFAULT_MAX_COMMENTS {
            break;
        }
        if child.get("kind").and_then(Value::as_str) != Some("t1") {
            continue;
        }
        let Some(data) = child.get("data") else {
            continue;
        };
        let text = data
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if text.is_empty() {
            continue;
        }
        let author = data
            .get("author")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let score = data.get("score").and_then(Value::as_i64).unwrap_or(0);
        out.push_str(&format!(
            "<li><p><strong>u/{}</strong> (score {}): {}</p>",
            escape_html(author),
            score,
            escape_html(text)
        ));
        *rendered += 1;
        if let Some(replies) = data
            .pointer("/replies/data/children")
            .and_then(Value::as_array)
        {
            render_reddit_comments(replies, depth + 1, rendered, out);
        }
        out.push_str("</li>");
    }
    out.push_str("</ul>");
}

fn render_hn_algolia_html(val: &Value, original_url: &str) -> Result<Vec<u8>, String> {
    let title = val
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Hacker News Item");
    let author = val
        .get("author")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let points = val.get("points").and_then(Value::as_i64).unwrap_or(0);
    let url = val.get("url").and_then(Value::as_str).unwrap_or("");
    let text = val.get("text").and_then(Value::as_str).unwrap_or("");
    if val.get("id").is_none() && title == "Hacker News Item" && text.is_empty() {
        return Err("hn algolia payload missing item fields".to_owned());
    }

    let mut body = format!(
        "<article><h1>{}</h1><p>by {} | {} points</p>",
        escape_html(title),
        escape_html(author),
        points
    );
    if !url.is_empty() {
        body.push_str(&format!(
            "<p>Link: <a href=\"{}\">{}</a></p>",
            escape_html(url),
            escape_html(url)
        ));
    }
    if !text.trim().is_empty() {
        body.push_str(&format!("<p>{}</p>", escape_html(text.trim())));
    }
    if let Some(children) = val.get("children").and_then(Value::as_array) {
        let mut rendered = 0usize;
        let mut comments_html = String::new();
        render_hn_children(children, 0, &mut rendered, &mut comments_html);
        if !comments_html.is_empty() {
            body.push_str("<section><h2>Comments</h2>");
            body.push_str(&comments_html);
            body.push_str("</section>");
        }
    }
    body.push_str(&format!(
        "<p><a href=\"{}\">Hacker News Discussion</a></p></article>",
        escape_html(original_url)
    ));
    Ok(wrap_html_document(title, &body))
}

fn render_hn_children(children: &[Value], depth: usize, rendered: &mut usize, out: &mut String) {
    if depth >= DEFAULT_MAX_COMMENT_DEPTH || *rendered >= DEFAULT_MAX_COMMENTS {
        return;
    }
    let mut items = String::new();
    for child in children {
        if *rendered >= DEFAULT_MAX_COMMENTS {
            break;
        }
        let text = child
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if text.is_empty() {
            continue;
        }
        let author = child
            .get("author")
            .and_then(Value::as_str)
            .unwrap_or("anonymous");
        items.push_str(&format!(
            "<li><p><strong>{}</strong>: {}</p>",
            escape_html(author),
            escape_html(&strip_html_tags(text))
        ));
        *rendered += 1;
        if let Some(nested) = child.get("children").and_then(Value::as_array) {
            render_hn_children(nested, depth + 1, rendered, &mut items);
        }
        items.push_str("</li>");
    }
    if !items.is_empty() {
        out.push_str("<ul>");
        out.push_str(&items);
        out.push_str("</ul>");
    }
}

fn render_hn_firebase_html(val: &Value, original_url: &str) -> Result<Vec<u8>, String> {
    if val.is_null() {
        return Err("hn firebase item is null".to_owned());
    }
    let title = val
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Hacker News Item");
    let by = val.get("by").and_then(Value::as_str).unwrap_or("unknown");
    let score = val.get("score").and_then(Value::as_i64).unwrap_or(0);
    let url = val.get("url").and_then(Value::as_str).unwrap_or("");
    let text = val.get("text").and_then(Value::as_str).unwrap_or("");
    let mut body = format!(
        "<article><h1>{}</h1><p>by {} | {} points</p>",
        escape_html(title),
        escape_html(by),
        score
    );
    if !url.is_empty() {
        body.push_str(&format!(
            "<p>Link: <a href=\"{}\">{}</a></p>",
            escape_html(url),
            escape_html(url)
        ));
    }
    if !text.trim().is_empty() {
        body.push_str(&format!("<p>{}</p>", escape_html(&strip_html_tags(text))));
    }
    body.push_str(&format!(
        "<p><a href=\"{}\">Hacker News Discussion</a></p></article>",
        escape_html(original_url)
    ));
    Ok(wrap_html_document(title, &body))
}

fn render_arxiv_atom_html(xml: &str, original_url: &str) -> Result<Vec<u8>, String> {
    let entry = extract_xml_tag(xml, "entry")
        .ok_or_else(|| "arxiv atom feed missing <entry>".to_owned())?;
    let title = normalize_ws(&extract_xml_tag(&entry, "title").unwrap_or_default());
    let summary = normalize_ws(&extract_xml_tag(&entry, "summary").unwrap_or_default());
    if title.is_empty() && summary.is_empty() {
        return Err("arxiv entry missing title and summary".to_owned());
    }
    let published = normalize_ws(&extract_xml_tag(&entry, "published").unwrap_or_default());
    let authors = extract_all_xml_tags(&entry, "name");
    let mut body = format!("<article><h1>{}</h1>", escape_html(&title));
    if !authors.is_empty() {
        body.push_str(&format!(
            "<p>Authors: {}</p>",
            escape_html(&authors.join(", "))
        ));
    }
    if !published.is_empty() {
        body.push_str(&format!("<p>Published: {}</p>", escape_html(&published)));
    }
    if !summary.is_empty() {
        body.push_str(&format!(
            "<h2>Abstract</h2><p>{}</p>",
            escape_html(&summary)
        ));
    }
    body.push_str(&format!(
        "<p><a href=\"{}\">arXiv Page</a></p></article>",
        escape_html(original_url)
    ));
    Ok(wrap_html_document(&title, &body))
}

fn render_github_json_html(val: &Value, original_url: &str) -> Result<Vec<u8>, String> {
    // Issue or PR payload
    if let Some(number) = val.get("number").and_then(Value::as_u64) {
        let title = val
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("GitHub Issue");
        let state = val
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let author = val
            .pointer("/user/login")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let body_text = val.get("body").and_then(Value::as_str).unwrap_or("");
        let full_title = format!("#{number}: {title}");
        let mut body = format!(
            "<article><h1>{}</h1><p>State: {} | Author: @{}</p>",
            escape_html(&full_title),
            escape_html(state),
            escape_html(author)
        );
        if !body_text.trim().is_empty() {
            body.push_str(&format!("<p>{}</p>", escape_html(body_text.trim())));
        }
        body.push_str(&format!(
            "<p><a href=\"{}\">GitHub URL</a></p></article>",
            escape_html(original_url)
        ));
        return Ok(wrap_html_document(&full_title, &body));
    }

    // Repository payload
    if let Some(full_name) = val.get("full_name").and_then(Value::as_str) {
        let description = val.get("description").and_then(Value::as_str).unwrap_or("");
        let stars = val
            .get("stargazers_count")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let forks = val.get("forks_count").and_then(Value::as_u64).unwrap_or(0);
        let lang = val
            .get("language")
            .and_then(Value::as_str)
            .unwrap_or("Unknown");
        let mut body = format!(
            "<article><h1>{}</h1><p>Language: {} | Stars: {} | Forks: {}</p>",
            escape_html(full_name),
            escape_html(lang),
            stars,
            forks
        );
        if !description.trim().is_empty() {
            body.push_str(&format!("<p>{}</p>", escape_html(description.trim())));
        }
        body.push_str(&format!(
            "<p><a href=\"{}\">GitHub Repository</a></p></article>",
            escape_html(original_url)
        ));
        return Ok(wrap_html_document(full_name, &body));
    }

    Err("unrecognized github json payload".to_owned())
}

fn render_crossref_json_html(val: &Value, original_url: &str) -> Result<Vec<u8>, String> {
    let msg = val.get("message").unwrap_or(val);
    let title = msg
        .pointer("/title/0")
        .and_then(Value::as_str)
        .or_else(|| msg.get("title").and_then(Value::as_str))
        .unwrap_or("")
        .trim();
    let doi = msg.get("DOI").and_then(Value::as_str).unwrap_or("").trim();
    if title.is_empty() && doi.is_empty() {
        return Err("crossref payload missing title and DOI".to_owned());
    }
    let display_title = if title.is_empty() { doi } else { title };
    let mut authors = Vec::new();
    if let Some(arr) = msg.get("author").and_then(Value::as_array) {
        for a in arr.iter().take(20) {
            let given = a.get("given").and_then(Value::as_str).unwrap_or("").trim();
            let family = a.get("family").and_then(Value::as_str).unwrap_or("").trim();
            let name = a.get("name").and_then(Value::as_str).unwrap_or("").trim();
            if !given.is_empty() && !family.is_empty() {
                authors.push(format!("{given} {family}"));
            } else if !family.is_empty() {
                authors.push(family.to_owned());
            } else if !name.is_empty() {
                authors.push(name.to_owned());
            }
        }
    }
    let venue = msg
        .pointer("/container-title/0")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let year = msg
        .pointer("/published-print/date-parts/0/0")
        .or_else(|| msg.pointer("/published-online/date-parts/0/0"))
        .or_else(|| msg.pointer("/issued/date-parts/0/0"))
        .and_then(Value::as_i64);
    let raw_abstract = msg
        .get("abstract")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();

    let mut body = format!("<article><h1>{}</h1>", escape_html(display_title));
    if !authors.is_empty() {
        body.push_str(&format!(
            "<p>Authors: {}</p>",
            escape_html(&authors.join(", "))
        ));
    }
    let mut meta = Vec::new();
    if !venue.is_empty() {
        meta.push(format!("Venue: {venue}"));
    }
    if let Some(y) = year {
        meta.push(format!("Year: {y}"));
    }
    if !doi.is_empty() {
        meta.push(format!("DOI: {doi}"));
    }
    if !meta.is_empty() {
        body.push_str(&format!("<p>{}</p>", escape_html(&meta.join(" | "))));
    }
    if !raw_abstract.is_empty() {
        let clean_abs = strip_html_tags(&unescape_xml_entities(raw_abstract));
        if !clean_abs.is_empty() {
            body.push_str(&format!(
                "<h2>Abstract</h2><p>{}</p>",
                escape_html(&clean_abs)
            ));
        }
    }
    body.push_str(&format!(
        "<p><a href=\"{}\">DOI Link</a></p></article>",
        escape_html(original_url)
    ));
    Ok(wrap_html_document(display_title, &body))
}

fn render_openalex_json_html(val: &Value, original_url: &str) -> Result<Vec<u8>, String> {
    let title = val
        .get("display_name")
        .or_else(|| val.get("title"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let doi = val.get("doi").and_then(Value::as_str).unwrap_or("").trim();
    if title.is_empty() && doi.is_empty() {
        return Err("openalex payload missing display_name and doi".to_owned());
    }
    let display_title = if title.is_empty() { doi } else { title };
    let mut authors = Vec::new();
    if let Some(arr) = val.get("authorships").and_then(Value::as_array) {
        for item in arr.iter().take(20) {
            if let Some(name) = item
                .pointer("/author/display_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                authors.push(name.to_owned());
            }
        }
    }
    let year = val.get("publication_year").and_then(Value::as_i64);
    let venue = val
        .pointer("/primary_location/source/display_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let cited_by = val.get("cited_by_count").and_then(Value::as_u64);

    let mut body = format!("<article><h1>{}</h1>", escape_html(display_title));
    if !authors.is_empty() {
        body.push_str(&format!(
            "<p>Authors: {}</p>",
            escape_html(&authors.join(", "))
        ));
    }
    let mut meta = Vec::new();
    if !venue.is_empty() {
        meta.push(format!("Venue: {venue}"));
    }
    if let Some(y) = year {
        meta.push(format!("Year: {y}"));
    }
    if let Some(c) = cited_by {
        meta.push(format!("Cited by: {c}"));
    }
    if !doi.is_empty() {
        meta.push(format!("DOI: {doi}"));
    }
    if !meta.is_empty() {
        body.push_str(&format!("<p>{}</p>", escape_html(&meta.join(" | "))));
    }
    if let Some(inv) = val
        .get("abstract_inverted_index")
        .and_then(Value::as_object)
    {
        let mut positioned: Vec<(usize, &str)> = Vec::new();
        for (word, positions) in inv {
            if let Some(arr) = positions.as_array() {
                for p in arr {
                    if let Some(idx) = p.as_u64() {
                        positioned.push((idx as usize, word.as_str()));
                    }
                }
            }
        }
        if !positioned.is_empty() {
            positioned.sort_unstable_by_key(|(idx, _)| *idx);
            let reconstructed = positioned
                .into_iter()
                .map(|(_, w)| w)
                .collect::<Vec<_>>()
                .join(" ");
            body.push_str(&format!(
                "<h2>Abstract</h2><p>{}</p>",
                escape_html(&reconstructed)
            ));
        }
    }
    body.push_str(&format!(
        "<p><a href=\"{}\">OpenAlex / DOI Source</a></p></article>",
        escape_html(original_url)
    ));
    Ok(wrap_html_document(display_title, &body))
}

fn render_wikipedia_rest_json_html(val: &Value, original_url: &str) -> Result<Vec<u8>, String> {
    let title = val
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let source = val
        .get("source")
        .or_else(|| val.get("extract"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let html_field = val
        .get("html")
        .or_else(|| val.get("extract_html"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if title.is_empty() && source.is_empty() && html_field.is_empty() {
        return Err("wikipedia rest payload missing title and content".to_owned());
    }
    let display_title = if title.is_empty() { "Wikipedia" } else { title };
    let updated = val
        .pointer("/latest/timestamp")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let mut body = format!("<article><h1>{}</h1>", escape_html(display_title));
    if !updated.is_empty() {
        body.push_str(&format!("<p>Last updated: {}</p>", escape_html(updated)));
    }
    if !source.is_empty() {
        body.push_str(&format!("<p>{}</p>", escape_html(source)));
    } else if !html_field.is_empty() {
        body.push_str(&strip_tag_block(html_field, "script"));
    }
    body.push_str(&format!(
        "<p><a href=\"{}\">Wikipedia Article</a></p></article>",
        escape_html(original_url)
    ));
    Ok(wrap_html_document(display_title, &body))
}

pub(crate) fn render_atom_rss_html(xml: &str, mirror_url: &str) -> Result<Vec<u8>, String> {
    let raw_feed_title = extract_xml_tag(xml, "title").unwrap_or_else(|| "Feed".to_owned());
    let feed_title = normalize_ws(&unescape_xml_entities(strip_cdata(&raw_feed_title)));
    let mut entries = extract_all_xml_tags(xml, "entry");
    if entries.is_empty() {
        entries = extract_all_xml_tags(xml, "item");
    }
    if entries.is_empty() {
        return Err("feed contained no <entry> or <item> elements".to_owned());
    }
    let mut body = format!("<article><h1>{}</h1><ul>", escape_html(&feed_title));
    for entry in entries.iter().take(25) {
        let raw_title = extract_xml_tag(entry, "title").unwrap_or_default();
        let title = normalize_ws(&unescape_xml_entities(strip_cdata(&raw_title)));
        let raw_summary = extract_xml_tag(entry, "content")
            .or_else(|| extract_xml_tag(entry, "summary"))
            .or_else(|| extract_xml_tag(entry, "description"))
            .unwrap_or_default();
        let summary = normalize_ws(strip_cdata(&raw_summary));
        let clean_summary = strip_html_tags(&unescape_xml_entities(&summary));
        body.push_str(&format!("<li><strong>{}</strong>", escape_html(&title)));
        if !clean_summary.is_empty() {
            let truncated: String = clean_summary.chars().take(400).collect();
            body.push_str(&format!("<p>{}</p>", escape_html(&truncated)));
        }
        body.push_str("</li>");
    }
    body.push_str(&format!(
        "</ul><p>Feed: {}</p></article>",
        escape_html(mirror_url)
    ));
    Ok(wrap_html_document(&feed_title, &body))
}

fn strip_cdata(input: &str) -> &str {
    let trimmed = input.trim();
    if let Some(rest) = trimmed.strip_prefix("<![CDATA[") {
        if let Some(inner) = rest.strip_suffix("]]>") {
            return inner;
        }
    }
    trimmed
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open_prefix = format!("<{tag}");
    let close_tag = format!("</{tag}>");
    let start = xml.find(&open_prefix)?;
    let after_open = &xml[start + open_prefix.len()..];
    // Ensure tag boundary (space, '>', or '/')
    let first = after_open.chars().next()?;
    if first != '>' && !first.is_ascii_whitespace() && first != '/' {
        return None;
    }
    let gt = after_open.find('>')?;
    let content_start = start + open_prefix.len() + gt + 1;
    let end = xml[content_start..].find(&close_tag)?;
    Some(xml[content_start..content_start + end].to_owned())
}

fn extract_all_xml_tags(xml: &str, tag: &str) -> Vec<String> {
    let open_prefix = format!("<{tag}");
    let close_tag = format!("</{tag}>");
    let mut results = Vec::new();
    let mut cursor = 0usize;
    while cursor < xml.len() {
        let Some(rel_start) = xml[cursor..].find(&open_prefix) else {
            break;
        };
        let start = cursor + rel_start;
        let after_open = &xml[start + open_prefix.len()..];
        let Some(first) = after_open.chars().next() else {
            break;
        };
        if first != '>' && !first.is_ascii_whitespace() && first != '/' {
            cursor = start + open_prefix.len();
            continue;
        }
        let Some(gt) = after_open.find('>') else {
            break;
        };
        let content_start = start + open_prefix.len() + gt + 1;
        let Some(rel_end) = xml[content_start..].find(&close_tag) else {
            break;
        };
        results.push(xml[content_start..content_start + rel_end].to_owned());
        cursor = content_start + rel_end + close_tag.len();
    }
    results
}

fn strip_tag_block(input: &str, tag: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while cursor < input.len() {
        if let Some(rel) = lower[cursor..].find(&open) {
            let start = cursor + rel;
            out.push_str(&input[cursor..start]);
            if let Some(rel_end) = lower[start..].find(&close) {
                cursor = start + rel_end + close.len();
            } else {
                break;
            }
        } else {
            out.push_str(&input[cursor..]);
            break;
        }
    }
    out
}

fn strip_html_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => {
                in_tag = true;
                out.push(' ');
            }
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    normalize_ws(&out)
}

fn unescape_xml_entities(input: &str) -> String {
    input
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn normalize_ws(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_routes_x_reddit_hn_arxiv_github() {
        let router = MirrorRouter::default();

        let x = router.resolve_candidates("https://x.com/rustlang/status/1888888888888888888");
        assert_eq!(x.len(), 3);
        assert_eq!(x[0].id, "fxtwitter");
        assert_eq!(
            x[0].mirror_url,
            "https://api.fxtwitter.com/rustlang/status/1888888888888888888"
        );
        assert_eq!(x[1].id, "twitter_syndication");
        let expected_token = x_syndication_token("1888888888888888888");
        assert!(!expected_token.is_empty() && expected_token != "0");
        assert_eq!(
            x[1].mirror_url,
            format!(
                "https://cdn.syndication.twimg.com/tweet-result?id=1888888888888888888&lang=en&token={expected_token}"
            )
        );
        assert_eq!(x[2].id, "twitter_oembed");

        let reddit =
            router.resolve_candidates("https://www.reddit.com/r/rust/comments/1abcde/hello_world/");
        assert_eq!(reddit.len(), 2);
        assert_eq!(reddit[0].id, "reddit_json");
        assert_eq!(
            reddit[0].mirror_url,
            "https://old.reddit.com/r/rust/comments/1abcde/hello_world.json"
        );
        assert_eq!(reddit[1].id, "reddit_rss");

        let hn = router.resolve_candidates("https://news.ycombinator.com/item?id=42000001");
        assert_eq!(hn.len(), 2);
        assert_eq!(hn[0].id, "hn_algolia");
        assert_eq!(
            hn[0].mirror_url,
            "https://hn.algolia.com/api/v1/items/42000001"
        );
        assert_eq!(hn[1].id, "hn_firebase");

        let arxiv = router.resolve_candidates("https://arxiv.org/abs/2401.12345v2");
        assert_eq!(arxiv.len(), 2);
        assert_eq!(arxiv[0].id, "arxiv_api");
        assert_eq!(
            arxiv[0].mirror_url,
            "https://export.arxiv.org/api/query?id_list=2401.12345v2"
        );
        assert_eq!(arxiv[1].id, "ar5iv");
        assert_eq!(
            arxiv[1].mirror_url,
            "https://ar5iv.labs.arxiv.org/html/2401.12345v2"
        );

        let gh_blob = router
            .resolve_candidates("https://github.com/iiinno/RustScrapling/blob/main/README.md");
        assert_eq!(gh_blob.len(), 2);
        assert_eq!(gh_blob[0].id, "github_raw");
        assert_eq!(
            gh_blob[0].mirror_url,
            "https://api.github.com/repos/iiinno/RustScrapling/contents/README.md?ref=main"
        );
        assert_eq!(
            gh_blob[0].headers.get("Accept").map(String::as_str),
            Some("application/vnd.github.raw+json")
        );
        assert_eq!(gh_blob[1].id, "github_raw_cdn");
        assert_eq!(
            gh_blob[1].mirror_url,
            "https://raw.githubusercontent.com/iiinno/RustScrapling/main/README.md"
        );

        let gh_repo = router.resolve_candidates("https://github.com/iiinno/RustScrapling");
        assert_eq!(gh_repo.len(), 1);
        assert_eq!(gh_repo[0].id, "github_api_repo");
        assert_eq!(
            gh_repo[0].mirror_url,
            "https://api.github.com/repos/iiinno/RustScrapling"
        );

        let gh_issue =
            router.resolve_candidates("https://github.com/iiinno/RustScrapling/issues/303");
        assert_eq!(gh_issue.len(), 1);
        assert_eq!(gh_issue[0].id, "github_api_issue");
        assert_eq!(
            gh_issue[0].mirror_url,
            "https://api.github.com/repos/iiinno/RustScrapling/issues/303"
        );

        let gh_rel = router.resolve_candidates("https://github.com/iiinno/RustScrapling/releases");
        assert_eq!(gh_rel.len(), 1);
        assert_eq!(gh_rel[0].id, "github_releases_atom");

        // Unrelated URL returns no candidates.
        assert!(router
            .resolve_candidates("https://example.com/article")
            .is_empty());
    }

    #[test]
    fn toml_override_replaces_url_priority_and_disables_mirrors() {
        let toml = r#"
default_max_concurrent = 3
cooldown_secs = 60
failure_threshold = 1

[[mirrors]]
id = "fxtwitter"
platform = "x"
template = "https://mirror.internal/fx/{user}/status/{id}"
format = "fxtwitter_json"
priority = 50
enabled = true

[[mirrors]]
id = "twitter_syndication"
platform = "x"
template = "https://cdn.syndication.twimg.com/tweet-result?id={id}&lang=en"
format = "syndication_json"
priority = 5
enabled = true

[[mirrors]]
id = "twitter_oembed"
platform = "x"
template = "https://publish.twitter.com/oembed?url={url_encoded}"
format = "oembed_json"
priority = 30
enabled = false
"#;
        let cfg = MirrorConfig::from_toml_str(toml).expect("parse mirror config");
        let router = MirrorRouter::from_config(cfg).expect("build router");
        let cands = router.resolve_candidates("https://x.com/alice/status/42");
        assert_eq!(cands.len(), 2);
        assert_eq!(cands[0].id, "twitter_syndication");
        assert_eq!(cands[1].id, "fxtwitter");
        assert_eq!(
            cands[1].mirror_url,
            "https://mirror.internal/fx/alice/status/42"
        );
    }

    #[test]
    fn health_cooldown_demotes_failing_mirror_and_recovers_on_success() {
        let router = MirrorRouter::from_config(MirrorConfig {
            cooldown_secs: 60,
            failure_threshold: 2,
            ..MirrorConfig::default()
        })
        .unwrap();

        let url = "https://news.ycombinator.com/item?id=12345";
        assert_eq!(router.ordered_candidates(url)[0].id, "hn_algolia");

        router.record_failure("hn_algolia", false);
        assert_eq!(router.ordered_candidates(url)[0].id, "hn_algolia");

        // Second consecutive failure demotes hn_algolia into cooldown.
        router.record_failure("hn_algolia", false);
        let after = router.ordered_candidates(url);
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].id, "hn_firebase");

        // Success clears cooldown.
        router.record_success("hn_algolia");
        assert_eq!(router.ordered_candidates(url)[0].id, "hn_algolia");
    }

    #[test]
    fn renders_fxtwitter_reddit_hn_arxiv_github_payloads() {
        let fx = br#"{"tweet":{"text":"Rust 1.90 is out!","author":{"name":"Rust","screen_name":"rustlang"},"likes":99,"retweets":12,"replies":4}}"#;
        let (fx_html, ct) = render_mirror_payload(
            MirrorFormat::FxtwitterJson,
            fx,
            "https://x.com/rustlang/status/1",
            "https://api.fxtwitter.com/rustlang/status/1",
        )
        .unwrap();
        assert_eq!(ct, "text/html; charset=utf-8");
        let fx_str = String::from_utf8(fx_html).unwrap();
        assert!(fx_str.contains("Rust 1.90 is out!"));
        assert!(fx_str.contains("@rustlang"));

        let reddit = br#"[{"data":{"children":[{"data":{"title":"Borrow checker tips","subreddit_name_prefixed":"r/rust","author":"ferris","score":42,"selftext":"Use slices."}}]}},{"data":{"children":[{"kind":"t1","data":{"author":"crab","score":7,"body":"Great advice!"}}]}}]"#;
        let (rd_html, _) = render_mirror_payload(
            MirrorFormat::RedditJson,
            reddit,
            "https://www.reddit.com/r/rust/comments/abc/tips",
            "https://old.reddit.com/r/rust/comments/abc/tips.json",
        )
        .unwrap();
        let rd_str = String::from_utf8(rd_html).unwrap();
        assert!(rd_str.contains("Borrow checker tips"));
        assert!(rd_str.contains("Great advice!"));

        let hn = br#"{"id":42,"title":"Show HN: RustScrapling","author":"pg","points":123,"children":[{"author":"alice","text":"<p>Clean router</p>","children":[]}]}"#;
        let (hn_html, _) = render_mirror_payload(
            MirrorFormat::HnAlgoliaJson,
            hn,
            "https://news.ycombinator.com/item?id=42",
            "https://hn.algolia.com/api/v1/items/42",
        )
        .unwrap();
        let hn_str = String::from_utf8(hn_html).unwrap();
        assert!(hn_str.contains("Show HN: RustScrapling"));
        assert!(hn_str.contains("Clean router"));

        let arxiv = br#"<feed><entry><title>Attention Is All You Need</title><summary>We propose a new architecture.</summary><published>2017-06-12T00:00:00Z</published><author><name>Ashish Vaswani</name></author></entry></feed>"#;
        let (ax_html, _) = render_mirror_payload(
            MirrorFormat::ArxivAtom,
            arxiv,
            "https://arxiv.org/abs/1706.03762",
            "https://export.arxiv.org/api/query?id_list=1706.03762",
        )
        .unwrap();
        let ax_str = String::from_utf8(ax_html).unwrap();
        assert!(ax_str.contains("Attention Is All You Need"));
        assert!(ax_str.contains("Ashish Vaswani"));

        let gh = br#"{"full_name":"iiinno/RustScrapling","description":"Fast Rust scraper","stargazers_count":500,"forks_count":20,"language":"Rust"}"#;
        let (gh_html, _) = render_mirror_payload(
            MirrorFormat::GithubJson,
            gh,
            "https://github.com/iiinno/RustScrapling",
            "https://api.github.com/repos/iiinno/RustScrapling",
        )
        .unwrap();
        let gh_str = String::from_utf8(gh_html).unwrap();
        assert!(gh_str.contains("iiinno/RustScrapling"));
        assert!(gh_str.contains("Fast Rust scraper"));
    }

    #[test]
    fn twitter_syndication_token_matches_formula_across_x_url_forms() {
        let id = "1888888888888888888";
        let expected_scaled =
            ((1888888888888888888.0_f64 / 1e15) * std::f64::consts::PI * 1_000_000.0).round()
                as u64;
        let expected = format!("{expected_scaled:x}");
        assert_eq!(x_syndication_token(id), expected);
        assert_eq!(x_syndication_token("not-a-number"), "0");

        let router = MirrorRouter::default();
        for url in [
            format!("https://x.com/rustlang/status/{id}"),
            format!("https://x.com/i/web/status/{id}"),
            format!("https://twitter.com/i/status/{id}"),
        ] {
            let cands = router.resolve_candidates(&url);
            let synd = cands
                .iter()
                .find(|c| c.id == "twitter_syndication")
                .expect("twitter_syndication candidate");
            assert_eq!(
                synd.mirror_url,
                format!("https://cdn.syndication.twimg.com/tweet-result?id={id}&lang=en&token={expected}"),
                "for {url}"
            );
        }
    }

    #[test]
    fn tier05_routes_doi_and_wikipedia_and_maps_pacing_profiles() {
        let router = MirrorRouter::default();

        // DOI -> Crossref Polite Pool primary + OpenAlex free tier fallback
        let doi = router.resolve_candidates("https://doi.org/10.1038/s41586-021-03819-2");
        assert_eq!(doi.len(), 2);
        assert_eq!(doi[0].id, "crossref_doi");
        assert!(doi[0]
            .mirror_url
            .starts_with("https://api.crossref.org/works/10.1038/s41586-021-03819-2?mailto="));
        assert!(doi[0]
            .headers
            .get("User-Agent")
            .is_some_and(|ua| ua.contains("mailto:")));
        assert_eq!(doi[1].id, "openalex_doi");
        assert_eq!(
            doi[1].mirror_url,
            "https://api.openalex.org/works/https://doi.org/10.1038/s41586-021-03819-2"
        );

        // Wikipedia -> MediaWiki REST API (never deprecated api.wikimedia.org)
        let wiki =
            router.resolve_candidates("https://en.wikipedia.org/wiki/Rust_(programming_language)");
        assert_eq!(wiki.len(), 1);
        assert_eq!(wiki[0].id, "wikipedia_rest");
        assert_eq!(
            wiki[0].mirror_url,
            "https://en.wikipedia.org/w/rest.php/v1/page/Rust_(programming_language)"
        );
        assert!(!wiki[0].mirror_url.contains("api.wikimedia.org"));
        assert!(wiki[0]
            .headers
            .get("User-Agent")
            .is_some_and(|ua| ua.contains("RustScrapling")));

        // Mobile Wikipedia host maps cleanly to canonical lang REST endpoint.
        let wiki_m = router.resolve_candidates("https://ja.m.wikipedia.org/wiki/Rust");
        assert_eq!(wiki_m.len(), 1);
        assert_eq!(
            wiki_m[0].mirror_url,
            "https://ja.wikipedia.org/w/rest.php/v1/page/Rust"
        );

        // Pacing profiles match Tier 0.5 endpoints.
        assert_eq!(
            api_pacing_profile_for_url(&doi[0].mirror_url)
                .unwrap()
                .base_interval,
            rustscrapling_http::CROSSREF_POLITE_INTERVAL
        );
        assert_eq!(
            api_pacing_profile_for_url(&doi[1].mirror_url)
                .unwrap()
                .base_interval,
            rustscrapling_http::OPENALEX_FREE_INTERVAL
        );
        assert_eq!(
            api_pacing_profile_for_url(&wiki[0].mirror_url)
                .unwrap()
                .base_interval,
            rustscrapling_http::WIKIPEDIA_API_INTERVAL
        );
        assert_eq!(
            api_pacing_profile_for_url("https://export.arxiv.org/api/query?id_list=2401.00001")
                .unwrap()
                .base_interval,
            rustscrapling_http::ARXIV_API_INTERVAL
        );
    }

    #[test]
    fn renders_crossref_openalex_and_wikipedia_rest_payloads() {
        let cr = br#"{"message":{"DOI":"10.1038/test","title":["AlphaFold Protein Structure"],"author":[{"given":"John","family":"Jumper"}],"container-title":["Nature"],"published-print":{"date-parts":[[2021]]},"abstract":"<jats:p>Accurate protein folding.</jats:p>"}}"#;
        let (cr_html, ct) = render_mirror_payload(
            MirrorFormat::CrossrefJson,
            cr,
            "https://doi.org/10.1038/test",
            "https://api.crossref.org/works/10.1038/test?mailto=polite@rustscrapling.dev",
        )
        .unwrap();
        assert_eq!(ct, "text/html; charset=utf-8");
        let cr_str = String::from_utf8(cr_html).unwrap();
        assert!(cr_str.contains("AlphaFold Protein Structure"));
        assert!(cr_str.contains("John Jumper"));
        assert!(cr_str.contains("Accurate protein folding."));

        let oa = br#"{"display_name":"OpenAlex Paper","doi":"https://doi.org/10.1038/test","publication_year":2026,"cited_by_count":42,"authorships":[{"author":{"display_name":"Ada Lovelace"}}],"abstract_inverted_index":{"Fast":[0],"retrieval":[1],"works.":[2]}}"#;
        let (oa_html, _) = render_mirror_payload(
            MirrorFormat::OpenAlexJson,
            oa,
            "https://doi.org/10.1038/test",
            "https://api.openalex.org/works/https://doi.org/10.1038/test",
        )
        .unwrap();
        let oa_str = String::from_utf8(oa_html).unwrap();
        assert!(oa_str.contains("OpenAlex Paper"));
        assert!(oa_str.contains("Ada Lovelace"));
        assert!(oa_str.contains("Fast retrieval works."));

        let wp = br#"{"title":"Rust (programming language)","latest":{"timestamp":"2026-12-15T00:00:00Z"},"source":"Rust is a general-purpose programming language emphasizing performance and type safety."}"#;
        let (wp_html, _) = render_mirror_payload(
            MirrorFormat::WikipediaRestJson,
            wp,
            "https://en.wikipedia.org/wiki/Rust_(programming_language)",
            "https://en.wikipedia.org/w/rest.php/v1/page/Rust_(programming_language)",
        )
        .unwrap();
        let wp_str = String::from_utf8(wp_html).unwrap();
        assert!(wp_str.contains("Rust (programming language)"));
        assert!(wp_str.contains("performance and type safety"));
    }
}
