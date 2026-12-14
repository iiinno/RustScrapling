use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustscrapling_http::HttpClient;
use serde_json::{json, Map, Value};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use url::Url;

use super::http_and_nitter::*;
use super::parsers::*;
use super::yahoo_realtime::*;
use super::*;
use crate::sources_common::{
    global_mirror_breaker, now_unix_secs as now_epoch_secs, typed_error, SourceErrorKind,
};

const HYDRATION_CONCURRENCY: usize = 10;
const STATUS_CACHE_TTL_SECS: u64 = 30 * 60; // 30 minutes
const STATUS_CACHE_MAX_ENTRIES: usize = 500;

// ---------------------------------------------------------------------------
// Query Decomposition & Local Re-Ranking
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueryPlan {
    pub raw: String,
    pub required_terms: Vec<String>,
    pub has_operators: bool,
    pub sub_queries: Vec<String>,
}

/// Tokenize a query into required terms (ignoring X search operators like
/// `lang:`, `since:`, `until:`, `from:`, `to:`, `filter:`, `-negated`) and
/// produce distinctive sub-queries for fallback decomposition.
pub fn build_query_plan(raw_query: &str) -> QueryPlan {
    let trimmed_raw = raw_query.trim();
    let bytes = trimmed_raw.as_bytes();
    let len = bytes.len();
    let mut terms: Vec<String> = Vec::new();
    let mut has_operators = false;
    let mut i = 0usize;

    while i < len {
        // Skip leading whitespace (ASCII fast-path + Unicode whitespace)
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let ch = trimmed_raw[i..].chars().next().unwrap();
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        if ch == '"' {
            i += 1;
            let start = i;
            while i < len && bytes[i] != b'"' {
                i += 1;
            }
            let phrase = trimmed_raw[start..i].trim();
            if i < len && bytes[i] == b'"' {
                i += 1;
            }
            if !phrase.is_empty() {
                terms.push(phrase.to_owned());
            }
            continue;
        }
        let start = i;
        while i < len {
            let b = bytes[i];
            if b < 0x80 {
                if b.is_ascii_whitespace() {
                    break;
                }
                i += 1;
            } else {
                let c = trimmed_raw[i..].chars().next().unwrap();
                if c.is_whitespace() {
                    break;
                }
                i += c.len_utf8();
            }
        }
        let tok = &trimmed_raw[start..i];
        if tok.eq_ignore_ascii_case("or") || tok.eq_ignore_ascii_case("and") {
            has_operators = true;
            continue;
        }
        if tok.starts_with('-') && tok.len() > 1 {
            has_operators = true;
            continue;
        }
        if let Some((prefix, _)) = tok.split_once(':') {
            if prefix.eq_ignore_ascii_case("lang")
                || prefix.eq_ignore_ascii_case("since")
                || prefix.eq_ignore_ascii_case("until")
                || prefix.eq_ignore_ascii_case("from")
                || prefix.eq_ignore_ascii_case("to")
                || prefix.eq_ignore_ascii_case("filter")
                || prefix.eq_ignore_ascii_case("min_faves")
                || prefix.eq_ignore_ascii_case("min_retweets")
                || prefix.eq_ignore_ascii_case("site")
            {
                has_operators = true;
                continue;
            }
        }
        if !tok.is_empty() {
            terms.push(tok.to_owned());
        }
    }

    // Build distinctive sub-queries (longest/most specific terms first, up to 3)
    let mut indices: Vec<(usize, usize)> = terms
        .iter()
        .enumerate()
        .map(|(idx, t)| (t.chars().count(), idx))
        .collect();
    indices.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let mut sub_queries: Vec<String> = Vec::with_capacity(terms.len().min(3));
    for (_, idx) in indices {
        let term = &terms[idx];
        let dup = if term.is_ascii() {
            sub_queries.iter().any(|s| s.eq_ignore_ascii_case(term))
        } else {
            let key = term.to_lowercase();
            sub_queries.iter().any(|s| s.to_lowercase() == key)
        };
        if !dup {
            sub_queries.push(term.clone());
            if sub_queries.len() >= 3 {
                break;
            }
        }
    }

    QueryPlan {
        raw: trimmed_raw.to_owned(),
        required_terms: terms,
        has_operators,
        sub_queries,
    }
}

/// Score posts by term coverage and sort with all-terms-matched posts first,
/// then higher coverage, then native post over profile link, then recency.
pub fn rank_search_posts(posts: &mut [XPost], required_terms: &[String]) -> bool {
    let non_empty_terms: Vec<&str> = required_terms
        .iter()
        .map(String::as_str)
        .filter(|t| !t.is_empty())
        .collect();

    if non_empty_terms.is_empty() {
        for post in posts.iter_mut() {
            post.all_terms_matched = Some(true);
            post.term_coverage = Some(1.0);
            post.matched_terms.clear();
        }
    } else if non_empty_terms.iter().all(|t| t.is_ascii()) {
        // Zero-allocation ASCII fast path: scan post fields directly without building a haystack string.
        let total_terms = non_empty_terms.len();
        let inv_total = 1.0 / (total_terms as f64);
        for post in posts.iter_mut() {
            let handle = post.author_handle.as_deref().unwrap_or("");
            let name = post.author_name.as_deref().unwrap_or("");
            post.matched_terms.clear();
            for &term in &non_empty_terms {
                if contains_ascii_ci(&post.text, term)
                    || contains_ascii_ci(handle, term)
                    || contains_ascii_ci(name, term)
                    || contains_ascii_ci(&post.url, term)
                {
                    post.matched_terms.push(term.to_owned());
                }
            }
            let matched_len = post.matched_terms.len();
            let cov = (matched_len as f64) * inv_total;
            post.all_terms_matched = Some(matched_len == total_terms);
            post.term_coverage = Some((cov * 1000.0).round() / 1000.0);
        }
    } else {
        // Unicode path: pre-lowercase terms once and reuse a single scratch haystack buffer.
        let lowered_terms: Vec<String> = non_empty_terms.iter().map(|t| t.to_lowercase()).collect();
        let total_terms = lowered_terms.len();
        let inv_total = 1.0 / (total_terms as f64);
        let mut scratch = String::with_capacity(256);

        for post in posts.iter_mut() {
            scratch.clear();
            for c in post.text.chars() {
                for lc in c.to_lowercase() {
                    scratch.push(lc);
                }
            }
            scratch.push(' ');
            if let Some(h) = post.author_handle.as_deref() {
                for c in h.chars() {
                    for lc in c.to_lowercase() {
                        scratch.push(lc);
                    }
                }
            }
            scratch.push(' ');
            if let Some(n) = post.author_name.as_deref() {
                for c in n.chars() {
                    for lc in c.to_lowercase() {
                        scratch.push(lc);
                    }
                }
            }
            scratch.push(' ');
            for c in post.url.chars() {
                for lc in c.to_lowercase() {
                    scratch.push(lc);
                }
            }

            post.matched_terms.clear();
            for (&orig, low) in non_empty_terms.iter().zip(lowered_terms.iter()) {
                if scratch.contains(low.as_str()) {
                    post.matched_terms.push(orig.to_owned());
                }
            }
            let matched_len = post.matched_terms.len();
            let cov = (matched_len as f64) * inv_total;
            post.all_terms_matched = Some(matched_len == total_terms);
            post.term_coverage = Some((cov * 1000.0).round() / 1000.0);
        }
    }

    posts.sort_by(|a, b| {
        let a_all = a.all_terms_matched.unwrap_or(false);
        let b_all = b.all_terms_matched.unwrap_or(false);
        let a_cov = a.term_coverage.unwrap_or(0.0);
        let b_cov = b.term_coverage.unwrap_or(0.0);
        let a_is_post = a.kind.as_deref() != Some("profile");
        let b_is_post = b.kind.as_deref() != Some("profile");
        let a_ep = a.created_epoch.unwrap_or(0);
        let b_ep = b.created_epoch.unwrap_or(0);

        b_all
            .cmp(&a_all)
            .then_with(|| b_cov.total_cmp(&a_cov))
            .then_with(|| b_is_post.cmp(&a_is_post))
            .then_with(|| b_ep.cmp(&a_ep))
    });

    posts.iter().any(|p| p.all_terms_matched.unwrap_or(false))
}

// ---------------------------------------------------------------------------
// Capability 1: `read` (Hedged Parallel Racing + Fast Circuit-Breaker across
// FxEmbed v2, FxEmbed v1, Syndication, VxTwitter) + `--unroll`
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadLegKind {
    FxEmbedV2,
    FxEmbedV1,
    Syndication,
    VxTwitter,
}

impl ReadLegKind {
    fn channel_name(self) -> &'static str {
        match self {
            Self::FxEmbedV2 => "fxembed_v2",
            Self::FxEmbedV1 => "fxembed_v1",
            Self::Syndication => "syndication",
            Self::VxTwitter => "vxtwitter",
        }
    }

    fn priority_rank(self) -> usize {
        match self {
            Self::FxEmbedV2 => 0,
            Self::FxEmbedV1 => 1,
            Self::Syndication => 2,
            Self::VxTwitter => 3,
        }
    }
}

