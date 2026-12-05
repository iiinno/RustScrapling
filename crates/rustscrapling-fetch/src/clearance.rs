//! Multi-WAF clearance reused over HTTP (D-049, #69, #130).
//!
//! A browser that cleared a WAF challenge holds vendor-specific clearance
//! cookies issued to its User-Agent / Chrome version and egress address:
//! - Cloudflare: `cf_clearance`
//! - Akamai: `_abck`, `bm_sz`, `ak_bmsc`, `bm_sv`
//! - DataDome: `datadome`
//! - PerimeterX: `_px3`, `_pxvid`, `_pxhd`
//! - AWS WAF: `aws-waf-token`
//! - Incapsula / Imperva: `reese84`, `incap_ses_*`, `visid_incap_*`
//!
//! Sent with that same User-Agent / Chrome version alignment and egress, the
//! HTTP tier reads the host's later pages in a fraction of a second instead of
//! a browser navigation. Only recognized WAF clearance cookies are taken: no
//! login or tracking cookie of the page leaves the browser. Clearances are
//! scoped by `(host, egress, vendor)` so changing egress never replays a
//! mismatched clearance, live in memory only, and never serialize, display, or
//! log raw cookie values or proxy credentials.

use crate::handoff::{HandoffCookie, SessionHandoff};
use crate::waf::WafVendor;
use rustscrapling_http::{HttpRequest, IpFamily};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::fmt;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use url::Url;

/// The cookie Cloudflare issues once a challenge is passed.
pub const CLEARANCE_COOKIE: &str = "cf_clearance";
/// Canonical egress label for direct (non-proxied) connections.
pub const DIRECT_EGRESS: &str = "direct";
/// Placeholder emitted whenever clearance secrets would otherwise be formatted.
const REDACTED: &str = "[REDACTED]";

/// Lifetime given to a clearance whose cookie carries no expiry.
const SESSION_CLEARANCE_TTL: Duration = Duration::from_secs(30 * 60);
/// Bound on kept clearances; the one expiring first is dropped first.
const MAX_CLEARANCES: usize = 1024;
/// How long a `(host, egress)` whose fresh clearance was refused goes to the
/// browser only. A clearance tied to another egress address (a rotating proxy)
/// would otherwise cost one refused HTTP request on every page.
const REFUSED_REPLAY_TTL: Duration = Duration::from_secs(60 * 60);

/// Canonical vendor priority order when extracting bundles from a cookie jar.
const VENDOR_ORDER: [WafVendor; 6] = [
    WafVendor::Cloudflare,
    WafVendor::Akamai,
    WafVendor::DataDome,
    WafVendor::PerimeterX,
    WafVendor::AwsWaf,
    WafVendor::Incapsula,
];

/// Map a cookie name to its WAF vendor if it is a recognized clearance cookie (#130).
pub fn clearance_cookie_vendor(name: &str) -> Option<WafVendor> {
    let lower = name.trim().to_ascii_lowercase();
    match lower.as_str() {
        "cf_clearance" => Some(WafVendor::Cloudflare),
        "_abck" | "bm_sz" | "ak_bmsc" | "bm_sv" => Some(WafVendor::Akamai),
        "datadome" => Some(WafVendor::DataDome),
        "_px3" | "_pxvid" | "_pxhd" => Some(WafVendor::PerimeterX),
        "aws-waf-token" => Some(WafVendor::AwsWaf),
        "reese84" => Some(WafVendor::Incapsula),
        _ if lower.starts_with("incap_ses_") && lower.len() > "incap_ses_".len() => {
            Some(WafVendor::Incapsula)
        }
        _ if lower.starts_with("visid_incap_") && lower.len() > "visid_incap_".len() => {
            Some(WafVendor::Incapsula)
        }
        _ => None,
    }
}

/// Whether `name` is a recognized WAF clearance cookie (#130).
pub fn is_clearance_cookie(name: &str) -> bool {
    clearance_cookie_vendor(name).is_some()
}

