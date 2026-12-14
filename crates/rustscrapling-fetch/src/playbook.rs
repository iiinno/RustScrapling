//! Playbook alternate endpoints: declarative URL rewrites, first-party
//! `<link rel="amphtml">` discovery, JSON/oEmbed payload normalization, and
//! source provenance metadata (Issue #132).

use crate::limitbreak::PlaybookIndex;
use crate::plugins::PlaybookSpec;
use crate::util::escape_html;
use crate::{FetchError, FetchErrorKind};
use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use rustscrapling_select::css::css;
use rustscrapling_select::Selection;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::OnceLock;
use url::{form_urlencoded, Url};

pub const BUNDLED_PLAYBOOK_REDDIT: &str =
    include_str!("../../../extensions/limitbreak/playbooks/reddit.playbook.json");
pub const BUNDLED_PLAYBOOK_YOUTUBE: &str =
    include_str!("../../../extensions/limitbreak/playbooks/youtube.playbook.json");
pub const BUNDLED_PLAYBOOK_YOUTU_BE: &str =
    include_str!("../../../extensions/limitbreak/playbooks/youtu-be.playbook.json");
pub const BUNDLED_PLAYBOOK_HACKER_NEWS: &str =
    include_str!("../../../extensions/limitbreak/playbooks/hacker-news.playbook.json");

/// Expected wire format of an alternate endpoint response.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AlternateFormat {
    #[default]
    Json,
    Html,
    Oembed,
    #[serde(alias = "amphtml")]
    AmpHtml,
    #[serde(alias = "atom", alias = "atom_rss")]
    Rss,
}

impl AlternateFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Html => "html",
            Self::Oembed => "oembed",
            Self::AmpHtml => "amp_html",
            Self::Rss => "rss",
        }
    }
}

/// Condition under which a playbook alternate should be attempted.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AlternateTrigger {
    #[default]
    BlockedOrTimeout,
    Blocked,
    Timeout,
    ThinOrBlocked,
    Failure,
    Always,
}

impl AlternateTrigger {
    /// Whether this trigger fires for a primary fetch outcome.
    pub fn matches(self, error: Option<&FetchError>, primary_thin: bool) -> bool {
        match self {
            Self::Always => true,
            Self::Failure => {
                primary_thin || error.is_some_and(|e| e.kind != FetchErrorKind::InvalidRequest)
            }
            Self::Blocked => error.is_some_and(is_blocked_error),
            Self::Timeout => error.is_some_and(|e| e.kind == FetchErrorKind::Timeout),
            Self::BlockedOrTimeout => {
                primary_thin
                    || error.is_some_and(|e| {
                        is_blocked_error(e)
                            || matches!(
                                e.kind,
                                FetchErrorKind::Timeout
                                    | FetchErrorKind::Empty
                                    | FetchErrorKind::NeedsRendering
                            )
                    })
            }
            Self::ThinOrBlocked => {
                primary_thin
                    || error.is_some_and(|e| {
                        is_blocked_error(e)
                            || matches!(
                                e.kind,
                                FetchErrorKind::Timeout
                                    | FetchErrorKind::Empty
                                    | FetchErrorKind::NeedsRendering
                            )
                    })
            }
        }
    }
}

fn is_blocked_error(err: &FetchError) -> bool {
    err.kind == FetchErrorKind::Blocked
        || (err.kind == FetchErrorKind::HttpStatus
            && matches!(err.status, Some(403 | 429 | 451 | 503)))
}

/// Declarative alternate endpoint attached to a [`PlaybookSpec`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AlternateRule {
    /// Stable identifier recorded in `source.alternate_id` and per-host learning.
    #[serde(default)]
    pub id: String,
    /// Rewrite template (e.g. `"{url}.json"`, `"https://old.reddit.com{path}"`,
    /// `"https://www.youtube.com/oembed?url={encoded_url}&format=json"`,
    /// `"https://hacker-news.firebaseio.com/v0/item/{query:id}.json"`),
    /// or `"amphtml"` / empty when `format == AlternateFormat::AmpHtml`.
    #[serde(default)]
    pub rewrite: String,
    #[serde(default)]
    pub format: AlternateFormat,
    #[serde(default)]
    pub when: AlternateTrigger,
}