pub(super) fn mirror_breaker_key(base_url: &str, channel: &str) -> String {
    // Fast ASCII path for standard http(s)://host[:port][/...] URLs without full `Url::parse`.
    if let Some((scheme, rest)) = base_url.split_once("://") {
        let is_http = scheme.eq_ignore_ascii_case("http");
        let is_https = scheme.eq_ignore_ascii_case("https");
        if (is_http || is_https) && base_url.is_ascii() {
            let auth_end = rest
                .bytes()
                .position(|b| matches!(b, b'/' | b'?' | b'#'))
                .unwrap_or(rest.len());
            let authority = &rest[..auth_end];
            if !authority.is_empty()
                && !authority.contains('@')
                && !authority.contains('[')
                && !authority.contains('%')
            {
                let (host, port) = match authority.rsplit_once(':') {
                    Some((h, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => {
                        let is_default = (is_http && p == "80") || (is_https && p == "443");
                        (h, if is_default { None } else { Some(p) })
                    }
                    _ => (authority, None),
                };
                if !host.is_empty() {
                    let scheme_lower = if is_https { "https" } else { "http" };
                    let mut out = String::with_capacity(
                        scheme_lower.len()
                            + 3
                            + host.len()
                            + port.map_or(0, |p| 1 + p.len())
                            + 1
                            + channel.len(),
                    );
                    out.push_str(scheme_lower);
                    out.push_str("://");
                    for b in host.bytes() {
                        out.push(b.to_ascii_lowercase() as char);
                    }
                    if let Some(p) = port {
                        out.push(':');
                        out.push_str(p);
                    }
                    out.push('|');
                    out.push_str(channel);
                    return out;
                }
            }
        }
    }
    let origin = Url::parse(base_url)
        .map(|u| u.origin().ascii_serialization())
        .unwrap_or_else(|_| base_url.to_owned());
    format!("{origin}|{channel}")
}

fn is_circuit_tripping_failure(kind: ChannelFailureKind) -> bool {
    matches!(
        kind,
        ChannelFailureKind::BotWall
            | ChannelFailureKind::RateLimited
            | ChannelFailureKind::Forbidden
            | ChannelFailureKind::UpstreamError
            | ChannelFailureKind::Transport
    )
}

#[derive(Clone, Debug)]
struct PlannedReadLeg {
    kind: ReadLegKind,
    url: String,
    breaker_key: String,
    custom_ua: Option<String>,
}

struct ReadLegResult {
    kind: ReadLegKind,
    breaker_key: String,
    post: Option<XPost>,
    attempt: ChannelAttempt,
    trip_circuit: bool,
    trip_reason: Option<String>,
}

async fn execute_read_leg(
    client: Arc<HttpClient>,
    leg: PlannedReadLeg,
    max_body_bytes: usize,
) -> ReadLegResult {
    let channel = leg.kind.channel_name();
    let step = Instant::now();
    let fetch_res = match &leg.custom_ua {
        Some(ua) => {
            fetch_checked_with_ua(&client, &leg.url, "application/json", ua, max_body_bytes).await
        }
        None => fetch_checked(&client, &leg.url, "application/json", max_body_bytes).await,
    };

    match fetch_res {
        Ok((resp, body)) => match serde_json::from_str::<Value>(&body) {
            Ok(json_val) => {
                let parsed = match leg.kind {
                    ReadLegKind::FxEmbedV2 => {
                        let tweet_val = json_val
                            .get("status")
                            .or_else(|| json_val.get("tweet"))
                            .or_else(|| {
                                json_val
                                    .get("data")
                                    .and_then(|d| d.get("status").or_else(|| d.get("tweet")))
                            })
                            .unwrap_or(&json_val);
                        parse_fx_tweet(tweet_val, channel)
                    }
                    ReadLegKind::FxEmbedV1 => {
                        let tweet_val = json_val
                            .get("tweet")
                            .or_else(|| json_val.get("status"))
                            .unwrap_or(&json_val);
                        parse_fx_tweet(tweet_val, channel)
                    }
                    ReadLegKind::Syndication => parse_fx_tweet(&json_val, channel),
                    ReadLegKind::VxTwitter => parse_vx_tweet(&json_val),
                };
                if let Some(post) = parsed {
                    return ReadLegResult {
                        kind: leg.kind,
                        breaker_key: leg.breaker_key,
                        post: Some(post),
                        attempt: ChannelAttempt {
                            channel: channel.to_owned(),
                            target: leg.url,
                            status: Some(resp.status),
                            outcome: "ok".to_owned(),
                            error_kind: None,
                            elapsed_ms: step.elapsed().as_millis() as u64,
                            detail: None,
                        },
                        trip_circuit: false,
                        trip_reason: None,
                    };
                }
                ReadLegResult {
                    kind: leg.kind,
                    breaker_key: leg.breaker_key,
                    post: None,
                    attempt: ChannelAttempt {
                        channel: channel.to_owned(),
                        target: leg.url,
                        status: Some(resp.status),
                        outcome: "failed".to_owned(),
                        error_kind: Some(ChannelFailureKind::Empty.as_str().to_owned()),
                        elapsed_ms: step.elapsed().as_millis() as u64,
                        detail: Some(format!("{channel} response missing tweet payload")),
                    },
                    trip_circuit: false,
                    trip_reason: None,
                }
            }
            Err(e) => ReadLegResult {
                kind: leg.kind,
                breaker_key: leg.breaker_key,
                post: None,
                attempt: ChannelAttempt {
                    channel: channel.to_owned(),
                    target: leg.url,
                    status: Some(resp.status),
                    outcome: "failed".to_owned(),
                    error_kind: Some(ChannelFailureKind::Transport.as_str().to_owned()),
                    elapsed_ms: step.elapsed().as_millis() as u64,
                    detail: Some(format!("invalid JSON: {e}")),
                },
                trip_circuit: true,
                trip_reason: Some(format!("invalid JSON: {e}")),
            },
        },
        Err(fail) => {
            let trip = is_circuit_tripping_failure(fail.kind);
            let reason = format!("{}: {}", fail.kind.as_str(), fail.detail);
            ReadLegResult {
                kind: leg.kind,
                breaker_key: leg.breaker_key,
                post: None,
                attempt: ChannelAttempt {
                    channel: channel.to_owned(),
                    target: leg.url,
                    status: fail.status,
                    outcome: "failed".to_owned(),
                    error_kind: Some(fail.kind.as_str().to_owned()),
                    elapsed_ms: step.elapsed().as_millis() as u64,
                    detail: Some(fail.detail),
                },
                trip_circuit: trip,
                trip_reason: if trip { Some(reason) } else { None },
            }
        }
    }
}

pub(super) async fn fetch_single_post(
    client: &Arc<HttpClient>,
    cfg: &XConfig,
    target: &ParsedStatusTarget,
) -> Result<(XPost, String, Vec<ChannelAttempt>), Vec<ChannelAttempt>> {
    let breaker = global_mirror_breaker();
    let handle_seg = target.handle.as_deref().unwrap_or("i");
    let tok = syndication_token(&target.id);

    let mut all_legs = vec![
        PlannedReadLeg {
            kind: ReadLegKind::FxEmbedV2,
            url: format!("{}/2/status/{}", cfg.fx_base_url, target.id),
            breaker_key: mirror_breaker_key(&cfg.fx_base_url, "fxembed_v2"),
            custom_ua: None,
        },
        PlannedReadLeg {
            kind: ReadLegKind::FxEmbedV1,
            url: format!("{}/{handle_seg}/status/{}", cfg.fx_base_url, target.id),
            breaker_key: mirror_breaker_key(&cfg.fx_base_url, "fxembed_v1"),
            custom_ua: None,
        },
        PlannedReadLeg {
            kind: ReadLegKind::Syndication,
            url: format!("{}?id={}&token={tok}", cfg.syndication_url, target.id),
            breaker_key: mirror_breaker_key(&cfg.syndication_url, "syndication"),
            custom_ua: None,
        },
    ];
    if let Some(ref vx_base) = cfg.vx_base_url {
        all_legs.push(PlannedReadLeg {
            kind: ReadLegKind::VxTwitter,
            url: format!("{vx_base}/{handle_seg}/status/{}", target.id),
            breaker_key: mirror_breaker_key(vx_base, "vxtwitter"),
            custom_ua: Some(concat!("RustScrapling/", env!("CARGO_PKG_VERSION")).to_owned()),
        });
    }

    let mut attempts = Vec::new();
    let mut healthy_legs = Vec::new();
    for leg in &all_legs {
        if breaker.is_open(&leg.breaker_key) {
            attempts.push(ChannelAttempt {
                channel: leg.kind.channel_name().to_owned(),
                target: leg.url.clone(),
                status: None,
                outcome: "skipped".to_owned(),
                error_kind: Some("circuit_open".to_owned()),
                elapsed_ms: 0,
                detail: Some("skipped by mirror circuit-breaker (<1ms)".to_owned()),
            });
        } else {
            healthy_legs.push(leg.clone());
        }
    }

    // Half-open fallback: if every mirror is tripped open, probe all legs in parallel
    // so the caller is never permanently locked out during recovery.
    let half_open_all = healthy_legs.is_empty();
    if half_open_all {
        attempts.clear();
        healthy_legs = all_legs;
    }

    // Order healthy legs by health score descending, then canonical priority rank.
    healthy_legs.sort_by(|a, b| {
        let sa = breaker.health_score(&a.breaker_key);
        let sb = breaker.health_score(&b.breaker_key);
        sb.partial_cmp(&sa)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.kind.priority_rank().cmp(&b.kind.priority_rank()))
    });

    let mut join_set: JoinSet<ReadLegResult> = JoinSet::new();
    let mut pending = healthy_legs.into_iter();
    let mut backups_launched = false;

    if half_open_all || cfg.hedge_delay_ms == 0 {
        for leg in pending.by_ref() {
            let c = Arc::clone(client);
            let max_b = cfg.max_body_bytes;
            join_set.spawn(async move { execute_read_leg(c, leg, max_b).await });
        }
        backups_launched = true;
    } else if let Some(primary) = pending.next() {
        let c = Arc::clone(client);
        let max_b = cfg.max_body_bytes;
        join_set.spawn(async move { execute_read_leg(c, primary, max_b).await });
    }

    let hedge_sleep = tokio::time::sleep(Duration::from_millis(cfg.hedge_delay_ms));
    tokio::pin!(hedge_sleep);

    while !join_set.is_empty() {
        let maybe_res = if !backups_launched {
            tokio::select! {
                res = join_set.join_next() => res,
                () = &mut hedge_sleep => {
                    backups_launched = true;
                    for leg in pending.by_ref() {
                        let c = Arc::clone(client);
                        let max_b = cfg.max_body_bytes;
                        join_set.spawn(async move { execute_read_leg(c, leg, max_b).await });
                    }
                    continue;
                }
            }
        } else {
            join_set.join_next().await
        };

        let Some(joined) = maybe_res else {
            break;
        };
        let Ok(res) = joined else {
            continue;
        };

        if let Some(post) = res.post {
            breaker.record_success(&res.breaker_key, res.attempt.elapsed_ms);
            attempts.push(res.attempt);
            join_set.abort_all();
            return Ok((post, res.kind.channel_name().to_owned(), attempts));
        }

        if res.trip_circuit {
            breaker.record_failure(
                &res.breaker_key,
                res.trip_reason
                    .unwrap_or_else(|| "mirror failure".to_owned()),
                true,
            );
        }
        attempts.push(res.attempt);

        // Primary failed fast before hedge timer -> launch backups immediately!
        if !backups_launched {
            backups_launched = true;
            for leg in pending.by_ref() {
                let c = Arc::clone(client);
                let max_b = cfg.max_body_bytes;
                join_set.spawn(async move { execute_read_leg(c, leg, max_b).await });
            }
        }
    }

    Err(attempts)
}

fn parse_vx_tweet(v: &Value) -> Option<XPost> {
    let id = v.get("tweetID").or_else(|| v.get("id")).and_then(|x| {
        x.as_str()
            .map(str::to_owned)
            .or_else(|| x.as_u64().map(|n| n.to_string()))
    })?;
    let text = v
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let author_handle = v
        .get("user_screen_name")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let author_name = v
        .get("user_name")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let url = v
        .get("tweetURL")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let h = author_handle.as_deref().unwrap_or("i");
            format!("https://x.com/{h}/status/{id}")
        });
    let created_epoch = v.get("date_epoch").and_then(Value::as_i64);
    let created_at = v
        .get("date")
        .and_then(Value::as_str)
        .and_then(parse_timestamp)
        .map(|(_, iso)| iso)
        .or_else(|| v.get("date").and_then(Value::as_str).map(str::to_owned));
    let mut media_urls: Vec<String> = v
        .get("mediaURLs")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let mut media_items = Vec::new();
    if let Some(ext) = v.get("media_extended").and_then(Value::as_array) {
        for item in ext {
            if let Some(u) = item.get("url").and_then(Value::as_str) {
                if !media_urls.iter().any(|m| m == u) {
                    media_urls.push(u.to_owned());
                }
                let size = item.get("size");
                media_items.push(XMediaItem {
                    url: u.to_owned(),
                    kind: item.get("type").and_then(Value::as_str).map(str::to_owned),
                    alt_text: item
                        .get("altText")
                        .or_else(|| item.get("alt_text"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    width: size.and_then(|s| s.get("width")).and_then(Value::as_u64),
                    height: size.and_then(|s| s.get("height")).and_then(Value::as_u64),
                });
            }
        }
    }

    let card = extract_fx_card(v);
    let quote = v
        .get("qrt")
        .or_else(|| v.get("quoted_status"))
        .and_then(parse_vx_tweet)
        .map(Box::new);

    Some(XPost {
        id,
        url,
        author_handle,
        author_name,
        text,
        created_at,
        created_epoch,
        likes: v.get("likes").and_then(Value::as_u64),
        retweets: v.get("retweets").and_then(Value::as_u64),
        replies: v.get("replies").and_then(Value::as_u64),
        views: v.get("views").and_then(Value::as_u64),
        bookmarks: v.get("bookmarks").and_then(Value::as_u64),
        quotes_count: v.get("quotes").and_then(Value::as_u64),
        lang: v.get("lang").and_then(Value::as_str).map(str::to_owned),
        in_reply_to_id: v
            .get("replyingToID")
            .and_then(Value::as_str)
            .map(str::to_owned),
        in_reply_to_handle: v
            .get("replyingTo")
            .and_then(Value::as_str)
            .map(str::to_owned),
        conversation_id: v
            .get("conversationID")
            .and_then(Value::as_str)
            .map(str::to_owned),
        media_urls,
        media_items,
        card,
        quote,
        source_channel: Some("vxtwitter".to_owned()),
        kind: Some("post".to_owned()),
        hydrated: Some(true),
        ..Default::default()
    })
}

/// Compute the sibling status-hydration cache path alongside the Nitter health cache.
/// Returns `None` for loopback test servers so unit/integration tests remain isolated.
fn status_cache_path(cfg: &XConfig) -> Option<PathBuf> {
    if cfg.fx_base_url.contains("127.0.0.1") || cfg.fx_base_url.contains("localhost") {
        return None;
    }
    let parent = cfg.cache_path.parent()?;
    Some(parent.join("x_status_cache.json"))
}

pub(crate) fn load_status_cache(path: &Path, now: u64) -> BTreeMap<String, (u64, XPost)> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return BTreeMap::new();
    };
    let Some(entries) = val.get("entries").and_then(Value::as_object) else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    for (id, entry) in entries {
        let Some(cached_at) = entry.get("cached_at").and_then(Value::as_u64) else {
            continue;
        };
        if now.saturating_sub(cached_at) > STATUS_CACHE_TTL_SECS {
            continue;
        }
        let Some(post_val) = entry.get("post") else {
            continue;
        };
        if let Some(post) = xpost_from_cache_json(post_val) {
            out.insert(id.clone(), (cached_at, post));
        }
    }
    out
}

