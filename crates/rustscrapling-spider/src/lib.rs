//! Bounded, restartable crawler with a fetcher supplied by the acquisition layer.
//! Its `crawl` callback emits each result immediately instead of retaining page bodies.

use futures_util::stream::{FuturesUnordered, StreamExt};
use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use url::Url;

mod cache;
mod links;
mod logging;
mod scheduler;
mod sessions;
mod templates;
pub use links::{canonical_url, LinkExtractor, LinkExtractorConfig, ProcessFn, IGNORED_EXTENSIONS};
pub use logging::{
    civil_from_days, format_timestamp, local_fields, CivilTime, LogFormat, SpiderLogLevel,
    SpiderLogger, DEFAULT_DATE_FORMAT, DEFAULT_LOGGING_FORMAT,
};
pub use scheduler::{
    CrawlStrategy, FingerprintOptions, QueuedEntry, ScheduledRequest, Scheduler, SchedulerConfig,
    SchedulerSnapshot,
};
pub use sessions::{
    configured_sessions, AddOptions, SessionConfigError, SessionError, SessionKind, SessionManager,
    SessionSet, SessionSpec, SessionStartReport, DEFAULT_SESSION,
};
pub use templates::*;

pub type FetchFuture<'a> = Pin<Box<dyn Future<Output = Result<FetchPage, String>> + Send + 'a>>;

/// An explicit failure for adapters that only implement the legacy URL-only API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpiderFetchError {
    Unsupported(&'static str),
    InvalidRequest(&'static str),
    SensitivePersistenceDenied,
    FrontierCapacityExceeded,
    /// `request.sid` names a session that `configure_sessions` never added.
    UnknownSession(String),
    Backend(String),
}

impl std::fmt::Display for SpiderFetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(feature) => write!(f, "unsupported spider request: {feature}"),
            Self::InvalidRequest(reason) => write!(f, "invalid spider request: {reason}"),
            Self::SensitivePersistenceDenied => write!(
                f,
                "cannot checkpoint request body or headers without persist_sensitive_requests opt-in"
            ),
            Self::FrontierCapacityExceeded => {
                write!(f, "spider request frontier payload exceeds 32 MiB")
            }
            Self::UnknownSession(id) => write!(
                f,
                "spider request names session '{id}', which configure_sessions did not add"
            ),
            Self::Backend(reason) => write!(f, "spider fetch failed: {reason}"),
        }
    }
}

impl std::error::Error for SpiderFetchError {}

/// Upstream `BLOCKED_CODES`: statuses that signal a blocked or throttled
/// response rather than a usable page.
pub const BLOCKED_CODES: [u16; 9] = [401, 403, 407, 429, 444, 500, 502, 503, 504];

/// Upstream `Spider.is_blocked` default detection. The parser hook can replace
/// it for a crawl that needs custom detection.
pub fn blocked_status(status: u16) -> bool {
    BLOCKED_CODES.contains(&status)
}

pub type RequestFetchFuture<'a> =
    Pin<Box<dyn Future<Output = Result<FetchPage, SpiderFetchError>> + Send + 'a>>;

/// Adapter for the HTTP / automatic acquisition crate. Tests use a deterministic mock.
pub trait Fetcher: Send + Sync {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a>;

    /// Override to support HTTP methods, bodies, and headers. A legacy fetcher
    /// must fail explicitly instead of silently turning a POST into a GET.
    fn fetch_request<'a>(&'a self, request: &'a SpiderRequest) -> RequestFetchFuture<'a> {
        Box::pin(async move {
            let mut normalized = request.clone();
            normalized.validate_fields()?;
            if !normalized.is_plain_get_transport() {
                return Err(SpiderFetchError::Unsupported(
                    "method, body, headers or request arguments require fetch_request support",
                ));
            }
            self.fetch(&normalized.url)
                .await
                .map_err(SpiderFetchError::Backend)
        })
    }
}

/// Adapter that connects the crawler to RustScrapling's HTTP / browser tier
/// policy. It can be shared across several crawler instances.
#[derive(Clone)]
pub struct AutoFetcher(pub rustscrapling_fetch::Fetcher);

impl Fetcher for AutoFetcher {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move {
            let request = SpiderRequest::new(url);
            self.fetch_request(&request)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn fetch_request<'a>(&'a self, request: &'a SpiderRequest) -> RequestFetchFuture<'a> {
        Box::pin(async move {
            let mut request = request.clone();
            request.validate_fields()?;
            if !request.session_kwargs.is_empty() {
                // Upstream hands these to the session object; the automatic
                // fetcher has no session to configure, so it must not pretend.
                return Err(SpiderFetchError::Unsupported(
                    "session kwargs require a session-aware fetcher",
                ));
            }
            let http_request = rustscrapling_http::HttpRequest {
                method: request.method.clone(),
                url: request.url.clone(),
                headers: request.headers.clone(),
                body: request.body.clone(),
            };
            // The browser backend only understands URL navigation. Keeping
            // rich requests on HTTP avoids losing headers or sending a GET
            // after a failed POST.
            let tier = if request.is_plain_get_transport() {
                rustscrapling_fetch::FetchTier::Auto
            } else {
                rustscrapling_fetch::FetchTier::Http
            };
            let response = self
                .0
                .fetch(http_request, tier)
                .await
                .map_err(|error| SpiderFetchError::Backend(error.to_string()))?;
            let content_type = response
                .headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("content-type"))
                .map(|(_, val)| val.to_ascii_lowercase())
                .unwrap_or_default();
            let (body, _charset) = response.text();
            Ok(FetchPage {
                status: response.status,
                url: response.final_url,
                content_type,
                body,
                headers: response.headers.into_iter().collect(),
            })
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FetchPage {
    pub status: u16,
    pub url: String,
    pub content_type: String,
    pub body: String,
    /// Response headers are available to the scheduler for Retry-After.
    /// Older JSON cache entries without this field remain readable.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
}

fn default_max_pages() -> usize {
    150
}
fn default_concurrency() -> usize {
    8
}
fn default_max_depth() -> usize {
    2
}
/// Upstream `Spider.__init__(interval=300.0)`.
fn default_checkpoint_interval_secs() -> f64 {
    300.0
}
fn default_logging_format() -> String {
    DEFAULT_LOGGING_FORMAT.to_string()
}
fn default_logging_date_format() -> String {
    DEFAULT_DATE_FORMAT.to_string()
}
fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CrawlSpec {
    pub start_urls: Vec<String>,
    pub template: CrawlTemplate,
    pub allowed_domains: Vec<String>,
    /// URL regular expressions controlling followed HTML links, comparable
    /// to CrawlSpider LinkExtractor allow/deny. Seeds are not filtered.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub link_allow: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub link_deny: Vec<String>,
    /// CSS selectors that scope followed links to matching subtrees
    /// (upstream `LinkExtractor.restrict_css`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub link_restrict_css: Vec<String>,
    /// XPath expressions that scope followed links to matching subtrees
    /// (upstream `LinkExtractor.restrict_xpath`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub link_restrict_xpath: Vec<String>,
    #[serde(default = "default_max_pages")]
    pub max_pages: usize,
    #[serde(default = "default_max_depth")]
    pub max_depth: usize,
    #[serde(default = "default_concurrency")]
    pub concurrency: usize,
    pub obey_robots: bool,
    pub delay_ms: u64,
    /// Opt-in per-host pacing based on response latency and throttling status.
    /// Omitted/false is not serialized, retaining legacy checkpoint hashes.
    #[serde(skip_serializing_if = "is_false")]
    pub auto_throttle: bool,
    /// Replay previously fetched successful pages for extraction development.
    /// An independent crawl starts on every call; no checkpoint is consumed.
    #[serde(skip_serializing_if = "is_false")]
    pub development_mode: bool,
    /// Explicit permission to store request bodies and headers in plaintext
    /// in owner-only checkpoint files. Omitted/false preserves old spec hashes.
    #[serde(skip_serializing_if = "is_false")]
    pub persist_sensitive_requests: bool,
    /// Optional private on-disk cache root (defaults to crawldir/dev-cache or
    /// .rustscrapling-dev-cache relative to the current directory).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub development_cache_dir: Option<PathBuf>,
    pub crawldir: Option<PathBuf>,
    /// Duplicate-filter identity: also fingerprint cookies and metadata
    /// (upstream `fp_include_kwargs`).
    pub fp_include_kwargs: bool,
    /// Duplicate-filter identity: also fingerprint headers (upstream
    /// `fp_include_headers`). Enabled by default so requests that differ only in
    /// headers stay distinct, which legacy RustScrapling crawl state assumed.
    pub fp_include_headers: bool,
    /// Duplicate-filter identity: keep URL fragments (upstream
    /// `fp_keep_fragments`).
    pub fp_keep_fragments: bool,
    /// Queue order for equal priorities (upstream `crawl_strategy`).
    pub crawl_strategy: CrawlStrategy,
    /// How often a blocked response may be retried (upstream
    /// `max_blocked_retries`, whose default is 3). 0 keeps the previous
    /// behaviour of never retrying, so existing specifications are unchanged.
    pub max_blocked_retries: u32,
    /// Seconds between periodic checkpoint saves (upstream `Spider.interval`,
    /// default 300). 0 turns the periodic save off, and the pause/stop/final
    /// saves still happen; negative values are refused, like
    /// `CheckpointManager`.
    ///
    /// Not serialized: it changes when state is written, never which crawl the
    /// state belongs to, so existing checkpoint hashes stay valid.
    #[serde(default = "default_checkpoint_interval_secs", skip_serializing)]
    pub checkpoint_interval_secs: f64,
    /// Upstream `Spider.logging_level` (default `DEBUG`); see [`SpiderLogger`].
    #[serde(default, skip_serializing)]
    pub logging_level: SpiderLogLevel,
    /// Upstream `Spider.logging_format`.
    #[serde(default = "default_logging_format", skip_serializing)]
    pub logging_format: String,
    /// Upstream `Spider.logging_date_format`.
    #[serde(default = "default_logging_date_format", skip_serializing)]
    pub logging_date_format: String,
    /// Upstream `Spider.log_file`: every record is appended there too.
    #[serde(default, skip_serializing)]
    pub log_file: Option<PathBuf>,
}

impl Default for CrawlSpec {
    fn default() -> Self {
        Self {
            start_urls: Vec::new(),
            template: CrawlTemplate::default(),
            allowed_domains: Vec::new(),
            link_allow: Vec::new(),
            link_deny: Vec::new(),
            link_restrict_css: Vec::new(),
            link_restrict_xpath: Vec::new(),
            max_pages: default_max_pages(),
            max_depth: default_max_depth(),
            concurrency: default_concurrency(),
            obey_robots: false,
            delay_ms: 0,
            auto_throttle: false,
            development_mode: false,
            persist_sensitive_requests: false,
            development_cache_dir: None,
            crawldir: None,
            fp_include_kwargs: false,
            fp_include_headers: true,
            fp_keep_fragments: false,
            crawl_strategy: CrawlStrategy::Bfs,
            max_blocked_retries: 0,
            checkpoint_interval_secs: default_checkpoint_interval_secs(),
            logging_level: SpiderLogLevel::default(),
            logging_format: default_logging_format(),
            logging_date_format: default_logging_date_format(),
            log_file: None,
        }
    }
}

impl CrawlSpec {
    /// Fingerprint options for the scheduler's duplicate filter.
    pub fn fingerprint_options(&self) -> FingerprintOptions {
        FingerprintOptions {
            include_kwargs: self.fp_include_kwargs,
            include_headers: self.fp_include_headers,
            keep_fragments: self.fp_keep_fragments,
        }
    }

    pub fn from_toml(text: &str) -> Result<Self, String> {
        let spec: Self = toml::from_str(text).map_err(|e| format!("invalid crawler TOML: {e}"))?;
        spec.validate()?;
        Ok(spec)
    }

    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, String> {
        let source =
            std::fs::read_to_string(path).map_err(|e| format!("reading crawl spec: {e}"))?;
        Self::from_toml(&source)
    }

    fn validate(&self) -> Result<(), String> {
        if self.start_urls.is_empty() {
            return Err("start_urls must not be empty".into());
        }
        if !(1..=64).contains(&self.concurrency) {
            return Err("concurrency must be 1..=64".into());
        }
        if self.max_pages == 0 || self.max_pages > 1_000_000 {
            return Err("max_pages must be 1..=1000000".into());
        }
        // Upstream `CheckpointManager`: a negative interval is a `ValueError`,
        // and a non-finite one cannot schedule anything.
        if !self.checkpoint_interval_secs.is_finite() || self.checkpoint_interval_secs < 0.0 {
            return Err("Checkpoints interval must be equal or greater than 0.".into());
        }
        // Upstream `logging_formatter.format(...)` raises on an unknown
        // placeholder, so a specification cannot carry an unusable format.
        LogFormat::new(
            self.logging_format.clone(),
            self.logging_date_format.clone(),
        )
        .map_err(|error| format!("invalid logging configuration: {error}"))?;
        // Rust's regex engine has no catastrophic backtracking; still bound
        // untrusted specifications so compilation cannot exhaust memory.
        for (name, patterns) in [
            ("link_allow", &self.link_allow),
            ("link_deny", &self.link_deny),
        ] {
            if patterns.len() > 64 {
                return Err(format!("{name} supports at most 64 regex patterns"));
            }
            for pattern in patterns {
                if pattern.len() > 1024 {
                    return Err(format!("{name} regex exceeds 1024 bytes"));
                }
                regex::RegexBuilder::new(pattern)
                    .size_limit(1 << 20)
                    .build()
                    .map_err(|err| format!("invalid {name} regex: {err}"))?;
            }
        }
        // Link scopes are CSS/XPath, compiled by the selector layer on first
        // use; bound their size so a hostile spec cannot exhaust memory.
        for (name, patterns) in [
            ("link_restrict_css", &self.link_restrict_css),
            ("link_restrict_xpath", &self.link_restrict_xpath),
        ] {
            if patterns.len() > 64 {
                return Err(format!("{name} supports at most 64 patterns"));
            }
            if patterns.iter().any(|pattern| pattern.len() > 1024) {
                return Err(format!("{name} pattern exceeds 1024 bytes"));
            }
        }
        for seed in &self.start_urls {
            valid_url(seed)?;
        }
        Ok(())
    }
}

/// Compiled once per crawl, never once per HTML link.
struct LinkRules {
    allow: Vec<regex::Regex>,
    deny: Vec<regex::Regex>,
    /// Upstream `LinkExtractor` used for followed HTML links. It adds the
    /// ignored-extension filter, canonicalization and HTML5 whitespace
    /// stripping on top of the allow/deny patterns.
    extractor: LinkExtractor,
}

impl LinkRules {
    fn compile(spec: &CrawlSpec) -> Result<Self, String> {
        let compile = |patterns: &[String]| {
            patterns
                .iter()
                .map(|s| {
                    regex::RegexBuilder::new(s)
                        .size_limit(1 << 20)
                        .build()
                        .map_err(|err| format!("invalid crawl link regex: {err}"))
                })
                .collect::<Result<Vec<_>, String>>()
        };
        let extractor = LinkExtractor::new(LinkExtractorConfig {
            allow: spec.link_allow.clone(),
            deny: spec.link_deny.clone(),
            restrict_css: spec.link_restrict_css.clone(),
            restrict_xpath: spec.link_restrict_xpath.clone(),
            ..LinkExtractorConfig::default()
        })
        .map_err(|err| err.to_string())?;
        Ok(Self {
            allow: compile(&spec.link_allow)?,
            deny: compile(&spec.link_deny)?,
            extractor,
        })
    }

    fn permitted(&self, url: &Url) -> bool {
        let raw = url.as_str();
        (self.allow.is_empty() || self.allow.iter().any(|rule| rule.is_match(raw)))
            && !self.deny.iter().any(|rule| rule.is_match(raw))
    }

    fn extractor(&self) -> &LinkExtractor {
        &self.extractor
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CrawlItem {
    pub url: String,
    pub depth: usize,
    pub status: Option<u16>,
    pub links: Vec<String>,
    pub error: Option<String>,
    pub body: Option<String>,
    /// Name of the parser callback requested by the originating
    /// [`SpiderRequest`] (upstream `Request.callback`); `None` means `parse`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callback: Option<String>,
    /// Metadata carried from the originating request (upstream `meta`).
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub meta: serde_json::Map<String, serde_json::Value>,
}

impl CrawlItem {
    /// The response upstream hands to a callback: the page body and URL with
    /// `origin` attached as `response.request`, so `Response::follow` can build
    /// the next request from the same context upstream uses.
    ///
    /// The crawl item keeps only the page, so the caller passes the request the
    /// page came from (`SpiderParser::parse_response` receives it). The body is
    /// parsed into the arena DOM once, as `Response::new` does.
    pub fn response(
        &self,
        origin: &SpiderRequest,
    ) -> Result<rustscrapling_fetch::response::Response, SpiderFetchError> {
        let status = self.status.ok_or(SpiderFetchError::InvalidRequest(
            "the page has no response status to build a response from",
        ))?;
        let mut init = rustscrapling_fetch::response::ResponseInit::new(
            &self.url,
            self.body.as_deref().unwrap_or_default().as_bytes(),
            status,
            "",
        );
        init.method = &origin.method;
        init.meta = self
            .meta
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        rustscrapling_fetch::response::Response::new(init)
            .map(|response| response.with_request(origin.follow_context()))
            .map_err(|error| SpiderFetchError::Backend(error.to_string()))
    }
}

/// A follow-up URL yielded from a custom spider parser. Relative URLs are
/// resolved against the final fetched URL; all normal crawl limits apply.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpiderRequest {
    pub url: String,
    #[serde(default = "default_request_method")]
    pub method: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<Vec<u8>>,
    #[serde(default, skip_serializing_if = "is_zero_priority")]
    pub priority: i32,
    /// Parser callback name for the response (upstream `callback`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callback: Option<String>,
    /// Arbitrary JSON metadata handed to the response (upstream `meta`).
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub meta: serde_json::Map<String, serde_json::Value>,
    /// Bypass duplicate filtering (upstream `dont_filter`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub dont_filter: bool,
    /// Request cookies sent as a `Cookie` header (upstream `cookies`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cookies: BTreeMap<String, String>,
    /// How often this request was already retried after a blocked response
    /// (upstream `Request._retry_count`).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub retry_count: u32,
    /// Session this request is fetched through (upstream `Request.sid`). Empty
    /// means the default session of `configure_sessions`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sid: String,
    /// Query parameters merged into the URL (upstream `params` request kwarg).
    /// The merge is order-independent and replaces an existing key in place, so
    /// applying it twice yields the same URL.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, serde_json::Value>,
    /// Other per-request session arguments (upstream `Request._session_kwargs`).
    /// A session-aware fetcher interprets them; `AutoFetcher` rejects them
    /// instead of silently fetching without them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub session_kwargs: BTreeMap<String, serde_json::Value>,
}

impl std::fmt::Debug for SpiderRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpiderRequest")
            .field("url", &"<redacted>")
            .field("method", &self.method)
            .field("header_names", &self.headers.keys().collect::<Vec<_>>())
            .field("body_bytes", &self.body.as_ref().map(Vec::len))
            .field("priority", &self.priority)
            .field("callback", &self.callback)
            .field("meta_keys", &self.meta.keys().collect::<Vec<_>>())
            .field("dont_filter", &self.dont_filter)
            .field("cookie_names", &self.cookies.keys().collect::<Vec<_>>())
            .field("retry_count", &self.retry_count)
            .field("sid", &self.sid)
            .field("param_names", &self.params.keys().collect::<Vec<_>>())
            .field(
                "session_kwarg_names",
                &self.session_kwargs.keys().collect::<Vec<_>>(),
            )
            .finish()
    }
}

fn default_request_method() -> String {
    "GET".into()
}

fn is_zero_priority(priority: &i32) -> bool {
    *priority == 0
}

fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

impl SpiderRequest {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            method: default_request_method(),
            headers: BTreeMap::new(),
            body: None,
            priority: 0,
            callback: None,
            meta: serde_json::Map::new(),
            dont_filter: false,
            cookies: BTreeMap::new(),
            retry_count: 0,
            sid: String::new(),
            params: BTreeMap::new(),
            session_kwargs: BTreeMap::new(),
        }
    }

    /// Upstream `Request.copy`: an independent copy, keeping retry state.
    pub fn copy(&self) -> Self {
        self.clone()
    }

