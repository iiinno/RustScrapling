use std::future::Future;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::fetchers::*;
use super::http_and_health::*;
use super::render_and_cache::*;
use super::*;
use crate::sources_common::{global_mirror_breaker, MirrorCircuitBreaker};

// ---------------------------------------------------------------------------
// Circuit-Breaker-Aware Hedged Parallel Racing Helper
// ---------------------------------------------------------------------------

struct HedgedLegMeta {
    channel: &'static str,
    instance: String,
    breaker_key: String,
}

enum HedgedWinner<T> {
    First(T, u64),
    Second(T, u64),
}

fn circuit_open_attempt(meta: &HedgedLegMeta) -> ChannelAttempt {
    ChannelAttempt::failed(
        meta.channel,
        Some(meta.instance.clone()),
        &ChannelFailure::new(
            FailureKind::Skipped,
            None,
            "circuit breaker open (recent failure/rate-limit)",
        ),
        0,
    )
}

/// Race two upstream legs with hedged parallel fallback and circuit-breaker
/// short-circuiting:
/// - Any leg whose circuit is open is skipped in 0ms.
/// - Otherwise Leg 1 starts immediately; if it fails fast (e.g. 429) or has
///   not responded within `hedge_delay`, Leg 2 starts in parallel and the
///   first `Ok` wins immediately (dropping the slower future).
async fn race_hedged_pair<T, F1, F2>(
    breaker: &MirrorCircuitBreaker,
    hedge_delay: Duration,
    leg1_meta: &HedgedLegMeta,
    leg1_fut: F1,
    leg2_meta: &HedgedLegMeta,
    leg2_fut: F2,
    attempts: &mut Vec<ChannelAttempt>,
) -> Option<HedgedWinner<T>>
where
    F1: Future<Output = Result<T, ChannelFailure>>,
    F2: Future<Output = Result<T, ChannelFailure>>,
{
    let leg1_open = breaker.is_open(&leg1_meta.breaker_key);
    let leg2_open = breaker.is_open(&leg2_meta.breaker_key);

    if leg1_open {
        attempts.push(circuit_open_attempt(leg1_meta));
    }
    if leg2_open {
        attempts.push(circuit_open_attempt(leg2_meta));
    }

    match (leg1_open, leg2_open) {
        (true, true) => None,
        (true, false) => {
            let t0 = Instant::now();
            match leg2_fut.await {
                Ok(val) => {
                    let ms = t0.elapsed().as_millis() as u64;
                    breaker.record_success(&leg2_meta.breaker_key, ms);
                    Some(HedgedWinner::Second(val, ms))
                }
                Err(failure) => {
                    let ms = t0.elapsed().as_millis() as u64;
                    breaker.record_failure(
                        &leg2_meta.breaker_key,
                        &failure.detail,
                        is_severe_reddit_failure(&failure.kind),
                    );
                    attempts.push(ChannelAttempt::failed(
                        leg2_meta.channel,
                        Some(leg2_meta.instance.clone()),
                        &failure,
                        ms,
                    ));
                    None
                }
            }
        }
        (false, true) => {
            let t0 = Instant::now();
            match leg1_fut.await {
                Ok(val) => {
                    let ms = t0.elapsed().as_millis() as u64;
                    breaker.record_success(&leg1_meta.breaker_key, ms);
                    Some(HedgedWinner::First(val, ms))
                }
                Err(failure) => {
                    let ms = t0.elapsed().as_millis() as u64;
                    breaker.record_failure(
                        &leg1_meta.breaker_key,
                        &failure.detail,
                        is_severe_reddit_failure(&failure.kind),
                    );
                    attempts.push(ChannelAttempt::failed(
                        leg1_meta.channel,
                        Some(leg1_meta.instance.clone()),
                        &failure,
                        ms,
                    ));
                    None
                }
            }
        }
        (false, false) => {
            let t1 = Instant::now();
            tokio::pin!(leg1_fut);
            let leg1_done_before_hedge = tokio::select! {
                biased;
                res1 = &mut leg1_fut => Some(res1),
                _ = tokio::time::sleep(hedge_delay) => None,
            };

            if let Some(res1) = leg1_done_before_hedge {
                let ms1 = t1.elapsed().as_millis() as u64;
                match res1 {
                    Ok(val) => {
                        breaker.record_success(&leg1_meta.breaker_key, ms1);
                        return Some(HedgedWinner::First(val, ms1));
                    }
                    Err(failure) => {
                        breaker.record_failure(
                            &leg1_meta.breaker_key,
                            &failure.detail,
                            is_severe_reddit_failure(&failure.kind),
                        );
                        attempts.push(ChannelAttempt::failed(
                            leg1_meta.channel,
                            Some(leg1_meta.instance.clone()),
                            &failure,
                            ms1,
                        ));
                    }
                }
                // Leg 1 failed fast; run Leg 2 immediately.
                let t2 = Instant::now();
                return match leg2_fut.await {
                    Ok(val) => {
                        let ms2 = t2.elapsed().as_millis() as u64;
                        breaker.record_success(&leg2_meta.breaker_key, ms2);
                        Some(HedgedWinner::Second(val, ms2))
                    }
                    Err(failure) => {
                        let ms2 = t2.elapsed().as_millis() as u64;
                        breaker.record_failure(
                            &leg2_meta.breaker_key,
                            &failure.detail,
                            is_severe_reddit_failure(&failure.kind),
                        );
                        attempts.push(ChannelAttempt::failed(
                            leg2_meta.channel,
                            Some(leg2_meta.instance.clone()),
                            &failure,
                            ms2,
                        ));
                        None
                    }
                };
            }

            // Leg 1 exceeded hedge_delay: launch Leg 2 in parallel and race both.
            let t2 = Instant::now();
            tokio::pin!(leg2_fut);
            tokio::select! {
                res1 = &mut leg1_fut => {
                    let ms1 = t1.elapsed().as_millis() as u64;
                    match res1 {
                        Ok(val) => {
                            breaker.record_success(&leg1_meta.breaker_key, ms1);
                            Some(HedgedWinner::First(val, ms1))
                        }
                        Err(failure) => {
                            breaker.record_failure(
                                &leg1_meta.breaker_key,
                                &failure.detail,
                                is_severe_reddit_failure(&failure.kind),
                            );
                            attempts.push(ChannelAttempt::failed(
                                leg1_meta.channel,
                                Some(leg1_meta.instance.clone()),
                                &failure,
                                ms1,
                            ));
                            match leg2_fut.await {
                                Ok(val) => {
                                    let ms2 = t2.elapsed().as_millis() as u64;
                                    breaker.record_success(&leg2_meta.breaker_key, ms2);
                                    Some(HedgedWinner::Second(val, ms2))
                                }
                                Err(f2) => {
                                    let ms2 = t2.elapsed().as_millis() as u64;
                                    breaker.record_failure(
                                        &leg2_meta.breaker_key,
                                        &f2.detail,
                                        is_severe_reddit_failure(&f2.kind),
                                    );
                                    attempts.push(ChannelAttempt::failed(
                                        leg2_meta.channel,
                                        Some(leg2_meta.instance.clone()),
                                        &f2,
                                        ms2,
                                    ));
                                    None
                                }
                            }
                        }
                    }
                }
                res2 = &mut leg2_fut => {
                    let ms2 = t2.elapsed().as_millis() as u64;
                    match res2 {
                        Ok(val) => {
                            breaker.record_success(&leg2_meta.breaker_key, ms2);
                            // Leg 1 stalled past hedge_delay and lost the race; record a
                            // non-severe latency failure so repeated stalls trip its breaker.
                            breaker.record_failure(
                                &leg1_meta.breaker_key,
                                "stalled past hedge window; secondary leg won race",
                                false,
                            );
                            Some(HedgedWinner::Second(val, ms2))
                        }
                        Err(f2) => {
                            breaker.record_failure(
                                &leg2_meta.breaker_key,
                                &f2.detail,
                                is_severe_reddit_failure(&f2.kind),
                            );
                            attempts.push(ChannelAttempt::failed(
                                leg2_meta.channel,
                                Some(leg2_meta.instance.clone()),
                                &f2,
                                ms2,
                            ));
                            match leg1_fut.await {
                                Ok(val) => {
                                    let ms1 = t1.elapsed().as_millis() as u64;
                                    breaker.record_success(&leg1_meta.breaker_key, ms1);
                                    Some(HedgedWinner::First(val, ms1))
                                }
                                Err(f1) => {
                                    let ms1 = t1.elapsed().as_millis() as u64;
                                    breaker.record_failure(
                                        &leg1_meta.breaker_key,
                                        &f1.detail,
                                        is_severe_reddit_failure(&f1.kind),
                                    );
                                    attempts.push(ChannelAttempt::failed(
                                        leg1_meta.channel,
                                        Some(leg1_meta.instance.clone()),
                                        &f1,
                                        ms1,
                                    ));
                                    None
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Race healthy Redlib mirrors (hedged top-2, then sequential remainder) while
/// updating the circuit breaker for each mirror.
async fn try_redlib_mirrors<T, F, Fut>(
    ranked: &[RedlibInstanceHealth],
    channel_name: &'static str,
    redlib_deadline: tokio::time::Instant,
    breaker: &MirrorCircuitBreaker,
    attempts: &mut Vec<ChannelAttempt>,
    mut fetch_fn: F,
) -> Option<(String, T, u64)>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<T, ChannelFailure>>,
{
    let mut healthy_urls = Vec::new();
    for inst in ranked {
        if !inst.healthy {
            attempts.push(ChannelAttempt::failed(
                channel_name,
                Some(inst.base_url.clone()),
                &ChannelFailure::new(
                    inst.failure_kind.clone().unwrap_or(FailureKind::Transport),
                    inst.status,
                    inst.detail
                        .clone()
                        .unwrap_or_else(|| "instance unhealthy during health probe".to_owned()),
                ),
                inst.latency_ms,
            ));
        } else {
            healthy_urls.push(inst.base_url.clone());
        }
    }

    if healthy_urls.is_empty() {
        return None;
    }

    let mut idx = 0usize;
    if healthy_urls.len() >= 2 {
        let u1 = healthy_urls[0].clone();
        let u2 = healthy_urls[1].clone();
        let m1 = HedgedLegMeta {
            channel: channel_name,
            instance: u1.clone(),
            breaker_key: reddit_breaker_key("redlib", &u1),
        };
        let m2 = HedgedLegMeta {
            channel: channel_name,
            instance: u2.clone(),
            breaker_key: reddit_breaker_key("redlib", &u2),
        };
        let f1 = run_with_budget(redlib_deadline, None, fetch_fn(u1.clone()));
        let f2 = run_with_budget(redlib_deadline, None, fetch_fn(u2.clone()));
        if let Some(winner) =
            race_hedged_pair(breaker, REDLIB_HEDGE_DELAY, &m1, f1, &m2, f2, attempts).await
        {
            return match winner {
                HedgedWinner::First(val, ms) => Some((u1, val, ms)),
                HedgedWinner::Second(val, ms) => Some((u2, val, ms)),
            };
        }
        idx = 2;
    }

    for base in healthy_urls.into_iter().skip(idx) {
        let key = reddit_breaker_key("redlib", &base);
        if breaker.is_open(&key) {
            attempts.push(ChannelAttempt::failed(
                channel_name,
                Some(base),
                &ChannelFailure::new(
                    FailureKind::Skipped,
                    None,
                    "circuit breaker open (recent failure/rate-limit)",
                ),
                0,
            ));
            continue;
        }
        let t0 = Instant::now();
        match run_with_budget(redlib_deadline, None, fetch_fn(base.clone())).await {
            Ok(val) => {
                let ms = t0.elapsed().as_millis() as u64;
                breaker.record_success(&key, ms);
                return Some((base, val, ms));
            }
            Err(failure) => {
                let ms = t0.elapsed().as_millis() as u64;
                let exhausted = matches!(failure.kind, FailureKind::Skipped);
                if !exhausted {
                    breaker.record_failure(
                        &key,
                        &failure.detail,
                        is_severe_reddit_failure(&failure.kind),
                    );
                }
                attempts.push(ChannelAttempt::failed(
                    channel_name,
                    Some(base),
                    &failure,
                    ms,
                ));
                if exhausted {
                    break;
                }
            }
        }
    }

    None
}

// ---------------------------------------------------------------------------
// Capability 1: Subreddit listing (hot / new / top)
// Ladder: hedged(reddit_rss, reddit_old_json) -> redlib (health-probed hedged) -> arctic_shift -> site_search
// ---------------------------------------------------------------------------

pub(super) async fn run_subreddit(
    cfg: &ResolvedConfig,
    subreddit: &str,
    sort: SubredditSort,
    time: Option<TimeFilter>,
    limit: usize,
    started: Instant,
) -> Result<Value, String> {
    run_subreddit_with_breaker(
        cfg,
        subreddit,
        sort,
        time,
        limit,
        started,
        global_mirror_breaker(),
        PRIMARY_HEDGE_DELAY,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_subreddit_with_breaker(
    cfg: &ResolvedConfig,
    subreddit: &str,
    sort: SubredditSort,
    time: Option<TimeFilter>,
    limit: usize,
    started: Instant,
    breaker: &MirrorCircuitBreaker,
    hedge_delay: Duration,
) -> Result<Value, String> {
    let cache_key = feed_cache_key(&[
        "subreddit",
        subreddit,
        sort.as_str(),
        time.map(TimeFilter::as_str).unwrap_or(""),
        &limit.to_string(),
        &cfg.backend_fingerprint(),
    ]);

    if !cfg.no_cache && cfg.cache_ttl > 0 {
        if let Some(mut cached) = read_feed_cache(&cfg.cache_dir, &cache_key, cfg.cache_ttl) {
            mark_cache_hit(&mut cached, started.elapsed().as_millis() as u64);
            return Ok(cached);
        }
    }

    let deadline = tokio::time::Instant::now() + cfg.timeout;
    let client = build_http_client(cfg.timeout, cfg.max_body_bytes, cfg.direct)?;
    let mut attempts = Vec::new();
    let request_meta = json!({
        "subreddit": subreddit,
        "sort": sort.as_str(),
        "time": time.map(TimeFilter::as_str),
        "limit": limit,
    });

    // Steps 1 & 2 (Hedged parallel race): reddit_rss + reddit_old_json
    let rss_url = build_subreddit_rss_url(&cfg.rss_base, subreddit, sort, time, limit);
    let json_url = build_subreddit_json_url(&cfg.old_json_base, subreddit, sort, time, limit);
    let rss_meta = HedgedLegMeta {
        channel: "reddit_rss",
        instance: cfg.rss_base.clone(),
        breaker_key: reddit_breaker_key("rss", &cfg.rss_base),
    };
    let json_meta = HedgedLegMeta {
        channel: "reddit_old_json",
        instance: cfg.old_json_base.clone(),
        breaker_key: reddit_breaker_key("old_json", &cfg.old_json_base),
    };
    if let Some(winner) = race_hedged_pair(
        breaker,
        hedge_delay,
        &rss_meta,
        run_with_budget(
            deadline,
            Some(PRIMARY_LEG_BUDGET),
            fetch_reddit_rss_posts(&client, &rss_url, cfg, limit),
        ),
        &json_meta,
        run_with_budget(
            deadline,
            Some(PRIMARY_LEG_BUDGET),
            fetch_reddit_json_posts(&client, &json_url, cfg, limit),
        ),
        &mut attempts,
    )
    .await
    {
        let (channel, instance, status, posts, leg_ms) = match winner {
            HedgedWinner::First((status, posts), ms) => {
                ("reddit_rss", cfg.rss_base.clone(), status, posts, ms)
            }
            HedgedWinner::Second((status, posts), ms) => (
                "reddit_old_json",
                cfg.old_json_base.clone(),
                status,
                posts,
                ms,
            ),
        };
        attempts.push(ChannelAttempt::ok(
            channel,
            Some(instance.clone()),
            Some(status),
            leg_ms,
        ));
        let payload = build_listing_payload(
            "reddit subreddit",
            request_meta,
            channel,
            Some(instance),
            cfg.fetch_path_label(),
            started.elapsed().as_millis() as u64,
            false,
            &posts,
            &attempts,
        );
        if !cfg.no_cache && cfg.cache_ttl > 0 {
            write_feed_cache(&cfg.cache_dir, &cache_key, &payload);
        }
        return Ok(payload);
    }

    // Step 2b: www.reddit.com/.../.json fallback (distinct from old.reddit.com when rss_base differs)
    if cfg.rss_base != cfg.old_json_base {
        let www_json_key = reddit_breaker_key("www_json", &cfg.rss_base);
        if breaker.is_open(&www_json_key) {
            attempts.push(ChannelAttempt::failed(
                "reddit_www_json",
                Some(cfg.rss_base.clone()),
                &ChannelFailure::new(
                    FailureKind::Skipped,
                    None,
                    "circuit breaker open (recent failure/rate-limit)",
                ),
                0,
            ));
        } else {
            let www_json_url =
                build_subreddit_json_url(&cfg.rss_base, subreddit, sort, time, limit);
            let t0 = Instant::now();
            match run_with_budget(
                deadline,
                Some(PRIMARY_LEG_BUDGET),
                fetch_reddit_json_posts(&client, &www_json_url, cfg, limit),
            )
            .await
            {
                Ok((status, posts)) => {
                    let ms = t0.elapsed().as_millis() as u64;
                    breaker.record_success(&www_json_key, ms);
                    attempts.push(ChannelAttempt::ok(
                        "reddit_www_json",
                        Some(cfg.rss_base.clone()),
                        Some(status),
                        ms,
                    ));
                    let payload = build_listing_payload(
                        "reddit subreddit",
                        request_meta,
                        "reddit_www_json",
                        Some(cfg.rss_base.clone()),
                        cfg.fetch_path_label(),
                        started.elapsed().as_millis() as u64,
                        false,
                        &posts,
                        &attempts,
                    );
                    if !cfg.no_cache && cfg.cache_ttl > 0 {
                        write_feed_cache(&cfg.cache_dir, &cache_key, &payload);
                    }
                    return Ok(payload);
                }
                Err(failure) => {
                    let ms = t0.elapsed().as_millis() as u64;
                    if !matches!(failure.kind, FailureKind::Skipped) {
                        breaker.record_failure(
                            &www_json_key,
                            &failure.detail,
                            is_severe_reddit_failure(&failure.kind),
                        );
                    }
                    attempts.push(ChannelAttempt::failed(
                        "reddit_www_json",
                        Some(cfg.rss_base.clone()),
                        &failure,
                        ms,
                    ));
                }
            }
        }
    }

    // Step 3: Redlib public instance rotation (circuit-breaker + hedged top-2)
    if let Some(redlib_budget) = leg_budget(deadline, Some(REDLIB_LEG_BUDGET)) {
        let redlib_deadline = (tokio::time::Instant::now() + redlib_budget).min(deadline);
        let ranked = probe_redlib_instances(cfg, redlib_budget, breaker).await;
        if let Some((inst_base, (status, posts), leg_ms)) = try_redlib_mirrors(
            &ranked,
            "redlib",
            redlib_deadline,
            breaker,
            &mut attempts,
            |base_url| {
                let redlib_url = build_redlib_subreddit_url(&base_url, subreddit, sort, time);
                let client = client.clone();
                let cfg = cfg.clone();
                async move {
                    fetch_redlib_posts(&client, &redlib_url, &base_url, &cfg, limit).await
                }
            },
        )
        .await
        {
            attempts.push(ChannelAttempt::ok(
                "redlib",
                Some(inst_base.clone()),
                Some(status),
                leg_ms,
            ));
            let payload = build_listing_payload(
                "reddit subreddit",
                request_meta,
                "redlib",
                Some(inst_base),
                cfg.fetch_path_label(),
                started.elapsed().as_millis() as u64,
                false,
                &posts,
                &attempts,
            );
            if !cfg.no_cache && cfg.cache_ttl > 0 {
                write_feed_cache(&cfg.cache_dir, &cache_key, &payload);
            }
            return Ok(payload);
        }
    } else if !cfg.redlib_instances.is_empty() {
        attempts.push(ChannelAttempt::failed(
            "redlib",
            None,
            &ChannelFailure::new(
                FailureKind::Skipped,
                None,
                "ladder deadline budget exhausted",
            ),
            0,
        ));
    }

    // Step 4: Arctic Shift subreddit archive API (circuit-breaker guarded)
    let arctic_key = reddit_breaker_key("arctic_shift", &cfg.arctic_shift_base);
    if breaker.is_open(&arctic_key) {
        attempts.push(ChannelAttempt::failed(
            "arctic_shift",
            Some(cfg.arctic_shift_base.clone()),
            &ChannelFailure::new(
                FailureKind::Skipped,
                None,
                "circuit breaker open (recent failure/rate-limit)",
            ),
            0,
        ));
    } else {
        let arctic_url = build_arctic_shift_subreddit_url(&cfg.arctic_shift_base, subreddit, limit);
        let t0 = Instant::now();
        match run_with_budget(
            deadline,
            Some(ARCTIC_SHIFT_LEG_BUDGET),
            fetch_arctic_shift_posts(&client, &arctic_url, cfg, limit),
        )
        .await
        {
            Ok((status, posts)) => {
                let ms = t0.elapsed().as_millis() as u64;
                breaker.record_success(&arctic_key, ms);
                attempts.push(ChannelAttempt::ok(
                    "arctic_shift",
                    Some(cfg.arctic_shift_base.clone()),
                    Some(status),
                    ms,
                ));
                let payload = build_listing_payload(
                    "reddit subreddit",
                    request_meta,
                    "arctic_shift",
                    Some(cfg.arctic_shift_base.clone()),
                    cfg.fetch_path_label(),
                    started.elapsed().as_millis() as u64,
                    false,
                    &posts,
                    &attempts,
                );
                if !cfg.no_cache && cfg.cache_ttl > 0 {
                    write_feed_cache(&cfg.cache_dir, &cache_key, &payload);
                }
                return Ok(payload);
            }
            Err(failure) => {
                let ms = t0.elapsed().as_millis() as u64;
                if !matches!(failure.kind, FailureKind::Skipped) {
                    breaker.record_failure(
                        &arctic_key,
                        &failure.detail,
                        is_severe_reddit_failure(&failure.kind),
                    );
                }
                attempts.push(ChannelAttempt::failed(
                    "arctic_shift",
                    Some(cfg.arctic_shift_base.clone()),
                    &failure,
                    ms,
                ));
            }
        }
    }

    // Step 5: site:reddit.com/r/<sub> (provider JSON or multi-engine built-in search, remaining budget)
    let site_query = format!("site:reddit.com/r/{subreddit}");
    let t0 = Instant::now();
    match run_with_budget(
        deadline,
        None,
        fetch_site_search_posts(&client, &site_query, Some(subreddit), cfg, limit),
    )
    .await
    {
        Ok((source_instance, status, posts)) => {
            attempts.push(ChannelAttempt::ok(
                "site_search",
                Some(source_instance.clone()),
                Some(status),
                t0.elapsed().as_millis() as u64,
            ));
            let payload = build_listing_payload(
                "reddit subreddit",
                request_meta,
                "site_search",
                Some(source_instance),
                cfg.fetch_path_label(),
                started.elapsed().as_millis() as u64,
                false,
                &posts,
                &attempts,
            );
            if !cfg.no_cache && cfg.cache_ttl > 0 {
                write_feed_cache(&cfg.cache_dir, &cache_key, &payload);
            }
            return Ok(payload);
        }
        Err(failure) => {
            attempts.push(ChannelAttempt::failed(
                "site_search",
                cfg.provider_url
                    .clone()
                    .or_else(|| cfg.site_search_html_url_override.clone())
                    .or_else(|| Some("builtin:auto".to_owned())),
                &failure,
                t0.elapsed().as_millis() as u64,
            ));
        }
    }

    Err(all_channels_failed_error(
        &format!("subreddit r/{subreddit}"),
        &attempts,
        started.elapsed().as_millis() as u64,
    ))
}

// ---------------------------------------------------------------------------
// Capability 2: Keyword search
// Ladder: hedged(reddit_search_rss, reddit_search_old_json) -> redlib_search -> arctic_shift (if subreddit) -> site_search
// ---------------------------------------------------------------------------

pub(super) async fn run_search(
    cfg: &ResolvedConfig,
    query: &str,
    subreddit: Option<&str>,
    sort: SearchSort,
    time: Option<TimeFilter>,
    limit: usize,
    started: Instant,
) -> Result<Value, String> {
    run_search_with_breaker(
        cfg,
        query,
        subreddit,
        sort,
        time,
        limit,
        started,
        global_mirror_breaker(),
        PRIMARY_HEDGE_DELAY,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_search_with_breaker(
    cfg: &ResolvedConfig,
    query: &str,
    subreddit: Option<&str>,
    sort: SearchSort,
    time: Option<TimeFilter>,
    limit: usize,
    started: Instant,
    breaker: &MirrorCircuitBreaker,
    hedge_delay: Duration,
) -> Result<Value, String> {
    let cache_key = feed_cache_key(&[
        "search",
        query,
        subreddit.unwrap_or(""),
        sort.as_str(),
        time.map(TimeFilter::as_str).unwrap_or(""),
        &limit.to_string(),
        &cfg.backend_fingerprint(),
    ]);

    if !cfg.no_cache && cfg.cache_ttl > 0 {
        if let Some(mut cached) = read_feed_cache(&cfg.cache_dir, &cache_key, cfg.cache_ttl) {
            mark_cache_hit(&mut cached, started.elapsed().as_millis() as u64);
            return Ok(cached);
        }
    }

    let deadline = tokio::time::Instant::now() + cfg.timeout;
    let client = build_http_client(cfg.timeout, cfg.max_body_bytes, cfg.direct)?;
    let mut attempts = Vec::new();
    let request_meta = json!({
        "query": query,
        "subreddit": subreddit,
        "sort": sort.as_str(),
        "time": time.map(TimeFilter::as_str),
        "limit": limit,
    });

    // Steps 1 & 2 (Hedged parallel race): reddit_search_rss + reddit_search_old_json
    let search_rss_url =
        build_reddit_search_rss_url(&cfg.rss_base, query, subreddit, sort, time, limit);
    let search_json_url =
        build_reddit_search_json_url(&cfg.old_json_base, query, subreddit, sort, time, limit);
    let rss_meta = HedgedLegMeta {
        channel: "reddit_search_rss",
        instance: cfg.rss_base.clone(),
        breaker_key: reddit_breaker_key("rss", &cfg.rss_base),
    };
    let json_meta = HedgedLegMeta {
        channel: "reddit_search_old_json",
        instance: cfg.old_json_base.clone(),
        breaker_key: reddit_breaker_key("old_json", &cfg.old_json_base),
    };
    if let Some(winner) = race_hedged_pair(
        breaker,
        hedge_delay,
        &rss_meta,
        run_with_budget(
            deadline,
            Some(PRIMARY_LEG_BUDGET),
            fetch_reddit_rss_posts(&client, &search_rss_url, cfg, limit),
        ),
        &json_meta,
        run_with_budget(
            deadline,
            Some(PRIMARY_LEG_BUDGET),
            fetch_reddit_json_posts(&client, &search_json_url, cfg, limit),
        ),
        &mut attempts,
    )
    .await
    {
        let (channel, instance, status, posts, leg_ms) = match winner {
            HedgedWinner::First((status, posts), ms) => {
                ("reddit_search_rss", cfg.rss_base.clone(), status, posts, ms)
            }
            HedgedWinner::Second((status, posts), ms) => (
                "reddit_search_old_json",
                cfg.old_json_base.clone(),
                status,
                posts,
                ms,
            ),
        };
        attempts.push(ChannelAttempt::ok(
            channel,
            Some(instance.clone()),
            Some(status),
            leg_ms,
        ));
        let payload = build_listing_payload(
            "reddit search",
            request_meta,
            channel,
            Some(instance),
            cfg.fetch_path_label(),
            started.elapsed().as_millis() as u64,
            false,
            &posts,
            &attempts,
        );
        if !cfg.no_cache && cfg.cache_ttl > 0 {
            write_feed_cache(&cfg.cache_dir, &cache_key, &payload);
        }
        return Ok(payload);
    }

    // Step 2b: www.reddit.com/search.json fallback (distinct from old.reddit.com when rss_base differs)
    if cfg.rss_base != cfg.old_json_base {
        let www_json_key = reddit_breaker_key("www_json", &cfg.rss_base);
        if breaker.is_open(&www_json_key) {
            attempts.push(ChannelAttempt::failed(
                "reddit_search_www_json",
                Some(cfg.rss_base.clone()),
                &ChannelFailure::new(
                    FailureKind::Skipped,
                    None,
                    "circuit breaker open (recent failure/rate-limit)",
                ),
                0,
            ));
        } else {
            let www_search_json_url =
                build_reddit_search_json_url(&cfg.rss_base, query, subreddit, sort, time, limit);
            let t0 = Instant::now();
            match run_with_budget(
                deadline,
                Some(PRIMARY_LEG_BUDGET),
                fetch_reddit_json_posts(&client, &www_search_json_url, cfg, limit),
            )
            .await
            {
                Ok((status, posts)) => {
                    let ms = t0.elapsed().as_millis() as u64;
                    breaker.record_success(&www_json_key, ms);
                    attempts.push(ChannelAttempt::ok(
                        "reddit_search_www_json",
                        Some(cfg.rss_base.clone()),
                        Some(status),
                        ms,
                    ));
                    let payload = build_listing_payload(
                        "reddit search",
                        request_meta,
                        "reddit_search_www_json",
                        Some(cfg.rss_base.clone()),
                        cfg.fetch_path_label(),
                        started.elapsed().as_millis() as u64,
                        false,
                        &posts,
                        &attempts,
                    );
                    if !cfg.no_cache && cfg.cache_ttl > 0 {
                        write_feed_cache(&cfg.cache_dir, &cache_key, &payload);
                    }
                    return Ok(payload);
                }
                Err(failure) => {
                    let ms = t0.elapsed().as_millis() as u64;
                    if !matches!(failure.kind, FailureKind::Skipped) {
                        breaker.record_failure(
                            &www_json_key,
                            &failure.detail,
                            is_severe_reddit_failure(&failure.kind),
                        );
                    }
                    attempts.push(ChannelAttempt::failed(
                        "reddit_search_www_json",
                        Some(cfg.rss_base.clone()),
                        &failure,
                        ms,
                    ));
                }
            }
        }
    }

    // Step 3: Redlib search rotation (circuit-breaker + hedged top-2)
    if let Some(redlib_budget) = leg_budget(deadline, Some(REDLIB_LEG_BUDGET)) {
        let redlib_deadline = (tokio::time::Instant::now() + redlib_budget).min(deadline);
        let ranked = probe_redlib_instances(cfg, redlib_budget, breaker).await;
        if let Some((inst_base, (status, posts), leg_ms)) = try_redlib_mirrors(
            &ranked,
            "redlib_search",
            redlib_deadline,
            breaker,
            &mut attempts,
            |base_url| {
                let redlib_url =
                    build_redlib_search_url(&base_url, query, subreddit, sort, time);
                let client = client.clone();
                let cfg = cfg.clone();
                async move {
                    fetch_redlib_posts(&client, &redlib_url, &base_url, &cfg, limit).await
                }
            },
        )
        .await
        {
            attempts.push(ChannelAttempt::ok(
                "redlib_search",
                Some(inst_base.clone()),
                Some(status),
                leg_ms,
            ));
            let payload = build_listing_payload(
                "reddit search",
                request_meta,
                "redlib_search",
                Some(inst_base),
                cfg.fetch_path_label(),
                started.elapsed().as_millis() as u64,
                false,
                &posts,
                &attempts,
            );
            if !cfg.no_cache && cfg.cache_ttl > 0 {
                write_feed_cache(&cfg.cache_dir, &cache_key, &payload);
            }
            return Ok(payload);
        }
    } else if !cfg.redlib_instances.is_empty() {
        attempts.push(ChannelAttempt::failed(
            "redlib_search",
            None,
            &ChannelFailure::new(
                FailureKind::Skipped,
                None,
                "ladder deadline budget exhausted",
            ),
            0,
        ));
    }

    // Step 4: Arctic Shift (only when subreddit is specified)
    if let Some(sub) = subreddit {
        let arctic_key = reddit_breaker_key("arctic_shift", &cfg.arctic_shift_base);
        if breaker.is_open(&arctic_key) {
            attempts.push(ChannelAttempt::failed(
                "arctic_shift",
                Some(cfg.arctic_shift_base.clone()),
                &ChannelFailure::new(
                    FailureKind::Skipped,
                    None,
                    "circuit breaker open (recent failure/rate-limit)",
                ),
                0,
            ));
        } else {
            let arctic_url =
                build_arctic_shift_posts_url(&cfg.arctic_shift_base, sub, query, limit);
            let t0 = Instant::now();
            match run_with_budget(
                deadline,
                Some(ARCTIC_SHIFT_LEG_BUDGET),
                fetch_arctic_shift_posts(&client, &arctic_url, cfg, limit),
            )
            .await
            {
                Ok((status, posts)) => {
                    let ms = t0.elapsed().as_millis() as u64;
                    breaker.record_success(&arctic_key, ms);
                    attempts.push(ChannelAttempt::ok(
                        "arctic_shift",
                        Some(cfg.arctic_shift_base.clone()),
                        Some(status),
                        ms,
                    ));
                    let payload = build_listing_payload(
                        "reddit search",
                        request_meta,
                        "arctic_shift",
                        Some(cfg.arctic_shift_base.clone()),
                        cfg.fetch_path_label(),
                        started.elapsed().as_millis() as u64,
                        false,
                        &posts,
                        &attempts,
                    );
                    if !cfg.no_cache && cfg.cache_ttl > 0 {
                        write_feed_cache(&cfg.cache_dir, &cache_key, &payload);
                    }
                    return Ok(payload);
                }
                Err(failure) => {
                    let ms = t0.elapsed().as_millis() as u64;
                    if !matches!(failure.kind, FailureKind::Skipped) {
                        breaker.record_failure(
                            &arctic_key,
                            &failure.detail,
                            is_severe_reddit_failure(&failure.kind),
                        );
                    }
                    attempts.push(ChannelAttempt::failed(
                        "arctic_shift",
                        Some(cfg.arctic_shift_base.clone()),
                        &failure,
                        ms,
                    ));
                }
            }
        }
    } else {
        attempts.push(ChannelAttempt::failed(
            "arctic_shift",
            Some(cfg.arctic_shift_base.clone()),
            &ChannelFailure::new(
                FailureKind::Skipped,
                None,
                "Arctic Shift search requires --subreddit (or author); skipping for global search",
            ),
            0,
        ));
    }

    // Step 5: site:reddit.com fallback (remaining budget)
    let site_query = match subreddit {
        Some(sub) => format!("site:reddit.com/r/{sub} {query}"),
        None => format!("site:reddit.com {query}"),
    };
    let t0 = Instant::now();
    match run_with_budget(
        deadline,
        None,
        fetch_site_search_posts(&client, &site_query, subreddit, cfg, limit),
    )
    .await
    {
        Ok((source_instance, status, posts)) => {
            attempts.push(ChannelAttempt::ok(
                "site_search",
                Some(source_instance.clone()),
                Some(status),
                t0.elapsed().as_millis() as u64,
            ));
            let payload = build_listing_payload(
                "reddit search",
                request_meta,
                "site_search",
                Some(source_instance),
                cfg.fetch_path_label(),
                started.elapsed().as_millis() as u64,
                false,
                &posts,
                &attempts,
            );
            if !cfg.no_cache && cfg.cache_ttl > 0 {
                write_feed_cache(&cfg.cache_dir, &cache_key, &payload);
            }
            return Ok(payload);
        }
        Err(failure) => {
            attempts.push(ChannelAttempt::failed(
                "site_search",
                cfg.provider_url
                    .clone()
                    .or_else(|| cfg.site_search_html_url_override.clone())
                    .or_else(|| Some("builtin:auto".to_owned())),
                &failure,
                t0.elapsed().as_millis() as u64,
            ));
        }
    }

    Err(all_channels_failed_error(
        &format!("search \"{query}\""),
        &attempts,
        started.elapsed().as_millis() as u64,
    ))
}

// ---------------------------------------------------------------------------
// Capability 3: Post + comments
// Ladder: hedged(reddit_comments_rss, reddit_comments_old_json) -> redlib_post (tree) -> arctic_shift_comments
// ---------------------------------------------------------------------------

pub(super) async fn run_post(
    cfg: &ResolvedConfig,
    target: &PostTarget,
    limit: usize,
    started: Instant,
) -> Result<Value, String> {
    run_post_with_breaker(
        cfg,
        target,
        limit,
        started,
        global_mirror_breaker(),
        PRIMARY_HEDGE_DELAY,
    )
    .await
}

pub(super) async fn run_post_with_breaker(
    cfg: &ResolvedConfig,
    target: &PostTarget,
    limit: usize,
    started: Instant,
    breaker: &MirrorCircuitBreaker,
    hedge_delay: Duration,
) -> Result<Value, String> {
    let cache_key = feed_cache_key(&[
        "post",
        target.subreddit.as_deref().unwrap_or(""),
        &target.post_id,
        &limit.to_string(),
        &cfg.backend_fingerprint(),
    ]);

    if !cfg.no_cache && cfg.cache_ttl > 0 {
        if let Some(mut cached) = read_feed_cache(&cfg.cache_dir, &cache_key, cfg.cache_ttl) {
            mark_cache_hit(&mut cached, started.elapsed().as_millis() as u64);
            return Ok(cached);
        }
    }

    let deadline = tokio::time::Instant::now() + cfg.timeout;
    let client = build_http_client(cfg.timeout, cfg.max_body_bytes, cfg.direct)?;
    let mut attempts = Vec::new();

    // Steps 1 & 2 (Hedged parallel race): reddit_comments_rss (flat) + reddit_comments_old_json (tree)
    let rss_url = build_comments_rss_url(&cfg.rss_base, target, limit);
    let json_url = build_comments_json_url(&cfg.old_json_base, target, limit);
    let rss_meta = HedgedLegMeta {
        channel: "reddit_comments_rss",
        instance: cfg.rss_base.clone(),
        breaker_key: reddit_breaker_key("rss", &cfg.rss_base),
    };
    let json_meta = HedgedLegMeta {
        channel: "reddit_comments_old_json",
        instance: cfg.old_json_base.clone(),
        breaker_key: reddit_breaker_key("old_json", &cfg.old_json_base),
    };
    if let Some(winner) = race_hedged_pair(
        breaker,
        hedge_delay,
        &rss_meta,
        run_with_budget(
            deadline,
            Some(PRIMARY_LEG_BUDGET),
            fetch_reddit_comments_rss(&client, &rss_url, target, cfg, limit),
        ),
        &json_meta,
        run_with_budget(
            deadline,
            Some(PRIMARY_LEG_BUDGET),
            fetch_reddit_comments_json(&client, &json_url, target, cfg, limit),
        ),
        &mut attempts,
    )
    .await
    {
        let (channel, instance, comment_structure, status, post, comments, leg_ms) = match winner {
            HedgedWinner::First((status, post, comments), ms) => (
                "reddit_comments_rss",
                cfg.rss_base.clone(),
                "flat",
                status,
                post,
                comments,
                ms,
            ),
            HedgedWinner::Second((status, post, comments), ms) => (
                "reddit_comments_old_json",
                cfg.old_json_base.clone(),
                "tree",
                status,
                post,
                comments,
                ms,
            ),
        };
        attempts.push(ChannelAttempt::ok(
            channel,
            Some(instance.clone()),
            Some(status),
            leg_ms,
        ));
        let payload = build_post_payload(
            target,
            channel,
            Some(instance),
            cfg.fetch_path_label(),
            comment_structure,
            started.elapsed().as_millis() as u64,
            false,
            post.as_ref(),
            &comments,
            &attempts,
        );
        if !cfg.no_cache && cfg.cache_ttl > 0 {
            write_feed_cache(&cfg.cache_dir, &cache_key, &payload);
        }
        return Ok(payload);
    }

    // Step 2b: www.reddit.com/.../comments/<id>.json fallback
    if cfg.rss_base != cfg.old_json_base {
        let www_json_key = reddit_breaker_key("www_json", &cfg.rss_base);
        if breaker.is_open(&www_json_key) {
            attempts.push(ChannelAttempt::failed(
                "reddit_comments_www_json",
                Some(cfg.rss_base.clone()),
                &ChannelFailure::new(
                    FailureKind::Skipped,
                    None,
                    "circuit breaker open (recent failure/rate-limit)",
                ),
                0,
            ));
        } else {
            let www_comments_json_url = build_comments_json_url(&cfg.rss_base, target, limit);
            let t0 = Instant::now();
            match run_with_budget(
                deadline,
                Some(PRIMARY_LEG_BUDGET),
                fetch_reddit_comments_json(&client, &www_comments_json_url, target, cfg, limit),
            )
            .await
            {
                Ok((status, post, comments)) => {
                    let ms = t0.elapsed().as_millis() as u64;
                    breaker.record_success(&www_json_key, ms);
                    attempts.push(ChannelAttempt::ok(
                        "reddit_comments_www_json",
                        Some(cfg.rss_base.clone()),
                        Some(status),
                        ms,
                    ));
                    let payload = build_post_payload(
                        target,
                        "reddit_comments_www_json",
                        Some(cfg.rss_base.clone()),
                        cfg.fetch_path_label(),
                        "tree",
                        started.elapsed().as_millis() as u64,
                        false,
                        post.as_ref(),
                        &comments,
                        &attempts,
                    );
                    if !cfg.no_cache && cfg.cache_ttl > 0 {
                        write_feed_cache(&cfg.cache_dir, &cache_key, &payload);
                    }
                    return Ok(payload);
                }
                Err(failure) => {
                    let ms = t0.elapsed().as_millis() as u64;
                    if !matches!(failure.kind, FailureKind::Skipped) {
                        breaker.record_failure(
                            &www_json_key,
                            &failure.detail,
                            is_severe_reddit_failure(&failure.kind),
                        );
                    }
                    attempts.push(ChannelAttempt::failed(
                        "reddit_comments_www_json",
                        Some(cfg.rss_base.clone()),
                        &failure,
                        ms,
                    ));
                }
            }
        }
    }

    // Step 3: Redlib post page (comment tree, circuit-breaker + hedged top-2)
    if let Some(redlib_budget) = leg_budget(deadline, Some(REDLIB_LEG_BUDGET)) {
        let redlib_deadline = (tokio::time::Instant::now() + redlib_budget).min(deadline);
        let ranked = probe_redlib_instances(cfg, redlib_budget, breaker).await;
        if let Some((inst_base, (status, post, comments), leg_ms)) = try_redlib_mirrors(
            &ranked,
            "redlib_post",
            redlib_deadline,
            breaker,
            &mut attempts,
            |base_url| {
                let redlib_url = build_redlib_post_url(&base_url, target);
                let client = client.clone();
                let target = target.clone();
                let cfg = cfg.clone();
                async move { fetch_redlib_post(&client, &redlib_url, &target, &cfg, limit).await }
            },
        )
        .await
        {
            attempts.push(ChannelAttempt::ok(
                "redlib_post",
                Some(inst_base.clone()),
                Some(status),
                leg_ms,
            ));
            let payload = build_post_payload(
                target,
                "redlib_post",
                Some(inst_base),
                cfg.fetch_path_label(),
                "tree",
                started.elapsed().as_millis() as u64,
                false,
                post.as_ref(),
                &comments,
                &attempts,
            );
            if !cfg.no_cache && cfg.cache_ttl > 0 {
                write_feed_cache(&cfg.cache_dir, &cache_key, &payload);
            }
            return Ok(payload);
        }
    } else if !cfg.redlib_instances.is_empty() {
        attempts.push(ChannelAttempt::failed(
            "redlib_post",
            None,
            &ChannelFailure::new(
                FailureKind::Skipped,
                None,
                "ladder deadline budget exhausted",
            ),
            0,
        ));
    }

    // Step 4: Arctic Shift comments (parallel post metadata + comments, circuit-breaker guarded)
    let arctic_key = reddit_breaker_key("arctic_shift", &cfg.arctic_shift_base);
    if breaker.is_open(&arctic_key) {
        attempts.push(ChannelAttempt::failed(
            "arctic_shift_comments",
            Some(cfg.arctic_shift_base.clone()),
            &ChannelFailure::new(
                FailureKind::Skipped,
                None,
                "circuit breaker open (recent failure/rate-limit)",
            ),
            0,
        ));
    } else {
        let t0 = Instant::now();
        match run_with_budget(
            deadline,
            Some(ARCTIC_SHIFT_LEG_BUDGET),
            fetch_arctic_shift_post_and_comments(&client, target, cfg, limit),
        )
        .await
        {
            Ok((status, post, comments)) => {
                let ms = t0.elapsed().as_millis() as u64;
                breaker.record_success(&arctic_key, ms);
                attempts.push(ChannelAttempt::ok(
                    "arctic_shift_comments",
                    Some(cfg.arctic_shift_base.clone()),
                    Some(status),
                    ms,
                ));
                let payload = build_post_payload(
                    target,
                    "arctic_shift_comments",
                    Some(cfg.arctic_shift_base.clone()),
                    cfg.fetch_path_label(),
                    "tree",
                    started.elapsed().as_millis() as u64,
                    false,
                    post.as_ref(),
                    &comments,
                    &attempts,
                );
                if !cfg.no_cache && cfg.cache_ttl > 0 {
                    write_feed_cache(&cfg.cache_dir, &cache_key, &payload);
                }
                return Ok(payload);
            }
            Err(failure) => {
                let ms = t0.elapsed().as_millis() as u64;
                if !matches!(failure.kind, FailureKind::Skipped) {
                    breaker.record_failure(
                        &arctic_key,
                        &failure.detail,
                        is_severe_reddit_failure(&failure.kind),
                    );
                }
                attempts.push(ChannelAttempt::failed(
                    "arctic_shift_comments",
                    Some(cfg.arctic_shift_base.clone()),
                    &failure,
                    ms,
                ));
            }
        }
    }

    Err(all_channels_failed_error(
        &format!("post {}", target.post_id),
        &attempts,
        started.elapsed().as_millis() as u64,
    ))
}
