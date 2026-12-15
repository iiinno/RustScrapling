//! Playbook alternate endpoints: declarative URL rewrites, first-party
//! `<link rel="amphtml">` discovery, JSON/oEmbed payload normalization, and
//! source provenance metadata (Issue #132).

use crate::limitbreak::{CompiledPlaybook, PlaybookIndex};
use crate::plugins::PlaybookSpec;
use crate::util::escape_html;
use crate::{FetchError, FetchErrorKind};
use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use rustscrapling_select::css::css;
use rustscrapling_select::Selection;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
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
    let a = origin_host.trim().trim_end_matches('.');
    let b = candidate_host.trim().trim_end_matches('.');
    if a.eq_ignore_ascii_case(b) {
        return true;
    }
    if a.parse::<std::net::IpAddr>().is_ok() || b.parse::<std::net::IpAddr>().is_ok() {
        return false;
    }
    registrable_suffix(a).eq_ignore_ascii_case(registrable_suffix(b))
}

fn registrable_suffix(host: &str) -> &str {
    let mut riter = host.rsplit('.');
    let Some(last) = riter.next() else {
        return host;
    };
    let Some(second_last) = riter.next() else {
        return host;
    };
    let Some(third_last) = riter.next() else {
        return host;
    };
    let two_part_tld = last.len() == 2
        && (second_last.eq_ignore_ascii_case("co")
            || second_last.eq_ignore_ascii_case("ne")
            || second_last.eq_ignore_ascii_case("or")
            || second_last.eq_ignore_ascii_case("go")
            || second_last.eq_ignore_ascii_case("ac")
            || second_last.eq_ignore_ascii_case("com")
            || second_last.eq_ignore_ascii_case("net")
            || second_last.eq_ignore_ascii_case("org")
            || second_last.eq_ignore_ascii_case("gov")
            || second_last.eq_ignore_ascii_case("edu"));
    let suffix_len = if two_part_tld {
        third_last.len() + 1 + second_last.len() + 1 + last.len()
    } else {
        second_last.len() + 1 + last.len()
    };
    &host[host.len() - suffix_len..]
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

// ============================================================================
// Zero-Browser Auto-API Learning: CDP Network-to-HTTP Playbook Synthesizer
// ============================================================================

const MIN_SYNTHESIS_CONFIDENCE: f64 = 0.25;
const MAX_SYNTHESIS_JSON_NODES: usize = 2048;

fn default_get_method() -> String {
    "GET".to_owned()
}

fn default_ok_status() -> u16 {
    200
}

/// A read-only structured API endpoint observed during a browser visit.
///
/// Field names intentionally mirror `rustscrapling_browser::network::CapturedApiEndpoint`
/// so candidates captured by the browser tier deserialize directly with zero glue.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ApiEndpointCandidate {
    pub url: String,
    #[serde(default = "default_get_method")]
    pub method: String,
    #[serde(default = "default_ok_status")]
    pub status: u16,
    pub content_type: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub safe_headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_body: Option<String>,
    pub body_size: usize,
    #[serde(default)]
    pub json_richness_score: f64,
    #[serde(default)]
    pub field_count: usize,
    #[serde(default)]
    pub text_bytes: usize,
    /// Optional raw/sanitized payload body; when `json_richness_score == 0.0`,
    /// the synthesizer computes richness, field diversity, and text density directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_body: Option<String>,
}

impl ApiEndpointCandidate {
    /// Construct a `GET` JSON candidate directly from a URL and response body.
    pub fn from_json_sample(url: impl Into<String>, body: impl Into<String>) -> Self {
        let body = body.into();
        let body_size = body.len();
        let (score, field_count, text_bytes) = score_candidate_payload(&body, "application/json");
        Self {
            url: url.into(),
            method: "GET".to_owned(),
            status: 200,
            content_type: "application/json".to_owned(),
            safe_headers: BTreeMap::new(),
            request_body: None,
            body_size,
            json_richness_score: score,
            field_count,
            text_bytes,
            sample_body: Some(body),
        }
    }
}

/// Detailed ranking entry produced by [`rank_api_candidates`].
#[derive(Debug, Clone, PartialEq)]
pub struct RankedApiCandidate {
    pub index: usize,
    pub score: f64,
    pub richness_score: f64,
    pub alignment_score: f64,
    pub payload_quality: f64,
    pub param_count: usize,
    pub page_path_pattern: String,
    pub api_url_template: String,
    pub request_body_template: Option<String>,
}

/// Serializable HTTP playbook synthesized from passive browser API observation.
///
/// Future visits to matching pages on the same domain can call
/// [`resolve_playbook_url`] (and [`resolve_playbook_request_body`] for read-only
/// GraphQL `POST` playbooks) to fetch structured data directly on Tier 1 HTTP
/// without launching a browser.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LearnedHttpPlaybook {
    /// Stable identifier (e.g. `"learned_example_com_posts"`).
    pub id: String,
    /// Host or wildcard domain pattern (compatible with [`PlaybookSpec::domain_pattern`]).
    pub domain_pattern: String,
    /// Parameterized page path pattern (e.g. `"/posts/{1}"`, `"/users/{1}/posts/{2}"`).
    pub page_path_pattern: String,
    /// Parameterized API URL template (e.g. `"https://example.com/api/v1/posts/{1}"`).
    pub api_url_template: String,
    /// Read-only HTTP method (`"GET"` or safe GraphQL `"POST"`).
    pub method: String,
    /// Wire format compatible with [`AlternateFormat`] (`Json` or `Rss`).
    pub format: AlternateFormat,
    /// Allow-listed, credential-stripped replay headers.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub safe_headers: BTreeMap<String, String>,
    /// Optional parameterized request body template for read-only GraphQL `POST`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_body_template: Option<String>,
    /// Composite synthesis confidence in `0.0..=1.0`.
    pub confidence: f64,
    /// Structured content richness score of the winning candidate (`0.0..=1.0`).
    pub richness_score: f64,
    /// Path/query alignment score with the observed `page_url` (`0.0..=1.0`).
    pub alignment_score: f64,
    /// Number of dynamic parameters extracted (`{1}`, `{2}`, `{query:...}`).
    pub param_count: usize,
    /// Normalized page URL from which this playbook was learned.
    pub source_page_url: String,
    /// Normalized API URL observed during learning.
    pub source_api_url: String,
}

impl LearnedHttpPlaybook {
    /// Convert this learned playbook into an [`AlternateRule`] compatible with
    /// the existing declarative playbook engine.
    pub fn to_alternate_rule(&self) -> AlternateRule {
        AlternateRule {
            id: self.id.clone(),
            rewrite: self.api_url_template.clone(),
            format: self.format,
            when: AlternateTrigger::Always,
        }
    }

    /// Convert this learned playbook into a [`PlaybookSpec`] ready for
    /// [`PlaybookIndex`].
    pub fn to_playbook_spec(&self) -> PlaybookSpec {
        PlaybookSpec {
            contract_version: crate::plugins::PLUGIN_CONTRACT_VERSION,
            id: self.id.clone(),
            domain_pattern: self.domain_pattern.clone(),
            preferred_tier: Some("http".to_owned()),
            wait_selector: None,
            headers: self.safe_headers.clone(),
            extract_selectors: BTreeMap::new(),
            alternates: vec![self.to_alternate_rule()],
            consent_selectors: Vec::new(),
            expand_selectors: Vec::new(),
            scroll: None,
            auth: None,
        }
    }
}