/// Extract the Chrome/Chromium version string (e.g. `156.0.0.0`) from a User-Agent.
pub fn extract_chrome_version(user_agent: &str) -> Option<String> {
    for token in ["Chrome/", "Chromium/", "CriOS/"] {
        if let Some(pos) = user_agent.find(token) {
            let rest = &user_agent[pos + token.len()..];
            let version: String = rest
                .chars()
                .take_while(|ch| ch.is_ascii_digit() || *ch == '.')
                .collect();
            if version
                .split('.')
                .next()
                .is_some_and(|major| !major.is_empty() && major.chars().all(|c| c.is_ascii_digit()))
            {
                return Some(version);
            }
        }
    }
    None
}

/// Extract the Chrome major version (e.g. `156`) from a User-Agent.
pub fn extract_chrome_major(user_agent: &str) -> Option<String> {
    extract_chrome_version(user_agent)
        .and_then(|version| version.split('.').next().map(str::to_owned))
}

fn sec_ch_ua_platform(user_agent: &str) -> Option<&'static str> {
    if user_agent.contains("Windows") {
        Some("\"Windows\"")
    } else if user_agent.contains("Android") {
        Some("\"Android\"")
    } else if user_agent.contains("Macintosh") || user_agent.contains("Mac OS X") {
        Some("\"macOS\"")
    } else if user_agent.contains("Linux") {
        Some("\"Linux\"")
    } else {
        None
    }
}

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

/// Key scoping a clearance bundle in [`ClearanceStore`]: `(host, egress, vendor)`.
#[derive(Debug, Clone, Eq, PartialEq, Hash)]
struct ClearanceKey {
    host: String,
    egress: String,
    ip_family: Option<IpFamily>,
    vendor: WafVendor,
}

/// One host's WAF clearance bundle, the browser agent / Chrome version it was
/// issued to, and the credential-free egress identity it belongs to (#69, #130).
#[derive(Clone)]
pub struct Clearance {
    vendor: WafVendor,
    host: String,
    cookies: Vec<HandoffCookie>,
    user_agent: String,
    chrome_version: Option<String>,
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
    // Cookie values are credentials for the site; they never reach logs or debug output.
    // `egress` is always credential-free via `normalize_egress`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let cookie_names = self.cookie_names();
        f.debug_struct("Clearance")
            .field("vendor", &self.vendor)
            .field("host", &self.host)
            .field("egress", &self.egress)
            .field("ip_family", &self.ip_family)
            .field("chrome_version", &self.chrome_version)
            .field("cookie_names", &cookie_names)
            .field("cookie_values", &REDACTED)
            .field("expires_unix_s", &self.expires_unix_s)
            .finish_non_exhaustive()
    }
}

impl fmt::Display for Clearance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names = self.cookie_names().join(",");
        write!(
            f,
            "Clearance(vendor={}, host={}, egress={}, cookies=[{}], values={}, expires_unix_s={})",
            self.vendor, self.host, self.egress, names, REDACTED, self.expires_unix_s
        )
    }
}

impl Serialize for Clearance {
    // Strictly redacted JSON representation: never emits raw cookie values.
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        #[derive(Serialize)]
        struct RedactedClearance<'a> {
            vendor: WafVendor,
            host: &'a str,
            egress: &'a str,
            chrome_version: Option<&'a str>,
            cookie_names: Vec<&'a str>,
            cookie_count: usize,
            cookie_values: &'static str,
            expires_unix_s: u64,
        }

        RedactedClearance {
            vendor: self.vendor,
            host: &self.host,
            egress: &self.egress,
            chrome_version: self.chrome_version.as_deref(),
            cookie_names: self.cookie_names(),
            cookie_count: self.cookies.len(),
            cookie_values: REDACTED,
            expires_unix_s: self.expires_unix_s,
        }
        .serialize(serializer)
    }
}

impl Clearance {
    /// Extract the primary WAF clearance bundle among `cookies` (CDP
    /// `Storage.getCookies` entries) that `page_url` would be sent.
    ///
    /// Supports Cloudflare (`cf_clearance`), Akamai (`_abck`, `bm_sz`,
    /// `ak_bmsc`, `bm_sv`), DataDome (`datadome`), PerimeterX (`_px3`,
    /// `_pxvid`, `_pxhd`), AWS WAF (`aws-waf-token`), and Incapsula / Imperva
    /// (`reese84`, `incap_ses_*`, `visid_incap_*`).
    ///
    /// Partitioned cookies (CHIPS) are accepted only when partitioned under the
    /// page's own site.
    pub fn from_cdp_cookies(cookies: &[Value], page_url: &str, user_agent: &str) -> Option<Self> {
        Self::from_cdp_cookies_by_vendor(cookies, page_url, user_agent)
            .into_iter()
            .next()
    }

