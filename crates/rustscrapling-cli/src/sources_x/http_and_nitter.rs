use std::path::Path;
use std::time::{Duration, Instant};

use rustscrapling_http::{HttpClient, HttpError, HttpOptions, HttpRequest, HttpResponse};
use serde_json::Value;
use url::Url;

use super::*;
use crate::sources_common::{
    atomic_write_bytes, decode_response_text, now_unix_secs as now_epoch_secs,
    validate_redirect_target as common_validate_redirect_target,
};

const ANUBIS_MARKERS: &[&str] = &[
    "anubis_challenge",
    "techaro.lol/anubis",
    "making sure you're not a bot",
    "making sure you\u{2019}re not a bot",
    "anubis requires javascript",
    "powered by anubis",
];

const CLOUDFLARE_MARKERS: &[&str] = &[
    "just a moment...",
    "cf-browser-verification",
    "cf-chl-bypass",
    "cf_chl_opt",
    "cloudflare ray id",
    "attention required! | cloudflare",
    "/cdn-cgi/challenge-platform/",
    "challenges.cloudflare.com/turnstile",
];

const GENERIC_BOT_WALL_MARKERS: &[&str] = &[
    "verify you are human",
    "bot verification required",
    "proof-of-work challenge",
    "complete the captcha",
];

// ---------------------------------------------------------------------------
// Bot-Wall Classification & Safe Same-Host HTTPS HTTP Fetch
// ---------------------------------------------------------------------------

/// Inspect HTTP status, headers, and body to distinguish bot-walls (Anubis,
/// Cloudflare, generic challenges) from 429 rate limits, 403 forbidden, 5xx,
/// and legitimate 200 responses.
pub fn classify_http_response(
    status: u16,
    headers: &[(String, String)],
    body: &str,
) -> Option<ChannelFailure> {
    let lower_body = body.to_ascii_lowercase();

    // Header-level Cloudflare challenge check
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("cf-mitigated") && v.to_ascii_lowercase().contains("challenge") {
            return Some(ChannelFailure::new(
                ChannelFailureKind::BotWall,
                Some(status),
                format!("Cloudflare challenge header (HTTP {status})"),
            ));
        }
    }

    // Body-level Anubis / Cloudflare / generic bot-wall marker detection.
    // Checked even on HTTP 200 because Anubis/Cloudflare sometimes return 200
    // with an interstitial challenge page.
    for marker in ANUBIS_MARKERS {
        if lower_body.contains(marker) {
            return Some(ChannelFailure::new(
                ChannelFailureKind::BotWall,
                Some(status),
                format!("Anubis bot-wall detected (marker: {marker}, HTTP {status})"),
            ));
        }
    }
    for marker in CLOUDFLARE_MARKERS {
        if lower_body.contains(marker) {
            return Some(ChannelFailure::new(
                ChannelFailureKind::BotWall,
                Some(status),
                format!("Cloudflare bot-wall detected (marker: {marker}, HTTP {status})"),
            ));
        }
    }
    if status != 200 || lower_body.contains("<html") {
        for marker in GENERIC_BOT_WALL_MARKERS {
            if lower_body.contains(marker) {
                return Some(ChannelFailure::new(
                    ChannelFailureKind::BotWall,
                    Some(status),
                    format!("Bot verification wall detected (marker: {marker}, HTTP {status})"),
                ));
            }
        }
    }

    match status {
        200..=299 => None,
        429 => Some(ChannelFailure::new(
            ChannelFailureKind::RateLimited,
            Some(status),
            "HTTP 429 Too Many Requests",
        )),
        401 | 403 => Some(ChannelFailure::new(
            ChannelFailureKind::Forbidden,
            Some(status),
            format!("HTTP {status} Forbidden"),
        )),
        404 => Some(ChannelFailure::new(
            ChannelFailureKind::NotFound,
            Some(status),
            "HTTP 404 Not Found",
        )),
        500..=599 => Some(ChannelFailure::new(
            ChannelFailureKind::UpstreamError,
            Some(status),
            format!("HTTP {status} Upstream Error"),
        )),
        other => Some(ChannelFailure::new(
            ChannelFailureKind::UpstreamError,
            Some(other),
            format!("HTTP {other}"),
        )),
    }
}

