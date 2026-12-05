//! Tier 0 feed parsing (RSS 2.0 / Atom 1.0) and Dual-Path browser XHR JSON
//! text complement (#67).
//!
//! All parsers enforce strict size and depth bounds so untrusted payloads
//! cannot cause excessive memory growth or stack recursion.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::structured::{non_whitespace_chars, ARTICLE_BODY_MIN_CHARS};

/// Maximum byte size inspected per captured XHR/fetch JSON response (1 MiB).
pub const MAX_XHR_JSON_BYTES: usize = 1024 * 1024;
/// Maximum number of captured JSON responses evaluated per page.
pub const MAX_XHR_JSON_PAYLOADS: usize = 8;
/// Maximum byte size inspected for RSS / Atom feeds (2 MiB).
pub const MAX_FEED_BYTES: usize = 2 * 1024 * 1024;
/// Maximum number of feed entries extracted per document.
pub const MAX_FEED_ITEMS: usize = 200;

/// Single item extracted from an RSS 2.0 (`<item>`) or Atom 1.0 (`<entry>`) feed.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct FeedItem {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published: Option<String>,
}

/// Bounded JSON response captured during browser navigation (GraphQL / REST XHR)
/// for Dual-Path extraction (#67).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CapturedJson {
    pub url: String,
    pub body: String,
}

/// Prose complemented from a captured XHR JSON response when rendered DOM text
/// is thin (`< 120` non-whitespace chars).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DualPathResult {
    pub text: String,
    pub source_url: String,
    pub field_key: String,
}

/// Content-bearing JSON field names ordered by specificity.
const PROSE_KEYS: &[&str] = &[
    "articleBody",
    "article_body",
    "body_markdown",
    "body_text",
    "content_text",
    "article_text",
    "selftext",
    "full_text",
    "content",
    "description",
    "body",
    "text",
];

