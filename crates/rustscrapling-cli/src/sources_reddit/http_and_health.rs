use std::future::Future;
use std::time::{Duration, Instant};

use rustscrapling_http::{ErrorKind, HttpClient, HttpOptions, HttpRequest, HttpResponse};
use tokio::task::JoinSet;
use url::Url;

use super::render_and_cache::{read_redlib_health_cache, sha256_hex, write_redlib_health_cache};
use super::*;
use crate::sources_common::{decode_response_text, env_non_empty, MirrorCircuitBreaker};

/// Zero-allocation ASCII case-insensitive substring check (`needle` must be lowercase ASCII).
#[inline]
pub(super) fn contains_ascii_ci(haystack: &str, needle_lower: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() {
        return true;
    }
    if n.len() > h.len() {
        return false;
    }
    let first_lo = n[0];
    let first_hi = first_lo.to_ascii_uppercase();
    let last_start = h.len() - n.len();
    let mut i = 0usize;
    if first_lo != first_hi {
        while i <= last_start {
            let Some(rel) = h[i..=last_start]
                .iter()
                .position(|&b| (b | 0x20) == first_lo)
            else {
                return false;
            };
            let pos = i + rel;
            if h[pos..pos + n.len()].eq_ignore_ascii_case(n) {
                return true;
            }
            i = pos + 1;
        }
    } else {
        while i <= last_start {
            let Some(rel) = h[i..=last_start].iter().position(|&b| b == first_lo) else {
                return false;
            };
            let pos = i + rel;
            if h[pos..pos + n.len()].eq_ignore_ascii_case(n) {
                return true;
            }
            i = pos + 1;
        }
    }
    false
}

/// Canonical circuit-breaker key scoped by `(channel, origin)` so distinct mirrors
/// and mock servers never collide.
pub(super) fn reddit_breaker_key(channel: &str, origin: &str) -> String {
    format!("reddit:{channel}:{}", origin.trim_end_matches('/'))
}

/// Returns `true` when a Reddit leg failure should immediately trip the circuit breaker.
pub(super) fn is_severe_reddit_failure(kind: &FailureKind) -> bool {
    matches!(
        kind,
        FailureKind::RateLimited
            | FailureKind::BotWall(_)
            | FailureKind::Transport
            | FailureKind::HttpStatus(403 | 500..=599)
    )
}

// ---------------------------------------------------------------------------
// HTTP Client, Redirect Guard, Body Cap, and Bot-Wall Classification
// ---------------------------------------------------------------------------

pub(super) fn build_http_client(
    timeout: Duration,
    max_body_bytes: usize,
    direct: bool,
) -> Result<HttpClient, String> {
    let mut options = HttpOptions {
        direct,
        timeout,
        connect_timeout: timeout.min(Duration::from_millis(1_800)),
        read_timeout: timeout,
        retries: 0, // Respect 429: never retry in-channel; demote immediately.
        follow_redirects: false,
        max_body_bytes,
        ..Default::default()
    };
    crate::policy::guard_http(&mut options);
    HttpClient::new(options).map_err(|e| {
        typed_error(
            "transport",
            &format!("HTTP client initialization failed: {e}"),
            "Check network/proxy configuration",
            None,
        )
    })
}

pub(super) fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

pub(super) fn detect_bot_wall_redirect(
    location: &str,
    headers: &[(String, String)],
) -> Option<&'static str> {
    if contains_ascii_ci(location, "gandalf") || header_value(headers, "x-gandalf").is_some() {
        return Some("gandalf");
    }
    if contains_ascii_ci(location, "anubis")
        || contains_ascii_ci(location, "/.within.website/x/cmd/anubis")
    {
        return Some("anubis");
    }
    if contains_ascii_ci(location, "/cdn-cgi/challenge") || contains_ascii_ci(location, "__cf_chl")
    {
        return Some("cloudflare");
    }
    None
}

