use std::collections::HashSet;
use std::time::Instant;

use rustscrapling_http::HttpClient;
use serde_json::{json, Value};
use url::Url;

use super::http_and_nitter::*;
use super::parsers::*;
use super::*;
use crate::sources_common::{typed_error, SourceErrorKind};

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
    let mut terms = Vec::new();
    let mut has_operators = false;
    let mut chars = raw_query.trim().chars().peekable();

    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        if ch == '"' {
            chars.next();
            let mut phrase = String::new();
            for c in chars.by_ref() {
                if c == '"' {
                    break;
                }
                phrase.push(c);
            }
            let trimmed = phrase.trim();
            if !trimmed.is_empty() {
                terms.push(trimmed.to_owned());
            }
            continue;
        }
        let mut tok = String::new();
        while let Some(&c) = chars.peek() {
            if c.is_whitespace() {
                break;
            }
            tok.push(c);
            chars.next();
        }
        let lower = tok.to_ascii_lowercase();
        if lower == "or" || lower == "and" {
            has_operators = true;
            continue;
        }
        if tok.starts_with('-') && tok.len() > 1 {
            has_operators = true;
            continue;
        }
        if let Some((prefix, _)) = lower.split_once(':') {
            if matches!(
                prefix,
                "lang"
                    | "since"
                    | "until"
                    | "from"
                    | "to"
                    | "filter"
                    | "min_faves"
                    | "min_retweets"
                    | "site"
            ) {
                has_operators = true;
                continue;
            }
        }
        if !tok.is_empty() {
            terms.push(tok);
        }
    }

    // Build distinctive sub-queries (longest/most specific terms first, up to 3)
    let mut distinctive = terms.clone();
    distinctive.sort_by_key(|a| std::cmp::Reverse(a.chars().count()));
    let mut sub_queries = Vec::new();
    let mut seen = HashSet::new();
    for term in distinctive {
        let key = term.to_lowercase();
        if seen.insert(key) {
            sub_queries.push(term);
            if sub_queries.len() >= 3 {
                break;
            }
        }
    }

    QueryPlan {
        raw: raw_query.trim().to_owned(),
        required_terms: terms,
        has_operators,
        sub_queries,
    }
}