/// Fast zero-allocation ASCII host slice extractor for clean HTTP(S) URLs.
/// Returns `None` for non-HTTP(S), IPv6 (`[...]`), userinfo (`@`), or non-ASCII
/// authorities so callers can fall back to `url::Url::parse`.
#[inline]
pub fn extract_ascii_host_slice(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    let after_scheme = if bytes.len() >= 8 && bytes[..8].eq_ignore_ascii_case(b"https://") {
        &trimmed[8..]
    } else if bytes.len() >= 7 && bytes[..7].eq_ignore_ascii_case(b"http://") {
        &trimmed[7..]
    } else {
        return None;
    };
    let auth_end = after_scheme
        .as_bytes()
        .iter()
        .position(|&b| matches!(b, b'/' | b'?' | b'#'))
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..auth_end];
    if authority.is_empty() {
        return None;
    }
    let mut colon_pos = None;
    for (i, &b) in authority.as_bytes().iter().enumerate() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' => {}
            b':' if colon_pos.is_none() => colon_pos = Some(i),
            _ => return None,
        }
    }
    let host = match colon_pos {
        Some(pos) => {
            let port_str = &authority[pos + 1..];
            if port_str.is_empty() || port_str.parse::<u16>().is_err() {
                return None;
            }
            &authority[..pos]
        }
        None => authority,
    };
    if host.is_empty() {
        None
    } else {
        Some(host)
    }
}

/// Rung 0 fast-path URL lookup against a [`PlaybookIndex`].
///
/// Extracts the host slice with zero heap allocations for clean ASCII HTTP(S)
/// URLs and dispatches directly to [`PlaybookIndex::match_host`], falling back
/// to [`PlaybookIndex::match_url`] only for exotic/non-ASCII URLs.
#[inline]
pub fn match_playbook_url_fast<'a>(
    index: &'a PlaybookIndex,
    url: &str,
) -> Option<&'a CompiledPlaybook> {
    if index.is_empty() {
        return None;
    }
    if let Some(host) = extract_ascii_host_slice(url) {
        return index.match_host(host);
    }
    index.match_url(url)
}

#[derive(Debug, Clone)]
enum PathPatternSegment {
    Literal(String),
    Capture(usize),
}

#[derive(Debug, Clone)]
struct CompiledLearnedPlaybook {
    playbook: LearnedHttpPlaybook,
    segments: Vec<PathPatternSegment>,
    /// Pre-lowercased first literal segment for O(1) prefix rejection.
    first_literal: Option<(usize, String)>,
}

impl CompiledLearnedPlaybook {
    fn compile(playbook: LearnedHttpPlaybook) -> Self {
        let mut segments = Vec::new();
        let mut first_literal = None;
        for seg in playbook
            .page_path_pattern
            .split('/')
            .filter(|s| !s.is_empty())
        {
            if let Some(inner) = seg.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                if let Ok(idx) = inner.parse::<usize>() {
                    segments.push(PathPatternSegment::Capture(idx));
                    continue;
                }
            }
            let pos = segments.len();
            let low = seg.to_ascii_lowercase();
            if first_literal.is_none() {
                first_literal = Some((pos, low.clone()));
            }
            segments.push(PathPatternSegment::Literal(low));
        }
        Self {
            playbook,
            segments,
            first_literal,
        }
    }

    #[inline]
    fn match_and_capture<'a>(&self, path: &'a str, captures: &mut [Option<&'a str>; 8]) -> bool {
        let mut seg_idx = 0usize;
        for actual in path.split('/').filter(|s| !s.is_empty()) {
            let Some(pat) = self.segments.get(seg_idx) else {
                return false;
            };
            match pat {
                PathPatternSegment::Literal(lit) => {
                    if !actual.eq_ignore_ascii_case(lit) {
                        return false;
                    }
                }
                PathPatternSegment::Capture(cap_idx) => {
                    if *cap_idx == 0 || *cap_idx > captures.len() || !is_safe_path_capture(actual) {
                        return false;
                    }
                    captures[*cap_idx - 1] = Some(actual);
                }
            }
            seg_idx += 1;
        }
        seg_idx == self.segments.len()
    }
}

/// Rung 0 pre-indexed lookup table for [`LearnedHttpPlaybook`] replay.
///
/// Indexes playbooks by normalized bare host (and wildcard domain suffix) plus
/// pre-compiled path segment patterns with first-literal fast-path rejection,
/// enabling sub-microsecond, zero-allocation host/pattern matching and direct
/// Tier 1 HTTP API URL replay.
#[derive(Debug, Clone, Default)]
pub struct LearnedPlaybookIndex {
    entries: Vec<CompiledLearnedPlaybook>,
    /// Lowercase bare host (without `www.` or `*.`) -> entry indices.
    by_host: HashMap<String, Vec<usize>>,
    /// Wildcard suffix domain (without `*.`) -> entry indices.
    by_suffix: HashMap<String, Vec<usize>>,
}