/// Returns `true` when `text` contains unambiguous Reddit network-security block
/// boilerplate that must never be returned as a valid post or comment.
#[inline]
pub(super) fn is_reddit_block_text(text: &str) -> bool {
    contains_ascii_ci(text, "whoa there, pardner")
        || contains_ascii_ci(text, "you've been blocked by network security")
        || contains_ascii_ci(text, "blocked by network security")
        || contains_ascii_ci(text, "prove your humanity")
}

/// Classify bot-wall responses cleanly without confusing them with 429, empty
/// results, or transport errors. Scans zero-allocation over the response prefix
/// instead of allocating a full-body lowercase copy.
pub fn classify_bot_wall(
    status: u16,
    headers: &[(String, String)],
    body: &str,
) -> Option<&'static str> {
    if header_value(headers, "x-gandalf").is_some() {
        return Some("gandalf");
    }
    if let Some(cf_mitigated) = header_value(headers, "cf-mitigated") {
        if contains_ascii_ci(cf_mitigated, "challenge") {
            return Some("cloudflare");
        }
    }

    let trimmed = body.trim_start();
    if status == 200 && (trimmed.starts_with('{') || trimmed.starts_with('[')) {
        // Guard against HTTP 200 JSON block/error envelopes (e.g. Reddit returning
        // `{"message":"Blocked","error":403}` or block text inside a small JSON payload).
        if trimmed.len() <= 2048
            && (is_reddit_block_text(trimmed)
                || (contains_ascii_ci(trimmed, "\"error\"")
                    && (contains_ascii_ci(trimmed, "\"blocked\"")
                        || contains_ascii_ci(trimmed, "\"forbidden\"")
                        || contains_ascii_ci(trimmed, "403"))))
        {
            return Some("reddit_block");
        }
        return None;
    }

    // Bot-wall challenge pages are compact HTML shells; cap scan window at 64 KiB
    // on a UTF-8 char boundary so multi-megabyte listings stay O(1) without allocs.
    let scan_end = if body.len() > 65_536 {
        let mut idx = 65_536;
        while idx > 0 && !body.is_char_boundary(idx) {
            idx -= 1;
        }
        idx
    } else {
        body.len()
    };
    let head = &body[..scan_end];

    let looks_like_feed_or_listing = contains_ascii_ci(head, "<feed")
        || contains_ascii_ci(head, "<rss")
        || contains_ascii_ci(head, "class=\"post\"")
        || contains_ascii_ci(head, "class=\"post ");

    // Strong markers that are unambiguous even on HTTP 200 challenge pages.
    if contains_ascii_ci(head, "/.well-known/gandalf")
        || contains_ascii_ci(head, "gandalf proof of work")
        || (contains_ascii_ci(head, "gandalf")
            && (status == 403 || status == 307 || contains_ascii_ci(head, "pow")))
    {
        return Some("gandalf");
    }

    if contains_ascii_ci(head, "making sure you're not a bot")
        || contains_ascii_ci(head, "making sure you&#39;re not a bot")
        || contains_ascii_ci(head, "anubis_challenge")
        || contains_ascii_ci(head, "techaro.lol/anubis")
        || contains_ascii_ci(head, "/.within.website/x/cmd/anubis")
        || (contains_ascii_ci(head, "anubis")
            && !looks_like_feed_or_listing
            && contains_ascii_ci(head, "oh noes"))
    {
        return Some("anubis");
    }

    if contains_ascii_ci(head, "/cdn-cgi/challenge-platform")
        || contains_ascii_ci(head, "cf_chl_opt")
        || contains_ascii_ci(head, "<title>just a moment")
        || contains_ascii_ci(head, "attention required! | cloudflare")
        || (contains_ascii_ci(head, "cloudflare")
            && (status == 403 || status == 503)
            && !looks_like_feed_or_listing)
    {
        return Some("cloudflare");
    }

    if is_reddit_block_text(head)
        || (status == 403 && contains_ascii_ci(head, "reddit") && !looks_like_feed_or_listing)
    {
        return Some("reddit_block");
    }

    None
}

pub(super) fn leg_budget(
    deadline: tokio::time::Instant,
    cap: Option<Duration>,
) -> Option<Duration> {
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return None;
    }
    Some(match cap {
        Some(c) => remaining.min(c),
        None => remaining,
    })
}

