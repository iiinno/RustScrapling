//! Cloudflare clearance reused over HTTP (D-049, #69).
//!
//! Chrome that cleared a Cloudflare challenge holds a `cf_clearance` cookie
//! issued to its User-Agent and egress address. Sent with that same agent and
//! egress, the HTTP tier reads the host's later pages in a fraction of a
//! second instead of a browser navigation. Only that one cookie is taken: no
//! login or tracking cookie of the page leaves the browser. Clearances are
//! scoped by `(host, egress)` so changing egress never replays a mismatched
//! clearance, live in memory only, and never serialize or log cookie values
//! or proxy credentials.

use crate::handoff::{HandoffCookie, SessionHandoff};
use rustscrapling_http::{HttpRequest, IpFamily};
use serde_json::Value;
use std::collections::HashMap;
use std::fmt;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use url::Url;

/// The cookie Cloudflare issues once a challenge is passed.
pub const CLEARANCE_COOKIE: &str = "cf_clearance";
/// Canonical egress label for direct (non-proxied) connections.
pub const DIRECT_EGRESS: &str = "direct";

/// Lifetime given to a clearance whose cookie carries no expiry.
const SESSION_CLEARANCE_TTL: Duration = Duration::from_secs(30 * 60);
/// Bound on kept clearances; the one expiring first is dropped first.
const MAX_CLEARANCES: usize = 1024;
/// How long a `(host, egress)` whose fresh clearance was refused goes to the
/// browser only. A clearance tied to another egress address (a rotating proxy)
/// would otherwise cost one refused HTTP request on every page.
const REFUSED_REPLAY_TTL: Duration = Duration::from_secs(60 * 60);

/// Normalize an optional proxy URL or egress label into a credential-free
/// egress key suitable for scoping clearances and diagnostics (#69).
///
/// Any embedded proxy username, password, query string, or fragment is
/// stripped so credentials never enter keys, logs, or debug output.
pub fn normalize_egress(proxy_or_label: Option<&str>) -> String {
    let Some(raw) = proxy_or_label.map(str::trim).filter(|s| !s.is_empty()) else {
        return DIRECT_EGRESS.to_owned();
    };
    if let Ok(mut parsed) = Url::parse(raw) {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        parsed.set_query(None);
        parsed.set_fragment(None);
        let scheme = parsed.scheme().to_ascii_lowercase();
        if let Some(host) = parsed.host_str() {
            let host = host.to_ascii_lowercase();
            return match parsed.port() {
                Some(port) => format!("{scheme}://{host}:{port}"),
                None => format!("{scheme}://{host}"),
            };
        }
    }
    let without_creds = raw.rsplit_once('@').map_or(raw, |(_, host)| host);
    let cleaned = without_creds.trim().to_ascii_lowercase();
    if cleaned.is_empty() {
        DIRECT_EGRESS.to_owned()
    } else {
        cleaned
    }
}

/// One host's Cloudflare clearance, the agent it was issued to, and the
/// credential-free egress identity it belongs to.
#[derive(Clone)]
pub struct Clearance {
    cookie: HandoffCookie,
    user_agent: String,
    egress: String,
    /// Optional IP address family (`ipv4` / `ipv6`) this clearance is bound to (Issue #135).
    ip_family: Option<IpFamily>,
    expires_unix_s: u64,
    /// A replay with it was accepted once. Its later refusal is the
    /// clearance running out; a refusal before that is the replay itself
    /// not working from here.
    worked: bool,
}

