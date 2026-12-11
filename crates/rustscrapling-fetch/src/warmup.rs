//! Deep-page homepage warmup, per-host warmup preference learning (Issue #131),
//! and opt-in multi-hop same-origin trust warm-up (Issue #308).
//!
//! - **Default path (Issue #131)**: When fetching a deep URL (`path != "/"`)
//!   over HTTP encounters a WAF block (`Blocked`) or an empty response
//!   (`Empty`), performs at most ONE homepage warmup (`GET <origin>/`) while
//!   preserving session cookies, then re-fetches the original target URL with
//!   `Referer: <origin>/` and the warmed cookies.
//! - **Trust warm-up path (`--warmup`, Issue #308)**: When explicitly opted in
//!   via [`crate::FetchOptions::trust_warmup`], proactively walks up to
//!   [`TRUST_WARMUP_MAX_HOPS`] (3) safe, read-only, same-origin pages (starting
//!   from `<origin>/`, excluding auth/logout/mutating/asset links, enforcing
//!   SSRF destination checks, applying bounded delay jitter, and chaining
//!   cookies + `Referer`) before fetching the target URL.
//!
//! Outcomes are learned per host in [`crate::LearningStore`] so future deep-page
//! requests to that host proactively warm up or skip warmup efficiently.

use crate::{
    content_defect, domain, learning, login_wall, FetchAttempt, FetchAttemptKind, FetchError,
    FetchErrorKind, FetchResponse, FetchTier, Fetcher, Learned, WafVendor, WarmupPreference,
    WarmupStats,
};
use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use rustscrapling_dom::NodeKind;
use rustscrapling_http::HttpRequest;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::time::{Duration, Instant};
use url::Url;

/// Maximum number of same-origin warm-up hops performed before fetching the
/// target URL when `--warmup` / [`crate::FetchOptions::trust_warmup`] is
/// enabled (#308).
pub const TRUST_WARMUP_MAX_HOPS: usize = 3;

/// Default minimum delay jitter (ms) between trust warm-up hops (#308).
pub const TRUST_WARMUP_MIN_DELAY_MS: u64 = 40;

/// Default maximum delay jitter (ms) between trust warm-up hops (#308).
pub const TRUST_WARMUP_MAX_DELAY_MS: u64 = 160;

