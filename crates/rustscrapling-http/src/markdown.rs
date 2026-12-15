//! Rung -1: Native Markdown content negotiation (`Accept: text/markdown`) and
//! `/llms.txt` / `/llms-full.txt` discovery (Issue #298).

use serde::{Deserialize, Serialize};
use url::Url;

use crate::{HttpClient, HttpRequest, HttpResponse};

/// HTTP `Accept` header value prioritizing native Markdown over HTML.
pub const MARKDOWN_ACCEPT_HEADER: &str = "text/markdown, text/html;q=0.9, */*;q=0.8";

/// How native Markdown was acquired without HTML-to-Markdown conversion.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeMarkdownSource {
    /// Server returned `Content-Type: text/markdown` (or `text/x-markdown`)
    /// via HTTP `Accept` content negotiation.
    ContentNegotiation,
    /// Origin served a usable `/llms.txt` document.
    LlmsTxt,
    /// Origin served a usable `/llms-full.txt` document.
    LlmsFullTxt,
}

impl NativeMarkdownSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ContentNegotiation => "content_negotiation",
            Self::LlmsTxt => "llms_txt",
            Self::LlmsFullTxt => "llms_full_txt",
        }
    }
}

/// Extract the trimmed media type (before any `;` parameter) from a
/// `Content-Type` header value without allocating.
fn media_type_slice(content_type: &str) -> &str {
    content_type.split(';').next().unwrap_or_default().trim()
}

/// Returns `true` when `content_type` declares `text/markdown` or `text/x-markdown`.
pub fn is_markdown_content_type(content_type: &str) -> bool {
    let mt = media_type_slice(content_type);
    mt.eq_ignore_ascii_case("text/markdown") || mt.eq_ignore_ascii_case("text/x-markdown")
}

/// Returns `true` when response headers declare a Markdown `Content-Type`.
pub fn has_markdown_content_type(headers: &[(String, String)]) -> bool {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .is_some_and(|(_, v)| is_markdown_content_type(v))
}

fn llms_txt_source_for_path(path: &str) -> Option<NativeMarkdownSource> {
    if path.eq_ignore_ascii_case("/llms.txt") {
        Some(NativeMarkdownSource::LlmsTxt)
    } else if path.eq_ignore_ascii_case("/llms-full.txt") {
        Some(NativeMarkdownSource::LlmsFullTxt)
    } else {
        None
    }
}

/// Recognize an explicit `/llms.txt` or `/llms-full.txt` URL path.
pub fn llms_txt_source_for_url(url: &str) -> Option<NativeMarkdownSource> {
    let parsed = Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    llms_txt_source_for_path(parsed.path())
}

/// Build ordered `/llms.txt` and `/llms-full.txt` candidate URLs for `target_url`'s origin.
pub fn llms_txt_candidates(target_url: &str) -> Vec<(NativeMarkdownSource, String)> {
    let Ok(parsed) = Url::parse(target_url) else {
        return Vec::new();
    };
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host().is_none() {
        return Vec::new();
    }
    if let Some(explicit) = llms_txt_source_for_path(parsed.path()) {
        return vec![(explicit, target_url.to_owned())];
    }
    let mut base = parsed;
    base.set_query(None);
    base.set_fragment(None);

    let mut llms = base.clone();
    llms.set_path("/llms.txt");
    let mut llms_full = base;
    llms_full.set_path("/llms-full.txt");

    vec![
        (NativeMarkdownSource::LlmsTxt, llms.to_string()),
        (NativeMarkdownSource::LlmsFullTxt, llms_full.to_string()),
    ]
}

fn starts_with_html_or_xml_prefix(bytes: &[u8]) -> bool {
    const PREFIXES: &[&[u8]] = &[
        b"<!doctype",
        b"<html",
        b"<head",
        b"<body",
        b"<script",
        b"<?xml",
    ];
    PREFIXES.iter().any(|prefix| {
        bytes
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    })
}