impl LearnedPlaybookIndex {
    pub fn build(playbooks: Vec<LearnedHttpPlaybook>) -> Self {
        let mut index = Self::default();
        index.entries.reserve(playbooks.len());
        for pb in playbooks {
            index.insert(pb);
        }
        index
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn insert(&mut self, playbook: LearnedHttpPlaybook) {
        let pat_trimmed = playbook.domain_pattern.trim().trim_end_matches('.');
        let is_wildcard = pat_trimmed.starts_with("*.");
        let bare = pat_trimmed
            .strip_prefix("*.")
            .or_else(|| strip_prefix_ignore_ascii_case(pat_trimmed, "www."))
            .unwrap_or(pat_trimmed)
            .to_ascii_lowercase();
        let pos = self.entries.len();
        self.entries
            .push(CompiledLearnedPlaybook::compile(playbook));
        if bare.is_empty() {
            return;
        }
        if is_wildcard {
            self.by_suffix.entry(bare).or_default().push(pos);
        } else {
            self.by_host.entry(bare.clone()).or_default().push(pos);
            // Also allow subdomain matching consistent with `host_matches_domain_pattern`.
            self.by_suffix.entry(bare).or_default().push(pos);
        }
    }

    fn lookup_candidates<'a, F>(&'a self, host: &str, mut visit: F) -> Option<usize>
    where
        F: FnMut(&'a CompiledLearnedPlaybook) -> bool,
    {
        let trimmed = host.trim().trim_end_matches('.');
        if trimmed.is_empty() {
            return None;
        }
        let bare_slice = strip_prefix_ignore_ascii_case(trimmed, "www.").unwrap_or(trimmed);
        let normalized: std::borrow::Cow<'_, str> =
            if bare_slice.bytes().any(|b| b.is_ascii_uppercase()) {
                std::borrow::Cow::Owned(bare_slice.to_ascii_lowercase())
            } else {
                std::borrow::Cow::Borrowed(bare_slice)
            };
        let key = normalized.as_ref();

        if let Some(ids) = self.by_host.get(key) {
            for &id in ids {
                if visit(&self.entries[id]) {
                    return Some(id);
                }
            }
        }
        if !self.by_suffix.is_empty() {
            for (dot, _) in key.match_indices('.') {
                let parent = &key[dot + 1..];
                if let Some(ids) = self.by_suffix.get(parent) {
                    for &id in ids {
                        if visit(&self.entries[id]) {
                            return Some(id);
                        }
                    }
                }
            }
        }
        None
    }

    /// Match `target_page_url` against the pre-indexed learned playbooks in O(1)
    /// host lookup + O(segments) zero-allocation pattern check.
    pub fn match_url(&self, target_page_url: &str) -> Option<&LearnedHttpPlaybook> {
        if self.entries.is_empty() {
            return None;
        }
        if let Some(parts) = split_fast_http_url(target_page_url) {
            let mut captures = [None; 8];
            let id = self.lookup_candidates(parts.host, |entry| {
                if let Some((pos, ref lit)) = entry.first_literal {
                    let actual = parts.path.split('/').filter(|s| !s.is_empty()).nth(pos);
                    if !actual.is_some_and(|s| s.eq_ignore_ascii_case(lit)) {
                        return false;
                    }
                }
                captures = [None; 8];
                entry.match_and_capture(parts.path, &mut captures)
            })?;
            return Some(&self.entries[id].playbook);
        }

        let target = Url::parse(target_page_url).ok()?;
        if !matches!(target.scheme(), "http" | "https") {
            return None;
        }
        let host = target.host_str()?;
        let path = target.path();
        let mut captures = [None; 8];
        let id = self.lookup_candidates(host, |entry| {
            captures = [None; 8];
            entry.match_and_capture(path, &mut captures)
        })?;
        Some(&self.entries[id].playbook)
    }

    /// Match `target_page_url` and immediately resolve the direct Tier 1 HTTP API
    /// URL in a single zero-parse fast pass.
    pub fn resolve_url(&self, target_page_url: &str) -> Option<(&LearnedHttpPlaybook, String)> {
        if self.entries.is_empty() {
            return None;
        }
        if let Some(parts) = split_fast_http_url(target_page_url) {
            let mut matched_captures = [None; 8];
            let id = self.lookup_candidates(parts.host, |entry| {
                if let Some((pos, ref lit)) = entry.first_literal {
                    let actual = parts.path.split('/').filter(|s| !s.is_empty()).nth(pos);
                    if !actual.is_some_and(|s| s.eq_ignore_ascii_case(lit)) {
                        return false;
                    }
                }
                let mut caps = [None; 8];
                if entry.match_and_capture(parts.path, &mut caps) {
                    matched_captures = caps;
                    true
                } else {
                    false
                }
            })?;
            let pb = &self.entries[id].playbook;
            let resolved = resolve_from_fast_parts(pb, target_page_url, &parts, &matched_captures)?;
            return Some((pb, resolved));
        }

        let pb = self.match_url(target_page_url)?;
        let resolved = resolve_playbook_url(pb, target_page_url)?;
        Some((pb, resolved))
    }

    /// Match `target_page_url` and resolve its optional GraphQL `POST` request body.
    pub fn resolve_request_body(
        &self,
        target_page_url: &str,
    ) -> Option<(&LearnedHttpPlaybook, String)> {
        let pb = self.match_url(target_page_url)?;
        let body = resolve_playbook_request_body(pb, target_page_url)?;
        Some((pb, body))
    }
}

/// Rank all eligible API candidates for `page_url` by structured content
/// richness, URL path/query alignment, and payload-to-noise ratio (highest first).
pub fn rank_api_candidates(
    page_url: &str,
    candidates: &[ApiEndpointCandidate],
) -> Vec<RankedApiCandidate> {
    let Ok(page) = Url::parse(page_url) else {
        return Vec::new();
    };
    if !matches!(page.scheme(), "http" | "https") || page.host_str().is_none() {
        return Vec::new();
    }

    let mut ranked = Vec::new();
    for (index, cand) in candidates.iter().enumerate() {
        let Some(api) = parse_eligible_candidate_url(&page, cand) else {
            continue;
        };

        let (richness, field_count, text_bytes) = effective_candidate_richness(cand);
        if richness <= 0.0 {
            continue;
        }

        let param_result = parameterize_api_template(&page, &api, cand.request_body.as_deref());
        let alignment =
            compute_url_alignment(&page, &api, param_result.param_count, cand.method == "POST");
        let payload_quality = compute_payload_quality(cand.body_size, text_bytes, field_count);

        let score = (0.50 * richness + 0.35 * alignment + 0.15 * payload_quality).clamp(0.0, 1.0);
        ranked.push(RankedApiCandidate {
            index,
            score,
            richness_score: richness,
            alignment_score: alignment,
            payload_quality,
            param_count: param_result.param_count,
            page_path_pattern: param_result.page_path_pattern,
            api_url_template: param_result.api_url_template,
            request_body_template: param_result.request_body_template,
        });
    }

    ranked.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                b.alignment_score
                    .partial_cmp(&a.alignment_score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| {
                b.richness_score
                    .partial_cmp(&a.richness_score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| b.param_count.cmp(&a.param_count))
            .then_with(|| {
                candidates[b.index]
                    .body_size
                    .cmp(&candidates[a.index].body_size)
            })
            .then_with(|| candidates[a.index].url.cmp(&candidates[b.index].url))
    });
    ranked
}

/// Synthesize a reusable, credential-safe [`LearnedHttpPlaybook`] from a
/// browser navigation URL and the passive API candidates observed during that visit.
///
/// Returns `None` when no candidate passes the minimum quality and safety bar.
pub fn synthesize_http_playbook(
    page_url: &str,
    candidates: &[ApiEndpointCandidate],
) -> Option<LearnedHttpPlaybook> {
    let page = Url::parse(page_url).ok()?;
    let page_host = page.host_str()?;
    let ranked = rank_api_candidates(page_url, candidates);
    let best = ranked.into_iter().next()?;
    if best.score < MIN_SYNTHESIS_CONFIDENCE {
        return None;
    }

    let winner = &candidates[best.index];
    let domain_pattern = normalize_domain_pattern(page_host);
    let id = build_learned_playbook_id(&domain_pattern, &best.page_path_pattern);
    let format = detect_alternate_format(&winner.content_type);
    let safe_headers = sanitize_playbook_headers(&winner.safe_headers);

    let mut clean_page = page.clone();
    clean_page.set_fragment(None);
    let mut clean_api = Url::parse(&winner.url).ok()?;
    clean_api.set_fragment(None);

    Some(LearnedHttpPlaybook {
        id,
        domain_pattern,
        page_path_pattern: best.page_path_pattern,
        api_url_template: best.api_url_template,
        method: winner.method.trim().to_ascii_uppercase(),
        format,
        safe_headers,
        request_body_template: best.request_body_template,
        confidence: best.score,
        richness_score: best.richness_score,
        alignment_score: best.alignment_score,
        param_count: best.param_count,
        source_page_url: clean_page.to_string(),
        source_api_url: clean_api.to_string(),
    })
}

/// Resolve a synthesized [`LearnedHttpPlaybook`] against a new `target_page_url`
/// to produce the direct Tier 1 HTTP API URL.
///
/// Returns `None` if the host does not match, the path pattern does not match,
/// a required dynamic parameter is missing or unsafe, or the resolved URL is
/// invalid / self-looping.
pub fn resolve_playbook_url(
    playbook: &LearnedHttpPlaybook,
    target_page_url: &str,
) -> Option<String> {
    if let Some(parts) = split_fast_http_url(target_page_url) {
        if !host_matches_domain_pattern(parts.host, &playbook.domain_pattern) {
            return None;
        }
        let mut captures = [None; 8];
        if !extract_fast_path_captures(&playbook.page_path_pattern, parts.path, &mut captures) {
            return None;
        }
        return resolve_from_fast_parts(playbook, target_page_url, &parts, &captures);
    }

    let (target, captures) = extract_playbook_captures(playbook, target_page_url)?;
    let resolved = substitute_template(&playbook.api_url_template, &target, &captures, false)?;
    let validated = Url::parse(&resolved).ok()?;
    if !matches!(validated.scheme(), "http" | "https") {
        return None;
    }
    let normalized = validated.to_string();
    let mut clean_target = target;
    clean_target.set_fragment(None);
    if normalized == target_page_url || normalized == clean_target.as_str() {
        return None;
    }
    Some(normalized)
}

/// Resolve a synthesized playbook's optional `request_body_template` (for
/// read-only GraphQL `POST` endpoints) against `target_page_url`, safely
/// JSON-escaping substituted capture values.
pub fn resolve_playbook_request_body(
    playbook: &LearnedHttpPlaybook,
    target_page_url: &str,
) -> Option<String> {
    let body_template = playbook.request_body_template.as_deref()?;
    let (target, captures) = extract_playbook_captures(playbook, target_page_url)?;
    substitute_template(body_template, &target, &captures, true)
}

#[inline]
fn contains_ascii_ignore_case(haystack: &str, needle_lower: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() {
        return true;
    }
    if n.len() > h.len() {
        return false;
    }
    let first = n[0];
    let first_upper = first.to_ascii_uppercase();
    let last_idx = n.len() - 1;
    let last = n[last_idx];
    for i in 0..=(h.len() - n.len()) {
        let b = h[i];
        if (b == first || b == first_upper)
            && h[i + last_idx].to_ascii_lowercase() == last
            && h[i..i + n.len()].eq_ignore_ascii_case(n)
        {
            return true;
        }
    }
    false
}

#[inline]
fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len()
        && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
    {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

#[inline]
fn ends_with_ignore_ascii_case(s: &str, suffix: &str) -> bool {
    s.len() >= suffix.len()
        && s.as_bytes()[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
}

/// Defensively strip sensitive/credential headers before persisting a playbook.
pub fn sanitize_playbook_headers(headers: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    const ALLOWED: &[&str] = &[
        "accept",
        "accept-language",
        "content-type",
        "origin",
        "referer",
        "user-agent",
        "x-requested-with",
    ];
    const SENSITIVE_FRAGMENTS: &[&str] = &[
        "auth",
        "cookie",
        "token",
        "secret",
        "apikey",
        "api-key",
        "api_key",
        "csrf",
        "xsrf",
        "session",
        "passwd",
        "password",
        "credential",
        "signature",
    ];
    const VALUE_MARKERS: &[&str] = &[
        "bearer ",
        "basic ",
        "authorization:",
        "set-cookie",
        "password",
        "token=",
        "api_key=",
        "apikey=",
        "secret=",
        "session=",
    ];
    headers
        .iter()
        .filter_map(|(k, v)| {
            if v.len() > 256 {
                return None;
            }
            if SENSITIVE_FRAGMENTS
                .iter()
                .any(|f| contains_ascii_ignore_case(k, f))
            {
                return None;
            }
            let ok = ALLOWED.iter().any(|a| k.eq_ignore_ascii_case(a))
                || strip_prefix_ignore_ascii_case(k, "sec-ch-ua").is_some()
                || strip_prefix_ignore_ascii_case(k, "sec-fetch-").is_some()
                || k.eq_ignore_ascii_case("sec-gpc");
            if !ok {
                return None;
            }
            let clean_val = if k.eq_ignore_ascii_case("referer") {
                if let Some(clean_ref) = strip_referer_fast(v) {
                    clean_ref
                } else {
                    Url::parse(v)
                        .ok()
                        .filter(|u| matches!(u.scheme(), "http" | "https"))
                        .map(|mut u| {
                            let _ = u.set_username("");
                            let _ = u.set_password(None);
                            u.set_query(None);
                            u.set_fragment(None);
                            u.to_string()
                        })?
                }
            } else {
                if VALUE_MARKERS
                    .iter()
                    .any(|m| contains_ascii_ignore_case(v, m))
                {
                    return None;
                }
                v.clone()
            };
            Some((k.to_ascii_lowercase(), clean_val))
        })
        .collect()
}

/// Fast zero-`Url::parse` Referer redactor for clean HTTP(S) URLs without userinfo.
#[inline]
fn strip_referer_fast(v: &str) -> Option<String> {
    let trimmed = v.trim();
    let parts = split_fast_http_url(trimmed)?;
    let mut out =
        String::with_capacity(parts.scheme.len() + 3 + parts.host.len() + parts.path.len() + 8);
    out.push_str(parts.scheme);
    out.push_str("://");
    for b in parts.host.bytes() {
        out.push(b.to_ascii_lowercase() as char);
    }
    if let Some(port) = parts.port {
        let is_default =
            (parts.scheme == "https" && port == "443") || (parts.scheme == "http" && port == "80");
        if !is_default {
            out.push(':');
            out.push_str(port);
        }
    }
    if parts.path.is_empty() {
        out.push('/');
    } else {
        out.push_str(parts.path);
    }
    Some(out)
}

fn parse_eligible_candidate_url(page: &Url, cand: &ApiEndpointCandidate) -> Option<Url> {
    if !(200..=299).contains(&cand.status) || matches!(cand.status, 204 | 205) {
        return None;
    }
    if cand.body_size < 16 && cand.json_richness_score <= 0.0 {
        return None;
    }
    let method = cand.method.trim();
    if !method.eq_ignore_ascii_case("GET") {
        if !method.eq_ignore_ascii_case("POST") {
            return None;
        }
        let is_gql = contains_ascii_ignore_case(&cand.url, "/graphql")
            || contains_ascii_ignore_case(&cand.url, "/gql");
        if !is_gql {
            return None;
        }
        if let Some(body) = cand.request_body.as_deref() {
            if contains_ascii_ignore_case(body, "mutation")
                || contains_ascii_ignore_case(body, "subscription")
            {
                return None;
            }
        }
    }

    let mime = cand.content_type.split(';').next().unwrap_or("").trim();
    let supported_mime = ends_with_ignore_ascii_case(mime, "+json")
        || ends_with_ignore_ascii_case(mime, "+xml")
        || mime.eq_ignore_ascii_case("application/json")
        || mime.eq_ignore_ascii_case("text/json")
        || mime.eq_ignore_ascii_case("application/x-ndjson")
        || mime.eq_ignore_ascii_case("application/ndjson")
        || mime.eq_ignore_ascii_case("application/jsonl")
        || mime.eq_ignore_ascii_case("application/jsonlines")
        || mime.eq_ignore_ascii_case("application/xml")
        || mime.eq_ignore_ascii_case("text/xml");
    if !supported_mime {
        return None;
    }

    // Fast pre-filter before `Url::parse`: reject obvious noise hosts/paths cheaply.
    if is_noise_api_url_str(&cand.url) {
        return None;
    }

    let api = Url::parse(&cand.url).ok()?;
    if !matches!(api.scheme(), "http" | "https") || api.host_str().is_none() {
        return None;
    }
    if api.as_str() == page.as_str() || is_noise_api_url(&api) {
        return None;
    }
    Some(api)
}

const NOISE_HOSTS: &[&str] = &[
    "google-analytics",
    "googletagmanager",
    "googlesyndication",
    "doubleclick",
    "analytics",
    "telemetry",
    "metrics",
    "beacon",
    "sentry.io",
    "datadoghq",
    "segment.io",
    "segment.com",
    "mixpanel",
    "amplitude.com",
    "hotjar",
    "clarity.ms",
    "adservice",
    "pagead",
];

const NOISE_PATHS: &[&str] = &[
    "/collect",
    "/beacon",
    "/telemetry",
    "/analytics",
    "/metrics",
    "/pixel",
    "/track",
    "/tracking",
    "/events",
    "/log",
    "/logs",
    "/sentry",
    "/heartbeat",
    "/ping",
    "/health",
    "/manifest.json",
    "/auth/",
    "/oauth",
    "/token",
    "/login",
    "/signin",
    "/logout",
    "/password",
    "/session",
];

const BINARY_EXTS: &[&str] = &[
    ".png", ".jpg", ".jpeg", ".gif", ".webp", ".svg", ".ico", ".woff", ".woff2", ".ttf", ".css",
    ".js", ".mjs", ".map", ".mp4", ".webm", ".mp3", ".pdf", ".zip", ".wasm",
];

fn is_noise_api_url_str(raw: &str) -> bool {
    let Some(parts) = split_fast_http_url(raw) else {
        return false;
    };
    if NOISE_HOSTS
        .iter()
        .any(|h| contains_ascii_ignore_case(parts.host, h))
    {
        return true;
    }
    if NOISE_PATHS
        .iter()
        .any(|p| contains_ascii_ignore_case(parts.path, p))
    {
        return true;
    }
    BINARY_EXTS
        .iter()
        .any(|ext| ends_with_ignore_ascii_case(parts.path, ext))
}

fn is_noise_api_url(url: &Url) -> bool {
    let host = url.host_str().unwrap_or("");
    if NOISE_HOSTS
        .iter()
        .any(|h| contains_ascii_ignore_case(host, h))
    {
        return true;
    }
    let path = url.path();
    if NOISE_PATHS
        .iter()
        .any(|p| contains_ascii_ignore_case(path, p))
    {
        return true;
    }
    BINARY_EXTS
        .iter()
        .any(|ext| ends_with_ignore_ascii_case(path, ext))
}

fn effective_candidate_richness(cand: &ApiEndpointCandidate) -> (f64, usize, usize) {
    if cand.json_richness_score > 0.0 {
        let base = cand.json_richness_score.clamp(0.0, 1.0);
        let diversity = (cand.field_count as f64 / 12.0).min(1.0);
        let density = if cand.body_size > 0 && cand.text_bytes > 0 {
            (cand.text_bytes as f64 / cand.body_size as f64).min(1.0)
        } else {
            base
        };
        let blended = (0.65 * base + 0.20 * diversity + 0.15 * density).clamp(0.0, 1.0);
        return (blended, cand.field_count, cand.text_bytes);
    }
    if let Some(sample) = cand.sample_body.as_deref() {
        return score_candidate_payload(sample, &cand.content_type);
    }
    (0.0, cand.field_count, cand.text_bytes)
}

fn score_candidate_payload(body: &str, content_type: &str) -> (f64, usize, usize) {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return (0.0, 0, 0);
    }
    let mime = content_type.to_ascii_lowercase();
    if mime.contains("xml") || mime.contains("rss") || mime.contains("atom") {
        let lower = trimmed.to_ascii_lowercase();
        let mut tag_hits = 0usize;
        for tag in [
            "<item",
            "<entry",
            "<title",
            "<description",
            "<content",
            "<summary",
            "<link",
        ] {
            if lower.contains(tag) {
                tag_hits += 1;
            }
        }
        let mut in_tag = false;
        let mut text_bytes = 0usize;
        for &b in trimmed.as_bytes() {
            match b {
                b'<' => in_tag = true,
                b'>' => in_tag = false,
                _ if !in_tag && !b.is_ascii_whitespace() => text_bytes += 1,
                _ => {}
            }
        }
        if tag_hits == 0 || text_bytes < 16 {
            return (0.0, tag_hits, text_bytes);
        }
        let density = (text_bytes as f64 / trimmed.len().max(1) as f64).min(1.0);
        let tag_score = (tag_hits as f64 / 5.0).min(1.0);
        return (
            (0.55 * tag_score + 0.45 * density).clamp(0.0, 1.0),
            tag_hits,
            text_bytes,
        );
    }

    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
        return (0.0, 0, 0);
    };

    #[derive(Default)]
    struct PayloadWalkStats {
        nodes: usize,
        unique_keys: HashSet<String>,
        text_bytes: usize,
        prose_strings: usize,
        content_hits: usize,
        noise_hits: usize,
        array_items: usize,
    }

    fn walk(v: &Value, stats: &mut PayloadWalkStats) {
        if stats.nodes >= MAX_SYNTHESIS_JSON_NODES {
            return;
        }
        stats.nodes += 1;
        match v {
            Value::Object(map) => {
                for (k, child) in map {
                    if stats.nodes >= MAX_SYNTHESIS_JSON_NODES {
                        break;
                    }
                    if stats.unique_keys.len() < 128 && stats.unique_keys.insert(k.clone()) {
                        let lk = k.to_ascii_lowercase();
                        if matches!(
                            lk.as_str(),
                            "title"
                                | "headline"
                                | "body"
                                | "content"
                                | "text"
                                | "description"
                                | "summary"
                                | "article"
                                | "articles"
                                | "post"
                                | "posts"
                                | "item"
                                | "items"
                                | "entry"
                                | "entries"
                                | "results"
                                | "records"
                                | "products"
                                | "comments"
                                | "author"
                                | "markdown"
                        ) {
                            stats.content_hits += 1;
                        } else if matches!(
                            lk.as_str(),
                            "error"
                                | "errors"
                                | "ping"
                                | "pong"
                                | "telemetry"
                                | "analytics"
                                | "experiments"
                                | "feature_flags"
                                | "pixel"
                                | "beacon"
                        ) {
                            stats.noise_hits += 1;
                        }
                    }
                    walk(child, stats);
                }
            }
            Value::Array(arr) => {
                stats.array_items = stats.array_items.saturating_add(arr.len());
                for item in arr.iter().take(64) {
                    if stats.nodes >= MAX_SYNTHESIS_JSON_NODES {
                        break;
                    }
                    walk(item, stats);
                }
            }
            Value::String(s) => {
                let t = s.trim();
                if t.len() >= 4 && !t.starts_with("http://") && !t.starts_with("https://") {
                    stats.text_bytes = stats.text_bytes.saturating_add(t.len());
                    if t.len() >= 24 && t.contains(' ') {
                        stats.prose_strings += 1;
                    }
                }
            }
            _ => {}
        }
    }

    let mut stats = PayloadWalkStats::default();
    walk(&val, &mut stats);

    let field_count = stats.unique_keys.len();
    if field_count == 0 && stats.text_bytes == 0 {
        return (0.0, 0, 0);
    }
    let density = (stats.text_bytes as f64 / trimmed.len().max(1) as f64).min(1.0);
    let diversity = (field_count as f64 / 12.0).min(1.0);
    let prose = (stats.prose_strings as f64 / 4.0).min(1.0);
    let content = (stats.content_hits as f64 / 3.0).min(1.0);
    let list_bonus = if stats.array_items >= 2 { 0.1 } else { 0.0 };
    let noise_penalty = if stats.noise_hits > 0 && stats.content_hits == 0 {
        0.35
    } else {
        0.0
    };
    let score = (0.30 * density + 0.25 * diversity + 0.25 * prose + 0.20 * content + list_bonus
        - noise_penalty)
        .clamp(0.0, 1.0);
    (score, field_count, stats.text_bytes)
}

fn compute_payload_quality(body_size: usize, text_bytes: usize, field_count: usize) -> f64 {
    let size_score = match body_size {
        0..=31 => 0.1,
        32..=127 => 0.4,
        128..=524_288 => 1.0,
        _ => 0.75,
    };
    let text_ratio = if body_size > 0 && text_bytes > 0 {
        (text_bytes as f64 / body_size as f64).min(1.0)
    } else {
        0.3
    };
    let structure_score = (field_count as f64 / 8.0).min(1.0);
    (0.45 * size_score + 0.35 * text_ratio + 0.20 * structure_score).clamp(0.0, 1.0)
}

fn compute_url_alignment(page: &Url, api: &Url, param_count: usize, is_graphql_post: bool) -> f64 {
    let mut score = 0.0f64;
    if let (Some(ph), Some(ah)) = (page.host_str(), api.host_str()) {
        if ph.eq_ignore_ascii_case(ah) {
            score += 0.35;
        } else if is_first_party_host(ph, ah) {
            score += 0.30;
        }
    }

    if param_count > 0 {
        score += (0.25 + 0.10 * (param_count as f64).min(2.0)).min(0.45);
    }

    let page_segs: Vec<&str> = page
        .path_segments()
        .map(|s| s.filter(|seg| !seg.is_empty()).collect())
        .unwrap_or_default();
    let api_segs: Vec<&str> = api
        .path_segments()
        .map(|s| s.filter(|seg| !seg.is_empty()).collect())
        .unwrap_or_default();

    let shared_nouns = page_segs
        .iter()
        .filter(|ps| ps.len() >= 3 && api_segs.iter().any(|as_| as_.eq_ignore_ascii_case(ps)))
        .count();
    if shared_nouns > 0 {
        score += (0.10 * shared_nouns as f64).min(0.15);
    }

    let lower_path = api.path().to_ascii_lowercase();
    if lower_path.contains("/api/")
        || lower_path.contains("/v1/")
        || lower_path.contains("/v2/")
        || lower_path.contains("/graphql")
        || lower_path.ends_with(".json")
        || lower_path.ends_with(".rss")
        || lower_path.ends_with(".xml")
        || is_graphql_post
    {
        score += 0.10;
    }

    score.clamp(0.0, 1.0)
}

struct ParameterizedTemplate {
    page_path_pattern: String,
    api_url_template: String,
    request_body_template: Option<String>,
    param_count: usize,
}

fn is_static_route_keyword(seg: &str) -> bool {
    const STATIC_KEYWORDS: &[&str] = &[
        "api",
        "v0",
        "v1",
        "v2",
        "v3",
        "v4",
        "graphql",
        "gql",
        "posts",
        "post",
        "articles",
        "article",
        "products",
        "product",
        "items",
        "item",
        "users",
        "user",
        "comments",
        "comment",
        "categories",
        "category",
        "tags",
        "tag",
        "blog",
        "news",
        "docs",
        "doc",
        "pages",
        "page",
        "catalog",
        "feed",
        "rss",
        "json",
        "xml",
        "public",
        "static",
        "data",
        "content",
        "en",
        "ja",
        "us",
        "uk",
        "de",
        "fr",
    ];
    STATIC_KEYWORDS
        .iter()
        .any(|kw| seg.eq_ignore_ascii_case(kw))
}

fn looks_dynamic_segment(seg: &str, is_last_segment: bool) -> bool {
    if seg.is_empty() || is_static_route_keyword(seg) {
        return false;
    }
    let has_digit = seg.bytes().any(|b| b.is_ascii_digit());
    let has_slug_sep = seg.contains('-') || seg.contains('_');
    has_digit || has_slug_sep || (is_last_segment && seg.len() >= 3)
}

fn split_segment_ext(seg: &str) -> (&str, &str) {
    for ext in [".json", ".xml", ".rss", ".atom", ".ndjson"] {
        if seg.len() > ext.len() && seg[seg.len() - ext.len()..].eq_ignore_ascii_case(ext) {
            return (&seg[..seg.len() - ext.len()], &seg[seg.len() - ext.len()..]);
        }
    }
    (seg, "")
}

fn parameterize_api_template(
    page: &Url,
    api: &Url,
    request_body: Option<&str>,
) -> ParameterizedTemplate {
    let page_segs: Vec<&str> = page
        .path_segments()
        .map(|s| s.filter(|seg| !seg.is_empty()).collect())
        .unwrap_or_default();
    let mut api_segs: Vec<String> = api
        .path_segments()
        .map(|s| s.filter(|seg| !seg.is_empty()).map(str::to_owned).collect())
        .unwrap_or_default();
    let mut api_query: Vec<(String, String)> = api
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let mut body_tmpl = request_body.map(str::to_owned);

    let mut page_pattern_segs: Vec<String> = page_segs.iter().map(|s| (*s).to_owned()).collect();
    let mut next_placeholder = 1usize;
    let mut param_count = 0usize;

    // 1. Parameterize dynamic page path segments that appear in API path, query, or body.
    for (idx, &seg) in page_segs.iter().enumerate() {
        let is_last = idx + 1 == page_segs.len();
        if !looks_dynamic_segment(seg, is_last) {
            continue;
        }
        let placeholder = format!("{{{next_placeholder}}}");
        let mut matched = false;

        for api_seg in &mut api_segs {
            let (stem, ext) = split_segment_ext(api_seg);
            if stem == seg {
                *api_seg = format!("{placeholder}{ext}");
                matched = true;
            }
        }
        for (_, qval) in &mut api_query {
            if qval == seg {
                *qval = placeholder.clone();
                matched = true;
            }
        }
        if let Some(body) = body_tmpl.as_mut() {
            let quoted_needle = format!("\"{seg}\"");
            if body.contains(&quoted_needle) {
                let quoted_repl = format!("\"{placeholder}\"");
                *body = body.replace(&quoted_needle, &quoted_repl);
                matched = true;
            }
        }

        if matched {
            page_pattern_segs[idx] = placeholder;
            next_placeholder += 1;
            param_count += 1;
        }
    }

    // 2. Parameterize page query values that appear in API path, query, or body.
    for (qkey, qval) in page.query_pairs() {
        let qk = qkey.as_ref();
        let qv = qval.as_ref();
        if qk.is_empty() || qv.is_empty() {
            continue;
        }
        let placeholder = format!("{{query:{qk}}}");
        let mut matched = false;

        for api_seg in &mut api_segs {
            let (stem, ext) = split_segment_ext(api_seg);
            if stem == qv {
                *api_seg = format!("{placeholder}{ext}");
                matched = true;
            }
        }
        for (_, api_qv) in &mut api_query {
            if api_qv == qv {
                *api_qv = placeholder.clone();
                matched = true;
            }
        }
        if let Some(body) = body_tmpl.as_mut() {
            let quoted_needle = format!("\"{qv}\"");
            if body.contains(&quoted_needle) {
                let quoted_repl = format!("\"{placeholder}\"");
                *body = body.replace(&quoted_needle, &quoted_repl);
                matched = true;
            }
        }

        if matched {
            param_count += 1;
        }
    }

    let page_path_pattern = if page_pattern_segs.is_empty() {
        "/".to_owned()
    } else {
        format!("/{}", page_pattern_segs.join("/"))
    };

    let scheme = api.scheme();
    let host = api.host_str().unwrap_or("");
    let origin = match api.port() {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    };
    let path_part = if api_segs.is_empty() {
        "/".to_owned()
    } else {
        format!("/{}", api_segs.join("/"))
    };
    let api_url_template = if api_query.is_empty() {
        format!("{origin}{path_part}")
    } else {
        let qs: Vec<String> = api_query
            .iter()
            .map(|(k, v)| {
                let enc_k: String = form_urlencoded::byte_serialize(k.as_bytes()).collect();
                if v.starts_with('{') && v.ends_with('}') {
                    format!("{enc_k}={v}")
                } else {
                    let enc_v: String = form_urlencoded::byte_serialize(v.as_bytes()).collect();
                    format!("{enc_k}={enc_v}")
                }
            })
            .collect();
        format!("{origin}{path_part}?{}", qs.join("&"))
    };

    ParameterizedTemplate {
        page_path_pattern,
        api_url_template,
        request_body_template: body_tmpl,
        param_count,
    }
}

struct FastHttpUrlParts<'a> {
    scheme: &'a str,
    host: &'a str,
    port: Option<&'a str>,
    path: &'a str,
    query: Option<&'a str>,
    without_fragment: &'a str,
}