    /// Extract all per-vendor WAF clearance bundles among `cookies` matching
    /// `page_url`.
    pub fn from_cdp_cookies_by_vendor(
        cookies: &[Value],
        page_url: &str,
        user_agent: &str,
    ) -> Vec<Self> {
        let Ok(url) = Url::parse(page_url) else {
            return Vec::new();
        };
        let Some(host) = url.host_str().map(str::to_ascii_lowercase) else {
            return Vec::new();
        };
        if user_agent.trim().is_empty() {
            return Vec::new();
        }
        let now = now_unix_s();
        let chrome_version = extract_chrome_version(user_agent);
        let mut grouped: HashMap<WafVendor, Vec<HandoffCookie>> = HashMap::new();

        for entry in cookies {
            let Some(name) = entry.get("name").and_then(Value::as_str) else {
                continue;
            };
            let Some(vendor) = clearance_cookie_vendor(name) else {
                continue;
            };
            if !first_party_partition(entry.get("partitionKey"), &url) {
                continue;
            }
            let Some(value) = entry.get("value").and_then(Value::as_str) else {
                continue;
            };
            let Some(domain) = entry.get("domain").and_then(Value::as_str) else {
                continue;
            };
            let expires = entry
                .get("expires")
                .and_then(Value::as_f64)
                .filter(|seconds| *seconds > 0.0)
                .map(|seconds| seconds as u64);
            let cookie = HandoffCookie {
                name: name.to_owned(),
                value: value.to_owned(),
                domain: domain.to_owned(),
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
                continue;
            }
            grouped.entry(vendor).or_default().push(cookie);
        }

        let mut bundles = Vec::new();
        for vendor in VENDOR_ORDER {
            let Some(raw_cookies) = grouped.remove(&vendor) else {
                continue;
            };
            // Deduplicate by (name_lower, domain_lower, path), keeping the latest entry.
            let mut deduped: HashMap<(String, String, String), HandoffCookie> = HashMap::new();
            for cookie in raw_cookies {
                let key = (
                    cookie.name.to_ascii_lowercase(),
                    cookie.domain.to_ascii_lowercase(),
                    cookie.path.clone(),
                );
                deduped.insert(key, cookie);
            }
            let mut bundle_cookies: Vec<HandoffCookie> = deduped.into_values().collect();
            bundle_cookies.sort_by(|a, b| {
                a.name
                    .cmp(&b.name)
                    .then_with(|| a.domain.cmp(&b.domain))
                    .then_with(|| a.path.cmp(&b.path))
            });
            let expires_unix_s = bundle_cookies
                .iter()
                .map(|c| {
                    c.expires_unix_s
                        .unwrap_or(now + SESSION_CLEARANCE_TTL.as_secs())
                })
                .min()
                .unwrap_or(now + SESSION_CLEARANCE_TTL.as_secs());

            bundles.push(Self {
                vendor,
                host: host.clone(),
                cookies: bundle_cookies,
                user_agent: user_agent.to_owned(),
                chrome_version: chrome_version.clone(),
                egress: DIRECT_EGRESS.to_owned(),
                ip_family: None,
                expires_unix_s,
                worked: false,
            });
        }
        bundles
    }

    /// Tag this clearance with the normalized egress identity (proxy URL or
    /// `None` for direct) on which the challenge was cleared (#69).
    pub fn with_egress(mut self, proxy_or_label: Option<&str>) -> Self {
        self.egress = normalize_egress(proxy_or_label);
        self
    }

    /// WAF vendor this clearance bundle belongs to.
    pub fn vendor(&self) -> WafVendor {
        self.vendor
    }