/// Returns `true` when an HTTP response to `/llms.txt` or `/llms-full.txt`
/// looks like a genuine plain-text/Markdown document rather than an HTML
/// error/SPA fallback page.
pub fn is_usable_llms_txt(status: u16, headers: &[(String, String)], body: &[u8]) -> bool {
    if !(200..300).contains(&status) || body.is_empty() {
        return false;
    }
    if let Some((_, ct)) = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
    {
        let mt = media_type_slice(ct);
        if !(mt.is_empty()
            || mt.eq_ignore_ascii_case("text/plain")
            || mt.eq_ignore_ascii_case("text/markdown")
            || mt.eq_ignore_ascii_case("text/x-markdown"))
        {
            return false;
        }
    }
    let mut slice = body;
    while let Some(rest) = slice.strip_prefix(b"\xEF\xBB\xBF") {
        slice = rest;
    }
    let start = slice
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(slice.len());
    let rest = &slice[start..];
    if rest.is_empty() {
        return false;
    }
    // Fast path: if the first non-ASCII-whitespace byte is ASCII, we can check
    // HTML/XML prefixes directly in O(1) without scanning or decoding the body.
    if rest[0].is_ascii() {
        return !starts_with_html_or_xml_prefix(rest);
    }
    // Fallback for leading non-ASCII bytes (e.g. Unicode whitespace): inspect
    // only a bounded prefix unless the prefix is entirely whitespace.
    let head = &rest[..rest.len().min(256)];
    let text = String::from_utf8_lossy(head);
    let trimmed = text.trim_start_matches('\u{feff}').trim_start();
    if !trimmed.is_empty() {
        return !starts_with_html_or_xml_prefix(trimmed.as_bytes());
    }
    let full = String::from_utf8_lossy(rest);
    let full_trimmed = full.trim_start_matches('\u{feff}').trim();
    !full_trimmed.is_empty() && !starts_with_html_or_xml_prefix(full_trimmed.as_bytes())
}

/// Detect whether `response` delivered native Markdown directly from the origin.
pub fn detect_native_markdown_source(response: &HttpResponse) -> Option<NativeMarkdownSource> {
    if has_markdown_content_type(&response.headers) {
        return llms_txt_source_for_url(&response.final_url)
            .or(Some(NativeMarkdownSource::ContentNegotiation));
    }
    if let Some(source) = llms_txt_source_for_url(&response.final_url) {
        if is_usable_llms_txt(response.status, &response.headers, &response.body) {
            return Some(source);
        }
    }
    None
}

/// Parsed view of a Cloudflare "Markdown for Agents" or native Markdown
/// response, borrowing directly from the input without heap allocations.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AgentMarkdownDocument<'a> {
    /// Optional YAML frontmatter between leading `---` delimiters (without the
    /// delimiter lines themselves).
    pub frontmatter: Option<&'a str>,
    /// Main Markdown body with optional leading YAML frontmatter and optional
    /// trailing JSON-LD fenced block removed.
    pub body: &'a str,
    /// Optional trailing fenced JSON-LD (` ```json ` / ` ```json-ld ` /
    /// ` ```application/ld+json `) payload.
    pub json_ld: Option<&'a str>,
    /// `true` when `Content-Type: text/markdown` (or `text/x-markdown`) was
    /// served without `ETag` or `Last-Modified` validators (common when edge
    /// HTML-to-Markdown conversion strips origin caching validators).
    pub etag_stripped_by_edge: bool,
    /// Optional `x-markdown-tokens` header count advertised by edge converters.
    pub markdown_tokens: Option<u64>,
}

/// Returns `true` when `headers` advertise a Markdown `Content-Type` without
/// any non-empty `ETag` or `Last-Modified` validator.
#[inline]
pub fn is_etag_stripped_by_edge(headers: &[(String, String)]) -> bool {
    let is_markdown = has_markdown_content_type(headers);
    if !is_markdown {
        return false;
    }
    !headers.iter().any(|(k, v)| {
        (k.eq_ignore_ascii_case("etag") || k.eq_ignore_ascii_case("last-modified"))
            && !v.trim().is_empty()
    })
}

/// Parse a Cloudflare "Markdown for Agents" response into borrowed slices for
/// optional YAML frontmatter, body Markdown, and trailing JSON-LD fenced block
/// without heap allocation.
pub fn parse_agent_markdown<'a>(
    raw: &'a str,
    headers: &[(String, String)],
) -> AgentMarkdownDocument<'a> {
    let input = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let (frontmatter, after_fm) = split_yaml_frontmatter(input);
    let (body, json_ld) = split_trailing_json_ld(after_fm);
    let etag_stripped_by_edge = is_etag_stripped_by_edge(headers);
    let markdown_tokens = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("x-markdown-tokens"))
        .and_then(|(_, v)| v.trim().parse::<u64>().ok());

    AgentMarkdownDocument {
        frontmatter,
        body,
        json_ld,
        etag_stripped_by_edge,
        markdown_tokens,
    }
}