    /// Upstream `Request.domain`: the network location of the URL, including a
    /// non-default port. `None` when the URL cannot be parsed.
    pub fn domain(&self) -> Option<String> {
        let url = Url::parse(&self.url).ok()?;
        let host = url.host_str()?;
        Some(match url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        })
    }

    /// Upstream `Request.update_fingerprint`: the identity used by the
    /// duplicate filter. RustScrapling does not cache the digest (upstream
    /// keeps it in `_fp`), so a request stays plain serializable state.
    ///
    /// The hashed inputs are upstream's: `sid`, the request body (upstream
    /// `data`/`json`), the method, the canonicalized URL with `params` merged,
    /// plus the session arguments when `include_kwargs` is set and the headers
    /// when `include_headers` is set. `meta` is not part of the identity, just
    /// like upstream, where it is not a session kwarg.
    pub fn update_fingerprint(&self, options: FingerprintOptions) -> String {
        let merged = self.merged_url();
        let url = canonical_url(
            merged.as_deref().unwrap_or(&self.url),
            options.keep_fragments,
        )
        .unwrap_or_else(|| self.url.clone());
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"rustscrapling-spider-fingerprint-v1\0");
        let mut field = |value: &[u8]| {
            hasher.update(&(value.len() as u64).to_le_bytes());
            hasher.update(value);
        };
        field(self.sid.as_bytes());
        field(self.body.as_deref().unwrap_or_default());
        // Upstream reads the method from the session kwargs verbatim; the
        // crawler normalizes it when the request is validated, so no extra
        // normalization happens here.
        field(self.method.as_bytes());
        field(url.as_bytes());
        if options.include_kwargs {
            // Upstream `include_kwargs`: every session kwarg except `data` and
            // `json` (both already folded into the body), with keys lowercased
            // and values in a stable JSON representation, sorted by key.
            let mut kwargs: Vec<(String, String)> = Vec::new();
            for (name, value) in &self.session_kwargs {
                let name = name.to_ascii_lowercase();
                if name == "data" || name == "json" {
                    continue;
                }
                kwargs.push((name, stable_value_repr(value)));
            }
            if !self.cookies.is_empty() {
                kwargs.push(("cookies".into(), stable_map_repr(&self.cookies)));
            }
            if !self.params.is_empty() {
                kwargs.push(("params".into(), stable_map_repr(&self.params)));
            }
            if !self.headers.is_empty() {
                kwargs.push(("headers".into(), stable_map_repr(&self.headers)));
            }
            kwargs.sort();
            field(&(kwargs.len() as u64).to_le_bytes());
            for (name, value) in &kwargs {
                field(name.as_bytes());
                field(value.as_bytes());
            }
        }
        if options.include_headers {
            let mut headers: Vec<(String, &str)> = self
                .headers
                .iter()
                .map(|(name, value)| (name.to_ascii_lowercase(), value.as_str()))
                .collect();
            headers.sort_unstable();
            field(&(headers.len() as u64).to_le_bytes());
            for (name, value) in &headers {
                field(name.as_bytes());
                field(value.as_bytes());
            }
        }
        hasher.finalize().to_hex().to_string()
    }

    /// Parser callback to run for the response.
    pub fn callback(mut self, name: impl Into<String>) -> Self {
        self.callback = Some(name.into());
        self
    }

    pub fn meta(mut self, key: impl Into<String>, value: serde_json::Value) -> Self {
        self.meta.insert(key.into(), value);
        self
    }

    pub fn dont_filter(mut self, dont_filter: bool) -> Self {
        self.dont_filter = dont_filter;
        self
    }

    pub fn cookie(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.cookies.insert(name.into(), value.into());
        self
    }

    pub fn method(mut self, method: impl Into<String>) -> Self {
        self.method = method.into();
        self
    }

    /// Upstream `Request(url, sid=...)`: fetch through the named session.
    pub fn sid(mut self, sid: impl Into<String>) -> Self {
        self.sid = sid.into();
        self
    }

    /// Upstream `Request(url, params=...)`: extra query parameters. They are
    /// merged into the URL before fetching, like upstream `update_url_params`.
    pub fn param(mut self, name: impl Into<String>, value: impl Into<serde_json::Value>) -> Self {
        self.params.insert(name.into(), value.into());
        self
    }

    /// Upstream `Request(url, **kwargs)`: a per-request session argument that
    /// only a session-aware fetcher can honor.
    pub fn session_kwarg(
        mut self,
        name: impl Into<String>,
        value: impl Into<serde_json::Value>,
    ) -> Self {
        self.session_kwargs.insert(name.into(), value.into());
        self
    }

    /// Upstream `Request(url, json=...)`: serialize the payload into the body.
    pub fn json<T: serde::Serialize>(mut self, value: T) -> Result<Self, String> {
        let body =
            serde_json::to_vec(&value).map_err(|error| format!("invalid json body: {error}"))?;
        self.body = Some(body);
        Ok(self)
    }

    /// Upstream `Request(url, data=...)` for a byte payload (a string payload
    /// goes through [`SpiderRequest::form`] when it is a mapping).
    pub fn data(mut self, value: impl Into<Vec<u8>>) -> Self {
        self.body = Some(value.into());
        self
    }

    /// Upstream `Request(url, data={...})`: URL-encoded form body.
    pub fn form(mut self, pairs: &[(&str, &str)]) -> Self {
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        for (name, value) in pairs {
            serializer.append_pair(name, value);
        }
        self.body = Some(serializer.finish().into_bytes());
        self
    }

    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name.into(), value.into());
        self
    }

    pub fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = Some(body.into());
        self
    }

    pub fn priority(mut self, priority: i32) -> Self {
        self.priority = priority;
        self
    }

    /// Mark how often this request was retried (upstream `_retry_count`).
    pub fn retry_count(mut self, retry_count: u32) -> Self {
        self.retry_count = retry_count;
        self
    }

    /// The priority is a scheduler hint; it cannot change HTTP identity.
    /// Query parameters do change the URL, and session arguments change how the
    /// request is fetched, so both go through `fetch_request`.
    fn is_plain_get_transport(&self) -> bool {
        self.method == "GET"
            && self.headers.is_empty()
            && self.body.is_none()
            && self.cookies.is_empty()
            && self.params.is_empty()
            && self.session_kwargs.is_empty()
    }

    /// The URL with `params` merged, the way upstream `update_url_params`
    /// appends them: an existing key is replaced in place, arrays repeat the
    /// key, and everything else keeps its position. `None` when the URL cannot
    /// be parsed or a parameter value cannot be encoded.
    pub fn merged_url(&self) -> Option<String> {
        if self.params.is_empty() {
            return Some(self.url.clone());
        }
        let url = Url::parse(&self.url).ok()?;
        let mut pairs: Vec<(String, String)> = url
            .query_pairs()
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect();
        pairs.retain(|(name, _)| !self.params.contains_key(name));
        for (name, value) in &self.params {
            for encoded in param_values(value)? {
                pairs.push((name.clone(), encoded));
            }
        }
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        for (name, value) in &pairs {
            serializer.append_pair(name, value);
        }
        let query = serializer.finish();
        let mut merged = url;
        merged.set_query((!query.is_empty()).then_some(query.as_str()));
        Some(merged.to_string())
    }

    /// Whether the request carries anything beyond the legacy
    /// `[url, depth]` checkpoint shape.
    fn is_legacy_shape(&self) -> bool {
        self.is_plain_get_transport()
            && self.priority == 0
            && self.callback.is_none()
            && self.meta.is_empty()
            && !self.dont_filter
            && self.retry_count == 0
    }

    /// Fold `cookies` into a `Cookie` header for the transport layer.
    fn with_cookie_header(mut self) -> Result<Self, SpiderFetchError> {
        if self.cookies.is_empty() {
            return Ok(self);
        }
        let mut pairs = Vec::new();
        for (name, value) in &self.cookies {
            if name.is_empty()
                || name.bytes().any(|b| {
                    matches!(b, b';' | b'=' | b'\r' | b'\n' | b'\0') || b.is_ascii_whitespace()
                })
                || value
                    .bytes()
                    .any(|b| matches!(b, b';' | b'\r' | b'\n' | b'\0'))
            {
                return Err(SpiderFetchError::InvalidRequest("invalid request cookies"));
            }
            pairs.push(format!("{name}={value}"));
        }
        let existing = self
            .headers
            .keys()
            .find(|key| key.eq_ignore_ascii_case("cookie"))
            .cloned();
        if let Some(key) = existing {
            let prior = self.headers.remove(&key).unwrap_or_default();
            pairs.insert(0, prior);
        }
        self.headers.insert("Cookie".into(), pairs.join("; "));
        self.cookies.clear();
        Ok(self)
    }

    fn validate_fields(&mut self) -> Result<(), SpiderFetchError> {
        if self.method.is_empty()
            || self.method.len() > 32
            || !self
                .method
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
        {
            return Err(SpiderFetchError::InvalidRequest("invalid HTTP method"));
        }
        self.method.make_ascii_uppercase();
        if !self.params.is_empty() {
            self.url = self.merged_url().ok_or(SpiderFetchError::InvalidRequest(
                "query parameter values must be strings, numbers, booleans or arrays of them",
            ))?;
        }
        if self
            .body
            .as_ref()
            .is_some_and(|body| body.len() > 8 * 1024 * 1024)
        {
            return Err(SpiderFetchError::InvalidRequest("body exceeds 8 MiB"));
        }
        let mut header_names = HashSet::new();
        if self.headers.len() > 64
            || self.headers.iter().any(|(name, value)| {
                name.is_empty()
                    || name.len() > 256
                    || !name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
                    || value.len() > 8192
                    || value
                        .bytes()
                        .any(|byte| matches!(byte, b'\r' | b'\n' | b'\0'))
                    || !header_names.insert(name.to_ascii_lowercase())
            })
        {
            return Err(SpiderFetchError::InvalidRequest("invalid request headers"));
        }
        Ok(())
    }

    fn ensure_checkpoint_privacy(&self, spec: &CrawlSpec) -> Result<(), SpiderFetchError> {
        if spec.crawldir.is_some()
            && !spec.development_mode
            && !spec.persist_sensitive_requests
            && (self.body.is_some() || !self.headers.is_empty() || !self.cookies.is_empty())
        {
            return Err(SpiderFetchError::SensitivePersistenceDenied);
        }
        Ok(())
    }
}

/// Upstream `response.request`: the context `Response.follow` inherits the
/// session id, callback, priority, metadata and session arguments from.
///
/// The spider models `headers`, `cookies`, `method`, `params` and the body as
/// fields, while upstream keeps `headers` and `cookies` among
/// `Request._session_kwargs` (where `follow` inherits them). They are folded
/// back into the mapping here; `method`, the body and `params` stay out, which
/// is what upstream `_NON_INHERITABLE_KWARGS` drops anyway. A `headers` or
/// `cookies` entry already present in `session_kwargs` is kept verbatim: a
/// session-aware request that set it explicitly owns that value.
impl SpiderRequest {
    pub fn follow_context(&self) -> rustscrapling_fetch::response::RequestContext {
        let mut session_kwargs = self.session_kwargs.clone();
        if !self.headers.is_empty() && !session_kwargs.contains_key("headers") {
            session_kwargs.insert("headers".into(), header_object(&self.headers));
        }
        if !self.cookies.is_empty() && !session_kwargs.contains_key("cookies") {
            session_kwargs.insert("cookies".into(), header_object(&self.cookies));
        }
        rustscrapling_fetch::response::RequestContext {
            url: self.url.clone(),
            sid: self.sid.clone(),
            callback: self.callback.clone(),
            priority: self.priority,
            meta: self
                .meta
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            session_kwargs,
        }
    }
}

fn header_object(headers: &BTreeMap<String, String>) -> serde_json::Value {
    serde_json::Value::Object(
        headers
            .iter()
            .map(|(name, value)| (name.clone(), serde_json::Value::String(value.clone())))
            .collect(),
    )
}

/// Build the spider request upstream `Response.follow` returns.
///
/// The session arguments of the followed request are mapped back onto the
/// fields the spider models (`headers`, `cookies`, `method`, `params`, the
/// body); everything else (`extra_headers`, `google_search`, `proxy`,
/// `timeout`, `files`, `multipart`, …) stays in `session_kwargs` for a
/// session-aware fetcher, which `AutoFetcher` refuses with a typed error
/// instead of silently fetching without it. A value whose shape upstream's
/// transport could interpret but the spider cannot is refused rather than
/// dropped.
impl TryFrom<rustscrapling_fetch::response::FollowRequest> for SpiderRequest {
    type Error = SpiderFetchError;

    fn try_from(
        follow: rustscrapling_fetch::response::FollowRequest,
    ) -> Result<Self, SpiderFetchError> {
        let rustscrapling_fetch::response::FollowRequest {
            url,
            sid,
            callback,
            priority,
            dont_filter,
            meta,
            mut session_kwargs,
        } = follow;
        let mut request = SpiderRequest::new(url);
        request.sid = sid;
        request.callback = callback;
        request.priority = priority;
        request.dont_filter = dont_filter;
        request.meta = meta.into_iter().collect();
        if let Some(method) = take_string(&mut session_kwargs, "method")? {
            request.method = method;
        }
        if let Some(headers) = take_string_map(&mut session_kwargs, "headers")? {
            request.headers = headers;
        }
        if let Some(cookies) = take_string_map(&mut session_kwargs, "cookies")? {
            request.cookies = cookies;
        }
        if let Some(params) = take_object(&mut session_kwargs, "params")? {
            request.params = params.into_iter().collect();
        }
        // Upstream `json=` wins over `data=` when both are given.
        if let Some(payload) = session_kwargs.remove("json") {
            request.body = Some(serde_json::to_vec(&payload).map_err(|error| {
                SpiderFetchError::Backend(format!(
                    "cannot serialize the followed json body: {error}"
                ))
            })?);
        } else if let Some(payload) = session_kwargs.remove("data") {
            request.body = Some(follow_body(payload)?);
        }
        request.session_kwargs = session_kwargs;
        Ok(request)
    }
}

fn take_string(
    kwargs: &mut BTreeMap<String, serde_json::Value>,
    name: &str,
) -> Result<Option<String>, SpiderFetchError> {
    match kwargs.remove(name) {
        None => Ok(None),
        Some(serde_json::Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(SpiderFetchError::InvalidRequest(
            "a followed request argument has an unsupported shape",
        )),
    }
}

fn take_object(
    kwargs: &mut BTreeMap<String, serde_json::Value>,
    name: &str,
) -> Result<Option<serde_json::Map<String, serde_json::Value>>, SpiderFetchError> {
    match kwargs.remove(name) {
        None => Ok(None),
        Some(serde_json::Value::Object(map)) => Ok(Some(map)),
        Some(_) => Err(SpiderFetchError::InvalidRequest(
            "a followed request argument has an unsupported shape",
        )),
    }
}

fn take_string_map(
    kwargs: &mut BTreeMap<String, serde_json::Value>,
    name: &str,
) -> Result<Option<BTreeMap<String, String>>, SpiderFetchError> {
    let Some(map) = take_object(kwargs, name)? else {
        return Ok(None);
    };
    let mut pairs = BTreeMap::new();
    for (key, value) in map {
        match value {
            serde_json::Value::String(value) => {
                pairs.insert(key, value);
            }
            _ => {
                return Err(SpiderFetchError::InvalidRequest(
                    "followed request headers and cookies must be strings",
                ))
            }
        }
    }
    Ok(Some(pairs))
}

/// Upstream `data=`: a string is the body verbatim, a mapping is URL-encoded
/// the way the transport layer would send it.
fn follow_body(payload: serde_json::Value) -> Result<Vec<u8>, SpiderFetchError> {
    match payload {
        serde_json::Value::String(text) => Ok(text.into_bytes()),
        serde_json::Value::Object(map) => {
            let mut serializer = url::form_urlencoded::Serializer::new(String::new());
            for (name, value) in map {
                match value {
                    serde_json::Value::String(text) => serializer.append_pair(&name, &text),
                    serde_json::Value::Number(number) => {
                        serializer.append_pair(&name, &number.to_string())
                    }
                    serde_json::Value::Bool(flag) => {
                        serializer.append_pair(&name, if flag { "True" } else { "False" })
                    }
                    _ => {
                        return Err(SpiderFetchError::InvalidRequest(
                            "a followed form body only takes string, number or boolean values",
                        ))
                    }
                };
            }
            Ok(serializer.finish().into_bytes())
        }
        _ => Err(SpiderFetchError::InvalidRequest(
            "a followed request body must be a string or a mapping",
        )),
    }
}

/// Query values upstream `urlencode` would render: scalars as their text form,
/// arrays as one pair per item. Anything else is refused by
/// [`SpiderRequest::merged_url`] instead of being sent as an invented string.
fn param_values(value: &serde_json::Value) -> Option<Vec<String>> {
    match value {
        serde_json::Value::String(text) => Some(vec![text.clone()]),
        serde_json::Value::Bool(flag) => Some(vec![flag.to_string()]),
        serde_json::Value::Number(number) => Some(vec![number.to_string()]),
        serde_json::Value::Array(items) => {
            let mut values = Vec::new();
            for item in items {
                values.extend(param_values(item)?);
            }
            Some(values)
        }
        serde_json::Value::Null | serde_json::Value::Object(_) => None,
    }
}

/// Upstream `_stable_value_repr`: a JSON rendering with sorted keys, used to
/// fold a session kwarg into the fingerprint.
fn stable_value_repr(value: &serde_json::Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| String::new())
}

fn stable_map_repr<V: serde::Serialize>(map: &BTreeMap<String, V>) -> String {
    let value = serde_json::to_value(map).unwrap_or(serde_json::Value::Null);
    stable_value_repr(&value)
}

/// A parser may yield follow-up requests and structured JSON items together.
///
/// `SpiderRequest` carries the upstream request arguments (headers, metadata,
/// cookies, params, session kwargs), so it is roughly four times the size of a
/// JSON item. Boxing it would save that in the rarer item case but change the
/// variant shape every parser and template constructs, so the difference is
/// allowed here instead.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq)]
pub enum SpiderOutput {
    Request(SpiderRequest),
    Item(serde_json::Value),
}

pub type ParseFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Vec<SpiderOutput>, String>> + Send + 'a>>;

/// Lifecycle hook future, used by `on_start` and `on_close`.
pub type HookFuture<'a> = Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;

/// User-defined asynchronous extraction logic. It runs on successful pages
/// after fetching, and may use `page.body`, `page.url` and `page.depth`.
/// Returned requests enter the existing bounded scheduler, including robots,
/// domain, link-rule and checkpoint handling.
pub trait SpiderParser: Send + Sync {
    /// Handle a successful response. `page.callback` names the callback the
    /// originating request asked for (upstream `Request.callback`); `None`
    /// is the default `parse`. `page.meta` carries the request metadata.
    fn parse<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a>;

    /// Upstream hands a callback a `Response` that carries the request which
    /// produced it. A crawl item keeps only the page, so this hook adds the
    /// request: a parser that follows links overrides it, builds the response
    /// with [`CrawlItem::response`] and yields
    /// `SpiderRequest::try_from(response.follow(url, options)?)`.
    fn parse_response<'a>(
        &'a self,
        page: &'a CrawlItem,
        request: &'a SpiderRequest,
    ) -> ParseFuture<'a> {
        let _ = request;
        self.parse(page)
    }

    /// Upstream `on_error(request, error)`: called with `page.error` set when
    /// fetching failed or `parse` returned an error. May yield follow-ups.
    fn on_error<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
        let _ = page;
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Upstream `on_scraped_item`: transform an item or drop it (`None`).
    fn on_scraped_item(&self, item: serde_json::Value) -> Option<serde_json::Value> {
        Some(item)
    }

    /// Upstream `Spider.on_start`: called once before crawling, with `resuming`
    /// set when the run continues from a checkpoint instead of `start_urls`.
    fn on_start<'a>(&'a self, resuming: bool) -> HookFuture<'a> {
        let _ = resuming;
        Box::pin(async { Ok(()) })
    }

    /// Upstream `Spider.on_close`: called once when the crawl ends, including
    /// when it stops early or a hook fails.
    fn on_close<'a>(&'a self) -> HookFuture<'a> {
        Box::pin(async { Ok(()) })
    }

    /// Upstream `Spider.is_blocked`: does this response status look blocked?
    fn is_blocked(&self, status: u16) -> bool {
        blocked_status(status)
    }

    /// Live statistics shared with the engine. A parser that returns a handle
    /// (for example the template layer behind upstream `Spider.stats`) sees the
    /// engine's counters while the crawl runs.
    fn live_stats(&self) -> Option<CrawlStats> {
        None
    }

    /// Upstream `Spider.retry_blocked_request`: adjust a blocked request before
    /// it is requeued. The default keeps the engine-prepared request as-is.
    fn retry_blocked_request(&self, request: SpiderRequest, status: u16) -> SpiderRequest {
        let _ = status;
        request
    }

    /// Upstream `self.__class__.__name__`, used in session configuration errors.
    fn spider_name(&self) -> &str {
        "Spider"
    }

    /// Upstream `Spider.configure_sessions`: register the named sessions this
    /// spider fetches through. The default adds the static `default` session
    /// (`manager.add("default", FetcherSession())`); a browser template overrides
    /// it to ask for a browser session. Build the fetchers with
    /// [`SessionSet::build`] and pass that as the crawl [`Fetcher`].
    fn configure_sessions(&self, manager: &mut SessionManager<SessionSpec>) -> Result<(), String> {
        manager
            .add(
                DEFAULT_SESSION,
                SessionSpec::static_session(),
                AddOptions::new(),
            )
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    /// Upstream `SessionManager.fetch` routing, for statistics: the session id
    /// a request is fetched through (`request.sid or default_session_id`).
    /// `None` means the parser has no session registry.
    fn request_session(&self, request: &SpiderRequest) -> Option<String> {
        let _ = request;
        None
    }
}

