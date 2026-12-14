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
}
