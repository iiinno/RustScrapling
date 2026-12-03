//! Tier 0 structured-data extraction and browser XHR JSON Dual-Path merging.
//!
//! Modern SPA and SSR frameworks (Next.js, Nuxt, Remix, Apollo, Redux) embed
//! complete page data inside `<script>` JSON payloads even when the visible
//! HTML shell is thin or empty. Extracting those payloads directly on the HTTP
//! tier avoids launching a headless browser altogether; when a browser tier is
//! needed, merging intercepted XHR/Fetch JSON responses provides a clean
//! Dual-Path structured representation alongside the rendered DOM.

use std::collections::HashSet;

use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use rustscrapling_dom::Dom;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Maximum byte size accepted for a single embedded or XHR JSON payload (2 MiB).
pub const MAX_STRUCTURED_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;

/// Minimum substantive prose/data characters required to consider a structured
/// payload "rich" enough to satisfy Tier 0 extraction without browser rendering.
pub const MIN_RICH_STRUCTURED_CHARS: usize = 120;

/// Origin of an extracted structured JSON payload.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StructuredSource {
    NextData,
    NuxtData,
    JsonLd,
    RemixContext,
    ApolloState,
    InitialState,
    XhrJson,
}

/// A single structured JSON payload extracted from HTML or browser network traffic.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StructuredPayload {
    pub source: StructuredSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_url: Option<String>,
    pub data: Value,
    /// Estimated character count of substantive human-readable content fields.
    pub estimated_text_chars: usize,
}

/// Combined Tier 0 (HTML-embedded) and browser-tier (XHR/Fetch JSON) extraction.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DualPathExtraction {
    pub payloads: Vec<StructuredPayload>,
    /// Synthesized readable summary text derived from substantive JSON fields.
    pub summary_text: String,
}

impl DualPathExtraction {
    /// True when at least one structured payload carries enough substantive text
    /// to represent real page content without rendering JavaScript.
    pub fn has_rich_payload(&self) -> bool {
        self.payloads
            .iter()
            .any(|p| p.estimated_text_chars >= MIN_RICH_STRUCTURED_CHARS)
            || self.summary_text.chars().filter(|c| !c.is_whitespace()).count()
                >= MIN_RICH_STRUCTURED_CHARS
    }
}

/// Fast-path check for whether raw HTML contains a rich Tier 0 structured data
/// payload (`__NEXT_DATA__`, `__NUXT_DATA__`, `application/ld+json`, or
/// framework hydration state). Avoids full DOM parsing on ordinary pages that
/// contain none of the known markers.
pub fn has_rich_structured_payload(html: &str) -> bool {
    if !contains_structured_marker(html) {
        return false;
    }
    let payloads = extract_structured_from_html(html);
    payloads
        .iter()
        .any(|p| p.estimated_text_chars >= MIN_RICH_STRUCTURED_CHARS)
}

fn contains_structured_marker(html: &str) -> bool {
    html.contains("__NEXT_DATA__")
        || html.contains("__NUXT_DATA__")
        || html.contains("ld+json")
        || html.contains("LD+JSON")
        || html.contains("__INITIAL_STATE__")
        || html.contains("__PRELOADED_STATE__")
        || html.contains("__APOLLO_STATE__")
        || html.contains("__remixContext")
}

/// Parse HTML and extract all embedded Tier 0 structured JSON payloads.
pub fn extract_structured_from_html(html: &str) -> Vec<StructuredPayload> {
    if !contains_structured_marker(html) {
        return Vec::new();
    }
    let Ok(dom) = parse_html(html, &Html5Options::default()) else {
        return Vec::new();
    };
    extract_structured_from_dom(&dom)
}