/// Split optional leading YAML frontmatter (`---\n...\n---\n`) without allocating.
fn split_yaml_frontmatter(input: &str) -> (Option<&str>, &str) {
    let after_open = if let Some(rest) = input.strip_prefix("---\n") {
        rest
    } else if let Some(rest) = input.strip_prefix("---\r\n") {
        rest
    } else {
        return (None, input);
    };

    let bytes = after_open.as_bytes();
    let mut line_start = 0usize;
    while line_start < bytes.len() {
        let rel_nl = bytes[line_start..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|p| line_start + p);
        let line_end = rel_nl.unwrap_or(bytes.len());
        let line_no_cr = if line_end > line_start && bytes[line_end - 1] == b'\r' {
            line_end - 1
        } else {
            line_end
        };
        if &after_open[line_start..line_no_cr] == "---" {
            let fm = &after_open[..line_start];
            let fm_trimmed = fm
                .strip_suffix("\r\n")
                .or_else(|| fm.strip_suffix('\n'))
                .unwrap_or(fm);
            let body_start = rel_nl.map_or(bytes.len(), |nl| nl + 1);
            return (Some(fm_trimmed), &after_open[body_start..]);
        }
        match rel_nl {
            Some(nl) => line_start = nl + 1,
            None => break,
        }
    }
    (None, input)
}

/// Split an optional trailing fenced JSON-LD block (` ```json ` / ` ```json-ld ` /
/// ` ```application/ld+json `) from the end of `input` without allocating.
fn split_trailing_json_ld(input: &str) -> (&str, Option<&str>) {
    let trimmed_end = input.trim_end_matches(|c: char| c.is_ascii_whitespace());
    if !trimmed_end.ends_with("```") {
        return (input, None);
    }

    // Closing fence must sit on its own line (`\n``` ` or start of string).
    let close_start = trimmed_end.len() - 3;
    let before_close = &trimmed_end[..close_start];
    let content_end = if let Some(prefix) = before_close.strip_suffix("\r\n") {
        prefix.len()
    } else if let Some(prefix) = before_close.strip_suffix('\n') {
        prefix.len()
    } else {
        return (input, None);
    };

    // Walk backward to find the opening fence line ```<info>.
    let bytes = trimmed_end.as_bytes();
    let mut pos = content_end;
    while pos > 0 {
        let line_start = bytes[..pos]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |nl| nl + 1);
        let line_end = if pos > line_start && bytes[pos - 1] == b'\r' {
            pos - 1
        } else {
            pos
        };
        let line = &trimmed_end[line_start..line_end];
        if let Some(info_raw) = line.strip_prefix("```") {
            let info = info_raw.trim();
            let is_explicit_jsonld = info.eq_ignore_ascii_case("json-ld")
                || info.eq_ignore_ascii_case("application/ld+json");
            let is_json = is_explicit_jsonld || info.eq_ignore_ascii_case("json");
            if !is_json {
                return (input, None);
            }
            let payload_start = if pos < content_end && bytes[pos] == b'\n' {
                pos + 1
            } else if line_end + 2 <= content_end && &bytes[line_end..line_end + 2] == b"\r\n" {
                line_end + 2
            } else if line_end < content_end && bytes[line_end] == b'\n' {
                line_end + 1
            } else {
                return (input, None);
            };
            if payload_start > content_end {
                return (input, None);
            }
            let payload = trimmed_end[payload_start..content_end].trim();
            let starts_json = payload.starts_with('{') || payload.starts_with('[');
            let looks_jsonld = is_explicit_jsonld
                || payload.contains("\"@context\"")
                || payload.contains("\"@type\"");
            if starts_json && looks_jsonld {
                let body =
                    trimmed_end[..line_start].trim_end_matches(|c: char| c.is_ascii_whitespace());
                return (body, Some(payload));
            }
            return (input, None);
        }
        if line_start == 0 {
            break;
        }
        pos = line_start - 1;
    }
    (input, None)
}