#[inline]
fn is_safe_fast_url_path(path: &str) -> bool {
    let b = path.as_bytes();
    for i in 0..b.len() {
        let c = b[i];
        if c <= 0x20
            || c >= 0x7f
            || matches!(
                c,
                b'\\' | b'"' | b'<' | b'>' | b'`' | b'{' | b'}' | b'^' | b'?' | b'#'
            )
        {
            return false;
        }
        if c == b'.' && i > 0 && b[i - 1] == b'/' {
            let next = b.get(i + 1).copied();
            if matches!(next, None | Some(b'/')) {
                return false;
            }
            if next == Some(b'.') && matches!(b.get(i + 2).copied(), None | Some(b'/')) {
                return false;
            }
        }
    }
    true
}

/// Zero-allocation fast splitter for clean ASCII HTTP(S) URLs.
/// Returns `None` for exotic URLs (userinfo, IPv6, dot segments, non-ASCII) so
/// callers fall back cleanly to `url::Url::parse`.
#[inline]
fn split_fast_http_url(raw: &str) -> Option<FastHttpUrlParts<'_>> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    let (scheme, after_scheme) = if bytes.len() >= 8 && bytes[..8].eq_ignore_ascii_case(b"https://")
    {
        ("https", &trimmed[8..])
    } else if bytes.len() >= 7 && bytes[..7].eq_ignore_ascii_case(b"http://") {
        ("http", &trimmed[7..])
    } else {
        return None;
    };

    let auth_end = after_scheme
        .as_bytes()
        .iter()
        .position(|&b| matches!(b, b'/' | b'?' | b'#'))
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..auth_end];
    if authority.is_empty() {
        return None;
    }

    let mut colon_pos = None;
    for (i, &b) in authority.as_bytes().iter().enumerate() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' => {}
            b':' if colon_pos.is_none() => colon_pos = Some(i),
            _ => return None,
        }
    }

    let (host, port) = match colon_pos {
        Some(pos) => {
            let h = &authority[..pos];
            let p = &authority[pos + 1..];
            if h.is_empty() || p.is_empty() || p.parse::<u16>().is_err() {
                return None;
            }
            (h, Some(p))
        }
        None => (authority, None),
    };
    if host.is_empty() {
        return None;
    }

    let without_fragment = match trimmed.as_bytes().iter().position(|&b| b == b'#') {
        Some(pos) => &trimmed[..pos],
        None => trimmed,
    };
    let rest = &after_scheme[auth_end..];
    let rest_no_frag = match rest.as_bytes().iter().position(|&b| b == b'#') {
        Some(pos) => &rest[..pos],
        None => rest,
    };
    let (path, query) = match rest_no_frag.as_bytes().iter().position(|&b| b == b'?') {
        Some(pos) => (&rest_no_frag[..pos], Some(&rest_no_frag[pos + 1..])),
        None => (rest_no_frag, None),
    };
    if !is_safe_fast_url_path(path) {
        return None;
    }
    Some(FastHttpUrlParts {
        scheme,
        host,
        port,
        path,
        query,
        without_fragment,
    })
}