/// Validate a redirect hop: enforce same-host and HTTPS-only (no cross-host
/// redirects and no HTTPS -> HTTP downgrades; loopback HTTP -> HTTP allowed
/// only for local mock servers and local RustXNG).
pub fn validate_redirect_target(current: &Url, location: &str) -> Result<Url, ChannelFailure> {
    common_validate_redirect_target(current, current, location)
        .map_err(|msg| ChannelFailure::new(ChannelFailureKind::RedirectBlocked, None, msg))
}

pub(super) fn build_http_client(
    timeout: Duration,
    direct: bool,
    max_body_bytes: usize,
) -> Result<HttpClient, String> {
    let mut opts = HttpOptions {
        impersonate: Some("chrome".to_owned()),
        stealthy_headers: true,
        retries: 0,
        retry_on_status: false,
        follow_redirects: false,
        timeout,
        connect_timeout: timeout.min(Duration::from_secs(10)),
        read_timeout: timeout,
        max_body_bytes,
        direct,
        ip_family_failover: false,
        ..Default::default()
    };
    policy::guard_http(&mut opts);
    HttpClient::new(opts).map_err(|e| format!("http client init failed: {e}"))
}

pub(super) fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

pub(super) async fn fetch_checked(
    client: &HttpClient,
    initial_url: &str,
    accept: &str,
    max_body_bytes: usize,
) -> Result<(HttpResponse, String), ChannelFailure> {
    fetch_checked_with_ua(
        client,
        initial_url,
        accept,
        BROWSER_USER_AGENT,
        max_body_bytes,
    )
    .await
}

pub(super) async fn fetch_checked_with_ua(
    client: &HttpClient,
    initial_url: &str,
    accept: &str,
    user_agent: &str,
    max_body_bytes: usize,
) -> Result<(HttpResponse, String), ChannelFailure> {
    let mut current = Url::parse(initial_url).map_err(|e| {
        ChannelFailure::new(
            ChannelFailureKind::Transport,
            None,
            format!("invalid URL '{initial_url}': {e}"),
        )
    })?;

    for _hop in 0..=MAX_REDIRECTS {
        let req = HttpRequest::get(current.as_str())
            .header("User-Agent", user_agent)
            .header("Accept", accept)
            .header("Accept-Language", "ja,en-US;q=0.9,en;q=0.8");

        let resp = client.request(req).await.map_err(|e: HttpError| {
            ChannelFailure::new(
                ChannelFailureKind::Transport,
                e.status,
                format!("{}: {}", e.kind.as_str(), e.message),
            )
        })?;

        if matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
            let Some(loc) = header_value(&resp.headers, "location") else {
                return Err(ChannelFailure::new(
                    ChannelFailureKind::RedirectBlocked,
                    Some(resp.status),
                    format!("HTTP {} redirect missing Location header", resp.status),
                ));
            };
            current = validate_redirect_target(&current, loc)?;
            continue;
        }

        if resp.body.len() > max_body_bytes {
            return Err(ChannelFailure::new(
                ChannelFailureKind::Transport,
                Some(resp.status),
                format!(
                    "response body {} bytes exceeds limit {} bytes",
                    resp.body.len(),
                    max_body_bytes
                ),
            ));
        }

        let body_text = decode_response_text(&resp);
        if let Some(fail) = classify_http_response(resp.status, &resp.headers, &body_text) {
            return Err(fail);
        }
        return Ok((resp, body_text));
    }

    Err(ChannelFailure::new(
        ChannelFailureKind::Transport,
        None,
        format!("exceeded maximum redirect hops ({MAX_REDIRECTS})"),
    ))
}

// ---------------------------------------------------------------------------
// Nitter Health Probe & 30-Minute Cache + Immediate Demotion
// ---------------------------------------------------------------------------

pub(super) fn load_nitter_cache(path: &Path) -> NitterHealthCache {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| NitterHealthCache::from_json(&v))
        .unwrap_or_else(|| NitterHealthCache {
            version: 1,
            instances: BTreeMap::new(),
        })
}

pub(super) fn save_nitter_cache(path: &Path, cache: &NitterHealthCache) {
    if let Ok(serialized) = serde_json::to_string_pretty(&cache.to_json()) {
        let _ = atomic_write_bytes(path, serialized.as_bytes());
    }
}

