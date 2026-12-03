//! Browser-to-HTTP session handoff (§5.4).
//!
//! Transfers domain-scoped cookies, the User-Agent and extra headers from a
//! browser session into the HTTP tier. Cookies follow RFC 6265 domain and path
//! matching and are never sent expired or, when `Secure`, over plain HTTP.
//! Extra headers (which may carry credentials) go only to the session's
//! `origin_domain` and its subdomains. Saved handoffs are owner-only files.

use rustscrapling_http::HttpRequest;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;

use crate::private_file;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HandoffCookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    #[serde(default = "default_path")]
    pub path: String,
    #[serde(default)]
    pub secure: bool,
    #[serde(default)]
    pub http_only: bool,
    #[serde(default)]
    pub expires_unix_s: Option<u64>,
}

fn default_path() -> String {
    "/".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct SessionHandoff {
    pub origin_domain: String,
    #[serde(default)]
    pub cookies: Vec<HandoffCookie>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub extra_headers: BTreeMap<String, String>,
    #[serde(default)]
    pub captured_at_unix_ms: u64,
}

/// RFC 6265 §5.1.3 domain-match: `host` equals `domain` or is a subdomain of it.
fn domain_matches(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

/// RFC 6265 §5.1.4 path-match: `/app` matches `/app` and `/app/x`, not `/apple`.
fn path_matches(request_path: &str, cookie_path: &str) -> bool {
    let cookie_path = if cookie_path.is_empty() {
        "/"
    } else {
        cookie_path
    };
    match request_path.strip_prefix(cookie_path) {
        Some(rest) => rest.is_empty() || cookie_path.ends_with('/') || rest.starts_with('/'),
        None => false,
    }
}

/// Set `name` to `value`, replacing any existing header that differs only in case.
fn set_header(req: &mut HttpRequest, name: &str, value: String) {
    req.headers.retain(|k, _| !k.eq_ignore_ascii_case(name));
    req.headers.insert(name.to_string(), value);
}

impl SessionHandoff {
    pub fn cookie_matches_url(cookie: &HandoffCookie, url: &Url, now_unix_s: u64) -> bool {
        if let Some(exp) = cookie.expires_unix_s {
            if exp <= now_unix_s {
                return false;
            }
        }
        if cookie.secure && url.scheme() != "https" {
            return false;
        }
        let Some(host) = url.host_str() else {
            return false;
        };
        let host_low = host.to_ascii_lowercase();
        let dom_low = cookie.domain.trim_start_matches('.').to_ascii_lowercase();
        if dom_low.is_empty() {
            return false;
        }
        let domain_ok = if cookie.domain.starts_with('.') {
            domain_matches(&host_low, &dom_low)
        } else {
            host_low == dom_low
        };
        domain_ok && path_matches(url.path(), &cookie.path)
    }

    /// Whether `url` belongs to the session's origin (the domain or a subdomain).
    fn is_origin(&self, url: &Url) -> bool {
        let origin = self
            .origin_domain
            .trim()
            .trim_start_matches('.')
            .to_ascii_lowercase();
        !origin.is_empty()
            && url
                .host_str()
                .is_some_and(|host| domain_matches(&host.to_ascii_lowercase(), &origin))
    }

    /// Apply domain-scoped cookies, User-Agent, and extra headers to an `HttpRequest`.
    /// Returns the number of cookies attached.
    pub fn apply_to_http_request(&self, req: &mut HttpRequest) -> Result<usize, String> {
        let parsed = Url::parse(&req.url).map_err(|e| format!("invalid request URL: {e}"))?;
        let now_s = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let matching: Vec<String> = self
            .cookies
            .iter()
            .filter(|c| Self::cookie_matches_url(c, &parsed, now_s))
            .map(|c| format!("{}={}", c.name, c.value))
            .collect();
        let cookie_count = matching.len();
        if !matching.is_empty() {
            set_header(req, "Cookie", matching.join("; "));
        }
        if let Some(ua) = &self.user_agent {
            set_header(req, "User-Agent", ua.clone());
        }
        if self.is_origin(&parsed) {
            for (k, v) in &self.extra_headers {
                set_header(req, k, v.clone());
            }
        }
        Ok(cookie_count)
    }

    pub fn save_to_file(&self, path: &Path) -> Result<(), String> {
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| format!("serializing session handoff: {e}"))?;
        private_file::write_atomic(path, json.as_bytes())
    }

    pub fn load_from_file(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("reading session handoff {}: {e}", path.display()))?;
        serde_json::from_str(&raw)
            .map_err(|e| format!("parsing session handoff {}: {e}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_enforces_domain_path_and_secure_cookie_scoping() {
        let handoff = SessionHandoff {
            origin_domain: "example.com".into(),
            cookies: vec![
                HandoffCookie {
                    name: "sid".into(),
                    value: "abc".into(),
                    domain: ".example.com".into(),
                    path: "/app".into(),
                    secure: true,
                    http_only: true,
                    expires_unix_s: None,
                },
                HandoffCookie {
                    name: "other".into(),
                    value: "xyz".into(),
                    domain: "other.org".into(),
                    path: "/".into(),
                    secure: false,
                    http_only: false,
                    expires_unix_s: None,
                },
            ],
            user_agent: Some("RustScrapling-Test/1.0".into()),
            extra_headers: BTreeMap::from([("Accept-Language".into(), "ja".into())]),
            captured_at_unix_ms: 1_764_720_000_000,
        };

        // Matching HTTPS subdomain & path attaches `sid` only
        let mut req_ok = HttpRequest::get("https://sub.example.com/app/dashboard");
        assert_eq!(handoff.apply_to_http_request(&mut req_ok).unwrap(), 1);
        assert!(req_ok.headers.get("Cookie").map(String::as_str) == Some("sid=abc"));

        // Plain HTTP must NOT receive secure cookie
        let mut req_http = HttpRequest::get("http://sub.example.com/app/dashboard");
        assert_eq!(handoff.apply_to_http_request(&mut req_http).unwrap(), 0);

        // Unrelated domain must NOT receive `sid`, nor the session's extra headers
        let mut req_evil = HttpRequest::get("https://evil.com/app/dashboard");
        assert_eq!(handoff.apply_to_http_request(&mut req_evil).unwrap(), 0);
        assert!(!req_evil.headers.contains_key("Accept-Language"));
        assert!(req_ok.headers.contains_key("Accept-Language"));

        // A suffix that is not a label boundary is a different site
        let mut req_lookalike = HttpRequest::get("https://notexample.com/app/dashboard");
        assert_eq!(
            handoff.apply_to_http_request(&mut req_lookalike).unwrap(),
            0
        );
        assert!(!req_lookalike.headers.contains_key("Accept-Language"));
    }

    #[test]
    fn cookie_paths_match_on_segment_boundaries() {
        assert!(path_matches("/app", "/app"));
        assert!(path_matches("/app/x", "/app"));
        assert!(path_matches("/app/x", "/app/"));
        assert!(path_matches("/anything", "/"));
        assert!(!path_matches("/apple", "/app"));
        assert!(!path_matches("/", "/app"));
    }

    #[test]
    fn handoff_headers_replace_existing_ones_regardless_of_case() {
        let handoff = SessionHandoff {
            origin_domain: "example.com".into(),
            user_agent: Some("Handoff/1.0".into()),
            ..SessionHandoff::default()
        };
        let mut req = HttpRequest::get("https://example.com/");
        req.headers.insert("user-agent".into(), "Old/0.1".into());
        handoff.apply_to_http_request(&mut req).unwrap();
        let agents: Vec<_> = req
            .headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("user-agent"))
            .collect();
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].1, "Handoff/1.0");
    }
}