#[inline]
fn extract_fast_path_captures<'a>(
    pattern: &str,
    target_path: &'a str,
    captures: &mut [Option<&'a str>; 8],
) -> bool {
    let mut pat_iter = pattern.split('/').filter(|s| !s.is_empty());
    let mut tgt_iter = target_path.split('/').filter(|s| !s.is_empty());
    loop {
        match (pat_iter.next(), tgt_iter.next()) {
            (None, None) => return true,
            (Some(pat), Some(actual)) => {
                if let Some(inner) = pat.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                    let Ok(idx) = inner.parse::<usize>() else {
                        return false;
                    };
                    if idx == 0 || idx > captures.len() || !is_safe_path_capture(actual) {
                        return false;
                    }
                    captures[idx - 1] = Some(actual);
                } else if !pat.eq_ignore_ascii_case(actual) {
                    return false;
                }
            }
            _ => return false,
        }
    }
}

#[inline]
fn find_fast_query_value<'a>(query: &'a str, name: &str) -> Option<&'a str> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == name && !v.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

fn resolve_from_fast_parts(
    playbook: &LearnedHttpPlaybook,
    target_page_url: &str,
    parts: &FastHttpUrlParts<'_>,
    captures: &[Option<&str>; 8],
) -> Option<String> {
    let template = &playbook.api_url_template;
    let mut out = String::with_capacity(template.len() + 32);
    let mut rest = template.as_str();
    let mut needs_url_validation = false;

    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let end = after.find('}')?;
        let token = &after[..end];
        if let Ok(idx) = token.parse::<usize>() {
            let val = (*captures.get(idx.checked_sub(1)?)?)?;
            if !val
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'%'))
            {
                needs_url_validation = true;
            }
            out.push_str(val);
        } else {
            let qname = token.strip_prefix("query:")?;
            let query_str = parts.query?;
            let raw_val = find_fast_query_value(query_str, qname)?;
            if raw_val.as_bytes().iter().any(|&b| b == b'%' || b == b'+') {
                // Fall back to `Url::parse` for percent-encoded query values.
                let target = Url::parse(target_page_url).ok()?;
                let decoded = target
                    .query_pairs()
                    .find(|(k, v)| k == qname && !v.is_empty())
                    .map(|(_, v)| v.into_owned())?;
                if !is_safe_path_capture(&decoded) {
                    return None;
                }
                let encoded: String = form_urlencoded::byte_serialize(decoded.as_bytes()).collect();
                out.push_str(&encoded);
                needs_url_validation = true;
            } else {
                if !is_safe_path_capture(raw_val) {
                    return None;
                }
                if raw_val
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'*'))
                {
                    out.push_str(raw_val);
                } else {
                    let encoded: String =
                        form_urlencoded::byte_serialize(raw_val.as_bytes()).collect();
                    out.push_str(&encoded);
                    needs_url_validation = true;
                }
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);

    if !needs_url_validation && split_fast_http_url(&out).is_some() {
        if out == target_page_url || out == parts.without_fragment {
            return None;
        }
        return Some(out);
    }

    let validated = Url::parse(&out).ok()?;
    if !matches!(validated.scheme(), "http" | "https") {
        return None;
    }
    let normalized = validated.to_string();
    if normalized == target_page_url || normalized == parts.without_fragment {
        return None;
    }
    Some(normalized)
}