pub(super) async fn run_with_budget<T, F>(
    deadline: tokio::time::Instant,
    cap: Option<Duration>,
    fut: F,
) -> Result<T, ChannelFailure>
where
    F: Future<Output = Result<T, ChannelFailure>>,
{
    let Some(budget) = leg_budget(deadline, cap) else {
        return Err(ChannelFailure::new(
            FailureKind::Skipped,
            None,
            "ladder deadline budget exhausted",
        ));
    };
    match tokio::time::timeout(budget, fut).await {
        Ok(res) => res,
        Err(_) => Err(ChannelFailure::new(
            FailureKind::Transport,
            None,
            format!("leg timed out after {}ms budget", budget.as_millis()),
        )),
    }
}

pub(super) async fn fetch_checked(
    client: &HttpClient,
    url_str: &str,
    accept: &str,
    max_redirects: usize,
    max_body_bytes: usize,
) -> Result<(HttpResponse, String), ChannelFailure> {
    fetch_checked_with_ua(
        client,
        url_str,
        accept,
        DEFAULT_USER_AGENT,
        max_redirects,
        max_body_bytes,
    )
    .await
}

pub(super) async fn fetch_checked_with_ua(
    client: &HttpClient,
    url_str: &str,
    accept: &str,
    user_agent: &str,
    max_redirects: usize,
    max_body_bytes: usize,
) -> Result<(HttpResponse, String), ChannelFailure> {
    let initial_url = Url::parse(url_str).map_err(|e| {
        ChannelFailure::new(
            FailureKind::Transport,
            None,
            format!("invalid URL {url_str}: {e}"),
        )
    })?;

    let mut current_url = initial_url.clone();
    for hop in 0..=max_redirects {
        let req = HttpRequest::get(current_url.as_str())
            .header("User-Agent", user_agent)
            .header("Accept", accept)
            .header("Accept-Language", "en-US,en;q=0.9");

        let resp = client.request(req).await.map_err(|err| match err.kind {
            ErrorKind::BodyTooLarge => ChannelFailure::new(
                FailureKind::ResponseTooLarge,
                err.status,
                format!("response exceeded max_body_bytes ({max_body_bytes})"),
            ),
            _ => ChannelFailure::new(FailureKind::Transport, err.status, err.to_string()),
        })?;

        if resp.body.len() > max_body_bytes {
            return Err(ChannelFailure::new(
                FailureKind::ResponseTooLarge,
                Some(resp.status),
                format!(
                    "response body {} bytes exceeds limit {}",
                    resp.body.len(),
                    max_body_bytes
                ),
            ));
        }

        if matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
            let Some(location) = header_value(&resp.headers, "location") else {
                return Err(ChannelFailure::new(
                    FailureKind::RedirectBlocked,
                    Some(resp.status),
                    "redirect response missing Location header",
                ));
            };
            if let Some(provider) = detect_bot_wall_redirect(location, &resp.headers) {
                return Err(ChannelFailure::new(
                    FailureKind::BotWall(provider.to_owned()),
                    Some(resp.status),
                    format!("bot wall redirect ({provider}) to {location}"),
                ));
            }
            if hop >= max_redirects {
                return Err(ChannelFailure::new(
                    FailureKind::RedirectBlocked,
                    Some(resp.status),
                    format!("redirect limit ({max_redirects}) exceeded"),
                ));
            }
            current_url = validate_redirect_target(&initial_url, &current_url, location).map_err(
                |reason| {
                    ChannelFailure::new(FailureKind::RedirectBlocked, Some(resp.status), reason)
                },
            )?;
            continue;
        }

        let text = decode_response_text(&resp);

        if resp.status == 429 {
            let retry_after = header_value(&resp.headers, "retry-after")
                .map(|v| format!(" (Retry-After: {v})"))
                .unwrap_or_default();
            return Err(ChannelFailure::new(
                FailureKind::RateLimited,
                Some(429),
                format!("HTTP 429 rate limited{retry_after}; demoting immediately without retry"),
            ));
        }

        if let Some(provider) = classify_bot_wall(resp.status, &resp.headers, &text) {
            return Err(ChannelFailure::new(
                FailureKind::BotWall(provider.to_owned()),
                Some(resp.status),
                format!("bot wall detected ({provider}, HTTP {})", resp.status),
            ));
        }

        if !(200..300).contains(&resp.status) {
            return Err(ChannelFailure::new(
                FailureKind::HttpStatus(resp.status),
                Some(resp.status),
                format!("HTTP {}", resp.status),
            ));
        }

        return Ok((resp, text));
    }

    Err(ChannelFailure::new(
        FailureKind::RedirectBlocked,
        None,
        format!("redirect limit ({max_redirects}) exceeded"),
    ))
}