fn normalize_prose(raw: &str) -> Option<String> {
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

fn looks_like_prose(s: &str) -> bool {
    let trimmed = s.trim();
    if non_whitespace_chars(trimmed) < ARTICLE_BODY_MIN_CHARS {
        return false;
    }
    // Reject bare URLs, raw JSON blobs, and single unbroken base64/hash tokens.
    if trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with('{')
        || trimmed.starts_with('[')
    {
        return false;
    }
    let has_cjk = trimmed.chars().any(|c| {
        matches!(
            c as u32,
            0x3040..=0x30FF | 0x4E00..=0x9FFF | 0xAC00..=0xD7AF
        )
    });
    if !has_cjk && !trimmed.contains(' ') {
        return false;
    }
    // Skip raw markup dominated by angle brackets.
    let angles = trimmed.bytes().filter(|&b| b == b'<' || b == b'>').count();
    angles * 8 <= trimmed.len()
}

fn key_priority(key: &str) -> Option<usize> {
    PROSE_KEYS
        .iter()
        .position(|candidate| candidate.eq_ignore_ascii_case(key))
}

/// Extract prose from captured XHR/fetch JSON payloads when `dom_text` is thin
/// (`< 120` non-whitespace chars). Returns `None` when `dom_text` is already
/// sufficient or no genuine prose field exists in the captured responses.
pub fn extract_dual_path_text(dom_text: &str, captured: &[CapturedJson]) -> Option<DualPathResult> {
    if non_whitespace_chars(dom_text) >= ARTICLE_BODY_MIN_CHARS || captured.is_empty() {
        return None;
    }

    // (priority_rank_lower_is_better, non_ws_len, field_key, normalized_text, url)
    let mut best: Option<(usize, usize, String, String, String)> = None;

    for item in captured.iter().take(MAX_XHR_JSON_PAYLOADS) {
        if item.body.is_empty() || item.body.len() > MAX_XHR_JSON_BYTES {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(item.body.trim()) else {
            continue;
        };
        let mut stack: Vec<(&Value, usize)> = vec![(&value, 0)];
        while let Some((node, depth)) = stack.pop() {
            if depth > 12 {
                continue;
            }
            match node {
                Value::Object(map) => {
                    for (k, v) in map {
                        if let Some(s) = v.as_str() {
                            if let Some(prio) = key_priority(k) {
                                if looks_like_prose(s) {
                                    if let Some(norm) = normalize_prose(s) {
                                        let len = non_whitespace_chars(&norm);
                                        let replace = match &best {
                                            None => true,
                                            Some((bp, bl, _, _, _)) => {
                                                // Prefer significantly longer prose; break ties by key specificity.
                                                len > bl.saturating_add(80)
                                                    || (len.abs_diff(*bl) <= 80 && prio < *bp)
                                            }
                                        };
                                        if replace {
                                            best = Some((
                                                prio,
                                                len,
                                                k.clone(),
                                                norm,
                                                item.url.clone(),
                                            ));
                                        }
                                    }
                                }
                            }
                        } else if matches!(v, Value::Object(_) | Value::Array(_)) {
                            stack.push((v, depth + 1));
                        }
                    }
                }
                Value::Array(arr) => {
                    for child in arr.iter().take(64) {
                        if matches!(child, Value::Object(_) | Value::Array(_)) {
                            stack.push((child, depth + 1));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    best.map(|(_, _, field_key, text, source_url)| DualPathResult {
        text,
        source_url,
        field_key,
    })
}

fn unescape_xml(raw: &str) -> String {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("<![CDATA[")
        .and_then(|s| s.strip_suffix("]]>"))
        .unwrap_or(trimmed);
    stripped
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .trim()
        .to_owned()
}

fn extract_tag_inner<'a>(block: &'a str, tag: &str) -> Option<&'a str> {
    let lower = block.to_ascii_lowercase();
    let needle = format!("<{}", tag.to_ascii_lowercase());
    let mut search_from = 0usize;
    while let Some(rel) = lower[search_from..].find(&needle) {
        let start = search_from + rel;
        let after_name = start + needle.len();
        let next_b = block.as_bytes().get(after_name).copied();
        if !matches!(next_b, Some(b'>' | b' ' | b'\t' | b'\r' | b'\n' | b'/')) {
            search_from = after_name;
            continue;
        }
        let open_end = block[after_name..].find('>')? + after_name;
        if block.as_bytes().get(open_end.saturating_sub(1)) == Some(&b'/') {
            return None;
        }
        let close_needle = format!("</{}>", tag.to_ascii_lowercase());
        let close_rel = lower[open_end + 1..].find(&close_needle)?;
        return Some(&block[open_end + 1..open_end + 1 + close_rel]);
    }
    None
}

fn extract_atom_link(block: &str) -> Option<String> {
    let lower = block.to_ascii_lowercase();
    let mut from = 0usize;
    while let Some(rel) = lower[from..].find("<link") {
        let start = from + rel;
        let end = block[start..].find('>')? + start;
        let tag = &block[start..=end];
        from = end + 1;
        for quote in ['"', '\''] {
            let pat = format!("href={quote}");
            if let Some(hp) = tag.find(&pat) {
                let val_start = hp + pat.len();
                if let Some(val_end) = tag[val_start..].find(quote) {
                    let href = tag[val_start..val_start + val_end].trim();
                    if !href.is_empty() {
                        return Some(unescape_xml(href));
                    }
                }
            }
        }
    }
    None
}

fn split_blocks<'a>(raw: &'a str, tag: &str) -> Vec<&'a str> {
    let lower = raw.to_ascii_lowercase();
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut pos = 0usize;
    while out.len() < MAX_FEED_ITEMS {
        let Some(rel) = lower[pos..].find(&open) else {
            break;
        };
        let start = pos + rel;
        let after = start + open.len();
        if !matches!(
            raw.as_bytes().get(after).copied(),
            Some(b'>' | b' ' | b'\t' | b'\r' | b'\n')
        ) {
            pos = after;
            continue;
        }
        let Some(open_end_rel) = raw[after..].find('>') else {
            break;
        };
        let body_start = after + open_end_rel + 1;
        let Some(close_rel) = lower[body_start..].find(&close) else {
            break;
        };
        out.push(&raw[body_start..body_start + close_rel]);
        pos = body_start + close_rel + close.len();
    }
    out
}

/// Extract structured items from an RSS 2.0 (`<rss>`/`<item>`) or Atom 1.0
/// (`<feed>`/`<entry>`) XML document (#67). Returns an empty vector for plain
/// HTML documents or inputs exceeding [`MAX_FEED_BYTES`].
pub fn extract_feed_items(raw: &str) -> Vec<FeedItem> {
    if raw.is_empty() || raw.len() > MAX_FEED_BYTES {
        return Vec::new();
    }
    let head = &raw[..raw.len().min(2048)].to_ascii_lowercase();
    let is_rss = head.contains("<rss") || head.contains("<rdf:rdf");
    let is_atom = head.contains("<feed");
    if !is_rss && !is_atom {
        return Vec::new();
    }
    let blocks = if is_rss {
        split_blocks(raw, "item")
    } else {
        split_blocks(raw, "entry")
    };
    blocks
        .into_iter()
        .filter_map(|block| {
            let title = extract_tag_inner(block, "title")
                .map(unescape_xml)
                .filter(|s| !s.is_empty());
            let link = extract_tag_inner(block, "link")
                .map(unescape_xml)
                .filter(|s| !s.is_empty())
                .or_else(|| extract_atom_link(block));
            let summary = extract_tag_inner(block, "content:encoded")
                .or_else(|| extract_tag_inner(block, "content"))
                .or_else(|| extract_tag_inner(block, "description"))
                .or_else(|| extract_tag_inner(block, "summary"))
                .map(unescape_xml)
                .filter(|s| !s.is_empty());
            let published = extract_tag_inner(block, "pubdate")
                .or_else(|| extract_tag_inner(block, "published"))
                .or_else(|| extract_tag_inner(block, "updated"))
                .map(unescape_xml)
                .filter(|s| !s.is_empty());
            if title.is_none() && link.is_none() && summary.is_none() {
                return None;
            }
            Some(FeedItem {
                title,
                link,
                summary,
                published,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dual_path_complements_thin_dom_from_captured_json() {
        let prose = "RustScrapling executes HTTP fetches first and upgrades seamlessly to headless browser tiers when client-side hydration fails to render enough readable prose for downstream research pipelines.";
        let payload = serde_json::json!({
            "data": {
                "post": {
                    "id": "abc123",
                    "url": "https://example.com/posts/abc123",
                    "articleBody": prose
                }
            }
        })
        .to_string();
        let captured = vec![CapturedJson {
            url: "https://api.example.com/graphql".into(),
            body: payload,
        }];
        let res = extract_dual_path_text("Loading...", &captured).expect("dual path text");
        assert_eq!(res.field_key, "articleBody");
        assert_eq!(res.source_url, "https://api.example.com/graphql");
        assert!(res.text.contains("RustScrapling executes HTTP fetches"));

        // Non-thin DOM is never overwritten.
        let rich_dom = "word ".repeat(60);
        assert!(extract_dual_path_text(&rich_dom, &captured).is_none());
    }

    #[test]
    fn dual_path_rejects_urls_blobs_and_oversized_payloads() {
        let captured = vec![
            CapturedJson {
                url: "https://api.example.com/u".into(),
                body: serde_json::json!({
                    "content": format!("https://example.com/{}", "a".repeat(200)),
                    "body": "x".repeat(300),
                })
                .to_string(),
            },
            CapturedJson {
                url: "https://api.example.com/big".into(),
                body: " ".repeat(MAX_XHR_JSON_BYTES + 10),
            },
        ];
        assert!(extract_dual_path_text("", &captured).is_none());
    }

    #[test]
    fn extracts_rss_and_atom_feed_items() {
        let rss = r#"<?xml version="1.0"?>
        <rss version="2.0"><channel><title>Feed</title>
          <item>
            <title><![CDATA[Rust & Scraping]]></title>
            <link>https://example.com/1</link>
            <description>Fast single-binary extractor.</description>
            <pubDate>Sat, 05 Dec 2026 00:00:00 GMT</pubDate>
          </item>
        </channel></rss>"#;
        let items = extract_feed_items(rss);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title.as_deref(), Some("Rust & Scraping"));
        assert_eq!(items[0].link.as_deref(), Some("https://example.com/1"));
        assert_eq!(
            items[0].summary.as_deref(),
            Some("Fast single-binary extractor.")
        );

        let atom = r#"<?xml version="1.0"?>
        <feed xmlns="http://www.w3.org/2005/Atom">
          <entry>
            <title>Release v0.1.1</title>
            <link rel="alternate" href="https://example.com/releases/0.1.1"/>
            <summary>PDF hardening &amp; static libxml2.</summary>
            <updated>2026-12-05T12:00:00Z</updated>
          </entry>
        </feed>"#;
        let entries = extract_feed_items(atom);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].title.as_deref(), Some("Release v0.1.1"));
        assert_eq!(
            entries[0].link.as_deref(),
            Some("https://example.com/releases/0.1.1")
        );
        assert_eq!(
            entries[0].summary.as_deref(),
            Some("PDF hardening & static libxml2.")
        );

        assert!(extract_feed_items("<html><body><p>Not a feed</p></body></html>").is_empty());
    }
}