impl fmt::Debug for Clearance {
    // The cookie value is a credential for the site; it never reaches a log.
    // `egress` is always credential-free via `normalize_egress`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Clearance")
            .field("domain", &self.cookie.domain)
            .field("egress", &self.egress)
            .field("ip_family", &self.ip_family)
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
                egress: DIRECT_EGRESS.to_owned(),
                ip_family: None,
                expires_unix_s,
                worked: false,
            })
        })
    }

    /// Tag this clearance with the normalized egress identity (proxy URL or
    /// `None` for direct) on which the challenge was cleared (#69).
    pub fn with_egress(mut self, proxy_or_label: Option<&str>) -> Self {
        self.egress = normalize_egress(proxy_or_label);
        self
    }

    /// Tag this clearance with the IP address family (`ipv4` / `ipv6`) on
    /// which the challenge was cleared (Issue #135).
    pub fn with_ip_family(mut self, family: IpFamily) -> Self {
        self.ip_family = Some(family);
        self
    }

    /// Credential-free egress identity this clearance is bound to.
    pub fn egress(&self) -> &str {
        &self.egress
    }

    /// IP address family this clearance is bound to, if known (Issue #135).
    pub fn ip_family(&self) -> Option<IpFamily> {
        self.ip_family
    }

    fn applies_to(&self, url: &Url, egress: &str, ip_family: Option<IpFamily>, now: u64) -> bool {
        self.egress == egress
            && self.ip_family == ip_family
            && self.expires_unix_s > now
            && SessionHandoff::cookie_matches_url(&self.cookie, url, now)
    }

    fn key(&self) -> (String, Option<IpFamily>, String) {
        (
            self.egress.clone(),
            self.ip_family,
            format!(
                "{}{}",
                self.cookie.domain.to_ascii_lowercase(),
                self.cookie.path
            ),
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

/// Clearances keyed by `(egress, ip_family, cookie domain+path)`,
/// `(host, egress, ip_family)` tuples whose replay was refused, and how much
/// text the browser read on each page it read with a clearance (#69, #135).
#[derive(Default)]
pub(crate) struct ClearanceStore {
    clearances: HashMap<(String, Option<IpFamily>, String), Clearance>,
    refused: HashMap<(String, String, Option<IpFamily>), Instant>,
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

    /// `request` with the direct-egress clearance that applies to it, if any.
    #[allow(dead_code)]
    pub(crate) fn prepare(
        &mut self,
        request: &HttpRequest,
    ) -> Option<(HttpRequest, Option<usize>)> {
        self.prepare_for_egress_and_family(request, None, None)
    }

    /// `request` with the clearance that applies to it for `proxy_or_label`, if
    /// any, and the text the browser read on that page, when it read it. A
    /// clearance from a different egress is never replayed (#69).
    #[allow(dead_code)]
    pub(crate) fn prepare_for_egress(
        &mut self,
        request: &HttpRequest,
        proxy_or_label: Option<&str>,
    ) -> Option<(HttpRequest, Option<usize>)> {
        self.prepare_for_egress_and_family(request, proxy_or_label, None)
    }

    /// `request` with the clearance that applies to it for `(proxy_or_label, ip_family)`,
    /// if any. Clearances tied to one IP family never collide with the other (Issue #135).
    pub(crate) fn prepare_for_egress_and_family(
        &mut self,
        request: &HttpRequest,
        proxy_or_label: Option<&str>,
        ip_family: Option<IpFamily>,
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
        let egress = normalize_egress(proxy_or_label);
        let refused_key = (host, egress.clone(), ip_family);
        if let Some(refused_at) = self.refused.get(&refused_key) {
            if refused_at.elapsed() < REFUSED_REPLAY_TTL {
                return None;
            }
            self.refused.remove(&refused_key);
        }
        let now = now_unix_s();
        let clearance = self
            .clearances
            .values()
            .find(|clearance| clearance.applies_to(&url, &egress, ip_family, now))?;
        let mut prepared = request.clone();
        clearance.apply(&mut prepared);
        let rendered = page_key(&request.url).and_then(|page| self.rendered.get(&page).copied());
        Some((prepared, rendered))
    }

    /// The direct-egress replay to `url` was accepted.
    #[allow(dead_code)]
    pub(crate) fn confirm(&mut self, url: &str) {
        self.confirm_for_egress_and_family(url, None, None);
    }

    /// The replay to `url` on `proxy_or_label` was accepted (#69).
    #[allow(dead_code)]
    pub(crate) fn confirm_for_egress(&mut self, url: &str, proxy_or_label: Option<&str>) {
        self.confirm_for_egress_and_family(url, proxy_or_label, None);
    }

    /// The replay to `url` on `(proxy_or_label, ip_family)` was accepted (#69, #135).
    pub(crate) fn confirm_for_egress_and_family(
        &mut self,
        url: &str,
        proxy_or_label: Option<&str>,
        ip_family: Option<IpFamily>,
    ) {
        let Ok(url) = Url::parse(url) else {
            return;
        };
        let egress = normalize_egress(proxy_or_label);
        let now = now_unix_s();
        for clearance in self.clearances.values_mut() {
            if clearance.applies_to(&url, &egress, ip_family, now) {
                clearance.worked = true;
            }
        }
    }

    /// The direct-egress replay to `url` was refused.
    #[allow(dead_code)]
    pub(crate) fn refuse(&mut self, url: &str) {
        self.refuse_for_egress_and_family(url, None, None);
    }

    /// The replay to `url` on `proxy_or_label` was refused (#69).
    #[allow(dead_code)]
    pub(crate) fn refuse_for_egress(&mut self, url: &str, proxy_or_label: Option<&str>) {
        self.refuse_for_egress_and_family(url, proxy_or_label, None);
    }

    /// The replay to `url` on `(proxy_or_label, ip_family)` was refused: its
    /// clearance for that `(egress, ip_family)` is dropped and only
    /// `(host, egress, ip_family)` is rested (#69, #135).
    pub(crate) fn refuse_for_egress_and_family(
        &mut self,
        url: &str,
        proxy_or_label: Option<&str>,
        ip_family: Option<IpFamily>,
    ) {
        let Ok(url) = Url::parse(url) else {
            return;
        };
        let egress = normalize_egress(proxy_or_label);
        let now = now_unix_s();
        let mut ran_out = false;
        self.clearances.retain(|_, clearance| {
            let applies = clearance.applies_to(&url, &egress, ip_family, now);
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
            self.refused.insert(
                (host.to_ascii_lowercase(), egress, ip_family),
                Instant::now(),
            );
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
    fn debug_output_never_shows_the_cookie_value_or_proxy_credentials() {
        let clearance = Clearance::from_cdp_cookies(
            &[cdp_cookie(CLEARANCE_COOKIE, ".example.com")],
            "https://example.com/",
            UA,
        )
        .unwrap()
        .with_egress(Some(
            "http://alice:top-secret-pw@proxy-a.example:8080/path?token=xyz",
        ));
        assert_eq!(clearance.egress(), "http://proxy-a.example:8080");
        let shown = format!("{clearance:?}");
        assert!(!shown.contains("secret-value"), "{shown}");
        assert!(!shown.contains("alice"), "{shown}");
        assert!(!shown.contains("top-secret-pw"), "{shown}");
        assert!(!shown.contains("token=xyz"), "{shown}");
    }

    #[test]
    fn clearances_are_scoped_by_egress_and_never_replayed_across_egresses() {
        let mut store = ClearanceStore::default();
        let mut cookie_a = cdp_cookie(CLEARANCE_COOKIE, ".example.com");
        cookie_a["value"] = json!("token-proxy-a");
        let mut cookie_b = cdp_cookie(CLEARANCE_COOKIE, ".example.com");
        cookie_b["value"] = json!("token-proxy-b");

        let clearance_a = Clearance::from_cdp_cookies(&[cookie_a], "https://example.com/", UA)
            .unwrap()
            .with_egress(Some("http://user:pw@proxy-a.example:8080"));
        let clearance_b = Clearance::from_cdp_cookies(&[cookie_b], "https://example.com/", UA)
            .unwrap()
            .with_egress(Some("http://proxy-b.example:8080"));

        store.store(clearance_a, "https://example.com/", 0);
        store.store(clearance_b, "https://example.com/", 0);
        assert_eq!(store.len(), 2);

        let req = HttpRequest::get("https://example.com/next");
        // Direct egress must not replay either proxy clearance.
        assert!(store.prepare(&req).is_none());
        // Proxy A gets only token-proxy-a.
        let prep_a = store
            .prepare_for_egress(&req, Some("http://proxy-a.example:8080"))
            .unwrap()
            .0;
        assert_eq!(prep_a.headers["Cookie"], "cf_clearance=token-proxy-a");
        // Proxy B gets only token-proxy-b.
        let prep_b = store
            .prepare_for_egress(&req, Some("http://proxy-b.example:8080"))
            .unwrap()
            .0;
        assert_eq!(prep_b.headers["Cookie"], "cf_clearance=token-proxy-b");
        // An unknown egress gets nothing.
        assert!(store
            .prepare_for_egress(&req, Some("http://proxy-c.example:8080"))
            .is_none());

        // Refusing proxy A rests only (example.com, proxy-a) and leaves proxy B intact.
        store.refuse_for_egress(
            "https://example.com/next",
            Some("http://proxy-a.example:8080"),
        );
        assert_eq!(store.len(), 1);
        assert!(store
            .prepare_for_egress(&req, Some("http://proxy-a.example:8080"))
            .is_none());
        assert!(store
            .prepare_for_egress(&req, Some("http://proxy-b.example:8080"))
            .is_some());
    }

    #[test]
    fn clearances_are_isolated_by_ip_family_for_same_host_and_egress() {
        let mut store = ClearanceStore::default();
        let mut cookie_v4 = cdp_cookie(CLEARANCE_COOKIE, ".example.com");
        cookie_v4["value"] = json!("token-ipv4");
        let mut cookie_v6 = cdp_cookie(CLEARANCE_COOKIE, ".example.com");
        cookie_v6["value"] = json!("token-ipv6");

        let clearance_v4 = Clearance::from_cdp_cookies(&[cookie_v4], "https://example.com/", UA)
            .unwrap()
            .with_ip_family(IpFamily::Ipv4);
        let clearance_v6 = Clearance::from_cdp_cookies(&[cookie_v6], "https://example.com/", UA)
            .unwrap()
            .with_ip_family(IpFamily::Ipv6);

        assert_eq!(clearance_v4.ip_family(), Some(IpFamily::Ipv4));
        assert_eq!(clearance_v6.ip_family(), Some(IpFamily::Ipv6));

        store.store(clearance_v4, "https://example.com/", 0);
        store.store(clearance_v6, "https://example.com/", 0);
        assert_eq!(store.len(), 2);

        let req = HttpRequest::get("https://example.com/page");
        // Unscoped lookup does not collide with family-scoped clearances.
        assert!(store.prepare(&req).is_none());

        let prep_v4 = store
            .prepare_for_egress_and_family(&req, None, Some(IpFamily::Ipv4))
            .unwrap()
            .0;
        assert_eq!(prep_v4.headers["Cookie"], "cf_clearance=token-ipv4");

        let prep_v6 = store
            .prepare_for_egress_and_family(&req, None, Some(IpFamily::Ipv6))
            .unwrap()
            .0;
        assert_eq!(prep_v6.headers["Cookie"], "cf_clearance=token-ipv6");

        // Refusing IPv4 rests only (example.com, direct, ipv4) and keeps IPv6 intact.
        store.refuse_for_egress_and_family("https://example.com/page", None, Some(IpFamily::Ipv4));
        assert_eq!(store.len(), 1);
        assert!(store
            .prepare_for_egress_and_family(&req, None, Some(IpFamily::Ipv4))
            .is_none());
        let still_v6 = store
            .prepare_for_egress_and_family(&req, None, Some(IpFamily::Ipv6))
            .unwrap()
            .0;
        assert_eq!(still_v6.headers["Cookie"], "cf_clearance=token-ipv6");
    }
}