/// Events from [`crawl_with_parser`]. `Page` retains the existing crawl
/// result; `Item` streams a JSON value emitted by the custom parser.
#[derive(Debug)]
pub enum SpiderEvent<'a> {
    Page(&'a CrawlItem),
    Item(&'a serde_json::Value),
}

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
struct Progress {
    #[serde(default)]
    spec_hash: String,
    /// Which identity `visited_hashes` stores. Empty means the checkpoint
    /// predates the marker, so its entries may be URL-only hashes from before
    /// request fingerprints existed.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    fingerprint_format: String,
    #[serde(default)]
    visited_hashes: Vec<String>,
    /// URL-only hashes migrated from a checkpoint without the marker. They are
    /// kept so those URLs stay deduplicated across later resumes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    legacy_visited_hashes: Vec<String>,
    queue: Vec<StoredRequest>,
}

/// The current checkpoint identity format. Checkpoints without this marker are
/// read as the pre-fingerprint format; see [`legacy_checkpoint_hash`].
const FINGERPRINT_FORMAT: &str = "request-v1";

/// Largest `crawl-state.json` this build will parse. A resumed frontier is
/// bounded by `max_pages`, so a larger file is either corrupt or hostile.
const MAX_CHECKPOINT_BYTES: u64 = 64 * 1024 * 1024;

/// Why a checkpoint cannot be resumed. Every variant carries a message the
/// crawl reports verbatim instead of silently starting over.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckpointError {
    /// The crawldir, state file or backup is not a plain directory/file.
    Unsafe(String),
    /// The state is unreadable, oversized, not JSON, or has the wrong shape.
    Corrupt(String),
    /// The state names a checkpoint format this build does not know.
    UnsupportedFormat(String),
    /// The state belongs to another crawl specification.
    Foreign(String),
    /// A queued request or stored hash is invalid.
    InvalidEntry(String),
}

impl std::fmt::Display for CheckpointError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsafe(message)
            | Self::Corrupt(message)
            | Self::UnsupportedFormat(message)
            | Self::Foreign(message)
            | Self::InvalidEntry(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for CheckpointError {}

/// The URL-only hash older RustScrapling checkpoints stored in
/// `visited_hashes`. Exposed so a legacy checkpoint fixture can be built
/// without duplicating the hash, and so callers can migrate their own state.
pub fn legacy_checkpoint_hash(url: &str) -> String {
    blake3::hash(url.as_bytes()).to_hex().to_string()
}

fn is_checkpoint_hash(value: &str) -> bool {
    if value.len() != 64 {
        return false;
    }
    for byte in value.bytes() {
        if !byte.is_ascii_hexdigit() || byte.is_ascii_uppercase() {
            return false;
        }
    }
    true
}

/// The old JSON checkpoint queue is an array of [url, depth] pairs. Rich
/// entries are JSON objects; GET-only checkpoints keep their exact shape.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum StoredRequest {
    Legacy((String, usize)),
    Rich {
        /// Boxed so a queue entry stays close to the legacy pair in size.
        request: Box<SpiderRequest>,
        depth: usize,
    },
}

#[derive(Clone, Debug)]
struct QueuedRequest {
    request: SpiderRequest,
    depth: usize,
}

impl From<StoredRequest> for QueuedRequest {
    fn from(value: StoredRequest) -> Self {
        match value {
            StoredRequest::Legacy((url, depth)) => Self {
                request: SpiderRequest::new(url),
                depth,
            },
            StoredRequest::Rich { request, depth } => Self {
                request: *request,
                depth,
            },
        }
    }
}

impl From<QueuedRequest> for StoredRequest {
    fn from(value: QueuedRequest) -> Self {
        if value.request.is_legacy_shape() {
            StoredRequest::Legacy((value.request.url, value.depth))
        } else {
            StoredRequest::Rich {
                request: Box::new(value.request),
                depth: value.depth,
            }
        }
    }
}

/// Summary excludes response bodies, so it stays bounded for long crawls.
#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct CrawlSummary {
    pub visited: usize,
    pub successful: usize,
    pub failed: usize,
    pub remaining: usize,
    /// Parser callbacks that returned an error (handed to `on_error`).
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub parse_errors: usize,
    /// Items kept after `on_scraped_item` (upstream `items_scraped`).
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub items_scraped: usize,
    /// Items dropped by `on_scraped_item` returning `None` (upstream
    /// `items_dropped`).
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub items_dropped: usize,
    /// Requests answered with a blocked status (upstream
    /// `blocked_requests_count`).
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub blocked_requests: usize,
    /// Blocked requests requeued for another attempt.
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub retries: usize,
    /// Requests filtered because their host was not allowed (upstream
    /// `offsite_requests_count`).
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub offsite_requests: usize,
    /// Requests refused by robots.txt (upstream `robots_disallowed_count`).
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub robots_disallowed: usize,
    /// True when the crawl stopped because of [`CrawlControl::request_pause`]
    /// and a checkpoint holds the remaining work.
    #[serde(default, skip_serializing_if = "is_false")]
    pub paused: bool,
    /// Responses that were fetched or replayed (upstream `requests_count`).
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub requests_count: usize,
    /// Bytes of received response bodies (upstream `response_bytes`).
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub response_bytes: usize,
    /// Status distribution keyed like upstream `response_status_count`
    /// (`status_200`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub response_status_count: BTreeMap<String, usize>,
    /// Response bytes per host (upstream `domains_response_bytes`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub domains_response_bytes: BTreeMap<String, usize>,
    /// Development-cache replays (upstream `cache_hits`).
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub cache_hits: usize,
    /// Development-cache lookups that had to fetch (upstream `cache_misses`).
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub cache_misses: usize,
    /// Final per-host pacing delay chosen by auto-throttle, in milliseconds.
    /// Upstream `autothrottle_delays` stores the same value in seconds.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub autothrottle_delays_ms: BTreeMap<String, u64>,
    /// Wall-clock duration (upstream `elapsed_seconds`).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub elapsed_ms: u64,
    /// Crawl configuration mirrored for `Spider.stats` (upstream keeps the
    /// same values on `CrawlStats`).
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub concurrent_requests: usize,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub download_delay_ms: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub autothrottle_enabled: bool,
    /// Upstream `sessions_requests_count`: requests per session id, where an
    /// empty `request.sid` counts against the parser's default session.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sessions_requests_count: BTreeMap<String, usize>,
    /// Upstream `proxies`: proxies used by session requests. The fetcher owns
    /// its proxy policy, so the crawler reports none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub proxies: Vec<serde_json::Value>,
    /// Upstream `log_levels_counter`: per-level counts recorded by
    /// `TemplateBase::record_log` (upstream `LogCounterHandler`). The engine
    /// itself does not log, so a parser without that counter leaves it empty.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub log_levels_counter: BTreeMap<String, usize>,
    /// Upstream `custom_stats`: user-defined counters.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub custom_stats: BTreeMap<String, serde_json::Value>,
}

impl CrawlSummary {
    /// Count one fetched response like upstream `CrawlStats`: the request and
    /// status counters for every response, the byte counters for its body.
    fn record_response(&mut self, status: u16, bytes: usize, host: Option<String>) {
        self.requests_count += 1;
        *self
            .response_status_count
            .entry(format!("status_{status}"))
            .or_insert(0) += 1;
        self.response_bytes += bytes;
        if let Some(host) = host {
            *self.domains_response_bytes.entry(host).or_insert(0) += bytes;
        }
    }
}

fn is_zero_usize(value: &usize) -> bool {
    *value == 0
}

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

/// Live crawl counters, the Rust counterpart of upstream `CrawlStats`.
///
/// The engine updates the shared counters as requests finish, so a parser that
/// exposes this handle (upstream `Spider.stats`) reads the same numbers while
/// the crawl runs. [`CrawlStats::snapshot`] freezes them into a
/// [`CrawlSummary`].
#[derive(Clone, Debug, Default)]
pub struct CrawlStats {
    inner: Arc<Mutex<CrawlStatsInner>>,
}

#[derive(Debug, Default)]
struct CrawlStatsInner {
    summary: CrawlSummary,
    started: Option<Instant>,
}

fn lock_stats(inner: &Mutex<CrawlStatsInner>) -> std::sync::MutexGuard<'_, CrawlStatsInner> {
    match inner.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

impl CrawlStats {
    /// Start a fresh run. Upstream `crawl()` resets the statistics object
    /// before every crawl, and the configuration fields come from the spec.
    pub fn reset(&self, spec: &CrawlSpec) {
        let mut inner = lock_stats(&self.inner);
        inner.summary = CrawlSummary {
            concurrent_requests: spec.concurrency,
            download_delay_ms: spec.delay_ms,
            autothrottle_enabled: spec.auto_throttle,
            ..CrawlSummary::default()
        };
        inner.started = Some(Instant::now());
    }

    /// Current counters; safe to call while the crawl runs.
    pub fn snapshot(&self) -> CrawlSummary {
        let inner = lock_stats(&self.inner);
        let mut summary = inner.summary.clone();
        if let Some(started) = inner.started {
            summary.elapsed_ms = elapsed_millis(started.elapsed());
        }
        summary
    }

    /// Update the shared counters, for example `stats.update(|s| s.failed += 1)`.
    pub fn update<R>(&self, update: impl FnOnce(&mut CrawlSummary) -> R) -> R {
        let mut inner = lock_stats(&self.inner);
        update(&mut inner.summary)
    }
}

fn elapsed_millis(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

/// Upstream `CrawlResult`: the crawl statistics, the scraped items and whether
/// the run was paused instead of completed.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CrawlResult {
    pub summary: CrawlSummary,
    pub items: Vec<serde_json::Value>,
    pub paused: bool,
}

impl CrawlResult {
    /// Upstream `CrawlResult.completed`: true when the crawl finished normally.
    pub fn completed(&self) -> bool {
        !self.paused
    }

    /// Upstream `CrawlResult.__len__`.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Upstream `CrawlResult.__iter__`.
    pub fn iter(&self) -> std::slice::Iter<'_, serde_json::Value> {
        self.items.iter()
    }
}

impl<'a> IntoIterator for &'a CrawlResult {
    type Item = &'a serde_json::Value;
    type IntoIter = std::slice::Iter<'a, serde_json::Value>;

    fn into_iter(self) -> Self::IntoIter {
        self.items.iter()
    }
}

/// Graceful-pause handle for a running crawl, mirroring upstream
/// `CrawlerEngine.request_pause`. The first call lets in-flight requests finish
/// and asks for a checkpoint; a second call stops immediately.
#[derive(Clone, Debug, Default)]
pub struct CrawlControl {
    state: Arc<CrawlControlState>,
}

#[derive(Debug, Default)]
struct CrawlControlState {
    pause: std::sync::atomic::AtomicBool,
    stop: std::sync::atomic::AtomicBool,
}

impl CrawlControl {
    pub fn new() -> Self {
        Self::default()
    }

    /// First call: graceful pause once in-flight requests finish. Second call:
    /// force an immediate stop. Further calls are no-ops.
    pub fn request_pause(&self) {
        use std::sync::atomic::Ordering;
        if self.state.stop.load(Ordering::SeqCst) {
            return;
        }
        if self.state.pause.swap(true, Ordering::SeqCst) {
            self.state.stop.store(true, Ordering::SeqCst);
        }
    }

    pub fn pause_requested(&self) -> bool {
        self.state.pause.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn force_stop(&self) -> bool {
        self.state.stop.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// A separate start gate for each host. Never hold it across HTTP I/O.
/// Dynamic updates apply to the next start gate acquisition, so requests
/// already in flight are not cancelled or rescheduled.
struct HostThrottle {
    last_start: Option<Instant>,
    delay: Duration,
    /// Server-supplied Retry-After is measured from the response time,
    /// independently of the inter-request start spacing.
    not_before: Option<Instant>,
}

impl HostThrottle {
    fn new(base_delay: Duration) -> Self {
        Self {
            last_start: None,
            delay: base_delay,
            not_before: None,
        }
    }

    fn observe(
        &mut self,
        status: Option<u16>,
        latency: Duration,
        minimum: Duration,
        retry_after: Option<Duration>,
    ) {
        let maximum = Duration::from_secs(30).max(minimum);
        if matches!(status, None | Some(408 | 429 | 502 | 503 | 504)) {
            self.delay = self.delay.saturating_mul(2).min(maximum);
            if matches!(status, Some(429 | 503)) {
                if let Some(delay) = retry_after {
                    if let Some(deadline) = Instant::now().checked_add(delay) {
                        self.not_before =
                            Some(self.not_before.map_or(deadline, |old| old.max(deadline)));
                    }
                }
            }
        } else if status.is_some_and(|code| (200..400).contains(&code)) {
            // Smooth successful responses; a very fast single request should
            // not instantly undo a server's previous backpressure signal.
            let target = minimum.max(latency / 2).min(maximum);
            let next_ms = (self.delay.as_millis() * 3 + target.as_millis()) / 4;
            self.delay = Duration::from_millis(next_ms.min(u64::MAX as u128) as u64);
        }
    }
}

/// HTTP Retry-After supports delta-seconds and the three HTTP-date formats of
/// RFC 7231 (`IMF-fixdate`, RFC 850, asctime). Reject values beyond 24 hours so
/// an untrusted header cannot stall a crawl indefinitely.
fn retry_after_value(headers: &BTreeMap<String, String>) -> Option<Duration> {
    let value = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))?
        .1
        .trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return (seconds <= 86_400).then(|| Duration::from_secs(seconds));
    }
    let deadline = httpdate::parse_http_date(value).ok()?;
    let Ok(left) = deadline.duration_since(std::time::SystemTime::now()) else {
        // A date in the past means "retry immediately", as upstream does.
        return Some(Duration::ZERO);
    };
    (left.as_millis() <= 86_400_000).then(|| Duration::from_millis(elapsed_millis(left)))
}