impl AlternateRule {
    /// Stable non-empty identifier for this rule even if `id` was omitted in JSON.
    pub fn effective_id(&self, index: usize) -> String {
        let trimmed = self.id.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
        format!("{}_{}", self.format.as_str(), index)
    }
}

/// Provenance metadata recorded on [`crate::FetchResponse`] and CLI JSON output
/// whenever content is served from an alternate endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseSource {
    pub url: String,
    pub via: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alternate_id: Option<String>,
}

impl ResponseSource {
    pub fn alternate(url: impl Into<String>, alternate_id: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            via: "alternate".to_owned(),
            alternate_id: Some(alternate_id.into()),
        }
    }

    pub fn ssr_hydration(url: impl Into<String>, kind: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            via: "ssr_hydration".to_owned(),
            alternate_id: Some(kind.into()),
        }
    }
}

/// Parse all bundled built-in alternate playbooks.
pub fn builtin_playbooks() -> Vec<PlaybookSpec> {
    [
        BUNDLED_PLAYBOOK_REDDIT,
        BUNDLED_PLAYBOOK_YOUTUBE,
        BUNDLED_PLAYBOOK_YOUTU_BE,
        BUNDLED_PLAYBOOK_HACKER_NEWS,
    ]
    .into_iter()
    .filter_map(|raw| serde_json::from_str::<PlaybookSpec>(raw).ok())
    .collect()
}

/// Shared, lazily-built [`PlaybookIndex`] containing only the bundled built-in
/// alternate playbooks.
pub fn builtin_playbook_index() -> &'static PlaybookIndex {
    static INDEX: OnceLock<PlaybookIndex> = OnceLock::new();
    INDEX.get_or_init(|| PlaybookIndex::build(builtin_playbooks()).unwrap_or_default())
}

/// Compute the alternate URL for `rule` given `original_url` and optional
/// `primary_html` (used for `<link rel="amphtml">` discovery).
///
/// Returns `None` if the rule does not apply (e.g., missing required query
/// parameter, self-loop to the same URL, or invalid output URL).
pub fn rewrite_alternate_url(
    rule: &AlternateRule,
    original_url: &str,
    primary_html: Option<&str>,
) -> Option<String> {
    if rule.format == AlternateFormat::AmpHtml || rule.rewrite.eq_ignore_ascii_case("amphtml") {
        let html = primary_html?;
        return discover_amphtml_url(html, original_url);
    }

    let parsed = Url::parse(original_url).ok()?;
    let template = rule.rewrite.trim();
    if template.is_empty() {
        return None;
    }

    // Special-case `{url}.json` and `{url}.rss` so trailing slashes and query
    // strings produce clean official endpoints (e.g. `/r/rust/?t=day` ->
    // `/r/rust.json?t=day` or `/r/rust.rss?t=day`).
    if template == "{url}.json" || template == "{url}.rss" {
        let suffix = if template == "{url}.json" {
            ".json"
        } else {
            ".rss"
        };
        let lower_path = parsed.path().to_ascii_lowercase();
        if lower_path.ends_with(".json")
            || lower_path.ends_with(".rss")
            || lower_path.ends_with(".xml")
        {
            return None;
        }
        let mut rewritten = parsed.clone();
        rewritten.set_fragment(None);
        let trimmed = rewritten.path().trim_end_matches('/');
        let new_path = if trimmed.is_empty() {
            format!("/{suffix}")
        } else {
            format!("{trimmed}{suffix}")
        };
        rewritten.set_path(&new_path);
        let out: String = rewritten.into();
        return if out == original_url { None } else { Some(out) };
    }

    let mut clean_url = parsed.clone();
    clean_url.set_fragment(None);
    let url_str = clean_url.as_str();
    let encoded_url: String = form_urlencoded::byte_serialize(url_str.as_bytes()).collect();
    let scheme = parsed.scheme();
    let host = parsed.host_str()?;
    let origin = match parsed.port() {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    };
    let path_only = parsed.path();
    let path_trimmed = path_only.trim_end_matches('/');
    if template.contains("{path_trimmed}.json") || template.contains("{path_trimmed}.rss") {
        let lower_path = path_trimmed.to_ascii_lowercase();
        if lower_path.is_empty()
            || lower_path.ends_with(".json")
            || lower_path.ends_with(".rss")
            || lower_path.ends_with(".xml")
        {
            return None;
        }
    }
    let path_with_query = match parsed.query() {
        Some(q) if !q.is_empty() => format!("{path_only}?{q}"),
        _ => path_only.to_owned(),
    };
    let raw_query = parsed.query().unwrap_or_default();

    let mut out = String::with_capacity(template.len() + url_str.len());
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let end = after.find('}')?;
        let token = &after[..end];
        match token {
            "url" => out.push_str(url_str),
            "encoded_url" => out.push_str(&encoded_url),
            "scheme" => out.push_str(scheme),
            "host" => out.push_str(host),
            "origin" => out.push_str(&origin),
            "path" => out.push_str(&path_with_query),
            "path_only" => out.push_str(path_only),
            "path_trimmed" => out.push_str(path_trimmed),
            "query" => out.push_str(raw_query),
            other if other.starts_with("query:") => {
                let param_name = &other["query:".len()..];
                let val = parsed
                    .query_pairs()
                    .find(|(k, v)| k == param_name && !v.is_empty())
                    .map(|(_, v)| v.into_owned())?;
                let encoded: String = form_urlencoded::byte_serialize(val.as_bytes()).collect();
                out.push_str(&encoded);
            }
            _ => return None,
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);

    let validated = Url::parse(&out).ok()?;
    if !matches!(validated.scheme(), "http" | "https") {
        return None;
    }
    let normalized = validated.to_string();
    if normalized == original_url || normalized == url_str {
        return None;
    }
    Some(normalized)
}