fn xpost_from_cache_json(v: &Value) -> Option<XPost> {
    let id = v.get("id")?.as_str()?.to_owned();
    let url = v.get("url")?.as_str()?.to_owned();
    let text = v.get("text")?.as_str()?.to_owned();
    Some(XPost {
        id,
        url,
        author_handle: v
            .get("author_handle")
            .and_then(Value::as_str)
            .map(str::to_owned),
        author_name: v
            .get("author_name")
            .and_then(Value::as_str)
            .map(str::to_owned),
        text,
        created_at: v
            .get("created_at")
            .and_then(Value::as_str)
            .map(str::to_owned),
        created_epoch: v.get("created_epoch").and_then(Value::as_i64),
        likes: v.get("likes").and_then(Value::as_u64),
        retweets: v.get("retweets").and_then(Value::as_u64),
        replies: v.get("replies").and_then(Value::as_u64),
        views: v.get("views").and_then(Value::as_u64),
        lang: v.get("lang").and_then(Value::as_str).map(str::to_owned),
        in_reply_to_id: v
            .get("in_reply_to_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        media_urls: v
            .get("media_urls")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        source_channel: v
            .get("source_channel")
            .and_then(Value::as_str)
            .map(str::to_owned),
        kind: Some("post".to_owned()),
        hydrated: Some(true),
        ..Default::default()
    })
}

pub(crate) fn save_status_cache(path: &Path, mut cache: BTreeMap<String, (u64, XPost)>) {
    if cache.len() > STATUS_CACHE_MAX_ENTRIES {
        let mut by_age: Vec<(u64, String)> =
            cache.iter().map(|(k, (ts, _))| (*ts, k.clone())).collect();
        by_age.sort_by_key(|(ts, _)| *ts);
        let to_drop = cache.len() - STATUS_CACHE_MAX_ENTRIES;
        for (_, k) in by_age.into_iter().take(to_drop) {
            cache.remove(&k);
        }
    }
    let mut entries = Map::new();
    for (id, (cached_at, post)) in &cache {
        let mut p_json = post.to_json();
        if let Some(obj) = p_json.as_object_mut() {
            if let Some(ep) = post.created_epoch {
                obj.insert("created_epoch".to_owned(), json!(ep));
            }
        }
        entries.insert(
            id.clone(),
            json!({ "cached_at": cached_at, "post": p_json }),
        );
    }
    let payload = json!({ "version": 1, "entries": Value::Object(entries) });
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("json.tmp");
    if let Ok(bytes) = serde_json::to_vec(&payload) {
        if std::fs::write(&tmp, bytes).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

fn apply_hydrated_fields(dst: &mut XPost, full: XPost) -> bool {
    // Guard against handle mismatch (e.g., stale or synthetic status IDs)
    if let (Some(expected_h), Some(actual_h)) =
        (dst.author_handle.as_deref(), full.author_handle.as_deref())
    {
        if !expected_h.eq_ignore_ascii_case(actual_h) {
            return false;
        }
    }
    if !full.text.is_empty() {
        dst.text = full.text;
    }
    if !full.url.is_empty() {
        dst.url = full.url;
    }
    if full.author_handle.is_some() {
        dst.author_handle = full.author_handle;
    }
    if full.author_name.is_some() {
        dst.author_name = full.author_name;
    }
    if full.created_at.is_some() {
        dst.created_at = full.created_at;
    }
    if full.created_epoch.is_some() {
        dst.created_epoch = full.created_epoch;
    }
    if full.likes.is_some() {
        dst.likes = full.likes;
    }
    if full.retweets.is_some() {
        dst.retweets = full.retweets;
    }
    if full.replies.is_some() {
        dst.replies = full.replies;
    }
    if full.views.is_some() {
        dst.views = full.views;
    }
    if full.bookmarks.is_some() {
        dst.bookmarks = full.bookmarks;
    }
    if full.quotes_count.is_some() {
        dst.quotes_count = full.quotes_count;
    }
    if full.lang.is_some() {
        dst.lang = full.lang;
    }
    if full.in_reply_to_id.is_some() {
        dst.in_reply_to_id = full.in_reply_to_id;
    }
    if full.in_reply_to_handle.is_some() {
        dst.in_reply_to_handle = full.in_reply_to_handle;
    }
    if full.conversation_id.is_some() {
        dst.conversation_id = full.conversation_id;
    }
    if !full.media_urls.is_empty() {
        dst.media_urls = full.media_urls;
    }
    if !full.media_items.is_empty() {
        dst.media_items = full.media_items;
    }
    if full.card.is_some() {
        dst.card = full.card;
    }
    if full.quote.is_some() {
        dst.quote = full.quote;
    }
    if full.author_profile.is_some() {
        dst.author_profile = full.author_profile;
    }
    dst.hydrated = Some(true);
    true
}

/// Hydrate up to `max_hydrate` status posts in parallel (bounded concurrency +
/// 30-min local disk cache to eliminate redundant external HTTP load) via
/// `fetch_single_post`. Returns `(hydrated_total, cache_hits)`.
pub(super) async fn hydrate_posts_with_client(
    cfg: &XConfig,
    posts: &mut [XPost],
    max_hydrate: usize,
    shared_client: Option<&Arc<HttpClient>>,
) -> (usize, usize) {
    if max_hydrate == 0 || posts.is_empty() {
        return (0, 0);
    }
    let now = now_epoch_secs();
    let cache_file = status_cache_path(cfg);
    let mut disk_cache = cache_file
        .as_deref()
        .map(|p| load_status_cache(p, now))
        .unwrap_or_default();

    let hydrate_timeout = cfg.timeout.min(Duration::from_secs(6));
    let client = match shared_client {
        Some(c) if cfg.timeout <= hydrate_timeout => Arc::clone(c),
        _ => match build_http_client(hydrate_timeout, cfg.direct, cfg.max_body_bytes) {
            Ok(c) => Arc::new(c),
            Err(_) => return (0, 0),
        },
    };
    let sem = Arc::new(Semaphore::new(HYDRATION_CONCURRENCY));
    let mut join_set: JoinSet<(usize, Option<XPost>)> = JoinSet::new();
    let mut scheduled = 0usize;
    let mut hydrated_count = 0usize;
    let mut cache_hits = 0usize;

    for (idx, post) in posts.iter_mut().enumerate() {
        if scheduled >= max_hydrate {
            break;
        }
        if post.kind.as_deref() != Some("post")
            || post.hydrated == Some(true)
            || post.source_channel.as_deref() != Some("local_search_site_x")
            || post.id.is_empty()
            || !post.id.bytes().all(|b| b.is_ascii_digit())
        {
            continue;
        }
        scheduled += 1;
        if let Some((_, cached_post)) = disk_cache.get(&post.id) {
            if apply_hydrated_fields(post, cached_post.clone()) {
                hydrated_count += 1;
                cache_hits += 1;
                continue;
            }
        }
        let target = ParsedStatusTarget {
            id: post.id.clone(),
            handle: post.author_handle.clone(),
        };
        let cfg_clone = cfg.clone();
        let client_clone = Arc::clone(&client);
        let sem_clone = Arc::clone(&sem);
        join_set.spawn(async move {
            let Ok(_permit) = sem_clone.acquire_owned().await else {
                return (idx, None);
            };
            let res = fetch_single_post(&client_clone, &cfg_clone, &target)
                .await
                .ok()
                .map(|(p, _, _)| p);
            (idx, res)
        });
    }

    let mut newly_cached = false;
    while let Some(joined) = join_set.join_next().await {
        if let Ok((idx, Some(full))) = joined {
            let id_key = full.id.clone();
            let cache_copy = full.clone();
            if apply_hydrated_fields(&mut posts[idx], full) {
                hydrated_count += 1;
                if cache_file.is_some() {
                    disk_cache.insert(id_key, (now, cache_copy));
                    newly_cached = true;
                }
            }
        }
    }
    if newly_cached {
        if let Some(ref path) = cache_file {
            save_status_cache(path, disk_cache);
        }
    }
    (hydrated_count, cache_hits)
}

#[allow(dead_code)]
pub(super) async fn hydrate_posts(
    cfg: &XConfig,
    posts: &mut [XPost],
    max_hydrate: usize,
) -> (usize, usize) {
    hydrate_posts_with_client(cfg, posts, max_hydrate, None).await
}

async fn fetch_fast_v2_thread(
    client: &HttpClient,
    cfg: &XConfig,
    status_id: &str,
    cap: usize,
) -> (Vec<XPost>, ChannelAttempt) {
    let thread_url = format!("{}/2/thread/{status_id}", cfg.fx_base_url);
    let t_step = Instant::now();
    let mut fast_thread: Vec<XPost> = Vec::new();
    match fetch_checked(client, &thread_url, "application/json", cfg.max_body_bytes).await {
        Ok((resp, body)) => {
            if let Ok(json_val) = serde_json::from_str::<Value>(&body) {
                let arr = json_val
                    .get("thread")
                    .or_else(|| json_val.get("statuses"))
                    .or_else(|| json_val.get("tweets"))
                    .or_else(|| json_val.get("data").and_then(|d| d.get("thread")))
                    .and_then(Value::as_array);
                if let Some(items) = arr {
                    let mut seen_t = HashSet::new();
                    for item in items {
                        if let Some(p) = parse_fx_tweet(item, "fxembed_v2_thread") {
                            if seen_t.insert(p.id.clone()) {
                                fast_thread.push(p);
                                if fast_thread.len() >= cap {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            let attempt = ChannelAttempt {
                channel: "fxembed_v2_thread".to_owned(),
                target: thread_url,
                status: Some(resp.status),
                outcome: if fast_thread.len() >= 2 {
                    "ok"
                } else {
                    "empty"
                }
                .to_owned(),
                error_kind: None,
                elapsed_ms: t_step.elapsed().as_millis() as u64,
                detail: None,
            };
            (fast_thread, attempt)
        }
        Err(fail) => {
            let attempt = ChannelAttempt {
                channel: "fxembed_v2_thread".to_owned(),
                target: thread_url,
                status: fail.status,
                outcome: "failed".to_owned(),
                error_kind: Some(fail.kind.as_str().to_owned()),
                elapsed_ms: t_step.elapsed().as_millis() as u64,
                detail: Some(fail.detail),
            };
            (fast_thread, attempt)
        }
    }
}

pub(super) async fn run_read(
    cfg: &XConfig,
    target_raw: &str,
    unroll: bool,
    max_thread: usize,
) -> Result<Value, String> {
    let total_start = Instant::now();
    let target = parse_status_target(target_raw)?;
    let client = Arc::new(build_http_client(
        cfg.timeout,
        cfg.direct,
        cfg.max_body_bytes,
    )?);

    let cap = max_thread.max(1);
    let (single_res, prefetched_thread) = if unroll {
        let (s, t) = tokio::join!(
            fetch_single_post(&client, cfg, &target),
            fetch_fast_v2_thread(&client, cfg, &target.id, cap),
        );
        (s, Some(t))
    } else {
        (fetch_single_post(&client, cfg, &target).await, None)
    };

    let (mut post, channel, mut attempts) = match single_res {
        Ok(res) => res,
        Err(failed_attempts) => {
            let kind = pick_aggregate_error_kind(&failed_attempts);
            return Err(typed_ladder_error(
                kind,
                format!("all X read channels failed for status {}", target.id),
                "Inspect `attempts` for per-channel reasons (bot_wall, rate_limited, 404, or transport)",
                total_start.elapsed().as_millis() as u64,
                &failed_attempts,
            ));
        }
    };

    let mut thread_posts: Option<Vec<XPost>> = None;
    if let Some((fast_thread, thread_attempt)) = prefetched_thread {
        attempts.push(thread_attempt);
        if fast_thread.len() >= 2 {
            thread_posts = Some(fast_thread);
        } else {
            // Fallback: cycle-safe parent-walk via `in_reply_to_id`
            let mut visited = HashSet::new();
            visited.insert(post.id.clone());
            let mut ancestors: Vec<XPost> = Vec::new();
            let mut next_parent_id = post.in_reply_to_id.clone();

            while ancestors.len() + 1 < cap {
                let Some(parent_id) = next_parent_id.take() else {
                    break;
                };
                if parent_id.is_empty()
                    || !parent_id.bytes().all(|b| b.is_ascii_digit())
                    || !visited.insert(parent_id.clone())
                {
                    break;
                }
                let parent_target = ParsedStatusTarget {
                    id: parent_id,
                    handle: None,
                };
                match fetch_single_post(&client, cfg, &parent_target).await {
                    Ok((parent_post, _, parent_attempts)) => {
                        attempts.extend(parent_attempts);
                        next_parent_id = parent_post.in_reply_to_id.clone();
                        ancestors.push(parent_post);
                    }
                    Err(parent_attempts) => {
                        attempts.extend(parent_attempts);
                        break;
                    }
                }
            }

            // Chronological order: root ancestor first -> ... -> target post last
            ancestors.reverse();
            ancestors.push(post.clone());
            thread_posts = Some(ancestors);
        }
    }

    let freshness = if let Some(ref t) = thread_posts {
        compute_freshness(t)
    } else {
        compute_freshness(std::slice::from_ref(&post))
    };

    let mut escaped = sanitize_post(&mut post, cfg.wrap_untrusted);
    if let Some(ref mut t) = thread_posts {
        for p in t.iter_mut() {
            escaped += sanitize_post(p, cfg.wrap_untrusted);
        }
    }

    let mut payload = Map::new();
    payload.insert("schema_version".to_owned(), json!(1));
    payload.insert("command".to_owned(), json!("x.read"));
    payload.insert("channel".to_owned(), json!(channel));
    payload.insert(
        "elapsed_ms".to_owned(),
        json!(total_start.elapsed().as_millis() as u64),
    );
    payload.insert("freshness".to_owned(), json!(freshness));
    payload.insert("untrusted_wrapped".to_owned(), json!(cfg.wrap_untrusted));
    payload.insert("untrusted_markers_escaped".to_owned(), json!(escaped));
    payload.insert("post".to_owned(), post.to_json());
    if let Some(t) = thread_posts {
        payload.insert("thread_count".to_owned(), json!(t.len()));
        payload.insert("thread".to_owned(), posts_to_json(&t));
    }
    payload.insert("attempts".to_owned(), attempts_to_json(&attempts));
    Ok(Value::Object(payload))
}

// ---------------------------------------------------------------------------
// Capability 2: `comments` (FxEmbed v2 conversation with cursor pagination)
// ---------------------------------------------------------------------------

pub(super) async fn run_comments(
    cfg: &XConfig,
    target_raw: &str,
    count: usize,
    initial_cursor: Option<&str>,
    max_pages: usize,
) -> Result<Value, String> {
    let total_start = Instant::now();
    let target = parse_status_target(target_raw)?;
    let count = count.max(1);
    let max_pages = max_pages.max(1);
    let client = build_http_client(cfg.timeout, cfg.direct, cfg.max_body_bytes)?;

    let mut attempts = Vec::new();
    let mut thread_posts: Vec<XPost> = Vec::new();
    let mut replies: Vec<XPost> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut cursor = initial_cursor.map(str::to_owned);
    let mut seen_cursors: HashSet<String> = HashSet::new();
    let mut pages_fetched = 0usize;

    for _page in 0..max_pages {
        let mut url = Url::parse(&format!("{}/2/conversation/{}", cfg.fx_base_url, target.id))
            .map_err(|e| {
                typed_error(
                    "invalid_arguments",
                    format!("invalid URL: {e}"),
                    "Check --fx-base-url",
                )
            })?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("count", &count.to_string());
            if let Some(cur) = &cursor {
                pairs.append_pair("cursor", cur);
            }
        }
        let page_url = url.to_string();
        let step = Instant::now();

        match fetch_checked(&client, &page_url, "application/json", cfg.max_body_bytes).await {
            Ok((resp, body)) => {
                let json_val: Value = match serde_json::from_str(&body) {
                    Ok(v) => v,
                    Err(e) => {
                        attempts.push(ChannelAttempt {
                            channel: "fxembed_v2_conversation".to_owned(),
                            target: page_url,
                            status: Some(resp.status),
                            outcome: "failed".to_owned(),
                            error_kind: Some(ChannelFailureKind::Transport.as_str().to_owned()),
                            elapsed_ms: step.elapsed().as_millis() as u64,
                            detail: Some(format!("invalid JSON: {e}")),
                        });
                        break;
                    }
                };

                attempts.push(ChannelAttempt {
                    channel: "fxembed_v2_conversation".to_owned(),
                    target: page_url,
                    status: Some(resp.status),
                    outcome: "ok".to_owned(),
                    error_kind: None,
                    elapsed_ms: step.elapsed().as_millis() as u64,
                    detail: None,
                });
                pages_fetched += 1;

                if thread_posts.is_empty() {
                    if let Some(arr) = json_val.get("thread").and_then(Value::as_array) {
                        for item in arr {
                            if let Some(p) = parse_fx_tweet(item, "fxembed_v2_conversation") {
                                seen_ids.insert(p.id.clone());
                                thread_posts.push(p);
                            }
                        }
                    } else if let Some(root_tweet) = json_val.get("tweet") {
                        if let Some(p) = parse_fx_tweet(root_tweet, "fxembed_v2_conversation") {
                            seen_ids.insert(p.id.clone());
                            thread_posts.push(p);
                        }
                    }
                }

                let reply_arr = json_val
                    .get("replies")
                    .or_else(|| json_val.get("comments"))
                    .or_else(|| json_val.get("data").and_then(|d| d.get("replies")))
                    .and_then(Value::as_array);
                if let Some(arr) = reply_arr {
                    for item in arr {
                        if let Some(p) = parse_fx_tweet(item, "fxembed_v2_conversation") {
                            if seen_ids.insert(p.id.clone()) {
                                replies.push(p);
                                if replies.len() >= count {
                                    break;
                                }
                            }
                        }
                    }
                }

                let next_cur = extract_fx_cursor(&json_val);
                cursor = next_cur.clone();
                if replies.len() >= count {
                    break;
                }
                match next_cur {
                    Some(c) if seen_cursors.insert(c.clone()) => continue,
                    _ => break,
                }
            }
            Err(fail) => {
                attempts.push(ChannelAttempt {
                    channel: "fxembed_v2_conversation".to_owned(),
                    target: page_url,
                    status: fail.status,
                    outcome: "failed".to_owned(),
                    error_kind: Some(fail.kind.as_str().to_owned()),
                    elapsed_ms: step.elapsed().as_millis() as u64,
                    detail: Some(fail.detail),
                });
                break;
            }
        }
    }

    if pages_fetched == 0 {
        let kind = pick_aggregate_error_kind(&attempts);
        return Err(typed_ladder_error(
            kind,
            format!("failed to fetch X conversation for status {}", target.id),
            "Inspect `attempts` for per-channel error details",
            total_start.elapsed().as_millis() as u64,
            &attempts,
        ));
    }

    if thread_posts.is_empty() && replies.is_empty() && !cfg.allow_empty {
        return Err(typed_ladder_error(
            SourceErrorKind::Empty.as_str(),
            format!("X conversation for status {} returned 0 items", target.id),
            "Verify the status ID or pass --allow-empty to return exit 0 on empty conversations",
            total_start.elapsed().as_millis() as u64,
            &attempts,
        ));
    }

    let mut all_posts_for_freshness = Vec::with_capacity(thread_posts.len() + replies.len());
    all_posts_for_freshness.extend(thread_posts.iter().cloned());
    all_posts_for_freshness.extend(replies.iter().cloned());
    let freshness = compute_freshness(&all_posts_for_freshness);

    let mut escaped = 0usize;
    for p in &mut thread_posts {
        escaped += sanitize_post(p, cfg.wrap_untrusted);
    }
    for p in &mut replies {
        escaped += sanitize_post(p, cfg.wrap_untrusted);
    }

    Ok(json!({
        "schema_version": 1,
        "command": "x.comments",
        "channel": "fxembed_v2_conversation",
        "elapsed_ms": total_start.elapsed().as_millis() as u64,
        "freshness": freshness,
        "pages_fetched": pages_fetched,
        "next_cursor": cursor,
        "untrusted_wrapped": cfg.wrap_untrusted,
        "untrusted_markers_escaped": escaped,
        "thread": posts_to_json(&thread_posts),
        "replies": posts_to_json(&replies),
        "reply_count": replies.len(),
        "attempts": attempts_to_json(&attempts),
    }))
}

// ---------------------------------------------------------------------------
// Capability 3: `profile` (FxEmbed v1 user + v2 profile -> Nitter -> local search hydrated)
// ---------------------------------------------------------------------------

pub(super) async fn fetch_fx_user_profile(
    client: &HttpClient,
    cfg: &XConfig,
    handle: &str,
) -> (Option<XUserProfile>, ChannelAttempt) {
    let user_url = format!("{}/{handle}", cfg.fx_base_url);
    let step = Instant::now();
    match fetch_checked(client, &user_url, "application/json", cfg.max_body_bytes).await {
        Ok((resp, body)) => match serde_json::from_str::<Value>(&body) {
            Ok(json_val) => {
                if let Some(profile) = parse_fx_user_profile(&json_val) {
                    let attempt = ChannelAttempt {
                        channel: "fxembed_v1_user".to_owned(),
                        target: user_url,
                        status: Some(resp.status),
                        outcome: "ok".to_owned(),
                        error_kind: None,
                        elapsed_ms: step.elapsed().as_millis() as u64,
                        detail: None,
                    };
                    return (Some(profile), attempt);
                }
                let attempt = ChannelAttempt {
                    channel: "fxembed_v1_user".to_owned(),
                    target: user_url,
                    status: Some(resp.status),
                    outcome: "failed".to_owned(),
                    error_kind: Some(ChannelFailureKind::Empty.as_str().to_owned()),
                    elapsed_ms: step.elapsed().as_millis() as u64,
                    detail: Some("response JSON missing user profile payload".to_owned()),
                };
                (None, attempt)
            }
            Err(e) => {
                let attempt = ChannelAttempt {
                    channel: "fxembed_v1_user".to_owned(),
                    target: user_url,
                    status: Some(resp.status),
                    outcome: "failed".to_owned(),
                    error_kind: Some(ChannelFailureKind::Transport.as_str().to_owned()),
                    elapsed_ms: step.elapsed().as_millis() as u64,
                    detail: Some(format!("invalid JSON: {e}")),
                };
                (None, attempt)
            }
        },
        Err(fail) => {
            let attempt = ChannelAttempt {
                channel: "fxembed_v1_user".to_owned(),
                target: user_url,
                status: fail.status,
                outcome: "failed".to_owned(),
                error_kind: Some(fail.kind.as_str().to_owned()),
                elapsed_ms: step.elapsed().as_millis() as u64,
                detail: Some(fail.detail),
            };
            (None, attempt)
        }
    }
}

pub(super) async fn run_profile(
    cfg: &XConfig,
    handle_raw: &str,
    count: usize,
    with_replies: bool,
    provider_url_arg: Option<&str>,
    no_local_search: bool,
) -> Result<Value, String> {
    let total_start = Instant::now();
    let handle = parse_handle(handle_raw)?;
    let count = count.max(1);
    let client = Arc::new(build_http_client(
        cfg.timeout,
        cfg.direct,
        cfg.max_body_bytes,
    )?);
    let mut attempts = Vec::new();

    let local_provider = if no_local_search {
        None
    } else {
        provider_url_arg
            .map(str::to_owned)
            .or_else(|| env_non_empty("RUSTXNG_ENDPOINT"))
            .or_else(|| env_non_empty("RUSTSCRAPLING_SEARCH_PROVIDER_URL"))
    };

    // 1. Hedged parallel racing across FxEmbed v2 profile + Yahoo! Realtime `ID:<handle>`
    //    with fast (<1ms) circuit-breaker skipping for dead/rate-limited mirrors, alongside
    //    FxEmbed v1 user metadata and local search hydration.
    let breaker = global_mirror_breaker();
    let fx_profile_bkey = mirror_breaker_key(&cfg.fx_base_url, "fxembed_v2_profile");
    let yahoo_profile_bkey =
        mirror_breaker_key(&cfg.yahoo_realtime_base_url, "yahoo_realtime_profile");

    let with_replies_flag = if with_replies { "1" } else { "0" };
    let fx_url = format!(
        "{}/2/profile/{handle}/statuses?count={count}&with_replies={with_replies_flag}",
        cfg.fx_base_url
    );
    let fx_open = breaker.is_open(&fx_profile_bkey);
    let yahoo_open = breaker.is_open(&yahoo_profile_bkey);

    let v2_fut = async {
        let mut v2_attempts = Vec::new();
        let mut v2_posts: Vec<XPost> = Vec::new();
        if fx_open {
            v2_attempts.push(ChannelAttempt {
                channel: "fxembed_v2_profile".to_owned(),
                target: fx_url.clone(),
                status: None,
                outcome: "skipped".to_owned(),
                error_kind: Some("circuit_open".to_owned()),
                elapsed_ms: 0,
                detail: Some("skipped by mirror circuit-breaker (<1ms)".to_owned()),
            });
            return (v2_posts, v2_attempts);
        }
        for attempt_idx in 0..2 {
            let step = Instant::now();
            match fetch_checked(&client, &fx_url, "application/json", cfg.max_body_bytes).await {
                Ok((resp, body)) => match serde_json::from_str::<Value>(&body) {
                    Ok(json_val) => {
                        let arr = json_val
                            .get("statuses")
                            .or_else(|| json_val.get("tweets"))
                            .or_else(|| json_val.get("posts"))
                            .or_else(|| json_val.get("data").and_then(|d| d.get("statuses")))
                            .and_then(Value::as_array);
                        let posts: Vec<XPost> = arr
                            .map(|items| {
                                items
                                    .iter()
                                    .filter_map(|v| parse_fx_tweet(v, "fxembed_v2_profile"))
                                    .take(count)
                                    .collect()
                            })
                            .unwrap_or_default();

                        if !posts.is_empty() {
                            let elapsed = step.elapsed().as_millis() as u64;
                            breaker.record_success(&fx_profile_bkey, elapsed);
                            v2_attempts.push(ChannelAttempt {
                                channel: "fxembed_v2_profile".to_owned(),
                                target: fx_url.clone(),
                                status: Some(resp.status),
                                outcome: "ok".to_owned(),
                                error_kind: None,
                                elapsed_ms: elapsed,
                                detail: if attempt_idx == 1 {
                                    Some("succeeded on retry".to_owned())
                                } else {
                                    None
                                },
                            });
                            v2_posts = posts;
                            break;
                        }

                        v2_attempts.push(ChannelAttempt {
                            channel: "fxembed_v2_profile".to_owned(),
                            target: fx_url.clone(),
                            status: Some(resp.status),
                            outcome: "failed".to_owned(),
                            error_kind: Some(ChannelFailureKind::Empty.as_str().to_owned()),
                            elapsed_ms: step.elapsed().as_millis() as u64,
                            detail: Some("profile statuses array empty".to_owned()),
                        });
                        // Empty valid response does not need retry; fall through
                        break;
                    }
                    Err(e) => {
                        breaker.record_failure(
                            &fx_profile_bkey,
                            format!("invalid JSON: {e}"),
                            true,
                        );
                        v2_attempts.push(ChannelAttempt {
                            channel: "fxembed_v2_profile".to_owned(),
                            target: fx_url.clone(),
                            status: Some(resp.status),
                            outcome: "failed".to_owned(),
                            error_kind: Some(ChannelFailureKind::Transport.as_str().to_owned()),
                            elapsed_ms: step.elapsed().as_millis() as u64,
                            detail: Some(format!("invalid JSON: {e}")),
                        });
                    }
                },
                Err(fail) => {
                    if is_circuit_tripping_failure(fail.kind) {
                        breaker.record_failure(
                            &fx_profile_bkey,
                            format!("{}: {}", fail.kind.as_str(), fail.detail),
                            true,
                        );
                    }
                    v2_attempts.push(ChannelAttempt {
                        channel: "fxembed_v2_profile".to_owned(),
                        target: fx_url.clone(),
                        status: fail.status,
                        outcome: "failed".to_owned(),
                        error_kind: Some(fail.kind.as_str().to_owned()),
                        elapsed_ms: step.elapsed().as_millis() as u64,
                        detail: Some(fail.detail),
                    });
                    if matches!(
                        fail.kind,
                        ChannelFailureKind::RedirectBlocked
                            | ChannelFailureKind::NotFound
                            | ChannelFailureKind::Forbidden
                            | ChannelFailureKind::RateLimited
                            | ChannelFailureKind::BotWall
                    ) {
                        break;
                    }
                }
            }
        }
        (v2_posts, v2_attempts)
    };

    let yahoo_fut = async {
        if yahoo_open {
            return (
                Vec::<XPost>::new(),
                vec![ChannelAttempt {
                    channel: "yahoo_realtime_profile".to_owned(),
                    target: format!("{}/search?p=ID%3A{handle}", cfg.yahoo_realtime_base_url),
                    status: None,
                    outcome: "skipped".to_owned(),
                    error_kind: Some("circuit_open".to_owned()),
                    elapsed_ms: 0,
                    detail: Some("skipped by mirror circuit-breaker (<1ms)".to_owned()),
                }],
            );
        }
        let step = Instant::now();
        let yahoo_query = format!("ID:{handle}");
        let yahoo_leg = run_yahoo_realtime_timeline_leg(
            cfg,
            &yahoo_query,
            count,
            false,
            "yahoo_realtime_profile",
        )
        .await;
        let mut y_posts: Vec<XPost> = yahoo_leg
            .posts
            .into_iter()
            .filter(|p| {
                p.author_handle
                    .as_deref()
                    .is_none_or(|h| h.eq_ignore_ascii_case(&handle))
                    && (with_replies || p.in_reply_to_id.is_none())
            })
            .collect();
        y_posts.sort_by(|a, b| {
            b.created_epoch
                .unwrap_or(0)
                .cmp(&a.created_epoch.unwrap_or(0))
                .then_with(|| b.likes.unwrap_or(0).cmp(&a.likes.unwrap_or(0)))
        });
        y_posts.truncate(count);
        if !y_posts.is_empty() {
            breaker.record_success(&yahoo_profile_bkey, step.elapsed().as_millis() as u64);
        } else if yahoo_leg.attempts.iter().any(|a| {
            matches!(
                a.error_kind.as_deref(),
                Some("bot_wall" | "rate_limited" | "forbidden" | "upstream_error" | "transport")
            )
        }) {
            breaker.record_failure(&yahoo_profile_bkey, "yahoo_realtime_profile failure", true);
        }
        (y_posts, yahoo_leg.attempts)
    };

    let local_fut = async {
        let provider = local_provider.as_deref()?;
        let query = format!("site:x.com \"status\" {handle}");
        let mut leg = run_local_site_x_query_with_client(
            &client,
            cfg.max_body_bytes,
            provider,
            &query,
            count.max(10),
        )
        .await;
        // Keep only status posts authored by this handle (or unknown handle pending hydration)
        let mut candidates: Vec<XPost> = leg
            .posts
            .into_iter()
            .filter(|p| {
                p.kind.as_deref() == Some("post")
                    && p.author_handle
                        .as_deref()
                        .is_none_or(|h| h.eq_ignore_ascii_case(&handle))
            })
            .collect();
        let (hydrated, _cache_hits) = hydrate_posts_with_client(
            cfg,
            &mut candidates,
            count.saturating_mul(2).min(24),
            Some(&client),
        )
        .await;
        candidates.retain(|p| {
            p.author_handle
                .as_deref()
                .is_none_or(|h| h.eq_ignore_ascii_case(&handle))
        });
        candidates.sort_by(|a, b| {
            b.created_epoch
                .unwrap_or(0)
                .cmp(&a.created_epoch.unwrap_or(0))
                .then_with(|| b.likes.unwrap_or(0).cmp(&a.likes.unwrap_or(0)))
        });
        candidates.truncate(count);
        leg.posts = candidates;
        Some((leg, hydrated))
    };

    // Race FxEmbed v2 profile vs Yahoo! Realtime profile (hedged so a hanging FxEmbed
    // mirror never blocks Yahoo! Realtime recovery), while fetching profile metadata
    // and local search in parallel.
    let profile_race_fut = async {
        let mut v2_fut = std::pin::pin!(v2_fut);
        let mut yahoo_fut = std::pin::pin!(yahoo_fut);
        let mut v2_done: Option<(Vec<XPost>, Vec<ChannelAttempt>)> = None;
        let mut yahoo_done: Option<(Vec<XPost>, Vec<ChannelAttempt>)> = None;

        if fx_open {
            // FxEmbed circuit is open: run it (instant <1ms skip) and Yahoo immediately.
            let (v2_res, y_res) = tokio::join!(v2_fut, yahoo_fut);
            v2_done = Some(v2_res);
            yahoo_done = Some(y_res);
        } else {
            let hedge_timer = tokio::time::sleep(Duration::from_millis(cfg.hedge_delay_ms));
            tokio::pin!(hedge_timer);
            let mut yahoo_started = false;

            tokio::select! {
                res = &mut v2_fut => {
                    if !res.0.is_empty() {
                        v2_done = Some(res);
                    } else {
                        v2_done = Some(res);
                        yahoo_done = Some(yahoo_fut.as_mut().await);
                    }
                }
                () = &mut hedge_timer => {
                    yahoo_started = true;
                }
            }

            if yahoo_started {
                tokio::select! {
                    res = &mut v2_fut => {
                        if !res.0.is_empty() {
                            v2_done = Some(res);
                        } else {
                            v2_done = Some(res);
                            yahoo_done = Some(yahoo_fut.as_mut().await);
                        }
                    }
                    res = &mut yahoo_fut => {
                        if !res.0.is_empty() {
                            yahoo_done = Some(res);
                        } else {
                            yahoo_done = Some(res);
                            v2_done = Some(v2_fut.as_mut().await);
                        }
                    }
                }
            }
        }
        (v2_done, yahoo_done)
    };

    let ((mut profile_meta, profile_attempt), (v2_done, yahoo_done), local_hit) = tokio::join!(
        fetch_fx_user_profile(&client, cfg, &handle),
        profile_race_fut,
        local_fut
    );

    if profile_meta.is_some() {
        attempts.push(profile_attempt.clone());
    }
    let mut v2_posts = Vec::new();
    if let Some((posts, v2_attempts)) = v2_done {
        attempts.extend(v2_attempts);
        v2_posts = posts;
    }

    if !v2_posts.is_empty() {
        let freshness = compute_freshness(&v2_posts);
        let mut escaped = 0usize;
        if let Some(ref mut prof) = profile_meta {
            escaped += sanitize_profile(prof, cfg.wrap_untrusted);
        }
        for p in &mut v2_posts {
            escaped += sanitize_post(p, cfg.wrap_untrusted);
        }
        let mut payload = Map::new();
        payload.insert("schema_version".to_owned(), json!(1));
        payload.insert("command".to_owned(), json!("x.profile"));
        payload.insert("handle".to_owned(), json!(handle));
        payload.insert("channel".to_owned(), json!("fxembed_v2_profile"));
        payload.insert(
            "elapsed_ms".to_owned(),
            json!(total_start.elapsed().as_millis() as u64),
        );
        payload.insert("freshness".to_owned(), json!(freshness));
        payload.insert("untrusted_wrapped".to_owned(), json!(cfg.wrap_untrusted));
        payload.insert("untrusted_markers_escaped".to_owned(), json!(escaped));
        if let Some(prof) = profile_meta {
            payload.insert("profile".to_owned(), prof.to_json());
        }
        payload.insert("post_count".to_owned(), json!(v2_posts.len()));
        payload.insert("posts".to_owned(), posts_to_json(&v2_posts));
        payload.insert("attempts".to_owned(), attempts_to_json(&attempts));
        return Ok(Value::Object(payload));
    }

    // 1b. Yahoo! Realtime Search `ID:<handle>` timeline retrieval leg
    if let Some((mut y_posts, y_attempts)) = yahoo_done {
        attempts.extend(y_attempts);
        if !y_posts.is_empty() {
            let freshness = compute_freshness(&y_posts);
            let mut escaped = 0usize;
            if let Some(ref mut prof) = profile_meta {
                escaped += sanitize_profile(prof, cfg.wrap_untrusted);
            }
            for p in &mut y_posts {
                escaped += sanitize_post(p, cfg.wrap_untrusted);
            }
            let mut payload = Map::new();
            payload.insert("schema_version".to_owned(), json!(1));
            payload.insert("command".to_owned(), json!("x.profile"));
            payload.insert("handle".to_owned(), json!(handle));
            payload.insert("channel".to_owned(), json!("yahoo_realtime_profile"));
            payload.insert(
                "elapsed_ms".to_owned(),
                json!(total_start.elapsed().as_millis() as u64),
            );
            payload.insert("freshness".to_owned(), json!(freshness));
            payload.insert("untrusted_wrapped".to_owned(), json!(cfg.wrap_untrusted));
            payload.insert("untrusted_markers_escaped".to_owned(), json!(escaped));
            if let Some(prof) = profile_meta {
                payload.insert("profile".to_owned(), prof.to_json());
            }
            payload.insert("post_count".to_owned(), json!(y_posts.len()));
            payload.insert("posts".to_owned(), posts_to_json(&y_posts));
            payload.insert("attempts".to_owned(), attempts_to_json(&attempts));
            return Ok(Value::Object(payload));
        }
    }

    // 2. Fast path: return hydrated local search results immediately without waiting on Nitter
    if let Some((leg, _hydrated_total)) = local_hit {
        attempts.extend(leg.attempts);
        let mut posts = leg.posts;
        if !posts.is_empty() {
            if profile_meta.is_none() {
                profile_meta = posts.iter().find_map(|p| {
                    p.author_profile
                        .as_ref()
                        .filter(|prof| prof.handle.eq_ignore_ascii_case(&handle))
                        .cloned()
                });
            }
            let hydrated_count = posts.iter().filter(|p| p.hydrated == Some(true)).count();
            let freshness = compute_freshness(&posts);
            let mut escaped = 0usize;
            if let Some(ref mut prof) = profile_meta {
                escaped += sanitize_profile(prof, cfg.wrap_untrusted);
            }
            for p in &mut posts {
                escaped += sanitize_post(p, cfg.wrap_untrusted);
            }
            let mut payload = Map::new();
            payload.insert("schema_version".to_owned(), json!(1));
            payload.insert("command".to_owned(), json!("x.profile"));
            payload.insert("handle".to_owned(), json!(handle));
            payload.insert("channel".to_owned(), json!("local_search_hydrated"));
            payload.insert(
                "elapsed_ms".to_owned(),
                json!(total_start.elapsed().as_millis() as u64),
            );
            payload.insert("freshness".to_owned(), json!(freshness));
            payload.insert("hydrated_count".to_owned(), json!(hydrated_count));
            payload.insert("untrusted_wrapped".to_owned(), json!(cfg.wrap_untrusted));
            payload.insert("untrusted_markers_escaped".to_owned(), json!(escaped));
            if let Some(prof) = profile_meta {
                payload.insert("profile".to_owned(), prof.to_json());
            }
            payload.insert("post_count".to_owned(), json!(posts.len()));
            payload.insert("posts".to_owned(), posts_to_json(&posts));
            payload.insert("attempts".to_owned(), attempts_to_json(&attempts));
            return Ok(Value::Object(payload));
        }
    }

    // 3. Fallback: staggered top-2 parallel Nitter /<handle> racing when FxEmbed v2
    //    and local search yielded no posts.
    let instances = select_ordered_nitter_instances_with_client(cfg, Some(&client)).await;
    if !instances.is_empty() {
        type NitterProfileRaceResult = (String, Result<(Vec<XPost>, u64), String>, ChannelAttempt);
        const MAX_NITTER_RACE: usize = 2;
        let mut pending = instances.into_iter();
        let mut join_set: JoinSet<NitterProfileRaceResult> = JoinSet::new();
        let mut failed_demotions: Vec<(String, String)> = Vec::new();

        let spawn_nitter_profile = |js: &mut JoinSet<NitterProfileRaceResult>, inst: String| {
            let c = Arc::clone(&client);
            let h = handle.clone();
            let max_bytes = cfg.max_body_bytes;
            js.spawn(async move {
                let nitter_url = format!("{}/{h}", inst.trim_end_matches('/'));
                let step = Instant::now();
                match fetch_checked(
                    &c,
                    &nitter_url,
                    "text/html,application/xhtml+xml,*/*;q=0.8",
                    max_bytes,
                )
                .await
                {
                    Ok((resp, body)) => {
                        let elapsed = step.elapsed().as_millis() as u64;
                        let mut posts = parse_nitter_timeline_html(&body, &inst);
                        posts.truncate(count);
                        let attempt = if !posts.is_empty() {
                            ChannelAttempt {
                                channel: "nitter_profile".to_owned(),
                                target: nitter_url,
                                status: Some(resp.status),
                                outcome: "ok".to_owned(),
                                error_kind: None,
                                elapsed_ms: elapsed,
                                detail: None,
                            }
                        } else {
                            ChannelAttempt {
                                channel: "nitter_profile".to_owned(),
                                target: nitter_url,
                                status: Some(resp.status),
                                outcome: "empty".to_owned(),
                                error_kind: Some(ChannelFailureKind::Empty.as_str().to_owned()),
                                elapsed_ms: elapsed,
                                detail: Some("0 timeline items parsed".to_owned()),
                            }
                        };
                        (inst, Ok((posts, elapsed)), attempt)
                    }
                    Err(fail) => {
                        let reason = format!("{}: {}", fail.kind.as_str(), fail.detail);
                        let attempt = ChannelAttempt {
                            channel: "nitter_profile".to_owned(),
                            target: nitter_url,
                            status: fail.status,
                            outcome: "failed".to_owned(),
                            error_kind: Some(fail.kind.as_str().to_owned()),
                            elapsed_ms: step.elapsed().as_millis() as u64,
                            detail: Some(fail.detail),
                        };
                        (inst, Err(reason), attempt)
                    }
                }
            });
        };

        if let Some(first) = pending.next() {
            spawn_nitter_profile(&mut join_set, first);
        }
        let hedge_ms = cfg.hedge_delay_ms;
        if hedge_ms == 0 {
            if let Some(second) = pending.next() {
                spawn_nitter_profile(&mut join_set, second);
            }
        }
        let hedge_sleep = tokio::time::sleep(Duration::from_millis(hedge_ms));
        tokio::pin!(hedge_sleep);
        let mut hedge_fired = hedge_ms == 0;

        while !join_set.is_empty() {
            let maybe_joined = if !hedge_fired && join_set.len() < MAX_NITTER_RACE {
                tokio::select! {
                    res = join_set.join_next() => res,
                    () = &mut hedge_sleep => {
                        hedge_fired = true;
                        if let Some(next_inst) = pending.next() {
                            spawn_nitter_profile(&mut join_set, next_inst);
                        }
                        continue;
                    }
                }
            } else {
                join_set.join_next().await
            };

            let Some(joined) = maybe_joined else {
                break;
            };
            let Ok((inst, outcome, attempt)) = joined else {
                continue;
            };
            attempts.push(attempt);
            match outcome {
                Ok((mut posts, elapsed)) if !posts.is_empty() => {
                    record_nitter_success(&inst, elapsed);
                    join_set.abort_all();
                    demote_nitter_instances_batch(&cfg.cache_path, &failed_demotions);
                    let freshness = compute_freshness(&posts);
                    let mut escaped = 0usize;
                    if let Some(ref mut prof) = profile_meta {
                        escaped += sanitize_profile(prof, cfg.wrap_untrusted);
                    }
                    for p in &mut posts {
                        escaped += sanitize_post(p, cfg.wrap_untrusted);
                    }
                    let mut payload = Map::new();
                    payload.insert("schema_version".to_owned(), json!(1));
                    payload.insert("command".to_owned(), json!("x.profile"));
                    payload.insert("handle".to_owned(), json!(handle));
                    payload.insert("channel".to_owned(), json!("nitter_profile"));
                    payload.insert("instance".to_owned(), json!(inst));
                    payload.insert(
                        "elapsed_ms".to_owned(),
                        json!(total_start.elapsed().as_millis() as u64),
                    );
                    payload.insert("freshness".to_owned(), json!(freshness));
                    payload.insert("untrusted_wrapped".to_owned(), json!(cfg.wrap_untrusted));
                    payload.insert("untrusted_markers_escaped".to_owned(), json!(escaped));
                    if let Some(prof) = profile_meta {
                        payload.insert("profile".to_owned(), prof.to_json());
                    }
                    payload.insert("post_count".to_owned(), json!(posts.len()));
                    payload.insert("posts".to_owned(), posts_to_json(&posts));
                    payload.insert("attempts".to_owned(), attempts_to_json(&attempts));
                    return Ok(Value::Object(payload));
                }
                Ok((_, elapsed)) => {
                    record_nitter_success(&inst, elapsed);
                }
                Err(reason) => {
                    global_mirror_breaker().record_failure(
                        &nitter_breaker_key(&inst),
                        reason.as_str(),
                        true,
                    );
                    failed_demotions.push((inst, reason));
                }
            }

            // Refill concurrency slot up to MAX_NITTER_RACE immediately on failure/empty.
            hedge_fired = true;
            while join_set.len() < MAX_NITTER_RACE {
                let Some(next_inst) = pending.next() else {
                    break;
                };
                spawn_nitter_profile(&mut join_set, next_inst);
            }
        }
        demote_nitter_instances_batch(&cfg.cache_path, &failed_demotions);
    }

    // 3. Profile-only return when metadata succeeded and --allow-empty is set
    if let Some(mut prof) = profile_meta {
        if cfg.allow_empty {
            let escaped = sanitize_profile(&mut prof, cfg.wrap_untrusted);
            return Ok(json!({
                "schema_version": 1,
                "command": "x.profile",
                "handle": handle,
                "channel": "fxembed_v1_user",
                "elapsed_ms": total_start.elapsed().as_millis() as u64,
                "freshness": Value::Null,
                "untrusted_wrapped": cfg.wrap_untrusted,
                "untrusted_markers_escaped": escaped,
                "profile": prof.to_json(),
                "post_count": 0,
                "posts": [],
                "attempts": attempts_to_json(&attempts),
            }));
        }
    } else {
        attempts.push(profile_attempt);
    }

    let kind = pick_aggregate_error_kind(&attempts);
    Err(typed_ladder_error(
        kind,
        format!("all X profile channels failed for @{handle}"),
        "Inspect `attempts` for per-channel failure details; pass --provider-url or --allow-empty",
        total_start.elapsed().as_millis() as u64,
        &attempts,
    ))
}

// ---------------------------------------------------------------------------
// Capability 4: `search` (Nitter rotation || local site:x.com -> FxEmbed v2)
// ---------------------------------------------------------------------------

pub(super) struct SearchLegOutcome {
    pub(super) posts: Vec<XPost>,
    pub(super) succeeded: bool,
    pub(super) instance: Option<String>,
    pub(super) query_decomposed: bool,
    pub(super) sub_queries_used: Vec<String>,
    pub(super) attempts: Vec<ChannelAttempt>,
}

pub(super) async fn query_nitter_once(
    client: &HttpClient,
    instance: &str,
    query: &str,
    max_body_bytes: usize,
) -> (Result<Vec<XPost>, ChannelFailure>, ChannelAttempt) {
    let mut url = match Url::parse(&format!("{}/search", instance.trim_end_matches('/'))) {
        Ok(u) => u,
        Err(e) => {
            let fail = ChannelFailure::new(
                ChannelFailureKind::Transport,
                None,
                format!("invalid nitter URL '{instance}': {e}"),
            );
            let attempt = ChannelAttempt {
                channel: "nitter_search".to_owned(),
                target: instance.to_owned(),
                status: None,
                outcome: "failed".to_owned(),
                error_kind: Some(fail.kind.as_str().to_owned()),
                elapsed_ms: 0,
                detail: Some(fail.detail.clone()),
            };
            return (Err(fail), attempt);
        }
    };
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("f", "tweets");
        pairs.append_pair("q", query);
    }
    let full_url = url.to_string();
    let step = Instant::now();

    match fetch_checked(
        client,
        &full_url,
        "text/html,application/xhtml+xml,*/*;q=0.8",
        max_body_bytes,
    )
    .await
    {
        Ok((resp, body)) => {
            let posts = parse_nitter_timeline_html(&body, instance);
            let outcome = if posts.is_empty() { "empty" } else { "ok" };
            let attempt = ChannelAttempt {
                channel: "nitter_search".to_owned(),
                target: full_url,
                status: Some(resp.status),
                outcome: outcome.to_owned(),
                error_kind: if posts.is_empty() {
                    Some(ChannelFailureKind::Empty.as_str().to_owned())
                } else {
                    None
                },
                elapsed_ms: step.elapsed().as_millis() as u64,
                detail: if posts.is_empty() {
                    Some("0 matching tweets".to_owned())
                } else {
                    None
                },
            };
            (Ok(posts), attempt)
        }
        Err(fail) => {
            let attempt = ChannelAttempt {
                channel: "nitter_search".to_owned(),
                target: full_url,
                status: fail.status,
                outcome: "failed".to_owned(),
                error_kind: Some(fail.kind.as_str().to_owned()),
                elapsed_ms: step.elapsed().as_millis() as u64,
                detail: Some(fail.detail.clone()),
            };
            (Err(fail), attempt)
        }
    }
}

pub(super) async fn run_nitter_search_leg_with_client(
    client: &Arc<HttpClient>,
    cfg: &XConfig,
    plan: &QueryPlan,
    allow_decompose: bool,
) -> SearchLegOutcome {
    const MAX_NITTER_RACE: usize = 2;
    let mut attempts = Vec::new();
    let instances = select_ordered_nitter_instances_with_client(cfg, Some(client)).await;
    let mut working_instance: Option<String> = None;
    let mut posts = Vec::new();
    let mut any_valid_response = false;

    if !instances.is_empty() {
        type NitterSearchRaceResult = (String, Result<Vec<XPost>, ChannelFailure>, ChannelAttempt);
        let mut pending = instances.into_iter();
        let mut join_set: JoinSet<NitterSearchRaceResult> = JoinSet::new();
        let mut failed_demotions: Vec<(String, String)> = Vec::new();

        let spawn_nitter_search = |js: &mut JoinSet<NitterSearchRaceResult>, inst: String| {
            let c = Arc::clone(client);
            let q = plan.raw.clone();
            let max_bytes = cfg.max_body_bytes;
            js.spawn(async move {
                let (res, attempt) = query_nitter_once(&c, &inst, &q, max_bytes).await;
                (inst, res, attempt)
            });
        };

        if let Some(first) = pending.next() {
            spawn_nitter_search(&mut join_set, first);
        }
        let hedge_ms = cfg.hedge_delay_ms;
        if hedge_ms == 0 {
            if let Some(second) = pending.next() {
                spawn_nitter_search(&mut join_set, second);
            }
        }
        let hedge_sleep = tokio::time::sleep(Duration::from_millis(hedge_ms));
        tokio::pin!(hedge_sleep);
        let mut hedge_fired = hedge_ms == 0;
        let mut stop_spawning = false;

        while !join_set.is_empty() {
            let maybe_joined = if !hedge_fired && !stop_spawning && join_set.len() < MAX_NITTER_RACE
            {
                tokio::select! {
                    res = join_set.join_next() => res,
                    () = &mut hedge_sleep => {
                        hedge_fired = true;
                        if let Some(next_inst) = pending.next() {
                            spawn_nitter_search(&mut join_set, next_inst);
                        }
                        continue;
                    }
                }
            } else {
                join_set.join_next().await
            };

            let Some(joined) = maybe_joined else {
                break;
            };
            let Ok((inst, res, attempt)) = joined else {
                continue;
            };
            let elapsed_ms = attempt.elapsed_ms;
            attempts.push(attempt);
            match res {
                Ok(found) => {
                    record_nitter_success(&inst, elapsed_ms);
                    any_valid_response = true;
                    working_instance = Some(inst);
                    if !found.is_empty() {
                        posts = found;
                        join_set.abort_all();
                        break;
                    }
                    // Valid 0-result response from a healthy instance: stop rotating new
                    // instances for the full query and proceed to optional query decomposition.
                    stop_spawning = true;
                }
                Err(fail) => {
                    let reason = format!("{}: {}", fail.kind.as_str(), fail.detail);
                    global_mirror_breaker().record_failure(
                        &nitter_breaker_key(&inst),
                        reason.as_str(),
                        true,
                    );
                    failed_demotions.push((inst, reason));
                }
            }

            if !stop_spawning {
                hedge_fired = true;
                while join_set.len() < MAX_NITTER_RACE {
                    let Some(next_inst) = pending.next() else {
                        break;
                    };
                    spawn_nitter_search(&mut join_set, next_inst);
                }
            }
        }
        demote_nitter_instances_batch(&cfg.cache_path, &failed_demotions);
    }

    // Query decomposition: if the full query yielded 0 results on a working Nitter
    // instance AND the query has multiple terms or operators, decompose into
    // distinctive sub-queries in parallel and merge results in deterministic order.
    let mut query_decomposed = false;
    let mut sub_queries_used = Vec::new();
    if posts.is_empty()
        && allow_decompose
        && (plan.required_terms.len() > 1 || plan.has_operators)
        && !plan.sub_queries.is_empty()
    {
        if let Some(inst) = working_instance.clone() {
            type NitterSubqueryResult = (
                usize,
                String,
                Result<Vec<XPost>, ChannelFailure>,
                ChannelAttempt,
            );
            let mut sub_set: JoinSet<NitterSubqueryResult> = JoinSet::new();
            for (idx, sub) in plan.sub_queries.iter().enumerate() {
                let c = Arc::clone(client);
                let inst_c = inst.clone();
                let sub_c = sub.clone();
                let max_bytes = cfg.max_body_bytes;
                sub_set.spawn(async move {
                    let (res, attempt) = query_nitter_once(&c, &inst_c, &sub_c, max_bytes).await;
                    (idx, sub_c, res, attempt)
                });
            }
            let mut indexed = Vec::with_capacity(plan.sub_queries.len());
            while let Some(joined) = sub_set.join_next().await {
                if let Ok(item) = joined {
                    indexed.push(item);
                }
            }
            indexed.sort_by_key(|(idx, _, _, _)| *idx);

            let mut seen = HashSet::new();
            for (_, sub, res, attempt) in indexed {
                attempts.push(attempt);
                if let Ok(found) = res {
                    query_decomposed = true;
                    sub_queries_used.push(sub);
                    for p in found {
                        if seen.insert(p.id.clone()) {
                            posts.push(p);
                        }
                    }
                }
            }
        }
    }

    SearchLegOutcome {
        posts,
        succeeded: any_valid_response,
        instance: working_instance,
        query_decomposed,
        sub_queries_used,
        attempts,
    }
}

#[cfg(test)]
pub(super) async fn run_nitter_search_leg(
    cfg: &XConfig,
    plan: &QueryPlan,
    allow_decompose: bool,
) -> SearchLegOutcome {
    let client = match build_http_client(cfg.timeout, cfg.direct, cfg.max_body_bytes) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            return SearchLegOutcome {
                posts: Vec::new(),
                succeeded: false,
                instance: None,
                query_decomposed: false,
                sub_queries_used: Vec::new(),
                attempts: vec![ChannelAttempt {
                    channel: "nitter_search".to_owned(),
                    target: "nitter".to_owned(),
                    status: None,
                    outcome: "failed".to_owned(),
                    error_kind: Some(ChannelFailureKind::Transport.as_str().to_owned()),
                    elapsed_ms: 0,
                    detail: Some(e),
                }],
            };
        }
    };
    run_nitter_search_leg_with_client(&client, cfg, plan, allow_decompose).await
}

/// Normalize whitespace in a query string in a single allocation without
/// collecting intermediate token vectors.
fn normalize_ws_single_pass(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut first = true;
    for part in s.split_whitespace() {
        if !first {
            out.push(' ');
        }
        out.push_str(part);
        first = false;
    }
    out
}

/// Build orthogonal `site:x.com` / `site:twitter.com` query legs for high-volume
/// local search fan-out (`--broad` or `limit > 10`). Deduplicated and order-stable.
pub fn build_broad_local_queries(
    trimmed_query: &str,
    posts_only: bool,
    from_handle: Option<&str>,
    exclude: &[String],
) -> Vec<String> {
    let base_trimmed = trimmed_query.trim();
    let extra_cap: usize = exclude.iter().map(|t| t.len() + 2).sum();
    let mut base = String::with_capacity(base_trimmed.len() + extra_cap);
    base.push_str(base_trimmed);
    for term in exclude {
        let t = term.trim();
        if !t.is_empty() && !t.starts_with('-') {
            base.push_str(" -");
            base.push_str(t);
        }
    }
    let has_site =
        contains_ascii_ci(&base, "site:x.com") || contains_ascii_ci(&base, "site:twitter.com");
    let clean_from = from_handle
        .map(|h| h.trim().trim_start_matches('@').to_ascii_lowercase())
        .filter(|h| !h.is_empty());

    let mut raw_legs: Vec<String> = Vec::with_capacity(5);
    if let Some(ref handle) = clean_from {
        raw_legs.push(format!("site:x.com/{handle}/status {base}"));
        raw_legs.push(format!("site:x.com \"status\" \"{handle}\" {base}"));
        raw_legs.push(format!("site:twitter.com/{handle}/status {base}"));
        raw_legs.push(format!("site:x.com/{handle}/status {base} 2026"));
        raw_legs.push(format!("site:x.com/{handle}/status {base} 2025"));
    } else if has_site {
        raw_legs.push(base.clone());
        raw_legs.push(format!("{base} 2026"));
        raw_legs.push(format!("{base} 2025"));
    } else if posts_only {
        raw_legs.push(format!("site:x.com \"status\" {base}"));
        raw_legs.push(format!("site:x.com/i/status {base}"));
        raw_legs.push(format!("site:twitter.com \"status\" {base}"));
        raw_legs.push(format!("site:x.com \"status\" {base} 2026"));
        raw_legs.push(format!("site:x.com \"status\" {base} 2025"));
    } else {
        raw_legs.push(format!("site:x.com {base}"));
        raw_legs.push(format!("site:x.com \"status\" {base}"));
        raw_legs.push(format!("site:x.com/i/status {base}"));
        raw_legs.push(format!("site:twitter.com \"status\" {base}"));
        raw_legs.push(format!("site:x.com \"status\" {base} 2026"));
    }

    let mut out: Vec<String> = Vec::with_capacity(raw_legs.len());
    for q in raw_legs {
        let norm = normalize_ws_single_pass(&q);
        if !out
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&norm))
        {
            out.push(norm);
        }
    }
    out
}

async fn run_local_site_x_query_with_client(
    client: &HttpClient,
    max_body_bytes: usize,
    provider_url: &str,
    query: &str,
    limit: usize,
) -> SearchLegOutcome {
    let mut attempts = Vec::new();
    let mut url = match Url::parse(provider_url) {
        Ok(u) => u,
        Err(e) => {
            attempts.push(ChannelAttempt {
                channel: "local_search_site_x".to_owned(),
                target: provider_url.to_owned(),
                status: None,
                outcome: "failed".to_owned(),
                error_kind: Some(ChannelFailureKind::Transport.as_str().to_owned()),
                elapsed_ms: 0,
                detail: Some(format!("invalid provider_url: {e}")),
            });
            return SearchLegOutcome {
                posts: Vec::new(),
                succeeded: false,
                instance: Some(provider_url.to_owned()),
                query_decomposed: false,
                sub_queries_used: Vec::new(),
                attempts,
            };
        }
    };

    let lower_q = query.to_ascii_lowercase();
    let site_query = if lower_q.contains("site:x.com") || lower_q.contains("site:twitter.com") {
        query.to_owned()
    } else {
        format!("site:x.com {query}")
    };
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("q", &site_query);
        pairs.append_pair("format", "json");
    }
    let full_url = url.to_string();
    let step = Instant::now();

    match fetch_checked(client, &full_url, "application/json", max_body_bytes).await {
        Ok((resp, body)) => match serde_json::from_str::<Value>(&body) {
            Ok(json_val) => {
                let mut posts = Vec::new();
                let mut seen_ids: HashSet<String> = HashSet::new();
                if let Some(arr) = json_val.get("results").and_then(Value::as_array) {
                    for item in arr.iter().take(limit.saturating_mul(2)) {
                        let Some(raw_url) = item.get("url").and_then(Value::as_str) else {
                            continue;
                        };
                        let lower_u = raw_url.to_ascii_lowercase();
                        let is_x_url =
                            lower_u.contains("x.com/") || lower_u.contains("twitter.com/");
                        let title = item
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim();
                        let snippet = item
                            .get("content")
                            .or_else(|| item.get("snippet"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim();
                        let text = match (title.is_empty(), snippet.is_empty()) {
                            (false, false) => format!("{title} — {snippet}"),
                            (false, true) => title.to_owned(),
                            (true, false) => snippet.to_owned(),
                            (true, true) => String::new(),
                        };

                        let (created_epoch, created_at) = item
                            .get("publishedDate")
                            .or_else(|| item.get("published_date"))
                            .and_then(Value::as_str)
                            .map(|raw_ts| match parse_timestamp(raw_ts) {
                                Some((ep, iso)) => (Some(ep), Some(iso)),
                                None => (None, Some(raw_ts.to_owned())),
                            })
                            .unwrap_or((None, None));

                        if is_x_url {
                            let (id, author_handle, kind) = match parse_status_target(raw_url) {
                                Ok(st) => (st.id, st.handle, "post".to_owned()),
                                Err(_) => {
                                    let h = parse_handle(raw_url).ok();
                                    (raw_url.to_owned(), h, "profile".to_owned())
                                }
                            };

                            if seen_ids.insert(id.clone()) {
                                posts.push(XPost {
                                    id,
                                    url: raw_url.to_owned(),
                                    author_handle,
                                    author_name: None,
                                    text: text.clone(),
                                    created_at: created_at.clone(),
                                    created_epoch,
                                    source_channel: Some("local_search_site_x".to_owned()),
                                    kind: Some(kind),
                                    ..Default::default()
                                });
                            }
                        }

                        // Also extract embedded https://x.com/<user>/status/<id> links from snippets
                        if is_x_url || text.contains("/status/") {
                            for (emb_id, emb_handle, emb_url) in extract_embedded_status_urls(&text)
                            {
                                if seen_ids.insert(emb_id.clone()) {
                                    posts.push(XPost {
                                        id: emb_id,
                                        url: emb_url,
                                        author_handle: emb_handle,
                                        author_name: None,
                                        text: text.clone(),
                                        created_at: created_at.clone(),
                                        created_epoch,
                                        source_channel: Some("local_search_site_x".to_owned()),
                                        kind: Some("post".to_owned()),
                                        ..Default::default()
                                    });
                                }
                            }
                        }
                    }
                }
                attempts.push(ChannelAttempt {
                    channel: "local_search_site_x".to_owned(),
                    target: full_url,
                    status: Some(resp.status),
                    outcome: if posts.is_empty() { "empty" } else { "ok" }.to_owned(),
                    error_kind: if posts.is_empty() {
                        Some(ChannelFailureKind::Empty.as_str().to_owned())
                    } else {
                        None
                    },
                    elapsed_ms: step.elapsed().as_millis() as u64,
                    detail: None,
                });
                SearchLegOutcome {
                    posts,
                    succeeded: true,
                    instance: Some(provider_url.to_owned()),
                    query_decomposed: false,
                    sub_queries_used: Vec::new(),
                    attempts,
                }
            }
            Err(e) => {
                attempts.push(ChannelAttempt {
                    channel: "local_search_site_x".to_owned(),
                    target: full_url,
                    status: Some(resp.status),
                    outcome: "failed".to_owned(),
                    error_kind: Some(ChannelFailureKind::Transport.as_str().to_owned()),
                    elapsed_ms: step.elapsed().as_millis() as u64,
                    detail: Some(format!("invalid JSON: {e}")),
                });
                SearchLegOutcome {
                    posts: Vec::new(),
                    succeeded: false,
                    instance: Some(provider_url.to_owned()),
                    query_decomposed: false,
                    sub_queries_used: Vec::new(),
                    attempts,
                }
            }
        },
        Err(fail) => {
            attempts.push(ChannelAttempt {
                channel: "local_search_site_x".to_owned(),
                target: full_url,
                status: fail.status,
                outcome: "failed".to_owned(),
                error_kind: Some(fail.kind.as_str().to_owned()),
                elapsed_ms: step.elapsed().as_millis() as u64,
                detail: Some(fail.detail),
            });
            SearchLegOutcome {
                posts: Vec::new(),
                succeeded: false,
                instance: Some(provider_url.to_owned()),
                query_decomposed: false,
                sub_queries_used: Vec::new(),
                attempts,
            }
        }
    }
}

#[allow(dead_code)]
pub(super) async fn run_local_site_x_leg(
    cfg: &XConfig,
    provider_url: &str,
    query: &str,
    limit: usize,
) -> SearchLegOutcome {
    let client = match build_http_client(cfg.timeout, cfg.direct, cfg.max_body_bytes) {
        Ok(c) => c,
        Err(e) => {
            return SearchLegOutcome {
                posts: Vec::new(),
                succeeded: false,
                instance: Some(provider_url.to_owned()),
                query_decomposed: false,
                sub_queries_used: Vec::new(),
                attempts: vec![ChannelAttempt {
                    channel: "local_search_site_x".to_owned(),
                    target: provider_url.to_owned(),
                    status: None,
                    outcome: "failed".to_owned(),
                    error_kind: Some(ChannelFailureKind::Transport.as_str().to_owned()),
                    elapsed_ms: 0,
                    detail: Some(e),
                }],
            };
        }
    };
    run_local_site_x_query_with_client(&client, cfg.max_body_bytes, provider_url, query, limit)
        .await
}

pub(super) async fn run_local_site_x_fanout_with_client(
    client: &Arc<HttpClient>,
    cfg: &XConfig,
    provider_url: &str,
    queries: Vec<String>,
    limit: usize,
) -> SearchLegOutcome {
    if queries.len() <= 1 {
        let q = queries.first().map(String::as_str).unwrap_or("");
        return run_local_site_x_query_with_client(
            client,
            cfg.max_body_bytes,
            provider_url,
            q,
            limit,
        )
        .await;
    }

    let mut join_set: JoinSet<(usize, SearchLegOutcome)> = JoinSet::new();
    let sub_queries_used = queries.clone();
    for (idx, q) in queries.into_iter().enumerate() {
        let client_clone = Arc::clone(client);
        let prov = provider_url.to_owned();
        let max_bytes = cfg.max_body_bytes;
        join_set.spawn(async move {
            let outcome =
                run_local_site_x_query_with_client(&client_clone, max_bytes, &prov, &q, limit)
                    .await;
            (idx, outcome)
        });
    }

    let mut indexed: Vec<(usize, SearchLegOutcome)> = Vec::new();
    while let Some(res) = join_set.join_next().await {
        if let Ok(item) = res {
            indexed.push(item);
        }
    }
    indexed.sort_by_key(|(i, _)| *i);

    let mut merged_posts = Vec::new();
    let mut seen_keys = HashSet::new();
    let mut attempts = Vec::new();
    let mut any_ok = false;

    for (_, leg) in indexed {
        if leg.succeeded {
            any_ok = true;
        }
        attempts.extend(leg.attempts);
        for p in leg.posts {
            let key = if p.id.is_empty() {
                p.url.clone()
            } else {
                p.id.clone()
            };
            if seen_keys.insert(key) {
                merged_posts.push(p);
            }
        }
    }

    SearchLegOutcome {
        posts: merged_posts,
        succeeded: any_ok,
        instance: Some(provider_url.to_owned()),
        query_decomposed: true,
        sub_queries_used,
        attempts,
    }
}

pub(super) async fn run_fxembed_search_fallback_with_client(
    client: &HttpClient,
    cfg: &XConfig,
    query: &str,
    limit: usize,
) -> (Result<Vec<XPost>, ChannelFailure>, ChannelAttempt) {
    let mut url = match Url::parse(&format!("{}/2/search", cfg.fx_base_url)) {
        Ok(u) => u,
        Err(e) => {
            let fail = ChannelFailure::new(ChannelFailureKind::Transport, None, format!("{e}"));
            let attempt = ChannelAttempt {
                channel: "fxembed_v2_search".to_owned(),
                target: format!("{}/2/search", cfg.fx_base_url),
                status: None,
                outcome: "failed".to_owned(),
                error_kind: Some(fail.kind.as_str().to_owned()),
                elapsed_ms: 0,
                detail: Some(fail.detail.clone()),
            };
            return (Err(fail), attempt);
        }
    };
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("q", query);
        pairs.append_pair("count", &limit.to_string());
    }
    let full_url = url.to_string();
    let step = Instant::now();

    match fetch_checked(client, &full_url, "application/json", cfg.max_body_bytes).await {
        Ok((resp, body)) => match serde_json::from_str::<Value>(&body) {
            Ok(json_val) => {
                let arr = json_val
                    .get("results")
                    .or_else(|| json_val.get("tweets"))
                    .or_else(|| json_val.get("statuses"))
                    .or_else(|| json_val.get("data").and_then(|d| d.get("results")))
                    .and_then(Value::as_array);
                let posts: Vec<XPost> = arr
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|v| parse_fx_tweet(v, "fxembed_v2_search"))
                            .take(limit)
                            .collect()
                    })
                    .unwrap_or_default();
                let attempt = ChannelAttempt {
                    channel: "fxembed_v2_search".to_owned(),
                    target: full_url,
                    status: Some(resp.status),
                    outcome: if posts.is_empty() { "empty" } else { "ok" }.to_owned(),
                    error_kind: if posts.is_empty() {
                        Some(ChannelFailureKind::Empty.as_str().to_owned())
                    } else {
                        None
                    },
                    elapsed_ms: step.elapsed().as_millis() as u64,
                    detail: None,
                };
                (Ok(posts), attempt)
            }
            Err(e) => {
                let fail = ChannelFailure::new(
                    ChannelFailureKind::Transport,
                    Some(resp.status),
                    format!("invalid JSON: {e}"),
                );
                let attempt = ChannelAttempt {
                    channel: "fxembed_v2_search".to_owned(),
                    target: full_url,
                    status: Some(resp.status),
                    outcome: "failed".to_owned(),
                    error_kind: Some(fail.kind.as_str().to_owned()),
                    elapsed_ms: step.elapsed().as_millis() as u64,
                    detail: Some(fail.detail.clone()),
                };
                (Err(fail), attempt)
            }
        },
        Err(fail) => {
            let attempt = ChannelAttempt {
                channel: "fxembed_v2_search".to_owned(),
                target: full_url,
                status: fail.status,
                outcome: "failed".to_owned(),
                error_kind: Some(fail.kind.as_str().to_owned()),
                elapsed_ms: step.elapsed().as_millis() as u64,
                detail: Some(fail.detail.clone()),
            };
            (Err(fail), attempt)
        }
    }
}

