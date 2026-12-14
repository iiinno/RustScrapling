use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};

use rustscrapling_http::{HttpClient, HttpError, HttpOptions, HttpRequest, HttpResponse};
use serde_json::Value;
use tokio::task::JoinSet;
use url::Url;

use super::commands::mirror_breaker_key;
use super::*;
use crate::sources_common::{
    atomic_write_bytes, decode_response_text, global_mirror_breaker,
    now_unix_secs as now_epoch_secs, validate_redirect_target as common_validate_redirect_target,
};

fn nitter_session_latency() -> &'static RwLock<HashMap<String, u64>> {
    static LATENCIES: OnceLock<RwLock<HashMap<String, u64>>> = OnceLock::new();
    LATENCIES.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Zero-allocation ASCII case-insensitive substring check using a rare
/// non-alphabetic ASCII punctuation anchor byte with std's SIMD `str::find`.
#[inline]
pub(super) fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    let n_bytes = needle.as_bytes();
    let h_bytes = haystack.as_bytes();
    let nlen = n_bytes.len();
    if nlen == 0 {
        return true;
    }
    if nlen > h_bytes.len() {
        return false;
    }
    let last_start = h_bytes.len() - nlen;

    // Anchor only on rare non-alphabetic ASCII punctuation (never space `' '`).
    let anchor_off = n_bytes
        .iter()
        .position(|&b| b < 0x80 && !b.is_ascii_alphabetic() && b != b' ');

    if let Some(off) = anchor_off {
        let anchor_ch = n_bytes[off] as char;
        // Advance `cursor` to the first UTF-8 char boundary >= `off`.
        // Since `anchor_ch` is ASCII (< 0x80), it can never appear inside a UTF-8
        // continuation byte (0x80..=0xBF), so skipping continuation bytes is lossless.
        let mut cursor = off;
        while cursor < h_bytes.len() && !haystack.is_char_boundary(cursor) {
            cursor += 1;
        }
        while cursor <= last_start + off {
            let Some(rel) = haystack[cursor..].find(anchor_ch) else {
                return false;
            };
            let found = cursor + rel;
            let start = found - off;
            if start > last_start {
                return false;
            }
            if h_bytes[start..start + nlen].eq_ignore_ascii_case(n_bytes) {
                return true;
            }
            // `found` is an ASCII byte, so `found + 1` is always a UTF-8 char boundary.
            cursor = found + 1;
        }
        return false;
    }

    // Pure-alphabetic (or space-only) ASCII needle: scan using first-byte case fold.
    let first_lo = n_bytes[0].to_ascii_lowercase();
    let rest = &n_bytes[1..];
    let mut i = 0usize;
    while i <= last_start {
        if (h_bytes[i] | 0x20) == first_lo && h_bytes[i + 1..i + nlen].eq_ignore_ascii_case(rest) {
            return true;
        }
        i += 1;
    }
    false
}

