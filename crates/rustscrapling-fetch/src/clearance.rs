//! Cloudflare clearance reused over HTTP (D-049).
//!
//! Chrome that cleared a Cloudflare challenge holds a `cf_clearance` cookie
//! issued to its User-Agent and egress address. Sent with that same agent,
//! the HTTP tier reads the host's later pages in a fraction of a second
//! instead of a browser navigation. Only that one cookie is taken: no login
//! or tracking cookie of the page leaves the browser. Clearances live in
//! memory only and are never serialized, logged or handed to callers.

use crate::handoff::{HandoffCookie, SessionHandoff};
use rustscrapling_http::HttpRequest;
use serde_json::Value;
use std::collections::HashMap;
use std::fmt;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use url::Url;

/// The cookie Cloudflare issues once a challenge is passed.
pub const CLEARANCE_COOKIE: &str = "cf_clearance";

/// Lifetime given to a clearance whose cookie carries no expiry.
const SESSION_CLEARANCE_TTL: Duration = Duration::from_secs(30 * 60);
/// Bound on kept clearances; the one expiring first is dropped first.
const MAX_CLEARANCES: usize = 1024;
/// How long a host whose fresh clearance was refused goes to the browser
/// only. A clearance tied to another egress address (a rotating proxy) would
/// otherwise cost one refused HTTP request on every page.
const REFUSED_REPLAY_TTL: Duration = Duration::from_secs(60 * 60);

/// One host's Cloudflare clearance and the agent it was issued to.
#[derive(Clone)]
pub struct Clearance {
    cookie: HandoffCookie,
    user_agent: String,
    expires_unix_s: u64,
    /// A replay with it was accepted once. Its later refusal is the
    /// clearance running out; a refusal before that is the replay itself
    /// not working from here.
    worked: bool,
}

impl fmt::Debug for Clearance {
    // The cookie value is a credential for the site; it never reaches a log.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Clearance")
            .field("domain", &self.cookie.domain)
            .field("expires_unix_s", &self.expires_unix_s)
            .finish_non_exhaustive()
    }
}

impl Clearance {
    /// The `cf_clearance` cookie among `cookies` (CDP `Storage.getCookies`
    /// entries) that `page_url` would be sent. Cloudflare issues it
    /// partitioned (CHIPS): one partitioned under the page's own site is the
    /// page's, one under another site belongs to an embedding page.
    pub fn from_cdp_cookies(cookies: &[Value], page_url: &str, user_agent: &str) -> Option<Self> {
        let url = Url::parse(page_url).ok()?;
        let now = now_unix_s();
        if user_agent.trim().is_empty() {
            return None;
        }
        cookies.iter().find_map(|entry| {
            if entry.get("name").and_then(Value::as_str) != Some(CLEARANCE_COOKIE)
                || !first_party_partition(entry.get("partitionKey"), &url)
            {
                return None;
            }
            let expires = entry
                .get("expires")
                .and_then(Value::as_f64)
                .filter(|seconds| *seconds > 0.0)
                .map(|seconds| seconds as u64);
            let cookie = HandoffCookie {
                name: CLEARANCE_COOKIE.to_owned(),
                value: entry.get("value")?.as_str()?.to_owned(),
                domain: entry.get("domain")?.as_str()?.to_owned(),
                path: entry
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("/")
                    .to_owned(),
                secure: entry
                    .get("secure")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                http_only: entry
                    .get("httpOnly")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                expires_unix_s: expires,
            };
            if cookie.value.is_empty() || !SessionHandoff::cookie_matches_url(&cookie, &url, now) {
                return None;
            }
            let expires_unix_s = expires.unwrap_or(now + SESSION_CLEARANCE_TTL.as_secs());
            Some(Self {
                cookie,
                user_agent: user_agent.to_owned(),
                expires_unix_s,
                worked: false,
            })
        })
    }

    fn applies_to(&self, url: &Url, now: u64) -> bool {
        self.expires_unix_s > now && SessionHandoff::cookie_matches_url(&self.cookie, url, now)
    }