/// Discover a first-party `<link rel="amphtml" href="...">` URL from HTML.
///
/// Rejects third-party AMP caches/mirrors (e.g., `cdn.ampproject.org`) so only
/// first-party site endpoints are ever followed.
pub fn discover_amphtml_url(html: &str, base_url: &str) -> Option<String> {
    let base = Url::parse(base_url).ok()?;
    let base_host = base.host_str()?;
    let dom = parse_html(html, &Html5Options::default()).ok()?;
    let matches = css(&dom, dom.root, "link[rel][href]").ok()?;
    for sel in matches {
        let Selection::Element(node_id) = sel else {
            continue;
        };
        let is_amphtml = dom.attr(node_id, "rel").is_some_and(|val| {
            val.split_ascii_whitespace()
                .any(|tok| tok.eq_ignore_ascii_case("amphtml"))
        });
        if !is_amphtml {
            continue;
        }
        let Some(href) = dom
            .attr(node_id, "href")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Ok(resolved) = base.join(href) else {
            continue;
        };
        if !matches!(resolved.scheme(), "http" | "https") {
            continue;
        }
        let Some(target_host) = resolved.host_str() else {
            continue;
        };
        if !is_first_party_host(base_host, target_host) {
            continue;
        }
        let candidate = resolved.to_string();
        if candidate != base_url && candidate != base.as_str() {
            return Some(candidate);
        }
    }
    None
}

/// Check whether `candidate_host` belongs to the same first-party site as
/// `origin_host` (exact match, IP match, or shared registrable root domain).
fn is_first_party_host(origin_host: &str, candidate_host: &str) -> bool {
    let a = origin_host
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let b = candidate_host
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if a == b {
        return true;
    }
    if a.parse::<std::net::IpAddr>().is_ok() || b.parse::<std::net::IpAddr>().is_ok() {
        return false;
    }
    registrable_suffix(&a) == registrable_suffix(&b)
}