/// Extract all embedded Tier 0 structured JSON payloads from an already-parsed DOM.
pub fn extract_structured_from_dom(dom: &Dom) -> Vec<StructuredPayload> {
    let mut payloads = Vec::new();
    for id in dom.descendants_or_self(dom.root) {
        if dom.node(id).tag != "script" {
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

        let contents = dom.text_content(id);
        if contents.is_empty() || contents.len() > MAX_STRUCTURED_PAYLOAD_BYTES {
            continue;
        }

        if script_id == "__NEXT_DATA__" {
            push_json_payload(&mut payloads, StructuredSource::NextData, None, &contents);
            continue;
        }
        if script_id == "__NUXT_DATA__" {
            push_json_payload(&mut payloads, StructuredSource::NuxtData, None, &contents);
            continue;
        }
        if script_type.eq_ignore_ascii_case("application/ld+json") {
            push_json_payload(&mut payloads, StructuredSource::JsonLd, None, &contents);
            continue;
        }

        // Inline hydration assignments inside executable `<script>` blocks.
        for (marker, source) in [
            ("window.__remixContext", StructuredSource::RemixContext),
            ("window.__APOLLO_STATE__", StructuredSource::ApolloState),
            ("window.__INITIAL_STATE__", StructuredSource::InitialState),
            ("window.__PRELOADED_STATE__", StructuredSource::InitialState),
            ("window.__NUXT__", StructuredSource::NuxtData),
        ] {
            if let Some(json_slice) = extract_assigned_json_literal(&contents, marker) {
                push_json_payload(&mut payloads, source, None, json_slice);
            }
        }
    }
    payloads.sort_by_key(|a| std::cmp::Reverse(a.estimated_text_chars));
    payloads
}

/// Merge Tier 0 HTML payloads with browser-captured XHR/Fetch JSON responses,
/// ranking all payloads by substantive text density and synthesizing a clean
/// readable text fallback.
pub fn merge_xhr_json_payloads(
    mut html_payloads: Vec<StructuredPayload>,
    xhr_records: &[(String, String)],
) -> DualPathExtraction {
    for (url, body) in xhr_records {
        if body.is_empty() || body.len() > MAX_STRUCTURED_PAYLOAD_BYTES {
            continue;
        }
        push_json_payload(
            &mut html_payloads,
            StructuredSource::XhrJson,
            Some(url.clone()),
            body,
        );
    }
    html_payloads.sort_by_key(|a| std::cmp::Reverse(a.estimated_text_chars));
    let summary_text = synthesize_readable_text(&html_payloads);
    DualPathExtraction {
        payloads: html_payloads,
        summary_text,
    }
}

/// Synthesize human-readable text from structured JSON payloads by walking
/// high-signal content keys (`title`, `headline`, `description`, `articleBody`,
/// `body`, `content`, `text`, `summary`, etc.) with deduplication.
pub fn synthesize_readable_text(payloads: &[StructuredPayload]) -> String {
    const MAX_SUMMARY_CHARS: usize = 32_768;
    let mut seen = HashSet::new();
    let mut lines = Vec::new();
    let mut total_chars = 0usize;

    for payload in payloads {
        collect_readable_strings(
            &payload.data,
            None,
            0,
            &mut seen,
            &mut lines,
            &mut total_chars,
            MAX_SUMMARY_CHARS,
        );
        if total_chars >= MAX_SUMMARY_CHARS {
            break;
        }
    }
    lines.join("\n\n")
}

fn push_json_payload(
    out: &mut Vec<StructuredPayload>,
    source: StructuredSource,
    origin_url: Option<String>,
    raw: &str,
) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    let Ok(data) = serde_json::from_str::<Value>(trimmed) else {
        return;
    };
    if !matches!(data, Value::Object(_) | Value::Array(_)) {
        return;
    }
    let estimated_text_chars = estimate_substantive_chars(&data, None, 0);
    out.push(StructuredPayload {
        source,
        origin_url,
        data,
        estimated_text_chars,
    });
}

/// Extract a balanced JSON object/array literal assigned to `marker = ...`
/// inside an inline `<script>` tag.
fn extract_assigned_json_literal<'a>(script: &'a str, marker: &str) -> Option<&'a str> {
    let idx = script.find(marker)?;
    let after = &script[idx + marker.len()..];
    let eq = after.find('=')?;
    let rhs = after[eq + 1..].trim_start();
    let open = rhs.as_bytes().first().copied()?;
    let close = match open {
        b'{' => b'}',
        b'[' => b']',
        _ => return None,
    };
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (i, b) in rhs.bytes().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            c if c == open => depth += 1,
            c if c == close => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(&rhs[..=i]);
                }
            }
            _ => {}
        }
    }
    None
}

fn is_content_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    matches!(
        k.as_str(),
        "title"
            | "headline"
            | "name"
            | "subtitle"
            | "description"
            | "summary"
            | "abstract"
            | "excerpt"
            | "articlebody"
            | "body"
            | "content"
            | "text"
            | "markdown"
            | "lead"
            | "caption"
            | "reviewbody"
            | "price"
    )
}

fn is_noise_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    matches!(
        k.as_str(),
        "id" | "uuid"
            | "slug"
            | "url"
            | "href"
            | "src"
            | "image"
            | "thumbnail"
            | "token"
            | "csrf"
            | "nonce"
            | "hash"
            | "buildid"
            | "assetprefix"
            | "__typename"
            | "@context"
            | "@type"
            | "@id"
    )
}

fn looks_like_prose(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.len() < 12 {
        return false;
    }
    if trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with('/')
        || trimmed.starts_with("data:")
    {
        return false;
    }
    // Require either whitespace (multi-word text) or CJK characters.
    trimmed.contains(char::is_whitespace)
        || trimmed.chars().any(|c| ('\u{3040}'..='\u{9FFF}').contains(&c))
}

