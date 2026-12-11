//! `rustscrapling research` (§4.4): pluggable search provider (native RustXNG / SearXNG
//! HTTP JSON, external CLI plugin, or built-in keyless HTML search engines with sequential
//! fallback) -> concurrent bounded fetch -> URL canonicalization & SHA-256 content
//! deduplication -> optional WARC archive -> mechanically cited Markdown / JSONL output
//! from §4.1 provenance.

use clap::{Args, ValueEnum};
use rustscrapling_daemon::{
    DaemonClient, FetchRequest as DaemonFetchRequest, FetchTier as DaemonTier,
};
use rustscrapling_dom::html5_backend::{parse_html as parse_html5, Html5Options};
use rustscrapling_dom::{Dom, NodeId};
use rustscrapling_extract::{
    classify_source, extract_dom, extract_pdf_page, extract_primary_links_from_dom,
    extract_with_provenance, is_pdf, provenance_from_extracted_page, sha256_digest, ExtractOptions,
    PdfExtractOptions, PrimaryLinkCandidate, ProvenanceDocument, ProvenanceMeta,
    SourceClassificationInput, SourceSignal, WarcRecord, WarcWriter,
};
use rustscrapling_fetch::{ContentInput, FetchOptions, FetchResponse, FetchTier, Fetcher};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use rustscrapling_select::css::css;
use rustscrapling_select::Selection;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::process::Command as StdCommand;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use url::Url;

const DEFAULT_RESEARCH_TIMEOUT_SECS: u64 = 15;
/// Default per-source timeout applied by `--preset jp-news` when `--timeout`
/// is not explicitly overridden (#285).
const DEFAULT_JP_NEWS_TIMEOUT_SECS: u64 = 25;

/// Ergonomic opt-in research presets (#285).
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum ResearchPreset {
    /// Japanese domestic news & primary-source preset: sets `ja-JP` language,
    /// `general,news` categories (keeping general web engines alongside news
    /// when RustXNG/SearXNG news engines are sparse), primary-source preference
    /// (`--follow-primary`), and a 25s per-source timeout budget unless overridden.
    #[value(name = "jp-news")]
    JpNews,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum ResearchFormat {
    /// Markdown with numbered, mechanically generated footnotes.
    #[default]
    Md,
    /// One provenance block per line.
    Jsonl,
}

#[derive(Copy, Clone, Debug, Default, ValueEnum)]
pub enum ResearchTier {
    Http,
    #[default]
    Auto,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum SearchEngineChoice {
    /// Try built-in keyless engines in order (ddg -> mojeek -> bing).
    #[default]
    Auto,
    /// DuckDuckGo HTML endpoint.
    Ddg,
    /// Mojeek HTML endpoint.
    Mojeek,
    /// Bing HTML endpoint.
    Bing,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BuiltinSearchEngine {
    Ddg,
    Mojeek,
    Bing,
}

impl BuiltinSearchEngine {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ddg => "ddg",
            Self::Mojeek => "mojeek",
            Self::Bing => "bing",
        }
    }

    pub fn default_endpoint(&self) -> &'static str {
        match self {
            Self::Ddg => "https://html.duckduckgo.com/html/",
            Self::Mojeek => "https://www.mojeek.com/search",
            Self::Bing => "https://www.bing.com/search",
        }
    }

    fn override_env_var(&self) -> &'static str {
        match self {
            Self::Ddg => "RUSTSCRAPLING_BUILTIN_SEARCH_DDG_URL",
            Self::Mojeek => "RUSTSCRAPLING_BUILTIN_SEARCH_MOJEEK_URL",
            Self::Bing => "RUSTSCRAPLING_BUILTIN_SEARCH_BING_URL",
        }
    }
}

impl SearchEngineChoice {
    pub fn engines(&self) -> Vec<BuiltinSearchEngine> {
        match self {
            Self::Auto => vec![
                BuiltinSearchEngine::Ddg,
                BuiltinSearchEngine::Mojeek,
                BuiltinSearchEngine::Bing,
            ],
            Self::Ddg => vec![BuiltinSearchEngine::Ddg],
            Self::Mojeek => vec![BuiltinSearchEngine::Mojeek],
            Self::Bing => vec![BuiltinSearchEngine::Bing],
        }
    }
}

#[derive(Args, Debug, Clone)]
pub struct ResearchArgs {
    /// Research question / query passed to the search provider and BM25 ranker.
    pub query: String,
    /// External search provider command (or set RUSTSCRAPLING_SEARCH_PROVIDER_CMD).
    /// It is split on whitespace and run without a shell; `{query}` inside an
    /// argument is replaced by the query, otherwise the query is the last argument.
    #[arg(long)]
    pub provider_cmd: Option<String>,
    /// RustXNG / SearXNG or generic JSON search endpoint (or set RUSTXNG_ENDPOINT / RUSTSCRAPLING_SEARCH_PROVIDER_URL).
    #[arg(long)]
    pub provider_url: Option<String>,
    /// Built-in keyless search engine to use when no external provider is configured
    /// (default: auto, which tries ddg -> mojeek -> bing in order).
    #[arg(long, value_enum)]
    pub search_engine: Option<SearchEngineChoice>,
    /// Optional search categories passed to RustXNG/SearXNG (e.g. "general,it,science").
    #[arg(long)]
    pub categories: Option<String>,
    /// Optional language code passed to RustXNG/SearXNG (e.g. "ja-JP", "en-US").
    #[arg(long)]
    pub language: Option<String>,
    /// Opt-in research preset (e.g. `jp-news` for Japanese news queries with
    /// RustXNG/SearXNG: defaults to `ja-JP`, `general,news`, primary-source
    /// preference, and a generous timeout budget without overriding explicit flags).
    #[arg(long, value_enum)]
    pub preset: Option<ResearchPreset>,
    /// Explicit seed URLs (combinable with or used without a search provider).
    #[arg(long = "url")]
    pub urls: Vec<String>,
    /// Maximum number of unique URLs to fetch.
    #[arg(long, default_value_t = 8)]
    pub max_urls: usize,
    /// Maximum concurrent fetch tasks.
    #[arg(long, default_value_t = 6)]
    pub concurrency: usize,
    /// Acquisition tier: "auto" (default; escalates to Obscura or Chrome when
    /// one is installed, as `rustscrapling auto` does) or "http".
    #[arg(long, value_enum, default_value_t = ResearchTier::Auto)]
    pub tier: ResearchTier,
    /// Optional WARC/1.1 archive path (.warc or .warc.gz) to record fetched pages for replay.
    #[arg(long)]
    pub warc: Option<PathBuf>,
    /// Output format.
    #[arg(long, value_enum, default_value_t = ResearchFormat::Md)]
    pub format: ResearchFormat,
    /// Per-source character budget in `--format md` (0 = unlimited).
    #[arg(long, default_value_t = 1200)]
    pub max_chars_per_url: usize,
    /// Optional total character budget across all sources in `--format md`.
    #[arg(long)]
    pub max_chars: Option<usize>,
    /// Follow 1 hop from secondary articles to cited primary sources (PDFs, official
    /// docs, papers, specs, releases) within --max-urls, token budget, max_per_host,
    /// and SSRF guards.
    #[arg(long)]
    pub follow_primary: bool,
    /// Expand the base query into multiple complementary angles (definition, timeline,
    /// comparison, primary sources, counter-evidence) and search them in parallel with
    /// round-robin URL deduplication.
    #[arg(long)]
    pub expand: bool,
    /// Direct HTTP without environment proxies.
    #[arg(long)]
    pub direct: bool,
    /// Request timeout in seconds.
    #[arg(long, default_value_t = DEFAULT_RESEARCH_TIMEOUT_SECS)]
    pub timeout: u64,
    /// Fall back to the latest Wayback Machine 200 snapshot on 404, 410, DNS failure, or connection refused.
    #[arg(long)]
    pub archive_fallback: bool,
    /// Opt-in Local Research Brain: serve fresh cached hits offline and auto-index newly fetched pages (default: off).
    #[arg(long)]
    pub use_brain: bool,
    /// Local Research Brain storage directory (overrides RUSTSCRAPLING_BRAIN_DIR).
    #[arg(long, value_name = "DIR")]
    pub brain_dir: Option<PathBuf>,
    /// Freshness TTL in seconds for Local Research Brain cache lookups and newly indexed pages.
    #[arg(long, value_name = "SECS")]
    pub brain_ttl: Option<u64>,
    #[command(flatten)]
    pub filters: crate::research_filters::ResearchFilterArgs,
    #[command(flatten)]
    pub limitbreak: crate::limitbreak::LimitBreakArgs,
}

/// Apply opt-in preset defaults without overriding any explicit user flags (#285).
pub(crate) fn apply_research_preset(args: &mut ResearchArgs) {
    let Some(preset) = args.preset else {
        return;
    };
    match preset {
        ResearchPreset::JpNews => {
            if args.language.is_none() && args.filters.langs.is_empty() {
                args.language = Some("ja-JP".to_string());
            }
            if args.categories.is_none() {
                args.categories = Some("general,news".to_string());
            }
            args.follow_primary = true;
            if args.timeout == DEFAULT_RESEARCH_TIMEOUT_SECS {
                args.timeout = DEFAULT_JP_NEWS_TIMEOUT_SECS;
            }
        }
    }
}

/// Compute the per-source HTTP tier budget for `rscr research` in `auto` mode (#285).
///
/// Heavy domestic news portals routinely take 6-10 s on cold TLS/proxy hops,
/// so the default 1/3 share (5 s out of 15 s) drops primary sources too
/// aggressively. Give HTTP 2/3 of the per-source `--timeout` budget (10 s at
/// the 15 s default), capped at `AUTO_HTTP_TIER_CAP` (15 s), while preserving
/// at least 1/3 headroom for browser fallback.
pub(crate) fn research_http_tier_budget(overall: std::time::Duration) -> std::time::Duration {
    let two_thirds = overall.saturating_mul(2) / 3;
    let bounded = two_thirds.min(rustscrapling_fetch::AUTO_HTTP_TIER_CAP);
    if bounded.is_zero() && !overall.is_zero() {
        std::time::Duration::from_millis(1)
    } else {
        bounded
    }
}