fn registrable_suffix(host: &str) -> &str {
    let parts: Vec<&str> = host.split('.').collect();
    if parts.len() <= 2 {
        return host;
    }
    // Handle common two-part public suffixes like `.co.uk`, `.co.jp`, `.com.au`.
    let last = parts[parts.len() - 1];
    let second_last = parts[parts.len() - 2];
    let take = if last.len() == 2
        && matches!(
            second_last,
            "co" | "ne" | "or" | "go" | "ac" | "com" | "net" | "org" | "gov" | "edu"
        )
        && parts.len() >= 3
    {
        3
    } else {
        2
    };
    let start_idx = parts.len() - take;
    let offset: usize = parts[..start_idx].iter().map(|p| p.len() + 1).sum();
    &host[offset..]
}

/// Normalize an alternate endpoint payload into HTML bytes and headers so that
/// downstream extraction (`ContentInput::extract`) produces the exact same
/// title/headings/text/markdown shape as primary HTML pages.
pub type FormattedAlternate = (Vec<u8>, Vec<(String, String)>);

pub fn format_alternate_payload(
    format: AlternateFormat,
    body: &[u8],
    headers: &[(String, String)],
    alt_url: &str,
    alt_id: &str,
) -> Result<FormattedAlternate, String> {
    match format {
        AlternateFormat::Html | AlternateFormat::AmpHtml => {
            if body.is_empty() {
                return Err("alternate HTML body is empty".into());
            }
            Ok((body.to_vec(), headers.to_vec()))
        }
        AlternateFormat::Json | AlternateFormat::Oembed => {
            let value: Value = serde_json::from_slice(body)
                .map_err(|e| format!("alternate '{alt_id}' JSON parse failed: {e}"))?;
            let html = render_json_as_html(format, &value, alt_url, alt_id)?;
            let out_headers = vec![("content-type".into(), "text/html; charset=utf-8".into())];
            Ok((html.into_bytes(), out_headers))
        }
        AlternateFormat::Rss => {
            let xml = std::str::from_utf8(body)
                .map_err(|e| format!("alternate '{alt_id}' RSS UTF-8 decode failed: {e}"))?;
            let html = crate::mirror_router::render_atom_rss_html(xml, alt_url)
                .map_err(|e| format!("alternate '{alt_id}' RSS parse failed: {e}"))?;
            let out_headers = vec![("content-type".into(), "text/html; charset=utf-8".into())];
            Ok((html, out_headers))
        }
    }
}

fn render_json_as_html(
    format: AlternateFormat,
    value: &Value,
    alt_url: &str,
    alt_id: &str,
) -> Result<String, String> {
    // 1. YouTube / generic oEmbed
    if format == AlternateFormat::Oembed
        || (value.get("type").and_then(Value::as_str).is_some()
            && value.get("provider_name").and_then(Value::as_str).is_some()
            && value.get("title").and_then(Value::as_str).is_some())
    {
        return render_oembed_html(value, alt_url);
    }

    // 2. Reddit `.json` (Listing object or [post_listing, comments_listing] array)
    if is_reddit_json(value) {
        return render_reddit_html(value, alt_url);
    }

    // 3. Hacker News Firebase item JSON
    if is_hn_item_json(value, alt_id) {
        return render_hn_item_html(value, alt_url);
    }

    // 4. Generic JSON fallback
    render_generic_json_html(value, alt_url)
}

fn render_oembed_html(value: &Value, alt_url: &str) -> Result<String, String> {
    let title = value
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "oEmbed payload missing title".to_string())?;
    let author = value
        .get("author_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let author_url = value
        .get("author_url")
        .and_then(Value::as_str)
        .unwrap_or("");
    let provider = value
        .get("provider_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let kind = value.get("type").and_then(Value::as_str).unwrap_or("");

    let mut body = format!("<h1>{}</h1>\n", escape_html(title));
    let mut meta_parts = Vec::new();
    if !author.is_empty() {
        meta_parts.push(format!("Author: {}", escape_html(author)));
    }
    if !provider.is_empty() {
        meta_parts.push(format!("Provider: {}", escape_html(provider)));
    }
    if !kind.is_empty() {
        meta_parts.push(format!("Type: {}", escape_html(kind)));
    }
    if !meta_parts.is_empty() {
        body.push_str(&format!("<p>{}</p>\n", meta_parts.join(" | ")));
    }
    if !author_url.is_empty() {
        body.push_str(&format!(
            "<p>Channel: <a href=\"{}\">{}</a></p>\n",
            escape_html(author_url),
            escape_html(author_url)
        ));
    }
    body.push_str(&format!(
        "<p>Source endpoint: {}</p>\n",
        escape_html(alt_url)
    ));
    Ok(wrap_html(title, &body))
}

fn is_reddit_json(value: &Value) -> bool {
    if value.get("kind").and_then(Value::as_str) == Some("Listing") {
        return true;
    }
    value
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|first| first.get("kind"))
        .and_then(Value::as_str)
        == Some("Listing")
}