/// Fast zero-allocation detector for
/// `<link rel="alternate" type="text/markdown" href="...">` inside an HTML
/// `<head>` (bounded to `</head>` or the first 64 KiB).
pub fn detect_alternate_markdown_href(html: &str) -> Option<&str> {
    const HEAD_SCAN_LIMIT: usize = 64 * 1024;
    let scan_end = html.floor_char_boundary(html.len().min(HEAD_SCAN_LIMIT));
    let prefix = &html[..scan_end];
    let head_slice = match find_ascii_ci(prefix.as_bytes(), b"</head") {
        Some(idx) => &prefix[..idx],
        None => prefix,
    };

    let bytes = head_slice.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(rel_lt) = bytes[i..].iter().position(|&b| b == b'<') else {
            break;
        };
        let tag_start = i + rel_lt;
        let rest = &bytes[tag_start..];
        // Skip HTML comments <!-- ... -->.
        if rest.starts_with(b"<!--") {
            if let Some(rel_end) = find_bytes(&rest[4..], b"-->") {
                i = tag_start + 4 + rel_end + 3;
                continue;
            }
            break;
        }
        // Match `<link` followed by ASCII whitespace.
        if rest.len() >= 6
            && rest[1..5].eq_ignore_ascii_case(b"link")
            && rest[5].is_ascii_whitespace()
        {
            let tag_end = find_tag_close(bytes, tag_start + 5)?;
            let attr_str = &head_slice[tag_start + 5..tag_end];
            if let Some(href) = extract_alternate_markdown_link_href(attr_str) {
                return Some(href);
            }
            i = tag_end + 1;
        } else {
            i = tag_start + 1;
        }
    }
    None
}

/// Detect `<link rel="alternate" type="text/markdown" href="...">` in `html`
/// and resolve it against `base_url`.
pub fn detect_alternate_markdown_url(html: &str, base_url: &str) -> Option<String> {
    let href = detect_alternate_markdown_href(html)?;
    let base = Url::parse(base_url).ok()?;
    let resolved = base.join(href).ok()?;
    matches!(resolved.scheme(), "http" | "https").then(|| resolved.to_string())
}

#[inline]
fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[inline]
fn find_ascii_ci(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|w| w.eq_ignore_ascii_case(needle))
}

#[inline]
fn find_tag_close(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(i),
            None => {}
        }
        i += 1;
    }
    None
}

fn extract_alternate_markdown_link_href(attrs: &str) -> Option<&str> {
    let bytes = attrs.as_bytes();
    let mut i = 0usize;
    let mut is_alternate = false;
    let mut is_markdown = false;
    let mut href: Option<&str> = None;

    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let name = &attrs[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value: Option<&str> = None;
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let val_start = i;
                while i < bytes.len() && bytes[i] != q {
                    i += 1;
                }
                value = Some(&attrs[val_start..i]);
                if i < bytes.len() && bytes[i] == q {
                    i += 1;
                }
            } else {
                let val_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                value = Some(&attrs[val_start..i]);
            }
        }

        if let Some(val) = value {
            if name.eq_ignore_ascii_case("rel") {
                if val
                    .split_ascii_whitespace()
                    .any(|tok| tok.eq_ignore_ascii_case("alternate"))
                {
                    is_alternate = true;
                }
            } else if name.eq_ignore_ascii_case("type") {
                if is_markdown_content_type(val) {
                    is_markdown = true;
                }
            } else if name.eq_ignore_ascii_case("href") {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    href = Some(trimmed);
                }
            }
        }
    }

    if is_alternate && is_markdown {
        href
    } else {
        None
    }
}

