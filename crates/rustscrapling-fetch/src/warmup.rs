//! Deep-page homepage warmup and per-host warmup preference learning (Issue #131).
//!
//! When fetching a deep URL (`path != "/"`) over HTTP encounters a WAF block
//! (`Blocked`) or an empty response (`Empty`), performs at most ONE homepage
//! warmup (`GET <origin>/`) while preserving session cookies, then re-fetches
//! the original target URL with `Referer: <origin>/` and the warmed cookies.
//!
//! Outcomes are learned per host in [`crate::LearningStore`] so future deep-page
//! requests to that host proactively warm up or skip warmup efficiently.

use crate::{
    content_defect, domain, learning, FetchAttempt, FetchAttemptKind, FetchError, FetchErrorKind,
    FetchResponse, FetchTier, Fetcher, Learned, WafVendor, WarmupPreference, WarmupStats,
};
use rustscrapling_http::HttpRequest;
use std::collections::BTreeMap;
use std::time::Instant;
use url::Url;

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