fn valid_url(raw: &str) -> Result<Url, String> {
    let url = Url::parse(raw).map_err(|_| format!("invalid URL {raw}"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err("crawler only accepts HTTP and HTTPS URLs".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("crawler URLs cannot contain embedded credentials".into());
    }
    Ok(url)
}

const MAX_RESERVED_REQUEST_PAYLOAD_BYTES: usize = 32 * 1024 * 1024;

fn request_payload_bytes(request: &SpiderRequest) -> usize {
    let headers = request
        .headers
        .iter()
        .map(|(name, value)| name.len().saturating_add(value.len()))
        .fold(0usize, usize::saturating_add);
    let cookies = request
        .cookies
        .iter()
        .map(|(name, value)| name.len().saturating_add(value.len()))
        .fold(0usize, usize::saturating_add);
    let meta = if request.meta.is_empty() {
        0
    } else {
        serde_json::to_vec(&request.meta).map_or(usize::MAX, |bytes| bytes.len())
    };
    headers
        .saturating_add(request.body.as_ref().map_or(0, Vec::len))
        .saturating_add(cookies)
        .saturating_add(meta)
}

#[derive(Clone, Debug)]
struct RobotsRule {
    pattern: String,
    allow: bool,
}

#[derive(Default, Clone, Debug)]
struct RobotsPolicy {
    rules: Vec<RobotsRule>,
    minimum_delay: Duration,
}

#[derive(Default)]
struct RobotsGroup {
    agents: Vec<String>,
    policy: RobotsPolicy,
}

/// Reject unbounded/non-finite robots pacing values rather than allowing
/// untrusted policy data to panic Duration conversion or stall a crawl.
fn robots_seconds(value: &str) -> Option<Duration> {
    let seconds = value.trim().parse::<f64>().ok()?;
    (seconds.is_finite() && (0.0..=86_400.0).contains(&seconds))
        .then(|| Duration::from_secs_f64(seconds))
}

fn robots_request_rate(value: &str) -> Option<Duration> {
    let (requests, seconds) = value.trim().split_once('/')?;
    let requests = requests.trim().parse::<u32>().ok()?;
    let period = robots_seconds(seconds)?;
    if requests == 0 {
        return None;
    }
    // Round up: rounding down would violate the server's stated rate.
    let nanos = period.as_nanos().div_ceil(u128::from(requests));
    Some(Duration::from_nanos(nanos.min(u64::MAX as u128) as u64))
}

/// Implements the common RFC 9309 path-prefix and `*`/`$` matching syntax.
/// Specific RustScrapling groups win over the generic `*` group.
fn parse_robots_policy(source: &str) -> RobotsPolicy {
    let mut groups = Vec::<RobotsGroup>::new();
    let mut current = RobotsGroup::default();
    let mut agents = Vec::<String>::new();
    let mut group_has_directives = false;
    for raw in source.lines() {
        let line = raw.split('#').next().unwrap_or_default().trim();
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let key = name.trim().to_ascii_lowercase();
        let value = value.trim();
        if key == "user-agent" {
            if group_has_directives {
                current.agents = std::mem::take(&mut agents);
                groups.push(std::mem::take(&mut current));
                group_has_directives = false;
            }
            agents.push(value.to_ascii_lowercase());
        } else if !agents.is_empty() {
            match key.as_str() {
                "allow" | "disallow" => {
                    if !value.is_empty() {
                        current.policy.rules.push(RobotsRule {
                            pattern: value.to_owned(),
                            allow: key == "allow",
                        });
                    }
                }
                "crawl-delay" => {
                    if let Some(delay) = robots_seconds(value) {
                        current.policy.minimum_delay = current.policy.minimum_delay.max(delay);
                    }
                }
                "request-rate" => {
                    if let Some(delay) = robots_request_rate(value) {
                        current.policy.minimum_delay = current.policy.minimum_delay.max(delay);
                    }
                }
                _ => {}
            }
            // Unknown directives still terminate the current user-agent
            // header group before another User-agent declaration.
            group_has_directives = true;
        }
    }
    if !agents.is_empty() {
        current.agents = agents;
        groups.push(current);
    }
    let specific = groups
        .iter()
        .any(|group| group.agents.iter().any(|agent| agent == "rustscrapling"));
    let mut selected = RobotsPolicy::default();
    for group in groups {
        let matches = group.agents.iter().any(|agent| {
            if specific {
                agent == "rustscrapling"
            } else {
                agent == "*"
            }
        });
        if matches {
            selected.rules.extend(group.policy.rules);
            selected.minimum_delay = selected.minimum_delay.max(group.policy.minimum_delay);
        }
    }
    selected
}

#[cfg(test)]
fn parse_robots(source: &str) -> Vec<RobotsRule> {
    parse_robots_policy(source).rules
}

fn robots_rule_matches(pattern: &str, path: &str) -> bool {
    let anchored = pattern.ends_with('$');
    let content = pattern.strip_suffix('$').unwrap_or(pattern);
    let expression = format!(
        "^{}{}",
        regex::escape(content).replace("\\*", ".*"),
        if anchored { "$" } else { "" }
    );
    regex::Regex::new(&expression).is_ok_and(|re| re.is_match(path))
}

fn robots_permitted(rules: &[RobotsRule], path: &str) -> bool {
    let matched = rules
        .iter()
        .filter(|r| robots_rule_matches(&r.pattern, path))
        .max_by_key(|r| (r.pattern.len(), r.allow));
    matched.is_none_or(|rule| rule.allow)
}

/// The robots.txt URL of `url`'s origin, without query or fragment.
fn robots_url(url: &Url) -> Url {
    let mut robots = url.clone();
    robots.set_path("/robots.txt");
    robots.set_query(None);
    robots.set_fragment(None);
    robots
}

/// Fetch and parse one host's robots.txt.
///
/// If robot policy cannot be established while obedience is explicitly
/// requested, the answer is `None`, which fails closed instead of ignoring it.
async fn robots_policy(robots: &str, fetcher: &Arc<dyn Fetcher>) -> Option<RobotsPolicy> {
    match fetcher.fetch(robots).await {
        Ok(page) if page.status == 404 => Some(RobotsPolicy::default()),
        Ok(page) if (200..300).contains(&page.status) => Some(parse_robots_policy(&page.body)),
        _ => None,
    }
}

/// Whether the cached robots policy of `url`'s origin permits the request.
///
/// RFC 9309 matches the request target, including any query component.
/// Checking only `url.path()` can accidentally bypass a query-specific rule.
fn robots_permitted_by(cache: &HashMap<String, Option<RobotsPolicy>>, url: &Url) -> bool {
    let mut path = url.path().to_owned();
    if let Some(query) = url.query() {
        path.push('?');
        path.push_str(query);
    }
    cache
        .get(&url.origin().ascii_serialization())
        .and_then(Option::as_ref)
        .is_some_and(|policy| robots_permitted(&policy.rules, &path))
}

async fn robots_allowed(
    url: &Url,
    fetcher: &Arc<dyn Fetcher>,
    cache: &mut HashMap<String, Option<RobotsPolicy>>,
) -> bool {
    let host_key = url.origin().ascii_serialization();
    if !cache.contains_key(&host_key) {
        let policy = robots_policy(robots_url(url).as_str(), fetcher).await;
        cache.insert(host_key.clone(), policy);
    }
    robots_permitted_by(cache, url)
}

fn host_allowed(spec: &CrawlSpec, url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    if spec.allowed_domains.is_empty() {
        return spec
            .start_urls
            .iter()
            .filter_map(|s| Url::parse(s).ok())
            .any(|seed| seed.host_str().is_some_and(|h| h == host));
    }
    spec.allowed_domains.iter().any(|domain| {
        let domain = domain.trim_start_matches('.');
        !domain.is_empty()
            && (host.eq_ignore_ascii_case(domain)
                || host
                    .to_ascii_lowercase()
                    .ends_with(&format!(".{}", domain.to_ascii_lowercase())))
    })
}

/// Extract HTTP(S) links using the same HTML5 DOM as the selector crate.
pub fn page_links(base: &str, html: &str) -> Vec<String> {
    page_links_limited(base, html, usize::MAX)
}

/// Limit links before allocating result strings, not just when adding them to
/// the crawl queue. A large sitemap-like HTML page can otherwise exhaust
/// memory even when the crawl specification requests only a few pages.
fn page_links_limited(base: &str, html: &str, limit: usize) -> Vec<String> {
    page_links_filtered(base, html, limit, |_| true)
}

/// Count only eligible new links towards the frontier budget. Applying the
/// limit before allowed-domain and visited checks can silently discard useful
/// links when a page starts with navigation to other domains or old pages.
fn page_links_filtered<F>(base: &str, html: &str, limit: usize, eligible: F) -> Vec<String>
where
    F: FnMut(&str) -> bool,
{
    let extractor = LinkExtractor::default();
    page_links_with(&extractor, base, html, limit, eligible)
}

/// Shared HTML link extraction. Upstream `LinkExtractor` owns the filters and
/// the canonicalization; this wrapper only resolves `<base href>` and keeps the
/// crawler's HTTP(S) transport limits.
fn page_links_with<F>(
    extractor: &LinkExtractor,
    base: &str,
    html: &str,
    limit: usize,
    mut eligible: F,
) -> Vec<String>
where
    F: FnMut(&str) -> bool,
{
    if limit == 0 {
        return Vec::new();
    }
    let Ok(base) = valid_url(base) else {
        return Vec::new();
    };
    let Ok(dom) = parse_html(html, &Html5Options::default()) else {
        return Vec::new();
    };
    // HTML's first <base href> inside <head> sets relative-link resolution.
    // Keep the same safety checks as ordinary fetched and discovered URLs,
    // and reuse the already-parsed DOM instead of parsing HTML a second time.
    let base = find_head_base_href(&dom)
        .and_then(|href| base.join(href).ok())
        .filter(|url| valid_url(url.as_str()).is_ok())
        .unwrap_or(base);
    extractor
        .extract_limited_from_dom(&base, &dom, limit, |candidate| {
            valid_url(candidate).is_ok() && eligible(candidate)
        })
        .unwrap_or_default()
}

/// Requests that were dispatched or already completed. The crawl bounds itself
/// by `max_pages` against this count.
fn scheduled_count(visited: &HashSet<String>, inflight: &HashSet<String>) -> usize {
    visited.len().saturating_add(inflight.len())
}

/// Move a request from in-flight to completed. Only completed requests land in
/// `visited` and in the checkpoint, so a request whose future was cancelled by
/// a forced stop is dispatched again by the next run (D-019).
fn finish_request(
    stats: &CrawlStats,
    visited: &mut HashSet<String>,
    inflight: &mut HashSet<String>,
    scheduler: &Scheduler,
    request: &SpiderRequest,
) {
    let digest = scheduler.fingerprint(request);
    inflight.remove(&digest);
    visited.insert(digest);
    let completed = visited.len();
    stats.update(|summary| summary.visited = completed);
}

/// Reserve the request payload against the frontier memory budget.
fn reserve_request_bytes(reserved: &mut usize, request: &SpiderRequest) -> Result<(), String> {
    let total = reserved
        .checked_add(request_payload_bytes(request))
        .filter(|total| *total <= MAX_RESERVED_REQUEST_PAYLOAD_BYTES)
        .ok_or_else(|| SpiderFetchError::FrontierCapacityExceeded.to_string())?;
    *reserved = total;
    Ok(())
}

/// Link eligibility shared by HTML link discovery: HTTP(S) only, inside the
/// allowed hosts, and not already visited or queued.
fn eligible_link(
    spec: &CrawlSpec,
    visited: &HashSet<String>,
    legacy_visited: &HashSet<String>,
    scheduler: &Scheduler,
    candidate: &str,
) -> bool {
    let Ok(parsed) = valid_url(candidate) else {
        return false;
    };
    if !host_allowed(spec, &parsed) {
        return false;
    }
    let fingerprint = scheduler.fingerprint(&SpiderRequest::new(candidate));
    let legacy = legacy_checkpoint_hash(candidate);
    !visited.contains(&fingerprint)
        && !legacy_visited.contains(&fingerprint)
        && !legacy_visited.contains(&legacy)
        && !scheduler.has_seen(&fingerprint)
}

fn state_path(spec: &CrawlSpec) -> Option<PathBuf> {
    spec.crawldir
        .as_ref()
        .map(|dir| dir.join("crawl-state.json"))
}

fn spec_hash(spec: &CrawlSpec) -> Result<String, String> {
    let bytes = serde_json::to_vec(spec).map_err(|e| format!("encoding crawl spec: {e}"))?;
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

fn restore(spec: &CrawlSpec) -> Result<Option<Progress>, CheckpointError> {
    let Some(path) = state_path(spec) else {
        return Ok(None);
    };
    if let Some(parent) = path.parent() {
        match std::fs::symlink_metadata(parent) {
            Ok(metadata) if !metadata.file_type().is_dir() => {
                let message = "crawldir must be a real directory, not a symlink";
                return Err(CheckpointError::Unsafe(message.into()));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                let message = format!("checking crawldir: {error}");
                return Err(CheckpointError::Corrupt(message));
            }
        }
    }
    // Recover the last intact checkpoint if Windows had to move the
    // previous file aside before an interrupted replacement.
    let backup = path.with_extension("json.bak");
    let mut last_error = None;
    for candidate in [&path, &backup] {
        let metadata = match std::fs::symlink_metadata(candidate) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                let message = format!("checking crawl state: {error}");
                return Err(CheckpointError::Corrupt(message));
            }
        };
        // Check symlink_metadata rather than following a malicious state-file
        // symlink. This also prevents accidentally reading unrelated files.
        if !metadata.file_type().is_file() {
            let message = "crawl state must be a regular file (not a symlink)";
            return Err(CheckpointError::Unsafe(message.into()));
        }
        if metadata.len() > MAX_CHECKPOINT_BYTES {
            let message = "crawl state exceeds the 64 MiB checkpoint limit";
            return Err(CheckpointError::Corrupt(message.into()));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Migrate older state files written with a permissive umask before
            // reading URLs that can contain access tokens in their query.
            if metadata.permissions().mode() & 0o077 != 0 {
                let protect = std::fs::Permissions::from_mode(0o600);
                if let Err(error) = std::fs::set_permissions(candidate, protect) {
                    let message = format!("protecting crawl state: {error}");
                    return Err(CheckpointError::Corrupt(message));
                }
            }
        }
        let bytes = match std::fs::read(candidate) {
            Ok(bytes) => bytes,
            Err(error) => {
                last_error = Some(format!("reading crawl state: {error}"));
                continue;
            }
        };
        let progress = match serde_json::from_slice::<Progress>(&bytes) {
            Ok(progress) => progress,
            Err(error) => {
                last_error = Some(error.to_string());
                continue;
            }
        };
        match migrate(spec, progress) {
            Ok(progress) => return Ok(Some(progress)),
            // A state file that another specification (or a newer build)
            // owns must never be rewritten or ignored.
            Err(error @ CheckpointError::Foreign(_))
            | Err(error @ CheckpointError::UnsupportedFormat(_)) => return Err(error),
            Err(error) => last_error = Some(error.to_string()),
        }
    }
    match last_error {
        Some(reason) => {
            let message = format!("invalid crawl state and backup: {reason}");
            Err(CheckpointError::Corrupt(message))
        }
        None => Ok(None),
    }
}

/// Validate a parsed checkpoint and migrate it to the current identity format.
fn migrate(spec: &CrawlSpec, mut progress: Progress) -> Result<Progress, CheckpointError> {
    if !progress.spec_hash.is_empty() {
        let expected = spec_hash(spec).map_err(CheckpointError::Corrupt)?;
        if progress.spec_hash != expected {
            let message = "checkpoint belongs to a different crawl specification";
            return Err(CheckpointError::Foreign(message.into()));
        }
    }
    validate_hashes(&progress.visited_hashes)?;
    validate_hashes(&progress.legacy_visited_hashes)?;
    if progress.queue.len() > spec.max_pages {
        let message = "crawl state queue exceeds max_pages";
        return Err(CheckpointError::InvalidEntry(message.into()));
    }
    for entry in &progress.queue {
        let depth = match entry {
            StoredRequest::Legacy((url, depth)) => {
                validate_checkpoint_url(spec, url)?;
                *depth
            }
            StoredRequest::Rich { request, depth } => {
                validate_checkpoint_url(spec, &request.url)?;
                *depth
            }
        };
        if depth > spec.max_depth {
            let message = "crawl state holds a request deeper than max_depth";
            return Err(CheckpointError::InvalidEntry(message.into()));
        }
    }
    match progress.fingerprint_format.as_str() {
        "" => {
            // Written before the format marker existed: try both readings. A
            // URL-only hash keeps filtering its page, and a request
            // fingerprint (written by an unmarked build) keeps doing so too.
            let mut legacy = std::mem::take(&mut progress.visited_hashes);
            legacy.append(&mut progress.legacy_visited_hashes);
            progress.legacy_visited_hashes = legacy;
        }
        FINGERPRINT_FORMAT => {}
        other => {
            let message = format!("unsupported crawl state fingerprint format: {other}");
            return Err(CheckpointError::UnsupportedFormat(message));
        }
    }
    Ok(progress)
}

fn validate_hashes(hashes: &[String]) -> Result<(), CheckpointError> {
    for hash in hashes {
        if is_checkpoint_hash(hash) {
            continue;
        }
        let message = "crawl state holds a malformed visited hash";
        return Err(CheckpointError::InvalidEntry(message.into()));
    }
    Ok(())
}

fn validate_checkpoint_url(spec: &CrawlSpec, raw: &str) -> Result<(), CheckpointError> {
    let url = match valid_url(raw) {
        Ok(url) => url,
        Err(_) => {
            let message = "crawl state holds a request with an invalid URL";
            return Err(CheckpointError::InvalidEntry(message.into()));
        }
    };
    if !host_allowed(spec, &url) {
        let message = "crawl state holds a request outside the allowed domains";
        return Err(CheckpointError::InvalidEntry(message.into()));
    }
    Ok(())
}

fn persist(spec: &CrawlSpec, progress: &Progress) -> Result<(), String> {
    let Some(path) = state_path(spec) else {
        return Ok(());
    };
    for entry in &progress.queue {
        if let StoredRequest::Rich { request, .. } = entry {
            request
                .ensure_checkpoint_privacy(spec)
                .map_err(|err| err.to_string())?;
        }
    }
    let parent = path.parent().ok_or("state has no parent directory")?;
    let parent_existed = parent.exists();
    std::fs::create_dir_all(parent).map_err(|e| format!("creating crawldir: {e}"))?;
    if !std::fs::symlink_metadata(parent)
        .map_err(|e| format!("checking crawldir: {e}"))?
        .file_type()
        .is_dir()
    {
        return Err("crawldir must be a real directory, not a symlink".into());
    }
    #[cfg(unix)]
    if !parent_existed {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("protecting crawldir: {e}"))?;
    }
    // A unique, exclusively created temporary file cannot overwrite an
    // attacker-supplied symlink or a stale temp file from a prior crash.
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pending = path.with_extension(format!("json.{}.{nonce}.tmp", std::process::id()));
    let mut data = progress.clone();
    data.spec_hash = spec_hash(spec)?;
    data.fingerprint_format = FINGERPRINT_FORMAT.to_string();
    let bytes = serde_json::to_vec(&data).map_err(|e| e.to_string())?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&pending)
        .map_err(|e| format!("creating state: {e}"))?;
    let write_result = (|| -> Result<(), String> {
        file.write_all(&bytes)
            .map_err(|e| format!("writing state: {e}"))?;
        file.sync_all().map_err(|e| format!("syncing state: {e}"))
    })();
    drop(file);
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&pending);
        return Err(error);
    }
    #[cfg(windows)]
    {
        let backup = path.with_extension("json.bak");
        if path.exists() {
            if backup.exists() {
                std::fs::remove_file(&backup).map_err(|e| format!("removing old backup: {e}"))?;
            }
            std::fs::rename(&path, &backup).map_err(|e| format!("backing up state: {e}"))?;
        }
        if let Err(err) = std::fs::rename(&pending, &path) {
            if !path.exists() && backup.exists() {
                let _ = std::fs::rename(&backup, &path);
            }
            return Err(format!("saving state: {err}"));
        }
        if backup.exists() {
            std::fs::remove_file(backup).map_err(|e| format!("cleaning state backup: {e}"))?;
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(pending, path).map_err(|e| format!("saving state: {e}"))
    }
}

/// Upstream `CrawlerEngine._is_checkpoint_time`: the periodic save needs a
/// crawldir, an interval above zero, and an interval that has elapsed.
fn checkpoint_due(spec: &CrawlSpec, since_last: Duration) -> bool {
    if spec.crawldir.is_none() || spec.checkpoint_interval_secs == 0.0 {
        return false;
    }
    since_last.as_secs_f64() >= spec.checkpoint_interval_secs
}

/// Write the current frontier so a paused or interrupted crawl can resume.
/// `visited` holds completed requests only; the scheduler snapshot keeps every
/// dispatched-but-unfinished request in the queue, so the next run fetches
/// those again instead of dropping them (upstream at-least-once, D-019).
fn persist_progress(
    spec: &CrawlSpec,
    visited: &HashSet<String>,
    legacy_visited: &HashSet<String>,
    scheduler: &Scheduler,
) -> Result<(), String> {
    let mut fingerprints: Vec<String> = visited.iter().cloned().collect();
    fingerprints.sort();
    let mut legacy: Vec<String> = legacy_visited.iter().cloned().collect();
    legacy.sort();
    let snapshot = scheduler.snapshot();
    let mut queue = Vec::with_capacity(snapshot.entries.len());
    for entry in snapshot.entries {
        let queued = QueuedRequest {
            request: entry.request,
            depth: entry.depth,
        };
        queue.push(StoredRequest::from(queued));
    }
    persist(
        spec,
        &Progress {
            spec_hash: spec_hash(spec)?,
            fingerprint_format: FINGERPRINT_FORMAT.to_string(),
            visited_hashes: fingerprints,
            legacy_visited_hashes: legacy,
            queue,
        },
    )
}

/// A parser request follows the same frontier controls as discovered links.
/// Robots checks run when the request is actually dispatched.
struct Frontier<'a> {
    visited: &'a HashSet<String>,
    legacy_visited: &'a HashSet<String>,
    scheduler: &'a mut Scheduler,
    reserved_payload_bytes: &'a mut usize,
}

/// Why a parser-yielded request did or did not enter the frontier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EnqueueOutcome {
    Queued,
    /// The request left the allowed domains (upstream `offsite` counter).
    Offsite,
    /// Bounds, rules or deduplication rejected the request.
    Filtered,
}

fn enqueue_spider_request(
    mut request: SpiderRequest,
    base: &str,
    depth: usize,
    spec: &CrawlSpec,
    rules: &LinkRules,
    frontier: Frontier<'_>,
) -> Result<EnqueueOutcome, String> {
    let queued = frontier
        .visited
        .len()
        .saturating_add(frontier.legacy_visited.len())
        .saturating_add(frontier.scheduler.len());
    if depth >= spec.max_depth || queued >= spec.max_pages {
        return Ok(EnqueueOutcome::Filtered);
    }
    let Ok(base) = valid_url(base) else {
        return Ok(EnqueueOutcome::Filtered);
    };
    let Ok(mut url) = base.join(request.url.trim()) else {
        return Ok(EnqueueOutcome::Filtered);
    };
    url.set_fragment(None);
    if valid_url(url.as_str()).is_err() {
        return Ok(EnqueueOutcome::Filtered);
    }
    if !host_allowed(spec, &url) {
        return Ok(EnqueueOutcome::Offsite);
    }
    if !rules.permitted(&url) {
        return Ok(EnqueueOutcome::Filtered);
    }
    request.url = url.to_string();
    request.validate_fields().map_err(|err| err.to_string())?;
    request
        .ensure_checkpoint_privacy(spec)
        .map_err(|err| err.to_string())?;
    let fingerprint = frontier.scheduler.fingerprint(&request);
    let legacy = legacy_checkpoint_hash(&request.url);
    let known = frontier.visited.contains(&fingerprint)
        || frontier.legacy_visited.contains(&fingerprint)
        || frontier.legacy_visited.contains(&legacy)
        || frontier.scheduler.has_seen(&fingerprint);
    if !request.dont_filter && known {
        return Ok(EnqueueOutcome::Filtered);
    }
    reserve_request_bytes(frontier.reserved_payload_bytes, &request)?;
    frontier.scheduler.enqueue(QueuedEntry {
        request,
        depth: depth + 1,
    });
    Ok(EnqueueOutcome::Queued)
}

/// One completed fetch, carrying everything the response handler needs without
/// borrowing the scheduler.
struct BatchOutcome {
    ticket: u64,
    request: SpiderRequest,
    depth: usize,
    request_size: usize,
    result: Result<FetchPage, String>,
}

/// Crawl with at most `concurrency` concurrent fetches, refilling a slot as soon
/// as its request finishes. The callback is invoked for each completed response
/// and should stream NDJSON or similar output.
pub async fn crawl<F>(
    spec: &CrawlSpec,
    fetcher: Arc<dyn Fetcher>,
    emit: F,
) -> Result<CrawlSummary, String>
where
    F: FnMut(&CrawlItem) -> Result<(), String>,
{
    let control = CrawlControl::new();
    crawl_with_control(spec, fetcher, &control, emit).await
}