    /// Lowercase host the clearance was captured on.
    pub fn host(&self) -> &str {
        &self.host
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

    /// Exact browser User-Agent this clearance was issued to.
    pub fn user_agent(&self) -> &str {
        &self.user_agent
    }

    /// Parsed Chrome/Chromium version (e.g. `"156.0.0.0"`), if present in `user_agent`.
    pub fn chrome_version(&self) -> Option<&str> {
        self.chrome_version.as_deref()
    }

    /// Parsed Chrome/Chromium major version (e.g. `"156"`), if present in `user_agent`.
    pub fn chrome_major_version(&self) -> Option<&str> {
        self.chrome_version
            .as_deref()
            .and_then(|v| v.split('.').next())
            .filter(|major| !major.is_empty())
    }

    /// Names of the clearance cookies held in this bundle (never values).
    pub fn cookie_names(&self) -> Vec<&str> {
        self.cookies.iter().map(|c| c.name.as_str()).collect()
    }

    /// Number of clearance cookies in this bundle.
    pub fn cookie_count(&self) -> usize {
        self.cookies.len()
    }

    /// IP address family this clearance is bound to, if known (Issue #135).
    pub fn ip_family(&self) -> Option<IpFamily> {
        self.ip_family
    }

    fn applies_to(&self, url: &Url, egress: &str, ip_family: Option<IpFamily>, now: u64) -> bool {
        self.egress == egress
            && self.ip_family == ip_family
            && self.expires_unix_s > now
            && self
                .cookies
                .iter()
                .any(|cookie| SessionHandoff::cookie_matches_url(cookie, url, now))
    }

    fn key(&self) -> ClearanceKey {
        ClearanceKey {
            host: self.host.clone(),
            egress: self.egress.clone(),
            ip_family: self.ip_family,
            vendor: self.vendor,
        }
    }

    /// Apply the clearance bundle and aligned User-Agent / Chrome Client Hints
    /// to `request` so HTTP replay matches the browser that solved the challenge.
    fn apply(&self, url: &Url, now: u64, request: &mut HttpRequest) -> bool {
        let pairs: Vec<String> = self
            .cookies
            .iter()
            .filter(|cookie| SessionHandoff::cookie_matches_url(cookie, url, now))
            .map(|cookie| format!("{}={}", cookie.name, cookie.value))
            .collect();
        if pairs.is_empty() {
            return false;
        }
        request
            .headers
            .insert("Cookie".to_owned(), pairs.join("; "));
        request
            .headers
            .insert("User-Agent".to_owned(), self.user_agent.clone());

        if let Some(major) = self.chrome_major_version() {
            if !request
                .headers
                .keys()
                .any(|k| k.eq_ignore_ascii_case("sec-ch-ua"))
            {
                request.headers.insert(
                    "Sec-CH-UA".to_owned(),
                    format!(
                        "\"Chromium\";v=\"{major}\", \"Google Chrome\";v=\"{major}\", \"Not-A.Brand\";v=\"99\""
                    ),
                );
            }
            if !request
                .headers
                .keys()
                .any(|k| k.eq_ignore_ascii_case("sec-ch-ua-mobile"))
            {
                let mobile = if self.user_agent.contains("Mobile") {
                    "?1"
                } else {
                    "?0"
                };
                request
                    .headers
                    .insert("Sec-CH-UA-Mobile".to_owned(), mobile.to_owned());
            }
            if let Some(platform) = sec_ch_ua_platform(&self.user_agent) {
                if !request
                    .headers
                    .keys()
                    .any(|k| k.eq_ignore_ascii_case("sec-ch-ua-platform"))
                {
                    request
                        .headers
                        .insert("Sec-CH-UA-Platform".to_owned(), platform.to_owned());
                }
            }
        }
        true
    }
}

/// Clearances keyed by `(host, egress, ip_family, vendor)`,
/// `(host, egress, ip_family)` tuples whose replay was refused, and how much
/// text the browser read on each page it read with a clearance (#69, #130, #135).
#[derive(Default)]
pub(crate) struct ClearanceStore {
    clearances: HashMap<ClearanceKey, Clearance>,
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
    ) -> Option<(HttpRequest, Option<usize>, WafVendor)> {
        self.prepare_for_egress_and_family(request, None, None)
    }

    /// `request` with the clearance that applies to it for `proxy_or_label`, if
    /// any, the text the browser read on that page, and the clearance's WAF
    /// vendor. A clearance from a different egress is never replayed (#69, #130).
    #[allow(dead_code)]
    pub(crate) fn prepare_for_egress(
        &mut self,
        request: &HttpRequest,
        proxy_or_label: Option<&str>,
    ) -> Option<(HttpRequest, Option<usize>, WafVendor)> {
        self.prepare_for_egress_and_family(request, proxy_or_label, None)
    }