    fn key(&self) -> String {
        format!(
            "{}{}",
            self.cookie.domain.to_ascii_lowercase(),
            self.cookie.path
        )
    }

    /// The request as Chrome would send it: the clearance next to the
    /// agent it was issued to. Cloudflare refuses it under any other agent.
    fn apply(&self, request: &mut HttpRequest) {
        request.headers.insert(
            "Cookie".to_owned(),
            format!("{}={}", self.cookie.name, self.cookie.value),
        );
        request
            .headers
            .insert("User-Agent".to_owned(), self.user_agent.clone());
    }
}

/// Clearances by cookie domain and path, hosts whose replay was refused, and
/// how much text the browser read on each page it read with a clearance.
#[derive(Default)]
pub(crate) struct ClearanceStore {
    clearances: HashMap<String, Clearance>,
    refused: HashMap<String, Instant>,
    /// Text the browser read, by page (D-048's measure). A replay of that
    /// page that reads as much is the same page, however short it is. The
    /// measure belongs to one page: another page of the host may need
    /// rendering that this one did not.
    rendered: HashMap<String, usize>,
}

/// A page's key in [`ClearanceStore::rendered`]: its URL without a fragment.
fn page_key(url: &str) -> Option<String> {
    let mut url = Url::parse(url).ok()?;
    url.set_fragment(None);
    Some(url.into())
}

impl ClearanceStore {
    /// Keep `clearance`, and the text the browser read on `page_url` with it.
    pub(crate) fn store(&mut self, clearance: Clearance, page_url: &str, rendered_text: usize) {
        if let Some(page) = page_key(page_url) {
            if self.rendered.len() >= MAX_CLEARANCES && !self.rendered.contains_key(&page) {
                // Unordered; any page may go. It only costs that page a replay
                // judged by the general threshold.
                if let Some(other) = self.rendered.keys().next().cloned() {
                    self.rendered.remove(&other);
                }
            }
            self.rendered.insert(page, rendered_text);
        }
        let now = now_unix_s();
        self.clearances.retain(|_, kept| kept.expires_unix_s > now);
        let key = clearance.key();
        if self.clearances.len() >= MAX_CLEARANCES && !self.clearances.contains_key(&key) {
            if let Some(first) = self
                .clearances
                .iter()
                .min_by_key(|(_, kept)| kept.expires_unix_s)
                .map(|(key, _)| key.clone())
            {
                self.clearances.remove(&first);
            }
        }
        self.clearances.insert(key, clearance);
    }

    /// `request` with the clearance that applies to it, if any, and the text
    /// the browser read on that page, when it read it. A request that already
    /// names its own cookies or agent is the caller's and is left alone, as is
    /// anything but a plain GET.
    pub(crate) fn prepare(
        &mut self,
        request: &HttpRequest,
    ) -> Option<(HttpRequest, Option<usize>)> {
        if request.method != "GET" || request.body.is_some() {
            return None;
        }
        if request.headers.keys().any(|name| {
            name.eq_ignore_ascii_case("cookie") || name.eq_ignore_ascii_case("user-agent")
        }) {
            return None;
        }
        let url = Url::parse(&request.url).ok()?;
        let host = url.host_str()?.to_ascii_lowercase();
        if let Some(refused_at) = self.refused.get(&host) {
            if refused_at.elapsed() < REFUSED_REPLAY_TTL {
                return None;
            }
            self.refused.remove(&host);
        }
        let now = now_unix_s();
        let clearance = self
            .clearances
            .values()
            .find(|clearance| clearance.applies_to(&url, now))?;
        let mut prepared = request.clone();
        clearance.apply(&mut prepared);
        let rendered = page_key(&request.url).and_then(|page| self.rendered.get(&page).copied());
        Some((prepared, rendered))
    }

