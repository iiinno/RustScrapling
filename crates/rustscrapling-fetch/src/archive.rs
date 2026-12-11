//! Wayback Machine CDX + snapshot fallback for dead/closed URLs (Issue #300).
//!
//! Opt-in (`FetchOptions::archive_fallback = false` by default). When enabled,
//! GET requests that fail with HTTP 404/410, DNS resolution failure, or
//! connection refused automatically query the Wayback Machine CDX API for the
//! latest HTTP 200 snapshot and fetch the archived copy.

use crate::escalate::{attach_warnings, is_connection_refused};
use crate::{FetchError, FetchErrorKind, FetchResponse, FetchTier};
use rustscrapling_http::{HttpClient, HttpRequest};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

/// Environment variable overriding the Wayback Machine CDX API endpoint (used in tests).
pub const WAYBACK_CDX_URL_ENV: &str = "RUSTSCRAPLING_WAYBACK_CDX_URL";
/// Environment variable overriding the Wayback Machine snapshot base URL (used in tests).
pub const WAYBACK_WEB_BASE_ENV: &str = "RUSTSCRAPLING_WAYBACK_WEB_BASE";
/// Convenience environment variable overriding both CDX (`{base}/cdx/search/cdx`)
/// and snapshot (`{base}/web`) endpoints from a single mock base URL.
pub const WAYBACK_BASE_URL_ENV: &str = "RUSTSCRAPLING_WAYBACK_BASE_URL";

pub const DEFAULT_WAYBACK_CDX_URL: &str = "https://web.archive.org/cdx/search/cdx";
pub const DEFAULT_WAYBACK_WEB_BASE: &str = "https://web.archive.org/web";
pub const ARCHIVE_SOURCE_WAYBACK: &str = "wayback";

/// Provenance metadata attached to a [`FetchResponse`] served from a web archive.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct ArchiveMetadata {
    /// Archive provider identifier (e.g. `"wayback"`).
    pub source: String,
    /// Snapshot timestamp in ISO-8601 UTC (`YYYY-MM-DDTHH:MM:SSZ`) or `YYYY-MM-DD`.
    pub timestamp: String,
    /// Short calendar date (`YYYY-MM-DD`) derived from the snapshot timestamp.
    pub date: String,
    /// Full archived snapshot URL that was fetched.
    pub archive_url: String,
    /// Original requested URL that failed before falling back to the archive.
    pub original_url: String,
    /// Short reason code explaining why fallback triggered
    /// (`"http_404"`, `"http_410"`, `"dns"`, `"connection_refused"`).
    pub trigger: String,
}

impl ArchiveMetadata {
    /// Compact provenance badge for Markdown/text output headers,
    /// e.g. `[archived: 2025-11-12 | wayback]`.
    pub fn header_badge(&self) -> String {
        format!("[archived: {} | {}]", self.date, self.source)
    }
}

/// Parsed latest-200 snapshot record from a Wayback CDX JSON response.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct CdxSnapshot {
    pub raw_timestamp: String,
    pub date: String,
    pub iso_timestamp: String,
    pub original: Option<String>,
}

/// Resolve the Wayback CDX API endpoint, honoring test override env vars.
pub fn wayback_cdx_url() -> String {
    if let Ok(url) = std::env::var(WAYBACK_CDX_URL_ENV) {
        let trimmed = url.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    if let Ok(base) = std::env::var(WAYBACK_BASE_URL_ENV) {
        let trimmed = base.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return format!("{trimmed}/cdx/search/cdx");
        }
    }
    DEFAULT_WAYBACK_CDX_URL.to_owned()
}

/// Resolve the Wayback snapshot base URL, honoring test override env vars.
pub fn wayback_web_base() -> String {
    if let Ok(url) = std::env::var(WAYBACK_WEB_BASE_ENV) {
        let trimmed = url.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    if let Ok(base) = std::env::var(WAYBACK_BASE_URL_ENV) {
        let trimmed = base.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return format!("{trimmed}/web");
        }
    }
    DEFAULT_WAYBACK_WEB_BASE.to_owned()
}