// ---------------------------------------------------------------------------
// Redlib Public Instance Health Probe + Cache
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(super) struct RedlibInstanceHealth {
    pub(super) base_url: String,
    pub(super) healthy: bool,
    pub(super) latency_ms: u64,
    pub(super) status: Option<u16>,
    pub(super) failure_kind: Option<FailureKind>,
    pub(super) detail: Option<String>,
}

pub(super) fn resolve_redlib_instances(cli_override: Option<&str>) -> Result<Vec<String>, String> {
    if let Some(raw) = cli_override.filter(|s| !s.trim().is_empty()) {
        return Ok(parse_instance_list(raw));
    }
    if let Some(raw) = env_non_empty("RUSTSCRAPLING_REDLIB_INSTANCES") {
        return Ok(parse_instance_list(&raw));
    }
    if let Some(path) = env_non_empty("RUSTSCRAPLING_REDLIB_INSTANCES_FILE") {
        let content = std::fs::read_to_string(&path).map_err(|e| {
            typed_error(
                "invalid_arguments",
                &format!("failed to read RUSTSCRAPLING_REDLIB_INSTANCES_FILE ({path}): {e}"),
                "Check the file path and permissions",
                None,
            )
        })?;
        if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&content) {
            let urls: Vec<String> = arr
                .into_iter()
                .filter_map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .or_else(|| v.get("url").and_then(Value::as_str).map(str::to_owned))
                })
                .map(|s| s.trim().trim_end_matches('/').to_owned())
                .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
                .collect();
            return Ok(urls);
        }
        return Ok(parse_instance_list(&content));
    }
    Ok(DEFAULT_REDLIB_INSTANCES
        .iter()
        .map(|s| (*s).to_owned())
        .collect())
}

pub(super) fn parse_instance_list(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in raw.split([',', '\n', '\r']) {
        let trimmed = part.trim().trim_end_matches('/');
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if (trimmed.starts_with("http://") || trimmed.starts_with("https://"))
            && !out.iter().any(|existing| existing == trimmed)
        {
            out.push(trimmed.to_owned());
        }
    }
    out
}