/// Record of one hop executed during multi-hop trust warm-up (#308).
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct TrustWarmupHop {
    pub hop: usize,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub referer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    pub delay_ms: u64,
    pub cookies_set: usize,
    pub success: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Summary metadata attached to [`FetchResponse::warmup`] when trust warm-up
/// (`--warmup`) is enabled (#308).
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct TrustWarmupMetadata {
    pub performed: bool,
    pub max_hops: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hops: Vec<TrustWarmupHop>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path: Vec<String>,
    pub cookies_collected: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_stage: Option<String>,
}

/// Return the origin homepage URL (`scheme://host[:port]/`) when `url` is a
/// deep HTTP(S) URL (`path != "/"`). Returns `None` for root `/` URLs or
/// non-HTTP(S) URLs so root requests never trigger homepage warmup.
pub(crate) fn homepage_warmup_url(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    parsed.host_str()?;
    if parsed.path() == "/" {
        return None;
    }
    let mut home = parsed;
    home.set_path("/");
    home.set_query(None);
    home.set_fragment(None);
    Some(home.into())
}

fn domain_matches(host: &str, cookie_domain: &str) -> bool {
    host == cookie_domain
        || host
            .strip_suffix(cookie_domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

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

/// Extract valid `Set-Cookie` name/value pairs from a homepage warmup response
/// that apply to `target_url`.
pub(crate) fn extract_warmup_cookies(
    headers: &[(String, String)],
    target_url: &Url,
) -> Vec<(String, String)> {
    let Some(target_host) = target_url.host_str() else {
        return Vec::new();
    };
    let host_low = target_host.to_ascii_lowercase();
    let is_https = target_url.scheme() == "https";
    let mut cookies: Vec<(String, String)> = Vec::new();

    for (header_name, header_value) in headers {
        if !header_name.eq_ignore_ascii_case("set-cookie") {
            continue;
        }
        let mut parts = header_value.split(';');
        let Some(first) = parts.next() else {
            continue;
        };
        let Some((raw_name, raw_val)) = first.split_once('=') else {
            continue;
        };
        let name = raw_name.trim();
        let value = raw_val.trim();
        if name.is_empty() {
            continue;
        }

        let mut secure = false;
        let mut expired = false;
        let mut cookie_path: Option<String> = None;
        let mut cookie_domain: Option<String> = None;

        for attr in parts {
            let attr = attr.trim();
            if attr.is_empty() {
                continue;
            }
            if attr.eq_ignore_ascii_case("secure") {
                secure = true;
                continue;
            }
            if let Some((k, v)) = attr.split_once('=') {
                let k = k.trim();
                let v = v.trim();
                if k.eq_ignore_ascii_case("max-age") {
                    if let Ok(secs) = v.parse::<i64>() {
                        if secs <= 0 {
                            expired = true;
                        }
                    }
                } else if k.eq_ignore_ascii_case("path") && !v.is_empty() {
                    cookie_path = Some(v.to_owned());
                } else if k.eq_ignore_ascii_case("domain") && !v.is_empty() {
                    cookie_domain = Some(v.trim_start_matches('.').to_ascii_lowercase());
                }
            }
        }

        if expired {
            cookies.retain(|(existing, _)| existing != name);
            continue;
        }
        if secure && !is_https {
            continue;
        }
        if let Some(ref dom) = cookie_domain {
            if !domain_matches(&host_low, dom) {
                continue;
            }
        }
        if let Some(ref path) = cookie_path {
            if !path_matches(target_url.path(), path) {
                continue;
            }
        }

        if let Some(slot) = cookies.iter_mut().find(|(existing, _)| existing == name) {
            slot.1 = value.to_owned();
        } else {
            cookies.push((name.to_owned(), value.to_owned()));
        }
    }

    cookies
}

fn merge_cookie_header(req: &mut HttpRequest, warmed: &[(String, String)]) {
    if warmed.is_empty() {
        return;
    }
    let mut merged: Vec<(String, String)> = Vec::new();
    if let Some((_, existing)) = req
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("cookie"))
    {
        for pair in existing.split(';') {
            let pair = pair.trim();
            if let Some((k, v)) = pair.split_once('=') {
                let k = k.trim();
                if !k.is_empty() {
                    merged.push((k.to_owned(), v.trim().to_owned()));
                }
            }
        }
    }
    for (name, value) in warmed {
        if let Some(slot) = merged.iter_mut().find(|(k, _)| k == name) {
            slot.1 = value.clone();
        } else {
            merged.push((name.clone(), value.clone()));
        }
    }
    req.headers.retain(|k, _| !k.eq_ignore_ascii_case("cookie"));
    let header_value = merged
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ");
    if !header_value.is_empty() {
        req.headers.insert("Cookie".to_owned(), header_value);
    }
}

fn build_warmup_request(original: &HttpRequest, home_url: &str) -> HttpRequest {
    let mut req = HttpRequest::get(home_url);
    for (k, v) in &original.headers {
        if k.eq_ignore_ascii_case("referer")
            || k.eq_ignore_ascii_case("content-type")
            || k.eq_ignore_ascii_case("content-length")
        {
            continue;
        }
        req.headers.insert(k.clone(), v.clone());
    }
    req
}

fn prepare_warmed_retry_request(
    original: &HttpRequest,
    home_url: &str,
    warmup_headers: &[(String, String)],
    attach_cookie_header: bool,
) -> HttpRequest {
    let mut retry = original.clone();
    retry
        .headers
        .retain(|k, _| !k.eq_ignore_ascii_case("referer"));
    retry
        .headers
        .insert("Referer".to_owned(), home_url.to_owned());

    if attach_cookie_header {
        if let Ok(target_url) = Url::parse(&original.url) {
            let warmed = extract_warmup_cookies(warmup_headers, &target_url);
            merge_cookie_header(&mut retry, &warmed);
        }
    }
    retry
}

fn response_defect_kind(resp: &FetchResponse) -> Option<FetchErrorKind> {
    content_defect(
        resp.status,
        &resp.headers,
        &resp.body,
        resp.tier,
        &resp.final_url,
    )
    .map(|err| err.kind)
}

fn warmup_trigger_reason(
    result: &Result<FetchResponse, FetchError>,
    detect_blocks: bool,
    cloudflare: bool,
) -> Option<&'static str> {
    if cloudflare {
        return None;
    }
    match result {
        Ok(resp) => match content_defect(
            resp.status,
            &resp.headers,
            &resp.body,
            resp.tier,
            &resp.final_url,
        ) {
            Some(err)
                if err.kind == FetchErrorKind::Blocked
                    && detect_blocks
                    && err.waf_vendor != Some(crate::WafVendor::Cloudflare) =>
            {
                Some("blocked")
            }
            Some(err) if err.kind == FetchErrorKind::Empty => Some("empty"),
            _ => None,
        },
        Err(err) => match err.kind {
            FetchErrorKind::Blocked
                if detect_blocks && err.waf_vendor != Some(crate::WafVendor::Cloudflare) =>
            {
                Some("blocked")
            }
            FetchErrorKind::Empty => Some("empty"),
            _ => None,
        },
    }
}

fn attempt_is_usable(result: &Result<FetchResponse, FetchError>) -> bool {
    match result {
        Ok(resp) => response_defect_kind(resp).is_none(),
        Err(_) => false,
    }
}

fn record_attempt_entry(
    attempts: &mut Vec<FetchAttempt>,
    kind: FetchAttemptKind,
    url: &str,
    result: &Result<FetchResponse, FetchError>,
    note: Option<String>,
) {
    match result {
        Ok(resp) => {
            let defect = response_defect_kind(resp);
            let derived_note = note.or_else(|| defect.map(|k| k.as_str().to_owned()));
            attempts.push(FetchAttempt {
                kind,
                tier: FetchTier::Http,
                url: url.to_owned(),
                status: Some(resp.status),
                success: defect.is_none(),
                note: derived_note,
            });
        }
        Err(err) => {
            let derived_note = note.or_else(|| Some(err.kind.as_str().to_owned()));
            attempts.push(FetchAttempt {
                kind,
                tier: FetchTier::Http,
                url: url.to_owned(),
                status: err.status,
                success: false,
                note: derived_note,
            });
        }
    }
}

impl Fetcher {
    /// Return learned homepage warmup statistics for the host of `url`, if any.
    pub async fn warmup_stats(&self, url: &str) -> Option<WarmupStats> {
        let dom = domain(url).ok()?;
        let mut map = self.learned.lock().await;
        match map.get(&dom) {
            Some(entry) if entry.expires > Instant::now() => entry.warmup.clone(),
            Some(_) => {
                map.remove(&dom);
                None
            }
            None => None,
        }
    }

    /// Return the learned homepage warmup preference for the host of `url`.
    pub async fn warmup_preference(&self, url: &str) -> WarmupPreference {
        self.warmup_stats(url)
            .await
            .map_or(WarmupPreference::Unknown, |stats| stats.preference())
    }

    /// Record whether a homepage warmup succeeded for the host of `url`.
    pub async fn record_warmup_outcome(&self, url: &str, success: bool) {
        if let Ok(dom) = domain(url) {
            let now = Instant::now();
            let now_ms = learning::now_unix_ms();
            let updated_stats = {
                let mut map = self.learned.lock().await;
                let entry = map.entry(dom.clone()).or_insert_with(|| Learned {
                    tiers: BTreeMap::new(),
                    warmup: None,
                    expires: now + self.options.learning_ttl,
                });
                if entry.expires <= now {
                    entry.tiers.clear();
                    entry.warmup = None;
                }
                entry.expires = now + self.options.learning_ttl;
                let stats = entry.warmup.get_or_insert_with(WarmupStats::default);
                stats.record(success, now_ms);
                stats.clone()
            };
            self.persist_warmup(&dom, &updated_stats);
        }
    }

    /// Execute an HTTP-tier attempt with at most one homepage warmup on deep
    /// URLs (`path != "/"`).
    ///
    /// - When the host has learned [`WarmupPreference::PreferWarmup`], performs
    ///   one proactive `GET <origin>/` warmup before fetching the deep target
    ///   with `Referer: <origin>/` and warmed cookies.
    /// - Otherwise, fetches the target first; if it encounters `Blocked` or
    ///   `Empty` and the host preference is not [`WarmupPreference::SkipWarmup`],
    ///   performs one reactive `GET <origin>/` warmup and retries the target
    ///   with `Referer: <origin>/` and warmed cookies.
    /// - Never warms up when fetching `/` or more than once per request.
    pub(crate) async fn attempt_http_with_warmup(
        &self,
        req: &HttpRequest,
        waf_vendor: &mut Option<WafVendor>,
    ) -> Result<FetchResponse, FetchError> {
        if self.options.trust_warmup && req.method == "GET" && req.body.is_none() {
            return self.attempt_http_with_trust_warmup(req, waf_vendor).await;
        }
        let home_url = (req.method == "GET" && req.body.is_none())
            .then(|| homepage_warmup_url(&req.url))
            .flatten();
        let pref = if home_url.is_some() {
            self.warmup_preference(&req.url).await
        } else {
            WarmupPreference::SkipWarmup
        };
        let has_jar = self.http.options().cookie_store || self.http.options().cookie_jar.is_some();
        let mut attempts: Vec<FetchAttempt> = Vec::new();

        // Proactive path: host previously benefited from homepage warmup.
        if let Some(ref home_url) = home_url {
            if pref == WarmupPreference::PreferWarmup {
                let warmup_req = build_warmup_request(req, home_url);
                match self.http_request(&warmup_req).await {
                    Ok(warmup_resp) => {
                        let warmup_ok = (200..400).contains(&warmup_resp.status);
                        attempts.push(FetchAttempt {
                            kind: FetchAttemptKind::HomepageWarmup,
                            tier: FetchTier::Http,
                            url: home_url.clone(),
                            status: Some(warmup_resp.status),
                            success: warmup_ok,
                            note: Some("proactive_learned".to_owned()),
                        });
                        let warmed_req = prepare_warmed_retry_request(
                            req,
                            home_url,
                            &warmup_resp.headers,
                            !has_jar,
                        );
                        let mut retry_res =
                            self.attempt(&warmed_req, FetchTier::Http, waf_vendor).await;
                        let usable = attempt_is_usable(&retry_res);
                        record_attempt_entry(
                            &mut attempts,
                            FetchAttemptKind::WarmupRetry,
                            &req.url,
                            &retry_res,
                            None,
                        );
                        self.record_warmup_outcome(&req.url, usable).await;
                        if let Ok(ref mut resp) = retry_res {
                            resp.attempts = attempts;
                        }
                        return retry_res;
                    }
                    Err(werr) => {
                        attempts.push(FetchAttempt {
                            kind: FetchAttemptKind::HomepageWarmup,
                            tier: FetchTier::Http,
                            url: home_url.clone(),
                            status: werr.status,
                            success: false,
                            note: Some(format!("proactive_learned: {}", werr.kind.as_str())),
                        });
                        self.record_warmup_outcome(&req.url, false).await;
                        // Fall through to a single direct attempt without warming up again.
                        let mut direct_res = self.attempt(req, FetchTier::Http, waf_vendor).await;
                        record_attempt_entry(
                            &mut attempts,
                            FetchAttemptKind::Initial,
                            &req.url,
                            &direct_res,
                            None,
                        );
                        if let Ok(ref mut resp) = direct_res {
                            resp.attempts = attempts;
                        }
                        return direct_res;
                    }
                }
            }
        }

        // Standard / reactive path: fetch the target URL first.
        let mut initial_res = self.attempt(req, FetchTier::Http, waf_vendor).await;
        record_attempt_entry(
            &mut attempts,
            FetchAttemptKind::Initial,
            &req.url,
            &initial_res,
            None,
        );

        let trigger = warmup_trigger_reason(
            &initial_res,
            self.options.detect_blocks,
            *waf_vendor == Some(WafVendor::Cloudflare),
        );
        if let (Some(reason), Some(home_url)) = (trigger, home_url) {
            if pref != WarmupPreference::SkipWarmup {
                let warmup_req = build_warmup_request(req, &home_url);
                match self.http_request(&warmup_req).await {
                    Ok(warmup_resp) => {
                        let warmup_ok = (200..400).contains(&warmup_resp.status);
                        attempts.push(FetchAttempt {
                            kind: FetchAttemptKind::HomepageWarmup,
                            tier: FetchTier::Http,
                            url: home_url.clone(),
                            status: Some(warmup_resp.status),
                            success: warmup_ok,
                            note: Some(format!("reactive_on_{reason}")),
                        });
                        let retry_req = prepare_warmed_retry_request(
                            req,
                            &home_url,
                            &warmup_resp.headers,
                            !has_jar,
                        );
                        let prev_waf = *waf_vendor;
                        let mut retry_waf = None;
                        let mut retry_res = self
                            .attempt(&retry_req, FetchTier::Http, &mut retry_waf)
                            .await;
                        let usable = attempt_is_usable(&retry_res);
                        record_attempt_entry(
                            &mut attempts,
                            FetchAttemptKind::WarmupRetry,
                            &req.url,
                            &retry_res,
                            None,
                        );
                        self.record_warmup_outcome(&req.url, usable).await;
                        if usable {
                            *waf_vendor = retry_waf;
                            if let Ok(ref mut resp) = retry_res {
                                resp.attempts = attempts;
                            }
                            return retry_res;
                        }
                        *waf_vendor = retry_waf.or(prev_waf);
                        if let Ok(ref mut resp) = retry_res {
                            resp.attempts = attempts;
                        }
                        return retry_res;
                    }
                    Err(werr) => {
                        attempts.push(FetchAttempt {
                            kind: FetchAttemptKind::HomepageWarmup,
                            tier: FetchTier::Http,
                            url: home_url,
                            status: werr.status,
                            success: false,
                            note: Some(format!("reactive_on_{reason}: {}", werr.kind.as_str())),
                        });
                        self.record_warmup_outcome(&req.url, false).await;
                    }
                }
            }
        }

        if let Ok(ref mut resp) = initial_res {
            resp.attempts = attempts;
        }
        initial_res
    }
}

// ---------------------------------------------------------------------------
// Multi-hop same-origin Trust Warm-up (Issue #308)
// ---------------------------------------------------------------------------

const UNSAFE_PATH_TOKENS: &[&str] = &[
    // Auth & session
    "login",
    "signin",
    "signup",
    "register",
    "auth",
    "oauth",
    "oauth2",
    "sso",
    "saml",
    "openid",
    "callback",
    "session",
    "token",
    "password",
    "passwd",
    "forgot",
    "verify",
    "confirm",
    "activate",
    "2fa",
    "mfa",
    "otp",
    // Logout
    "logout",
    "signout",
    "disconnect",
    "revoke",
    // State-changing / mutating / commerce / admin
    "delete",
    "remove",
    "destroy",
    "drop",
    "purge",
    "clear",
    "reset",
    "edit",
    "update",
    "create",
    "submit",
    "save",
    "upload",
    "import",
    "checkout",
    "cart",
    "basket",
    "buy",
    "purchase",
    "order",
    "pay",
    "payment",
    "billing",
    "subscribe",
    "unsubscribe",
    "cancel",
    "admin",
    "settings",
    "account",
    "preferences",
    "webhook",
    "graphql",
    "api",
    "cron",
    "action",
];

const UNSAFE_QUERY_TOKENS: &[&str] = &[
    "logout",
    "signout",
    "login",
    "signin",
    "signup",
    "delete",
    "remove",
    "destroy",
    "edit",
    "update",
    "create",
    "submit",
    "buy",
    "purchase",
    "checkout",
    "cart",
    "cancel",
    "unsubscribe",
    "revoke",
    "reset",
    "csrf",
    "token",
    "password",
    "passwd",
    "auth",
    "oauth",
    "sso",
    "post",
    "put",
    "patch",
];

const NON_HTML_EXTENSIONS: &[&str] = &[
    ".pdf", ".zip", ".tar", ".gz", ".bz2", ".xz", ".7z", ".rar", ".exe", ".dmg", ".pkg", ".msi",
    ".deb", ".rpm", ".png", ".jpg", ".jpeg", ".gif", ".webp", ".svg", ".ico", ".bmp", ".avif",
    ".css", ".js", ".mjs", ".json", ".xml", ".rss", ".atom", ".mp4", ".webm", ".mp3", ".wav",
    ".ogg", ".woff", ".woff2", ".ttf", ".eot", ".csv", ".tsv", ".xls", ".xlsx", ".doc", ".docx",
    ".ppt", ".pptx",
];

const PREFERRED_NAV_SEGMENTS: &[&str] = &[
    "category",
    "categories",
    "section",
    "sections",
    "topic",
    "topics",
    "tag",
    "tags",
    "catalog",
    "list",
    "browse",
    "directory",
    "explore",
    "articles",
    "news",
    "blog",
    "docs",
    "guide",
    "guides",
    "recipes",
    "products",
    "archive",
    "index",
    "collections",
    "discover",
];

fn canonical_url(url: &Url) -> String {
    let mut normalized = url.clone();
    normalized.set_fragment(None);
    normalized.into()
}

fn segment_matches_token_list(raw: &str, list: &[&str]) -> bool {
    let lower = raw.to_ascii_lowercase();
    let collapsed: String = lower.chars().filter(|c| *c != '-' && *c != '_').collect();
    if list.contains(&collapsed.as_str()) {
        return true;
    }
    for token in lower.split(['-', '_', '.']) {
        if !token.is_empty() && list.contains(&token) {
            return true;
        }
    }
    false
}

/// Return `true` when `candidate` is a safe, read-only, same-origin URL
/// eligible as a trust warm-up hop for `target`.
///
/// Rejects:
/// - non-HTTP(S) schemes or embedded credentials
/// - cross-origin URLs (different scheme, host, or port)
/// - the target URL itself (to avoid hitting the target before warm-up completes)
/// - login, auth, logout, mutating, commerce, admin, and API endpoints
/// - binary/non-HTML asset extensions
pub fn is_safe_warmup_url(candidate: &Url, target: &Url) -> bool {
    if !matches!(candidate.scheme(), "http" | "https") {
        return false;
    }
    if candidate.origin() != target.origin() {
        return false;
    }
    if !candidate.username().is_empty() || candidate.password().is_some() {
        return false;
    }
    if canonical_url(candidate) == canonical_url(target) {
        return false;
    }
    if login_wall::is_login_url(candidate.as_str()) {
        return false;
    }

    let path_lower = candidate.path().to_ascii_lowercase();
    if NON_HTML_EXTENSIONS
        .iter()
        .any(|ext| path_lower.ends_with(ext))
    {
        return false;
    }

    for seg in candidate.path().split('/').filter(|s| !s.is_empty()) {
        if segment_matches_token_list(seg, UNSAFE_PATH_TOKENS) {
            return false;
        }
    }

    for (key, value) in candidate.query_pairs() {
        let k_low = key.to_ascii_lowercase();
        let v_low = value.to_ascii_lowercase();
        if segment_matches_token_list(&k_low, UNSAFE_QUERY_TOKENS)
            || segment_matches_token_list(&v_low, UNSAFE_QUERY_TOKENS)
        {
            return false;
        }
        if matches!(k_low.as_str(), "method" | "_method") && v_low != "get" {
            return false;
        }
        if k_low == "action"
            && !v_low.is_empty()
            && !matches!(v_low.as_str(), "view" | "list" | "index" | "browse")
        {
            return false;
        }
    }

    true
}

fn score_warmup_candidate(candidate: &Url, target: &Url) -> i32 {
    let mut score = 0i32;
    let cand_path = candidate.path().trim_end_matches('/');
    let target_path = target.path().trim_end_matches('/');

    // Strongly prefer ancestor path prefixes of the target URL.
    if !cand_path.is_empty()
        && target_path.starts_with(cand_path)
        && target_path
            .as_bytes()
            .get(cand_path.len())
            .is_some_and(|b| *b == b'/')
    {
        score += 100;
    }

    // Prefer category / listing / section hubs.
    let segs: Vec<&str> = candidate
        .path()
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    if segs.iter().any(|s| {
        let low = s.to_ascii_lowercase();
        PREFERRED_NAV_SEGMENTS.contains(&low.as_str())
    }) {
        score += 40;
    }

    // Prefer clean paths without query parameters and shallow hub depth.
    if candidate.query().is_none() {
        score += 20;
    }
    if (1..=2).contains(&segs.len()) {
        score += 10;
    }

    score
}

/// Extract and select the best next safe, read-only, same-origin warm-up link
/// from `html` (fetched at `current_url`), excluding already-visited URLs and
/// the final `target_url`.
pub fn select_next_warmup_link(
    html: &str,
    current_url: &Url,
    target_url: &Url,
    visited: &HashSet<String>,
) -> Option<String> {
    let dom = parse_html(html, &Html5Options::default()).ok()?;
    let mut best: Option<(i32, String)> = None;
    let mut seen_candidates: HashSet<String> = HashSet::new();

    for id in dom.descendants_or_self(dom.root) {
        let node = dom.node(id);
        if node.kind != NodeKind::Element || node.tag.as_ref() != "a" {
            continue;
        }
        // Skip download links and non-GET data-method links (Rails/Turbo/HTMX).
        if dom.attr(id, "download").is_some() {
            continue;
        }
        if let Some(dm) = dom.attr(id, "data-method").map(str::trim) {
            if !dm.is_empty() && !dm.eq_ignore_ascii_case("get") {
                continue;
            }
        }
        let Some(raw_href) = dom.attr(id, "href").map(str::trim) else {
            continue;
        };
        if raw_href.is_empty() || raw_href.starts_with('#') {
            continue;
        }
        let Ok(mut resolved) = current_url.join(raw_href) else {
            continue;
        };
        resolved.set_fragment(None);
        let canon = canonical_url(&resolved);
        if visited.contains(&canon) || !seen_candidates.insert(canon.clone()) {
            continue;
        }
        if !is_safe_warmup_url(&resolved, target_url) {
            continue;
        }
        let score = score_warmup_candidate(&resolved, target_url);
        if best
            .as_ref()
            .is_none_or(|(best_score, _)| score > *best_score)
        {
            best = Some((score, canon));
        }
    }

    best.map(|(_, url)| url)
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct WarmupCookie {
    name: String,
    value: String,
    domain: Option<String>,
    path: Option<String>,
    secure: bool,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct WarmupCookieJar {
    cookies: Vec<WarmupCookie>,
}

impl WarmupCookieJar {
    pub(crate) fn ingest(&mut self, headers: &[(String, String)], source_url: &Url) -> usize {
        let Some(source_host) = source_url.host_str() else {
            return 0;
        };
        let host_low = source_host.to_ascii_lowercase();
        let mut added = 0usize;

        for (header_name, header_value) in headers {
            if !header_name.eq_ignore_ascii_case("set-cookie") {
                continue;
            }
            let mut parts = header_value.split(';');
            let Some(first) = parts.next() else {
                continue;
            };
            let Some((raw_name, raw_val)) = first.split_once('=') else {
                continue;
            };
            let name = raw_name.trim();
            let value = raw_val.trim();
            if name.is_empty() {
                continue;
            }

            let mut secure = false;
            let mut expired = false;
            let mut cookie_path: Option<String> = None;
            let mut cookie_domain: Option<String> = None;

            for attr in parts {
                let attr = attr.trim();
                if attr.is_empty() {
                    continue;
                }
                if attr.eq_ignore_ascii_case("secure") {
                    secure = true;
                    continue;
                }
                if let Some((k, v)) = attr.split_once('=') {
                    let k = k.trim();
                    let v = v.trim();
                    if k.eq_ignore_ascii_case("max-age") {
                        if let Ok(secs) = v.parse::<i64>() {
                            if secs <= 0 {
                                expired = true;
                            }
                        }
                    } else if k.eq_ignore_ascii_case("path") && !v.is_empty() {
                        cookie_path = Some(v.to_owned());
                    } else if k.eq_ignore_ascii_case("domain") && !v.is_empty() {
                        cookie_domain = Some(v.trim_start_matches('.').to_ascii_lowercase());
                    }
                }
            }

            if let Some(ref dom) = cookie_domain {
                if !domain_matches(&host_low, dom) {
                    continue;
                }
            }

            if expired {
                self.cookies.retain(|c| c.name != name);
                continue;
            }

            let entry = WarmupCookie {
                name: name.to_owned(),
                value: value.to_owned(),
                domain: cookie_domain,
                path: cookie_path,
                secure,
            };
            if let Some(slot) = self.cookies.iter_mut().find(|c| c.name == name) {
                *slot = entry;
            } else {
                self.cookies.push(entry);
            }
            added += 1;
        }

        added
    }

    pub(crate) fn for_url(&self, target_url: &Url) -> Vec<(String, String)> {
        let Some(target_host) = target_url.host_str() else {
            return Vec::new();
        };
        let host_low = target_host.to_ascii_lowercase();
        let is_https = target_url.scheme() == "https";

        self.cookies
            .iter()
            .filter(|c| !c.secure || is_https)
            .filter(|c| {
                c.domain
                    .as_deref()
                    .is_none_or(|dom| domain_matches(&host_low, dom))
            })
            .filter(|c| {
                c.path
                    .as_deref()
                    .is_none_or(|path| path_matches(target_url.path(), path))
            })
            .map(|c| (c.name.clone(), c.value.clone()))
            .collect()
    }

    pub(crate) fn len(&self) -> usize {
        self.cookies.len()
    }
}

pub(crate) fn compute_warmup_jitter_ms(
    hop_index: usize,
    url: &str,
    min_ms: u64,
    max_ms: u64,
) -> u64 {
    if max_ms <= min_ms {
        return min_ms;
    }
    let span = max_ms - min_ms + 1;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0u64, |d| d.subsec_nanos() as u64);
    let mut hash: u64 =
        0xcbf2_9ce4_8422_2325 ^ (hop_index as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    for b in url.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x1000_0000_01b3);
    }
    hash ^= nanos.wrapping_mul(0x517c_c1b7_2722_0a95);
    min_ms + (hash % span)
}

impl Fetcher {
    /// Execute opt-in multi-hop same-origin trust warm-up (up to
    /// [`TRUST_WARMUP_MAX_HOPS`] hops) before fetching the target URL (#308).
    pub(crate) async fn attempt_http_with_trust_warmup(
        &self,
        req: &HttpRequest,
        waf_vendor: &mut Option<WafVendor>,
    ) -> Result<FetchResponse, FetchError> {
        let max_hops = TRUST_WARMUP_MAX_HOPS;
        let Ok(target_url) = Url::parse(&req.url) else {
            return self.attempt(req, FetchTier::Http, waf_vendor).await;
        };
        let Some(home_url) = homepage_warmup_url(&req.url) else {
            let mut res = self.attempt(req, FetchTier::Http, waf_vendor).await;
            if let Ok(ref mut resp) = res {
                resp.warmup = Some(TrustWarmupMetadata {
                    performed: false,
                    max_hops,
                    hops: Vec::new(),
                    path: Vec::new(),
                    cookies_collected: 0,
                    failed_stage: None,
                });
            }
            return res;
        };

        let has_jar = self.http.options().cookie_store || self.http.options().cookie_jar.is_some();
        let mut jar = WarmupCookieJar::default();
        let mut visited: HashSet<String> = HashSet::new();
        visited.insert(canonical_url(&target_url));

        let mut hops: Vec<TrustWarmupHop> = Vec::new();
        let mut path: Vec<String> = Vec::new();
        let mut attempts: Vec<FetchAttempt> = Vec::new();
        let mut current_url_str = home_url;
        let mut last_referer: Option<String> = None;
        let mut failed_stage: Option<String> = None;

        for hop_idx in 1..=max_hops {
            if let Ok(parsed_cur) = Url::parse(&current_url_str) {
                visited.insert(canonical_url(&parsed_cur));
            } else {
                visited.insert(current_url_str.clone());
            }

            // Explicit SSRF destination guard before sending any bytes for this hop.
            if let Err(http_err) = self.http.check_destination(&current_url_str).await {
                let err = FetchError::from(http_err);
                let stage = format!("hop_{hop_idx}_ssrf");
                hops.push(TrustWarmupHop {
                    hop: hop_idx,
                    url: current_url_str.clone(),
                    referer: last_referer.clone(),
                    status: err.status,
                    delay_ms: 0,
                    cookies_set: 0,
                    success: false,
                    note: Some(format!("ssrf_guard: {}", err.kind.as_str())),
                });
                attempts.push(FetchAttempt {
                    kind: FetchAttemptKind::TrustWarmup,
                    tier: FetchTier::Http,
                    url: current_url_str.clone(),
                    status: err.status,
                    success: false,
                    note: Some(stage.clone()),
                });
                failed_stage = Some(stage);
                if hop_idx == 1 {
                    self.record_warmup_outcome(&req.url, false).await;
                    return Err(FetchError::new(
                        err.kind,
                        format!(
                            "trust warm-up failed at hop 1 (ssrf_guard, {}): {}",
                            current_url_str, err.message
                        ),
                        err.hint,
                    )
                    .with_optional_status(err.status)
                    .with_final_url(current_url_str));
                }
                break;
            }

            // Bounded inter-hop jitter for hops 2..=max_hops.
            let delay_ms = if hop_idx > 1 {
                let ms = compute_warmup_jitter_ms(
                    hop_idx,
                    &current_url_str,
                    TRUST_WARMUP_MIN_DELAY_MS,
                    TRUST_WARMUP_MAX_DELAY_MS,
                );
                tokio::time::sleep(Duration::from_millis(ms)).await;
                ms
            } else {
                0
            };

            let mut hop_req = build_warmup_request(req, &current_url_str);
            if let Some(ref referer) = last_referer {
                hop_req
                    .headers
                    .insert("Referer".to_owned(), referer.clone());
            }
            if !has_jar {
                if let Ok(parsed_hop) = Url::parse(&current_url_str) {
                    let cookies = jar.for_url(&parsed_hop);
                    merge_cookie_header(&mut hop_req, &cookies);
                }
            }

            match self.http_request(&hop_req).await {
                Ok(hop_resp) => {
                    let final_parsed =
                        Url::parse(&hop_resp.final_url).or_else(|_| Url::parse(&current_url_str));
                    let same_origin = final_parsed
                        .as_ref()
                        .is_ok_and(|u| u.origin() == target_url.origin());

                    if !same_origin {
                        let stage = format!("hop_{hop_idx}_cross_origin_redirect");
                        hops.push(TrustWarmupHop {
                            hop: hop_idx,
                            url: hop_resp.final_url.clone(),
                            referer: last_referer.clone(),
                            status: Some(hop_resp.status),
                            delay_ms,
                            cookies_set: 0,
                            success: false,
                            note: Some("cross_origin_redirect_blocked".to_owned()),
                        });
                        attempts.push(FetchAttempt {
                            kind: FetchAttemptKind::TrustWarmup,
                            tier: FetchTier::Http,
                            url: hop_resp.final_url.clone(),
                            status: Some(hop_resp.status),
                            success: false,
                            note: Some(stage.clone()),
                        });
                        failed_stage = Some(stage);
                        break;
                    }

                    let final_parsed = final_parsed.expect("same_origin implies Ok");
                    let cookies_set = jar.ingest(&hop_resp.headers, &final_parsed);
                    let hop_ok = (200..400).contains(&hop_resp.status);

                    hops.push(TrustWarmupHop {
                        hop: hop_idx,
                        url: hop_resp.final_url.clone(),
                        referer: last_referer.clone(),
                        status: Some(hop_resp.status),
                        delay_ms,
                        cookies_set,
                        success: hop_ok,
                        note: (!hop_ok).then(|| format!("http_{}", hop_resp.status)),
                    });
                    attempts.push(FetchAttempt {
                        kind: FetchAttemptKind::TrustWarmup,
                        tier: FetchTier::Http,
                        url: hop_resp.final_url.clone(),
                        status: Some(hop_resp.status),
                        success: hop_ok,
                        note: Some(format!("trust_warmup_hop_{hop_idx}")),
                    });
                    path.push(hop_resp.final_url.clone());
                    visited.insert(canonical_url(&final_parsed));

                    if !hop_ok {
                        let stage = format!("hop_{hop_idx}_http_{}", hop_resp.status);
                        failed_stage = Some(stage);
                        if hop_idx == 1 {
                            self.record_warmup_outcome(&req.url, false).await;
                            return Err(FetchError::new(
                                FetchErrorKind::HttpStatus,
                                format!(
                                    "trust warm-up failed at hop 1 ({}): HTTP {}",
                                    hop_resp.final_url, hop_resp.status
                                ),
                                "Inspect the warm-up homepage response or retry without --warmup",
                            )
                            .with_status(hop_resp.status)
                            .with_final_url(hop_resp.final_url));
                        }
                        break;
                    }

                    last_referer = Some(hop_resp.final_url.clone());

                    if hop_idx < max_hops {
                        let (html, _) = hop_resp.text();
                        if let Some(next_url) =
                            select_next_warmup_link(&html, &final_parsed, &target_url, &visited)
                        {
                            current_url_str = next_url;
                        } else {
                            break;
                        }
                    }
                }
                Err(werr) => {
                    let stage = format!("hop_{hop_idx}_{}", werr.kind.as_str());
                    hops.push(TrustWarmupHop {
                        hop: hop_idx,
                        url: current_url_str.clone(),
                        referer: last_referer.clone(),
                        status: werr.status,
                        delay_ms,
                        cookies_set: 0,
                        success: false,
                        note: Some(werr.kind.as_str().to_owned()),
                    });
                    attempts.push(FetchAttempt {
                        kind: FetchAttemptKind::TrustWarmup,
                        tier: FetchTier::Http,
                        url: current_url_str.clone(),
                        status: werr.status,
                        success: false,
                        note: Some(stage.clone()),
                    });
                    failed_stage = Some(stage);
                    if hop_idx == 1 {
                        self.record_warmup_outcome(&req.url, false).await;
                        return Err(FetchError::new(
                            werr.kind,
                            format!(
                                "trust warm-up failed at hop 1 ({}): {}",
                                current_url_str, werr.message
                            ),
                            werr.hint,
                        )
                        .with_optional_status(werr.status)
                        .with_final_url(current_url_str));
                    }
                    break;
                }
            }
        }

        // Brief jitter before hitting the target URL.
        if !hops.is_empty() {
            let pre_target_ms = compute_warmup_jitter_ms(
                hops.len() + 1,
                &req.url,
                TRUST_WARMUP_MIN_DELAY_MS,
                TRUST_WARMUP_MAX_DELAY_MS,
            );
            tokio::time::sleep(Duration::from_millis(pre_target_ms)).await;
        }

        let mut warmed_req = req.clone();
        if let Some(ref referer) = last_referer {
            warmed_req
                .headers
                .retain(|k, _| !k.eq_ignore_ascii_case("referer"));
            warmed_req
                .headers
                .insert("Referer".to_owned(), referer.clone());
        }
        if !has_jar {
            let cookies = jar.for_url(&target_url);
            merge_cookie_header(&mut warmed_req, &cookies);
        }

        let mut target_res = self.attempt(&warmed_req, FetchTier::Http, waf_vendor).await;
        let usable = attempt_is_usable(&target_res);
        record_attempt_entry(
            &mut attempts,
            FetchAttemptKind::WarmupRetry,
            &req.url,
            &target_res,
            Some("trust_warmup_target".to_owned()),
        );
        self.record_warmup_outcome(&req.url, usable).await;

        let warmup_meta = TrustWarmupMetadata {
            performed: !hops.is_empty(),
            max_hops,
            hops,
            path,
            cookies_collected: jar.len(),
            failed_stage,
        };

        match target_res {
            Ok(ref mut resp) => {
                resp.attempts = attempts;
                resp.warmup = Some(warmup_meta);
                target_res
            }
            Err(err) => Err(FetchError::new(
                err.kind,
                format!(
                    "trust warm-up target fetch failed after {} hop(s): {}",
                    warmup_meta.hops.len(),
                    err.message
                ),
                err.hint,
            )
            .with_optional_status(err.status)
            .with_optional_final_url(err.final_url.or_else(|| Some(req.url.clone())))
            .with_optional_waf_vendor(err.waf_vendor)
            .with_retry_after_s(err.retry_after_s)
            .with_optional_deadline(err.deadline)
            .with_body_excerpt(err.body_excerpt)),
        }
    }
}

#[cfg(test)]
mod trust_warmup_tests {
    use super::*;
    use crate::FetchOptions;
    use rustscrapling_http::{HttpClient, HttpOptions};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn is_safe_warmup_url_enforces_same_origin_and_excludes_dangerous_paths() {
        let target = Url::parse("https://example.com/articles/rust-guide").unwrap();

        // Safe same-origin read-only pages.
        assert!(is_safe_warmup_url(
            &Url::parse("https://example.com/").unwrap(),
            &target
        ));
        assert!(is_safe_warmup_url(
            &Url::parse("https://example.com/categories").unwrap(),
            &target
        ));
        assert!(is_safe_warmup_url(
            &Url::parse("https://example.com/articles").unwrap(),
            &target
        ));
        assert!(is_safe_warmup_url(
            &Url::parse("https://example.com/catalog/books?page=2").unwrap(),
            &target
        ));

        // Cross-origin, non-HTTP(S), credentials, and target itself are rejected.
        assert!(!is_safe_warmup_url(
            &Url::parse("https://other.example.com/categories").unwrap(),
            &target
        ));
        assert!(!is_safe_warmup_url(
            &Url::parse("http://example.com/categories").unwrap(),
            &target
        ));
        assert!(!is_safe_warmup_url(
            &Url::parse("https://user:pass@example.com/categories").unwrap(),
            &target
        ));
        assert!(!is_safe_warmup_url(
            &Url::parse("https://example.com/articles/rust-guide#section").unwrap(),
            &target
        ));

        // Auth, logout, mutating, commerce, admin, and asset URLs are rejected.
        for unsafe_url in [
            "https://example.com/login",
            "https://example.com/sign-in",
            "https://example.com/sign_up",
            "https://example.com/logout",
            "https://example.com/log-out",
            "https://example.com/signout",
            "https://example.com/oauth/callback",
            "https://example.com/reset-password",
            "https://example.com/items/delete",
            "https://example.com/items/123/edit",
            "https://example.com/checkout",
            "https://example.com/cart/add",
            "https://example.com/admin/dashboard",
            "https://example.com/account/settings",
            "https://example.com/api/v1/items",
            "https://example.com/browse?action=delete",
            "https://example.com/browse?_method=post",
            "https://example.com/browse?logout=1",
            "https://example.com/files/report.pdf",
            "https://example.com/assets/logo.png",
        ] {
            assert!(
                !is_safe_warmup_url(&Url::parse(unsafe_url).unwrap(), &target),
                "expected unsafe URL to be rejected: {unsafe_url}"
            );
        }
    }

    #[test]
    fn select_next_warmup_link_filters_unsafe_and_prefers_ancestor_and_category() {
        let current = Url::parse("https://example.com/").unwrap();
        let target = Url::parse("https://example.com/recipes/ramen/tonkotsu").unwrap();
        let visited = HashSet::from([canonical_url(&current), canonical_url(&target)]);

        let html = r#"
        <html><body>
          <a href="https://evil.example/track">External</a>
          <a href="/logout">Logout</a>
          <a href="/login">Login</a>
          <a href="/delete/1">Delete</a>
          <a href="/mutate" data-method="post">Mutate</a>
          <a href="/brochure.pdf" download>Download</a>
          <a href="/recipes/ramen/tonkotsu">Target</a>
          <a href="/about">About</a>
          <a href="/categories">Categories</a>
          <a href="/recipes">Recipes</a>
        </body></html>
        "#;

        // `/recipes` is a strict ancestor of `/recipes/ramen/tonkotsu` (+100) + preferred nav (+40).
        let picked = select_next_warmup_link(html, &current, &target, &visited);
        assert_eq!(picked.as_deref(), Some("https://example.com/recipes"));
    }

    #[test]
    fn warmup_cookie_jar_accumulates_overwrites_and_expires_across_hops() {
        let mut jar = WarmupCookieJar::default();
        let hop1 = Url::parse("http://example.com/").unwrap();
        let hop2 = Url::parse("http://example.com/categories").unwrap();
        let target = Url::parse("http://example.com/articles/deep").unwrap();

        let n1 = jar.ingest(
            &[
                ("Set-Cookie".into(), "sid=hop1; Path=/".into()),
                ("Set-Cookie".into(), "sec=onlyhttps; Path=/; Secure".into()),
                ("Set-Cookie".into(), "tmp=gone; Path=/".into()),
            ],
            &hop1,
        );
        assert_eq!(n1, 3);
        // `sec` is filtered out on plain http.
        assert_eq!(
            jar.for_url(&hop2),
            vec![
                ("sid".to_owned(), "hop1".to_owned()),
                ("tmp".to_owned(), "gone".to_owned()),
            ]
        );

        let n2 = jar.ingest(
            &[
                ("Set-Cookie".into(), "sid=hop2; Path=/".into()),
                ("Set-Cookie".into(), "trust=ok; Path=/".into()),
                ("Set-Cookie".into(), "tmp=; Max-Age=0; Path=/".into()),
            ],
            &hop2,
        );
        assert_eq!(n2, 2);
        assert_eq!(
            jar.for_url(&target),
            vec![
                ("sid".to_owned(), "hop2".to_owned()),
                ("trust".to_owned(), "ok".to_owned()),
            ]
        );
    }

    #[test]
    fn compute_warmup_jitter_ms_stays_within_bounds() {
        for hop in 1..=5 {
            let ms = compute_warmup_jitter_ms(
                hop,
                "https://example.com/categories",
                TRUST_WARMUP_MIN_DELAY_MS,
                TRUST_WARMUP_MAX_DELAY_MS,
            );
            assert!(
                (TRUST_WARMUP_MIN_DELAY_MS..=TRUST_WARMUP_MAX_DELAY_MS).contains(&ms),
                "jitter {ms} out of bounds"
            );
        }
        assert_eq!(
            compute_warmup_jitter_ms(1, "https://example.com/", 50, 50),
            50
        );
        assert_eq!(
            compute_warmup_jitter_ms(1, "https://example.com/", 80, 40),
            80
        );
    }

    #[derive(Debug, Clone)]
    struct MockReq {
        path: String,
        headers: HashMap<String, String>,
    }

    async fn spawn_warmup_mock<F>(handler: F) -> (String, Arc<Mutex<Vec<MockReq>>>)
    where
        F: Fn(&MockReq) -> (&'static str, Vec<(&'static str, String)>, String)
            + Send
            + Sync
            + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let log_bg = Arc::clone(&log);
        let handler = Arc::new(handler);

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let log_req = Arc::clone(&log_bg);
                let handler_req = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let raw = String::from_utf8_lossy(&buf[..n]);
                    let mut lines = raw.lines();
                    let path = lines
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_owned();
                    let mut headers = HashMap::new();
                    for line in lines {
                        if line.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':') {
                            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
                        }
                    }
                    let req = MockReq { path, headers };
                    log_req.lock().unwrap().push(req.clone());
                    let (status, resp_headers, body) = handler_req(&req);
                    let mut wire = format!("HTTP/1.1 {status}\r\n");
                    for (k, v) in resp_headers {
                        wire.push_str(&format!("{k}: {v}\r\n"));
                    }
                    wire.push_str(&format!(
                        "Content-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    ));
                    let _ = stream.write_all(wire.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        (format!("http://{addr}"), log)
    }

    #[tokio::test]
    async fn trust_warmup_walks_up_to_3_hops_chains_cookies_and_excludes_dangerous_links() {
        let article_body =
            "Warmed deep article content verified with full multi-hop trust cookies. ".repeat(10);
        let (base, log) = spawn_warmup_mock(move |req| match req.path.as_str() {
            "/" => (
                "200 OK",
                vec![("Set-Cookie", "step1=alpha; Path=/".into())],
                r#"<html><body>
                    <a href="/logout">Logout</a>
                    <a href="/login">Login</a>
                    <a href="/items/delete">Delete</a>
                    <a href="https://evil.example/steal">Evil</a>
                    <a href="/categories">Categories</a>
                </body></html>"#
                    .to_owned(),
            ),
            "/categories" => (
                "200 OK",
                vec![("Set-Cookie", "step2=beta; Path=/".into())],
                r#"<html><body>
                    <a href="/checkout">Checkout</a>
                    <a href="/categories/tech">Tech</a>
                </body></html>"#
                    .to_owned(),
            ),
            "/categories/tech" => (
                "200 OK",
                vec![("Set-Cookie", "step3=gamma; Path=/".into())],
                // Extra 4th hop link MUST NOT be visited (max 3 hops).
                r#"<html><body>
                    <a href="/categories/tech/page-2">Page 2</a>
                </body></html>"#
                    .to_owned(),
            ),
            "/articles/deep" => {
                let cookie = req.headers.get("cookie").map(String::as_str).unwrap_or("");
                let referer = req.headers.get("referer").map(String::as_str).unwrap_or("");
                if cookie.contains("step1=alpha")
                    && cookie.contains("step2=beta")
                    && cookie.contains("step3=gamma")
                    && referer.ends_with("/categories/tech")
                {
                    (
                        "200 OK",
                        vec![],
                        format!("<html><body><article><h1>Warmed</h1><p>{article_body}</p></article></body></html>"),
                    )
                } else {
                    (
                        "403 Forbidden",
                        vec![],
                        "<html><body>Access Denied: missing trust session</body></html>".to_owned(),
                    )
                }
            }
            _ => ("404 Not Found", vec![], "not found".to_owned()),
        })
        .await;

        let client = HttpClient::new(HttpOptions {
            direct: true,
            ..HttpOptions::default()
        })
        .unwrap();
        let fetcher = Fetcher::new(
            client,
            FetchOptions {
                trust_warmup: true,
                ..FetchOptions::default()
            },
        );
        let target = format!("{base}/articles/deep");
        let resp = fetcher
            .fetch(HttpRequest::get(&target), FetchTier::Http)
            .await
            .expect("trust warmup should unlock target page");

        assert_eq!(resp.status, 200);
        let meta = resp.warmup.expect("warmup metadata attached");
        assert!(meta.performed);
        assert_eq!(meta.max_hops, TRUST_WARMUP_MAX_HOPS);
        assert_eq!(meta.hops.len(), 3);
        assert_eq!(meta.cookies_collected, 3);
        assert_eq!(
            meta.path,
            vec![
                format!("{base}/"),
                format!("{base}/categories"),
                format!("{base}/categories/tech"),
            ]
        );
        assert!(meta.hops[1].delay_ms >= TRUST_WARMUP_MIN_DELAY_MS);
        assert!(meta.hops[2].delay_ms >= TRUST_WARMUP_MIN_DELAY_MS);

        let recorded = log.lock().unwrap();
        let paths: Vec<&str> = recorded.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["/", "/categories", "/categories/tech", "/articles/deep"]
        );
        // Verify Referer chaining across hops.
        assert!(!recorded[0].headers.contains_key("referer"));
        assert_eq!(
            recorded[1].headers.get("referer").map(String::as_str),
            Some(format!("{base}/").as_str())
        );
        assert_eq!(
            recorded[2].headers.get("referer").map(String::as_str),
            Some(format!("{base}/categories").as_str())
        );
        assert_eq!(
            recorded[3].headers.get("referer").map(String::as_str),
            Some(format!("{base}/categories/tech").as_str())
        );
        // Verify cookie accumulation on hop 2 and hop 3.
        assert!(recorded[1]
            .headers
            .get("cookie")
            .is_some_and(|c| c.contains("step1=alpha")));
        assert!(recorded[2]
            .headers
            .get("cookie")
            .is_some_and(|c| c.contains("step1=alpha") && c.contains("step2=beta")));
    }

    #[tokio::test]
    async fn trust_warmup_enforces_ssrf_guard_when_public_only_enabled() {
        let client = HttpClient::new(HttpOptions {
            direct: true,
            block_internal_destinations: true,
            ..HttpOptions::default()
        })
        .unwrap();
        let fetcher = Fetcher::new(
            client,
            FetchOptions {
                trust_warmup: true,
                ..FetchOptions::default()
            },
        );
        let err = fetcher
            .fetch(
                HttpRequest::get("http://127.0.0.1:9/articles/deep"),
                FetchTier::Http,
            )
            .await
            .expect_err("SSRF guard must block loopback warmup");
        assert!(
            err.message.contains("hop 1") && err.message.contains("ssrf_guard"),
            "unexpected error message: {}",
            err.message
        );
    }
}
