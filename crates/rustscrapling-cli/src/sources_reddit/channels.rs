use std::time::Instant;

use serde_json::Value;

use super::fetchers::*;
use super::http_and_health::*;
use super::render_and_cache::*;
use super::*;

// ---------------------------------------------------------------------------
// Capability 1: Subreddit listing (hot / new / top)
// Ladder: reddit_rss -> reddit_old_json -> redlib (health-probed rotation) -> arctic_shift -> site_search
// ---------------------------------------------------------------------------

pub(super) async fn run_subreddit(
    cfg: &ResolvedConfig,
    subreddit: &str,
    sort: SubredditSort,
    time: Option<TimeFilter>,
    limit: usize,
    started: Instant,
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

    // Step 1: Reddit .rss feed
    let rss_url = build_subreddit_rss_url(&cfg.rss_base, subreddit, sort, time, limit);
    let step_start = Instant::now();
    match run_with_budget(
        deadline,
        Some(PRIMARY_LEG_BUDGET),
        fetch_reddit_rss_posts(&client, &rss_url, cfg, limit),
    )
    .await
    {
        Ok((status, posts)) => {
            attempts.push(ChannelAttempt::ok(
                "reddit_rss",
                Some(cfg.rss_base.clone()),
                Some(status),
                step_start.elapsed().as_millis() as u64,
            ));
            let payload = build_listing_payload(
                "reddit subreddit",
                request_meta,
                "reddit_rss",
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
            attempts.push(ChannelAttempt::failed(
                "reddit_rss",
                Some(cfg.rss_base.clone()),
                &failure,
                step_start.elapsed().as_millis() as u64,
            ));
        }
    }

    // Step 2: old.reddit.com/*.json with compliant descriptive User-Agent
    let json_url = build_subreddit_json_url(&cfg.old_json_base, subreddit, sort, time, limit);
    let step_start = Instant::now();
    match run_with_budget(
        deadline,
        Some(PRIMARY_LEG_BUDGET),
        fetch_reddit_json_posts(&client, &json_url, cfg, limit),
    )
    .await
    {
        Ok((status, posts)) => {
            attempts.push(ChannelAttempt::ok(
                "reddit_old_json",
                Some(cfg.old_json_base.clone()),
                Some(status),
                step_start.elapsed().as_millis() as u64,
            ));
            let payload = build_listing_payload(
                "reddit subreddit",
                request_meta,
                "reddit_old_json",
                Some(cfg.old_json_base.clone()),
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
                "reddit_old_json",
                Some(cfg.old_json_base.clone()),
                &failure,
                step_start.elapsed().as_millis() as u64,
            ));
        }
    }

    // Step 3: Redlib public instance rotation (health-probed, bounded by REDLIB_LEG_BUDGET)
    if let Some(redlib_budget) = leg_budget(deadline, Some(REDLIB_LEG_BUDGET)) {
        let redlib_deadline = (tokio::time::Instant::now() + redlib_budget).min(deadline);
        let ranked = probe_redlib_instances(cfg, redlib_budget).await;
        for inst in &ranked {
            if !inst.healthy {
                attempts.push(ChannelAttempt::failed(
                    "redlib",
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
                continue;
            }
            let redlib_url = build_redlib_subreddit_url(&inst.base_url, subreddit, sort, time);
            let t0 = Instant::now();
            match run_with_budget(
                redlib_deadline,
                None,
                fetch_redlib_posts(&client, &redlib_url, &inst.base_url, cfg, limit),
            )
            .await
            {
                Ok((status, posts)) => {
                    attempts.push(ChannelAttempt::ok(
                        "redlib",
                        Some(inst.base_url.clone()),
                        Some(status),
                        t0.elapsed().as_millis() as u64,
                    ));
                    let payload = build_listing_payload(
                        "reddit subreddit",
                        request_meta,
                        "redlib",
                        Some(inst.base_url.clone()),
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
                    let exhausted = matches!(failure.kind, FailureKind::Skipped);
                    attempts.push(ChannelAttempt::failed(
                        "redlib",
                        Some(inst.base_url.clone()),
                        &failure,
                        t0.elapsed().as_millis() as u64,
                    ));
                    if exhausted {
                        break;
                    }
                }
            }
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

    // Step 4: Arctic Shift subreddit archive API (reliable from VPS/datacenter IPs)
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
            attempts.push(ChannelAttempt::ok(
                "arctic_shift",
                Some(cfg.arctic_shift_base.clone()),
                Some(status),
                t0.elapsed().as_millis() as u64,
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
            attempts.push(ChannelAttempt::failed(
                "arctic_shift",
                Some(cfg.arctic_shift_base.clone()),
                &failure,
                t0.elapsed().as_millis() as u64,
            ));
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
// Ladder: reddit_search_rss (no retry on 429) -> reddit_search_old_json -> redlib_search -> arctic_shift (if subreddit) -> site_search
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

    // Step 1: Reddit search.rss (429 immediately demotes without retry)
    let search_rss_url =
        build_reddit_search_rss_url(&cfg.rss_base, query, subreddit, sort, time, limit);
    let t0 = Instant::now();
    match run_with_budget(
        deadline,
        Some(PRIMARY_LEG_BUDGET),
        fetch_reddit_rss_posts(&client, &search_rss_url, cfg, limit),
    )
    .await
    {
        Ok((status, posts)) => {
            attempts.push(ChannelAttempt::ok(
                "reddit_search_rss",
                Some(cfg.rss_base.clone()),
                Some(status),
                t0.elapsed().as_millis() as u64,
            ));
            let payload = build_listing_payload(
                "reddit search",
                request_meta,
                "reddit_search_rss",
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
            attempts.push(ChannelAttempt::failed(
                "reddit_search_rss",
                Some(cfg.rss_base.clone()),
                &failure,
                t0.elapsed().as_millis() as u64,
            ));
        }
    }

    // Step 2: old.reddit.com search.json with compliant descriptive User-Agent
    let search_json_url =
        build_reddit_search_json_url(&cfg.old_json_base, query, subreddit, sort, time, limit);
    let t0 = Instant::now();
    match run_with_budget(
        deadline,
        Some(PRIMARY_LEG_BUDGET),
        fetch_reddit_json_posts(&client, &search_json_url, cfg, limit),
    )
    .await
    {
        Ok((status, posts)) => {
            attempts.push(ChannelAttempt::ok(
                "reddit_search_old_json",
                Some(cfg.old_json_base.clone()),
                Some(status),
                t0.elapsed().as_millis() as u64,
            ));
            let payload = build_listing_payload(
                "reddit search",
                request_meta,
                "reddit_search_old_json",
                Some(cfg.old_json_base.clone()),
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
                "reddit_search_old_json",
                Some(cfg.old_json_base.clone()),
                &failure,
                t0.elapsed().as_millis() as u64,
            ));
        }
    }

    // Step 3: Redlib search rotation (bounded by REDLIB_LEG_BUDGET)
    if let Some(redlib_budget) = leg_budget(deadline, Some(REDLIB_LEG_BUDGET)) {
        let redlib_deadline = (tokio::time::Instant::now() + redlib_budget).min(deadline);
        let ranked = probe_redlib_instances(cfg, redlib_budget).await;
        for inst in &ranked {
            if !inst.healthy {
                attempts.push(ChannelAttempt::failed(
                    "redlib_search",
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
                continue;
            }
            let redlib_url = build_redlib_search_url(&inst.base_url, query, subreddit, sort, time);
            let t0 = Instant::now();
            match run_with_budget(
                redlib_deadline,
                None,
                fetch_redlib_posts(&client, &redlib_url, &inst.base_url, cfg, limit),
            )
            .await
            {
                Ok((status, posts)) => {
                    attempts.push(ChannelAttempt::ok(
                        "redlib_search",
                        Some(inst.base_url.clone()),
                        Some(status),
                        t0.elapsed().as_millis() as u64,
                    ));
                    let payload = build_listing_payload(
                        "reddit search",
                        request_meta,
                        "redlib_search",
                        Some(inst.base_url.clone()),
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
                    let exhausted = matches!(failure.kind, FailureKind::Skipped);
                    attempts.push(ChannelAttempt::failed(
                        "redlib_search",
                        Some(inst.base_url.clone()),
                        &failure,
                        t0.elapsed().as_millis() as u64,
                    ));
                    if exhausted {
                        break;
                    }
                }
            }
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
        let arctic_url = build_arctic_shift_posts_url(&cfg.arctic_shift_base, sub, query, limit);
        let t0 = Instant::now();
        match run_with_budget(
            deadline,
            Some(ARCTIC_SHIFT_LEG_BUDGET),
            fetch_arctic_shift_posts(&client, &arctic_url, cfg, limit),
        )
        .await
        {
            Ok((status, posts)) => {
                attempts.push(ChannelAttempt::ok(
                    "arctic_shift",
                    Some(cfg.arctic_shift_base.clone()),
                    Some(status),
                    t0.elapsed().as_millis() as u64,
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
                attempts.push(ChannelAttempt::failed(
                    "arctic_shift",
                    Some(cfg.arctic_shift_base.clone()),
                    &failure,
                    t0.elapsed().as_millis() as u64,
                ));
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
// Ladder: reddit_comments_rss (flat) -> reddit_comments_old_json (tree) -> redlib_post (tree) -> arctic_shift_comments
// ---------------------------------------------------------------------------

pub(super) async fn run_post(
    cfg: &ResolvedConfig,
    target: &PostTarget,
    limit: usize,
    started: Instant,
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

    // Step 1: Comments .rss (flat)
    let rss_url = build_comments_rss_url(&cfg.rss_base, target, limit);
    let t0 = Instant::now();
    match run_with_budget(
        deadline,
        Some(PRIMARY_LEG_BUDGET),
        fetch_reddit_comments_rss(&client, &rss_url, target, cfg, limit),
    )
    .await
    {
        Ok((status, post, comments)) => {
            attempts.push(ChannelAttempt::ok(
                "reddit_comments_rss",
                Some(cfg.rss_base.clone()),
                Some(status),
                t0.elapsed().as_millis() as u64,
            ));
            let payload = build_post_payload(
                target,
                "reddit_comments_rss",
                Some(cfg.rss_base.clone()),
                cfg.fetch_path_label(),
                "flat",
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
            attempts.push(ChannelAttempt::failed(
                "reddit_comments_rss",
                Some(cfg.rss_base.clone()),
                &failure,
                t0.elapsed().as_millis() as u64,
            ));
        }
    }

    // Step 2: old.reddit.com comments .json (tree)
    let json_url = build_comments_json_url(&cfg.old_json_base, target, limit);
    let t0 = Instant::now();
    match run_with_budget(
        deadline,
        Some(PRIMARY_LEG_BUDGET),
        fetch_reddit_comments_json(&client, &json_url, target, cfg, limit),
    )
    .await
    {
        Ok((status, post, comments)) => {
            attempts.push(ChannelAttempt::ok(
                "reddit_comments_old_json",
                Some(cfg.old_json_base.clone()),
                Some(status),
                t0.elapsed().as_millis() as u64,
            ));
            let payload = build_post_payload(
                target,
                "reddit_comments_old_json",
                Some(cfg.old_json_base.clone()),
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
            attempts.push(ChannelAttempt::failed(
                "reddit_comments_old_json",
                Some(cfg.old_json_base.clone()),
                &failure,
                t0.elapsed().as_millis() as u64,
            ));
        }
    }

    // Step 3: Redlib post page (comment tree, bounded by REDLIB_LEG_BUDGET)
    if let Some(redlib_budget) = leg_budget(deadline, Some(REDLIB_LEG_BUDGET)) {
        let redlib_deadline = (tokio::time::Instant::now() + redlib_budget).min(deadline);
        let ranked = probe_redlib_instances(cfg, redlib_budget).await;
        for inst in &ranked {
            if !inst.healthy {
                attempts.push(ChannelAttempt::failed(
                    "redlib_post",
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
                continue;
            }
            let redlib_url = build_redlib_post_url(&inst.base_url, target);
            let t0 = Instant::now();
            match run_with_budget(
                redlib_deadline,
                None,
                fetch_redlib_post(&client, &redlib_url, target, cfg, limit),
            )
            .await
            {
                Ok((status, post, comments)) => {
                    attempts.push(ChannelAttempt::ok(
                        "redlib_post",
                        Some(inst.base_url.clone()),
                        Some(status),
                        t0.elapsed().as_millis() as u64,
                    ));
                    let payload = build_post_payload(
                        target,
                        "redlib_post",
                        Some(inst.base_url.clone()),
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
                    let exhausted = matches!(failure.kind, FailureKind::Skipped);
                    attempts.push(ChannelAttempt::failed(
                        "redlib_post",
                        Some(inst.base_url.clone()),
                        &failure,
                        t0.elapsed().as_millis() as u64,
                    ));
                    if exhausted {
                        break;
                    }
                }
            }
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

    // Step 4: Arctic Shift comments (parallel post metadata + comments, bounded by ARCTIC_SHIFT_LEG_BUDGET)
    let t0 = Instant::now();
    match run_with_budget(
        deadline,
        Some(ARCTIC_SHIFT_LEG_BUDGET),
        fetch_arctic_shift_post_and_comments(&client, target, cfg, limit),
    )
    .await
    {
        Ok((status, post, comments)) => {
            attempts.push(ChannelAttempt::ok(
                "arctic_shift_comments",
                Some(cfg.arctic_shift_base.clone()),
                Some(status),
                t0.elapsed().as_millis() as u64,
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
            attempts.push(ChannelAttempt::failed(
                "arctic_shift_comments",
                Some(cfg.arctic_shift_base.clone()),
                &failure,
                t0.elapsed().as_millis() as u64,
            ));
        }
    }

    Err(all_channels_failed_error(
        &format!("post {}", target.post_id),
        &attempts,
        started.elapsed().as_millis() as u64,
    ))
}