fn extract_playbook_captures(
    playbook: &LearnedHttpPlaybook,
    target_page_url: &str,
) -> Option<(Url, BTreeMap<usize, String>)> {
    let target = Url::parse(target_page_url).ok()?;
    if !matches!(target.scheme(), "http" | "https") {
        return None;
    }
    let target_host = target.host_str()?;
    if !host_matches_domain_pattern(target_host, &playbook.domain_pattern) {
        return None;
    }

    let pattern_segs: Vec<&str> = playbook
        .page_path_pattern
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let target_segs: Vec<&str> = target
        .path_segments()
        .map(|s| s.filter(|seg| !seg.is_empty()).collect())
        .unwrap_or_default();

    if pattern_segs.len() != target_segs.len() {
        return None;
    }

    let mut captures = BTreeMap::new();
    for (&pat, &actual) in pattern_segs.iter().zip(target_segs.iter()) {
        if let Some(inner) = pat.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
            let idx = inner.parse::<usize>().ok()?;
            if !is_safe_path_capture(actual) {
                return None;
            }
            captures.insert(idx, actual.to_owned());
        } else if !pat.eq_ignore_ascii_case(actual) {
            return None;
        }
    }

    Some((target, captures))
}

#[inline]
fn is_safe_path_capture(seg: &str) -> bool {
    if seg.is_empty() || seg == "." || seg == ".." {
        return false;
    }
    let bytes = seg.as_bytes();
    for i in 0..bytes.len() {
        match bytes[i] {
            b'/' | b'\\' => return false,
            b'.' if bytes.get(i + 1) == Some(&b'.') => return false,
            b'%' if i + 2 < bytes.len() => {
                let b1 = bytes[i + 1];
                let b2 = bytes[i + 2];
                if (b1 == b'2' && (b2 == b'f' || b2 == b'F'))
                    || (b1 == b'5' && (b2 == b'c' || b2 == b'C'))
                {
                    return false;
                }
            }
            _ => {}
        }
    }
    true
}