    /// The replay to `url` was accepted.
    pub(crate) fn confirm(&mut self, url: &str) {
        let Ok(url) = Url::parse(url) else {
            return;
        };
        let now = now_unix_s();
        for clearance in self.clearances.values_mut() {
            if clearance.applies_to(&url, now) {
                clearance.worked = true;
            }
        }
    }

    /// The replay to `url` was refused: its clearance is dropped. One that
    /// never worked also sends the host to the browser for a while.
    pub(crate) fn refuse(&mut self, url: &str) {
        let Ok(url) = Url::parse(url) else {
            return;
        };
        let now = now_unix_s();
        let mut ran_out = false;
        self.clearances.retain(|_, clearance| {
            let applies = clearance.applies_to(&url, now);
            ran_out |= applies && clearance.worked;
            !applies
        });
        if ran_out {
            return;
        }
        if let Some(host) = url.host_str() {
            if self.refused.len() >= MAX_CLEARANCES {
                self.refused
                    .retain(|_, at| at.elapsed() < REFUSED_REPLAY_TTL);
            }
            self.refused
                .insert(host.to_ascii_lowercase(), Instant::now());
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.clearances.len()
    }
}

/// Whether a cookie's partition (absent, a site string, or CDP's
/// `{topLevelSite}`) is the page's own site.
fn first_party_partition(partition: Option<&Value>, page: &Url) -> bool {
    let site = match partition {
        None | Some(Value::Null) => return true,
        Some(Value::String(site)) => site.as_str(),
        Some(key) => match key.get("topLevelSite").and_then(Value::as_str) {
            Some(site) => site,
            None => return false,
        },
    };
    let (Ok(site), Some(host)) = (Url::parse(site), page.host_str()) else {
        return false;
    };
    let Some(site_host) = site.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    let site_host = site_host.to_ascii_lowercase();
    site.scheme() == page.scheme()
        && (host == site_host
            || host
                .strip_suffix(&site_host)
                .is_some_and(|prefix| prefix.ends_with('.')))
}

fn now_unix_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const UA: &str = "Mozilla/5.0 (X11; Linux x86_64) Chrome/156.0.0.0 Safari/537.36";

    fn cdp_cookie(name: &str, domain: &str) -> Value {
        json!({"name": name, "value": "secret-value", "domain": domain, "path": "/",
               "expires": (now_unix_s() + 3600) as f64, "secure": true, "httpOnly": true})
    }

    #[test]
    fn only_the_clearance_cookie_for_the_page_is_taken() {
        let cookies = [
            cdp_cookie("session", ".example.com"),
            cdp_cookie(CLEARANCE_COOKIE, ".other.com"),
            cdp_cookie(CLEARANCE_COOKIE, ".example.com"),
        ];
        let clearance =
            Clearance::from_cdp_cookies(&cookies, "https://www.example.com/a", UA).unwrap();
        assert_eq!(clearance.cookie.domain, ".example.com");
        let mut store = ClearanceStore::default();
        store.store(clearance, "https://www.example.com/a", 0);
        let prepared = store
            .prepare(&HttpRequest::get("https://www.example.com/b"))
            .unwrap()
            .0;
        assert_eq!(prepared.headers["Cookie"], "cf_clearance=secret-value");
        assert_eq!(prepared.headers["User-Agent"], UA);
        assert!(store
            .prepare(&HttpRequest::get("https://other.com/"))
            .is_none());
        // Secure: never over plain HTTP.
        assert!(store
            .prepare(&HttpRequest::get("http://www.example.com/"))
            .is_none());
    }

    #[test]
    fn a_clearance_partitioned_under_the_pages_own_site_is_taken() {
        // Cloudflare sets cf_clearance with `Partitioned`; Chrome reports its
        // partition as the page's site (string form after `save_cookies`).
        for key in [
            json!("https://example.com"),
            json!({"topLevelSite": "https://example.com"}),
        ] {
            let mut own = cdp_cookie(CLEARANCE_COOKIE, ".example.com");
            own["partitionKey"] = key;
            assert!(Clearance::from_cdp_cookies(&[own], "https://www.example.com/", UA).is_some());
        }
    }