pub(super) async fn run_search(
    cfg: &XConfig,
    query: &str,
    opts: &XSearchOptions<'_>,
) -> Result<Value, String> {
    let total_start = Instant::now();
    let trimmed_query = query.trim();
    if trimmed_query.is_empty() {
        return Err(typed_error(
            "invalid_arguments",
            "search query cannot be empty",
            "Pass a keyword or phrase to search on X",
        ));
    }
    let since_epoch = match opts.since {
        Some(raw) => {
            let Some((ep, _)) = parse_timestamp(raw) else {
                return Err(typed_error(
                    "invalid_arguments",
                    format!("invalid --since date '{raw}'"),
                    "Use ISO date format YYYY-MM-DD (e.g. --since 2026-12-01)",
                ));
            };
            Some(ep)
        }
        None => None,
    };
    let until_epoch = match opts.until {
        Some(raw) => {
            let Some((ep, _)) = parse_timestamp(raw) else {
                return Err(typed_error(
                    "invalid_arguments",
                    format!("invalid --until date '{raw}'"),
                    "Use ISO date format YYYY-MM-DD (e.g. --until 2026-12-31)",
                ));
            };
            // If date-only YYYY-MM-DD, include the entire day (+86399s)
            let inclusive_ep = if raw.trim().len() == 10 {
                ep.saturating_add(86_399)
            } else {
                ep
            };
            Some(inclusive_ep)
        }
        None => None,
    };
    let from_filter = opts
        .from
        .map(|h| h.trim().trim_start_matches('@').to_ascii_lowercase())
        .filter(|h| !h.is_empty());
    let lang_filter = opts
        .lang
        .map(|l| l.trim().to_ascii_lowercase())
        .filter(|l| !l.is_empty());
    let exclude_terms: Vec<String> = opts
        .exclude
        .iter()
        .map(|t| t.trim().to_lowercase())
        .filter(|t| !t.is_empty())
        .collect();

    let limit = opts.limit.max(1);
    let plan = build_query_plan(trimmed_query);

    let local_provider = if opts.no_local_search {
        None
    } else {
        opts.provider_url
            .map(str::to_owned)
            .or_else(|| env_non_empty("RUSTXNG_ENDPOINT"))
            .or_else(|| env_non_empty("RUSTSCRAPLING_SEARCH_PROVIDER_URL"))
    };

    let use_yahoo_primary = is_japanese_search(trimmed_query, lang_filter.as_deref());
    let media_image = opts.media.is_some_and(|m| {
        let low = m.trim().to_ascii_lowercase();
        matches!(low.as_str(), "image" | "images" | "photo" | "photos")
    }) || trimmed_query.to_ascii_lowercase().contains("filter:images");

    let mut attempts: Vec<ChannelAttempt> = Vec::new();
    let mut merged: Vec<XPost> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();
    let mut used_yahoo = false;
    let mut yahoo_succeeded = false;

    // For Japanese queries (`--lang ja` or Japanese script in query), run Yahoo!
    // Realtime Search as the primary discovery leg; fall back to existing legs on
    // failure or empty results while recording every leg in `attempts`.
    if use_yahoo_primary {
        let yahoo_query = if let Some(ref handle) = from_filter {
            format!("ID:{handle} {trimmed_query}")
        } else {
            trimmed_query.to_owned()
        };
        let yahoo_leg = run_yahoo_realtime_timeline_leg(
            cfg,
            &yahoo_query,
            limit,
            media_image,
            "yahoo_realtime",
        )
        .await;
        attempts.extend(yahoo_leg.attempts);
        yahoo_succeeded = yahoo_leg.succeeded;
        if !yahoo_leg.posts.is_empty() {
            used_yahoo = true;
            for p in yahoo_leg.posts {
                let key = if p.id.is_empty() {
                    p.url.clone()
                } else {
                    p.id.clone()
                };
                if seen_keys.insert(key) {
                    merged.push(p);
                }
            }
        }
    }

    // Auto-enable broad multi-query fan-out when --broad is set or limit > 10 with local RustXNG.
    let use_broad = !used_yahoo && local_provider.is_some() && (opts.broad || limit > 10);
    let shared_client = Arc::new(build_http_client(
        cfg.timeout,
        cfg.direct,
        cfg.max_body_bytes,
    )?);

    // Execute Nitter rotation || local site:x.com search when Yahoo was not used or returned 0 posts.
    let (nitter_leg, local_leg) = if used_yahoo {
        (
            SearchLegOutcome {
                posts: Vec::new(),
                succeeded: false,
                instance: None,
                query_decomposed: false,
                sub_queries_used: Vec::new(),
                attempts: Vec::new(),
            },
            None,
        )
    } else {
        let local_single_query = if let Some(ref handle) = from_filter {
            format!("site:x.com/{handle}/status {trimmed_query}")
        } else if opts.posts_only && !contains_ascii_ci(trimmed_query, "site:x.com") {
            format!("site:x.com \"status\" {trimmed_query}")
        } else {
            trimmed_query.to_owned()
        };
        let broad_queries = if use_broad {
            build_broad_local_queries(trimmed_query, opts.posts_only, opts.from, opts.exclude)
        } else {
            Vec::new()
        };

        match &local_provider {
            Some(provider) if !cfg.nitter_explicit => {
                // Fast-skip dead/bot-walled public Nitter mirrors when local RustXNG is configured
                // and the user did not explicitly specify `--nitter-instances`.
                let l = if use_broad {
                    run_local_site_x_fanout_with_client(
                        &shared_client,
                        cfg,
                        provider,
                        broad_queries,
                        limit,
                    )
                    .await
                } else {
                    run_local_site_x_query_with_client(
                        &shared_client,
                        cfg.max_body_bytes,
                        provider,
                        &local_single_query,
                        limit,
                    )
                    .await
                };
                let n = if l.posts.is_empty() {
                    run_nitter_search_leg_with_client(
                        &shared_client,
                        cfg,
                        &plan,
                        !opts.no_decompose,
                    )
                    .await
                } else {
                    SearchLegOutcome {
                        posts: Vec::new(),
                        succeeded: false,
                        instance: None,
                        query_decomposed: false,
                        sub_queries_used: Vec::new(),
                        attempts: Vec::new(),
                    }
                };
                (n, Some(l))
            }
            Some(provider) => {
                let nitter_fut = run_nitter_search_leg_with_client(
                    &shared_client,
                    cfg,
                    &plan,
                    !opts.no_decompose,
                );
                let local_fut = async {
                    if use_broad {
                        run_local_site_x_fanout_with_client(
                            &shared_client,
                            cfg,
                            provider,
                            broad_queries,
                            limit,
                        )
                        .await
                    } else {
                        run_local_site_x_query_with_client(
                            &shared_client,
                            cfg.max_body_bytes,
                            provider,
                            &local_single_query,
                            limit,
                        )
                        .await
                    }
                };
                tokio::pin!(nitter_fut);
                tokio::pin!(local_fut);
                tokio::select! {
                    l = &mut local_fut => {
                        // When local search already returned hits, allow Nitter only a brief grace
                        // window so slow/rate-limited mirrors never stall `x search` for 5-10s.
                        let n = if !l.posts.is_empty() {
                            match tokio::time::timeout(Duration::from_millis(500), &mut nitter_fut).await {
                                Ok(n_res) => n_res,
                                Err(_) => SearchLegOutcome {
                                    posts: Vec::new(),
                                    succeeded: false,
                                    instance: None,
                                    query_decomposed: false,
                                    sub_queries_used: Vec::new(),
                                    attempts: Vec::new(),
                                },
                            }
                        } else {
                            nitter_fut.await
                        };
                        (n, Some(l))
                    }
                    n = &mut nitter_fut => {
                        let l = local_fut.await;
                        (n, Some(l))
                    }
                }
            }
            None => (
                run_nitter_search_leg_with_client(&shared_client, cfg, &plan, !opts.no_decompose)
                    .await,
                None,
            ),
        }
    };

    attempts.extend(nitter_leg.attempts);
    let mut used_nitter = !nitter_leg.posts.is_empty();
    let mut used_local = false;

    for p in nitter_leg.posts {
        let key = if p.id.is_empty() {
            p.url.clone()
        } else {
            p.id.clone()
        };
        if seen_keys.insert(key) {
            merged.push(p);
        }
    }

    let local_succeeded = if let Some(l) = local_leg {
        attempts.extend(l.attempts);
        if !l.posts.is_empty() {
            used_local = true;
            for p in l.posts {
                let key = if p.id.is_empty() {
                    p.url.clone()
                } else {
                    p.id.clone()
                };
                if seen_keys.insert(key) {
                    merged.push(p);
                }
            }
        }
        l.succeeded
    } else {
        false
    };

    let mut channel_name = if used_yahoo {
        "yahoo_realtime".to_owned()
    } else {
        match (used_nitter, used_local) {
            (true, true) => "nitter+local_search".to_owned(),
            (true, false) => "nitter_search".to_owned(),
            (false, true) => "local_search_site_x".to_owned(),
            (false, false) => String::new(),
        }
    };

    let mut any_leg_succeeded = yahoo_succeeded || nitter_leg.succeeded || local_succeeded;

    // Fallback to FxEmbed v2 search when neither parallel leg returned posts
    if merged.is_empty() {
        let (fx_res, fx_attempt) =
            run_fxembed_search_fallback_with_client(&shared_client, cfg, trimmed_query, limit)
                .await;
        attempts.push(fx_attempt);
        if let Ok(fx_posts) = fx_res {
            any_leg_succeeded = true;
            if !fx_posts.is_empty() {
                channel_name = "fxembed_v2_search".to_owned();
                used_nitter = false;
                for p in fx_posts {
                    let key = if p.id.is_empty() {
                        p.url.clone()
                    } else {
                        p.id.clone()
                    };
                    if seen_keys.insert(key) {
                        merged.push(p);
                    }
                }
            }
        }
    }

    if !any_leg_succeeded {
        let kind = pick_aggregate_error_kind(&attempts);
        return Err(typed_ladder_error(
            kind,
            format!("all X search channels failed for query '{trimmed_query}'"),
            "Inspect `attempts` for per-instance bot_wall/rate_limited/transport reasons; configure --nitter-instances or RUSTXNG_ENDPOINT",
            total_start.elapsed().as_millis() as u64,
            &attempts,
        ));
    }

    // Apply --posts-only before hydration so we don't spend hydration slots on bare profile links
    if opts.posts_only {
        merged.retain(|p| p.kind.as_deref() == Some("post"));
    }

    // Parallel status hydration (default on unless --no-hydrate)
    let mut cache_hits = 0usize;
    if !opts.no_hydrate && !merged.is_empty() {
        let needs_extra = opts.min_likes.is_some()
            || since_epoch.is_some()
            || until_epoch.is_some()
            || from_filter.is_some()
            || lang_filter.is_some()
            || !exclude_terms.is_empty()
            || matches!(opts.sort, XSearchSort::Likes | XSearchSort::Views);
        let hydrate_cap = if needs_extra {
            limit.saturating_mul(2).min(50)
        } else {
            limit.min(50)
        };
        let (_hydrated_total, hits) =
            hydrate_posts_with_client(cfg, &mut merged, hydrate_cap, Some(&shared_client)).await;
        cache_hits = hits;
    }

    // Apply post-hydration filters (--min-likes, --since, --until, --from, --lang, --exclude)
    if let Some(min_l) = opts.min_likes {
        merged.retain(|p| p.likes.is_some_and(|l| l >= min_l));
    }
    if let Some(since_ep) = since_epoch {
        merged.retain(|p| p.created_epoch.is_some_and(|ep| ep >= since_ep));
    }
    if let Some(until_ep) = until_epoch {
        merged.retain(|p| p.created_epoch.is_some_and(|ep| ep <= until_ep));
    }
    if let Some(ref handle) = from_filter {
        merged.retain(|p| {
            p.author_handle
                .as_deref()
                .is_some_and(|h| h.eq_ignore_ascii_case(handle))
        });
    }
    if let Some(ref lang_code) = lang_filter {
        merged.retain(|p| {
            p.lang
                .as_deref()
                .is_some_and(|l| l.eq_ignore_ascii_case(lang_code))
        });
    }
    if !exclude_terms.is_empty() {
        if exclude_terms.iter().all(|ex| ex.is_ascii()) {
            merged.retain(|p| {
                let handle = p.author_handle.as_deref().unwrap_or("");
                !exclude_terms
                    .iter()
                    .any(|ex| contains_ascii_ci(&p.text, ex) || contains_ascii_ci(handle, ex))
            });
        } else {
            merged.retain(|p| {
                let hay = format!(
                    "{} {}",
                    p.text.to_lowercase(),
                    p.author_handle.as_deref().unwrap_or("").to_lowercase()
                );
                !exclude_terms.iter().any(|ex| hay.contains(ex.as_str()))
            });
        }
    }

    if merged.is_empty() && !cfg.allow_empty {
        return Err(typed_ladder_error(
            SourceErrorKind::Empty.as_str(),
            format!("X search returned 0 results for query '{trimmed_query}'"),
            "Broaden your query or filters, configure --nitter-instances / RUSTXNG_ENDPOINT, or pass --allow-empty",
            total_start.elapsed().as_millis() as u64,
            &attempts,
        ));
    }

    if channel_name.is_empty() {
        channel_name = if yahoo_succeeded {
            "yahoo_realtime".to_owned()
        } else if nitter_leg.succeeded {
            "nitter_search".to_owned()
        } else if local_succeeded {
            "local_search_site_x".to_owned()
        } else {
            "fxembed_v2_search".to_owned()
        };
    }

    let all_terms_matched = rank_search_posts(&mut merged, &plan.required_terms);
    match opts.sort {
        XSearchSort::Relevance => {}
        XSearchSort::Recent => {
            merged.sort_by(|a, b| {
                b.created_epoch
                    .unwrap_or(0)
                    .cmp(&a.created_epoch.unwrap_or(0))
                    .then_with(|| b.likes.unwrap_or(0).cmp(&a.likes.unwrap_or(0)))
            });
        }
        XSearchSort::Likes => {
            merged.sort_by(|a, b| {
                b.likes
                    .unwrap_or(0)
                    .cmp(&a.likes.unwrap_or(0))
                    .then_with(|| b.views.unwrap_or(0).cmp(&a.views.unwrap_or(0)))
                    .then_with(|| {
                        b.created_epoch
                            .unwrap_or(0)
                            .cmp(&a.created_epoch.unwrap_or(0))
                    })
            });
        }
        XSearchSort::Views => {
            merged.sort_by(|a, b| {
                b.views
                    .unwrap_or(0)
                    .cmp(&a.views.unwrap_or(0))
                    .then_with(|| b.likes.unwrap_or(0).cmp(&a.likes.unwrap_or(0)))
                    .then_with(|| {
                        b.created_epoch
                            .unwrap_or(0)
                            .cmp(&a.created_epoch.unwrap_or(0))
                    })
            });
        }
    }
    merged.truncate(limit);

    let hydrated_count = merged.iter().filter(|p| p.hydrated == Some(true)).count();
    let unique_authors: usize = merged
        .iter()
        .filter_map(|p| p.author_handle.as_deref())
        .map(|h| h.to_ascii_lowercase())
        .collect::<HashSet<_>>()
        .len();
    let top_likes = merged.iter().filter_map(|p| p.likes).max();
    let freshness = compute_freshness(&merged);
    let mut escaped = 0usize;
    for p in &mut merged {
        escaped += sanitize_post(p, cfg.wrap_untrusted);
    }

    let instance_field = if used_nitter || nitter_leg.succeeded {
        nitter_leg.instance
    } else {
        None
    };

    Ok(json!({
        "schema_version": 1,
        "command": "x.search",
        "query": trimmed_query,
        "channel": channel_name,
        "instance": instance_field,
        "elapsed_ms": total_start.elapsed().as_millis() as u64,
        "freshness": freshness,
        "all_terms_matched": all_terms_matched,
        "broad_mode": use_broad,
        "query_decomposed": nitter_leg.query_decomposed || use_broad,
        "sub_queries": nitter_leg.sub_queries_used,
        "hydrated_count": hydrated_count,
        "cache_hits": cache_hits,
        "unique_authors": unique_authors,
        "top_likes": top_likes,
        "untrusted_wrapped": cfg.wrap_untrusted,
        "untrusted_markers_escaped": escaped,
        "result_count": merged.len(),
        "results": posts_to_json(&merged),
        "attempts": attempts_to_json(&attempts),
    }))
}