pub(super) async fn probe_redlib_instances(
    cfg: &ResolvedConfig,
    max_budget: Duration,
    breaker: &MirrorCircuitBreaker,
) -> Vec<RedlibInstanceHealth> {
    if cfg.redlib_instances.is_empty() || max_budget.is_zero() {
        return Vec::new();
    }

    // Filter out circuit-open instances in 0ms before any disk cache or network probe.
    let mut skipped_open = Vec::new();
    let mut active_instances = Vec::with_capacity(cfg.redlib_instances.len());
    for base in &cfg.redlib_instances {
        let key = reddit_breaker_key("redlib", base);
        if breaker.is_open(&key) {
            skipped_open.push(RedlibInstanceHealth {
                base_url: base.clone(),
                healthy: false,
                latency_ms: 0,
                status: None,
                failure_kind: Some(FailureKind::Skipped),
                detail: Some("circuit breaker open (recent failure/rate-limit)".to_owned()),
            });
        } else {
            active_instances.push(base.clone());
        }
    }

    if active_instances.is_empty() {
        return skipped_open;
    }

    let list_fingerprint = sha256_hex(&active_instances.join(","));
    if !cfg.no_cache && cfg.probe_ttl_secs > 0 {
        if let Some(mut cached) =
            read_redlib_health_cache(&cfg.cache_dir, &list_fingerprint, cfg.probe_ttl_secs)
        {
            cached.extend(skipped_open);
            return cached;
        }
    }

    let effective_timeout = cfg.probe_timeout.min(max_budget);
    let Ok(probe_client) = build_http_client(
        effective_timeout,
        256 * 1024.min(cfg.max_body_bytes),
        cfg.direct,
    ) else {
        let mut out: Vec<RedlibInstanceHealth> = active_instances
            .iter()
            .map(|u| RedlibInstanceHealth {
                base_url: u.clone(),
                healthy: false,
                latency_ms: 0,
                status: None,
                failure_kind: Some(FailureKind::Transport),
                detail: Some("probe client init failed".to_owned()),
            })
            .collect();
        out.extend(skipped_open);
        return out;
    };

    let mut set = JoinSet::new();
    for base in active_instances.clone() {
        let client = probe_client.clone();
        let max_redirects = cfg.max_redirects;
        let max_body = 256 * 1024.min(cfg.max_body_bytes);
        set.spawn(async move {
            let probe_url = format!("{base}/settings");
            let t0 = Instant::now();
            match fetch_checked(
                &client,
                &probe_url,
                "text/html,*/*;q=0.8",
                max_redirects,
                max_body,
            )
            .await
            {
                Ok((resp, _body)) => RedlibInstanceHealth {
                    base_url: base,
                    healthy: true,
                    latency_ms: t0.elapsed().as_millis() as u64,
                    status: Some(resp.status),
                    failure_kind: None,
                    detail: None,
                },
                Err(failure) => RedlibInstanceHealth {
                    base_url: base,
                    healthy: false,
                    latency_ms: t0.elapsed().as_millis() as u64,
                    status: failure.status,
                    failure_kind: Some(failure.kind),
                    detail: Some(failure.detail),
                },
            }
        });
    }

    let mut results = Vec::with_capacity(active_instances.len() + skipped_open.len());
    let _ = tokio::time::timeout(max_budget, async {
        while let Some(joined) = set.join_next().await {
            if let Ok(item) = joined {
                results.push(item);
            }
        }
    })
    .await;
    set.abort_all();
    for base in &active_instances {
        if !results.iter().any(|r| &r.base_url == base) {
            results.push(RedlibInstanceHealth {
                base_url: base.clone(),
                healthy: false,
                latency_ms: max_budget.as_millis() as u64,
                status: None,
                failure_kind: Some(FailureKind::Transport),
                detail: Some(format!(
                    "health probe timed out after {}ms budget",
                    max_budget.as_millis()
                )),
            });
        }
    }

    // Update circuit breaker state from probe results.
    for r in &results {
        let key = reddit_breaker_key("redlib", &r.base_url);
        if r.healthy {
            breaker.record_success(&key, r.latency_ms);
        } else {
            let severe = r
                .failure_kind
                .as_ref()
                .is_some_and(is_severe_reddit_failure);
            breaker.record_failure(
                &key,
                r.detail.as_deref().unwrap_or("redlib probe failed"),
                severe,
            );
        }
    }

    // Rank healthy instances first (highest breaker health score, then lowest latency),
    // then unhealthy instances.
    results.sort_by(|a, b| {
        (!a.healthy).cmp(&(!b.healthy)).then_with(|| {
            let sa = breaker.health_score(&reddit_breaker_key("redlib", &a.base_url));
            let sb = breaker.health_score(&reddit_breaker_key("redlib", &b.base_url));
            sb.partial_cmp(&sa)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.latency_ms.cmp(&b.latency_ms))
                .then_with(|| a.base_url.cmp(&b.base_url))
        })
    });

    if !cfg.no_cache && cfg.probe_ttl_secs > 0 {
        write_redlib_health_cache(&cfg.cache_dir, &list_fingerprint, &results);
    }

    results.extend(skipped_open);
    results
}
