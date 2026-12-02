use crate::{FetchTier, Fetcher};
use rustscrapling_http::HttpRequest;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Portable session state captured from a browser tier for fast HTTP follow-up (§5.4).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionHandoff {
    pub domain: String,
    pub cookies: Vec<(String, String)>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub extra_headers: BTreeMap<String, String>,
}

impl SessionHandoff {
    pub fn new(domain: impl Into<String>) -> Self {
        Self {
            domain: domain.into().to_ascii_lowercase(),
            cookies: Vec::new(),
            user_agent: None,
            extra_headers: BTreeMap::new(),
        }
    }

    pub fn cookie_header_value(&self) -> Option<String> {
        if self.cookies.is_empty() {
            return None;
        }
        let joined: Vec<String> = self
            .cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        Some(joined.join("; "))
    }

    /// Build an `HttpRequest` carrying the handed-off session cookies and headers.
    pub fn to_http_request(&self, url: impl Into<String>) -> HttpRequest {
        let mut req = HttpRequest::get(url);
        if let Some(cookie_hdr) = self.cookie_header_value() {
            req.headers.insert("Cookie".to_string(), cookie_hdr);
        }
        if let Some(ua) = &self.user_agent {
            req.headers.insert("User-Agent".to_string(), ua.clone());
        }
        for (k, v) in &self.extra_headers {
            req.headers.insert(k.clone(), v.clone());
        }
        req
    }
}

impl Fetcher {
    /// Record whether a browser-to-HTTP session handoff succeeded for `url`,
    /// feeding directly into per-domain tier learning (§5.4 + §4.3).
    pub async fn record_handoff_outcome(&self, url: &str, success: bool, elapsed_ms: u64) {
        if success {
            self.remember_with_timing(url, FetchTier::Http, elapsed_ms)
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_builds_http_request_with_cookies_and_ua() {
        let mut h = SessionHandoff::new("example.com");
        h.cookies.push(("sid".into(), "abc123".into()));
        h.cookies.push(("cf_clearance".into(), "tok".into()));
        h.user_agent = Some("Mozilla/5.0 Test".into());

        let req = h.to_http_request("https://example.com/data");
        assert_eq!(
            req.headers.get("Cookie").map(String::as_str),
            Some("sid=abc123; cf_clearance=tok")
        );
        assert_eq!(
            req.headers.get("User-Agent").map(String::as_str),
            Some("Mozilla/5.0 Test")
        );
    }
}
