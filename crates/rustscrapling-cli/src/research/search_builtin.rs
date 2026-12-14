//! Search provider abstractions, provider JSON parsing, redirect unwrapping,
//! built-in keyless HTML search engine parsing, and block detection.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::process::Command as StdCommand;
use std::time::{Duration, Instant};

use rustscrapling_dom::html5_backend::{parse_html as parse_html5, Html5Options};
use rustscrapling_dom::{Dom, NodeId};
use rustscrapling_fetch::ContentInput;
use rustscrapling_http::HttpClient;
use rustscrapling_http::HttpRequest;
use rustscrapling_select::css::css;
use rustscrapling_select::Selection;
use serde_json::json;
use tokio::task::JoinSet;
use url::Url;

use super::url_select::canonicalize_url;
use super::{BuiltinSearchEngine, SearchEngineChoice};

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
    Timeout,
    CancelledQuorum,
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
            Self::Timeout => "timeout",
            Self::CancelledQuorum => "cancelled_quorum",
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
    pub elapsed_ms: u64,
}

impl SearchAttempt {
    pub fn to_json(&self) -> serde_json::Value {
        json!({
            "engine": self.engine,
            "outcome": self.outcome.as_str(),
            "status": self.status,
            "hits": self.hits,
            "reason": self.reason,
            "elapsed_ms": self.elapsed_ms,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchMetadata {
    pub engine: Option<String>,
    pub attempts: Vec<SearchAttempt>,
}

impl SearchMetadata {
    pub fn quorum_early_exit(&self) -> bool {
        self.attempts
            .iter()
            .any(|a| a.outcome == SearchAttemptOutcome::CancelledQuorum)
    }

    pub fn to_json(&self) -> serde_json::Value {
        let mut obj = json!({
            "engine": self.engine,
            "attempts": self.attempts.iter().map(SearchAttempt::to_json).collect::<Vec<_>>(),
        });
        if self.quorum_early_exit() {
            obj["quorum_early_exit"] = json!(true);
        }
        obj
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

pub(super) fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn decode_base64url(input: &str) -> Option<String> {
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

pub(super) fn detect_block_reason(status: u16, html: &str) -> Option<String> {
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

/// Default hedge delay before speculatively launching backup built-in search
/// engines when the primary engine has not yet met candidate quorum (#386).
pub const DEFAULT_SEARCH_HEDGE_DELAY: Duration = Duration::from_millis(150);

/// Default grace window after candidate quorum is reached to let fast sibling
/// providers finish contributing diverse results before cancelling stragglers (#386).
pub const DEFAULT_SEARCH_QUORUM_GRACE: Duration = Duration::from_millis(120);

/// Default per-provider deadline budget for built-in search engines (#386).
pub const DEFAULT_SEARCH_PROVIDER_TIMEOUT: Duration = Duration::from_secs(6);

/// Speculative parallel search policy with quorum early-completion and
/// per-provider deadline budgets (#386).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchQuorumPolicy {
    /// Minimum number of unique canonical candidate URLs required before
    /// triggering early quorum completion. Clamped to `1..=limit`.
    pub min_unique_hits: usize,
    /// Grace window after quorum is reached to let other fast in-flight
    /// providers finish before cancelling slow/stalling stragglers.
    pub quorum_grace: Duration,
    /// Hard per-provider deadline budget. When quorum is unmet, slower healthy
    /// providers are still awaited up to this full budget so success rate never
    /// drops on empty/failing fast providers.
    pub provider_timeout: Duration,
    /// Delay before speculatively launching secondary providers if the primary
    /// has not yet completed with quorum. If the primary fails or returns fewer
    /// unique hits than `min_unique_hits`, secondary providers launch immediately.
    pub hedge_delay: Duration,
}

impl SearchQuorumPolicy {
    pub fn for_limit(limit: usize, overall_timeout: Duration) -> Self {
        let min_unique_hits = limit.clamp(1, 8);
        let provider_timeout = if overall_timeout.is_zero() {
            DEFAULT_SEARCH_PROVIDER_TIMEOUT
        } else {
            overall_timeout
                .min(DEFAULT_SEARCH_PROVIDER_TIMEOUT)
                .max(Duration::from_secs(1))
        };
        Self {
            min_unique_hits,
            quorum_grace: DEFAULT_SEARCH_QUORUM_GRACE,
            provider_timeout,
            hedge_delay: DEFAULT_SEARCH_HEDGE_DELAY,
        }
    }
}

struct SingleEngineOutcome {
    engine: BuiltinSearchEngine,
    hits: Vec<SearchHit>,
    attempt: SearchAttempt,
}

async fn query_single_builtin_engine(
    http: HttpClient,
    spec: BuiltinEngineSpec,
    query: String,
    accept_lang: String,
    limit: usize,
    provider_timeout: Duration,
) -> SingleEngineOutcome {
    let attempt_started = Instant::now();
    let engine_name = spec.engine.as_str().to_string();
    let search_url = match build_builtin_search_url(&spec.endpoint, &query) {
        Ok(u) => u,
        Err(e) => {
            return SingleEngineOutcome {
                engine: spec.engine,
                hits: Vec::new(),
                attempt: SearchAttempt {
                    engine: engine_name,
                    outcome: SearchAttemptOutcome::ParseError,
                    status: None,
                    hits: 0,
                    reason: Some(e),
                    elapsed_ms: attempt_started.elapsed().as_millis() as u64,
                },
            };
        }
    };

    let req = HttpRequest::get(search_url)
        .header(
            "Accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .header("Accept-Language", &accept_lang);

    let resp = match tokio::time::timeout(provider_timeout, http.request(req)).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            return SingleEngineOutcome {
                engine: spec.engine,
                hits: Vec::new(),
                attempt: SearchAttempt {
                    engine: engine_name,
                    outcome: SearchAttemptOutcome::NetworkError,
                    status: None,
                    hits: 0,
                    reason: Some(e.to_string()),
                    elapsed_ms: attempt_started.elapsed().as_millis() as u64,
                },
            };
        }
        Err(_) => {
            return SingleEngineOutcome {
                engine: spec.engine,
                hits: Vec::new(),
                attempt: SearchAttempt {
                    engine: engine_name,
                    outcome: SearchAttemptOutcome::Timeout,
                    status: None,
                    hits: 0,
                    reason: Some(format!(
                        "provider timed out after {}ms",
                        provider_timeout.as_millis()
                    )),
                    elapsed_ms: attempt_started.elapsed().as_millis() as u64,
                },
            };
        }
    };

    if resp.status == 403 || resp.status == 429 {
        return SingleEngineOutcome {
            engine: spec.engine,
            hits: Vec::new(),
            attempt: SearchAttempt {
                engine: engine_name,
                outcome: SearchAttemptOutcome::Blocked,
                status: Some(resp.status),
                hits: 0,
                reason: Some(format!("HTTP {} (blocked or rate-limited)", resp.status)),
                elapsed_ms: attempt_started.elapsed().as_millis() as u64,
            },
        };
    }

    if !(200..300).contains(&resp.status) {
        return SingleEngineOutcome {
            engine: spec.engine,
            hits: Vec::new(),
            attempt: SearchAttempt {
                engine: engine_name,
                outcome: SearchAttemptOutcome::HttpStatus,
                status: Some(resp.status),
                hits: 0,
                reason: Some(format!("HTTP {}", resp.status)),
                elapsed_ms: attempt_started.elapsed().as_millis() as u64,
            },
        };
    }

    let html = match ContentInput::from(&resp).decode_source() {
        Ok(s) => s,
        Err(e) => {
            return SingleEngineOutcome {
                engine: spec.engine,
                hits: Vec::new(),
                attempt: SearchAttempt {
                    engine: engine_name,
                    outcome: SearchAttemptOutcome::DecodeError,
                    status: Some(resp.status),
                    hits: 0,
                    reason: Some(e.message),
                    elapsed_ms: attempt_started.elapsed().as_millis() as u64,
                },
            };
        }
    };

    let hits = match parse_builtin_search_html(spec.engine, &html, limit.max(1)) {
        Ok(h) => h,
        Err(e) => {
            return SingleEngineOutcome {
                engine: spec.engine,
                hits: Vec::new(),
                attempt: SearchAttempt {
                    engine: engine_name,
                    outcome: SearchAttemptOutcome::ParseError,
                    status: Some(resp.status),
                    hits: 0,
                    reason: Some(e),
                    elapsed_ms: attempt_started.elapsed().as_millis() as u64,
                },
            };
        }
    };

    if !hits.is_empty() {
        return SingleEngineOutcome {
            engine: spec.engine,
            attempt: SearchAttempt {
                engine: engine_name,
                outcome: SearchAttemptOutcome::Ok,
                status: Some(resp.status),
                hits: hits.len(),
                reason: None,
                elapsed_ms: attempt_started.elapsed().as_millis() as u64,
            },
            hits,
        };
    }

    let (outcome, reason) = if let Some(block_reason) = detect_block_reason(resp.status, &html) {
        (SearchAttemptOutcome::Blocked, block_reason)
    } else {
        (
            SearchAttemptOutcome::EmptyResults,
            "no search results extracted".to_string(),
        )
    };
    SingleEngineOutcome {
        engine: spec.engine,
        hits: Vec::new(),
        attempt: SearchAttempt {
            engine: engine_name,
            outcome,
            status: Some(resp.status),
            hits: 0,
            reason: Some(reason),
            elapsed_ms: attempt_started.elapsed().as_millis() as u64,
        },
    }
}

enum BuiltinQuorumEvent {
    Joined(Option<Result<(usize, SingleEngineOutcome), tokio::task::JoinError>>),
    HedgeTimerFired,
    QuorumGraceExpired,
}

/// Query built-in keyless HTML search engines using speculative hedged parallel
/// fanout with quorum early-completion and per-provider deadline budgets (#386).
///
/// - Launches the primary engine immediately and speculatively fans out
///   secondary engines after `policy.hedge_delay` (or immediately if the
///   primary fails or returns fewer unique hits than `policy.min_unique_hits`).
/// - Once at least `quorum_target` unique canonical URLs are collected, waits
///   up to `policy.quorum_grace` for fast sibling providers to contribute, then
///   cancels slow/stalled stragglers so a single hanging provider cannot block
///   the search stage.
/// - Never gives up early with empty or sub-quorum results: if fast providers
///   fail or return empty, slower healthy providers are awaited up to their
///   full `policy.provider_timeout`.
pub async fn search_builtin_engines_with_policy(
    http: &HttpClient,
    specs: &[BuiltinEngineSpec],
    query: &str,
    language: Option<&str>,
    limit: usize,
    policy: SearchQuorumPolicy,
) -> Result<BuiltinSearchResult, BuiltinSearchError> {
    if specs.is_empty() {
        return Err(BuiltinSearchError {
            attempts: Vec::new(),
        });
    }

    let effective_limit = limit.max(1);
    let quorum_target = policy.min_unique_hits.clamp(1, effective_limit);
    let accept_lang = language
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("en-US,en;q=0.9")
        .to_string();

    let mut join_set: JoinSet<(usize, SingleEngineOutcome)> = JoinSet::new();
    let mut in_flight: HashMap<usize, (String, Instant)> = HashMap::new();
    let mut completed: Vec<(usize, SingleEngineOutcome)> = Vec::with_capacity(specs.len());
    let mut unique_urls: HashSet<String> = HashSet::new();

    let spawn_spec = |idx: usize,
                      join_set: &mut JoinSet<(usize, SingleEngineOutcome)>,
                      in_flight: &mut HashMap<usize, (String, Instant)>| {
        let spec = specs[idx].clone();
        let client = http.clone();
        let q = query.to_string();
        let lang = accept_lang.clone();
        let timeout = policy.provider_timeout;
        in_flight.insert(idx, (spec.engine.as_str().to_string(), Instant::now()));
        join_set.spawn(async move {
            (
                idx,
                query_single_builtin_engine(client, spec, q, lang, effective_limit, timeout).await,
            )
        });
    };

    // Launch primary engine immediately.
    spawn_spec(0, &mut join_set, &mut in_flight);
    let mut secondaries_spawned = specs.len() <= 1;
    if !secondaries_spawned && policy.hedge_delay.is_zero() {
        for idx in 1..specs.len() {
            spawn_spec(idx, &mut join_set, &mut in_flight);
        }
        secondaries_spawned = true;
    }

    let hedge_deadline =
        (!secondaries_spawned).then(|| tokio::time::Instant::now() + policy.hedge_delay);
    let mut quorum_deadline: Option<tokio::time::Instant> = None;

    while !join_set.is_empty() {
        let active_hedge = if secondaries_spawned {
            None
        } else {
            hedge_deadline
        };
        let event = match (quorum_deadline, active_hedge) {
            (Some(q_dl), _) => tokio::select! {
                joined = join_set.join_next() => BuiltinQuorumEvent::Joined(joined),
                _ = tokio::time::sleep_until(q_dl) => BuiltinQuorumEvent::QuorumGraceExpired,
            },
            (None, Some(h_dl)) => tokio::select! {
                joined = join_set.join_next() => BuiltinQuorumEvent::Joined(joined),
                _ = tokio::time::sleep_until(h_dl) => BuiltinQuorumEvent::HedgeTimerFired,
            },
            (None, None) => BuiltinQuorumEvent::Joined(join_set.join_next().await),
        };

        match event {
            BuiltinQuorumEvent::HedgeTimerFired => {
                if !secondaries_spawned {
                    for idx in 1..specs.len() {
                        spawn_spec(idx, &mut join_set, &mut in_flight);
                    }
                    secondaries_spawned = true;
                }
            }
            BuiltinQuorumEvent::QuorumGraceExpired => {
                join_set.abort_all();
                for (rem_idx, (engine_name, started)) in in_flight.drain() {
                    completed.push((
                        rem_idx,
                        SingleEngineOutcome {
                            engine: specs[rem_idx].engine,
                            hits: Vec::new(),
                            attempt: SearchAttempt {
                                engine: engine_name,
                                outcome: SearchAttemptOutcome::CancelledQuorum,
                                status: None,
                                hits: 0,
                                reason: Some(
                                    "cancelled after candidate quorum reached".to_string(),
                                ),
                                elapsed_ms: started.elapsed().as_millis() as u64,
                            },
                        },
                    ));
                }
                break;
            }
            BuiltinQuorumEvent::Joined(Some(Ok((idx, outcome)))) => {
                in_flight.remove(&idx);
                for hit in &outcome.hits {
                    unique_urls.insert(canonicalize_url(&hit.url));
                }
                completed.push((idx, outcome));

                if unique_urls.len() >= quorum_target {
                    if join_set.is_empty() {
                        break;
                    }
                    if quorum_deadline.is_none() {
                        if policy.quorum_grace.is_zero() {
                            join_set.abort_all();
                            for (rem_idx, (engine_name, started)) in in_flight.drain() {
                                completed.push((
                                    rem_idx,
                                    SingleEngineOutcome {
                                        engine: specs[rem_idx].engine,
                                        hits: Vec::new(),
                                        attempt: SearchAttempt {
                                            engine: engine_name,
                                            outcome: SearchAttemptOutcome::CancelledQuorum,
                                            status: None,
                                            hits: 0,
                                            reason: Some(
                                                "cancelled after candidate quorum reached"
                                                    .to_string(),
                                            ),
                                            elapsed_ms: started.elapsed().as_millis() as u64,
                                        },
                                    },
                                ));
                            }
                            break;
                        }
                        quorum_deadline = Some(tokio::time::Instant::now() + policy.quorum_grace);
                    }
                } else if !secondaries_spawned {
                    // Primary finished without reaching quorum: immediately launch
                    // backup engines without waiting for hedge_delay.
                    for next_idx in 1..specs.len() {
                        spawn_spec(next_idx, &mut join_set, &mut in_flight);
                    }
                    secondaries_spawned = true;
                }
            }
            BuiltinQuorumEvent::Joined(Some(Err(_))) => {}
            BuiltinQuorumEvent::Joined(None) => break,
        }
    }

    completed.sort_by_key(|(idx, _)| *idx);

    let mut attempts = Vec::with_capacity(completed.len());
    let mut winning_engine: Option<BuiltinSearchEngine> = None;
    let mut merged_hits: Vec<SearchHit> = Vec::new();
    let mut seen_merged: HashSet<String> = HashSet::new();

    for (_, outcome) in completed {
        attempts.push(outcome.attempt);
        if !outcome.hits.is_empty() {
            if winning_engine.is_none() {
                winning_engine = Some(outcome.engine);
            }
            for hit in outcome.hits {
                if merged_hits.len() >= effective_limit {
                    break;
                }
                if seen_merged.insert(canonicalize_url(&hit.url)) {
                    merged_hits.push(hit);
                }
            }
        }
    }

    if let Some(engine) = winning_engine {
        if !merged_hits.is_empty() {
            return Ok(BuiltinSearchResult {
                engine,
                hits: merged_hits,
                attempts,
            });
        }
    }

    Err(BuiltinSearchError { attempts })
}

/// Query built-in keyless HTML search engines with speculative hedged parallel
/// fanout and quorum early-completion, falling back on blocks, HTTP/network/parse
/// errors, timeouts, or empty results. Never returns empty results as success.
pub async fn search_builtin_engines(
    http: &HttpClient,
    specs: &[BuiltinEngineSpec],
    query: &str,
    language: Option<&str>,
    limit: usize,
) -> Result<BuiltinSearchResult, BuiltinSearchError> {
    let policy = SearchQuorumPolicy::for_limit(limit, DEFAULT_SEARCH_PROVIDER_TIMEOUT);
    search_builtin_engines_with_policy(http, specs, query, language, limit, policy).await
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