fn estimate_substantive_chars(value: &Value, parent_key: Option<&str>, depth: usize) -> usize {
    if depth > 16 {
        return 0;
    }
    match value {
        Value::String(s) => {
            if parent_key.is_some_and(is_noise_key) {
                return 0;
            }
            let trimmed = s.trim();
            if parent_key.is_some_and(is_content_key) && trimmed.len() >= 4 {
                trimmed.chars().filter(|c| !c.is_whitespace()).count()
            } else if looks_like_prose(trimmed) {
                trimmed.chars().filter(|c| !c.is_whitespace()).count()
            } else {
                0
            }
        }
        Value::Array(items) => items
            .iter()
            .take(200)
            .map(|item| estimate_substantive_chars(item, parent_key, depth + 1))
            .sum(),
        Value::Object(map) => map
            .iter()
            .take(200)
            .map(|(k, v)| estimate_substantive_chars(v, Some(k.as_str()), depth + 1))
            .sum(),
        _ => 0,
    }
}

fn collect_readable_strings(
    value: &Value,
    parent_key: Option<&str>,
    depth: usize,
    seen: &mut HashSet<String>,
    out: &mut Vec<String>,
    total_chars: &mut usize,
    limit: usize,
) {
    if depth > 16 || *total_chars >= limit {
        return;
    }
    match value {
        Value::String(s) => {
            if parent_key.is_some_and(is_noise_key) {
                return;
            }
            let trimmed = s.trim();
            let keep = (parent_key.is_some_and(is_content_key) && trimmed.len() >= 4)
                || looks_like_prose(trimmed);
            if keep && seen.insert(trimmed.to_owned()) {
                *total_chars += trimmed.len();
                out.push(trimmed.to_owned());
            }
        }
        Value::Array(items) => {
            for item in items.iter().take(200) {
                collect_readable_strings(
                    item,
                    parent_key,
                    depth + 1,
                    seen,
                    out,
                    total_chars,
                    limit,
                );
                if *total_chars >= limit {
                    break;
                }
            }
        }
        Value::Object(map) => {
            for (k, v) in map.iter().take(200) {
                collect_readable_strings(
                    v,
                    Some(k.as_str()),
                    depth + 1,
                    seen,
                    out,
                    total_chars,
                    limit,
                );
                if *total_chars >= limit {
                    break;
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_next_data_from_thin_spa_shell() {
        let html = r#"<!doctype html><html><head><title>App</title></head><body>
            <div id="__next"></div>
            <script id="__NEXT_DATA__" type="application/json">
            {"props":{"pageProps":{"article":{"headline":"RustScrapling Tier 0 Extraction",
            "articleBody":"Extracting structured JSON directly from Next.js hydration payloads eliminates headless Chrome overhead and boosts acquisition speed by orders of magnitude."}}}}
            </script>
        </body></html>"#;

        assert!(has_rich_structured_payload(html));
        let payloads = extract_structured_from_html(html);
        assert_eq!(payloads.len(), 1);
        assert_eq!(payloads[0].source, StructuredSource::NextData);
        assert!(payloads[0].estimated_text_chars >= MIN_RICH_STRUCTURED_CHARS);

        let text = synthesize_readable_text(&payloads);
        assert!(text.contains("RustScrapling Tier 0 Extraction"));
        assert!(text.contains("eliminates headless Chrome overhead"));
    }

    #[test]
    fn extracts_inline_hydration_state_and_merges_xhr_json() {
        let html = r#"<html><body>
            <div id="root"></div>
            <script>window.__INITIAL_STATE__ = {"title": "Catalog Page", "items": []};</script>
        </body></html>"#;

        let html_payloads = extract_structured_from_html(html);
        assert_eq!(html_payloads.len(), 1);
        assert_eq!(html_payloads[0].source, StructuredSource::InitialState);

        let xhr = vec![(
            "https://api.example.com/v1/products".to_owned(),
            r#"{"products":[{"name":"Mechanical Keyboard","description":"Hot-swappable tactile switch keyboard with aluminum chassis and QMK firmware support for daily engineering work."}]}"#.to_owned(),
        )];
        let dual = merge_xhr_json_payloads(html_payloads, &xhr);
        assert_eq!(dual.payloads.len(), 2);
        // XHR payload carries richer text so it ranks first.
        assert_eq!(dual.payloads[0].source, StructuredSource::XhrJson);
        assert_eq!(
            dual.payloads[0].origin_url.as_deref(),
            Some("https://api.example.com/v1/products")
        );
        assert!(dual.has_rich_payload());
        assert!(dual.summary_text.contains("Mechanical Keyboard"));
    }

    #[test]
    fn ignores_plain_js_shell_without_structured_payload() {
        let html = r#"<html><body><div id="app"></div><script src="/app.js"></script></body></html>"#;
        assert!(!has_rich_structured_payload(html));
        assert!(extract_structured_from_html(html).is_empty());
    }
}