    /// `request` with the clearance that applies to it for `(proxy_or_label, ip_family)`,
    /// if any. Clearances tied to one IP family never collide with the other (Issue #135).
    pub(crate) fn prepare_for_egress_and_family(
        &mut self,
        request: &HttpRequest,
        proxy_or_label: Option<&str>,
        ip_family: Option<IpFamily>,
    ) -> Option<(HttpRequest, Option<usize>, WafVendor)> {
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
        let refused_key = (host.clone(), egress.clone(), ip_family);
        if let Some(refused_at) = self.refused.get(&refused_key) {
            if refused_at.elapsed() < REFUSED_REPLAY_TTL {
                return None;
            }
            self.refused.remove(&refused_key);
        }
        let now = now_unix_s();
        // Prefer an exact-host match first, then fall back to any domain-matching clearance.
        let clearance = self
            .clearances
            .values()
            .find(|c| c.host == host && c.applies_to(&url, &egress, ip_family, now))
            .or_else(|| {
                self.clearances
                    .values()
                    .find(|c| c.applies_to(&url, &egress, ip_family, now))
            })?;
        let mut prepared = request.clone();
        if !clearance.apply(&url, now, &mut prepared) {
            return None;
        }
        let rendered = page_key(&request.url).and_then(|page| self.rendered.get(&page).copied());
        Some((prepared, rendered, clearance.vendor))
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

    /// The replay to `url` on `proxy_or_label` was refused: its clearance for
    /// that egress is immediately evicted. One that never worked rests only
    /// `(host, egress)` without affecting other egresses (#69, #130).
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
        cdp_cookie_val(name, "secret-value", domain)
    }

    fn cdp_cookie_val(name: &str, value: &str, domain: &str) -> Value {
        json!({"name": name, "value": value, "domain": domain, "path": "/",
               "expires": (now_unix_s() + 3600) as f64, "secure": true, "httpOnly": true})
    }

    #[test]
    fn recognizes_all_supported_waf_clearance_cookie_names() {
        assert_eq!(
            clearance_cookie_vendor("cf_clearance"),
            Some(WafVendor::Cloudflare)
        );
        for name in ["_abck", "bm_sz", "ak_bmsc", "bm_sv"] {
            assert_eq!(clearance_cookie_vendor(name), Some(WafVendor::Akamai));
            assert!(is_clearance_cookie(name));
        }
        assert_eq!(
            clearance_cookie_vendor("datadome"),
            Some(WafVendor::DataDome)
        );
        for name in ["_px3", "_pxvid", "_pxhd"] {
            assert_eq!(clearance_cookie_vendor(name), Some(WafVendor::PerimeterX));
        }
        assert_eq!(
            clearance_cookie_vendor("aws-waf-token"),
            Some(WafVendor::AwsWaf)
        );
        for name in ["reese84", "incap_ses_1234_567890", "visid_incap_567890"] {
            assert_eq!(clearance_cookie_vendor(name), Some(WafVendor::Incapsula));
        }
        for non_clearance in ["session", "PHPSESSID", "_ga", "incap_ses_", "visid_incap_"] {
            assert_eq!(clearance_cookie_vendor(non_clearance), None);
            assert!(!is_clearance_cookie(non_clearance));
        }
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
        assert_eq!(clearance.vendor(), WafVendor::Cloudflare);
        assert_eq!(clearance.host(), "www.example.com");
        assert_eq!(clearance.cookie_names(), vec!["cf_clearance"]);
        let mut store = ClearanceStore::default();
        store.store(clearance, "https://www.example.com/a", 0);
        let (prepared, _, vendor) = store
            .prepare(&HttpRequest::get("https://www.example.com/b"))
            .unwrap();
        assert_eq!(vendor, WafVendor::Cloudflare);
        assert_eq!(prepared.headers["Cookie"], "cf_clearance=secret-value");
        assert_eq!(prepared.headers["User-Agent"], UA);
        assert_eq!(
            prepared.headers["Sec-CH-UA"],
            "\"Chromium\";v=\"156\", \"Google Chrome\";v=\"156\", \"Not-A.Brand\";v=\"99\""
        );
        assert_eq!(prepared.headers["Sec-CH-UA-Platform"], "\"Linux\"");
        assert_eq!(prepared.headers["Sec-CH-UA-Mobile"], "?0");
        assert!(store
            .prepare(&HttpRequest::get("https://other.com/"))
            .is_none());
        // Secure: never over plain HTTP.
        assert!(store
            .prepare(&HttpRequest::get("http://www.example.com/"))
            .is_none());
    }