fn render_reddit_html(value: &Value, alt_url: &str) -> Result<String, String> {
    let mut title = String::new();
    let mut sections = Vec::new();

    if let Some(arr) = value.as_array() {
        // Post + comments thread
        if let Some(post) = arr.first().and_then(|l| l.pointer("/data/children/0/data")) {
            if let Some(t) = post.get("title").and_then(Value::as_str) {
                title = t.trim().to_owned();
            }
            let author = post.get("author").and_then(Value::as_str).unwrap_or("");
            let sub = post.get("subreddit").and_then(Value::as_str).unwrap_or("");
            let score = post.get("score").and_then(Value::as_i64);
            let selftext = post.get("selftext").and_then(Value::as_str).unwrap_or("");
            let mut sec = String::new();
            if !title.is_empty() {
                sec.push_str(&format!("<h1>{}</h1>\n", escape_html(&title)));
            }
            if !sub.is_empty() || !author.is_empty() {
                let score_s = score.map(|s| format!(" | Score: {s}")).unwrap_or_default();
                sec.push_str(&format!(
                    "<p>r/{} by u/{}{}</p>\n",
                    escape_html(sub),
                    escape_html(author),
                    score_s
                ));
            }
            if !selftext.trim().is_empty() {
                for para in selftext.split("\n\n").filter(|p| !p.trim().is_empty()) {
                    sec.push_str(&format!("<p>{}</p>\n", escape_html(para.trim())));
                }
            }
            sections.push(sec);
        }
        if let Some(comments) = arr
            .get(1)
            .and_then(|l| l.pointer("/data/children"))
            .and_then(Value::as_array)
        {
            for child in comments.iter().take(25) {
                let Some(data) = child.get("data") else {
                    continue;
                };
                let Some(body) = data.get("body").and_then(Value::as_str) else {
                    continue;
                };
                if body.trim().is_empty() {
                    continue;
                }
                let author = data.get("author").and_then(Value::as_str).unwrap_or("user");
                sections.push(format!(
                    "<section><h2>u/{}</h2><p>{}</p></section>\n",
                    escape_html(author),
                    escape_html(body.trim())
                ));
            }
        }
    } else if let Some(children) = value.pointer("/data/children").and_then(Value::as_array) {
        // Subreddit listing
        let first_sub = children
            .first()
            .and_then(|c| c.pointer("/data/subreddit"))
            .and_then(Value::as_str)
            .unwrap_or("reddit");
        title = format!("r/{first_sub}");
        sections.push(format!("<h1>{}</h1>\n", escape_html(&title)));
        for child in children.iter().take(25) {
            let Some(data) = child.get("data") else {
                continue;
            };
            let post_title = data
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if post_title.is_empty() {
                continue;
            }
            let author = data.get("author").and_then(Value::as_str).unwrap_or("");
            let score = data.get("score").and_then(Value::as_i64).unwrap_or(0);
            let selftext = data
                .get("selftext")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let mut sec = format!(
                "<section><h2>{}</h2><p>By u/{} | Score: {}</p>",
                escape_html(post_title),
                escape_html(author),
                score
            );
            if !selftext.is_empty() {
                sec.push_str(&format!("<p>{}</p>", escape_html(selftext)));
            }
            sec.push_str("</section>\n");
            sections.push(sec);
        }
    }

    if sections.is_empty() {
        return Err(format!("Reddit JSON at {alt_url} contained no posts"));
    }
    if title.is_empty() {
        title = "Reddit".to_owned();
    }
    Ok(wrap_html(&title, &sections.join("\n")))
}