fn substitute_template(
    template: &str,
    target: &Url,
    captures: &BTreeMap<usize, String>,
    json_escape: bool,
) -> Option<String> {
    let mut out = String::with_capacity(template.len() + 32);
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let end = after.find('}')?;
        let token = &after[..end];
        let val = if let Ok(idx) = token.parse::<usize>() {
            captures.get(&idx)?.clone()
        } else if let Some(qname) = token.strip_prefix("query:") {
            let raw = target
                .query_pairs()
                .find(|(k, v)| k == qname && !v.is_empty())
                .map(|(_, v)| v.into_owned())?;
            if !is_safe_path_capture(&raw) {
                return None;
            }
            if json_escape {
                raw
            } else {
                form_urlencoded::byte_serialize(raw.as_bytes()).collect()
            }
        } else if json_escape {
            // Preserve literal JSON braces in GraphQL/JSON templates (e.g. `{"query":...}`).
            out.push('{');
            rest = after;
            continue;
        } else {
            return None;
        };

        if json_escape {
            // Escape any JSON special chars inside the substituted value.
            let escaped = serde_json::to_string(&val).ok()?;
            out.push_str(&escaped[1..escaped.len() - 1]);
        } else {
            out.push_str(&val);
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Some(out)
}

fn normalize_domain_pattern(host: &str) -> String {
    let lower = host.trim().trim_end_matches('.').to_ascii_lowercase();
    lower.strip_prefix("www.").unwrap_or(&lower).to_owned()
}

#[inline]
fn host_matches_domain_pattern(target_host: &str, domain_pattern: &str) -> bool {
    let target = target_host.trim().trim_end_matches('.');
    let pat = domain_pattern.trim().trim_end_matches('.');
    if target.eq_ignore_ascii_case(pat) {
        return true;
    }
    let stripped_target = strip_prefix_ignore_ascii_case(target, "www.").unwrap_or(target);
    let stripped_pat = pat
        .strip_prefix("*.")
        .or_else(|| strip_prefix_ignore_ascii_case(pat, "www."))
        .unwrap_or(pat);
    if stripped_target.eq_ignore_ascii_case(stripped_pat) {
        return true;
    }
    target.len() > stripped_pat.len()
        && target.as_bytes()[target.len() - stripped_pat.len() - 1] == b'.'
        && target[target.len() - stripped_pat.len()..].eq_ignore_ascii_case(stripped_pat)
}

fn detect_alternate_format(content_type: &str) -> AlternateFormat {
    let lower = content_type.to_ascii_lowercase();
    if lower.contains("rss") || lower.contains("atom") || lower.contains("xml") {
        AlternateFormat::Rss
    } else {
        AlternateFormat::Json
    }
}

fn build_learned_playbook_id(domain_pattern: &str, page_path_pattern: &str) -> String {
    let dom: String = domain_pattern
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let first_seg = page_path_pattern
        .split('/')
        .find(|s| !s.is_empty() && !s.starts_with('{'))
        .unwrap_or("root");
    let seg: String = first_seg
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("learned_{dom}_{seg}")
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
