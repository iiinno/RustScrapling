//! Opt-in Tier 0 structured data extraction (`__NEXT_DATA__`, `__NUXT__`,
//! JSON-LD) and strict JSON-LD `Article.articleBody` fallback (#67).
//!
//! Structured payloads are kept in a separate [`StructuredData`] field and
//! never replace the DOM body by default. Only JSON-LD `Article`-family
//! `articleBody` values may stand in for an empty/thin DOM body; `Organization`
//! and `WebSite` descriptions (which appear even on empty SPA shells) are
//! intentionally excluded so they cannot produce false successes.

use rustscrapling_dom::Dom;
use serde::Serialize;
use serde_json::Value;

/// Upper bound on any single structured-data `<script>` payload (2 MiB).
const MAX_STRUCTURED_BLOB_BYTES: usize = 2 * 1024 * 1024;

/// Minimum non-whitespace characters required for an `articleBody` to count
/// as usable fallback prose (and below which a DOM body is treated as thin).
pub(crate) const ARTICLE_BODY_MIN_CHARS: usize = 120;

/// Opt-in structured data extracted from embedded `<script>` payloads.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct StructuredData {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nuxt_data: Option<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub json_ld: Vec<Value>,
    /// Extracted exclusively from JSON-LD `Article`-family `articleBody`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub article_body: Option<String>,
}

impl StructuredData {
    pub fn has_data(&self) -> bool {
        self.next_data.is_some()
            || self.nuxt_data.is_some()
            || !self.json_ld.is_empty()
            || self.article_body.is_some()
    }
}

/// Extract embedded Tier 0 structured payloads (`__NEXT_DATA__`, `__NUXT__` /
/// `__NUXT_DATA__`, and JSON-LD) from a parsed DOM without mutating the DOM.
pub fn extract_structured(dom: &Dom) -> StructuredData {
    let mut out = StructuredData::default();
    for id in dom.descendants_or_self(dom.root) {
        let node = dom.node(id);
        if node.tag.as_ref() != "script" {
            continue;
        }
        let script_id = dom.attr(id, "id").unwrap_or_default().trim();
        let script_type = dom
            .attr(id, "type")
            .unwrap_or_default()
            .split(';')
            .next()
            .unwrap_or_default()
            .trim();

        if script_id == "__NEXT_DATA__" && out.next_data.is_none() {
            let raw = dom.text_content(id);
            if raw.len() <= MAX_STRUCTURED_BLOB_BYTES {
                if let Ok(val) = serde_json::from_str::<Value>(raw.trim()) {
                    out.next_data = Some(val);
                }
            }
            continue;
        }

        if script_id == "__NUXT_DATA__" && out.nuxt_data.is_none() {
            let raw = dom.text_content(id);
            if raw.len() <= MAX_STRUCTURED_BLOB_BYTES {
                if let Ok(val) = serde_json::from_str::<Value>(raw.trim()) {
                    out.nuxt_data = Some(val);
                }
            }
            continue;
        }

        if script_type.eq_ignore_ascii_case("application/ld+json") {
            let raw = dom.text_content(id);
            if raw.len() <= MAX_STRUCTURED_BLOB_BYTES {
                if let Ok(val) = serde_json::from_str::<Value>(raw.trim()) {
                    match val {
                        Value::Array(items) => out.json_ld.extend(items),
                        Value::Object(_) => out.json_ld.push(val),
                        _ => {}
                    }
                }
            }
            continue;
        }

        if out.nuxt_data.is_none()
            && (script_type.is_empty()
                || script_type.eq_ignore_ascii_case("text/javascript")
                || script_type.eq_ignore_ascii_case("application/javascript"))
        {
            let raw = dom.text_content(id);
            if raw.len() <= MAX_STRUCTURED_BLOB_BYTES {
                if let Some(val) = parse_window_nuxt_json(&raw) {
                    out.nuxt_data = Some(val);
                }
            }
        }
    }

    out.article_body = extract_json_ld_article_body(&out.json_ld);
    out
}

fn parse_window_nuxt_json(script: &str) -> Option<Value> {
    let pos = script.find("window.__NUXT__")?;
    let after = &script[pos + "window.__NUXT__".len()..];
    let after = after.trim_start().strip_prefix('=')?.trim_start();
    let trimmed = after.trim_end().trim_end_matches(';').trim_end();
    if !(trimmed.starts_with('{') || trimmed.starts_with('[')) {
        return None;
    }
    serde_json::from_str::<Value>(trimmed).ok()
}

fn is_strict_article_type(value: &str) -> bool {
    let kind = value
        .strip_prefix("https://schema.org/")
        .or_else(|| value.strip_prefix("http://schema.org/"))
        .unwrap_or(value);
    matches!(
        kind,
        "Article" | "NewsArticle" | "BlogPosting" | "TechArticle" | "ScholarlyArticle" | "Report"
    )
}

fn has_strict_article_type(map: &serde_json::Map<String, Value>) -> bool {
    map.get("@type").is_some_and(|kind| {
        kind.as_str().is_some_and(is_strict_article_type)
            || kind.as_array().is_some_and(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .any(is_strict_article_type)
            })
    })
}

fn normalize_article_body(raw: &str) -> Option<String> {
    let paragraphs: Vec<String> = raw
        .replace("\r\n", "\n")
        .split('\n')
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect();
    if paragraphs.is_empty() {
        return None;
    }
    Some(paragraphs.join("\n\n"))
}

/// Extract the longest `articleBody` belonging strictly to a JSON-LD
/// `Article`-family node (`Article`, `NewsArticle`, `BlogPosting`,
/// `TechArticle`, `ScholarlyArticle`, `Report`).
pub(crate) fn extract_json_ld_article_body(json_ld: &[Value]) -> Option<String> {
    fn walk<'a>(value: &'a Value, depth: usize, best: &mut Option<&'a str>) {
        if depth > 16 {
            return;
        }
        match value {
            Value::Object(map) => {
                if has_strict_article_type(map) {
                    if let Some(body) = map.get("articleBody").and_then(Value::as_str) {
                        let trimmed = body.trim();
                        if best.is_none_or(|prev| trimmed.len() > prev.len()) {
                            *best = Some(trimmed);
                        }
                    }
                }
                if let Some(graph) = map.get("@graph") {
                    walk(graph, depth + 1, best);
                }
                if let Some(main_entity) = map.get("mainEntity") {
                    walk(main_entity, depth + 1, best);
                }
            }
            Value::Array(items) => {
                for item in items {
                    walk(item, depth + 1, best);
                }
            }
            _ => {}
        }
    }

    let mut best = None;
    for item in json_ld {
        walk(item, 0, &mut best);
    }
    best.and_then(normalize_article_body)
}

pub(crate) fn non_whitespace_chars(s: &str) -> usize {
    s.chars().filter(|c| !c.is_whitespace()).count()
}