// ---------------------------------------------------------------------------
// Capability 5: `trends` (FxEmbed v2 `/2/trends`, no login required)
// ---------------------------------------------------------------------------

pub(super) async fn run_trends(
    cfg: &XConfig,
    limit: usize,
    lang: Option<&str>,
    region: Option<&str>,
) -> Result<Value, String> {
    let total_start = Instant::now();
    let limit = limit.max(1);
    let client = build_http_client(cfg.timeout, cfg.direct, cfg.max_body_bytes)?;
    let mut attempts = Vec::new();
    let mut any_ok = false;

    // Route Japanese trends (`--lang ja` or Japanese `--region`) to Yahoo! Realtime
    // Search `buzzTrend` first, falling back to FxEmbed v2 `/2/trends` on failure/empty.
    if is_japanese_trends(lang, region) {
        let (yahoo_res, yahoo_attempt) = fetch_yahoo_realtime_trends(&client, cfg, limit).await;
        attempts.push(yahoo_attempt);
        if let Ok((y_trends, buzz_ts, buzz_iso, y_escaped)) = yahoo_res {
            any_ok = true;
            if !y_trends.is_empty() {
                let mut payload = Map::new();
                payload.insert("schema_version".to_owned(), json!(1));
                payload.insert("command".to_owned(), json!("x.trends"));
                payload.insert("channel".to_owned(), json!("yahoo_realtime_trends"));
                payload.insert(
                    "elapsed_ms".to_owned(),
                    json!(total_start.elapsed().as_millis() as u64),
                );
                if let Some(iso) = buzz_iso {
                    payload.insert("freshness".to_owned(), json!(iso));
                }
                if let Some(ts) = buzz_ts {
                    payload.insert("buzz_timestamp".to_owned(), json!(ts));
                }
                payload.insert("untrusted_wrapped".to_owned(), json!(cfg.wrap_untrusted));
                payload.insert("untrusted_markers_escaped".to_owned(), json!(y_escaped));
                payload.insert("trend_count".to_owned(), json!(y_trends.len()));
                payload.insert("trends".to_owned(), Value::Array(y_trends));
                payload.insert("attempts".to_owned(), attempts_to_json(&attempts));
                return Ok(Value::Object(payload));
            }
        }
    }

    let url = format!("{}/2/trends", cfg.fx_base_url);
    let mut trends_out = Vec::new();
    let mut escaped = 0usize;

    // FxEmbed v2 `/2/trends` occasionally returns an empty list on a cold guest token;
    // retry once after 250ms if HTTP 200 yields 0 items.
    for try_idx in 0..2 {
        let step = Instant::now();
        match fetch_checked(&client, &url, "application/json", cfg.max_body_bytes).await {
            Ok((resp, body)) => {
                let json_val: Value = match serde_json::from_str(&body) {
                    Ok(v) => v,
                    Err(e) => {
                        attempts.push(ChannelAttempt {
                            channel: "fxembed_v2_trends".to_owned(),
                            target: url.clone(),
                            status: Some(resp.status),
                            outcome: "failed".to_owned(),
                            error_kind: Some(ChannelFailureKind::Transport.as_str().to_owned()),
                            elapsed_ms: step.elapsed().as_millis() as u64,
                            detail: Some(format!("invalid JSON: {e}")),
                        });
                        if try_idx == 0 {
                            tokio::time::sleep(Duration::from_millis(250)).await;
                            continue;
                        }
                        break;
                    }
                };
                any_ok = true;
                let raw_trends = json_val
                    .get("trends")
                    .or_else(|| json_val.get("data").and_then(|d| d.get("trends")))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();

                trends_out.clear();
                escaped = 0;
                for (idx, item) in raw_trends.into_iter().take(limit).enumerate() {
                    let raw_name = item
                        .get("name")
                        .or_else(|| item.get("title"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    if raw_name.is_empty() {
                        continue;
                    }
                    let (name, e1) =
                        sanitize_and_wrap_untrusted(raw_name, &url, cfg.wrap_untrusted);
                    escaped += e1;
                    let context = item
                        .get("context")
                        .or_else(|| item.get("category"))
                        .or_else(|| item.get("domain"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|c| {
                            let (sc, e2) = sanitize_and_wrap_untrusted(c, &url, cfg.wrap_untrusted);
                            escaped += e2;
                            sc
                        });
                    let tweet_count = item
                        .get("tweet_count")
                        .or_else(|| item.get("volume"))
                        .and_then(Value::as_u64);
                    let rank = item
                        .get("rank")
                        .and_then(Value::as_u64)
                        .unwrap_or((idx + 1) as u64);

                    let mut obj = Map::new();
                    obj.insert("rank".to_owned(), json!(rank));
                    obj.insert("name".to_owned(), json!(name));
                    if let Some(c) = context {
                        obj.insert("context".to_owned(), json!(c));
                    }
                    if let Some(v) = tweet_count {
                        obj.insert("tweet_count".to_owned(), json!(v));
                    }
                    trends_out.push(Value::Object(obj));
                }

                attempts.push(ChannelAttempt {
                    channel: "fxembed_v2_trends".to_owned(),
                    target: url.clone(),
                    status: Some(resp.status),
                    outcome: if trends_out.is_empty() { "empty" } else { "ok" }.to_owned(),
                    error_kind: if trends_out.is_empty() {
                        Some(ChannelFailureKind::Empty.as_str().to_owned())
                    } else {
                        None
                    },
                    elapsed_ms: step.elapsed().as_millis() as u64,
                    detail: None,
                });

                if !trends_out.is_empty() || try_idx == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            Err(fail) => {
                attempts.push(ChannelAttempt {
                    channel: "fxembed_v2_trends".to_owned(),
                    target: url.clone(),
                    status: fail.status,
                    outcome: "failed".to_owned(),
                    error_kind: Some(fail.kind.as_str().to_owned()),
                    elapsed_ms: step.elapsed().as_millis() as u64,
                    detail: Some(fail.detail),
                });
                break;
            }
        }
    }

    if !any_ok {
        let kind = pick_aggregate_error_kind(&attempts);
        return Err(typed_ladder_error(
            kind,
            "failed to fetch X trends",
            "Inspect `attempts` for per-channel details",
            total_start.elapsed().as_millis() as u64,
            &attempts,
        ));
    }

    if trends_out.is_empty() && !cfg.allow_empty {
        return Err(typed_ladder_error(
            SourceErrorKind::Empty.as_str(),
            "X trends returned 0 items",
            "Retry later or pass --allow-empty",
            total_start.elapsed().as_millis() as u64,
            &attempts,
        ));
    }

    Ok(json!({
        "schema_version": 1,
        "command": "x.trends",
        "channel": "fxembed_v2_trends",
        "elapsed_ms": total_start.elapsed().as_millis() as u64,
        "untrusted_wrapped": cfg.wrap_untrusted,
        "untrusted_markers_escaped": escaped,
        "trend_count": trends_out.len(),
        "trends": trends_out,
        "attempts": attempts_to_json(&attempts),
    }))
}

pub(super) fn pick_aggregate_error_kind(attempts: &[ChannelAttempt]) -> &'static str {
    let mut saw_bot_wall = false;
    let mut saw_rate_limited = false;
    let mut saw_forbidden = false;
    let mut saw_schema_drift = false;
    let mut saw_not_found = false;
    let mut saw_transport = false;
    let mut saw_empty = false;

    for a in attempts {
        match a.error_kind.as_deref() {
            Some("bot_wall") | Some("redirect_blocked") => saw_bot_wall = true,
            Some("rate_limited") => saw_rate_limited = true,
            Some("forbidden") => saw_forbidden = true,
            Some("schema_drift") | Some("parse_error") => saw_schema_drift = true,
            Some("not_found") => saw_not_found = true,
            Some("transport") | Some("upstream_error") => saw_transport = true,
            Some("empty") => saw_empty = true,
            _ => {}
        }
    }

    if saw_bot_wall {
        ChannelFailureKind::BotWall.cli_error_kind()
    } else if saw_rate_limited {
        ChannelFailureKind::RateLimited.cli_error_kind()
    } else if saw_forbidden {
        ChannelFailureKind::Forbidden.cli_error_kind()
    } else if saw_schema_drift {
        ChannelFailureKind::SchemaDrift.cli_error_kind()
    } else if saw_transport {
        ChannelFailureKind::Transport.cli_error_kind()
    } else if saw_not_found {
        ChannelFailureKind::NotFound.cli_error_kind()
    } else if saw_empty {
        SourceErrorKind::Empty.as_str()
    } else {
        "transport"
    }
}