fn is_hn_item_json(value: &Value, alt_id: &str) -> bool {
    alt_id.contains("hn")
        || (value.get("id").and_then(Value::as_u64).is_some()
            && value.get("by").and_then(Value::as_str).is_some()
            && value.get("type").and_then(Value::as_str).is_some())
}

fn render_hn_item_html(value: &Value, alt_url: &str) -> Result<String, String> {
    if value.is_null() {
        return Err(format!("Hacker News item at {alt_url} was null"));
    }
    let title = value
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Hacker News Item");
    let by = value.get("by").and_then(Value::as_str).unwrap_or("");
    let score = value.get("score").and_then(Value::as_i64);
    let descendants = value.get("descendants").and_then(Value::as_i64);
    let url = value.get("url").and_then(Value::as_str).unwrap_or("");
    let text = value.get("text").and_then(Value::as_str).unwrap_or("");

    let mut body = format!("<h1>{}</h1>\n", escape_html(title));
    let mut meta = Vec::new();
    if !by.is_empty() {
        meta.push(format!("By: {}", escape_html(by)));
    }
    if let Some(s) = score {
        meta.push(format!("Points: {s}"));
    }
    if let Some(d) = descendants {
        meta.push(format!("Comments: {d}"));
    }
    if !meta.is_empty() {
        body.push_str(&format!("<p>{}</p>\n", meta.join(" | ")));
    }
    if !url.is_empty() {
        body.push_str(&format!(
            "<p>Link: <a href=\"{}\">{}</a></p>\n",
            escape_html(url),
            escape_html(url)
        ));
    }
    if !text.trim().is_empty() {
        body.push_str(&format!("<p>{}</p>\n", escape_html(text.trim())));
    }
    Ok(wrap_html(title, &body))
}