/// Return the fallback trigger code if an HTTP status qualifies for archive fallback.
pub fn trigger_for_status(status: u16) -> Option<&'static str> {
    match status {
        404 => Some("http_404"),
        410 => Some("http_410"),
        _ => None,
    }
}

/// Return the fallback trigger code if a [`FetchError`] qualifies for archive fallback.
pub fn trigger_for_error(err: &FetchError) -> Option<&'static str> {
    match err.kind {
        FetchErrorKind::Dns => Some("dns"),
        FetchErrorKind::ConnectionRefused => Some("connection_refused"),
        FetchErrorKind::Transport if is_connection_refused(&err.message) => {
            Some("connection_refused")
        }
        FetchErrorKind::HttpStatus => err.status.and_then(trigger_for_status),
        _ => None,
    }
}

/// Prevent recursive archive lookups when the requested URL is already a Wayback URL.
pub fn is_archive_url(url: &str, web_base: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    if lower.contains("://web.archive.org/") {
        return true;
    }
    let base_prefix = format!("{}/", web_base.trim_end_matches('/').to_ascii_lowercase());
    lower.starts_with(&base_prefix)
}

/// Format a Wayback timestamp (`YYYYMMDDhhmmss` or `YYYYMMDD`) into `(date, iso_timestamp)`.
pub fn format_wayback_timestamp(raw: &str) -> Option<(String, String)> {
    let digits: String = raw.chars().take_while(char::is_ascii_digit).collect();
    if digits.len() < 8 {
        return None;
    }
    let year = &digits[0..4];
    let month = &digits[4..6];
    let day = &digits[6..8];
    let date = format!("{year}-{month}-{day}");
    let iso = if digits.len() >= 14 {
        let hour = &digits[8..10];
        let min = &digits[10..12];
        let sec = &digits[12..14];
        format!("{date}T{hour}:{min}:{sec}Z")
    } else {
        date.clone()
    };
    Some((date, iso))
}

/// Build the Wayback Machine CDX API query URL for the latest HTTP 200 snapshot.
pub fn build_cdx_query_url(cdx_endpoint: &str, target_url: &str) -> Option<String> {
    let mut parsed = Url::parse(cdx_endpoint).ok()?;
    parsed
        .query_pairs_mut()
        .append_pair("url", target_url)
        .append_pair("output", "json")
        .append_pair("filter", "statuscode:200")
        .append_pair("limit", "-1")
        .append_pair("fl", "timestamp,original,statuscode,mimetype");
    Some(parsed.into())
}

/// Build the raw (`id_`) Wayback Machine snapshot URL so no Wayback toolbar HTML is injected.
pub fn build_snapshot_url(web_base: &str, raw_timestamp: &str, original_url: &str) -> String {
    format!(
        "{}/{}id_/{}",
        web_base.trim_end_matches('/'),
        raw_timestamp,
        original_url
    )
}

/// Parse a Wayback Machine CDX JSON response (`[["timestamp", ...], [...]]`) and
/// return the latest HTTP 200 snapshot.
pub fn parse_cdx_latest_snapshot(body: &[u8]) -> Option<CdxSnapshot> {
    let rows: Vec<Vec<Value>> = serde_json::from_slice(body).ok()?;
    if rows.len() < 2 {
        return None;
    }
    let header = &rows[0];
    let col_idx = |name: &str| -> Option<usize> {
        header
            .iter()
            .position(|v| v.as_str().is_some_and(|s| s.eq_ignore_ascii_case(name)))
    };
    let ts_idx = col_idx("timestamp")?;
    let orig_idx = col_idx("original");
    let status_idx = col_idx("statuscode");

    let mut best: Option<CdxSnapshot> = None;
    for row in &rows[1..] {
        if let Some(idx) = status_idx {
            let status_ok = row
                .get(idx)
                .and_then(Value::as_str)
                .is_some_and(|s| s.trim() == "200");
            if !status_ok {
                continue;
            }
        }
        let Some(raw_ts) = row
            .get(ts_idx)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some((date, iso_timestamp)) = format_wayback_timestamp(raw_ts) else {
            continue;
        };
        let original = orig_idx
            .and_then(|idx| row.get(idx))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let candidate = CdxSnapshot {
            raw_timestamp: raw_ts.to_owned(),
            date,
            iso_timestamp,
            original,
        };
        if best
            .as_ref()
            .is_none_or(|prev| candidate.raw_timestamp > prev.raw_timestamp)
        {
            best = Some(candidate);
        }
    }
    best
}