/// Inspect a lowercased L1-cache-resident UTF-8 chunk for bot-wall markers.
/// Uses coarse rare-substring pre-filters before checking the full marker lists.
#[inline]
fn classify_lower_chunk(
    chunk: &str,
    status: u16,
    check_generic: bool,
    is_ascii_chunk: bool,
) -> Option<ChannelFailure> {
    if chunk.contains("anubis") || chunk.contains("not a bot") {
        for marker in ANUBIS_MARKERS {
            if is_ascii_chunk && !marker.is_ascii() {
                continue;
            }
            if chunk.contains(marker) {
                return Some(ChannelFailure::new(
                    ChannelFailureKind::BotWall,
                    Some(status),
                    format!("Anubis bot-wall detected (marker: {marker}, HTTP {status})"),
                ));
            }
        }
    }
    if chunk.contains("cloudflare")
        || chunk.contains("cf-")
        || chunk.contains("cf_")
        || chunk.contains("just a moment")
        || chunk.contains("/cdn-cgi/")
    {
        for marker in CLOUDFLARE_MARKERS {
            if chunk.contains(marker) {
                return Some(ChannelFailure::new(
                    ChannelFailureKind::BotWall,
                    Some(status),
                    format!("Cloudflare bot-wall detected (marker: {marker}, HTTP {status})"),
                ));
            }
        }
    }
    if check_generic
        && (chunk.contains("human")
            || chunk.contains("verification")
            || chunk.contains("challenge")
            || chunk.contains("captcha"))
    {
        for marker in GENERIC_BOT_WALL_MARKERS {
            if chunk.contains(marker) {
                return Some(ChannelFailure::new(
                    ChannelFailureKind::BotWall,
                    Some(status),
                    format!("Bot verification wall detected (marker: {marker}, HTTP {status})"),
                ));
            }
        }
    }
    None
}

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
    // Header-level Cloudflare challenge check (zero-alloc)
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("cf-mitigated") && contains_ascii_ci(v, "challenge") {
            return Some(ChannelFailure::new(
                ChannelFailureKind::BotWall,
                Some(status),
                format!("Cloudflare challenge header (HTTP {status})"),
            ));
        }
    }

    // Body-level Anubis / Cloudflare / generic bot-wall marker detection.
    // Lowercase in L1-cache-resident 16 KiB stack chunks (with 48-byte overlap
    // so no marker can span a chunk boundary) to avoid multi-MiB heap clones.
    const CHUNK_SIZE: usize = 16 * 1024;
    const OVERLAP: usize = 48;
    let check_generic = status != 200 || contains_ascii_ci(body, "<html");
    let src = body.as_bytes();
    let mut buf = [0u8; CHUNK_SIZE];
    let mut offset = 0usize;

    while offset < src.len() {
        let mut end = (offset + CHUNK_SIZE).min(src.len());
        // Walk back to a valid UTF-8 char boundary (at most 3 bytes).
        while end > offset && !body.is_char_boundary(end) {
            end -= 1;
        }
        let len = end - offset;
        let slice = &src[offset..end];
        let mut is_ascii_chunk = true;
        for (dst, &b) in buf[..len].iter_mut().zip(slice.iter()) {
            if b >= 0x80 {
                is_ascii_chunk = false;
                *dst = b;
            } else {
                *dst = b.to_ascii_lowercase();
            }
        }
        // SAFETY: ASCII lowercasing preserves UTF-8 validity byte-for-byte, and
        // both `offset` and `end` are verified UTF-8 char boundaries of `body`.
        let lower_chunk = unsafe { std::str::from_utf8_unchecked(&buf[..len]) };
        if let Some(fail) = classify_lower_chunk(lower_chunk, status, check_generic, is_ascii_chunk)
        {
            return Some(fail);
        }
        if end == src.len() {
            break;
        }
        let mut next_offset = end.saturating_sub(OVERLAP);
        while next_offset < end && !body.is_char_boundary(next_offset) {
            next_offset += 1;
        }
        offset = if next_offset <= offset {
            end
        } else {
            next_offset
        };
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

pub(super) fn nitter_breaker_key(instance: &str) -> String {
    mirror_breaker_key(instance, "nitter")
}

pub(super) fn record_nitter_success(instance: &str, latency_ms: u64) {
    let bkey = nitter_breaker_key(instance);
    global_mirror_breaker().record_success(&bkey, latency_ms);
    if let Ok(mut guard) = nitter_session_latency().write() {
        guard.insert(bkey, latency_ms);
    }
}

pub(super) fn demote_nitter_instances_batch(path: &Path, failures: &[(String, String)]) {
    if failures.is_empty() {
        return;
    }
    let breaker = global_mirror_breaker();
    let mut cache = load_nitter_cache(path);
    let now = now_epoch_secs();
    for (instance, reason) in failures {
        breaker.record_failure(&nitter_breaker_key(instance), reason.as_str(), true);
        let entry =
            cache
                .instances
                .entry(instance.clone())
                .or_insert_with(|| NitterInstanceState {
                    url: instance.clone(),
                    healthy: false,
                    latency_ms: None,
                    checked_at_epoch: now,
                    last_error: None,
                    demoted_until_epoch: None,
                });
        entry.healthy = false;
        entry.checked_at_epoch = now;
        entry.last_error = Some(reason.clone());
        entry.demoted_until_epoch = Some(now + NITTER_DEMOTION_TTL_SECS);
    }
    save_nitter_cache(path, &cache);
}

#[allow(dead_code)]
pub(super) fn demote_nitter_instance(path: &Path, instance: &str, reason: &str) {
    demote_nitter_instances_batch(path, &[(instance.to_owned(), reason.to_owned())]);
}

pub(super) async fn probe_single_nitter_with_client(
    client: Arc<HttpClient>,
    instance: String,
    max_body_bytes: usize,
) -> NitterInstanceState {
    let started = Instant::now();
    let now = now_epoch_secs();
    let bkey = nitter_breaker_key(&instance);
    let probe_url = format!("{}/search?f=tweets&q=test", instance.trim_end_matches('/'));
    match fetch_checked(
        &client,
        &probe_url,
        "text/html,application/xhtml+xml,*/*;q=0.8",
        max_body_bytes,
    )
    .await
    {
        Ok((_resp, _body)) => {
            let latency_ms = started.elapsed().as_millis() as u64;
            global_mirror_breaker().record_success(&bkey, latency_ms);
            NitterInstanceState {
                url: instance,
                healthy: true,
                latency_ms: Some(latency_ms),
                checked_at_epoch: now,
                last_error: None,
                demoted_until_epoch: None,
            }
        }
        Err(fail) => {
            let latency_ms = started.elapsed().as_millis() as u64;
            let err_msg = format!("{}: {}", fail.kind.as_str(), fail.detail);
            global_mirror_breaker().record_failure(&bkey, err_msg.as_str(), true);
            NitterInstanceState {
                url: instance,
                healthy: false,
                latency_ms: Some(latency_ms),
                checked_at_epoch: now,
                last_error: Some(err_msg),
                demoted_until_epoch: Some(now + NITTER_DEMOTION_TTL_SECS),
            }
        }
    }
}

/// Return Nitter instances ordered with healthy, circuit-closed, highest-score,
/// lowest-latency instances first. Uses the 30-minute disk cache + in-memory
/// circuit breaker and runs parallel health probes sharing one `HttpClient` for
/// stale/unseen entries.
pub(super) async fn select_ordered_nitter_instances_with_client(
    cfg: &XConfig,
    shared_client: Option<&Arc<HttpClient>>,
) -> Vec<String> {
    if cfg.nitter_instances.is_empty() {
        return Vec::new();
    }

    let mut cache = load_nitter_cache(&cfg.cache_path);
    let now = now_epoch_secs();
    let breaker = global_mirror_breaker();

    let mut stale = Vec::new();
    for inst in &cfg.nitter_instances {
        let is_fresh = cache.instances.get(inst).is_some_and(|st| {
            let age = now.saturating_sub(st.checked_at_epoch);
            let still_demoted = st.demoted_until_epoch.is_some_and(|until| now < until);
            age < NITTER_CACHE_TTL_SECS || still_demoted
        });
        if !is_fresh && !breaker.is_open(&nitter_breaker_key(inst)) {
            stale.push(inst.clone());
        }
    }

    if !stale.is_empty() {
        let probe_timeout = cfg
            .timeout
            .min(Duration::from_secs(NITTER_PROBE_MAX_TIMEOUT_SECS));
        let probe_client = match shared_client {
            Some(c) if cfg.timeout <= probe_timeout => Ok(Arc::clone(c)),
            _ => build_http_client(probe_timeout, cfg.direct, cfg.max_body_bytes).map(Arc::new),
        };
        match probe_client {
            Ok(client) => {
                let mut join_set: JoinSet<NitterInstanceState> = JoinSet::new();
                for inst in stale {
                    let c = Arc::clone(&client);
                    let max_bytes = cfg.max_body_bytes;
                    join_set.spawn(async move {
                        probe_single_nitter_with_client(c, inst, max_bytes).await
                    });
                }
                while let Some(joined) = join_set.join_next().await {
                    if let Ok(state) = joined {
                        cache.instances.insert(state.url.clone(), state);
                    }
                }
                save_nitter_cache(&cfg.cache_path, &cache);
            }
            Err(e) => {
                for inst in stale {
                    cache.instances.insert(
                        inst.clone(),
                        NitterInstanceState {
                            url: inst,
                            healthy: false,
                            latency_ms: Some(0),
                            checked_at_epoch: now,
                            last_error: Some(e.clone()),
                            demoted_until_epoch: None,
                        },
                    );
                }
                save_nitter_cache(&cfg.cache_path, &cache);
            }
        }
    }

    let session_latencies = nitter_session_latency().read().ok();
    let mut scored: Vec<(bool, bool, bool, u64, usize, String)> = cfg
        .nitter_instances
        .iter()
        .enumerate()
        .map(|(idx, inst)| {
            let bkey = nitter_breaker_key(inst);
            let circuit_open = breaker.is_open(&bkey);
            let score = breaker.health_score(&bkey);
            let st = cache.instances.get(inst);
            let demoted = st
                .and_then(|s| s.demoted_until_epoch)
                .is_some_and(|until| now < until);
            let session_ms = session_latencies
                .as_ref()
                .and_then(|m| m.get(&bkey).copied());
            let proven_healthy = session_ms.is_some() && !circuit_open && !demoted;
            let healthy =
                (st.is_some_and(|s| s.healthy) || proven_healthy) && !demoted && !circuit_open;
            let not_degraded = score >= 0.85;
            let latency = session_ms
                .or_else(|| st.and_then(|s| s.latency_ms))
                .unwrap_or(u64::MAX);
            (
                healthy,
                not_degraded,
                proven_healthy,
                latency,
                idx,
                inst.clone(),
            )
        })
        .collect();

    // Healthy + circuit-closed first, then non-degraded, then session-proven healthy,
    // then lowest latency, then original list order.
    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.3.cmp(&b.3))
            .then_with(|| a.4.cmp(&b.4))
    });
    scored
        .into_iter()
        .map(|(_, _, _, _, _, inst)| inst)
        .collect()
}

#[allow(dead_code)]
pub(super) async fn select_ordered_nitter_instances(cfg: &XConfig) -> Vec<String> {
    select_ordered_nitter_instances_with_client(cfg, None).await
}