    #[test]
    fn multi_cookie_bundles_are_captured_and_replayed_for_all_non_cloudflare_wafs() {
        // Akamai multi-cookie bundle
        let akamai_cookies = [
            cdp_cookie_val("session_id", "ignore-me", ".shop.example"),
            cdp_cookie_val("_abck", "abck-tok", ".shop.example"),
            cdp_cookie_val("bm_sz", "bmsz-tok", ".shop.example"),
            cdp_cookie_val("ak_bmsc", "akbmsc-tok", ".shop.example"),
            cdp_cookie_val("bm_sv", "bmsv-tok", ".shop.example"),
        ];
        let akamai =
            Clearance::from_cdp_cookies(&akamai_cookies, "https://www.shop.example/p", UA).unwrap();
        assert_eq!(akamai.vendor(), WafVendor::Akamai);
        assert_eq!(
            akamai.cookie_names(),
            vec!["_abck", "ak_bmsc", "bm_sv", "bm_sz"]
        );

        // DataDome
        let dd_cookies = [cdp_cookie_val("datadome", "dd-tok", ".dd.example")];
        let dd = Clearance::from_cdp_cookies(&dd_cookies, "https://dd.example/", UA).unwrap();
        assert_eq!(dd.vendor(), WafVendor::DataDome);

        // PerimeterX multi-cookie bundle
        let px_cookies = [
            cdp_cookie_val("_px3", "px3-tok", ".px.example"),
            cdp_cookie_val("_pxvid", "pxvid-tok", ".px.example"),
            cdp_cookie_val("_pxhd", "pxhd-tok", ".px.example"),
        ];
        let px = Clearance::from_cdp_cookies(&px_cookies, "https://px.example/", UA).unwrap();
        assert_eq!(px.vendor(), WafVendor::PerimeterX);
        assert_eq!(px.cookie_names(), vec!["_px3", "_pxhd", "_pxvid"]);

        // AWS WAF
        let aws_cookies = [cdp_cookie_val("aws-waf-token", "aws-tok", ".aws.example")];
        let aws = Clearance::from_cdp_cookies(&aws_cookies, "https://aws.example/", UA).unwrap();
        assert_eq!(aws.vendor(), WafVendor::AwsWaf);

        // Incapsula / Imperva multi-cookie bundle
        let inc_cookies = [
            cdp_cookie_val("reese84", "reese-tok", ".inc.example"),
            cdp_cookie_val("incap_ses_100_200", "ses-tok", ".inc.example"),
            cdp_cookie_val("visid_incap_200", "visid-tok", ".inc.example"),
        ];
        let inc = Clearance::from_cdp_cookies(&inc_cookies, "https://inc.example/", UA).unwrap();
        assert_eq!(inc.vendor(), WafVendor::Incapsula);
        assert_eq!(
            inc.cookie_names(),
            vec!["incap_ses_100_200", "reese84", "visid_incap_200"]
        );

        let mut store = ClearanceStore::default();
        store.store(akamai, "https://www.shop.example/p", 0);
        store.store(dd, "https://dd.example/", 0);
        store.store(px, "https://px.example/", 0);
        store.store(aws, "https://aws.example/", 0);
        store.store(inc, "https://inc.example/", 0);
        assert_eq!(store.len(), 5);

        let (req_ak, _, v_ak) = store
            .prepare(&HttpRequest::get("https://www.shop.example/next"))
            .unwrap();
        assert_eq!(v_ak, WafVendor::Akamai);
        assert_eq!(
            req_ak.headers["Cookie"],
            "_abck=abck-tok; ak_bmsc=akbmsc-tok; bm_sv=bmsv-tok; bm_sz=bmsz-tok"
        );
        assert!(!req_ak.headers["Cookie"].contains("ignore-me"));

        let (req_dd, _, v_dd) = store
            .prepare(&HttpRequest::get("https://dd.example/next"))
            .unwrap();
        assert_eq!(v_dd, WafVendor::DataDome);
        assert_eq!(req_dd.headers["Cookie"], "datadome=dd-tok");

        let (req_px, _, v_px) = store
            .prepare(&HttpRequest::get("https://px.example/next"))
            .unwrap();
        assert_eq!(v_px, WafVendor::PerimeterX);
        assert_eq!(
            req_px.headers["Cookie"],
            "_px3=px3-tok; _pxhd=pxhd-tok; _pxvid=pxvid-tok"
        );

        let (req_aws, _, v_aws) = store
            .prepare(&HttpRequest::get("https://aws.example/next"))
            .unwrap();
        assert_eq!(v_aws, WafVendor::AwsWaf);
        assert_eq!(req_aws.headers["Cookie"], "aws-waf-token=aws-tok");

        let (req_inc, _, v_inc) = store
            .prepare(&HttpRequest::get("https://inc.example/next"))
            .unwrap();
        assert_eq!(v_inc, WafVendor::Incapsula);
        assert_eq!(
            req_inc.headers["Cookie"],
            "incap_ses_100_200=ses-tok; reese84=reese-tok; visid_incap_200=visid-tok"
        );
    }