/// Query the Wayback Machine CDX API and fetch the latest 200 snapshot for `original_url`.
///
/// Returns `None` if no snapshot is available, the archive is unreachable, or
/// the snapshot returns a non-2xx / empty response, so callers cleanly retain
/// the original error or HTTP status.
pub async fn fetch_wayback_snapshot(
    http: &HttpClient,
    original_url: &str,
    trigger: &str,
    cdx_endpoint: &str,
    web_base: &str,
) -> Option<FetchResponse> {
    if is_archive_url(original_url, web_base) {
        return None;
    }
    let cdx_url = build_cdx_query_url(cdx_endpoint, original_url)?;
    let cdx_resp = http.request(HttpRequest::get(&cdx_url)).await.ok()?;
    if !(200..300).contains(&cdx_resp.status) {
        return None;
    }
    let snapshot = parse_cdx_latest_snapshot(&cdx_resp.body)?;
    let snap_target = snapshot.original.as_deref().unwrap_or(original_url);
    let archive_url = build_snapshot_url(web_base, &snapshot.raw_timestamp, snap_target);

    let snap_resp = http.request(HttpRequest::get(&archive_url)).await.ok()?;
    if !(200..300).contains(&snap_resp.status) || snap_resp.body.is_empty() {
        return None;
    }

    let metadata = ArchiveMetadata {
        source: ARCHIVE_SOURCE_WAYBACK.to_owned(),
        timestamp: snapshot.iso_timestamp,
        date: snapshot.date,
        archive_url,
        original_url: original_url.to_owned(),
        trigger: trigger.to_owned(),
    };

    let mut response = FetchResponse::new(
        snap_resp.status,
        original_url.to_owned(),
        snap_resp.headers,
        snap_resp.body,
        FetchTier::Http,
    )
    .with_protocol(snap_resp.http_version)
    .with_archive(Some(metadata));
    attach_warnings(&mut response);
    Some(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustscrapling_http::HttpOptions;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn format_wayback_timestamp_handles_14_and_8_digit_values() {
        assert_eq!(
            format_wayback_timestamp("20251112103045"),
            Some(("2025-11-12".to_owned(), "2025-11-12T10:30:45Z".to_owned()))
        );
        assert_eq!(
            format_wayback_timestamp("20251112"),
            Some(("2025-11-12".to_owned(), "2025-11-12".to_owned()))
        );
        assert_eq!(format_wayback_timestamp("2025"), None);
        assert_eq!(format_wayback_timestamp("invalid"), None);
    }

    #[test]
    fn parse_cdx_picks_latest_200_snapshot_and_skips_non_200() {
        let body = br#"[
            ["timestamp","original","statuscode","mimetype"],
            ["20240101080000","https://example.com/post","200","text/html"],
            ["20251112103000","https://example.com/post","200","text/html"],
            ["20260101000000","https://example.com/post","404","text/html"]
        ]"#;
        let snap = parse_cdx_latest_snapshot(body).expect("snapshot");
        assert_eq!(snap.raw_timestamp, "20251112103000");
        assert_eq!(snap.date, "2025-11-12");
        assert_eq!(snap.iso_timestamp, "2025-11-12T10:30:00Z");
        assert_eq!(snap.original.as_deref(), Some("https://example.com/post"));
    }

    #[test]
    fn parse_cdx_returns_none_for_empty_or_header_only_or_malformed() {
        assert!(parse_cdx_latest_snapshot(b"[]").is_none());
        assert!(parse_cdx_latest_snapshot(br#"[["timestamp","original"]]"#).is_none());
        assert!(parse_cdx_latest_snapshot(b"not json").is_none());
    }

    #[test]
    fn trigger_classification_only_matches_dead_link_and_closed_site_conditions() {
        assert_eq!(trigger_for_status(404), Some("http_404"));
        assert_eq!(trigger_for_status(410), Some("http_410"));
        assert_eq!(trigger_for_status(200), None);
        assert_eq!(trigger_for_status(403), None);
        assert_eq!(trigger_for_status(500), None);

        assert_eq!(
            trigger_for_error(&FetchError::new(FetchErrorKind::Dns, "nxdomain", "check")),
            Some("dns")
        );
        assert_eq!(
            trigger_for_error(&FetchError::new(
                FetchErrorKind::ConnectionRefused,
                "refused",
                "check"
            )),
            Some("connection_refused")
        );
        assert_eq!(
            trigger_for_error(&FetchError::new(
                FetchErrorKind::Timeout,
                "timeout",
                "retry"
            )),
            None
        );
        assert_eq!(
            trigger_for_error(&FetchError::new(FetchErrorKind::Blocked, "waf", "retry")),
            None
        );
    }

    #[test]
    fn header_badge_matches_expected_provenance_format() {
        let meta = ArchiveMetadata {
            source: "wayback".to_owned(),
            timestamp: "2025-11-12T10:30:00Z".to_owned(),
            date: "2025-11-12".to_owned(),
            archive_url: "https://web.archive.org/web/20251112103000id_/https://example.com/a"
                .to_owned(),
            original_url: "https://example.com/a".to_owned(),
            trigger: "http_404".to_owned(),
        };
        assert_eq!(meta.header_badge(), "[archived: 2025-11-12 | wayback]");
    }

    #[tokio::test]
    async fn fetch_wayback_snapshot_retrieves_archived_html_and_metadata() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock wayback");
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let original = "https://closed.example.invalid/article";

        let handle = thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (status, ct, body) = if path.starts_with("/cdx/search/cdx") {
                    (
                        "200 OK",
                        "application/json",
                        r#"[["timestamp","original","statuscode","mimetype"],["20251112103000","https://closed.example.invalid/article","200","text/html"]]"#
                            .to_owned(),
                    )
                } else if path.starts_with("/web/20251112103000id_/") {
                    (
                        "200 OK",
                        "text/html; charset=utf-8",
                        "<!doctype html><html><head><title>Archived Story</title></head><body><main><h1>Archived Story</h1><p>This primary source was recovered from the archive snapshot with plenty of useful historical content for verification.</p></main></body></html>"
                            .to_owned(),
                    )
                } else {
                    ("404 Not Found", "text/plain", "not found".to_owned())
                };
                let wire = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(wire.as_bytes());
            }
        });

        let client = HttpClient::new(HttpOptions {
            direct: true,
            ..HttpOptions::default()
        })
        .expect("http client");
        let resp = fetch_wayback_snapshot(
            &client,
            original,
            "dns",
            &format!("{base}/cdx/search/cdx"),
            &format!("{base}/web"),
        )
        .await
        .expect("archived response");

        handle.join().expect("server thread");

        assert_eq!(resp.status, 200);
        assert_eq!(resp.final_url, original);
        let archive = resp.archive.expect("archive metadata");
        assert_eq!(archive.source, "wayback");
        assert_eq!(archive.date, "2025-11-12");
        assert_eq!(archive.timestamp, "2025-11-12T10:30:00Z");
        assert_eq!(archive.trigger, "dns");
        assert_eq!(
            archive.archive_url,
            format!("{base}/web/20251112103000id_/{original}")
        );
        assert_eq!(archive.header_badge(), "[archived: 2025-11-12 | wayback]");
        assert!(String::from_utf8_lossy(&resp.body).contains("Archived Story"));
    }
}