/// [`crawl`] with a pause/stop handle, the Rust counterpart of upstream
/// `CrawlerEngine.request_pause`.
pub async fn crawl_with_control<F>(
    spec: &CrawlSpec,
    fetcher: Arc<dyn Fetcher>,
    control: &CrawlControl,
    mut emit: F,
) -> Result<CrawlSummary, String>
where
    F: FnMut(&CrawlItem) -> Result<(), String>,
{
    crawl_inner(spec, fetcher, None, control, |event| match event {
        SpiderEvent::Page(page) => emit(page),
        SpiderEvent::Item(_) => Ok(()),
    })
    .await
}

/// Crawl with a user-supplied asynchronous parser. Successful pages are passed
/// to `parser`, which yields JSON items and explicit follow-up requests.
/// The custom parser controls link discovery; default HTML link traversal
/// remains available through [`crawl`] without a parser.
///
/// Follow-up requests share `max_pages`, `max_depth`, domain/link rules,
/// deduplication, robots policy and checkpoints with the normal crawl.
/// `emit` receives pages and yielded items as they are completed, without
/// retaining them for the entire crawl.
pub async fn crawl_with_parser<F>(
    spec: &CrawlSpec,
    fetcher: Arc<dyn Fetcher>,
    parser: &dyn SpiderParser,
    emit: F,
) -> Result<CrawlSummary, String>
where
    F: for<'a> FnMut(SpiderEvent<'a>) -> Result<(), String>,
{
    let control = CrawlControl::new();
    crawl_with_parser_and_control(spec, fetcher, parser, &control, emit).await
}

/// [`crawl_with_parser`] with a pause/stop handle.
pub async fn crawl_with_parser_and_control<F>(
    spec: &CrawlSpec,
    fetcher: Arc<dyn Fetcher>,
    parser: &dyn SpiderParser,
    control: &CrawlControl,
    emit: F,
) -> Result<CrawlSummary, String>
where
    F: for<'a> FnMut(SpiderEvent<'a>) -> Result<(), String>,
{
    crawl_inner(spec, fetcher, Some(parser), control, emit).await
}

/// Upstream `Spider.start`: run the crawl and keep the scraped items.
pub async fn crawl_collected(
    spec: &CrawlSpec,
    fetcher: Arc<dyn Fetcher>,
    parser: &dyn SpiderParser,
) -> Result<CrawlResult, String> {
    let control = CrawlControl::new();
    crawl_collected_with_control(spec, fetcher, parser, &control).await
}

/// [`crawl_collected`] with a pause/stop handle. A paused crawl returns a
/// [`CrawlResult`] whose `completed()` is false and whose checkpoint holds the
/// remaining requests.
pub async fn crawl_collected_with_control(
    spec: &CrawlSpec,
    fetcher: Arc<dyn Fetcher>,
    parser: &dyn SpiderParser,
    control: &CrawlControl,
) -> Result<CrawlResult, String> {
    let mut items: Vec<serde_json::Value> = Vec::new();
    let summary = crawl_with_parser_and_control(spec, fetcher, parser, control, |event| {
        if let SpiderEvent::Item(item) = event {
            items.push(item.clone());
        }
        Ok(())
    })
    .await?;
    Ok(CrawlResult {
        paused: summary.paused,
        summary,
        items,
    })
}

async fn crawl_inner<F>(
    spec: &CrawlSpec,
    fetcher: Arc<dyn Fetcher>,
    parser: Option<&dyn SpiderParser>,
    control: &CrawlControl,
    mut emit: F,
) -> Result<CrawlSummary, String>
where
    F: for<'a> FnMut(SpiderEvent<'a>) -> Result<(), String>,
{
    spec.validate()?;
    let link_rules = LinkRules::compile(spec)?;
    let mut cache: Option<Arc<cache::CachingFetcher>> = None;
    let fetcher: Arc<dyn Fetcher> = if spec.development_mode {
        let directory = spec
            .development_cache_dir
            .clone()
            .or_else(|| spec.crawldir.as_ref().map(|dir| dir.join("dev-cache")))
            .unwrap_or_else(|| PathBuf::from(".rustscrapling-dev-cache"));
        let caching = Arc::new(cache::CachingFetcher::new(fetcher, directory)?);
        cache = Some(Arc::clone(&caching));
        caching
    } else {
        fetcher
    };
    // Development runs must reprocess the same cached responses, even when
    // the usual crawldir checkpoint has no remaining requests to visit.
    let state = if spec.development_mode {
        None
    } else {
        restore(spec).map_err(|error| error.to_string())?
    };
    let resuming = state.is_some();
    if let Some(parser) = parser {
        parser.on_start(resuming).await?;
    }
    // `on_close` must run even when the crawl fails, like upstream's `finally`.
    let outcome = crawl_run(
        spec,
        &link_rules,
        &fetcher,
        parser,
        control,
        &mut emit,
        state,
    )
    .await;
    if let Some(parser) = parser {
        if let Err(error) = parser.on_close().await {
            // The crawl's own failure is the more useful report.
            if outcome.is_ok() {
                return Err(error);
            }
        }
    }
    match (outcome, cache) {
        (Ok(mut summary), Some(cache)) => {
            let (hits, misses) = cache.counters();
            summary.cache_hits = hits;
            summary.cache_misses = misses;
            Ok(summary)
        }
        (outcome, _) => outcome,
    }
}

async fn crawl_run<F>(
    spec: &CrawlSpec,
    link_rules: &LinkRules,
    fetcher: &Arc<dyn Fetcher>,
    parser: Option<&dyn SpiderParser>,
    control: &CrawlControl,
    emit: &mut F,
    state: Option<Progress>,
) -> Result<CrawlSummary, String>
where
    F: for<'a> FnMut(SpiderEvent<'a>) -> Result<(), String>,
{
    let live_stats = parser.and_then(|parser| parser.live_stats());
    let stats = live_stats.unwrap_or_default();
    stats.reset(spec);
    let mut scheduler = Scheduler::new(SchedulerConfig {
        fingerprint: spec.fingerprint_options(),
        crawl_strategy: spec.crawl_strategy,
    });
    // Completed requests only. A request joins this set when it finishes, so a
    // checkpoint that still holds an in-flight request makes the next run
    // fetch it again instead of losing it (D-019).
    let mut visited: HashSet<String> = HashSet::new();
    // Hashes restored from a checkpoint without a format marker. They may be
    // URL-only hashes from before request fingerprints, so both readings are
    // checked when deciding whether a request was already handled.
    let mut legacy_visited: HashSet<String> = HashSet::new();
    // Requests handed to the fetcher but not finished yet.
    let mut inflight: HashSet<String> = HashSet::new();
    match state {
        Some(progress) => {
            let mut entries = Vec::with_capacity(progress.queue.len());
            for stored in progress.queue {
                let pending: QueuedRequest = stored.into();
                let mut request = pending.request;
                request.validate_fields().map_err(|e| e.to_string())?;
                request
                    .ensure_checkpoint_privacy(spec)
                    .map_err(|e| e.to_string())?;
                entries.push(QueuedEntry {
                    request,
                    depth: pending.depth,
                });
            }
            visited.extend(progress.visited_hashes.iter().cloned());
            legacy_visited.extend(progress.legacy_visited_hashes.iter().cloned());
            // Every stored identity also blocks rediscovery while the crawl
            // runs, so restored URLs are not enqueued a second time.
            let mut seen = progress.visited_hashes;
            seen.extend(progress.legacy_visited_hashes);
            scheduler.restore(&SchedulerSnapshot { entries, seen });
        }
        None => {
            let seeds = templates::resolve_seeds(spec, fetcher).await?;
            let mut seen_seeds = HashSet::new();
            for raw in seeds {
                if scheduler.len() >= spec.max_pages {
                    break;
                }
                let Ok(mut url) = valid_url(&raw) else {
                    continue;
                };
                if !host_allowed(spec, &url) {
                    continue;
                }
                url.set_fragment(None);
                let normalized = url.to_string();
                if !seen_seeds.insert(normalized.clone()) {
                    continue;
                }
                scheduler.enqueue(QueuedEntry {
                    request: SpiderRequest::new(normalized),
                    depth: 0,
                });
            }
        }
    }
    let mut reserved_payload_bytes = 0usize;
    let restored = scheduler.snapshot();
    for entry in &restored.entries {
        reserve_request_bytes(&mut reserved_payload_bytes, &entry.request)?;
    }
    // Shared per-host gates must run in the futures themselves. A timestamp
    // computed while filling a batch can be stale before the first poll.
    let mut site_clock = HashMap::<String, Arc<tokio::sync::Mutex<HostThrottle>>>::new();
    let mut robot_cache = HashMap::<String, Option<RobotsPolicy>>::new();
    // One robots.txt per host, requested before the first page starts. Asking
    // for it inside the fill loop made every new host a synchronous round trip
    // that blocked the next request (+57.7 s over 115 hosts in the G-05
    // comparison, upstream +35.2 s), so hosts that are already queued are
    // prefetched concurrently, bounded by the crawl's concurrency. Hosts
    // discovered later still resolve lazily through the same cache.
    if spec.obey_robots {
        let mut origins = HashSet::new();
        let mut queued = Vec::new();
        for entry in &restored.entries {
            let Ok(url) = Url::parse(&entry.request.url) else {
                continue;
            };
            let origin = url.origin().ascii_serialization();
            if origins.insert(origin.clone()) {
                queued.push((origin, robots_url(&url)));
            }
        }
        let mut pending = queued.into_iter();
        let mut in_flight = FuturesUnordered::new();
        loop {
            while in_flight.len() < spec.concurrency.max(1) {
                let Some((origin, robots)) = pending.next() else {
                    break;
                };
                let fetcher = Arc::clone(fetcher);
                in_flight
                    .push(async move { (origin, robots_policy(robots.as_str(), &fetcher).await) });
            }
            let Some((origin, policy)) = in_flight.next().await else {
                break;
            };
            robot_cache.insert(origin, policy);
        }
    }
    // One bounded pipeline instead of a batch barrier: a finished request frees
    // its slot at once. The barrier made every round wait for its slowest
    // request: with the same 150 URLs the G-05 trace measured 31.0 s of wave
    // maxima against 5.9 s of summed request time, and the measured wall clock
    // matched the wave maxima, not the sum.
    let mut batch = FuturesUnordered::new();
    // Upstream `CrawlerEngine._last_checkpoint_time`: set when the crawl
    // starts (after a restore) and again on every save, so the periodic
    // checkpoint follows elapsed time rather than a completed-request count.
    let mut last_checkpoint = Instant::now();
    let mut completed = 0usize;
    loop {
        // A pause stops new dispatches and drains what is already in flight, so
        // every started request still reports its result; a forced stop ends the
        // crawl at once and leaves those requests to the checkpoint (D-019).
        if control.pause_requested() && (batch.is_empty() || control.force_stop()) {
            // Upstream stores the remaining work before reporting `paused`.
            if !spec.development_mode {
                persist_progress(spec, &visited, &legacy_visited, &scheduler)?;
            }
            stats.update(|summary| summary.paused = spec.crawldir.is_some());
            break;
        }
        while batch.len() < spec.concurrency
            && !scheduler.is_empty()
            && scheduled_count(&visited, &inflight) < spec.max_pages
            && !control.pause_requested()
        {
            let Some(scheduled) = scheduler.dequeue() else {
                break;
            };
            let ticket = scheduled.ticket;
            let mut request = scheduled.request;
            let depth = scheduled.depth;
            let request_size = request_payload_bytes(&request);
            let raw = request.url.clone();
            let url = match valid_url(&raw) {
                Ok(url) => url,
                Err(_) => {
                    reserved_payload_bytes = reserved_payload_bytes.saturating_sub(request_size);
                    scheduler.complete(ticket);
                    continue;
                }
            };
            if depth > spec.max_depth || !host_allowed(spec, &url) {
                reserved_payload_bytes = reserved_payload_bytes.saturating_sub(request_size);
                scheduler.complete(ticket);
                continue;
            }
            // Persisted rich requests have already been normalized. Recheck
            // their transport bounds before dispatching an untrusted file.
            request.validate_fields().map_err(|e| e.to_string())?;
            let digest = scheduler.fingerprint(&request);
            let legacy = legacy_checkpoint_hash(&request.url);
            let known = visited.contains(&digest)
                || inflight.contains(&digest)
                || legacy_visited.contains(&digest)
                || legacy_visited.contains(&legacy);
            if known && !request.dont_filter {
                reserved_payload_bytes = reserved_payload_bytes.saturating_sub(request_size);
                scheduler.complete(ticket);
                continue;
            }
            inflight.insert(digest);
            // Upstream `CrawlStats.sessions_requests_count`: the request is
            // counted against the session that will fetch it, where an empty
            // `sid` means the default session of `configure_sessions`.
            if let Some(session) = parser.and_then(|parser| parser.request_session(&request)) {
                stats.update(|summary| {
                    *summary
                        .sessions_requests_count
                        .entry(session.clone())
                        .or_insert(0) += 1;
                });
            }
            if spec.obey_robots && !robots_allowed(&url, fetcher, &mut robot_cache).await {
                reserved_payload_bytes = reserved_payload_bytes.saturating_sub(request_size);
                scheduler.complete(ticket);
                finish_request(&stats, &mut visited, &mut inflight, &scheduler, &request);
                stats.update(|summary| {
                    summary.failed += 1;
                    summary.robots_disallowed += 1;
                });
                emit(SpiderEvent::Page(&CrawlItem {
                    url: raw,
                    depth,
                    status: None,
                    links: Vec::new(),
                    error: Some("blocked by robots.txt policy".into()),
                    body: None,
                    callback: request.callback.clone(),
                    meta: request.meta.clone(),
                }))?;
                continue;
            }
            let robots_minimum = if spec.obey_robots {
                robot_cache
                    .get(&url.origin().ascii_serialization())
                    .and_then(Option::as_ref)
                    .map(|policy| policy.minimum_delay)
                    .unwrap_or_default()
            } else {
                Duration::ZERO
            };
            let host_key = url.origin().ascii_serialization();
            let host_clock = if spec.delay_ms > 0 || spec.auto_throttle || !robots_minimum.is_zero()
            {
                let initial = Duration::from_millis(if spec.auto_throttle {
                    spec.delay_ms.max(100)
                } else {
                    spec.delay_ms
                })
                .max(robots_minimum);
                Some(Arc::clone(
                    site_clock.entry(host_key.clone()).or_insert_with(|| {
                        Arc::new(tokio::sync::Mutex::new(HostThrottle::new(initial)))
                    }),
                ))
            } else {
                None
            };
            let minimum = Duration::from_millis(if spec.auto_throttle {
                spec.delay_ms.max(100)
            } else {
                spec.delay_ms
            })
            .max(robots_minimum);
            let auto_throttle = spec.auto_throttle;
            let backend = Arc::clone(fetcher);
            let stats_for_host = stats.clone();
            batch.push(async move {
                if let Some(ref host_clock) = host_clock {
                    // Do not keep the gate locked during sleep: an earlier
                    // response may arrive with a Retry-After while another
                    // request is already waiting to launch.
                    loop {
                        let mut gate = host_clock.lock().await;
                        let spaced = gate
                            .last_start
                            .and_then(|last| last.checked_add(gate.delay));
                        let deadline = match (spaced, gate.not_before) {
                            (Some(left), Some(right)) => Some(left.max(right)),
                            (left, right) => left.or(right),
                        };
                        if let Some(deadline) = deadline {
                            if deadline > Instant::now() {
                                drop(gate);
                                tokio::time::sleep_until(tokio::time::Instant::from_std(deadline))
                                    .await;
                                continue;
                            }
                        }
                        gate.last_start = Some(Instant::now());
                        gate.not_before = None;
                        break;
                    }
                    // Release the gate before awaiting the network response:
                    // different requests can overlap once their start times
                    // have been spaced apart.
                }
                let started = Instant::now();
                // The transport copy folds request cookies into a `Cookie`
                // header; keep the original for a possible blocked retry.
                let result = match request.clone().with_cookie_header() {
                    Ok(transport) => backend
                        .fetch_request(&transport)
                        .await
                        .map_err(|err| err.to_string()),
                    Err(err) => Err(err.to_string()),
                };
                if auto_throttle {
                    if let Some(ref host_clock) = host_clock {
                        let status = result.as_ref().ok().map(|response| response.status);
                        let retry_after = result
                            .as_ref()
                            .ok()
                            .and_then(|response| retry_after_value(&response.headers));
                        let mut gate = host_clock.lock().await;
                        gate.observe(status, started.elapsed(), minimum, retry_after);
                        let delay = elapsed_millis(gate.delay);
                        drop(gate);
                        stats_for_host.update(|summary| {
                            summary.autothrottle_delays_ms.insert(host_key, delay);
                        });
                    }
                }
                BatchOutcome {
                    ticket,
                    request,
                    depth,
                    request_size,
                    result,
                }
            });
        }
        let Some(outcome) = batch.next().await else {
            // The pipeline is empty and nothing is queued: record the last
            // completed requests before leaving.
            if !spec.development_mode && completed > 0 {
                persist_progress(spec, &visited, &legacy_visited, &scheduler)?;
            }
            break;
        };
        {
            // An in-flight request retains its reservation until it completes;
            // otherwise high concurrency can exceed the frontier memory cap.
            reserved_payload_bytes = reserved_payload_bytes.saturating_sub(outcome.request_size);
            let request = outcome.request;
            let depth = outcome.depth;
            let url = request.url.clone();
            let (item, response_base, blocked) = match outcome.result {
                Ok(response) => {
                    let blocked = match parser {
                        Some(parser) => parser.is_blocked(response.status),
                        None => blocked_status(response.status),
                    };
                    if blocked {
                        stats.update(|summary| summary.blocked_requests += 1);
                        if request.retry_count < spec.max_blocked_retries {
                            scheduler.complete(outcome.ticket);
                            finish_request(
                                &stats,
                                &mut visited,
                                &mut inflight,
                                &scheduler,
                                &request,
                            );
                            // Upstream requeues a copy one priority lower so it
                            // cannot immediately displace the other work.
                            let mut retry = request.copy();
                            retry.retry_count += 1;
                            retry.priority -= 1;
                            retry.dont_filter = true;
                            if let Some(parser) = parser {
                                retry = parser.retry_blocked_request(retry, response.status);
                            }
                            reserve_request_bytes(&mut reserved_payload_bytes, &retry)?;
                            stats.update(|summary| summary.retries += 1);
                            scheduler.enqueue(QueuedEntry {
                                request: retry,
                                depth,
                            });
                            continue;
                        }
                    }
                    scheduler.complete(outcome.ticket);
                    finish_request(&stats, &mut visited, &mut inflight, &scheduler, &request);
                    let response_bytes = response.body.len();
                    let response_base = parser.map(|_| response.url.clone());
                    let budget = spec
                        .max_pages
                        .saturating_sub(scheduled_count(&visited, &inflight))
                        .saturating_sub(scheduler.len());
                    let eligible = |candidate: &str| {
                        eligible_link(spec, &visited, &legacy_visited, &scheduler, candidate)
                    };
                    let links = if parser.is_none()
                        && !blocked
                        && spec.template.follows_links()
                        && response.content_type.contains("html")
                        && depth < spec.max_depth
                    {
                        page_links_with(
                            link_rules.extractor(),
                            &response.url,
                            &response.body,
                            budget,
                            eligible,
                        )
                    } else {
                        Vec::new()
                    };
                    let host = Url::parse(&response.url)
                        .ok()
                        .and_then(|url| url.host_str().map(str::to_string));
                    if (200..300).contains(&response.status) {
                        stats.update(|summary| summary.successful += 1);
                    } else {
                        stats.update(|summary| summary.failed += 1);
                    }
                    stats.update(|summary| {
                        summary.record_response(response.status, response_bytes, host)
                    });
                    let error = if blocked {
                        Some(format!("blocked by response status {}", response.status))
                    } else {
                        None
                    };
                    (
                        CrawlItem {
                            url,
                            depth,
                            status: Some(response.status),
                            links,
                            error,
                            body: Some(response.body),
                            callback: request.callback.clone(),
                            meta: request.meta.clone(),
                        },
                        response_base,
                        blocked,
                    )
                }
                Err(err) => {
                    scheduler.complete(outcome.ticket);
                    finish_request(&stats, &mut visited, &mut inflight, &scheduler, &request);
                    stats.update(|summary| summary.failed += 1);
                    (
                        CrawlItem {
                            url,
                            depth,
                            status: None,
                            links: Vec::new(),
                            error: Some(err),
                            body: None,
                            callback: request.callback.clone(),
                            meta: request.meta.clone(),
                        },
                        None,
                        false,
                    )
                }
            };
            for link in &item.links {
                let Ok(parsed) = valid_url(link) else {
                    continue;
                };
                if !host_allowed(spec, &parsed) {
                    continue;
                }
                let candidate = SpiderRequest::new(link.clone());
                let fingerprint = scheduler.fingerprint(&candidate);
                let legacy = legacy_checkpoint_hash(link);
                if visited.contains(&fingerprint)
                    || legacy_visited.contains(&fingerprint)
                    || legacy_visited.contains(&legacy)
                    || scheduler.has_seen(&fingerprint)
                {
                    continue;
                }
                scheduler.enqueue(QueuedEntry {
                    request: candidate,
                    depth: depth + 1,
                });
            }
            emit(SpiderEvent::Page(&item))?;
            if let Some(parser) = parser {
                // Upstream runs no callback for a blocked response; failed
                // fetches go to `on_error`, and a failing `parse` does too.
                let outputs = if blocked {
                    Vec::new()
                } else if item
                    .status
                    .is_some_and(|status| (200..300).contains(&status))
                {
                    // Upstream: an exception in a callback goes to
                    // `on_error(request, error)` and the crawl continues.
                    match parser.parse_response(&item, &request).await {
                        Ok(outputs) => outputs,
                        Err(error) => {
                            stats.update(|summary| summary.parse_errors += 1);
                            let failed = CrawlItem {
                                error: Some(error),
                                ..item.clone()
                            };
                            parser.on_error(&failed).await?
                        }
                    }
                } else if item.error.is_some() {
                    parser.on_error(&item).await?
                } else {
                    Vec::new()
                };
                for output in outputs {
                    match output {
                        SpiderOutput::Request(request) => {
                            let outcome = enqueue_spider_request(
                                request,
                                response_base.as_deref().unwrap_or(&item.url),
                                depth,
                                spec,
                                link_rules,
                                Frontier {
                                    visited: &visited,
                                    legacy_visited: &legacy_visited,
                                    scheduler: &mut scheduler,
                                    reserved_payload_bytes: &mut reserved_payload_bytes,
                                },
                            )?;
                            if outcome == EnqueueOutcome::Offsite {
                                stats.update(|summary| summary.offsite_requests += 1);
                            }
                        }
                        SpiderOutput::Item(value) => {
                            // Upstream `on_scraped_item`: transform or drop.
                            match parser.on_scraped_item(value) {
                                Some(value) => {
                                    stats.update(|summary| summary.items_scraped += 1);
                                    emit(SpiderEvent::Item(&value))?;
                                }
                                None => stats.update(|summary| summary.items_dropped += 1),
                            }
                        }
                    }
                }
            }
        }
        completed += 1;
        // Upstream saves on a timer (`_is_checkpoint_time`), not once per batch
        // of completed requests.
        if !spec.development_mode && checkpoint_due(spec, last_checkpoint.elapsed()) {
            last_checkpoint = Instant::now();
            persist_progress(spec, &visited, &legacy_visited, &scheduler)?;
        }
        if control.force_stop() {
            // Drop the pipeline. In-flight requests are still in the scheduler
            // snapshot, so the checkpoint keeps them and the next run fetches
            // them again (D-019); a crawl with a crawldir reports `paused`.
            if !spec.development_mode {
                persist_progress(spec, &visited, &legacy_visited, &scheduler)?;
            }
            stats.update(|summary| summary.paused = spec.crawldir.is_some());
            break;
        }
    }
    let mut summary = stats.snapshot();
    summary.visited = visited.len();
    summary.remaining = scheduler.len().saturating_add(inflight.len());
    Ok(summary)
}