/// Score posts by term coverage and sort with all-terms-matched posts first,
/// then higher coverage, then native post over profile link, then recency.
pub fn rank_search_posts(posts: &mut [XPost], required_terms: &[String]) -> bool {
    let lowered_terms: Vec<String> = required_terms
        .iter()
        .map(|t| t.to_lowercase())
        .filter(|t| !t.is_empty())
        .collect();

    for post in posts.iter_mut() {
        let haystack = format!(
            "{} {} {} {}",
            post.text,
            post.author_handle.as_deref().unwrap_or(""),
            post.author_name.as_deref().unwrap_or(""),
            post.url
        )
        .to_lowercase();

        if lowered_terms.is_empty() {
            post.all_terms_matched = Some(true);
            post.term_coverage = Some(1.0);
            post.matched_terms.clear();
            continue;
        }

        let mut matched = Vec::new();
        for (orig, low) in required_terms.iter().zip(lowered_terms.iter()) {
            if haystack.contains(low.as_str()) {
                matched.push(orig.clone());
            }
        }
        let cov = matched.len() as f64 / lowered_terms.len() as f64;
        let all = matched.len() == lowered_terms.len();
        post.all_terms_matched = Some(all);
        post.term_coverage = Some((cov * 1000.0).round() / 1000.0);
        post.matched_terms = matched;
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
// Capability 1: `read` (FxEmbed v2 -> FxEmbed v1 -> Syndication)
// ---------------------------------------------------------------------------

pub(super) async fn run_read(cfg: &XConfig, target_raw: &str) -> Result<Value, String> {
    let total_start = Instant::now();
    let target = parse_status_target(target_raw)?;
    let client = build_http_client(cfg.timeout, cfg.direct, cfg.max_body_bytes)?;
    let mut attempts = Vec::new();

    // 1. FxEmbed v2 status: GET /2/status/<id>
    let v2_url = format!("{}/2/status/{}", cfg.fx_base_url, target.id);
    let step = Instant::now();
    match fetch_checked(&client, &v2_url, "application/json", cfg.max_body_bytes).await {
        Ok((resp, body)) => match serde_json::from_str::<Value>(&body) {
            Ok(json_val) => {
                let tweet_val = json_val
                    .get("tweet")
                    .or_else(|| json_val.get("data").and_then(|d| d.get("tweet")))
                    .unwrap_or(&json_val);
                if let Some(mut post) = parse_fx_tweet(tweet_val, "fxembed_v2") {
                    attempts.push(ChannelAttempt {
                        channel: "fxembed_v2".to_owned(),
                        target: v2_url,
                        status: Some(resp.status),
                        outcome: "ok".to_owned(),
                        error_kind: None,
                        elapsed_ms: step.elapsed().as_millis() as u64,
                        detail: None,
                    });
                    let escaped = sanitize_post(&mut post, cfg.wrap_untrusted);
                    let freshness = compute_freshness(std::slice::from_ref(&post));
                    return Ok(json!({
                        "schema_version": 1,
                        "command": "x.read",
                        "channel": "fxembed_v2",
                        "elapsed_ms": total_start.elapsed().as_millis() as u64,
                        "freshness": freshness,
                        "untrusted_wrapped": cfg.wrap_untrusted,
                        "untrusted_markers_escaped": escaped,
                        "post": post.to_json(),
                        "attempts": attempts_to_json(&attempts),
                    }));
                }
                attempts.push(ChannelAttempt {
                    channel: "fxembed_v2".to_owned(),
                    target: v2_url,
                    status: Some(resp.status),
                    outcome: "failed".to_owned(),
                    error_kind: Some(ChannelFailureKind::Empty.as_str().to_owned()),
                    elapsed_ms: step.elapsed().as_millis() as u64,
                    detail: Some("response JSON missing tweet payload".to_owned()),
                });
            }
            Err(e) => {
                attempts.push(ChannelAttempt {
                    channel: "fxembed_v2".to_owned(),
                    target: v2_url,
                    status: Some(resp.status),
                    outcome: "failed".to_owned(),
                    error_kind: Some(ChannelFailureKind::Transport.as_str().to_owned()),
                    elapsed_ms: step.elapsed().as_millis() as u64,
                    detail: Some(format!("invalid JSON: {e}")),
                });
            }
        },
        Err(fail) => {
            attempts.push(ChannelAttempt {
                channel: "fxembed_v2".to_owned(),
                target: v2_url,
                status: fail.status,
                outcome: "failed".to_owned(),
                error_kind: Some(fail.kind.as_str().to_owned()),
                elapsed_ms: step.elapsed().as_millis() as u64,
                detail: Some(fail.detail),
            });
        }
    }

    // 2. FxEmbed v1 status: GET /<handle_or_i>/status/<id>
    let handle_seg = target.handle.as_deref().unwrap_or("i");
    let v1_url = format!("{}/{handle_seg}/status/{}", cfg.fx_base_url, target.id);
    let step = Instant::now();
    match fetch_checked(&client, &v1_url, "application/json", cfg.max_body_bytes).await {
        Ok((resp, body)) => match serde_json::from_str::<Value>(&body) {
            Ok(json_val) => {
                let tweet_val = json_val.get("tweet").unwrap_or(&json_val);
                if let Some(mut post) = parse_fx_tweet(tweet_val, "fxembed_v1") {
                    attempts.push(ChannelAttempt {
                        channel: "fxembed_v1".to_owned(),
                        target: v1_url,
                        status: Some(resp.status),
                        outcome: "ok".to_owned(),
                        error_kind: None,
                        elapsed_ms: step.elapsed().as_millis() as u64,
                        detail: None,
                    });
                    let escaped = sanitize_post(&mut post, cfg.wrap_untrusted);
                    let freshness = compute_freshness(std::slice::from_ref(&post));
                    return Ok(json!({
                        "schema_version": 1,
                        "command": "x.read",
                        "channel": "fxembed_v1",
                        "elapsed_ms": total_start.elapsed().as_millis() as u64,
                        "freshness": freshness,
                        "untrusted_wrapped": cfg.wrap_untrusted,
                        "untrusted_markers_escaped": escaped,
                        "post": post.to_json(),
                        "attempts": attempts_to_json(&attempts),
                    }));
                }
                attempts.push(ChannelAttempt {
                    channel: "fxembed_v1".to_owned(),
                    target: v1_url,
                    status: Some(resp.status),
                    outcome: "failed".to_owned(),
                    error_kind: Some(ChannelFailureKind::Empty.as_str().to_owned()),
                    elapsed_ms: step.elapsed().as_millis() as u64,
                    detail: Some("response JSON missing tweet payload".to_owned()),
                });
            }
            Err(e) => {
                attempts.push(ChannelAttempt {
                    channel: "fxembed_v1".to_owned(),
                    target: v1_url,
                    status: Some(resp.status),
                    outcome: "failed".to_owned(),
                    error_kind: Some(ChannelFailureKind::Transport.as_str().to_owned()),
                    elapsed_ms: step.elapsed().as_millis() as u64,
                    detail: Some(format!("invalid JSON: {e}")),
                });
            }
        },
        Err(fail) => {
            attempts.push(ChannelAttempt {
                channel: "fxembed_v1".to_owned(),
                target: v1_url,
                status: fail.status,
                outcome: "failed".to_owned(),
                error_kind: Some(fail.kind.as_str().to_owned()),
                elapsed_ms: step.elapsed().as_millis() as u64,
                detail: Some(fail.detail),
            });
        }
    }

    // 3. Syndication: GET cdn.syndication.twimg.com/tweet-result?id=<id>&token=<tok>
    let tok = syndication_token(&target.id);
    let syn_url = format!("{}?id={}&token={tok}", cfg.syndication_url, target.id);
    let step = Instant::now();
    match fetch_checked(&client, &syn_url, "application/json", cfg.max_body_bytes).await {
        Ok((resp, body)) => match serde_json::from_str::<Value>(&body) {
            Ok(json_val) => {
                if let Some(mut post) = parse_fx_tweet(&json_val, "syndication") {
                    attempts.push(ChannelAttempt {
                        channel: "syndication".to_owned(),
                        target: syn_url,
                        status: Some(resp.status),
                        outcome: "ok".to_owned(),
                        error_kind: None,
                        elapsed_ms: step.elapsed().as_millis() as u64,
                        detail: None,
                    });
                    let escaped = sanitize_post(&mut post, cfg.wrap_untrusted);
                    let freshness = compute_freshness(std::slice::from_ref(&post));
                    return Ok(json!({
                        "schema_version": 1,
                        "command": "x.read",
                        "channel": "syndication",
                        "elapsed_ms": total_start.elapsed().as_millis() as u64,
                        "freshness": freshness,
                        "untrusted_wrapped": cfg.wrap_untrusted,
                        "untrusted_markers_escaped": escaped,
                        "post": post.to_json(),
                        "attempts": attempts_to_json(&attempts),
                    }));
                }
                attempts.push(ChannelAttempt {
                    channel: "syndication".to_owned(),
                    target: syn_url,
                    status: Some(resp.status),
                    outcome: "failed".to_owned(),
                    error_kind: Some(ChannelFailureKind::Empty.as_str().to_owned()),
                    elapsed_ms: step.elapsed().as_millis() as u64,
                    detail: Some("syndication response missing tweet fields".to_owned()),
                });
            }
            Err(e) => {
                attempts.push(ChannelAttempt {
                    channel: "syndication".to_owned(),
                    target: syn_url,
                    status: Some(resp.status),
                    outcome: "failed".to_owned(),
                    error_kind: Some(ChannelFailureKind::Transport.as_str().to_owned()),
                    elapsed_ms: step.elapsed().as_millis() as u64,
                    detail: Some(format!("invalid JSON: {e}")),
                });
            }
        },
        Err(fail) => {
            attempts.push(ChannelAttempt {
                channel: "syndication".to_owned(),
                target: syn_url,
                status: fail.status,
                outcome: "failed".to_owned(),
                error_kind: Some(fail.kind.as_str().to_owned()),
                elapsed_ms: step.elapsed().as_millis() as u64,
                detail: Some(fail.detail),
            });
        }
    }

    let kind = pick_aggregate_error_kind(&attempts);
    Err(typed_ladder_error(
        kind,
        format!("all X read channels failed for status {}", target.id),
        "Inspect `attempts` for per-channel reasons (bot_wall, rate_limited, 404, or transport)",
        total_start.elapsed().as_millis() as u64,
        &attempts,
    ))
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
// Capability 3: `profile` (FxEmbed v2 profile statuses [1 retry] -> Nitter)
// ---------------------------------------------------------------------------

pub(super) async fn run_profile(
    cfg: &XConfig,
    handle_raw: &str,
    count: usize,
    with_replies: bool,
) -> Result<Value, String> {
    let total_start = Instant::now();
    let handle = parse_handle(handle_raw)?;
    let count = count.max(1);
    let client = build_http_client(cfg.timeout, cfg.direct, cfg.max_body_bytes)?;
    let mut attempts = Vec::new();

    // 1. FxEmbed v2 profile statuses (1 retry on failure, as it intermittently returns 404/500)
    let with_replies_flag = if with_replies { "1" } else { "0" };
    let fx_url = format!(
        "{}/2/profile/{handle}/statuses?count={count}&with_replies={with_replies_flag}",
        cfg.fx_base_url
    );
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
                    let mut posts: Vec<XPost> = arr
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(|v| parse_fx_tweet(v, "fxembed_v2_profile"))
                                .take(count)
                                .collect()
                        })
                        .unwrap_or_default();

                    if !posts.is_empty() {
                        attempts.push(ChannelAttempt {
                            channel: "fxembed_v2_profile".to_owned(),
                            target: fx_url,
                            status: Some(resp.status),
                            outcome: "ok".to_owned(),
                            error_kind: None,
                            elapsed_ms: step.elapsed().as_millis() as u64,
                            detail: if attempt_idx == 1 {
                                Some("succeeded on retry".to_owned())
                            } else {
                                None
                            },
                        });
                        let freshness = compute_freshness(&posts);
                        let mut escaped = 0usize;
                        for p in &mut posts {
                            escaped += sanitize_post(p, cfg.wrap_untrusted);
                        }
                        return Ok(json!({
                            "schema_version": 1,
                            "command": "x.profile",
                            "handle": handle,
                            "channel": "fxembed_v2_profile",
                            "elapsed_ms": total_start.elapsed().as_millis() as u64,
                            "freshness": freshness,
                            "untrusted_wrapped": cfg.wrap_untrusted,
                            "untrusted_markers_escaped": escaped,
                            "post_count": posts.len(),
                            "posts": posts_to_json(&posts),
                            "attempts": attempts_to_json(&attempts),
                        }));
                    }

                    attempts.push(ChannelAttempt {
                        channel: "fxembed_v2_profile".to_owned(),
                        target: fx_url.clone(),
                        status: Some(resp.status),
                        outcome: "failed".to_owned(),
                        error_kind: Some(ChannelFailureKind::Empty.as_str().to_owned()),
                        elapsed_ms: step.elapsed().as_millis() as u64,
                        detail: Some("profile statuses array empty".to_owned()),
                    });
                    // Empty valid response does not need retry; fall through to Nitter
                    break;
                }
                Err(e) => {
                    attempts.push(ChannelAttempt {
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
                attempts.push(ChannelAttempt {
                    channel: "fxembed_v2_profile".to_owned(),
                    target: fx_url.clone(),
                    status: fail.status,
                    outcome: "failed".to_owned(),
                    error_kind: Some(fail.kind.as_str().to_owned()),
                    elapsed_ms: step.elapsed().as_millis() as u64,
                    detail: Some(fail.detail),
                });
                if fail.kind == ChannelFailureKind::RedirectBlocked {
                    break;
                }
            }
        }
    }

    // 2. Fallback: Nitter /<handle> using health-ordered instance rotation
    let instances = select_ordered_nitter_instances(cfg).await;
    for inst in instances {
        let nitter_url = format!("{}/{handle}", inst.trim_end_matches('/'));
        let step = Instant::now();
        match fetch_checked(
            &client,
            &nitter_url,
            "text/html,application/xhtml+xml,*/*;q=0.8",
            cfg.max_body_bytes,
        )
        .await
        {
            Ok((resp, body)) => {
                let mut posts = parse_nitter_timeline_html(&body, &inst);
                posts.truncate(count);
                if !posts.is_empty() {
                    attempts.push(ChannelAttempt {
                        channel: "nitter_profile".to_owned(),
                        target: nitter_url,
                        status: Some(resp.status),
                        outcome: "ok".to_owned(),
                        error_kind: None,
                        elapsed_ms: step.elapsed().as_millis() as u64,
                        detail: None,
                    });
                    let freshness = compute_freshness(&posts);
                    let mut escaped = 0usize;
                    for p in &mut posts {
                        escaped += sanitize_post(p, cfg.wrap_untrusted);
                    }
                    return Ok(json!({
                        "schema_version": 1,
                        "command": "x.profile",
                        "handle": handle,
                        "channel": "nitter_profile",
                        "instance": inst,
                        "elapsed_ms": total_start.elapsed().as_millis() as u64,
                        "freshness": freshness,
                        "untrusted_wrapped": cfg.wrap_untrusted,
                        "untrusted_markers_escaped": escaped,
                        "post_count": posts.len(),
                        "posts": posts_to_json(&posts),
                        "attempts": attempts_to_json(&attempts),
                    }));
                }
                attempts.push(ChannelAttempt {
                    channel: "nitter_profile".to_owned(),
                    target: nitter_url,
                    status: Some(resp.status),
                    outcome: "empty".to_owned(),
                    error_kind: Some(ChannelFailureKind::Empty.as_str().to_owned()),
                    elapsed_ms: step.elapsed().as_millis() as u64,
                    detail: Some("0 timeline items parsed".to_owned()),
                });
            }
            Err(fail) => {
                demote_nitter_instance(
                    &cfg.cache_path,
                    &inst,
                    &format!("{}: {}", fail.kind.as_str(), fail.detail),
                );
                attempts.push(ChannelAttempt {
                    channel: "nitter_profile".to_owned(),
                    target: nitter_url,
                    status: fail.status,
                    outcome: "failed".to_owned(),
                    error_kind: Some(fail.kind.as_str().to_owned()),
                    elapsed_ms: step.elapsed().as_millis() as u64,
                    detail: Some(fail.detail),
                });
            }
        }
    }

    let kind = pick_aggregate_error_kind(&attempts);
    Err(typed_ladder_error(
        kind,
        format!("all X profile channels failed for @{handle}"),
        "Inspect `attempts` for per-channel failure details",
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

pub(super) async fn run_nitter_search_leg(
    cfg: &XConfig,
    plan: &QueryPlan,
    allow_decompose: bool,
) -> SearchLegOutcome {
    let mut attempts = Vec::new();
    let client = match build_http_client(cfg.timeout, cfg.direct, cfg.max_body_bytes) {
        Ok(c) => c,
        Err(e) => {
            attempts.push(ChannelAttempt {
                channel: "nitter_search".to_owned(),
                target: "nitter".to_owned(),
                status: None,
                outcome: "failed".to_owned(),
                error_kind: Some(ChannelFailureKind::Transport.as_str().to_owned()),
                elapsed_ms: 0,
                detail: Some(e),
            });
            return SearchLegOutcome {
                posts: Vec::new(),
                succeeded: false,
                instance: None,
                query_decomposed: false,
                sub_queries_used: Vec::new(),
                attempts,
            };
        }
    };

    let instances = select_ordered_nitter_instances(cfg).await;
    let mut working_instance: Option<String> = None;
    let mut posts = Vec::new();
    let mut any_valid_response = false;

    for inst in &instances {
        let (res, attempt) = query_nitter_once(&client, inst, &plan.raw, cfg.max_body_bytes).await;
        attempts.push(attempt);
        match res {
            Ok(found) => {
                any_valid_response = true;
                working_instance = Some(inst.clone());
                if !found.is_empty() {
                    posts = found;
                    break;
                }
                // Valid 0-result response from a healthy instance: stop rotating instances
                // for the full query and proceed to optional query decomposition.
                break;
            }
            Err(fail) => {
                demote_nitter_instance(
                    &cfg.cache_path,
                    inst,
                    &format!("{}: {}", fail.kind.as_str(), fail.detail),
                );
            }
        }
    }

    // Query decomposition: if the full query yielded 0 results on a working Nitter
    // instance AND the query has multiple terms or operators, decompose into
    // distinctive sub-queries and merge results.
    let mut query_decomposed = false;
    let mut sub_queries_used = Vec::new();
    if posts.is_empty()
        && allow_decompose
        && (plan.required_terms.len() > 1 || plan.has_operators)
        && !plan.sub_queries.is_empty()
    {
        if let Some(inst) = working_instance.clone() {
            let mut seen = HashSet::new();
            for sub in &plan.sub_queries {
                let (res, attempt) =
                    query_nitter_once(&client, &inst, sub, cfg.max_body_bytes).await;
                attempts.push(attempt);
                if let Ok(found) = res {
                    query_decomposed = true;
                    sub_queries_used.push(sub.clone());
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

pub(super) async fn run_local_site_x_leg(
    cfg: &XConfig,
    provider_url: &str,
    query: &str,
    limit: usize,
) -> SearchLegOutcome {
    let mut attempts = Vec::new();
    let client = match build_http_client(cfg.timeout, cfg.direct, cfg.max_body_bytes) {
        Ok(c) => c,
        Err(e) => {
            attempts.push(ChannelAttempt {
                channel: "local_search_site_x".to_owned(),
                target: provider_url.to_owned(),
                status: None,
                outcome: "failed".to_owned(),
                error_kind: Some(ChannelFailureKind::Transport.as_str().to_owned()),
                elapsed_ms: 0,
                detail: Some(e),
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

    let site_query = if query.to_ascii_lowercase().contains("site:x.com") {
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

    match fetch_checked(&client, &full_url, "application/json", cfg.max_body_bytes).await {
        Ok((resp, body)) => match serde_json::from_str::<Value>(&body) {
            Ok(json_val) => {
                let mut posts = Vec::new();
                if let Some(arr) = json_val.get("results").and_then(Value::as_array) {
                    for item in arr.iter().take(limit.saturating_mul(2)) {
                        let Some(raw_url) = item.get("url").and_then(Value::as_str) else {
                            continue;
                        };
                        let lower_u = raw_url.to_ascii_lowercase();
                        if !lower_u.contains("x.com/") && !lower_u.contains("twitter.com/") {
                            continue;
                        }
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

                        let (id, author_handle, kind) = match parse_status_target(raw_url) {
                            Ok(st) => (st.id, st.handle, "post".to_owned()),
                            Err(_) => {
                                let h = parse_handle(raw_url).ok();
                                (raw_url.to_owned(), h, "profile".to_owned())
                            }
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

                        posts.push(XPost {
                            id,
                            url: raw_url.to_owned(),
                            author_handle,
                            author_name: None,
                            text,
                            created_at,
                            created_epoch,
                            source_channel: Some("local_search_site_x".to_owned()),
                            kind: Some(kind),
                            ..Default::default()
                        });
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

pub(super) async fn run_fxembed_search_fallback(
    cfg: &XConfig,
    query: &str,
    limit: usize,
) -> (Result<Vec<XPost>, ChannelFailure>, ChannelAttempt) {
    let client = match build_http_client(cfg.timeout, cfg.direct, cfg.max_body_bytes) {
        Ok(c) => c,
        Err(e) => {
            let fail = ChannelFailure::new(ChannelFailureKind::Transport, None, e);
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

    match fetch_checked(&client, &full_url, "application/json", cfg.max_body_bytes).await {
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
    limit: usize,
    provider_url_arg: Option<&str>,
    no_local_search: bool,
    no_decompose: bool,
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
    let limit = limit.max(1);
    let plan = build_query_plan(trimmed_query);

    let local_provider = if no_local_search {
        None
    } else {
        provider_url_arg
            .map(str::to_owned)
            .or_else(|| env_non_empty("RUSTXNG_ENDPOINT"))
            .or_else(|| env_non_empty("RUSTSCRAPLING_SEARCH_PROVIDER_URL"))
    };

    // Execute Nitter rotation || local site:x.com search in parallel
    let (nitter_leg, local_leg) = match &local_provider {
        Some(provider) => {
            let (n, l) = tokio::join!(
                run_nitter_search_leg(cfg, &plan, !no_decompose),
                run_local_site_x_leg(cfg, provider, trimmed_query, limit)
            );
            (n, Some(l))
        }
        None => (run_nitter_search_leg(cfg, &plan, !no_decompose).await, None),
    };

    let mut attempts = nitter_leg.attempts;
    let mut merged: Vec<XPost> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();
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

    let mut channel_name = match (used_nitter, used_local) {
        (true, true) => "nitter+local_search".to_owned(),
        (true, false) => "nitter_search".to_owned(),
        (false, true) => "local_search_site_x".to_owned(),
        (false, false) => String::new(),
    };

    let mut any_leg_succeeded = nitter_leg.succeeded || local_succeeded;

    // Fallback to FxEmbed v2 search when neither parallel leg returned posts
    if merged.is_empty() {
        let (fx_res, fx_attempt) = run_fxembed_search_fallback(cfg, trimmed_query, limit).await;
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

    if merged.is_empty() && !cfg.allow_empty {
        return Err(typed_ladder_error(
            SourceErrorKind::Empty.as_str(),
            format!("X search returned 0 results for query '{trimmed_query}'"),
            "Broaden your query, configure --nitter-instances / RUSTXNG_ENDPOINT, or pass --allow-empty",
            total_start.elapsed().as_millis() as u64,
            &attempts,
        ));
    }

    if channel_name.is_empty() {
        channel_name = if nitter_leg.succeeded {
            "nitter_search".to_owned()
        } else if local_succeeded {
            "local_search_site_x".to_owned()
        } else {
            "fxembed_v2_search".to_owned()
        };
    }

    let all_terms_matched = rank_search_posts(&mut merged, &plan.required_terms);
    merged.truncate(limit);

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
        "query_decomposed": nitter_leg.query_decomposed,
        "sub_queries": nitter_leg.sub_queries_used,
        "untrusted_wrapped": cfg.wrap_untrusted,
        "untrusted_markers_escaped": escaped,
        "result_count": merged.len(),
        "results": posts_to_json(&merged),
        "attempts": attempts_to_json(&attempts),
    }))
}

pub(super) fn pick_aggregate_error_kind(attempts: &[ChannelAttempt]) -> &'static str {
    let mut saw_bot_wall = false;
    let mut saw_rate_limited = false;
    let mut saw_forbidden = false;
    let mut saw_not_found = false;
    let mut saw_transport = false;
    let mut saw_empty = false;

    for a in attempts {
        match a.error_kind.as_deref() {
            Some("bot_wall") | Some("redirect_blocked") => saw_bot_wall = true,
            Some("rate_limited") => saw_rate_limited = true,
            Some("forbidden") => saw_forbidden = true,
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