/// Probe `<origin>/llms.txt` and `<origin>/llms-full.txt` using `client`,
/// returning the first usable native Markdown response.
pub async fn fetch_llms_txt(
    client: &HttpClient,
    target_url: &str,
    accept_language: Option<&str>,
) -> Option<(HttpResponse, NativeMarkdownSource)> {
    for (source, candidate_url) in llms_txt_candidates(target_url) {
        let mut req = HttpRequest::get(candidate_url).prefer_markdown();
        if let Some(lang) = accept_language {
            if !lang.trim().is_empty() {
                req = req.header("Accept-Language", lang);
            }
        }
        if let Ok(resp) = client.request(req).await {
            if is_usable_llms_txt(resp.status, &resp.headers, &resp.body) {
                return Some((resp, source));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HttpOptions;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn markdown_content_type_detection_handles_parameters_and_case() {
        assert!(is_markdown_content_type("text/markdown"));
        assert!(is_markdown_content_type("text/markdown; charset=utf-8"));
        assert!(is_markdown_content_type("TEXT/X-MARKDOWN; charset=UTF-8"));
        assert!(!is_markdown_content_type("text/html; charset=utf-8"));
        assert!(!is_markdown_content_type("text/plain; charset=utf-8"));
        assert!(!is_markdown_content_type(""));
    }

    #[test]
    fn llms_txt_candidates_derive_origin_paths() {
        let cands = llms_txt_candidates("https://docs.example.com/guide/intro?ref=1#top");
        assert_eq!(
            cands,
            vec![
                (
                    NativeMarkdownSource::LlmsTxt,
                    "https://docs.example.com/llms.txt".to_owned()
                ),
                (
                    NativeMarkdownSource::LlmsFullTxt,
                    "https://docs.example.com/llms-full.txt".to_owned()
                ),
            ]
        );
        let direct = llms_txt_candidates("https://docs.example.com/llms-full.txt");
        assert_eq!(
            direct,
            vec![(
                NativeMarkdownSource::LlmsFullTxt,
                "https://docs.example.com/llms-full.txt".to_owned()
            )]
        );
    }

    #[test]
    fn usable_llms_txt_rejects_html_and_spa_fallbacks() {
        let md_headers = vec![("content-type".into(), "text/plain; charset=utf-8".into())];
        assert!(is_usable_llms_txt(
            200,
            &md_headers,
            b"# Project\n\n> Summary\n"
        ));
        assert!(!is_usable_llms_txt(
            200,
            &md_headers,
            b"<!DOCTYPE html><html><body>Not found</body></html>"
        ));
        let html_headers = vec![("content-type".into(), "text/html; charset=utf-8".into())];
        assert!(!is_usable_llms_txt(200, &html_headers, b"# Looks like md"));
        assert!(!is_usable_llms_txt(404, &md_headers, b"# Missing"));
        assert!(!is_usable_llms_txt(200, &md_headers, b"   \n\t "));
    }

    #[test]
    fn prefer_markdown_does_not_override_explicit_accept() {
        let req = HttpRequest::get("https://example.com").prefer_markdown();
        assert_eq!(
            req.headers.get("Accept").map(String::as_str),
            Some(MARKDOWN_ACCEPT_HEADER)
        );
        let custom = HttpRequest::get("https://example.com")
            .header("accept", "application/json")
            .prefer_markdown();
        assert_eq!(
            custom.headers.get("accept").map(String::as_str),
            Some("application/json")
        );
        assert!(!custom.headers.contains_key("Accept"));
    }

    #[tokio::test]
    async fn client_sends_markdown_accept_header_over_default_chrome_profile() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = socket.read(&mut buf).await.unwrap();
            let raw = String::from_utf8_lossy(&buf[..n]).into_owned();
            let body = "# Native Markdown\n\nServed directly.\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/markdown; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
            raw
        });

        let client = HttpClient::new(HttpOptions {
            direct: true,
            ..HttpOptions::default()
        })
        .unwrap();
        let req = HttpRequest::get(format!("http://{addr}/doc")).prefer_markdown();
        let resp = client.request(req).await.unwrap();
        let raw_req = server.await.unwrap();

        let accept_line = raw_req
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with("accept:"))
            .unwrap_or_default();
        assert!(
            accept_line.contains("text/markdown"),
            "expected text/markdown in Accept header, got raw request:\n{raw_req}"
        );
        assert_eq!(
            detect_native_markdown_source(&resp),
            Some(NativeMarkdownSource::ContentNegotiation)
        );
    }

    #[tokio::test]
    async fn fetch_llms_txt_falls_back_from_404_to_llms_full_txt() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap();
                let raw = String::from_utf8_lossy(&buf[..n]);
                let first_line = raw.lines().next().unwrap_or_default();
                let resp = if first_line.starts_with("GET /llms.txt ") {
                    "HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: 9\r\nConnection: close\r\n\r\nNot Found".to_owned()
                } else if first_line.starts_with("GET /llms-full.txt ") {
                    let body = "# Full Docs\n\n## Overview\nAll docs in one file.\n";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                } else {
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
                };
                socket.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let client = HttpClient::new(HttpOptions {
            direct: true,
            ..HttpOptions::default()
        })
        .unwrap();
        let found = fetch_llms_txt(&client, &format!("http://{addr}/docs/page"), None).await;
        server.await.unwrap();

        let (resp, source) = found.expect("expected /llms-full.txt fallback");
        assert_eq!(source, NativeMarkdownSource::LlmsFullTxt);
        assert!(String::from_utf8_lossy(&resp.body).contains("# Full Docs"));
    }

    #[test]
    fn parse_agent_markdown_splits_frontmatter_body_and_trailing_json_ld() {
        let raw = "---\ntitle: RustScrapling 2026\nurl: https://example.com/post\n---\n# RustScrapling\n\nFast native extraction.\n\n```json\n{\"@context\":\"https://schema.org\",\"@type\":\"Article\",\"headline\":\"RustScrapling\"}\n```\n";
        let headers = vec![
            ("Content-Type".into(), "text/markdown; charset=utf-8".into()),
            ("x-markdown-tokens".into(), "412".into()),
        ];
        let doc = parse_agent_markdown(raw, &headers);
        assert_eq!(
            doc.frontmatter,
            Some("title: RustScrapling 2026\nurl: https://example.com/post")
        );
        assert_eq!(doc.body, "# RustScrapling\n\nFast native extraction.");
        assert_eq!(
            doc.json_ld,
            Some("{\"@context\":\"https://schema.org\",\"@type\":\"Article\",\"headline\":\"RustScrapling\"}")
        );
        assert!(doc.etag_stripped_by_edge);
        assert_eq!(doc.markdown_tokens, Some(412));
    }

    #[test]
    fn parse_agent_markdown_preserves_plain_body_and_non_jsonld_fences() {
        let raw = "# Guide\n\nExample payload:\n\n```json\n{\"foo\": 123}\n```\n";
        let headers = vec![
            ("Content-Type".into(), "text/markdown".into()),
            ("ETag".into(), "\"v1\"".into()),
        ];
        let doc = parse_agent_markdown(raw, &headers);
        assert_eq!(doc.frontmatter, None);
        assert_eq!(doc.json_ld, None);
        assert_eq!(doc.body, raw);
        assert!(!doc.etag_stripped_by_edge);
    }

    #[test]
    fn parse_agent_markdown_handles_crlf_and_last_modified_validator() {
        let raw = "\u{feff}---\r\ntitle: CRLF Doc\r\n---\r\nBody line.\r\n\r\n```application/ld+json\r\n{\"name\":\"Item\"}\r\n```\r\n";
        let headers = vec![
            ("content-type".into(), "text/markdown".into()),
            (
                "last-modified".into(),
                "Tue, 15 Dec 2026 00:00:00 GMT".into(),
            ),
        ];
        let doc = parse_agent_markdown(raw, &headers);
        assert_eq!(doc.frontmatter, Some("title: CRLF Doc"));
        assert_eq!(doc.body, "Body line.");
        assert_eq!(doc.json_ld, Some("{\"name\":\"Item\"}"));
        assert!(!doc.etag_stripped_by_edge);
    }

    #[test]
    fn detect_alternate_markdown_link_in_head_zero_alloc() {
        let html = r#"<!doctype html>
<html>
<head>
  <meta charset="utf-8">
  <!-- <link rel="alternate" type="text/markdown" href="/commented.md"> -->
  <link rel="alternate" type="application/rss+xml" href="/feed.xml">
  <link href="/docs/guide.md" type="text/markdown; charset=utf-8" rel="alternate">
</head>
<body>
  <link rel="alternate" type="text/markdown" href="/ignored-in-body.md">
</body>
</html>"#;
        assert_eq!(detect_alternate_markdown_href(html), Some("/docs/guide.md"));
        assert_eq!(
            detect_alternate_markdown_url(html, "https://docs.example.com/guide/intro").as_deref(),
            Some("https://docs.example.com/docs/guide.md")
        );

        let no_md = "<html><head><link rel=\"stylesheet\" href=\"/app.css\"></head><body><link rel=\"alternate\" type=\"text/markdown\" href=\"/body-only.md\"></body></html>";
        assert_eq!(detect_alternate_markdown_href(no_md), None);
    }
}