fn find_head_base_href(dom: &rustscrapling_dom::Dom) -> Option<&str> {
    fn walk(
        dom: &rustscrapling_dom::Dom,
        id: rustscrapling_dom::NodeId,
        in_head: bool,
    ) -> Option<&str> {
        let node = dom.node(id);
        let now_in_head = in_head || (node.is_element() && node.tag == "head");
        if in_head && node.is_element() && node.tag == "base" {
            if let Some(href) = dom.attr(id, "href") {
                return Some(href);
            }
        }
        for &child in &node.children {
            let cnode = dom.node(child);
            if cnode.is_element() || cnode.kind == rustscrapling_dom::NodeKind::Document {
                if let Some(found) = walk(dom, child, now_in_head) {
                    return Some(found);
                }
            }
        }
        None
    }
    walk(dom, dom.root, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Mock;
    impl Fetcher for Mock {
        fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
            Box::pin(async move {
                Ok(FetchPage {
                    headers: Default::default(),
                    status: 200,
                    url: url.into(),
                    content_type: "text/html".into(),
                    body: if url.ends_with("/a") {
                        "<a href='/b'>b</a><a href='/b#top'>repeat</a>".into()
                    } else {
                        "<p>done</p>".into()
                    },
                })
            })
        }
    }

    #[tokio::test]
    async fn dedupe_and_resume() {
        let temp = tempfile::tempdir().unwrap();
        let spec = CrawlSpec {
            start_urls: vec!["https://example.com/a".into()],
            crawldir: Some(temp.path().to_path_buf()),
            ..CrawlSpec::default()
        };
        let mut pages = Vec::new();
        let first = crawl(&spec, Arc::new(Mock), |item| {
            pages.push(item.url.clone());
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(first.successful, 2);
        assert_eq!(pages.len(), 2);
        let second = crawl(&spec, Arc::new(Mock), |_| panic!("should not refetch"))
            .await
            .unwrap();
        assert_eq!(second.successful, 0);
        assert_eq!(second.visited, 2);
    }

    struct TimedFetcher(Mutex<Vec<Instant>>);

    impl Fetcher for TimedFetcher {
        fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
            Box::pin(async move {
                self.0.lock().unwrap().push(Instant::now());
                Ok(FetchPage {
                    headers: Default::default(),
                    status: 200,
                    url: url.into(),
                    content_type: "text/plain".into(),
                    body: String::new(),
                })
            })
        }
    }

    #[tokio::test]
    async fn per_host_delay_applies_to_fetch_starts_not_batch_construction() {
        let fetcher = Arc::new(TimedFetcher(Mutex::new(Vec::new())));
        let spec = CrawlSpec {
            start_urls: vec![
                "https://example.com/one".into(),
                "https://example.com/two".into(),
                "https://example.com/three".into(),
            ],
            concurrency: 3,
            max_depth: 0,
            delay_ms: 60,
            ..CrawlSpec::default()
        };
        let summary = crawl(&spec, fetcher.clone(), |_| Ok(())).await.unwrap();
        assert_eq!(summary.successful, 3);
        let starts = fetcher.0.lock().unwrap();
        assert_eq!(starts.len(), 3);
        for times in starts.windows(2) {
            assert!(
                times[1].duration_since(times[0]) >= Duration::from_millis(40),
                "requests to one host must not launch together"
            );
        }
    }

    struct SlowRobotFetcher(Mutex<Vec<(String, Instant)>>);

    impl Fetcher for SlowRobotFetcher {
        fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
            Box::pin(async move {
                if url.ends_with("/robots.txt") {
                    if url.contains("other.example") {
                        tokio::time::sleep(Duration::from_millis(180)).await;
                    }
                    return Ok(FetchPage {
                        headers: Default::default(),
                        status: 200,
                        url: url.into(),
                        content_type: "text/plain".into(),
                        body: "User-agent: *\nAllow: /\n".into(),
                    });
                }
                self.0.lock().unwrap().push((url.into(), Instant::now()));
                Ok(FetchPage {
                    headers: Default::default(),
                    status: 200,
                    url: url.into(),
                    content_type: "text/plain".into(),
                    body: String::new(),
                })
            })
        }
    }

    #[tokio::test]
    async fn per_host_delay_survives_slow_batch_preparation() {
        let fetcher = Arc::new(SlowRobotFetcher(Mutex::new(Vec::new())));
        let spec = CrawlSpec {
            start_urls: vec![
                "https://example.com/first".into(),
                "https://other.example/page".into(),
                "https://example.com/second".into(),
            ],
            concurrency: 3,
            max_depth: 0,
            obey_robots: true,
            delay_ms: 90,
            ..CrawlSpec::default()
        };
        assert_eq!(
            crawl(&spec, fetcher.clone(), |_| Ok(()))
                .await
                .unwrap()
                .successful,
            3
        );
        let starts = fetcher.0.lock().unwrap();
        let same_host: Vec<_> = starts
            .iter()
            .filter(|(url, _)| url.contains("example.com"))
            .map(|(_, time)| *time)
            .collect();
        assert_eq!(same_host.len(), 2);
        assert!(same_host[1].duration_since(same_host[0]) >= Duration::from_millis(65));
    }

    #[test]
    fn auto_throttle_backoff_and_recovery_are_bounded() {
        let base = Duration::from_millis(100);
        let mut throttle = HostThrottle::new(base);
        throttle.observe(Some(429), Duration::from_millis(20), base, None);
        assert_eq!(throttle.delay, Duration::from_millis(200));
        throttle.observe(Some(503), Duration::from_millis(10), base, None);
        assert_eq!(throttle.delay, Duration::from_millis(400));
        throttle.observe(Some(200), Duration::from_millis(20), base, None);
        assert_eq!(throttle.delay, Duration::from_millis(325));
        for _ in 0..20 {
            throttle.observe(None, Duration::from_millis(1), base, None);
        }
        assert_eq!(throttle.delay, Duration::from_secs(30));
        for _ in 0..100 {
            throttle.observe(Some(200), Duration::from_millis(2), base, None);
        }
        assert_eq!(throttle.delay, base);
    }

    #[test]
    fn retry_after_seconds_and_http_date_are_bounded() {
        let mut headers = BTreeMap::new();
        headers.insert("rEtRy-AfTeR".into(), " 12 ".into());
        assert_eq!(retry_after_value(&headers), Some(Duration::from_secs(12)));
        for bad in ["NaN", "-1", "86401", "not-a-date"] {
            headers.insert("rEtRy-AfTeR".into(), bad.into());
            assert_eq!(retry_after_value(&headers), None, "{bad}");
        }
        let future = std::time::SystemTime::now() + Duration::from_secs(3);
        headers.insert("rEtRy-AfTeR".into(), httpdate::fmt_http_date(future));
        let parsed = retry_after_value(&headers).expect("HTTP-date is supported");
        assert!(parsed >= Duration::from_secs(1) && parsed <= Duration::from_secs(3));
        // RFC 7231 also allows the obsolete RFC 850 and asctime forms; both are
        // in the past here, so they mean "retry immediately".
        for obsolete in [
            "Sunday, 06-Nov-94 08:49:37 GMT",
            "Sun Nov  6 08:49:37 1994",
            "Wed, 21 Oct 2015 07:28:00 GMT",
        ] {
            headers.insert("rEtRy-AfTeR".into(), obsolete.into());
            assert_eq!(
                retry_after_value(&headers),
                Some(Duration::ZERO),
                "{obsolete}"
            );
        }
        headers.insert("rEtRy-AfTeR".into(), "Wed, 21 Oct 2015 07:28:00 GMT".into());
        assert_eq!(retry_after_value(&headers), Some(Duration::ZERO));
        let far = std::time::SystemTime::now() + Duration::from_secs(2 * 86_400);
        headers.insert("rEtRy-AfTeR".into(), httpdate::fmt_http_date(far));
        assert_eq!(
            retry_after_value(&headers),
            None,
            "more than 24 hours ahead"
        );
    }

    struct RetryAfterFetcher(Mutex<Vec<Instant>>);

    impl Fetcher for RetryAfterFetcher {
        fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
            Box::pin(async move {
                self.0.lock().unwrap().push(Instant::now());
                let throttled = url.ends_with("/first");
                let mut headers = BTreeMap::new();
                if throttled {
                    headers.insert("Retry-After".into(), "1".into());
                }
                Ok(FetchPage {
                    status: if throttled { 429 } else { 200 },
                    url: url.into(),
                    content_type: "text/plain".into(),
                    body: String::new(),
                    headers,
                })
            })
        }
    }

    #[tokio::test]
    async fn concurrent_waiting_request_rechecks_retry_after_backpressure() {
        let fetcher = Arc::new(RetryAfterFetcher(Mutex::new(Vec::new())));
        let spec = CrawlSpec {
            start_urls: vec![
                "https://example.com/first".into(),
                "https://example.com/second".into(),
            ],
            concurrency: 2,
            max_depth: 0,
            auto_throttle: true,
            ..CrawlSpec::default()
        };
        let summary = crawl(&spec, fetcher.clone(), |_| Ok(())).await.unwrap();
        assert_eq!(summary.successful, 1);
        assert_eq!(summary.failed, 1);
        let starts = fetcher.0.lock().unwrap();
        assert_eq!(starts.len(), 2);
        assert!(
            starts[1].duration_since(starts[0]) >= Duration::from_millis(900),
            "Retry-After must delay even a previously waiting concurrent request"
        );
    }

    #[test]
    fn default_auto_throttle_does_not_change_legacy_spec_hash() {
        let default = CrawlSpec::default();
        let json = serde_json::to_value(&default).unwrap();
        assert!(json.get("auto_throttle").is_none());
        assert!(json.get("development_mode").is_none());
        assert!(json.get("development_cache_dir").is_none());
        assert!(json.get("link_allow").is_none());
        assert!(json.get("link_deny").is_none());
        let enabled = CrawlSpec {
            auto_throttle: true,
            ..default.clone()
        };
        assert_ne!(spec_hash(&default).unwrap(), spec_hash(&enabled).unwrap());
        assert!(
            CrawlSpec::from_toml("start_urls=['https://example.com/']\nauto_throttle=true")
                .unwrap()
                .auto_throttle
        );
    }

    struct OfflineReplaySource(std::sync::atomic::AtomicUsize);

    impl Fetcher for OfflineReplaySource {
        fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
            Box::pin(async move {
                use std::sync::atomic::Ordering;
                let calls = self.0.fetch_add(1, Ordering::SeqCst);
                if calls >= 2 {
                    return Err("offline source must not be fetched again".into());
                }
                Ok(FetchPage {
                    headers: Default::default(),
                    status: 200,
                    url: url.to_owned(),
                    content_type: "text/html".into(),
                    body: if url.ends_with("/start") {
                        "<a href='/second'>second</a>".into()
                    } else {
                        "<h1>replayed</h1>".into()
                    },
                })
            })
        }
    }

    #[tokio::test]
    async fn development_cache_replays_full_crawl_without_checkpoint_short_circuit() {
        use std::sync::atomic::Ordering;
        let temp = tempfile::tempdir().unwrap();
        let source = Arc::new(OfflineReplaySource(std::sync::atomic::AtomicUsize::new(0)));
        let spec = CrawlSpec {
            start_urls: vec!["https://example.org/start".into()],
            max_pages: 2,
            max_depth: 1,
            development_mode: true,
            development_cache_dir: Some(temp.path().join("cached-pages")),
            crawldir: Some(temp.path().join("state")),
            ..CrawlSpec::default()
        };
        let mut original = Vec::new();
        assert_eq!(
            crawl(&spec, source.clone(), |item| {
                original.push(item.body.clone());
                Ok(())
            })
            .await
            .unwrap()
            .successful,
            2
        );
        let mut replayed = Vec::new();
        assert_eq!(
            crawl(&spec, source.clone(), |item| {
                replayed.push(item.body.clone());
                Ok(())
            })
            .await
            .unwrap()
            .successful,
            2
        );
        assert_eq!(original, replayed);
        assert_eq!(source.0.load(Ordering::SeqCst), 2);
        assert!(!temp.path().join("state/crawl-state.json").exists());
    }

    struct ThrottledFetcher(Mutex<Vec<Instant>>);

    impl Fetcher for ThrottledFetcher {
        fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
            Box::pin(async move {
                let mut starts = self.0.lock().unwrap();
                starts.push(Instant::now());
                let status = if url.ends_with("/one") { 429 } else { 200 };
                Ok(FetchPage {
                    headers: Default::default(),
                    status,
                    url: url.into(),
                    content_type: "text/plain".into(),
                    body: String::new(),
                })
            })
        }
    }

    #[tokio::test]
    async fn auto_throttle_respects_server_backpressure_between_batches() {
        let fetcher = Arc::new(ThrottledFetcher(Mutex::new(Vec::new())));
        let spec = CrawlSpec {
            start_urls: vec![
                "https://example.com/one".into(),
                "https://example.com/two".into(),
            ],
            max_depth: 0,
            concurrency: 1,
            auto_throttle: true,
            ..CrawlSpec::default()
        };
        let result = crawl(&spec, fetcher.clone(), |_| Ok(())).await.unwrap();
        assert_eq!(result.failed, 1);
        assert_eq!(result.successful, 1);
        let starts = fetcher.0.lock().unwrap();
        assert_eq!(starts.len(), 2);
        assert!(
            starts[1].duration_since(starts[0]) >= Duration::from_millis(180),
            "429 should increase the next same-host delay to around 200ms"
        );
    }

    #[test]
    fn rejects_unsafe_urls_and_dedupes_fragments() {
        assert!(CrawlSpec::from_toml("start_urls=['file:///etc/passwd']").is_err());
        assert!(CrawlSpec::from_toml("start_urls=['https://name:secret@example.com/']").is_err());
        let links = page_links(
            "https://example.com/a",
            "<a href='/b'>b</a><a href='/b#x'>b2</a><a href='javascript:alert(1)'>no</a>",
        );
        assert_eq!(links, vec!["https://example.com/b"]);
    }

    #[test]
    fn respects_html_base_and_bounds_link_discovery() {
        let html = "<html><head><base href='https://example.com/docs/'></head><body>\
            <a href='one#top'>first</a><a href='one#next'>duplicate</a>\
            <a href='two'>second</a><a href='three'>third</a></body></html>";
        assert_eq!(
            page_links_limited("https://example.com/index", html, 2),
            vec![
                "https://example.com/docs/one".to_owned(),
                "https://example.com/docs/two".to_owned(),
            ]
        );
        assert!(page_links_limited("https://example.com/index", html, 0).is_empty());
        assert_eq!(
            page_links_limited(
                "https://example.com/index",
                "<html><head><base href='javascript:alert(1)'></head><body><a href='/safe'>safe</a></body></html>",
                1,
            ),
            vec!["https://example.com/safe".to_owned()]
        );
    }

    struct LinkFlood;
    impl Fetcher for LinkFlood {
        fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
            Box::pin(async move {
                let body = if url.ends_with("/start") {
                    (0..2000)
                        .map(|id| format!("<a href='/page/{id}'>Page</a>"))
                        .collect::<String>()
                } else {
                    "<p>Done</p>".to_owned()
                };
                Ok(FetchPage {
                    headers: Default::default(),
                    status: 200,
                    url: url.to_owned(),
                    content_type: "text/html".into(),
                    body,
                })
            })
        }
    }

    #[tokio::test]
    async fn large_link_pages_do_not_grow_queue_beyond_max_pages() {
        let spec = CrawlSpec {
            start_urls: vec!["https://example.com/start".into()],
            max_pages: 3,
            max_depth: 1,
            concurrency: 1,
            ..CrawlSpec::default()
        };
        let mut visited = Vec::new();
        let result = crawl(&spec, Arc::new(LinkFlood), |item| {
            visited.push(item.url.clone());
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(result.visited, 3);
        assert_eq!(result.remaining, 0);
        assert_eq!(visited.len(), 3);
        assert!(visited[1].ends_with("/page/0"));
        assert!(visited[2].ends_with("/page/1"));
    }

    struct FrontLoadedNavigation;

    impl Fetcher for FrontLoadedNavigation {
        fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
            Box::pin(async move {
                let body = if url.ends_with("/start") {
                    let mut links = (0..400)
                        .map(|id| format!("<a href='https://outside.example/{id}'>external</a>"))
                        .collect::<String>();
                    links.push_str(&"<a href='/start'>already visited</a>".repeat(400));
                    links.push_str("<a href='/target'>wanted link</a>");
                    links
                } else {
                    "<p>target found</p>".to_owned()
                };
                Ok(FetchPage {
                    headers: Default::default(),
                    status: 200,
                    url: url.to_owned(),
                    content_type: "text/html".into(),
                    body,
                })
            })
        }
    }

    #[tokio::test]
    async fn link_budget_skips_external_and_visited_links_before_counting() {
        let spec = CrawlSpec {
            start_urls: vec!["https://example.com/start".into()],
            max_pages: 2,
            max_depth: 1,
            concurrency: 1,
            ..CrawlSpec::default()
        };
        let mut emitted = Vec::new();
        let result = crawl(&spec, Arc::new(FrontLoadedNavigation), |item| {
            emitted.push(item.clone());
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(result.successful, 2);
        assert_eq!(result.visited, 2);
        assert_eq!(result.remaining, 0);
        assert_eq!(emitted.len(), 2);
        assert_eq!(emitted[0].links, vec!["https://example.com/target"]);
        assert_eq!(emitted[1].url, "https://example.com/target");
    }

    struct FilteredNavigation;

    impl Fetcher for FilteredNavigation {
        fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
            Box::pin(async move {
                let body = if url.ends_with("/start") {
                    let mut body = (0..300)
                        .map(|i| format!("<a href='/blog/{i}'>Unwanted</a>"))
                        .collect::<String>();
                    body.push_str("<a href='/docs/private'>Denied</a>");
                    body.push_str("<a href='/docs/guide'>Allowed</a>");
                    body
                } else {
                    "<p>Selected document</p>".to_owned()
                };
                Ok(FetchPage {
                    status: 200,
                    url: url.to_owned(),
                    content_type: "text/html".into(),
                    body,
                    headers: Default::default(),
                })
            })
        }
    }

    #[tokio::test]
    async fn link_allow_deny_filter_before_frontier_budget_without_filtering_seeds() {
        let spec = CrawlSpec {
            start_urls: vec!["https://example.com/start".into()],
            max_pages: 2,
            max_depth: 1,
            concurrency: 1,
            link_allow: vec![r"/docs/".into()],
            link_deny: vec![r"/docs/private(?:/|$)".into()],
            ..CrawlSpec::default()
        };
        let mut urls = Vec::new();
        let summary = crawl(&spec, Arc::new(FilteredNavigation), |page| {
            urls.push(page.url.clone());
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(summary.visited, 2);
        assert_eq!(summary.remaining, 0);
        assert_eq!(
            urls,
            [
                "https://example.com/start",
                "https://example.com/docs/guide"
            ]
        );
    }

    #[tokio::test]
    async fn unsafe_link_regex_is_rejected_before_fetch() {
        let spec = CrawlSpec {
            start_urls: vec!["https://example.com/start".into()],
            link_allow: vec!["(".into()],
            ..CrawlSpec::default()
        };
        let error = crawl(&spec, Arc::new(Mock), |_| panic!("must not emit"))
            .await
            .unwrap_err();
        assert!(error.contains("invalid link_allow regex"));
        let spec = CrawlSpec {
            link_allow: vec!["a".into(); 65],
            ..spec
        };
        assert!(spec.validate().unwrap_err().contains("at most 64"));
    }

    #[tokio::test]
    async fn seed_limit_counts_unique_eligible_urls_not_duplicate_prefixes() {
        let mut seeds = (0..200)
            .map(|id| format!("https://example.com/first#section{id}"))
            .collect::<Vec<_>>();
        seeds.push("https://example.com/second".into());
        let spec = CrawlSpec {
            start_urls: seeds,
            max_pages: 2,
            max_depth: 0,
            concurrency: 1,
            ..CrawlSpec::default()
        };
        let mut urls = Vec::new();
        let result = crawl(&spec, Arc::new(Mock), |item| {
            urls.push(item.url.clone());
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(result.successful, 2);
        assert_eq!(
            urls,
            ["https://example.com/first", "https://example.com/second"]
        );
    }

    #[test]
    fn robots_specificity_and_wildcards() {
        let policy = parse_robots(
            "User-agent: *\nDisallow: /private\nAllow: /private/public\nDisallow: /*.secret$\nDisallow: /search?private=true\n",
        );
        assert!(!robots_permitted(&policy, "/private/key"));
        assert!(robots_permitted(&policy, "/private/public/a"));
        assert!(!robots_permitted(&policy, "/x.secret"));
        assert!(robots_permitted(&policy, "/public"));
        assert!(!robots_permitted(&policy, "/search?private=true"));
        assert!(robots_permitted(&policy, "/search?private=false"));
    }

    #[test]
    fn robots_pacing_merges_matching_groups_and_ignores_other_agents() {
        let policy = parse_robots_policy(
            "User-agent: *\nDisallow: /everything\nCrawl-delay: 10\n\
             User-agent: RustScrapling\nAllow: /public\nCrawl-delay: 0.15\n\
             User-agent: RustScrapling\nDisallow: /private\nRequest-rate: 2/0.8\n\
             User-agent: OtherBot\nDisallow: /public\nCrawl-delay: 100",
        );
        assert_eq!(policy.minimum_delay, Duration::from_millis(400));
        assert!(!robots_permitted(&policy.rules, "/private/a"));
        assert!(robots_permitted(&policy.rules, "/everything"));
        assert!(robots_permitted(&policy.rules, "/public"));
        let general = parse_robots_policy(
            "User-agent: *\nDisallow: /private\nCrawl-delay: 0.25\nRequest-rate: 2/0.8",
        );
        assert_eq!(general.minimum_delay, Duration::from_millis(400));
        assert!(!robots_permitted(&general.rules, "/private"));
    }

    #[test]
    fn robots_invalid_pacing_values_cannot_panic_or_stall_crawler() {
        for invalid in ["NaN", "inf", "-1", "1e300", "86401", "abcd"] {
            assert_eq!(robots_seconds(invalid), None, "{invalid}");
        }
        for invalid in ["0/5", "2/NaN", "-5/10", "5/999999", "oops"] {
            assert_eq!(robots_request_rate(invalid), None, "{invalid}");
        }
        assert_eq!(
            robots_request_rate("3/1"),
            Some(Duration::from_nanos(333_333_334))
        );
    }

    struct RobotPacingFetcher(Mutex<Vec<Instant>>);

    impl Fetcher for RobotPacingFetcher {
        fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
            Box::pin(async move {
                if url.ends_with("/robots.txt") {
                    return Ok(FetchPage {
                        headers: Default::default(),
                        status: 200,
                        url: url.to_owned(),
                        content_type: "text/plain".into(),
                        body: "User-agent: *\nAllow: /\nCrawl-delay: 0.04\nRequest-rate: 1/0.12"
                            .into(),
                    });
                }
                self.0.lock().unwrap().push(Instant::now());
                Ok(FetchPage {
                    headers: Default::default(),
                    status: 200,
                    url: url.into(),
                    content_type: "text/plain".into(),
                    body: String::new(),
                })
            })
        }
    }

    #[tokio::test]
    async fn robots_request_rate_is_enforced_without_other_delay() {
        let fetcher = Arc::new(RobotPacingFetcher(Mutex::new(Vec::new())));
        let spec = CrawlSpec {
            start_urls: vec![
                "https://example.com/one".into(),
                "https://example.com/two".into(),
                "https://example.com/three".into(),
            ],
            max_depth: 0,
            concurrency: 3,
            obey_robots: true,
            delay_ms: 0,
            auto_throttle: false,
            ..CrawlSpec::default()
        };
        let summary = crawl(&spec, fetcher.clone(), |_| Ok(())).await.unwrap();
        assert_eq!(summary.successful, 3);
        let starts = fetcher.0.lock().unwrap();
        assert_eq!(starts.len(), 3);
        for pair in starts.windows(2) {
            assert!(pair[1].duration_since(pair[0]) >= Duration::from_millis(95));
        }
    }

    #[derive(Default)]
    struct RobotsProbe {
        robots: Mutex<Vec<(String, Instant, Instant)>>,
        pages: Mutex<Vec<Instant>>,
    }

    impl Fetcher for RobotsProbe {
        fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
            Box::pin(async move {
                if url.ends_with("/robots.txt") {
                    let started = Instant::now();
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    self.robots
                        .lock()
                        .unwrap()
                        .push((url.to_owned(), started, Instant::now()));
                    return Ok(FetchPage {
                        headers: Default::default(),
                        status: 200,
                        url: url.to_owned(),
                        content_type: "text/plain".into(),
                        body: "User-agent: *\nAllow: /\n".into(),
                    });
                }
                self.pages.lock().unwrap().push(Instant::now());
                Ok(FetchPage {
                    headers: Default::default(),
                    status: 200,
                    url: url.into(),
                    content_type: "text/plain".into(),
                    body: String::new(),
                })
            })
        }
    }

    /// Robots policy is per host and is needed before the first page of that
    /// host starts. Fetching it from inside the fill loop made every new host a
    /// synchronous round trip (G-05: +57.7 s over 115 hosts), so the queued
    /// hosts are prefetched together and each host is asked exactly once.
    #[tokio::test]
    async fn robots_txt_is_prefetched_once_per_host_and_concurrently() {
        let fetcher = Arc::new(RobotsProbe::default());
        let spec = CrawlSpec {
            start_urls: vec![
                "https://one.example/a".into(),
                "https://two.example/b".into(),
                "https://one.example/c".into(),
            ],
            max_depth: 0,
            concurrency: 2,
            obey_robots: true,
            delay_ms: 0,
            ..CrawlSpec::default()
        };
        let summary = crawl(&spec, fetcher.clone(), |_| Ok(())).await.unwrap();
        assert_eq!(summary.successful, 3);
        let robots = fetcher.robots.lock().unwrap();
        assert_eq!(robots.len(), 2, "one robots.txt request per host");
        let first_finished = robots.iter().map(|(_, _, end)| *end).min().unwrap();
        let last_finished = robots.iter().map(|(_, _, end)| *end).max().unwrap();
        let last_started = robots.iter().map(|(_, start, _)| *start).max().unwrap();
        assert!(
            last_started < first_finished,
            "robots.txt requests of different hosts must overlap, not queue up"
        );
        drop(robots);
        let pages = fetcher.pages.lock().unwrap();
        assert_eq!(pages.len(), 3);
        assert!(
            pages.iter().all(|start| *start >= last_finished),
            "no page may start before its host's robots policy is known"
        );
    }

    struct RobotFetcher;
    impl Fetcher for RobotFetcher {
        fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
            Box::pin(async move {
                Ok(FetchPage {
                    headers: Default::default(),
                    status: 200,
                    url: url.into(),
                    content_type: "text/plain".into(),
                    body: "User-agent: *\nDisallow: /search?private=true\n".into(),
                })
            })
        }
    }

    #[tokio::test]
    async fn robots_rules_cover_query_parameters() {
        let backend: Arc<dyn Fetcher> = Arc::new(RobotFetcher);
        let mut cache = HashMap::new();
        let blocked = Url::parse("https://example.com/search?private=true").unwrap();
        let allowed = Url::parse("https://example.com/search?private=false").unwrap();
        assert!(!robots_allowed(&blocked, &backend, &mut cache).await);
        assert!(robots_allowed(&allowed, &backend, &mut cache).await);
    }

    #[test]
    fn resume_rejects_mismatched_spec_and_recovers_backup() {
        let dir = tempfile::tempdir().unwrap();
        let spec = CrawlSpec {
            start_urls: vec!["https://example.org/one".into()],
            crawldir: Some(dir.path().to_path_buf()),
            ..CrawlSpec::default()
        };
        persist(&spec, &Progress::default()).unwrap();
        let other = CrawlSpec {
            start_urls: vec!["https://example.org/two".into()],
            ..spec.clone()
        };
        assert_eq!(
            restore(&other).unwrap_err(),
            CheckpointError::Foreign(
                "checkpoint belongs to a different crawl specification".into()
            )
        );
        let file = state_path(&spec).unwrap();
        std::fs::copy(&file, file.with_extension("json.bak")).unwrap();
        std::fs::write(&file, b"{incomplete").unwrap();
        assert!(restore(&spec).unwrap().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn checkpoint_is_private_and_never_reads_a_state_symlink() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let crawldir = dir.path().join("private-state");
        let spec = CrawlSpec {
            start_urls: vec!["https://example.org/one?token=sensitive".into()],
            crawldir: Some(crawldir.clone()),
            ..CrawlSpec::default()
        };
        persist(&spec, &Progress::default()).unwrap();
        let state = state_path(&spec).unwrap();
        assert_eq!(
            std::fs::metadata(&crawldir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&state).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // Legacy checkpoints with public permissions are secured on read.
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(restore(&spec).unwrap().is_some());
        assert_eq!(
            std::fs::metadata(&state).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let unrelated = dir.path().join("unrelated.json");
        std::fs::write(&unrelated, b"not a crawl checkpoint").unwrap();
        std::fs::remove_file(&state).unwrap();
        symlink(&unrelated, &state).unwrap();
        assert!(restore(&spec)
            .unwrap_err()
            .to_string()
            .contains("not a symlink"));
        assert_eq!(
            std::fs::read(&unrelated).unwrap(),
            b"not a crawl checkpoint"
        );
    }

    struct CallbackFixture(Mutex<Vec<String>>);

    impl Fetcher for CallbackFixture {
        fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
            Box::pin(async move {
                self.0.lock().unwrap().push(url.to_owned());
                Ok(FetchPage {
                    headers: Default::default(),
                    status: 200,
                    url: url.to_owned(),
                    content_type: "text/html".into(),
                    body: if url.ends_with("/robots.txt") {
                        "User-agent: *\nDisallow: /blocked\n".into()
                    } else {
                        "<a href='/html-only'>Do not follow automatically</a>".into()
                    },
                })
            })
        }
    }

    struct FollowUpParser;

    impl SpiderParser for FollowUpParser {
        fn parse<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
            Box::pin(async move {
                tokio::task::yield_now().await;
                let mut outputs = vec![SpiderOutput::Item(serde_json::json!({
                    "page": page.url,
                    "depth": page.depth,
                }))];
                if page.url.ends_with("/start") {
                    for next in [
                        "#self",
                        "/next#one",
                        "https://example.com/next#two",
                        "https://example.com/denied",
                        "https://elsewhere.example/escape",
                        "https://name:secret@example.com/private",
                        "file:///local/private",
                        "/blocked",
                        "/overflow",
                    ] {
                        outputs.push(SpiderOutput::Request(SpiderRequest::new(next)));
                    }
                } else {
                    outputs.push(SpiderOutput::Request(SpiderRequest::new("/too-deep")));
                }
                Ok(outputs)
            })
        }
    }

    #[tokio::test]
    async fn custom_parser_streams_items_and_routes_requests_through_frontier_guards() {
        let fetcher = Arc::new(CallbackFixture(Mutex::new(Vec::new())));
        let spec = CrawlSpec {
            start_urls: vec!["https://example.com/start".into()],
            max_pages: 3,
            max_depth: 1,
            concurrency: 1,
            obey_robots: true,
            link_deny: vec!["/denied".into()],
            ..CrawlSpec::default()
        };
        let mut page_urls = Vec::new();
        let mut emitted_items = Vec::new();
        let summary = crawl_with_parser(&spec, fetcher.clone(), &FollowUpParser, |event| {
            match event {
                SpiderEvent::Page(page) => page_urls.push((page.url.clone(), page.error.clone())),
                SpiderEvent::Item(item) => emitted_items.push(item.clone()),
            }
            Ok(())
        })
        .await
        .unwrap();

        assert_eq!(summary.visited, 3);
        assert_eq!(summary.successful, 2);
        assert_eq!(summary.failed, 1); // blocked by robots
        assert_eq!(summary.remaining, 0);
        assert_eq!(page_urls.len(), 3);
        assert_eq!(page_urls[0].0, "https://example.com/start");
        assert_eq!(page_urls[1].0, "https://example.com/next");
        assert_eq!(page_urls[2].0, "https://example.com/blocked");
        assert!(page_urls[2].1.as_ref().unwrap().contains("robots"));
        assert_eq!(
            emitted_items,
            [
                serde_json::json!({"page": "https://example.com/start", "depth": 0}),
                serde_json::json!({"page": "https://example.com/next", "depth": 1}),
            ]
        );
        let fetched = fetcher.0.lock().unwrap();
        assert_eq!(
            fetched
                .iter()
                .filter(|url| url.ends_with("/robots.txt"))
                .count(),
            1
        );
        assert!(!fetched.iter().any(|url| url.ends_with("/blocked")));
        assert!(!fetched.iter().any(|url| url.ends_with("/html-only")));
        assert!(!fetched.iter().any(|url| url.ends_with("/too-deep")));
        assert!(!fetched.iter().any(|url| url.ends_with("/denied")));
        assert!(!fetched.iter().any(|url| url.contains("elsewhere.example")));
    }

    #[tokio::test]
    async fn custom_parser_respects_max_pages_and_legacy_checkpoint_resume() {
        let directory = tempfile::tempdir().unwrap();
        let spec = CrawlSpec {
            start_urls: vec!["https://example.com/start".into()],
            max_pages: 2,
            max_depth: 2,
            crawldir: Some(directory.path().to_path_buf()),
            ..CrawlSpec::default()
        };
        let first = crawl_with_parser(
            &spec,
            Arc::new(CallbackFixture(Mutex::new(Vec::new()))),
            &FollowUpParser,
            |_| Ok(()),
        )
        .await
        .unwrap();
        assert_eq!(first.successful, 2);
        assert_eq!(first.visited, 2);
        assert_eq!(first.remaining, 0);
        let restored = restore(&spec).unwrap().unwrap();
        assert_eq!(restored.visited_hashes.len(), 2);
        assert!(restored.queue.is_empty());
        // Both crawl variants use the original checkpoint format and spec hash.
        let second = crawl(&spec, Arc::new(Mock), |_| panic!("must not refetch"))
            .await
            .unwrap();
        assert_eq!(second.visited, 2);
        assert_eq!(second.successful, 0);
        let third = crawl_with_parser(&spec, Arc::new(Mock), &FollowUpParser, |_| {
            panic!("must not parse or refetch")
        })
        .await
        .unwrap();
        assert_eq!(third.visited, 2);
    }

    struct RedirectFixture;

    impl Fetcher for RedirectFixture {
        fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
            Box::pin(async move {
                Ok(FetchPage {
                    headers: Default::default(),
                    status: 200,
                    url: if url.ends_with("/start") {
                        "https://example.com/final/sub/page".into()
                    } else {
                        url.into()
                    },
                    content_type: "text/plain".into(),
                    body: "ok".into(),
                })
            })
        }
    }

    struct RelativeParser;

    impl SpiderParser for RelativeParser {
        fn parse<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
            Box::pin(async move {
                if page.depth == 0 {
                    Ok(vec![SpiderOutput::Request(SpiderRequest::new("child"))])
                } else {
                    Ok(Vec::new())
                }
            })
        }
    }

    #[tokio::test]
    async fn relative_parser_requests_resolve_from_redirect_destination() {
        let spec = CrawlSpec {
            start_urls: vec!["https://example.com/start".into()],
            max_pages: 2,
            max_depth: 1,
            link_allow: vec!["/final/sub/child".into()],
            ..CrawlSpec::default()
        };
        let mut pages = Vec::new();
        let summary = crawl_with_parser(&spec, Arc::new(RedirectFixture), &RelativeParser, |e| {
            if let SpiderEvent::Page(page) = e {
                pages.push(page.url.clone());
            }
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(summary.visited, 2);
        assert_eq!(
            pages,
            [
                "https://example.com/start",
                "https://example.com/final/sub/child"
            ]
        );
    }

    struct RichRecorder(Mutex<Vec<SpiderRequest>>);

    impl Fetcher for RichRecorder {
        fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
            Box::pin(async move { panic!("rich path must call fetch_request, got URL-only {url}") })
        }

        fn fetch_request<'a>(&'a self, request: &'a SpiderRequest) -> RequestFetchFuture<'a> {
            Box::pin(async move {
                self.0.lock().unwrap().push(request.clone());
                Ok(FetchPage {
                    headers: Default::default(),
                    status: 200,
                    url: request.url.clone(),
                    content_type: "text/plain".into(),
                    body: "ok".into(),
                })
            })
        }
    }

    struct RichParser;

    impl SpiderParser for RichParser {
        fn parse<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
            Box::pin(async move {
                if page.depth != 0 {
                    return Ok(Vec::new());
                }
                let post = SpiderRequest::new("/same#fragment")
                    .method("post")
                    .header("x-test", "first")
                    .body(b"alpha".to_vec())
                    .priority(10);
                Ok(vec![
                    SpiderOutput::Request(SpiderRequest::new("/same")),
                    SpiderOutput::Request(post.clone()),
                    // Changed scheduling priority cannot bypass dedupe.
                    SpiderOutput::Request(post.priority(20)),
                    SpiderOutput::Request(
                        SpiderRequest::new("/same")
                            .method("POST")
                            .header("x-test", "first")
                            .body(b"beta".to_vec())
                            .priority(5),
                    ),
                    SpiderOutput::Request(
                        SpiderRequest::new("/same")
                            .method("POST")
                            .header("x-test", "first")
                            .body(b"gamma".to_vec())
                            .priority(5),
                    ),
                    SpiderOutput::Request(
                        SpiderRequest::new("/same")
                            .method("POST")
                            .header("x-test", "second")
                            .body(b"alpha".to_vec())
                            .priority(7),
                    ),
                    SpiderOutput::Request(
                        SpiderRequest::new("/same")
                            .method("PUT")
                            .header("x-test", "first")
                            .body(b"alpha".to_vec())
                            .priority(1),
                    ),
                ])
            })
        }
    }

    #[tokio::test]
    async fn rich_requests_reach_fetcher_with_headers_body_priority_and_distinct_dedupe() {
        let fetcher = Arc::new(RichRecorder(Mutex::new(Vec::new())));
        let spec = CrawlSpec {
            start_urls: vec!["https://example.org/start".into()],
            max_pages: 7,
            max_depth: 1,
            concurrency: 1,
            ..CrawlSpec::default()
        };
        let summary = crawl_with_parser(&spec, fetcher.clone(), &RichParser, |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(summary.visited, 7);
        assert_eq!(summary.successful, 7);
        let recorded = fetcher.0.lock().unwrap();
        assert_eq!(recorded.len(), 7);
        assert_eq!(recorded[0].url, "https://example.org/start");
        assert_eq!(
            recorded[1..].iter().map(|r| r.priority).collect::<Vec<_>>(),
            [10, 7, 5, 5, 1, 0]
        );
        assert_eq!(recorded[1].method, "POST");
        assert_eq!(recorded[1].body.as_deref(), Some(b"alpha".as_slice()));
        assert_eq!(recorded[1].headers["x-test"], "first");
        assert_eq!(recorded[1].url, "https://example.org/same");
        assert_eq!(recorded[2].headers["x-test"], "second");
        assert_eq!(recorded[3].body.as_deref(), Some(b"beta".as_slice()));
        assert_eq!(recorded[4].body.as_deref(), Some(b"gamma".as_slice()));
        assert_eq!(recorded[5].method, "PUT");
        assert_eq!(recorded[6].method, "GET");
    }

    #[tokio::test]
    async fn legacy_fetcher_does_not_silently_convert_rich_requests_to_get() {
        let error = Mock
            .fetch_request(&SpiderRequest::new("https://example.org/").method("POST"))
            .await
            .unwrap_err();
        assert!(matches!(error, SpiderFetchError::Unsupported(_)));
        assert!(Mock
            .fetch_request(&SpiderRequest::new("https://example.org/"))
            .await
            .is_ok());
        assert!(Mock
            .fetch_request(&SpiderRequest::new("https://example.org/").method("get"))
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn sensitive_requests_require_explicit_checkpoint_opt_in() {
        let dir = tempfile::tempdir().unwrap();
        let spec = CrawlSpec {
            start_urls: vec!["https://example.org/start".into()],
            crawldir: Some(dir.path().to_path_buf()),
            max_pages: 6,
            ..CrawlSpec::default()
        };
        let fetcher = Arc::new(RichRecorder(Mutex::new(Vec::new())));
        let error = crawl_with_parser(&spec, fetcher, &RichParser, |_| Ok(()))
            .await
            .unwrap_err();
        assert!(error.contains("persist_sensitive_requests"));
        assert!(!error.contains("first"));
        assert!(!state_path(&spec).unwrap().exists());
        // Priority/method alone have no sensitive checkpoint payload.
        let request = SpiderRequest::new("https://example.org/next")
            .method("DELETE")
            .priority(4);
        assert!(request.ensure_checkpoint_privacy(&spec).is_ok());
        assert!(matches!(
            request
                .header("Authorization", "secret")
                .ensure_checkpoint_privacy(&spec),
            Err(SpiderFetchError::SensitivePersistenceDenied)
        ));
    }

    #[test]
    fn header_case_identity_and_debug_redaction() {
        let mut valid_extension_method =
            SpiderRequest::new("https://example.org/").method("m-search");
        valid_extension_method.validate_fields().unwrap();
        assert_eq!(valid_extension_method.method, "M-SEARCH");
        let mut left = SpiderRequest::new("https://example.org/x?token=not-for-logs")
            .method("post")
            .header("X-Z", "private-value")
            .header("x-a", "another-private-value")
            .body(b"private-body".to_vec());
        let mut right = SpiderRequest::new("https://example.org/x?token=not-for-logs")
            .method("POST")
            .header("x-z", "private-value")
            .header("X-A", "another-private-value")
            .body(b"private-body".to_vec());
        // Upstream hashes the raw `method` argument, so the crawler's transport
        // normalization (uppercase, before any fingerprint is taken) is what
        // makes the two spellings the same request.
        left.validate_fields().unwrap();
        right.validate_fields().unwrap();
        let options = FingerprintOptions {
            include_headers: true,
            ..FingerprintOptions::default()
        };
        assert_eq!(
            left.update_fingerprint(options),
            right.update_fingerprint(options)
        );
        let debug = format!("{left:?}");
        for secret in ["not-for-logs", "private-value", "private-body"] {
            assert!(!debug.contains(secret));
        }
        let mut duplicate = SpiderRequest::new("https://example.org/x")
            .header("X-Key", "one")
            .header("x-key", "two");
        assert_eq!(
            duplicate.validate_fields(),
            Err(SpiderFetchError::InvalidRequest("invalid request headers"))
        );
    }

    #[test]
    fn frontier_payload_budget_is_bounded_and_preserves_state_on_failure() {
        let spec = CrawlSpec {
            start_urls: vec!["https://example.org/start".into()],
            max_pages: 10,
            max_depth: 1,
            ..CrawlSpec::default()
        };
        let rules = LinkRules::compile(&spec).unwrap();
        let visited = HashSet::new();
        let mut scheduler = Scheduler::new(SchedulerConfig::default());
        let mut payload_bytes = 0;
        for i in 0..4 {
            let outcome = enqueue_spider_request(
                SpiderRequest::new(format!("/upload-{i}"))
                    .method("POST")
                    .body(vec![42; 8 * 1024 * 1024]),
                "https://example.org/start",
                0,
                &spec,
                &rules,
                Frontier {
                    visited: &visited,
                    legacy_visited: &HashSet::new(),
                    scheduler: &mut scheduler,
                    reserved_payload_bytes: &mut payload_bytes,
                },
            )
            .unwrap();
            assert_eq!(outcome, EnqueueOutcome::Queued);
        }
        assert_eq!(payload_bytes, MAX_RESERVED_REQUEST_PAYLOAD_BYTES);
        let error = enqueue_spider_request(
            SpiderRequest::new("/upload-extra")
                .method("POST")
                .body(vec![42; 1]),
            "https://example.org/start",
            0,
            &spec,
            &rules,
            Frontier {
                visited: &visited,
                legacy_visited: &HashSet::new(),
                scheduler: &mut scheduler,
                reserved_payload_bytes: &mut payload_bytes,
            },
        )
        .unwrap_err();
        assert!(error.contains("32 MiB"));
        assert_eq!(scheduler.len(), 4);
        assert_eq!(payload_bytes, MAX_RESERVED_REQUEST_PAYLOAD_BYTES);
    }

    struct InflightBudgetParser;

    impl SpiderParser for InflightBudgetParser {
        fn parse<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
            Box::pin(async move {
                let count = match page.depth {
                    0 => 4,
                    1 => 2,
                    _ => 0,
                };
                Ok((0..count)
                    .map(|index| {
                        SpiderOutput::Request(
                            SpiderRequest::new(format!(
                                "/depth-{}/child-{index}-{}",
                                page.depth,
                                page.url.len()
                            ))
                            .method("POST")
                            .body(vec![index as u8; 8 * 1024 * 1024]),
                        )
                    })
                    .collect())
            })
        }
    }

    #[tokio::test]
    async fn completed_request_releases_capacity_but_inflight_requests_stay_reserved() {
        let spec = CrawlSpec {
            start_urls: vec!["https://example.org/start".into()],
            max_depth: 2,
            max_pages: 10,
            concurrency: 2,
            ..CrawlSpec::default()
        };
        let error = crawl_with_parser(
            &spec,
            Arc::new(RichRecorder(Mutex::new(Vec::new()))),
            &InflightBudgetParser,
            |_| Ok(()),
        )
        .await
        .unwrap_err();
        assert!(error.contains("32 MiB"));
    }

    #[tokio::test]
    async fn checkpoint_restores_rich_requests_without_changing_legacy_get_shape() {
        let dir = tempfile::tempdir().unwrap();
        let spec = CrawlSpec {
            start_urls: vec!["https://example.org/seed".into()],
            crawldir: Some(dir.path().to_path_buf()),
            persist_sensitive_requests: true,
            max_pages: 3,
            concurrency: 1,
            ..CrawlSpec::default()
        };
        let rich = SpiderRequest::new("https://example.org/seed")
            .method("POST")
            .header("x-test", "secret")
            .body(b"persisted".to_vec())
            .priority(9);
        persist(
            &spec,
            &Progress {
                queue: vec![
                    StoredRequest::Legacy(("https://example.org/seed".into(), 0)),
                    StoredRequest::Rich {
                        request: Box::new(rich.clone()),
                        depth: 1,
                    },
                ],
                ..Progress::default()
            },
        )
        .unwrap();
        let bytes = std::fs::read(state_path(&spec).unwrap()).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            json["queue"][0],
            serde_json::json!(["https://example.org/seed", 0])
        );
        assert_eq!(
            json["queue"][1]["request"]["body"],
            serde_json::json!([112, 101, 114, 115, 105, 115, 116, 101, 100])
        );
        let fetcher = Arc::new(RichRecorder(Mutex::new(Vec::new())));
        let result = crawl(&spec, fetcher.clone(), |_| Ok(())).await.unwrap();
        assert_eq!(result.visited, 2);
        {
            let calls = fetcher.0.lock().unwrap();
            assert_eq!(
                &calls[..],
                &[rich, SpiderRequest::new("https://example.org/seed")]
            );
        }
        let resumed = restore(&spec).unwrap().unwrap();
        assert!(resumed.queue.is_empty());
        assert_eq!(resumed.visited_hashes.len(), 2);
        let repeated = crawl(&spec, Arc::new(Mock), |_| panic!("unexpected refetch"))
            .await
            .unwrap();
        assert_eq!(repeated.visited, 2);
    }

    #[tokio::test]
    async fn auto_fetcher_sends_method_headers_and_body_over_real_local_http() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/submit", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let size = stream.read(&mut chunk).unwrap();
                if size == 0 {
                    break;
                }
                bytes.extend_from_slice(&chunk[..size]);
                if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                    let header = String::from_utf8_lossy(&bytes[..end]);
                    let length = header
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if bytes.len() >= end + 4 + length {
                        break;
                    }
                }
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nok")
                .unwrap();
            String::from_utf8(bytes).unwrap()
        });
        let http = rustscrapling_http::HttpClient::new(rustscrapling_http::HttpOptions {
            retries: 0,
            direct: true,
            ..rustscrapling_http::HttpOptions::default()
        })
        .unwrap();
        let fetcher = AutoFetcher(rustscrapling_fetch::Fetcher::new(
            http,
            rustscrapling_fetch::FetchOptions::default(),
        ));
        let request = SpiderRequest::new(url)
            .method("POST")
            .header("X-Spider-Test", "present")
            .body(b"real-wire-body".to_vec());
        let page = fetcher.fetch_request(&request).await.unwrap();
        assert_eq!(page.status, 200);
        assert_eq!(page.body, "ok");
        let wire = server.join().unwrap();
        assert!(wire.starts_with("POST /submit HTTP/1.1"), "{wire}");
        assert!(wire.to_ascii_lowercase().contains("x-spider-test: present"));
        assert!(wire.ends_with("real-wire-body"));
    }
    use serde_json::json;

    struct HookRecorder(Mutex<Vec<SpiderRequest>>);

    impl Fetcher for HookRecorder {
        fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
            Box::pin(async move { panic!("unexpected URL-only fetch {url}") })
        }

        fn fetch_request<'a>(&'a self, request: &'a SpiderRequest) -> RequestFetchFuture<'a> {
            Box::pin(async move {
                self.0.lock().unwrap().push(request.clone());
                if request.url.ends_with("/fail") {
                    return Err(SpiderFetchError::Backend("connection refused".into()));
                }
                Ok(FetchPage {
                    headers: Default::default(),
                    status: 200,
                    url: request.url.clone(),
                    content_type: "text/plain".into(),
                    body: "ok".into(),
                })
            })
        }
    }

    struct HookParser(Mutex<Vec<String>>);

    impl SpiderParser for HookParser {
        fn parse<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
            Box::pin(async move {
                self.0.lock().unwrap().push(format!(
                    "parse:{}:{}",
                    page.callback.as_deref().unwrap_or("parse"),
                    page.meta.get("n").map_or(String::new(), |n| n.to_string())
                ));
                match page.callback.as_deref() {
                    None => Ok(vec![
                        SpiderOutput::Request(
                            SpiderRequest::new("/detail")
                                .callback("detail")
                                .meta("n", json!(7))
                                .cookie("sid", "abc"),
                        ),
                        // Same URL again: filtered unless dont_filter.
                        SpiderOutput::Request(SpiderRequest::new("/detail").callback("detail")),
                        SpiderOutput::Request(
                            SpiderRequest::new("/start")
                                .dont_filter(true)
                                .callback("again"),
                        ),
                        SpiderOutput::Request(SpiderRequest::new("/fail").callback("never")),
                        SpiderOutput::Item(json!({"keep": true})),
                        SpiderOutput::Item(json!({"drop": true})),
                    ]),
                    Some("detail") => Err("detail parser failed".into()),
                    _ => Ok(Vec::new()),
                }
            })
        }

        fn on_error<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
            Box::pin(async move {
                self.0.lock().unwrap().push(format!(
                    "error:{}:{}",
                    page.callback.as_deref().unwrap_or("parse"),
                    page.error.as_deref().unwrap_or_default()
                ));
                Ok(vec![SpiderOutput::Item(json!({"recovered": page.url}))])
            })
        }

        fn on_scraped_item(&self, item: serde_json::Value) -> Option<serde_json::Value> {
            (item.get("drop").is_none()).then_some(item)
        }
    }

    #[tokio::test]
    async fn callbacks_meta_dont_filter_cookies_and_error_hooks() {
        let fetcher = Arc::new(HookRecorder(Mutex::new(Vec::new())));
        let parser = HookParser(Mutex::new(Vec::new()));
        let spec = CrawlSpec {
            start_urls: vec!["https://example.org/start".into()],
            max_pages: 10,
            max_depth: 2,
            concurrency: 1,
            ..CrawlSpec::default()
        };
        let mut items = Vec::new();
        let summary = crawl_with_parser(&spec, fetcher.clone(), &parser, |event| {
            if let SpiderEvent::Item(value) = event {
                items.push(value.clone());
            }
            Ok(())
        })
        .await
        .unwrap();
        let log = parser.0.lock().unwrap().clone();
        assert!(log.contains(&"parse:parse:".to_owned()), "{log:?}");
        assert!(log.contains(&"parse:detail:7".to_owned()), "{log:?}");
        assert!(
            log.contains(&"parse:again:".to_owned()),
            "dont_filter refetch: {log:?}"
        );
        assert!(
            log.contains(&"error:detail:detail parser failed".to_owned()),
            "{log:?}"
        );
        assert!(
            log.iter()
                .any(|entry| entry.starts_with("error:never:")
                    && entry.contains("connection refused")),
            "{log:?}"
        );
        assert_eq!(summary.parse_errors, 1);
        assert!(items.contains(&json!({"keep": true})));
        assert!(
            !items.contains(&json!({"drop": true})),
            "on_scraped_item drops items"
        );
        assert!(items.iter().any(|item| item.get("recovered").is_some()));
        let requests = fetcher.0.lock().unwrap().clone();
        let detail: Vec<_> = requests
            .iter()
            .filter(|r| r.url.ends_with("/detail"))
            .collect();
        assert_eq!(detail.len(), 1, "duplicate /detail is filtered");
        assert_eq!(
            detail[0].headers.get("Cookie").map(String::as_str),
            Some("sid=abc")
        );
        assert_eq!(
            requests
                .iter()
                .filter(|r| r.url.ends_with("/start"))
                .count(),
            2
        );
    }

    /// Upstream `Spider.__init__(interval=300.0)` and
    /// `CrawlerEngine._is_checkpoint_time`: the periodic save needs a crawldir,
    /// a positive interval, and enough elapsed time.
    #[test]
    fn the_checkpoint_interval_defaults_to_300_and_0_disables_it() {
        let spec = CrawlSpec::default();
        assert_eq!(spec.checkpoint_interval_secs, 300.0);
        assert_eq!(spec.logging_level, SpiderLogLevel::Debug);
        assert_eq!(spec.logging_format, DEFAULT_LOGGING_FORMAT);

        let checkpointed = CrawlSpec {
            crawldir: Some(PathBuf::from("/tmp/rustscrapling-interval-test")),
            ..CrawlSpec::default()
        };
        assert!(!checkpoint_due(&checkpointed, Duration::from_secs(299)));
        assert!(checkpoint_due(&checkpointed, Duration::from_secs(300)));
        assert!(checkpoint_due(&checkpointed, Duration::from_secs(301)));

        // Upstream `interval == 0` turns the periodic save off entirely.
        let off = CrawlSpec {
            checkpoint_interval_secs: 0.0,
            ..checkpointed.clone()
        };
        assert!(!checkpoint_due(&off, Duration::from_secs(100_000)));

        // Without a crawldir the checkpoint system is disabled.
        let no_dir = CrawlSpec {
            checkpoint_interval_secs: 1.0,
            ..CrawlSpec::default()
        };
        assert!(!checkpoint_due(&no_dir, Duration::from_secs(100)));

        // A negative or non-finite interval is refused, like upstream
        // `CheckpointManager.__init__`.
        for invalid in [-1.0, f64::NAN, f64::INFINITY] {
            let spec = CrawlSpec {
                start_urls: vec!["https://example.org/".into()],
                checkpoint_interval_secs: invalid,
                ..CrawlSpec::default()
            };
            let error = spec.validate().unwrap_err();
            assert!(
                error.contains("Checkpoints interval must be equal or greater than 0."),
                "{error}"
            );
        }
        // A specification able to save periodically passes validation.
        let spec = CrawlSpec {
            start_urls: vec!["https://example.org/".into()],
            checkpoint_interval_secs: 0.0,
            ..CrawlSpec::default()
        };
        assert!(spec.validate().is_ok());
    }

    /// A `logging_format` upstream's `Formatter` would reject cannot be
    /// configured, and the interval is not part of the checkpoint identity.
    #[test]
    fn logging_settings_are_validated_and_stay_out_of_the_spec_hash() {
        let spec = CrawlSpec {
            start_urls: vec!["https://example.org/".into()],
            logging_format: "%(process)d %(message)s".into(),
            ..CrawlSpec::default()
        };
        let error = spec.validate().unwrap_err();
        assert!(error.contains("invalid logging configuration"), "{error}");

        let baseline = CrawlSpec {
            start_urls: vec!["https://example.org/".into()],
            ..CrawlSpec::default()
        };
        let changed = CrawlSpec {
            checkpoint_interval_secs: 1.0,
            logging_level: SpiderLogLevel::Error,
            logging_format: "%(message)s".into(),
            logging_date_format: "%Y/%m/%d %H:%M:%S".into(),
            log_file: Some(PathBuf::from("/tmp/spider.log")),
            ..baseline.clone()
        };
        assert_eq!(spec_hash(&baseline).unwrap(), spec_hash(&changed).unwrap());
        // Reading a specification still takes the settings from TOML.
        let parsed = CrawlSpec::from_toml(
            "start_urls = [\"https://example.org/\"]\ncheckpoint_interval_secs = 0.0\nlogging_level = \"warning\"\n",
        )
        .unwrap();
        assert_eq!(parsed.checkpoint_interval_secs, 0.0);
        assert_eq!(parsed.logging_level, SpiderLogLevel::Warning);
    }
}