pub(super) fn demote_nitter_instance(path: &Path, instance: &str, reason: &str) {
    let mut cache = load_nitter_cache(path);
    let now = now_epoch_secs();
    let entry = cache
        .instances
        .entry(instance.to_owned())
        .or_insert_with(|| NitterInstanceState {
            url: instance.to_owned(),
            healthy: false,
            latency_ms: None,
            checked_at_epoch: now,
            last_error: None,
            demoted_until_epoch: None,
        });
    entry.healthy = false;
    entry.checked_at_epoch = now;
    entry.last_error = Some(reason.to_owned());
    entry.demoted_until_epoch = Some(now + NITTER_DEMOTION_TTL_SECS);
    save_nitter_cache(path, &cache);
}

pub(super) async fn probe_single_nitter(
    instance: String,
    timeout: Duration,
    direct: bool,
    max_body_bytes: usize,
) -> NitterInstanceState {
    let started = Instant::now();
    let now = now_epoch_secs();
    let probe_timeout = timeout.min(Duration::from_secs(NITTER_PROBE_MAX_TIMEOUT_SECS));
    let client = match build_http_client(probe_timeout, direct, max_body_bytes) {
        Ok(c) => c,
        Err(e) => {
            return NitterInstanceState {
                url: instance,
                healthy: false,
                latency_ms: Some(started.elapsed().as_millis() as u64),
                checked_at_epoch: now,
                last_error: Some(e),
                demoted_until_epoch: None,
            };
        }
    };

    let probe_url = format!("{}/search?f=tweets&q=test", instance.trim_end_matches('/'));
    match fetch_checked(
        &client,
        &probe_url,
        "text/html,application/xhtml+xml,*/*;q=0.8",
        max_body_bytes,
    )
    .await
    {
        Ok((_resp, _body)) => NitterInstanceState {
            url: instance,
            healthy: true,
            latency_ms: Some(started.elapsed().as_millis() as u64),
            checked_at_epoch: now,
            last_error: None,
            demoted_until_epoch: None,
        },
        Err(fail) => NitterInstanceState {
            url: instance,
            healthy: false,
            latency_ms: Some(started.elapsed().as_millis() as u64),
            checked_at_epoch: now,
            last_error: Some(format!("{}: {}", fail.kind.as_str(), fail.detail)),
            demoted_until_epoch: Some(now + NITTER_DEMOTION_TTL_SECS),
        },
    }
}

/// Return Nitter instances ordered with healthy, lowest-latency instances first.
/// Uses the 30-minute disk cache and runs parallel health probes for stale/unseen entries.
pub(super) async fn select_ordered_nitter_instances(cfg: &XConfig) -> Vec<String> {
    if cfg.nitter_instances.is_empty() {
        return Vec::new();
    }

    let mut cache = load_nitter_cache(&cfg.cache_path);
    let now = now_epoch_secs();

    let mut stale = Vec::new();
    for inst in &cfg.nitter_instances {
        let is_fresh = cache.instances.get(inst).is_some_and(|st| {
            let age = now.saturating_sub(st.checked_at_epoch);
            let still_demoted = st.demoted_until_epoch.is_some_and(|until| now < until);
            age < NITTER_CACHE_TTL_SECS || still_demoted
        });
        if !is_fresh {
            stale.push(inst.clone());
        }
    }

    if !stale.is_empty() {
        let mut handles = Vec::with_capacity(stale.len());
        for inst in stale {
            let timeout = cfg.timeout;
            let direct = cfg.direct;
            let max_bytes = cfg.max_body_bytes;
            handles.push(tokio::spawn(async move {
                probe_single_nitter(inst, timeout, direct, max_bytes).await
            }));
        }
        for handle in handles {
            if let Ok(state) = handle.await {
                cache.instances.insert(state.url.clone(), state);
            }
        }
        save_nitter_cache(&cfg.cache_path, &cache);
    }

    let mut scored: Vec<(bool, u64, usize, String)> = cfg
        .nitter_instances
        .iter()
        .enumerate()
        .map(|(idx, inst)| {
            let st = cache.instances.get(inst);
            let demoted = st
                .and_then(|s| s.demoted_until_epoch)
                .is_some_and(|until| now < until);
            let healthy = st.is_some_and(|s| s.healthy) && !demoted;
            let latency = st.and_then(|s| s.latency_ms).unwrap_or(u64::MAX);
            (healthy, latency, idx, inst.clone())
        })
        .collect();

    // Healthy first, then lowest latency, then original list order
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    scored.into_iter().map(|(_, _, _, inst)| inst).collect()
}
