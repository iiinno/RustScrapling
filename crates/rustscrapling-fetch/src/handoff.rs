//! Browser-to-HTTP session handoff (§5.4).
//!
//! Safely transfers domain-scoped cookies, User-Agent, and extra headers from a
//! browser session into the fast HTTP acquisition tier without leaking cookies
//! across unrelated domains or sending expired/HTTPS-only cookies over HTTP.

use rustscrapling_http::HttpRequest;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;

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
        let domain_ok = if cookie.domain.starts_with('.') {
            host_low == dom_low || host_low.ends_with(&format!(".{dom_low}"))
        } else {
            host_low == dom_low
        };
        if !domain_ok {
            return false;
        }
        let req_path = url.path();
        req_path.starts_with(&cookie.path)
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
            req.headers
                .insert("Cookie".to_string(), matching.join("; "));
        }
        if let Some(ua) = &self.user_agent {
            req.headers.insert("User-Agent".to_string(), ua.clone());
        }
        for (k, v) in &self.extra_headers {
            req.headers.insert(k.clone(), v.clone());
        }
        Ok(cookie_count)
    }

    pub fn save_to_file(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("creating handoff dir: {e}"))?;
            }
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| format!("serializing session handoff: {e}"))?;
        std::fs::write(path, json)
            .map_err(|e| format!("writing session handoff {}: {e}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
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

        // Unrelated domain must NOT receive `sid`
        let mut req_evil = HttpRequest::get("https://evil.com/app/dashboard");
        assert_eq!(handoff.apply_to_http_request(&mut req_evil).unwrap(), 0);
    }
}