/// Do not silently ignore transport options that the daemon cannot represent
/// in its typed request (matching `network::daemon_compatible`).
pub(crate) fn daemon_compatible(args: &ResearchArgs) -> bool {
    !args.direct
        && args.timeout == DEFAULT_RESEARCH_TIMEOUT_SECS
        && !args.archive_fallback
        && args.preset.is_none()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub url: String,
    pub title: String,
    pub snippet: String,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SearchAttemptOutcome {
    Ok,
    Blocked,
    HttpStatus,
    NetworkError,
    DecodeError,
    ParseError,
    EmptyResults,
}

impl SearchAttemptOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Blocked => "blocked",
            Self::HttpStatus => "http_status",
            Self::NetworkError => "network_error",
            Self::DecodeError => "decode_error",
            Self::ParseError => "parse_error",
            Self::EmptyResults => "empty_results",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchAttempt {
    pub engine: String,
    pub outcome: SearchAttemptOutcome,
    pub status: Option<u16>,
    pub hits: usize,
    pub reason: Option<String>,
}

impl SearchAttempt {
    pub fn to_json(&self) -> serde_json::Value {
        json!({
            "engine": self.engine,
            "outcome": self.outcome.as_str(),
            "status": self.status,
            "hits": self.hits,
            "reason": self.reason,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchMetadata {
    pub engine: Option<String>,
    pub attempts: Vec<SearchAttempt>,
}

impl SearchMetadata {
    pub fn to_json(&self) -> serde_json::Value {
        json!({
            "engine": self.engine,
            "attempts": self.attempts.iter().map(SearchAttempt::to_json).collect::<Vec<_>>(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltinEngineSpec {
    pub engine: BuiltinSearchEngine,
    pub endpoint: String,
}

impl BuiltinEngineSpec {
    pub fn default_for(choice: SearchEngineChoice) -> Vec<Self> {
        choice
            .engines()
            .into_iter()
            .map(|engine| {
                let endpoint = std::env::var(engine.override_env_var())
                    .ok()
                    .filter(|v| !v.trim().is_empty())
                    .unwrap_or_else(|| engine.default_endpoint().to_string());
                Self { engine, endpoint }
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltinSearchResult {
    pub engine: BuiltinSearchEngine,
    pub hits: Vec<SearchHit>,
    pub attempts: Vec<SearchAttempt>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltinSearchError {
    pub attempts: Vec<SearchAttempt>,
}

impl fmt::Display for BuiltinSearchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "all built-in search engines failed: ")?;
        for (i, attempt) in self.attempts.iter().enumerate() {
            if i > 0 {
                write!(f, "; ")?;
            }
            let detail = attempt.reason.as_deref().unwrap_or("unknown failure");
            write!(
                f,
                "{} ({}: {})",
                attempt.engine,
                attempt.outcome.as_str(),
                detail
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for BuiltinSearchError {}

pub trait SearchProvider {
    fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>, String>;
}

pub struct CommandSearchProvider {
    pub cmd_template: String,
}

impl CommandSearchProvider {
    /// The provider's argv. The query is always one argument of its own (or
    /// part of one), never shell text: a query such as `$(rm -rf ~)` reaches
    /// the provider verbatim instead of being executed.
    pub fn argv(&self, query: &str) -> Result<Vec<String>, String> {
        let mut argv: Vec<String> = self
            .cmd_template
            .split_whitespace()
            .map(|part| part.replace("{query}", query))
            .collect();
        if argv.is_empty() {
            return Err("search provider command is empty".into());
        }
        if !self.cmd_template.contains("{query}") {
            argv.push(query.to_string());
        }
        Ok(argv)
    }
}

impl SearchProvider for CommandSearchProvider {
    fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>, String> {
        let argv = self.argv(query)?;
        let output = StdCommand::new(&argv[0])
            .args(&argv[1..])
            .output()
            .map_err(|e| format!("running search provider command {:?}: {e}", argv[0]))?;
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "search provider exited with {}: {err}",
                output.status
            ));
        }
        let raw = String::from_utf8_lossy(&output.stdout);
        parse_provider_json(&raw, limit)
    }
}

pub fn parse_provider_json(raw: &str, limit: usize) -> Result<Vec<SearchHit>, String> {
    let val: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("invalid search provider JSON: {e}"))?;
    let mut hits = Vec::new();
    let arr_opt = val
        .as_array()
        .or_else(|| val.get("results").and_then(|v| v.as_array()))
        .or_else(|| val.get("urls").and_then(|v| v.as_array()));
    let Some(arr) = arr_opt else {
        return Err("search provider JSON must be an array or object with `results`/`urls`".into());
    };
    for item in arr {
        if let Some(u) = item.as_str() {
            hits.push(SearchHit {
                url: u.to_string(),
                title: String::new(),
                snippet: String::new(),
            });
        } else if let Some(u) = item.get("url").and_then(|v| v.as_str()) {
            let title = item
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let snippet = item
                .get("snippet")
                .or_else(|| item.get("content"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            hits.push(SearchHit {
                url: u.to_string(),
                title,
                snippet,
            });
        }
    }
    hits.truncate(limit);
    Ok(hits)
}

fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn decode_base64url(input: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for b in input.bytes() {
        if b == b'=' {
            break;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            bytes.push(((buf >> bits) & 0xff) as u8);
        }
    }
    String::from_utf8(bytes).ok()
}

/// Unwrap search engine redirect wrappers (such as DuckDuckGo `/l/?uddg=...`
/// and Bing `/ck/a?...&u=a1...`) to their clean HTTP(S) target URL.
pub fn unwrap_search_redirect_url(engine: BuiltinSearchEngine, raw_href: &str) -> Option<String> {
    let trimmed = raw_href.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("javascript:") {
        return None;
    }

    let normalized = if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else {
        trimmed.to_string()
    };

    let base = Url::parse(engine.default_endpoint()).ok()?;
    let parsed = Url::parse(&normalized)
        .or_else(|_| base.join(&normalized))
        .ok()?;

    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let path = parsed.path();

    // DuckDuckGo redirect wrapper: /l/?uddg=<percent-encoded-url>
    if (engine == BuiltinSearchEngine::Ddg
        || host == "duckduckgo.com"
        || host.ends_with(".duckduckgo.com"))
        && (path == "/l/" || path == "/l")
    {
        let target = parsed
            .query_pairs()
            .find(|(k, _)| k == "uddg")
            .map(|(_, v)| v.into_owned())?;
        let target_url = Url::parse(&target).ok()?;
        return matches!(target_url.scheme(), "http" | "https").then(|| target_url.to_string());
    }

    // Skip DuckDuckGo ad redirects.
    if (host == "duckduckgo.com" || host.ends_with(".duckduckgo.com")) && path == "/y.js" {
        return None;
    }

    // Bing click redirect wrapper: /ck/a?...&u=a1<base64url>
    if (engine == BuiltinSearchEngine::Bing || host == "bing.com" || host.ends_with(".bing.com"))
        && path.starts_with("/ck/a")
    {
        let u_val = parsed
            .query_pairs()
            .find(|(k, _)| k == "u")
            .map(|(_, v)| v.into_owned())?;
        let decoded = if let Some(b64) = u_val.strip_prefix("a1") {
            decode_base64url(b64)?
        } else {
            u_val
        };
        let target_url = Url::parse(&decoded).ok()?;
        return matches!(target_url.scheme(), "http" | "https").then(|| target_url.to_string());
    }

    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }

    Some(parsed.to_string())
}

fn select_elements(dom: &Dom, scope: NodeId, selector: &str) -> Result<Vec<NodeId>, String> {
    let matches =
        css(dom, scope, selector).map_err(|e| format!("CSS selector '{selector}': {e}"))?;
    Ok(matches
        .into_iter()
        .filter_map(|sel| match sel {
            Selection::Element(id) => Some(id),
            Selection::Text(_) => None,
        })
        .collect())
}

fn select_first_element(
    dom: &Dom,
    scope: NodeId,
    selectors: &[&str],
) -> Result<Option<NodeId>, String> {
    for selector in selectors {
        let elems = select_elements(dom, scope, selector)?;
        if let Some(first) = elems.into_iter().next() {
            return Ok(Some(first));
        }
    }
    Ok(None)
}

/// Extract `(url, title, snippet)` search hits from a built-in engine's HTML
/// response using `rustscrapling-select` CSS selectors.
pub fn parse_builtin_search_html(
    engine: BuiltinSearchEngine,
    html: &str,
    limit: usize,
) -> Result<Vec<SearchHit>, String> {
    let dom = parse_html5(html, &Html5Options::default())?;
    let Some(root) = dom.document_element() else {
        return Ok(Vec::new());
    };

    let (container_selectors, link_selectors, snippet_selectors): (&[&str], &[&str], &[&str]) =
        match engine {
            BuiltinSearchEngine::Ddg => (
                &[".result"],
                &["a.result__a", ".result__title a"],
                &[".result__snippet", ".result__body"],
            ),
            BuiltinSearchEngine::Mojeek => (
                &[
                    "ul.results-standard > li",
                    ".results-standard li",
                    "li.result",
                ],
                &["a.title", "h2 a", "a.ob"],
                &["p.s", ".s", "p"],
            ),
            BuiltinSearchEngine::Bing => (
                &["li.b_algo"],
                &["h2 a", ".b_title a", "a"],
                &[
                    ".b_caption p",
                    "p.b_lineclamp2",
                    "p.b_lineclamp3",
                    "p.b_lineclamp4",
                    ".b_snippet",
                    "p",
                ],
            ),
        };

    let mut containers = Vec::new();
    for sel in container_selectors {
        let found = select_elements(&dom, root, sel)?;
        if !found.is_empty() {
            containers = found;
            break;
        }
    }

    let mut seen = HashSet::new();
    let mut hits = Vec::new();
    for container in containers {
        if engine == BuiltinSearchEngine::Ddg {
            if let Some(classes) = dom.attr(container, "class") {
                if classes
                    .split_whitespace()
                    .any(|tok| tok == "result--ad" || tok == "result--more")
                {
                    continue;
                }
            }
        }

        let Some(link_id) = select_first_element(&dom, container, link_selectors)? else {
            continue;
        };
        let Some(raw_href) = dom.attr(link_id, "href") else {
            continue;
        };
        let Some(url) = unwrap_search_redirect_url(engine, raw_href) else {
            continue;
        };
        let key = canonicalize_url(&url);
        if !seen.insert(key) {
            continue;
        }

        let title = normalize_ws(&dom.text_content(link_id));
        let snippet = match select_first_element(&dom, container, snippet_selectors)? {
            Some(snip_id) => normalize_ws(&dom.text_content(snip_id)),
            None => String::new(),
        };

        hits.push(SearchHit {
            url,
            title,
            snippet,
        });
        if hits.len() >= limit {
            break;
        }
    }

    Ok(hits)
}

pub fn build_builtin_search_url(endpoint: &str, query: &str) -> Result<String, String> {
    let mut parsed = Url::parse(endpoint)
        .map_err(|e| format!("invalid built-in search endpoint '{endpoint}': {e}"))?;
    parsed.query_pairs_mut().append_pair("q", query);
    Ok(parsed.to_string())
}

fn detect_block_reason(status: u16, html: &str) -> Option<String> {
    if status == 202 {
        return Some("HTTP 202 anti-bot challenge".to_string());
    }
    let lower = html.to_ascii_lowercase();
    let markers = [
        ("anomaly.js", "anti-bot anomaly challenge"),
        ("bots use duckduckgo", "DuckDuckGo bot challenge"),
        ("please complete the following challenge", "bot challenge"),
        ("g-recaptcha", "reCAPTCHA challenge"),
        ("h-captcha", "hCaptcha challenge"),
        ("cf-chl-", "Cloudflare challenge"),
        ("verify you are human", "human verification challenge"),
        ("unusual traffic", "unusual traffic block"),
        ("are you a robot", "robot verification challenge"),
        ("captcha", "CAPTCHA challenge"),
        ("access denied", "access denied"),
    ];
    for (needle, label) in markers {
        if lower.contains(needle) {
            return Some(format!("{label} detected"));
        }
    }
    None
}

/// Query built-in keyless HTML search engines sequentially, falling back on
/// blocks, HTTP/network/parse errors, or empty results. Never returns empty
/// results as success.
pub async fn search_builtin_engines(
    http: &HttpClient,
    specs: &[BuiltinEngineSpec],
    query: &str,
    language: Option<&str>,
    limit: usize,
) -> Result<BuiltinSearchResult, BuiltinSearchError> {
    let mut attempts = Vec::with_capacity(specs.len());
    let accept_lang = language
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("en-US,en;q=0.9");

    for spec in specs {
        let engine_name = spec.engine.as_str().to_string();
        let search_url = match build_builtin_search_url(&spec.endpoint, query) {
            Ok(u) => u,
            Err(e) => {
                attempts.push(SearchAttempt {
                    engine: engine_name,
                    outcome: SearchAttemptOutcome::ParseError,
                    status: None,
                    hits: 0,
                    reason: Some(e),
                });
                continue;
            }
        };

        let req = HttpRequest::get(search_url)
            .header(
                "Accept",
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            )
            .header("Accept-Language", accept_lang);

        let resp = match http.request(req).await {
            Ok(r) => r,
            Err(e) => {
                attempts.push(SearchAttempt {
                    engine: engine_name,
                    outcome: SearchAttemptOutcome::NetworkError,
                    status: None,
                    hits: 0,
                    reason: Some(e.to_string()),
                });
                continue;
            }
        };

        if resp.status == 403 || resp.status == 429 {
            attempts.push(SearchAttempt {
                engine: engine_name,
                outcome: SearchAttemptOutcome::Blocked,
                status: Some(resp.status),
                hits: 0,
                reason: Some(format!("HTTP {} (blocked or rate-limited)", resp.status)),
            });
            continue;
        }

        if !(200..300).contains(&resp.status) {
            attempts.push(SearchAttempt {
                engine: engine_name,
                outcome: SearchAttemptOutcome::HttpStatus,
                status: Some(resp.status),
                hits: 0,
                reason: Some(format!("HTTP {}", resp.status)),
            });
            continue;
        }

        let html = match ContentInput::from(&resp).decode_source() {
            Ok(s) => s,
            Err(e) => {
                attempts.push(SearchAttempt {
                    engine: engine_name,
                    outcome: SearchAttemptOutcome::DecodeError,
                    status: Some(resp.status),
                    hits: 0,
                    reason: Some(e.message),
                });
                continue;
            }
        };

        let hits = match parse_builtin_search_html(spec.engine, &html, limit.max(1)) {
            Ok(h) => h,
            Err(e) => {
                attempts.push(SearchAttempt {
                    engine: engine_name,
                    outcome: SearchAttemptOutcome::ParseError,
                    status: Some(resp.status),
                    hits: 0,
                    reason: Some(e),
                });
                continue;
            }
        };

        if !hits.is_empty() {
            attempts.push(SearchAttempt {
                engine: engine_name,
                outcome: SearchAttemptOutcome::Ok,
                status: Some(resp.status),
                hits: hits.len(),
                reason: None,
            });
            return Ok(BuiltinSearchResult {
                engine: spec.engine,
                hits,
                attempts,
            });
        }

        if let Some(block_reason) = detect_block_reason(resp.status, &html) {
            attempts.push(SearchAttempt {
                engine: engine_name,
                outcome: SearchAttemptOutcome::Blocked,
                status: Some(resp.status),
                hits: 0,
                reason: Some(block_reason),
            });
        } else {
            attempts.push(SearchAttempt {
                engine: engine_name,
                outcome: SearchAttemptOutcome::EmptyResults,
                status: Some(resp.status),
                hits: 0,
                reason: Some("no search results extracted".to_string()),
            });
        }
    }

    Err(BuiltinSearchError { attempts })
}

/// Canonicalize URL by removing fragments, common tracking params (`utm_*`, `fbclid`, `gclid`),
/// and trailing slashes for accurate deduplication.
pub fn canonicalize_url(raw: &str) -> String {
    let trimmed = raw.trim();
    let Ok(mut parsed) = Url::parse(trimmed) else {
        return trimmed.trim_end_matches('/').to_string();
    };
    parsed.set_fragment(None);
    let kept: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| {
            let low = k.to_ascii_lowercase();
            // `ref` is not stripped: on sites such as GitHub it selects
            // different content (`?ref=<branch>`).
            !low.starts_with("utm_") && low != "fbclid" && low != "gclid"
        })
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept.is_empty() {
        parsed.set_query(None);
    } else {
        let mut ser = parsed.query_pairs_mut();
        ser.clear();
        for (k, v) in kept {
            ser.append_pair(&k, &v);
        }
    }
    let s = parsed.to_string();
    s.trim_end_matches('/').to_string()
}

pub fn deduplicate_urls(urls: impl IntoIterator<Item = String>, limit: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for u in urls {
        let trimmed = u.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = canonicalize_url(trimmed);
        if seen.insert(key) {
            out.push(trimmed.to_string());
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

/// Deduplicate URLs while preferring domain diversity (at most `max_per_host`
/// URLs per host in the primary pass, backfilling from overflow if fewer than
/// `limit` unique URLs were selected).
pub fn select_diverse_urls(
    urls: impl IntoIterator<Item = String>,
    limit: usize,
    max_per_host: usize,
) -> Vec<String> {
    if limit == 0 {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    let mut host_counts = std::collections::HashMap::<String, usize>::new();
    let mut primary = Vec::new();
    let mut overflow = Vec::new();
    for u in urls {
        let trimmed = u.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = canonicalize_url(trimmed);
        if !seen.insert(key) {
            continue;
        }
        let host = Url::parse(trimmed)
            .ok()
            .and_then(|p| p.host_str().map(|h| h.to_ascii_lowercase()))
            .unwrap_or_default();
        let count = host_counts.entry(host).or_insert(0);
        if max_per_host == 0 || *count < max_per_host {
            *count += 1;
            primary.push(trimmed.to_string());
            if primary.len() >= limit {
                return primary;
            }
        } else {
            overflow.push(trimmed.to_string());
        }
    }
    for u in overflow {
        if primary.len() >= limit {
            break;
        }
        primary.push(u);
    }
    primary
}

pub fn build_search_endpoint_url(
    endpoint: &str,
    query: &str,
    categories: Option<&str>,
    language: Option<&str>,
) -> Result<String, String> {
    let mut parsed =
        Url::parse(endpoint).map_err(|e| format!("invalid provider_url '{endpoint}': {e}"))?;
    {
        let mut pairs = parsed.query_pairs_mut();
        pairs.append_pair("q", query);
        if !endpoint.contains("format=") {
            pairs.append_pair("format", "json");
        }
        if let Some(cats) = categories {
            if !cats.is_empty() {
                pairs.append_pair("categories", cats);
            }
        }
        if let Some(lang) = language {
            if !lang.is_empty() {
                pairs.append_pair("language", lang);
            }
        }
    }
    Ok(parsed.to_string())
}

/// One fetched page that yielded citable blocks.
struct Fetched {
    order: usize,
    lang: Option<String>,
    digest: String,
    doc: ProvenanceDocument,
    signal: SourceSignal,
    primary_links: Vec<PrimaryLinkCandidate>,
    from_brain: bool,
}

/// A 1-hop primary source candidate selected for follow-up fetching.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PrimaryHopTarget {
    url: String,
    cited_by: String,
    score: u32,
}

pub(crate) fn host_of_url(raw: &str) -> String {
    Url::parse(raw.trim())
        .ok()
        .and_then(|p| p.host_str().map(|h| h.to_ascii_lowercase()))
        .unwrap_or_default()
}

/// Select up to `remaining_budget` 1-hop primary source targets from fetched secondary
/// articles while strictly respecting deduplication (`fetched_url_set`) and `max_per_host`.
fn select_primary_hop_urls(
    fetched: &[Fetched],
    fetched_url_set: &HashSet<String>,
    host_counts: &HashMap<String, usize>,
    remaining_budget: usize,
    max_per_host: usize,
) -> Vec<PrimaryHopTarget> {
    if remaining_budget == 0 {
        return Vec::new();
    }
    let mut ranked: Vec<(u32, usize, PrimaryHopTarget)> = Vec::new();
    for item in fetched {
        if item.signal.tier.is_primary_like() {
            continue;
        }
        for cand in &item.primary_links {
            ranked.push((
                cand.score,
                item.order,
                PrimaryHopTarget {
                    url: cand.url.clone(),
                    cited_by: item.doc.source_url.clone(),
                    score: cand.score,
                },
            ));
        }
    }
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let mut seen = fetched_url_set.clone();
    let mut counts = host_counts.clone();
    let mut selected = Vec::new();
    for (_, _, target) in ranked {
        if selected.len() >= remaining_budget {
            break;
        }
        let canon = canonicalize_url(&target.url);
        if !seen.insert(canon) {
            continue;
        }
        let host = host_of_url(&target.url);
        let count = counts.entry(host).or_insert(0);
        if max_per_host > 0 && *count >= max_per_host {
            continue;
        }
        *count += 1;
        selected.push(target);
    }
    selected
}

/// Why a candidate URL produced no document.
pub(crate) struct Skipped {
    pub(crate) url: String,
    pub(crate) kind: String,
    pub(crate) message: String,
}

pub(crate) fn skipped(url: &str, kind: &str, message: impl Into<String>) -> Skipped {
    Skipped {
        url: url.to_string(),
        kind: kind.to_string(),
        message: message.into(),
    }
}

pub(crate) enum ResearchBackend {
    Daemon(DaemonClient),
    Direct(Box<Fetcher>),
}

fn discover_research_fetch_handlers() -> Option<Arc<rustscrapling_fetch::PluginRegistry>> {
    let registry = rustscrapling_fetch::PluginRegistry::discover_default().ok()?;
    if registry.plugins_with_capability("fetch_handler").is_empty() {
        None
    } else {
        Some(Arc::new(registry))
    }
}

fn push_html_escaped(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
}

fn handler_output_to_fetch_response(
    plugin_id: &str,
    output: rustscrapling_fetch::FetchHandlerOutput,
    tier: FetchTier,
) -> FetchResponse {
    let mut html = String::from("<!DOCTYPE html><html><head><meta charset=\"utf-8\">");
    if let Some(title) = output.title.as_deref().filter(|t| !t.trim().is_empty()) {
        html.push_str("<title>");
        push_html_escaped(&mut html, title);
        html.push_str("</title>");
    }
    html.push_str("</head><body><article>");
    let mut paragraph_buf: Vec<&str> = Vec::new();
    let flush_para = |html: &mut String, buf: &mut Vec<&str>| {
        if !buf.is_empty() {
            html.push_str("<p>");
            push_html_escaped(html, &buf.join(" "));
            html.push_str("</p>");
            buf.clear();
        }
    };
    for line in output.markdown.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            flush_para(&mut html, &mut paragraph_buf);
            continue;
        }
        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) {
            let rest = &trimmed[hashes..];
            if rest.starts_with(' ') || rest.starts_with('\t') {
                flush_para(&mut html, &mut paragraph_buf);
                let heading = rest.trim().trim_end_matches('#').trim();
                if !heading.is_empty() {
                    html.push_str(&format!("<h{hashes}>"));
                    push_html_escaped(&mut html, heading);
                    html.push_str(&format!("</h{hashes}>"));
                }
                continue;
            }
        }
        paragraph_buf.push(trimmed);
    }
    flush_para(&mut html, &mut paragraph_buf);
    html.push_str("</article></body></html>");
    FetchResponse::new(
        output.status,
        output.url,
        vec![(
            "content-type".to_owned(),
            "text/html; charset=utf-8".to_owned(),
        )],
        html.into_bytes(),
        tier,
    )
    .with_optional_protocol(Some(format!("handler:{plugin_id}")))
}

async fn invoke_research_fetch_handler(
    registry: Arc<rustscrapling_fetch::PluginRegistry>,
    plugin_id: String,
    url: String,
    tier: FetchTier,
    timeout: std::time::Duration,
) -> Result<FetchResponse, Skipped> {
    let tier_name = match tier {
        FetchTier::Auto => "auto",
        FetchTier::Http => "http",
        FetchTier::Browser => "browser",
        FetchTier::Headed => "headed",
    };
    let url_bg = url.clone();
    let plugin_id_bg = plugin_id.clone();
    let joined = tokio::task::spawn_blocking(move || {
        let Some(plugin) = registry.find_plugin(&plugin_id_bg) else {
            return Err(format!("fetch_handler plugin '{plugin_id_bg}' not found"));
        };
        let output = registry
            .invoke_fetch_handler(plugin, &url_bg, tier_name, Some(timeout))
            .map_err(|e| e.to_string())?;
        Ok(handler_output_to_fetch_response(
            &plugin_id_bg,
            output,
            tier,
        ))
    })
    .await
    .map_err(|e| skipped(&url, "plugin", format!("fetch_handler join error: {e}")))?;
    joined.map_err(|msg| skipped(&url, "plugin", msg))
}

async fn fetch_direct_with_handlers(
    fetcher: &Fetcher,
    url: &str,
    tier: FetchTier,
    timeout: std::time::Duration,
    plugins: Option<Arc<rustscrapling_fetch::PluginRegistry>>,
) -> Result<FetchResponse, Skipped> {
    if let Some(registry) = plugins {
        match registry.match_fetch_handler(url) {
            Err(err) => return Err(skipped(url, "plugin", err.to_string())),
            Ok(Some(plugin)) => {
                let plugin_id = plugin.id.clone();
                let when = plugin.effective_when();
                match when {
                    rustscrapling_fetch::FetchHandlerWhen::Always => {
                        return invoke_research_fetch_handler(
                            registry,
                            plugin_id,
                            url.to_owned(),
                            tier,
                            timeout,
                        )
                        .await;
                    }
                    rustscrapling_fetch::FetchHandlerWhen::Prefer => {
                        if let Ok(resp) = invoke_research_fetch_handler(
                            Arc::clone(&registry),
                            plugin_id,
                            url.to_owned(),
                            tier,
                            timeout,
                        )
                        .await
                        {
                            return Ok(resp);
                        }
                        return fetcher
                            .fetch(HttpRequest::get(url.to_owned()), tier)
                            .await
                            .map_err(|e| skipped(url, e.kind.as_str(), e.message));
                    }
                    rustscrapling_fetch::FetchHandlerWhen::Fallback => {
                        return match fetcher.fetch(HttpRequest::get(url.to_owned()), tier).await {
                            Ok(resp) => Ok(resp),
                            Err(_) => {
                                invoke_research_fetch_handler(
                                    registry,
                                    plugin_id,
                                    url.to_owned(),
                                    tier,
                                    timeout,
                                )
                                .await
                            }
                        };
                    }
                }
            }
            Ok(None) => {}
        }
    }
    fetcher
        .fetch(HttpRequest::get(url.to_owned()), tier)
        .await
        .map_err(|e| skipped(url, e.kind.as_str(), e.message))
}

pub(crate) async fn fetch_one(
    backend: &ResearchBackend,
    url: String,
    tier: FetchTier,
    timeout: std::time::Duration,
    query: &str,
    warc: Option<&WarcWriter>,
    filters: &crate::research_filters::ResolvedResearchFilters,
) -> Result<
    (
        String,
        ProvenanceDocument,
        SourceSignal,
        Vec<PrimaryLinkCandidate>,
    ),
    Skipped,
> {
    let resp = match backend {
        ResearchBackend::Daemon(client) => {
            let mut req = DaemonFetchRequest::get(url.clone());
            req.tier = match tier {
                FetchTier::Auto => DaemonTier::Auto,
                FetchTier::Http => DaemonTier::Http,
                FetchTier::Browser => DaemonTier::Browser,
                FetchTier::Headed => DaemonTier::Headed,
            };
            let result = tokio::time::timeout(timeout, client.fetch(req))
                .await
                .map_err(|_| skipped(&url, "timeout", "daemon fetch timed out"))?
                .map_err(|e| skipped(&url, &e.kind, e.message))?;
            FetchResponse::new(
                result.status,
                result.final_url,
                result.headers,
                result.body,
                match result.tier {
                    DaemonTier::Auto => FetchTier::Auto,
                    DaemonTier::Http => FetchTier::Http,
                    DaemonTier::Browser => FetchTier::Browser,
                    DaemonTier::Headed => FetchTier::Headed,
                },
            )
            .with_optional_protocol(result.protocol)
        }
        ResearchBackend::Direct(fetcher) => {
            fetch_direct_with_handlers(
                fetcher,
                &url,
                tier,
                timeout,
                discover_research_fetch_handlers(),
            )
            .await?
        }
    };
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    if let Some(writer) = warc {
        let rec = WarcRecord::new(
            resp.final_url.clone(),
            now_ms,
            resp.status,
            resp.headers.clone(),
            resp.body.clone(),
        );
        writer
            .append(&rec)
            .map_err(|e| skipped(&url, "warc_write_failed", e))?;
    }
    if !(200..300).contains(&resp.status) {
        return Err(skipped(
            &url,
            "http_status",
            format!("status {}", resp.status),
        ));
    }

    if let Err(reason) = filters.check_site(&resp.final_url) {
        return Err(skipped(&url, "filtered_site", reason));
    }

    let content_type = resp
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.as_str());
    let last_modified = crate::research_filters::last_modified_header(&resp.headers);
    let pdf_body = is_pdf(content_type, &resp.body);
    if let Err(reason) = filters.check_filetype(&resp.final_url, content_type, pdf_body) {
        return Err(skipped(&url, "filtered_filetype", reason));
    }
    let prov_meta = ProvenanceMeta {
        source_url: resp.final_url.clone(),
        fetched_at_unix_ms: now_ms,
        status: resp.status,
    };

    if pdf_body {
        let page = extract_pdf_page(
            &resp.body,
            PdfExtractOptions::default(),
            ExtractOptions {
                page_url: Some(&resp.final_url),
                query: Some(query),
                content_language: None,
            },
        )
        .map_err(|e| skipped(&url, "pdf_extract_failed", e.to_string()))?;
        if let Err(reason) = filters.check_date(
            page.metadata.published_at.as_deref(),
            page.metadata.modified_at.as_deref(),
            last_modified,
        ) {
            return Err(skipped(&url, "filtered_date", reason));
        }
        let digest = sha256_digest(&resp.body);
        let mut doc = provenance_from_extracted_page(&page, &resp.body, &prov_meta, "/pdf");
        if doc.blocks.is_empty() {
            return Err(skipped(&url, "empty_extraction", "no citable text blocks"));
        }
        let signal = classify_source(&SourceClassificationInput {
            url: &doc.source_url,
            title: page.metadata.title.as_deref(),
            author: page.metadata.author.as_deref(),
            published_at: page.metadata.published_at.as_deref(),
            modified_at: page.metadata.modified_at.as_deref(),
            text: &page.text,
            headings: &page.headings,
            outbound_link_count: 0,
            primary_link_count: 0,
            is_pdf: true,
        });
        doc.apply_source_signal(&signal);
        return Ok((digest, doc, signal, Vec::new()));
    }

    // The same charset resolution as `get`/`auto`: header, <meta>, BOM, UTF-8.
    let html = ContentInput::from(&resp)
        .decode_source()
        .map_err(|e| skipped(&url, e.kind.as_str(), e.message))?;
    let digest = sha256_digest(html.as_bytes());
    let mut doc = extract_with_provenance(&html, &prov_meta, Some(query))
        .map_err(|e| skipped(&url, "extract_failed", e))?;
    if doc.blocks.is_empty() {
        return Err(skipped(&url, "empty_extraction", "no citable text blocks"));
    }
    let full_text: String = doc
        .blocks
        .iter()
        .map(|b| b.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if let Some(reason) = rustscrapling_extract::detect_truncated_login_wall(&full_text) {
        return Err(skipped(
            &url,
            "login_wall",
            format!("truncated by login wall ({reason})"),
        ));
    }

    let (outbound_link_count, primary_links, author, published_at, modified_at, headings) =
        match parse_html5(&html, &Html5Options::default()) {
            Ok(dom) => {
                let (outbound, cands) = extract_primary_links_from_dom(&dom, &doc.source_url);
                match extract_dom(
                    &dom,
                    ExtractOptions {
                        page_url: Some(&doc.source_url),
                        query: Some(query),
                        content_language: None,
                    },
                ) {
                    Ok(page) => (
                        outbound,
                        cands,
                        page.metadata.author,
                        page.metadata.published_at,
                        page.metadata.modified_at,
                        page.headings,
                    ),
                    Err(_) => (outbound, cands, None, None, None, Vec::new()),
                }
            }
            Err(_) => (0, Vec::new(), None, None, None, Vec::new()),
        };

    if let Err(reason) = filters.check_date(
        published_at.as_deref(),
        modified_at.as_deref(),
        last_modified,
    ) {
        return Err(skipped(&url, "filtered_date", reason));
    }

    let signal = classify_source(&SourceClassificationInput {
        url: &doc.source_url,
        title: doc.title.as_deref(),
        author: author.as_deref(),
        published_at: published_at.as_deref(),
        modified_at: modified_at.as_deref(),
        text: &full_text,
        headings: &headings,
        outbound_link_count,
        primary_link_count: primary_links.len(),
        is_pdf: false,
    });
    doc.apply_source_signal(&signal);
    Ok((digest, doc, signal, primary_links))
}

pub(crate) fn format_provider_http_error(err: &rustscrapling_http::HttpError) -> String {
    use rustscrapling_http::ErrorKind;

    let (kind, hint) = match err.kind {
        ErrorKind::ConnectionRefused | ErrorKind::Transport => (
            "transport",
            "Search provider connection failed; verify RUSTXNG_ENDPOINT / --provider-url is running and reachable, then retry",
        ),
        ErrorKind::Timeout => (
            "timeout",
            "Search provider timed out; check provider status or increase --timeout and retry",
        ),
        ErrorKind::Dns => (
            "dns",
            "Could not resolve search provider host; check RUSTXNG_ENDPOINT / --provider-url and DNS",
        ),
        ErrorKind::ConnectionReset => ("connection_reset", err.hint()),
        ErrorKind::UnexpectedEof => ("unexpected_eof", err.hint()),
        ErrorKind::Proxy => (
            "proxy",
            "Proxy error contacting search provider; verify proxy settings or retry with --direct",
        ),
        ErrorKind::Blocked => (
            "blocked_by_policy",
            "Search provider URL was blocked by network policy",
        ),
        ErrorKind::InvalidRequest => ("invalid_request", err.hint()),
        other => (other.as_str(), err.hint()),
    };
    json!({
        "schema_version": 1,
        "error": {
            "kind": kind,
            "message": format!("querying search provider URL: {err}"),
            "hint": hint,
        }
    })
    .to_string()
}

pub(crate) fn format_provider_status_error(status: u16) -> String {
    let (kind, hint) = match status {
        429 => (
            "rate_limited",
            "Search provider rate limited the request; wait and retry",
        ),
        500..=599 => (
            "transport",
            "Search provider returned a server error; check provider health and retry",
        ),
        401 | 403 => (
            "blocked",
            "Search provider refused access; check provider authentication or permissions",
        ),
        _ => (
            "http_status",
            "Check search provider endpoint and ensure JSON output format is enabled",
        ),
    };
    json!({
        "schema_version": 1,
        "error": {
            "kind": kind,
            "message": format!(
                "search provider answered HTTP {status} (is the JSON format enabled?)"
            ),
            "hint": hint,
            "status": status,
        }
    })
    .to_string()
}

pub fn run(mut args: ResearchArgs) -> Result<(), String> {
    apply_research_preset(&mut args);
    let lb = args.limitbreak.resolve()?;
    let filters = Arc::new(crate::research_filters::ResolvedResearchFilters::resolve(
        &args.filters,
    )?);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("creating tokio runtime: {e}"))?;

    rt.block_on(async move {
        let mut brain_store = if args.use_brain {
            let dir = crate::brain::resolve_brain_dir(args.brain_dir.as_deref());
            Some(crate::brain::BrainStore::open_readonly(dir)?)
        } else {
            None
        };
        let brain_now = if args.use_brain {
            crate::brain::now_unix_secs()
        } else {
            0
        };
        let mut brain_cache_hits = 0usize;
        let mut brain_live_fetches = 0usize;
        let mut brain_indexed = 0usize;

        let effective_query = filters.build_provider_query(&args.query);
        let mut candidate_urls = args.urls.clone();
        let mut lang_buckets: Vec<(String, Vec<String>)> = Vec::new();
        let provider_cmd = args
            .provider_cmd
            .clone()
            .or_else(|| std::env::var("RUSTSCRAPLING_SEARCH_PROVIDER_CMD").ok());
        let provider_url = args
            .provider_url
            .clone()
            .or_else(|| std::env::var("RUSTXNG_ENDPOINT").ok())
            .or_else(|| std::env::var("RUSTSCRAPLING_SEARCH_PROVIDER_URL").ok());

        let mut search_meta = SearchMetadata {
            engine: None,
            attempts: Vec::new(),
        };
        let mut search_hits: Vec<SearchHit> = Vec::new();
        let search_limit = args.max_urls.saturating_add(6);

        let mut options = HttpOptions {
            direct: args.direct,
            timeout: std::time::Duration::from_secs(args.timeout),
            ..HttpOptions::default()
        };
        crate::policy::guard_http(&mut options);
        let http = HttpClient::new(options)
            .map_err(|e| format!("initializing HTTP client: {e}"))?;

        let expanded_queries = if args.expand {
            crate::verify::expand_research_queries(&effective_query, args.language.as_deref())
        } else {
            Vec::new()
        };

        let mut expanded_angle_counts: Option<serde_json::Value> = None;
        if args.expand
            && !expanded_queries.is_empty()
            && (provider_cmd.is_some()
                || provider_url.is_some()
                || candidate_urls.is_empty()
                || args.search_engine.is_some())
        {
            let cfg = crate::verify::SearchConfig {
                provider_cmd: provider_cmd.clone(),
                provider_url: provider_url.clone(),
                search_engine: args.search_engine,
                categories: args.categories.clone(),
                language: args.language.clone(),
                direct: args.direct,
                timeout: args.timeout,
            };
            let per_angle_limit = (search_limit / 2).max(4);
            let (merged, meta) = crate::verify::run_expanded_search(
                &cfg,
                &http,
                &expanded_queries,
                per_angle_limit,
                search_limit,
            )
            .await?;
            search_meta = meta;
            expanded_angle_counts = Some(merged.angle_counts_json());
            candidate_urls.extend(merged.hits.iter().map(|h| h.url.clone()));
            search_hits.extend(merged.hits);
        } else {
            if let Some(cmd) = &provider_cmd {
                if filters.is_multilang() {
                    let mut cmd_set = JoinSet::new();
                    for (idx, lang) in filters.langs.iter().cloned().enumerate() {
                        let cmd_tpl = cmd.replace("{lang}", &lang);
                        let q = effective_query.clone();
                        cmd_set.spawn_blocking(move || {
                            let provider = CommandSearchProvider {
                                cmd_template: cmd_tpl,
                            };
                            (idx, lang, provider.search(&q, search_limit))
                        });
                    }
                    let mut results: Vec<(usize, String, Result<Vec<SearchHit>, String>)> =
                        Vec::new();
                    while let Some(joined) = cmd_set.join_next().await {
                        match joined {
                            Ok(item) => results.push(item),
                            Err(e) => return Err(format!("search provider task failed: {e}")),
                        }
                    }
                    results.sort_by_key(|(idx, _, _)| *idx);
                    let mut last_err = None;
                    for (_, lang, res) in results {
                        match res {
                            Ok(hits) => {
                                search_meta.engine = Some("provider_cmd".to_string());
                                search_meta.attempts.push(SearchAttempt {
                                    engine: format!("provider_cmd[{lang}]"),
                                    outcome: SearchAttemptOutcome::Ok,
                                    status: None,
                                    hits: hits.len(),
                                    reason: None,
                                });
                                lang_buckets
                                    .push((lang, hits.iter().map(|h| h.url.clone()).collect()));
                                search_hits.extend(hits);
                            }
                            Err(e) => {
                                search_meta.attempts.push(SearchAttempt {
                                    engine: format!("provider_cmd[{lang}]"),
                                    outcome: SearchAttemptOutcome::NetworkError,
                                    status: None,
                                    hits: 0,
                                    reason: Some(e.clone()),
                                });
                                last_err = Some(e);
                            }
                        }
                    }
                    if lang_buckets.is_empty() {
                        if let Some(e) = last_err {
                            return Err(e);
                        }
                    }
                } else {
                    let provider = CommandSearchProvider {
                        cmd_template: cmd.clone(),
                    };
                    let hits = provider.search(&effective_query, search_limit)?;
                    search_meta.engine = Some("provider_cmd".to_string());
                    search_meta.attempts.push(SearchAttempt {
                        engine: "provider_cmd".to_string(),
                        outcome: SearchAttemptOutcome::Ok,
                        status: None,
                        hits: hits.len(),
                        reason: None,
                    });
                    candidate_urls.extend(hits.iter().map(|h| h.url.clone()));
                    search_hits.extend(hits);
                }
            }
        if let Some(endpoint) = &provider_url {
            // User-configured search providers (--provider-url / RUSTXNG_ENDPOINT /
            // RUSTSCRAPLING_SEARCH_PROVIDER_URL) are exempt from RUSTSCRAPLING_PUBLIC_ONLY
            // so local RustXNG/SearXNG endpoints remain usable (#315). Fetched result URLs
            // and their redirects still go through the guarded `http` client above.
            let provider_options = HttpOptions {
                direct: args.direct || crate::policy::public_only(),
                timeout: std::time::Duration::from_secs(args.timeout),
                block_internal_destinations: false,
                ..HttpOptions::default()
            };
            let provider_http = Arc::new(
                HttpClient::new(provider_options)
                    .map_err(|e| format!("initializing search provider HTTP client: {e}"))?,
            );
            if filters.is_multilang() {
                let mut search_set = JoinSet::new();
                for (idx, lang) in filters.langs.iter().cloned().enumerate() {
                    let base_url = build_search_endpoint_url(
                        endpoint,
                        &effective_query,
                        args.categories.as_deref(),
                        Some(&lang),
                    )?;
                    let search_url = crate::research_filters::append_time_range_param(
                        &base_url,
                        filters.time_range,
                    )?;
                    let client = Arc::clone(&provider_http);
                    search_set.spawn(async move {
                        let resp = client
                            .get(search_url)
                            .await
                            .map_err(|e| format_provider_http_error(&e))?;
                        if !(200..300).contains(&resp.status) {
                            return Err(format_provider_status_error(resp.status));
                        }
                        let raw = String::from_utf8_lossy(&resp.body);
                        let hits = parse_provider_json(&raw, search_limit)?;
                        Ok::<_, String>((idx, lang, resp.status, hits))
                    });
                }
                let mut gathered: Vec<(usize, String, u16, Vec<SearchHit>)> = Vec::new();
                let mut last_err: Option<String> = None;
                while let Some(joined) = search_set.join_next().await {
                    match joined {
                        Ok(Ok(item)) => gathered.push(item),
                        Ok(Err(e)) => last_err = Some(e),
                        Err(e) => last_err = Some(format!("search task failed: {e}")),
                    }
                }
                gathered.sort_by_key(|(idx, _, _, _)| *idx);
                if gathered.is_empty() {
                    if let Some(e) = last_err {
                        return Err(e);
                    }
                }
                for (_, lang, status, hits) in gathered {
                    search_meta.engine = Some("provider_url".to_string());
                    search_meta.attempts.push(SearchAttempt {
                        engine: format!("provider_url[{lang}]"),
                        outcome: SearchAttemptOutcome::Ok,
                        status: Some(status),
                        hits: hits.len(),
                        reason: None,
                    });
                    lang_buckets.push((lang, hits.iter().map(|h| h.url.clone()).collect()));
                    search_hits.extend(hits);
                }
            } else {
                let base_url = build_search_endpoint_url(
                    endpoint,
                    &effective_query,
                    args.categories.as_deref(),
                    args.language.as_deref(),
                )?;
                let search_url = crate::research_filters::append_time_range_param(
                    &base_url,
                    filters.time_range,
                )?;
                let resp = provider_http
                    .get(search_url)
                    .await
                    .map_err(|e| format_provider_http_error(&e))?;
                if !(200..300).contains(&resp.status) {
                    return Err(format_provider_status_error(resp.status));
                }
                let raw = String::from_utf8_lossy(&resp.body);
                let hits = parse_provider_json(&raw, search_limit)?;
                search_meta.engine = Some("provider_url".to_string());
                search_meta.attempts.push(SearchAttempt {
                    engine: "provider_url".to_string(),
                    outcome: SearchAttemptOutcome::Ok,
                    status: Some(resp.status),
                    hits: hits.len(),
                    reason: None,
                });
                candidate_urls.extend(hits.iter().map(|h| h.url.clone()));
                search_hits.extend(hits);
            }
        }

        // When --use-brain is enabled without explicit URLs or external providers,
        // query the local brain first so fresh matching entries answer offline.
        if provider_cmd.is_none()
            && provider_url.is_none()
            && candidate_urls.is_empty()
            && args.search_engine.is_none()
        {
            if let Some(store) = brain_store.as_mut() {
                let res = store.search_store(
                    &args.query,
                    &crate::brain::BrainSearchOptions {
                        limit: args.max_urls,
                        domain: None,
                        include_stale: false,
                        now_secs: brain_now,
                        override_ttl: args.brain_ttl,
                    },
                );
                if !res.hits.is_empty() {
                    search_meta.engine = Some("brain".to_string());
                    candidate_urls.extend(res.hits.into_iter().map(|h| h.url));
                }
            }
        }

        // Priority: external providers (--provider-url / RUSTXNG_ENDPOINT / --provider-cmd)
        // keep their exact existing behavior. Otherwise, when no explicit --url seeds are
        // supplied (or --search-engine is explicitly requested), use built-in keyless search.
        if provider_cmd.is_none() && provider_url.is_none() {
            if candidate_urls.is_empty() || args.search_engine.is_some() {
                let choice = args.search_engine.unwrap_or_default();
                let specs = Arc::new(BuiltinEngineSpec::default_for(choice));
                if filters.is_multilang() {
                    let http_arc = Arc::new(http.clone());
                    let mut builtin_set = JoinSet::new();
                    for (idx, lang) in filters.langs.iter().cloned().enumerate() {
                        let client = Arc::clone(&http_arc);
                        let specs = Arc::clone(&specs);
                        let q = effective_query.clone();
                        builtin_set.spawn(async move {
                            let res = search_builtin_engines(
                                &client,
                                &specs,
                                &q,
                                Some(&lang),
                                search_limit,
                            )
                            .await;
                            (idx, lang, res)
                        });
                    }
                    let mut gathered = Vec::new();
                    let mut last_err: Option<BuiltinSearchError> = None;
                    while let Some(joined) = builtin_set.join_next().await {
                        if let Ok((idx, lang, res)) = joined {
                            match res {
                                Ok(r) => gathered.push((idx, lang, r)),
                                Err(err) => {
                                    search_meta.attempts.extend(err.attempts.clone());
                                    last_err = Some(err);
                                }
                            }
                        }
                    }
                    gathered.sort_by_key(|(idx, _, _)| *idx);
                    if gathered.is_empty() {
                        if let Some(err) = last_err {
                            eprintln!(
                                "{}",
                                json!({
                                    "schema_version": 1,
                                    "event": "research_summary",
                                    "search": search_meta.to_json(),
                                    "urls_total": 0,
                                    "urls_emitted": 0,
                                    "urls_skipped": 0,
                                })
                            );
                            return Err(err.to_string());
                        }
                    }
                    for (_, lang, res) in gathered {
                        if search_meta.engine.is_none() {
                            search_meta.engine = Some(res.engine.as_str().to_string());
                        }
                        search_meta.attempts.extend(res.attempts);
                        lang_buckets.push((lang, res.hits.iter().map(|h| h.url.clone()).collect()));
                        search_hits.extend(res.hits);
                    }
                } else {
                    match search_builtin_engines(
                        &http,
                        &specs,
                        &effective_query,
                        args.language.as_deref(),
                        search_limit,
                    )
                    .await
                    {
                        Ok(res) => {
                            search_meta.engine = Some(res.engine.as_str().to_string());
                            search_meta.attempts = res.attempts;
                            candidate_urls.extend(res.hits.iter().map(|h| h.url.clone()));
                            search_hits.extend(res.hits);
                        }
                        Err(err) => {
                            search_meta.attempts = err.attempts.clone();
                            eprintln!(
                                "{}",
                                json!({
                                    "schema_version": 1,
                                    "event": "research_summary",
                                    "search": search_meta.to_json(),
                                    "urls_total": 0,
                                    "urls_emitted": 0,
                                    "urls_skipped": 0,
                                })
                            );
                            return Err(err.to_string());
                        }
                    }
                }
            } else if search_meta.engine.is_none() {
                search_meta.engine = Some("urls".to_string());
            }
        }
        }

        let mut failures: Vec<Skipped> = Vec::new();
        if filters.has_site_filter() {
            let mut kept_candidates = Vec::with_capacity(candidate_urls.len());
            for u in candidate_urls {
                match filters.check_site(&u) {
                    Ok(()) => kept_candidates.push(u),
                    Err(reason) => failures.push(skipped(&u, "filtered_site", reason)),
                }
            }
            candidate_urls = kept_candidates;
            for (_, bucket_urls) in &mut lang_buckets {
                let mut kept = Vec::with_capacity(bucket_urls.len());
                for u in bucket_urls.drain(..) {
                    match filters.check_site(&u) {
                        Ok(()) => kept.push(u),
                        Err(reason) => failures.push(skipped(&u, "filtered_site", reason)),
                    }
                }
                *bucket_urls = kept;
            }
        }

        const MAX_PER_HOST: usize = 2;
        let all_selected_urls: Vec<(String, Option<String>)> = if !lang_buckets.is_empty() {
            let mut combined: Vec<(String, Option<String>)> =
                deduplicate_urls(candidate_urls, args.max_urls)
                    .into_iter()
                    .map(|u| (u, None))
                    .collect();
            let remaining = args.max_urls.saturating_sub(combined.len());
            let mut existing: HashSet<String> =
                combined.iter().map(|(u, _)| canonicalize_url(u)).collect();
            for (u, lang) in crate::research_filters::select_multilang_urls(
                lang_buckets,
                remaining,
                MAX_PER_HOST,
            ) {
                if existing.insert(canonicalize_url(&u)) {
                    combined.push((u, lang));
                }
            }
            combined
        } else if search_hits.is_empty() {
            deduplicate_urls(candidate_urls, args.max_urls)
                .into_iter()
                .map(|u| (u, None))
                .collect()
        } else {
            select_diverse_urls(candidate_urls, args.max_urls, MAX_PER_HOST)
                .into_iter()
                .map(|u| (u, None))
                .collect()
        };
        let (urls, reserve_search_urls) = if args.follow_primary && args.max_urls >= 2 {
            let hop_reserve = (args.max_urls / 3).clamp(1, 3);
            let initial_cap = args.max_urls.saturating_sub(hop_reserve).max(1);
            let mut initial = all_selected_urls;
            let reserve = if initial.len() > initial_cap {
                initial.split_off(initial_cap)
            } else {
                Vec::new()
            };
            (initial, reserve)
        } else {
            (all_selected_urls, Vec::new())
        };
        let mut fetched_url_set: HashSet<String> =
            urls.iter().map(|(u, _)| canonicalize_url(u)).collect();
        let mut host_counts: HashMap<String, usize> = HashMap::new();
        for (u, _) in &urls {
            *host_counts.entry(host_of_url(u)).or_insert(0) += 1;
        }
        let mut total_urls = urls.len();
        if urls.is_empty() {
            for skip in &failures {
                eprintln!(
                    "{}",
                    json!({
                        "schema_version": 1,
                        "event": "research_skipped",
                        "url": skip.url,
                        "error_kind": skip.kind,
                        "message": skip.message,
                    })
                );
            }
            if !failures.is_empty() {
                eprintln!(
                    "{}",
                    json!({
                        "schema_version": 1,
                        "event": "research_summary",
                        "search": search_meta.to_json(),
                        "urls_total": 0,
                        "urls_emitted": 0,
                        "urls_skipped": failures.len(),
                        "primary_hops_followed": 0,
                    })
                );
                return Err(format!(
                    "no URL matched active filters ({} skipped; see the research_skipped lines)",
                    failures.len()
                ));
            }
            return Err("no URLs from search provider or --url; specify --provider-url (or RUSTXNG_ENDPOINT), --provider-cmd, or --url".into());
        }

        let tier = match args.tier {
            ResearchTier::Http => FetchTier::Http,
            ResearchTier::Auto => FetchTier::Auto,
        };
        let daemon_client = if daemon_compatible(&args) {
            crate::daemon::discover_compatible_client(lb.as_deref()).await?
        } else {
            None
        };
        let timeout = std::time::Duration::from_secs(args.timeout);
        let (backend, lane) = if let Some(client) = daemon_client {
            (Arc::new(ResearchBackend::Daemon(client)), None)
        } else {
            let mut fetcher = Fetcher::new(
                http,
                FetchOptions {
                    timeout: Some(timeout),
                    request_budget: Some(timeout),
                    http_tier_timeout: Some(research_http_tier_budget(timeout)),
                    archive_fallback: args.archive_fallback,
                    ..FetchOptions::default()
                },
            );
            if let Some(runtime) = &lb {
                fetcher = fetcher.with_limitbreak(Arc::clone(runtime));
            }
            // `auto` escalates to a browser exactly like `rustscrapling auto`:
            // Obscura first, Chrome as fallback, whichever is installed.
            let lane = match args.tier {
                ResearchTier::Auto => {
                    crate::browser_adapter::BrowserLane::open(None, None, None, None, None)
                }
                ResearchTier::Http => None,
            };
            if let Some(lane) = &lane {
                fetcher = fetcher.with_browser(lane.backend());
            }
            (Arc::new(ResearchBackend::Direct(Box::new(fetcher))), lane)
        };
        let warc = match &args.warc {
            Some(path) => Some(Arc::new(WarcWriter::create(path)?)),
            None => None,
        };
        let sem = Arc::new(Semaphore::new(args.concurrency.max(1)));
        let query = Arc::new(args.query.clone());

        let mut fetched: Vec<Fetched> = Vec::new();
        let mut live_urls: Vec<(usize, String, Option<String>)> = Vec::new();
        for (order, (url, lang)) in urls.into_iter().enumerate() {
            if let Some(store) = brain_store.as_mut() {
                if let Some(cached) = store.get_fresh_by_url(&url, brain_now, args.brain_ttl) {
                    let doc = cached.to_provenance_document(&args.query);
                    if !doc.blocks.is_empty() {
                        let signal = classify_source(&SourceClassificationInput {
                            url: &doc.source_url,
                            title: doc.title.as_deref(),
                            author: None,
                            published_at: None,
                            modified_at: None,
                            text: &cached.body,
                            headings: &cached.headings,
                            outbound_link_count: 0,
                            primary_link_count: 0,
                            is_pdf: cached.source_kind == "pdf",
                        });
                        fetched.push(Fetched {
                            order,
                            lang,
                            digest: cached.content_hash.clone(),
                            doc,
                            signal,
                            primary_links: Vec::new(),
                            from_brain: true,
                        });
                        brain_cache_hits += 1;
                        continue;
                    }
                }
            }
            live_urls.push((order, url, lang));
        }
        brain_live_fetches += live_urls.len();

        let mut join_set = JoinSet::new();
        for (order, url, lang) in live_urls {
            let backend = Arc::clone(&backend);
            let sem = Arc::clone(&sem);
            let query = Arc::clone(&query);
            let warc = warc.clone();
            let filters = Arc::clone(&filters);
            join_set.spawn(async move {
                let _permit = sem
                    .acquire()
                    .await
                    .map_err(|_| skipped(&url, "cancelled", "fetch queue closed"))?;
                let (digest, doc, signal, primary_links) = fetch_one(
                    &backend,
                    url,
                    tier,
                    timeout,
                    &query,
                    warc.as_deref(),
                    &filters,
                )
                .await?;
                Ok::<_, Skipped>(Fetched {
                    order,
                    lang,
                    digest,
                    doc,
                    signal,
                    primary_links,
                    from_brain: false,
                })
            });
        }

        while let Some(res) = join_set.join_next().await {
            match res {
                Ok(Ok(item)) => fetched.push(item),
                Ok(Err(skip)) => failures.push(skip),
                Err(e) => failures.push(skipped("", "task_failed", e.to_string())),
            }
        }
        // Preserve the search ranking despite concurrent completion.
        fetched.sort_by_key(|f| f.order);

        let mut primary_hops_followed = 0usize;
        if args.follow_primary {
            for item in &fetched {
                fetched_url_set.insert(canonicalize_url(&item.doc.source_url));
            }
            let remaining_budget = args.max_urls.saturating_sub(total_urls);
            let hop_targets = select_primary_hop_urls(
                &fetched,
                &fetched_url_set,
                &host_counts,
                remaining_budget,
                MAX_PER_HOST,
            );
            if !hop_targets.is_empty() {
                let mut hop_set = JoinSet::new();
                let base_order = total_urls;
                for (idx, target) in hop_targets.into_iter().enumerate() {
                    if let Err(reason) = filters.check_site(&target.url) {
                        failures.push(skipped(&target.url, "filtered_site", reason));
                        continue;
                    }
                    fetched_url_set.insert(canonicalize_url(&target.url));
                    *host_counts.entry(host_of_url(&target.url)).or_insert(0) += 1;
                    total_urls += 1;
                    let backend = Arc::clone(&backend);
                    let sem = Arc::clone(&sem);
                    let query = Arc::clone(&query);
                    let warc = warc.clone();
                    let filters = Arc::clone(&filters);
                    hop_set.spawn(async move {
                        let _permit = sem
                            .acquire()
                            .await
                            .map_err(|_| skipped(&target.url, "cancelled", "fetch queue closed"))?;
                        let (digest, mut doc, signal, _) = fetch_one(
                            &backend,
                            target.url,
                            tier,
                            timeout,
                            &query,
                            warc.as_deref(),
                            &filters,
                        )
                        .await?;
                        doc.apply_cited_by(target.cited_by);
                        Ok::<_, Skipped>(Fetched {
                            order: base_order + idx,
                            lang: None,
                            digest,
                            doc,
                            signal,
                            primary_links: Vec::new(),
                            from_brain: false,
                        })
                    });
                }
                while let Some(res) = hop_set.join_next().await {
                    match res {
                        Ok(Ok(item)) => {
                            primary_hops_followed += 1;
                            fetched.push(item);
                        }
                        Ok(Err(skip)) => failures.push(skip),
                        Err(e) => failures.push(skipped("", "task_failed", e.to_string())),
                    }
                }
            }

            // Backfill unused reserve slots with remaining search hits when fewer
            // 1-hop primary candidates were available than reserved.
            let leftover = args.max_urls.saturating_sub(total_urls);
            if leftover > 0 && !reserve_search_urls.is_empty() {
                let mut backfill_set = JoinSet::new();
                let base_order = total_urls;
                let mut queued = 0usize;
                for (url, lang) in reserve_search_urls {
                    if queued >= leftover {
                        break;
                    }
                    let canon = canonicalize_url(&url);
                    if !fetched_url_set.insert(canon) {
                        continue;
                    }
                    let host = host_of_url(&url);
                    let count = host_counts.entry(host).or_insert(0);
                    if *count >= MAX_PER_HOST {
                        continue;
                    }
                    *count += 1;
                    let order = base_order + queued;
                    queued += 1;
                    total_urls += 1;
                    let backend = Arc::clone(&backend);
                    let sem = Arc::clone(&sem);
                    let query = Arc::clone(&query);
                    let warc = warc.clone();
                    let filters = Arc::clone(&filters);
                    backfill_set.spawn(async move {
                        let _permit = sem
                            .acquire()
                            .await
                            .map_err(|_| skipped(&url, "cancelled", "fetch queue closed"))?;
                        let (digest, doc, signal, primary_links) = fetch_one(
                            &backend,
                            url,
                            tier,
                            timeout,
                            &query,
                            warc.as_deref(),
                            &filters,
                        )
                        .await?;
                        Ok::<_, Skipped>(Fetched {
                            order,
                            lang,
                            digest,
                            doc,
                            signal,
                            primary_links,
                            from_brain: false,
                        })
                    });
                }
                while let Some(res) = backfill_set.join_next().await {
                    match res {
                        Ok(Ok(item)) => fetched.push(item),
                        Ok(Err(skip)) => failures.push(skip),
                        Err(e) => failures.push(skipped("", "task_failed", e.to_string())),
                    }
                }
            }
        }

        if let Some(lane) = lane {
            lane.shutdown().await;
        }
        if let Some(store) = brain_store.as_mut() {
            let ttl_secs = crate::brain::resolve_default_ttl(args.brain_ttl);
            let index_now = crate::brain::now_unix_secs();
            for item in &fetched {
                if !item.from_brain {
                    let entry = crate::brain::doc_from_provenance(
                        &item.doc,
                        &args.query,
                        ttl_secs,
                        index_now,
                    );
                    store.upsert_doc(entry);
                    brain_indexed += 1;
                }
            }
            if brain_indexed > 0 || brain_cache_hits > 0 {
                store.save_store()?;
            }
        }
        if args.follow_primary {
            fetched.sort_by_key(|f| {
                (
                    f.signal.tier.priority_rank(),
                    f.doc.cited_by.is_none(),
                    f.order,
                )
            });
        } else {
            fetched.sort_by_key(|f| f.order);
        }

        // Every skipped URL is reported (stderr, one JSON object per line) so
        // a short answer is never mistaken for a complete one.
        for skip in &failures {
            eprintln!(
                "{}",
                json!({
                    "schema_version": 1,
                    "event": "research_skipped",
                    "url": skip.url,
                    "error_kind": skip.kind,
                    "message": skip.message,
                })
            );
        }

        let mut remaining_by_lang: HashMap<String, usize> = HashMap::new();
        if filters.is_multilang() {
            for item in &fetched {
                if let Some(lang) = &item.lang {
                    *remaining_by_lang.entry(lang.clone()).or_insert(0) += 1;
                }
            }
        }

        let mut seen_digests = HashSet::new();
        let mut seen_text_fingerprints = HashSet::new();
        let mut emitted = 0usize;
        let mut total_emitted_chars = 0usize;
        let mut stdout = std::io::stdout().lock();
        use std::io::Write as _;
        for item in fetched {
            let lang_count_before = item
                .lang
                .as_ref()
                .and_then(|l| remaining_by_lang.get(l).copied())
                .unwrap_or(1);
            let distinct_langs_remaining = remaining_by_lang.values().filter(|&&c| c > 0).count();
            if let Some(lang) = &item.lang {
                if let Some(c) = remaining_by_lang.get_mut(lang) {
                    *c = c.saturating_sub(1);
                }
            }
            if !seen_digests.insert(item.digest) {
                continue;
            }
            let text_fingerprint: String = item
                .doc
                .blocks
                .iter()
                .map(|b| b.text.trim())
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            if !text_fingerprint.is_empty() && !seen_text_fingerprints.insert(text_fingerprint) {
                continue;
            }
            match args.format {
                ResearchFormat::Jsonl => {
                    let mut payload = item.doc.to_jsonl()?;
                    if let Some(lang) = item.lang.as_deref() {
                        payload = crate::research_filters::annotate_jsonl_lang(&payload, lang)?;
                    }
                    emitted += 1;
                    if let Err(err) = write!(stdout, "{payload}") {
                        if err.kind() == std::io::ErrorKind::BrokenPipe {
                            break;
                        }
                        return Err(format!("writing stdout: {err}"));
                    }
                }
                ResearchFormat::Md => {
                    let Some(per_source_cap) = crate::research_filters::balanced_per_source_cap(
                        args.max_chars_per_url,
                        args.max_chars,
                        total_emitted_chars,
                        lang_count_before,
                        distinct_langs_remaining,
                    ) else {
                        break;
                    };
                    let mut rendered = item.doc.to_compact_markdown_capped(per_source_cap);
                    if let Some(lang) = item.lang.as_deref() {
                        rendered = crate::research_filters::annotate_markdown_lang(&rendered, lang);
                    }
                    emitted += 1;
                    total_emitted_chars += rendered.chars().count();
                    if let Err(err) = writeln!(stdout, "{rendered}") {
                        if err.kind() == std::io::ErrorKind::BrokenPipe {
                            break;
                        }
                        return Err(format!("writing stdout: {err}"));
                    }
                }
            }
        }
        if args.format == ResearchFormat::Md && emitted > 0 && !search_hits.is_empty() {
            let mut extra_seen = HashSet::new();
            let extra_hits: Vec<&SearchHit> = search_hits
                .iter()
                .filter(|h| {
                    let canon = canonicalize_url(&h.url);
                    !fetched_url_set.contains(&canon)
                        && filters.check_site(&h.url).is_ok()
                        && extra_seen.insert(canon)
                })
                .take(5)
                .collect();
            if !extra_hits.is_empty() {
                let within_cap = args
                    .max_chars
                    .map(|cap| total_emitted_chars + 120 < cap)
                    .unwrap_or(true);
                if within_cap {
                    let _ = writeln!(stdout, "## More search hits (not fetched)");
                    for hit in extra_hits {
                        let title = hit.title.trim();
                        let label = if title.is_empty() {
                            hit.url.as_str()
                        } else {
                            title
                        };
                        if writeln!(stdout, "- [{label}]({})", hit.url).is_err() {
                            break;
                        }
                    }
                }
            }
        }
        let mut summary = json!({
            "schema_version": 1,
            "event": "research_summary",
            "search": search_meta.to_json(),
            "urls_total": total_urls,
            "urls_emitted": emitted,
            "urls_skipped": failures.len(),
            "primary_hops_followed": primary_hops_followed,
        });
        if args.expand {
            summary["expanded_queries"] = json!(expanded_queries
                .iter()
                .map(crate::verify::ExpandedQuery::to_json)
                .collect::<Vec<_>>());
            if let Some(counts) = expanded_angle_counts {
                summary["expanded_angle_hits"] = counts;
            }
        }
        if args.use_brain {
            summary["brain"] = json!({
                "enabled": true,
                "cache_hits": brain_cache_hits,
                "live_fetches": brain_live_fetches,
                "indexed": brain_indexed,
            });
        }
        eprintln!("{summary}");
        if failures.iter().any(|f| f.kind == "warc_write_failed") {
            return Err("the WARC archive is incomplete; see the research_skipped lines".into());
        }
        if emitted == 0 {
            let message = format!(
                "no page yielded citable text ({} skipped; see the research_skipped lines)",
                failures.len()
            );
            if !failures.is_empty()
                && failures.iter().all(|f| {
                    matches!(
                        f.kind.as_str(),
                        "blocked" | "blocked_by_policy" | "source_refused"
                    )
                })
            {
                return Err(json!({
                    "schema_version": 1,
                    "error": {
                        "kind": "blocked_by_policy",
                        "message": message,
                        "hint": "Every search result URL was blocked by network policy (RUSTSCRAPLING_PUBLIC_ONLY or destination guard)",
                    }
                })
                .to_string());
            }
            if !failures.is_empty()
                && failures
                    .iter()
                    .all(|f| matches!(f.kind.as_str(), "login_wall" | "login_required"))
            {
                return Err(json!({
                    "schema_version": 1,
                    "error": {
                        "kind": "login_wall",
                        "message": message,
                        "hint": "Every search result was truncated by a login wall; authenticate with `rustscrapling auth add <domain>` or broaden the search query",
                    }
                })
                .to_string());
            }
            return Err(message);
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonicalizes_tracking_params_and_deduplicates_urls() {
        let hits = parse_provider_json(
            r#"{"results":[
                {"url":"https://docs.rs/tokio/latest?utm_source=rustxng#top","title":"Tokio"},
                {"url":"https://docs.rs/tokio/latest/"},
                {"url":"https://example.com/a?id=1&fbclid=xyz"}
            ]}"#,
            10,
        )
        .unwrap();
        let dedup = deduplicate_urls(hits.into_iter().map(|h| h.url), 10);
        assert_eq!(dedup.len(), 2);
        assert_eq!(
            canonicalize_url("https://example.com/a?id=1&fbclid=xyz"),
            "https://example.com/a?id=1"
        );
    }

    #[test]
    fn select_diverse_urls_limits_single_host_before_backfill() {
        let urls = vec![
            "https://en.wikipedia.org/wiki/A".to_string(),
            "https://en.wikipedia.org/wiki/B".to_string(),
            "https://en.wikipedia.org/wiki/C".to_string(),
            "https://www.fda.gov/caffeine".to_string(),
            "https://www.mayoclinic.org/coffee".to_string(),
        ];
        let picked = select_diverse_urls(urls, 4, 2);
        assert_eq!(
            picked,
            vec![
                "https://en.wikipedia.org/wiki/A",
                "https://en.wikipedia.org/wiki/B",
                "https://www.fda.gov/caffeine",
                "https://www.mayoclinic.org/coffee",
            ]
        );
    }

    #[test]
    fn builds_rustxng_search_url_with_format_categories_and_language() {
        let url = build_search_endpoint_url(
            "http://127.0.0.1:8080/search",
            "rust async",
            Some("it,science"),
            Some("ja-JP"),
        )
        .unwrap();
        assert!(url.contains("q=rust+async"));
        assert!(url.contains("format=json"));
        assert!(url.contains("categories=it%2Cscience"));
        assert!(url.contains("language=ja-JP"));
    }

    #[test]
    fn the_query_is_one_argument_and_never_shell_text() {
        let templated = CommandSearchProvider {
            cmd_template: "search-tool --json --q={query}".into(),
        };
        let hostile = "x; touch /tmp/pwned $(id) `id`";
        assert_eq!(
            templated.argv(hostile).unwrap(),
            vec!["search-tool", "--json", &format!("--q={hostile}")]
        );
        let bare = CommandSearchProvider {
            cmd_template: "search-tool --json".into(),
        };
        assert_eq!(
            bare.argv(hostile).unwrap(),
            vec!["search-tool", "--json", hostile]
        );
        let empty = CommandSearchProvider {
            cmd_template: "  ".into(),
        };
        assert!(empty.argv("q").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_hostile_query_is_not_executed_by_the_provider_command() {
        let marker = std::env::temp_dir().join(format!(
            "rustscrapling-research-pwned-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&marker);
        // `echo` prints its arguments; the old `sh -c` path would have run `touch`.
        let provider = CommandSearchProvider {
            cmd_template: "echo {query}".into(),
        };
        let query = format!("[]; touch {}", marker.display());
        let error = provider.search(&query, 5).unwrap_err();
        assert!(error.contains("invalid search provider JSON"), "{error}");
        assert!(!marker.exists());
    }

    #[test]
    fn ref_parameters_select_different_pages() {
        assert_eq!(
            deduplicate_urls(
                [
                    "https://github.com/o/r/blob/x?ref=main".to_string(),
                    "https://github.com/o/r/blob/x?ref=dev".to_string(),
                ],
                10
            )
            .len(),
            2
        );
    }

    #[test]
    fn extracts_ddg_html_results_and_unwraps_redirects() {
        let html = r#"
        <html><body>
          <div class="results">
            <div class="result result--ad">
              <a class="result__a" href="https://duckduckgo.com/y.js?ad_domain=example.com">Sponsored</a>
              <a class="result__snippet">Ad snippet</a>
            </div>
            <div class="result results_links web-result">
              <h2 class="result__title">
                <a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fdocs.rs%2Ftokio%2Flatest%3Fq%3D1&amp;rut=abc">Tokio   Docs</a>
              </h2>
              <a class="result__snippet">Async runtime for   Rust.</a>
            </div>
            <div class="result results_links web-result">
              <h2 class="result__title">
                <a class="result__a" href="/l/?uddg=https%3A%2F%2Fwww.rust-lang.org%2F">Rust Programming Language</a>
              </h2>
              <div class="result__snippet">Systems language empowering everyone.</div>
            </div>
          </div>
        </body></html>
        "#;

        let hits = parse_builtin_search_html(BuiltinSearchEngine::Ddg, html, 10).unwrap();
        assert_eq!(
            hits,
            vec![
                SearchHit {
                    url: "https://docs.rs/tokio/latest?q=1".to_string(),
                    title: "Tokio Docs".to_string(),
                    snippet: "Async runtime for Rust.".to_string(),
                },
                SearchHit {
                    url: "https://www.rust-lang.org/".to_string(),
                    title: "Rust Programming Language".to_string(),
                    snippet: "Systems language empowering everyone.".to_string(),
                },
            ]
        );
    }

    #[test]
    fn extracts_mojeek_html_results() {
        let html = r#"
        <html><body>
          <ul class="results-standard">
            <li>
              <a class="title" href="https://example.org/rust">Rust Guide</a>
              <p class="s">Independent search result snippet.</p>
            </li>
            <li>
              <a class="title" href="https://example.net/async">Async Patterns</a>
              <p class="s">Structured concurrency in Rust.</p>
            </li>
          </ul>
        </body></html>
        "#;

        let hits = parse_builtin_search_html(BuiltinSearchEngine::Mojeek, html, 10).unwrap();
        assert_eq!(
            hits,
            vec![
                SearchHit {
                    url: "https://example.org/rust".to_string(),
                    title: "Rust Guide".to_string(),
                    snippet: "Independent search result snippet.".to_string(),
                },
                SearchHit {
                    url: "https://example.net/async".to_string(),
                    title: "Async Patterns".to_string(),
                    snippet: "Structured concurrency in Rust.".to_string(),
                },
            ]
        );
    }

    #[test]
    fn extracts_bing_html_results_and_unwraps_ck_a_base64url() {
        // "https://example.com/path?x=1&y=2" -> base64url: "aHR0cHM6Ly9leGFtcGxlLmNvbS9wYXRoP3g9MSZ5PTI"
        let html = r#"
        <html><body>
          <ol id="b_results">
            <li class="b_algo">
              <h2><a href="https://www.bing.com/ck/a?!&amp;&amp;p=abc&amp;u=a1aHR0cHM6Ly9leGFtcGxlLmNvbS9wYXRoP3g9MSZ5PTI&amp;ntb=1">Example Bing Hit</a></h2>
              <div class="b_caption"><p>Decoded from Bing redirect.</p></div>
            </li>
            <li class="b_algo">
              <h2><a href="https://rustscrapling.dev/docs">Direct Bing Hit</a></h2>
              <div class="b_caption"><p>Direct link without wrapper.</p></div>
            </li>
          </ol>
        </body></html>
        "#;

        let hits = parse_builtin_search_html(BuiltinSearchEngine::Bing, html, 10).unwrap();
        assert_eq!(
            hits,
            vec![
                SearchHit {
                    url: "https://example.com/path?x=1&y=2".to_string(),
                    title: "Example Bing Hit".to_string(),
                    snippet: "Decoded from Bing redirect.".to_string(),
                },
                SearchHit {
                    url: "https://rustscrapling.dev/docs".to_string(),
                    title: "Direct Bing Hit".to_string(),
                    snippet: "Direct link without wrapper.".to_string(),
                },
            ]
        );
    }

    fn spawn_mock_search_server(routes: Vec<(String, String, String)>) -> String {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                let _ = reader.read_line(&mut line);
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) <= 2 {
                        break;
                    }
                }
                let path = line.split_whitespace().nth(1).unwrap_or("/");
                let (status, body) = routes
                    .iter()
                    .find(|(prefix, _, _)| path.starts_with(prefix.as_str()))
                    .map(|(_, s, b)| (s.as_str(), b.as_str()))
                    .unwrap_or(("404 Not Found", "not found"));
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body.as_bytes());
                let _ = stream.read(&mut [0u8; 1]);
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn sequential_fallback_recovers_from_blocked_engine_to_next_engine() {
        let base = spawn_mock_search_server(vec![
            (
                "/ddg".to_string(),
                "403 Forbidden".to_string(),
                "<html><body>Access Denied</body></html>".to_string(),
            ),
            (
                "/mojeek".to_string(),
                "200 OK".to_string(),
                r#"<html><body><ul class="results-standard"><li><a class="title" href="https://example.org/fallback">Fallback Hit</a><p class="s">Served by Mojeek.</p></li></ul></body></html>"#.to_string(),
            ),
        ]);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let http = HttpClient::new(HttpOptions {
            direct: true,
            ..HttpOptions::default()
        })
        .unwrap();
        let specs = vec![
            BuiltinEngineSpec {
                engine: BuiltinSearchEngine::Ddg,
                endpoint: format!("{base}/ddg"),
            },
            BuiltinEngineSpec {
                engine: BuiltinSearchEngine::Mojeek,
                endpoint: format!("{base}/mojeek"),
            },
        ];

        let res = rt
            .block_on(search_builtin_engines(&http, &specs, "rust", None, 5))
            .unwrap();
        assert_eq!(res.engine, BuiltinSearchEngine::Mojeek);
        assert_eq!(res.hits.len(), 1);
        assert_eq!(res.hits[0].url, "https://example.org/fallback");
        assert_eq!(res.attempts.len(), 2);
        assert_eq!(res.attempts[0].engine, "ddg");
        assert_eq!(res.attempts[0].outcome, SearchAttemptOutcome::Blocked);
        assert_eq!(res.attempts[0].status, Some(403));
        assert_eq!(res.attempts[1].engine, "mojeek");
        assert_eq!(res.attempts[1].outcome, SearchAttemptOutcome::Ok);
        assert_eq!(res.attempts[1].hits, 1);
    }

    #[test]
    fn all_engines_failing_returns_typed_error_with_per_engine_reasons() {
        let base = spawn_mock_search_server(vec![
            (
                "/ddg".to_string(),
                "202 Accepted".to_string(),
                "<html><body>Bots use DuckDuckGo too, please complete the following challenge</body></html>".to_string(),
            ),
            (
                "/mojeek".to_string(),
                "503 Service Unavailable".to_string(),
                "<html><body>overloaded</body></html>".to_string(),
            ),
            (
                "/bing".to_string(),
                "200 OK".to_string(),
                "<html><body><ol id=\"b_results\"></ol></body></html>".to_string(),
            ),
        ]);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let http = HttpClient::new(HttpOptions {
            direct: true,
            ..HttpOptions::default()
        })
        .unwrap();
        let specs = vec![
            BuiltinEngineSpec {
                engine: BuiltinSearchEngine::Ddg,
                endpoint: format!("{base}/ddg"),
            },
            BuiltinEngineSpec {
                engine: BuiltinSearchEngine::Mojeek,
                endpoint: format!("{base}/mojeek"),
            },
            BuiltinEngineSpec {
                engine: BuiltinSearchEngine::Bing,
                endpoint: format!("{base}/bing"),
            },
        ];

        let err = rt
            .block_on(search_builtin_engines(&http, &specs, "rust", None, 5))
            .unwrap_err();
        assert_eq!(err.attempts.len(), 3);
        assert_eq!(err.attempts[0].engine, "ddg");
        assert_eq!(err.attempts[0].outcome, SearchAttemptOutcome::Blocked);
        assert_eq!(err.attempts[1].engine, "mojeek");
        assert_eq!(err.attempts[1].outcome, SearchAttemptOutcome::HttpStatus);
        assert_eq!(err.attempts[2].engine, "bing");
        assert_eq!(err.attempts[2].outcome, SearchAttemptOutcome::EmptyResults);

        let msg = err.to_string();
        assert!(msg.contains("ddg (blocked:"), "{msg}");
        assert!(msg.contains("mojeek (http_status: HTTP 503)"), "{msg}");
        assert!(msg.contains("bing (empty_results:"), "{msg}");
    }

    #[test]
    fn daemon_compatible_respects_direct_and_timeout_overrides() {
        use clap::Parser;

        #[derive(Parser)]
        struct Wrapper {
            #[command(flatten)]
            args: ResearchArgs,
        }

        let default_args = Wrapper::parse_from(["test", "rust query"]);
        assert!(daemon_compatible(&default_args.args));

        let direct_args = Wrapper::parse_from(["test", "rust query", "--direct"]);
        assert!(!daemon_compatible(&direct_args.args));

        let custom_timeout = Wrapper::parse_from(["test", "rust query", "--timeout", "10"]);
        assert!(!daemon_compatible(&custom_timeout.args));

        let default_timeout_explicit =
            Wrapper::parse_from(["test", "rust query", "--timeout", "15"]);
        assert!(daemon_compatible(&default_timeout_explicit.args));
    }

    #[test]
    fn select_primary_hop_urls_respects_budget_dedup_and_max_per_host() {
        use rustscrapling_extract::SourceTier;

        let make_fetched =
            |order: usize, url: &str, tier: SourceTier, links: Vec<PrimaryLinkCandidate>| Fetched {
                order,
                lang: None,
                digest: format!("sha256:{order}"),
                doc: ProvenanceDocument {
                    source_url: url.to_string(),
                    fetched_at_unix_ms: 0,
                    status: 200,
                    title: None,
                    document_hash: format!("sha256:{order}"),
                    source_tier: Some(tier),
                    source_signals: vec![],
                    cited_by: None,
                    blocks: vec![],
                },
                signal: SourceSignal {
                    tier,
                    signals: vec![],
                },
                primary_links: links,
                from_brain: false,
            };

        let blog = make_fetched(
            0,
            "https://blog.example.com/post-1",
            SourceTier::Secondary,
            vec![
                PrimaryLinkCandidate {
                    url: "https://arxiv.org/pdf/2401.00001.pdf".into(),
                    anchor_text: "Paper PDF".into(),
                    tier: SourceTier::Academic,
                    signals: vec!["pdf".into(), "academic_domain".into()],
                    score: 95,
                },
                PrimaryLinkCandidate {
                    url: "https://arxiv.org/pdf/2401.00002.pdf".into(),
                    anchor_text: "Second paper".into(),
                    tier: SourceTier::Academic,
                    signals: vec!["pdf".into(), "academic_domain".into()],
                    score: 90,
                },
                PrimaryLinkCandidate {
                    url: "https://arxiv.org/pdf/2401.00003.pdf".into(),
                    anchor_text: "Third paper on same host".into(),
                    tier: SourceTier::Academic,
                    signals: vec!["pdf".into(), "academic_domain".into()],
                    score: 85,
                },
                PrimaryLinkCandidate {
                    url: "https://doc.rust-lang.org/book/ch01.html".into(),
                    anchor_text: "Official Rust Book".into(),
                    tier: SourceTier::Official,
                    signals: vec!["official_docs".into()],
                    score: 70,
                },
            ],
        );

        let already_primary = make_fetched(
            1,
            "https://www.e-stat.go.jp/report",
            SourceTier::Primary,
            vec![PrimaryLinkCandidate {
                url: "https://w3.org/TR/spec/".into(),
                anchor_text: "W3C Spec".into(),
                tier: SourceTier::Primary,
                signals: vec!["spec".into()],
                score: 100,
            }],
        );

        let fetched = vec![blog, already_primary];
        let mut seen = HashSet::new();
        seen.insert(canonicalize_url("https://blog.example.com/post-1"));
        seen.insert(canonicalize_url("https://www.e-stat.go.jp/report"));
        let mut hosts = HashMap::new();
        hosts.insert("blog.example.com".into(), 1);
        hosts.insert("www.e-stat.go.jp".into(), 1);

        let selected = select_primary_hop_urls(&fetched, &seen, &hosts, 3, 2);
        // Should pick at most 2 from arxiv.org (max_per_host=2), skip primary parent's links,
        // and fill the 3rd slot with doc.rust-lang.org.
        assert_eq!(selected.len(), 3, "{selected:?}");
        assert_eq!(selected[0].url, "https://arxiv.org/pdf/2401.00001.pdf");
        assert_eq!(selected[0].cited_by, "https://blog.example.com/post-1");
        assert_eq!(selected[1].url, "https://arxiv.org/pdf/2401.00002.pdf");
        assert_eq!(selected[2].url, "https://doc.rust-lang.org/book/ch01.html");
    }

    #[test]
    fn research_http_tier_budget_gives_generous_share_with_browser_headroom() {
        use std::time::Duration;
        // Default 15s -> 10s HTTP (up from 5s) + 5s browser headroom.
        assert_eq!(
            research_http_tier_budget(Duration::from_secs(15)),
            Duration::from_secs(10)
        );
        // jp-news default 25s -> capped at 15s HTTP + 10s browser headroom.
        assert_eq!(
            research_http_tier_budget(Duration::from_secs(25)),
            rustscrapling_fetch::AUTO_HTTP_TIER_CAP
        );
        // Custom 9s -> 6s HTTP + 3s browser headroom.
        assert_eq!(
            research_http_tier_budget(Duration::from_secs(9)),
            Duration::from_secs(6)
        );
        // Sub-nanosecond rounding stays non-zero.
        assert_eq!(
            research_http_tier_budget(Duration::from_nanos(1)),
            Duration::from_millis(1)
        );
    }

    #[test]
    fn jp_news_preset_applies_defaults_without_clobbering_explicit_flags() {
        use clap::Parser;

        #[derive(Parser)]
        struct Wrapper {
            #[command(flatten)]
            args: ResearchArgs,
        }

        let mut defaults =
            Wrapper::parse_from(["test", "AI 人工知能 最新ニュース", "--preset", "jp-news"]);
        assert!(!daemon_compatible(&defaults.args));
        apply_research_preset(&mut defaults.args);
        assert_eq!(defaults.args.language.as_deref(), Some("ja-JP"));
        assert_eq!(defaults.args.categories.as_deref(), Some("general,news"));
        assert!(defaults.args.follow_primary);
        assert_eq!(defaults.args.timeout, DEFAULT_JP_NEWS_TIMEOUT_SECS);

        // Explicit flags win over preset defaults.
        let mut overrides = Wrapper::parse_from([
            "test",
            "半導体 ニュース",
            "--preset",
            "jp-news",
            "--language",
            "ja",
            "--categories",
            "general,it",
            "--timeout",
            "40",
        ]);
        apply_research_preset(&mut overrides.args);
        assert_eq!(overrides.args.language.as_deref(), Some("ja"));
        assert_eq!(overrides.args.categories.as_deref(), Some("general,it"));
        assert!(overrides.args.follow_primary);
        assert_eq!(overrides.args.timeout, 40);

        // Multi-lang `--langs` is preserved without injecting single `--language`.
        let mut multilang = Wrapper::parse_from([
            "test",
            "AI policy",
            "--preset",
            "jp-news",
            "--langs",
            "ja,en",
        ]);
        apply_research_preset(&mut multilang.args);
        assert_eq!(multilang.args.language, None);
        assert_eq!(multilang.args.filters.langs, vec!["ja", "en"]);
    }

    #[cfg(unix)]
    #[test]
    fn direct_research_fetch_dispatches_matching_fetch_handler() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "rustscrapling-research-handler-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let script = dir.join("handler.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\ncat >/dev/null\nprintf '{\"contract_version\":1,\"ok\":true,\"data\":{\"status\":200,\"url\":\"https://research.example/doc\",\"title\":\"Research Doc\",\"markdown\":\"# Research Heading\\\\n\\\\nKey finding from handler plugin.\"}}\\n'\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let manifest = format!(
            r#"{{"contract_version":1,"id":"research-test-handler","kind":"provider","version":"0.1.0","entry":"{}","capabilities":["fetch_handler"],"domain_patterns":["research.example"],"when":"always","enabled":true,"timeout_ms":5000}}"#,
            script.display()
        );
        std::fs::write(dir.join("handler.plugin.json"), manifest).unwrap();

        let registry = Arc::new(
            rustscrapling_fetch::PluginRegistry::load_from_dir(&dir).expect("load plugin"),
        );
        let http = HttpClient::new(HttpOptions {
            direct: true,
            ..HttpOptions::default()
        })
        .unwrap();
        let fetcher = Fetcher::new(http, FetchOptions::default());

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let resp = rt
            .block_on(fetch_direct_with_handlers(
                &fetcher,
                "https://research.example/doc",
                FetchTier::Auto,
                std::time::Duration::from_secs(10),
                Some(registry),
            ))
            .unwrap_or_else(|e| {
                panic!(
                    "handler should fulfill research fetch: {}: {}",
                    e.kind, e.message
                )
            });
        assert_eq!(resp.status, 200);
        assert_eq!(
            resp.protocol.as_deref(),
            Some("handler:research-test-handler")
        );
        let html = String::from_utf8(resp.body).unwrap();
        assert!(html.contains("<title>Research Doc</title>"));
        assert!(html.contains("<h1>Research Heading</h1>"));
        assert!(html.contains("Key finding from handler plugin."));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
