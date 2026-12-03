//! Clearance Mint vault: harvest WAF/anti-bot clearance cookies (e.g.
//! `cf_clearance`, `datadome`, `_abck`) and matching User-Agent after a browser
//! tier solves a challenge, then reuse them on the fast Rust HTTP (`wreq`)
//! tier until they expire or are rejected.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustscrapling_http::HttpRequest;
use tokio::sync::Mutex;

use crate::FetchResponse;

/// Internal handoff header carrying browser-harvested clearance cookies from a
/// [`crate::BrowserBackend`] to [`crate::Fetcher`]. Always stripped before a
/// response is returned to callers.
pub const CLEARANCE_COOKIE_HEADER: &str = "x-rustscrapling-clearance-cookie";

/// Internal handoff header carrying the User-Agent used when the clearance was
/// minted, so HTTP replays match the browser's identity. Always stripped.
pub const CLEARANCE_UA_HEADER: &str = "x-rustscrapling-clearance-ua";

/// Known anti-bot / WAF clearance cookie names worth minting into HTTP replays.
pub const CLEARANCE_COOKIE_NAMES: &[&str] = &[
    "cf_clearance",
    "__cf_bm",
    "cf_chl_2",
    "datadome",
    "_abck",
    "bm_sz",
    "_px3",
    "_px2",
];

/// Conservative default lifetime for a minted clearance (15 minutes).
pub const DEFAULT_CLEARANCE_TTL: Duration = Duration::from_secs(15 * 60);

const MAX_VAULT_ENTRIES: usize = 256;

#[derive(Clone, Debug)]
pub struct ClearanceEntry {
    pub cookie_header: String,
    pub user_agent: Option<String>,
    pub expires: Instant,
}

impl ClearanceEntry {
    pub fn new(cookie_header: String, user_agent: Option<String>, ttl: Duration) -> Self {
        Self {
            cookie_header,
            user_agent,
            expires: Instant::now() + ttl,
        }
    }

    pub fn is_valid(&self) -> bool {
        self.expires > Instant::now() && !self.cookie_header.is_empty()
    }
}

/// Thread-safe, bounded per-host cache of minted WAF clearances.
#[derive(Clone, Default)]
pub struct ClearanceVault {
    entries: Arc<Mutex<HashMap<String, ClearanceEntry>>>,
}

impl ClearanceVault {
    pub fn new() -> Self {
        Self::default()
    }

    /// Look up a valid clearance for `host` (exact match first, then parent
    /// domain suffix such as `www.example.com` -> `example.com`).
    pub async fn lookup(&self, host: &str) -> Option<ClearanceEntry> {
        let normalized = normalize_host(host);
        let mut map = self.entries.lock().await;
        let now = Instant::now();
        map.retain(|_, entry| entry.expires > now);
        if let Some(entry) = map.get(&normalized) {
            return Some(entry.clone());
        }
        let mut rest = normalized.as_str();
        while let Some((_, parent)) = rest.split_once('.') {
            if !parent.contains('.') {
                break;
            }
            if let Some(entry) = map.get(parent) {
                return Some(entry.clone());
            }
            rest = parent;
        }
        None
    }