fn render_generic_json_html(value: &Value, alt_url: &str) -> Result<String, String> {
    if value.is_null() {
        return Err(format!("alternate JSON at {alt_url} was null"));
    }
    let title = ["title", "headline", "name"]
        .iter()
        .find_map(|k| value.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Alternate Content");
    let mut body = format!("<h1>{}</h1>\n", escape_html(title));
    let mut wrote_body = false;
    for key in [
        "body",
        "content",
        "text",
        "description",
        "summary",
        "markdown",
    ] {
        if let Some(text) = value.get(key).and_then(Value::as_str) {
            if !text.trim().is_empty() {
                body.push_str(&format!("<p>{}</p>\n", escape_html(text.trim())));
                wrote_body = true;
            }
        }
    }
    if !wrote_body {
        let pretty = serde_json::to_string_pretty(value)
            .map_err(|e| format!("formatting JSON alternate: {e}"))?;
        body.push_str(&format!("<pre>{}</pre>\n", escape_html(&pretty)));
    }
    Ok(wrap_html(title, &body))
}

fn wrap_html(title: &str, body_inner: &str) -> String {
    format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>{}</title></head><body><article>\n{}</article></body></html>",
        escape_html(title),
        body_inner
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reddit_builtin_rewrites_json_rss_and_old_reddit() {
        let index = builtin_playbook_index();
        let pb = index
            .match_url("https://www.reddit.com/r/rust/?t=week")
            .expect("reddit playbook must match");
        assert_eq!(pb.spec.id, "reddit");
        assert_eq!(pb.spec.alternates.len(), 3);

        let json_url = rewrite_alternate_url(
            &pb.spec.alternates[0],
            "https://www.reddit.com/r/rust/?t=week",
            None,
        )
        .expect("reddit json rewrite");
        assert_eq!(json_url, "https://old.reddit.com/r/rust.json");

        let json_trailing = rewrite_alternate_url(
            &pb.spec.alternates[0],
            "https://www.reddit.com/r/rust/",
            None,
        )
        .expect("reddit json rewrite handles trailing slash");
        assert_eq!(json_trailing, "https://old.reddit.com/r/rust.json");

        // Already a JSON endpoint should not double-suffix.
        assert_eq!(
            rewrite_alternate_url(
                &pb.spec.alternates[0],
                "https://www.reddit.com/r/rust.json",
                None
            ),
            None
        );

        let rss_url = rewrite_alternate_url(
            &pb.spec.alternates[1],
            "https://www.reddit.com/r/rust/?t=week",
            None,
        )
        .expect("reddit rss rewrite");
        assert_eq!(rss_url, "https://www.reddit.com/r/rust.rss?t=week");

        // Already an RSS or JSON endpoint should not double-suffix.
        assert_eq!(
            rewrite_alternate_url(
                &pb.spec.alternates[1],
                "https://www.reddit.com/r/rust.rss",
                None
            ),
            None
        );
        assert_eq!(
            rewrite_alternate_url(
                &pb.spec.alternates[1],
                "https://www.reddit.com/r/rust.json",
                None
            ),
            None
        );

        let old_url = rewrite_alternate_url(
            &pb.spec.alternates[2],
            "https://www.reddit.com/r/rust/?t=week",
            None,
        )
        .expect("old reddit rewrite");
        assert_eq!(old_url, "https://old.reddit.com/r/rust/?t=week");

        // Already on old.reddit.com should not self-loop.
        assert_eq!(
            rewrite_alternate_url(
                &pb.spec.alternates[2],
                "https://old.reddit.com/r/rust/",
                None
            ),
            None
        );
    }

    #[test]
    fn youtube_builtin_rewrites_oembed() {
        let index = builtin_playbook_index();
        let pb = index
            .match_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ")
            .expect("youtube playbook must match");
        let oembed = rewrite_alternate_url(
            &pb.spec.alternates[0],
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            None,
        )
        .expect("youtube oembed rewrite");
        assert_eq!(
            oembed,
            "https://www.youtube.com/oembed?url=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3DdQw4w9WgXcQ&format=json"
        );

        let short_pb = index
            .match_url("https://youtu.be/dQw4w9WgXcQ")
            .expect("youtu.be playbook must match");
        let short_oembed = rewrite_alternate_url(
            &short_pb.spec.alternates[0],
            "https://youtu.be/dQw4w9WgXcQ",
            None,
        )
        .expect("youtu.be oembed rewrite");
        assert!(short_oembed
            .starts_with("https://www.youtube.com/oembed?url=https%3A%2F%2Fyoutu.be%2F"));
    }

    #[test]
    fn hacker_news_builtin_rewrites_item_and_skips_frontpage() {
        let index = builtin_playbook_index();
        let pb = index
            .match_url("https://news.ycombinator.com/item?id=42424242")
            .expect("hn playbook must match");
        let api_url = rewrite_alternate_url(
            &pb.spec.alternates[0],
            "https://news.ycombinator.com/item?id=42424242",
            None,
        )
        .expect("hn firebase rewrite");
        assert_eq!(
            api_url,
            "https://hacker-news.firebaseio.com/v0/item/42424242.json"
        );

        // Front page has no `id` query param -> must not rewrite.
        assert_eq!(
            rewrite_alternate_url(
                &pb.spec.alternates[0],
                "https://news.ycombinator.com/newest",
                None
            ),
            None
        );
    }

    #[test]
    fn amphtml_discovery_accepts_first_party_and_rejects_third_party_cache() {
        let html = r#"<!doctype html><html><head>
            <link rel="amphtml" href="/amp/story-1">
        </head><body>Blocked</body></html>"#;
        let discovered =
            discover_amphtml_url(html, "https://news.example.org/story-1").expect("amphtml url");
        assert_eq!(discovered, "https://news.example.org/amp/story-1");

        let subdomain_html = r#"<link rel="amphtml" href="https://amp.example.org/story-1">"#;
        let sub = discover_amphtml_url(subdomain_html, "https://www.example.org/story-1")
            .expect("same registrable domain");
        assert_eq!(sub, "https://amp.example.org/story-1");

        let third_party = r#"<link rel="amphtml" href="https://example-org.cdn.ampproject.org/c/s/example.org/story-1">"#;
        assert_eq!(
            discover_amphtml_url(third_party, "https://www.example.org/story-1"),
            None
        );
    }

    #[test]
    fn format_alternate_payload_normalizes_reddit_oembed_and_hn() {
        let reddit = br#"{"kind":"Listing","data":{"children":[{"data":{"title":"Rust 1.90","subreddit":"rust","author":"ferris","score":500,"selftext":"Great release notes."}}]}}"#;
        let (bytes, headers) = format_alternate_payload(
            AlternateFormat::Json,
            reddit,
            &[],
            "https://www.reddit.com/r/rust.json",
            "reddit_json",
        )
        .expect("reddit format");
        let html = String::from_utf8(bytes).unwrap();
        assert!(html.contains("<title>r/rust</title>"));
        assert!(html.contains("Rust 1.90"));
        assert!(html.contains("Great release notes."));
        assert_eq!(headers[0].0, "content-type");

        let oembed = br#"{"title":"Rust Async Deep Dive","author_name":"Jon Gjengset","provider_name":"YouTube","type":"video"}"#;
        let (bytes, _) = format_alternate_payload(
            AlternateFormat::Oembed,
            oembed,
            &[],
            "https://www.youtube.com/oembed?url=x",
            "youtube_oembed",
        )
        .expect("oembed format");
        let html = String::from_utf8(bytes).unwrap();
        assert!(html.contains("<title>Rust Async Deep Dive</title>"));
        assert!(html.contains("Jon Gjengset"));

        let hn = br#"{"id":12345,"type":"story","by":"pg","score":99,"descendants":42,"title":"Show HN: RustScrapling","text":"Fast Rust fetcher."}"#;
        let (bytes, _) = format_alternate_payload(
            AlternateFormat::Json,
            hn,
            &[],
            "https://hacker-news.firebaseio.com/v0/item/12345.json",
            "hn_firebase",
        )
        .expect("hn format");
        let html = String::from_utf8(bytes).unwrap();
        assert!(html.contains("Show HN: RustScrapling"));
        assert!(html.contains("Fast Rust fetcher."));
    }

    #[test]
    fn format_alternate_payload_normalizes_rss_and_cdata_feeds() {
        let atom = br#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>r/rust: Rust programming</title>
  <entry>
    <title>Async Rust &amp; Tokio 2026</title>
    <content type="html">&lt;p&gt;Zero-cost abstractions for fast networking.&lt;/p&gt;</content>
  </entry>
</feed>"#;
        let (bytes, headers) = format_alternate_payload(
            AlternateFormat::Rss,
            atom,
            &[],
            "https://www.reddit.com/r/rust.rss",
            "reddit_rss",
        )
        .expect("atom rss format");
        let html = String::from_utf8(bytes).unwrap();
        assert!(html.contains("<title>r/rust: Rust programming</title>"));
        assert!(html.contains("Async Rust &amp; Tokio 2026"));
        assert!(html.contains("Zero-cost abstractions for fast networking."));
        assert_eq!(headers[0].0, "content-type");

        let rss_cdata = br#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel>
  <title><![CDATA[Rust & Systems]]></title>
  <item>
    <title><![CDATA[Fast Path Optimization]]></title>
    <description><![CDATA[<p>Skips heavy browser stalls completely.</p>]]></description>
  </item>
</channel></rss>"#;
        let (bytes, _) = format_alternate_payload(
            AlternateFormat::Rss,
            rss_cdata,
            &[],
            "https://example.test/feed.rss",
            "feed_rss",
        )
        .expect("cdata rss format");
        let html = String::from_utf8(bytes).unwrap();
        assert!(html.contains("<title>Rust &amp; Systems</title>"));
        assert!(html.contains("Fast Path Optimization"));
        assert!(html.contains("Skips heavy browser stalls completely."));

        assert!(format_alternate_payload(
            AlternateFormat::Rss,
            b"<html><body>not a feed</body></html>",
            &[],
            "https://www.reddit.com/r/rust.rss",
            "reddit_rss",
        )
        .is_err());
    }
}