    #[test]
    fn a_foreign_partitioned_or_expired_clearance_or_one_without_an_agent_is_not_taken() {
        let mut partitioned = cdp_cookie(CLEARANCE_COOKIE, ".example.com");
        partitioned["partitionKey"] = json!({"topLevelSite": "https://embedder.test"});
        assert!(Clearance::from_cdp_cookies(&[partitioned], "https://example.com/", UA).is_none());
        let mut lookalike = cdp_cookie(CLEARANCE_COOKIE, ".example.com");
        lookalike["partitionKey"] = json!("https://ample.com");
        assert!(Clearance::from_cdp_cookies(&[lookalike], "https://example.com/", UA).is_none());
        let mut expired = cdp_cookie(CLEARANCE_COOKIE, ".example.com");
        expired["expires"] = json!((now_unix_s() - 10) as f64);
        assert!(Clearance::from_cdp_cookies(&[expired], "https://example.com/", UA).is_none());
        let fresh = cdp_cookie(CLEARANCE_COOKIE, ".example.com");
        assert!(Clearance::from_cdp_cookies(&[fresh], "https://example.com/", " ").is_none());
    }

    #[test]
    fn the_callers_own_cookie_agent_or_method_is_never_overridden() {
        let mut store = ClearanceStore::default();
        store.store(
            Clearance::from_cdp_cookies(
                &[cdp_cookie(CLEARANCE_COOKIE, ".example.com")],
                "https://example.com/",
                UA,
            )
            .unwrap(),
            "https://example.com/",
            0,
        );
        let url = "https://example.com/";
        assert!(store
            .prepare(&HttpRequest::get(url).header("cookie", "mine=1"))
            .is_none());
        assert!(store
            .prepare(&HttpRequest::get(url).header("User-Agent", "mine"))
            .is_none());
        assert!(store
            .prepare(&HttpRequest::new("POST", url).body(b"x".to_vec()))
            .is_none());
        assert!(store.prepare(&HttpRequest::get(url)).is_some());
    }

    #[test]
    fn a_clearance_that_ran_out_is_dropped_without_resting_the_host() {
        let mut store = ClearanceStore::default();
        let mint = || {
            Clearance::from_cdp_cookies(
                &[cdp_cookie(CLEARANCE_COOKIE, ".example.com")],
                "https://example.com/",
                UA,
            )
            .unwrap()
        };
        store.store(mint(), "https://example.com/", 0);
        store.confirm("https://example.com/");
        store.refuse("https://example.com/x");
        assert_eq!(store.len(), 0);
        store.store(mint(), "https://example.com/", 0);
        assert!(store
            .prepare(&HttpRequest::get("https://example.com/"))
            .is_some());
    }

    #[test]
    fn a_fresh_clearance_refused_drops_it_and_rests_the_host() {
        let mut store = ClearanceStore::default();
        let mint = || {
            Clearance::from_cdp_cookies(
                &[cdp_cookie(CLEARANCE_COOKIE, ".example.com")],
                "https://example.com/",
                UA,
            )
            .unwrap()
        };
        store.store(mint(), "https://example.com/", 0);
        store.refuse("https://example.com/x");
        assert_eq!(store.len(), 0);
        // A fresh clearance is kept, but the host is not replayed for a while.
        store.store(mint(), "https://example.com/", 0);
        assert!(store
            .prepare(&HttpRequest::get("https://example.com/"))
            .is_none());
    }

    #[test]
    fn debug_output_never_shows_the_cookie_value() {
        let clearance = Clearance::from_cdp_cookies(
            &[cdp_cookie(CLEARANCE_COOKIE, ".example.com")],
            "https://example.com/",
            UA,
        )
        .unwrap();
        let shown = format!("{clearance:?}");
        assert!(!shown.contains("secret-value"), "{shown}");
    }
}