    /// Store or refresh a clearance entry for `host`.
    pub async fn store(&self, host: &str, entry: ClearanceEntry) {
        if !entry.is_valid() {
            return;
        }
        let normalized = normalize_host(host);
        let mut map = self.entries.lock().await;
        let now = Instant::now();
        map.retain(|_, existing| existing.expires > now);
        if map.len() >= MAX_VAULT_ENTRIES && !map.contains_key(&normalized) {
            if let Some(oldest_key) = map
                .iter()
                .min_by_key(|(_, v)| v.expires)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            }
        }
        map.insert(normalized, entry);
    }

    /// Remove any cached clearance matching `host` (e.g. when a replayed HTTP
    /// request is rejected with 403/Blocked).
    pub async fn invalidate(&self, host: &str) {
        let normalized = normalize_host(host);
        let mut map = self.entries.lock().await;
        map.remove(&normalized);
        let mut rest = normalized.as_str();
        while let Some((_, parent)) = rest.split_once('.') {
            if !parent.contains('.') {
                break;
            }
            map.remove(parent);
            rest = parent;
        }
    }

    /// Inject a cached clearance (`Cookie` and matching `User-Agent`) into
    /// `req` when present, without overwriting caller-supplied headers.
    /// Returns `true` if a clearance was applied.
    pub async fn apply_to_request(&self, host: &str, req: &mut HttpRequest) -> bool {
        let Some(entry) = self.lookup(host).await else {
            return false;
        };
        let has_cookie = req.headers.keys().any(|k| k.eq_ignore_ascii_case("cookie"));
        if !has_cookie {
            req.headers
                .insert("Cookie".into(), entry.cookie_header.clone());
        }
        if let Some(ua) = &entry.user_agent {
            let has_ua = req
                .headers
                .keys()
                .any(|k| k.eq_ignore_ascii_case("user-agent"));
            if !has_ua {
                req.headers.insert("User-Agent".into(), ua.clone());
            }
        }
        true
    }

    /// Harvest clearance cookies and User-Agent from a browser response,
    /// stripping internal handoff headers before returning to callers.
    pub async fn harvest_from_response(&self, host: &str, response: &mut FetchResponse) -> bool {
        let mut explicit_cookie: Option<String> = None;
        let mut explicit_ua: Option<String> = None;
        let mut set_cookies: Vec<String> = Vec::new();

        response.headers.retain(|(name, value)| {
            if name.eq_ignore_ascii_case(CLEARANCE_COOKIE_HEADER) {
                if !value.trim().is_empty() {
                    explicit_cookie = Some(value.trim().to_owned());
                }
                return false;
            }
            if name.eq_ignore_ascii_case(CLEARANCE_UA_HEADER) {
                if !value.trim().is_empty() {
                    explicit_ua = Some(value.trim().to_owned());
                }
                return false;
            }
            if name.eq_ignore_ascii_case("set-cookie") {
                set_cookies.push(value.clone());
            }
            true
        });

        let cookie_header =
            explicit_cookie.or_else(|| extract_clearance_from_set_cookies(&set_cookies));
        let Some(cookie_header) = cookie_header else {
            return false;
        };
        self.store(
            host,
            ClearanceEntry::new(cookie_header, explicit_ua, DEFAULT_CLEARANCE_TTL),
        )
        .await;
        true
    }
}

/// True when `cookie_name` is a recognized WAF/anti-bot clearance cookie.
pub fn is_clearance_cookie_name(cookie_name: &str) -> bool {
    let name = cookie_name.trim();
    CLEARANCE_COOKIE_NAMES
        .iter()
        .any(|known| name.eq_ignore_ascii_case(known))
}

/// True when a cookie's `domain` attribute applies to `host`.
pub fn cookie_domain_matches(cookie_domain: &str, host: &str) -> bool {
    let dom = cookie_domain
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase();
    let host = normalize_host(host);
    if dom.is_empty() || host.is_empty() {
        return false;
    }
    host == dom || host.ends_with(&format!(".{dom}"))
}

fn extract_clearance_from_set_cookies(set_cookies: &[String]) -> Option<String> {
    let mut pairs = Vec::new();
    let mut has_clearance = false;
    for raw in set_cookies {
        let Some(first) = raw.split(';').next() else {
            continue;
        };
        let Some((name, value)) = first.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if name.is_empty() || value.is_empty() {
            continue;
        }
        if is_clearance_cookie_name(name) {
            has_clearance = true;
            pairs.push(format!("{name}={value}"));
        }
    }
    if has_clearance && !pairs.is_empty() {
        Some(pairs.join("; "))
    } else {
        None
    }
}

fn normalize_host(host: &str) -> String {
    host.trim().trim_end_matches('.').to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_clearance_cookies_and_domain_suffixes() {
        assert!(is_clearance_cookie_name("cf_clearance"));
        assert!(is_clearance_cookie_name("CF_CLEARANCE"));
        assert!(is_clearance_cookie_name("datadome"));
        assert!(is_clearance_cookie_name("_abck"));
        assert!(!is_clearance_cookie_name("session_id"));

        assert!(cookie_domain_matches(".example.com", "www.example.com"));
        assert!(cookie_domain_matches("example.com", "example.com"));
        assert!(!cookie_domain_matches("example.com", "notexample.com"));
    }

    #[tokio::test]
    async fn vault_stores_replays_and_invalidates_clearances() {
        let vault = ClearanceVault::new();
        vault
            .store(
                "example.com",
                ClearanceEntry::new(
                    "cf_clearance=abc123".into(),
                    Some("Mozilla/5.0 Test".into()),
                    Duration::from_secs(60),
                ),
            )
            .await;

        // Subdomain lookup inherits parent domain clearance.
        let mut req = HttpRequest::get("https://www.example.com/article");
        assert!(vault.apply_to_request("www.example.com", &mut req).await);
        assert_eq!(
            req.headers.get("Cookie").map(String::as_str),
            Some("cf_clearance=abc123")
        );
        assert_eq!(
            req.headers.get("User-Agent").map(String::as_str),
            Some("Mozilla/5.0 Test")
        );

        vault.invalidate("www.example.com").await;
        assert!(vault.lookup("example.com").await.is_none());
    }
}