    #[test]
    fn ua_and_chrome_version_alignment_extracts_version_and_sets_client_hints() {
        let mac_ua =
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 Chrome/142.0.7444.59 Safari/537.36";
        let clearance = Clearance::from_cdp_cookies(
            &[cdp_cookie_val("datadome", "dd-secret", ".example.com")],
            "https://example.com/",
            mac_ua,
        )
        .unwrap();
        assert_eq!(clearance.chrome_version(), Some("142.0.7444.59"));
        assert_eq!(clearance.chrome_major_version(), Some("142"));
        assert_eq!(clearance.user_agent(), mac_ua);

        let mut store = ClearanceStore::default();
        store.store(clearance, "https://example.com/", 0);
        let (prepared, _, _) = store
            .prepare(&HttpRequest::get("https://example.com/item"))
            .unwrap();
        assert_eq!(prepared.headers["User-Agent"], mac_ua);
        assert_eq!(
            prepared.headers["Sec-CH-UA"],
            "\"Chromium\";v=\"142\", \"Google Chrome\";v=\"142\", \"Not-A.Brand\";v=\"99\""
        );
        assert_eq!(prepared.headers["Sec-CH-UA-Platform"], "\"macOS\"");
        assert_eq!(prepared.headers["Sec-CH-UA-Mobile"], "?0");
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
    fn debug_display_and_json_strictly_redact_cookie_values_and_proxy_credentials() {
        let clearance = Clearance::from_cdp_cookies(
            &[
                cdp_cookie_val("_abck", "SUPER_SECRET_ABCK_TOKEN_123", ".example.com"),
                cdp_cookie_val("bm_sz", "SUPER_SECRET_BMSZ_TOKEN_456", ".example.com"),
            ],
            "https://example.com/",
            UA,
        )
        .unwrap()
        .with_egress(Some(
            "http://alice:top-secret-pw@proxy-a.example:8080/path?token=xyz",
        ));
        assert_eq!(clearance.egress(), "http://proxy-a.example:8080");

        let debug_out = format!("{clearance:?}");
        let display_out = format!("{clearance}");
        let json_out = serde_json::to_string(&clearance).unwrap();

        for (label, rendered) in [
            ("Debug", &debug_out),
            ("Display", &display_out),
            ("JSON", &json_out),
        ] {
            assert!(
                !rendered.contains("SUPER_SECRET_ABCK_TOKEN_123"),
                "{label} leaked _abck value: {rendered}"
            );
            assert!(
                !rendered.contains("SUPER_SECRET_BMSZ_TOKEN_456"),
                "{label} leaked bm_sz value: {rendered}"
            );
            assert!(
                !rendered.contains("alice"),
                "{label} leaked proxy user: {rendered}"
            );
            assert!(
                !rendered.contains("top-secret-pw"),
                "{label} leaked proxy password: {rendered}"
            );
            assert!(
                !rendered.contains("token=xyz"),
                "{label} leaked proxy query: {rendered}"
            );
            assert!(
                rendered.contains(REDACTED),
                "{label} should explicitly indicate redaction: {rendered}"
            );
        }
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
