use rustscrapling_http::HttpClient;
use url::Url;

use super::http_and_health::{fetch_checked, fetch_checked_with_ua, is_reddit_block_text};
use super::parsers::*;
use super::render_and_cache::{
    extract_permalink_from_url, extract_post_id_from_url, extract_subreddit_from_url,
};
use super::*;
use crate::research::{
    search_builtin_engines, BuiltinEngineSpec, SearchAttemptOutcome, SearchEngineChoice,
};

// ---------------------------------------------------------------------------
// Channel Fetchers & Parsers
// ---------------------------------------------------------------------------

pub(super) fn build_subreddit_rss_url(
    base: &str,
    subreddit: &str,
    sort: SubredditSort,
    time: Option<TimeFilter>,
    limit: usize,
) -> String {
    let mut url = format!("{base}/r/{subreddit}/{}.rss?limit={limit}", sort.as_str());
    if sort == SubredditSort::Top {
        if let Some(t) = time {
            url.push_str("&t=");
            url.push_str(t.as_str());
        }
    }
    url
}

pub(super) fn build_reddit_search_rss_url(
    base: &str,
    query: &str,
    subreddit: Option<&str>,
    sort: SearchSort,
    time: Option<TimeFilter>,
    limit: usize,
) -> String {
    let mut url = match subreddit {
        Some(sub) => format!("{base}/r/{sub}/search.rss"),
        None => format!("{base}/search.rss"),
    };
    if let Ok(mut parsed) = Url::parse(&url) {
        {
            let mut pairs = parsed.query_pairs_mut();
            pairs.append_pair("q", query);
            if subreddit.is_some() {
                pairs.append_pair("restrict_sr", "1");
            }
            pairs.append_pair("sort", sort.as_str());
            pairs.append_pair("limit", &limit.to_string());
            if let Some(t) = time {
                pairs.append_pair("t", t.as_str());
            }
        }
        url = parsed.into();
    }
    url
}

pub(super) fn build_comments_rss_url(base: &str, target: &PostTarget, limit: usize) -> String {
    match &target.subreddit {
        Some(sub) => format!(
            "{base}/r/{sub}/comments/{}.rss?limit={limit}",
            target.post_id
        ),
        None => format!("{base}/comments/{}.rss?limit={limit}", target.post_id),
    }
}

pub(super) fn build_redlib_subreddit_url(
    base: &str,
    subreddit: &str,
    sort: SubredditSort,
    time: Option<TimeFilter>,
) -> String {
    let mut url = format!("{base}/r/{subreddit}/{}", sort.as_str());
    if sort == SubredditSort::Top {
        if let Some(t) = time {
            url.push_str("?t=");
            url.push_str(t.as_str());
        }
    }
    url
}

pub(super) fn build_redlib_search_url(
    base: &str,
    query: &str,
    subreddit: Option<&str>,
    sort: SearchSort,
    time: Option<TimeFilter>,
) -> String {
    let mut url = match subreddit {
        Some(sub) => format!("{base}/r/{sub}/search"),
        None => format!("{base}/search"),
    };
    if let Ok(mut parsed) = Url::parse(&url) {
        {
            let mut pairs = parsed.query_pairs_mut();
            pairs.append_pair("q", query);
            if subreddit.is_some() {
                pairs.append_pair("restrict_sr", "on");
            }
            pairs.append_pair("sort", sort.as_str());
            if let Some(t) = time {
                pairs.append_pair("t", t.as_str());
            }
        }
        url = parsed.into();
    }
    url
}

pub(super) fn build_redlib_post_url(base: &str, target: &PostTarget) -> String {
    match &target.subreddit {
        Some(sub) => format!("{base}/r/{sub}/comments/{}", target.post_id),
        None => format!("{base}/comments/{}", target.post_id),
    }
}

pub(super) fn build_subreddit_json_url(
    base: &str,
    subreddit: &str,
    sort: SubredditSort,
    time: Option<TimeFilter>,
    limit: usize,
) -> String {
    let mut url = format!(
        "{base}/r/{subreddit}/{}.json?raw_json=1&limit={limit}",
        sort.as_str()
    );
    if sort == SubredditSort::Top {
        if let Some(t) = time {
            url.push_str("&t=");
            url.push_str(t.as_str());
        }
    }
    url
}

pub(super) fn build_reddit_search_json_url(
    base: &str,
    query: &str,
    subreddit: Option<&str>,
    sort: SearchSort,
    time: Option<TimeFilter>,
    limit: usize,
) -> String {
    let mut url = match subreddit {
        Some(sub) => format!("{base}/r/{sub}/search.json"),
        None => format!("{base}/search.json"),
    };
    if let Ok(mut parsed) = Url::parse(&url) {
        {
            let mut pairs = parsed.query_pairs_mut();
            pairs.append_pair("q", query);
            if subreddit.is_some() {
                pairs.append_pair("restrict_sr", "1");
            }
            pairs.append_pair("sort", sort.as_str());
            pairs.append_pair("limit", &limit.to_string());
            pairs.append_pair("raw_json", "1");
            if let Some(t) = time {
                pairs.append_pair("t", t.as_str());
            }
        }
        url = parsed.into();
    }
    url
}

pub(super) fn build_comments_json_url(base: &str, target: &PostTarget, limit: usize) -> String {
    match &target.subreddit {
        Some(sub) => format!(
            "{base}/r/{sub}/comments/{}.json?raw_json=1&limit={limit}",
            target.post_id
        ),
        None => format!(
            "{base}/comments/{}.json?raw_json=1&limit={limit}",
            target.post_id
        ),
    }
}

pub(super) fn build_arctic_shift_subreddit_url(
    base: &str,
    subreddit: &str,
    limit: usize,
) -> String {
    let mut url = format!("{base}/api/posts/search");
    if let Ok(mut parsed) = Url::parse(&url) {
        {
            let mut pairs = parsed.query_pairs_mut();
            pairs.append_pair("subreddit", subreddit);
            pairs.append_pair("sort", "desc");
            pairs.append_pair("limit", &limit.to_string());
        }
        url = parsed.into();
    }
    url
}

pub(super) fn build_arctic_shift_posts_url(
    base: &str,
    subreddit: &str,
    query: &str,
    limit: usize,
) -> String {
    let mut url = format!("{base}/api/posts/search");
    if let Ok(mut parsed) = Url::parse(&url) {
        {
            let mut pairs = parsed.query_pairs_mut();
            pairs.append_pair("subreddit", subreddit);
            pairs.append_pair("query", query);
            pairs.append_pair("limit", &limit.to_string());
            pairs.append_pair("sort", "desc");
        }
        url = parsed.into();
    }
    url
}

fn validate_reddit_body(status: u16, body: &str, label: &str) -> Result<(), ChannelFailure> {
    if body.trim().is_empty() {
        return Err(ChannelFailure::new(
            FailureKind::Empty,
            Some(status),
            format!("{label} returned empty body"),
        ));
    }
    if is_reddit_block_text(body) {
        return Err(ChannelFailure::new(
            FailureKind::BotWall("reddit_block".to_owned()),
            Some(status),
            format!("{label} returned Reddit network security / bot-wall page"),
        ));
    }
    Ok(())
}

fn filter_block_posts(
    posts: &mut Vec<RawPost>,
    status: u16,
    label: &str,
) -> Result<(), ChannelFailure> {
    let before = posts.len();
    posts.retain(|p| !is_reddit_block_text(&p.title) && !is_reddit_block_text(&p.body));
    if before > 0 && posts.is_empty() {
        return Err(ChannelFailure::new(
            FailureKind::BotWall("reddit_block".to_owned()),
            Some(status),
            format!("{label} entries contained only Reddit block / security wall text"),
        ));
    }
    Ok(())
}

pub(super) async fn fetch_reddit_json_posts(
    client: &HttpClient,
    url: &str,
    cfg: &ResolvedConfig,
    limit: usize,
) -> Result<(u16, Vec<RawPost>), ChannelFailure> {
    let (resp, text) = fetch_checked_with_ua(
        client,
        url,
        "application/json,*/*;q=0.8",
        REDDIT_JSON_USER_AGENT,
        cfg.max_redirects,
        cfg.max_body_bytes,
    )
    .await?;

    validate_reddit_body(resp.status, &text, "Reddit JSON listing")?;
    let mut posts = parse_reddit_listing_json_limit(&text, limit)?;
    filter_block_posts(&mut posts, resp.status, "Reddit JSON listing")?;
    if posts.is_empty() {
        return Err(ChannelFailure::new(
            FailureKind::Empty,
            Some(resp.status),
            "Reddit JSON listing returned 0 posts",
        ));
    }
    Ok((resp.status, posts))
}

pub(super) async fn fetch_reddit_comments_json(
    client: &HttpClient,
    url: &str,
    target: &PostTarget,
    cfg: &ResolvedConfig,
    limit: usize,
) -> Result<(u16, Option<RawPost>, Vec<RawComment>), ChannelFailure> {
    let (resp, text) = fetch_checked_with_ua(
        client,
        url,
        "application/json,*/*;q=0.8",
        REDDIT_JSON_USER_AGENT,
        cfg.max_redirects,
        cfg.max_body_bytes,
    )
    .await?;

    validate_reddit_body(resp.status, &text, "Reddit JSON post")?;
    let (post, comments) = parse_reddit_post_json(&text, target, limit)?;
    if post.is_none() && comments.is_empty() {
        return Err(ChannelFailure::new(
            FailureKind::Empty,
            Some(resp.status),
            "Reddit JSON post returned 0 post/comment entries",
        ));
    }
    Ok((resp.status, post, comments))
}

pub(super) async fn fetch_reddit_rss_posts(
    client: &HttpClient,
    url: &str,
    cfg: &ResolvedConfig,
    limit: usize,
) -> Result<(u16, Vec<RawPost>), ChannelFailure> {
    let (resp, text) = fetch_checked(
        client,
        url,
        "application/atom+xml,application/rss+xml,application/xml;q=0.9,*/*;q=0.8",
        cfg.max_redirects,
        cfg.max_body_bytes,
    )
    .await?;

    validate_reddit_body(resp.status, &text, "Reddit RSS feed")?;
    let mut posts = parse_reddit_feed_posts_limit(&text, limit)?;
    filter_block_posts(&mut posts, resp.status, "Reddit RSS feed")?;
    if posts.is_empty() {
        return Err(ChannelFailure::new(
            FailureKind::Empty,
            Some(resp.status),
            "RSS feed returned 0 entries",
        ));
    }
    Ok((resp.status, posts))
}

pub(super) async fn fetch_reddit_comments_rss(
    client: &HttpClient,
    url: &str,
    target: &PostTarget,
    cfg: &ResolvedConfig,
    limit: usize,
) -> Result<(u16, Option<RawPost>, Vec<RawComment>), ChannelFailure> {
    let (resp, text) = fetch_checked(
        client,
        url,
        "application/atom+xml,application/rss+xml,application/xml;q=0.9,*/*;q=0.8",
        cfg.max_redirects,
        cfg.max_body_bytes,
    )
    .await?;

    validate_reddit_body(resp.status, &text, "Reddit comments RSS")?;
    let (post, mut comments) = parse_reddit_comments_feed(&text, &target.post_id)?;
    comments.truncate(limit);
    if post.is_none() && comments.is_empty() {
        return Err(ChannelFailure::new(
            FailureKind::Empty,
            Some(resp.status),
            "comments RSS feed returned 0 entries",
        ));
    }
    Ok((resp.status, post, comments))
}

pub(super) async fn fetch_redlib_posts(
    client: &HttpClient,
    url: &str,
    base_url: &str,
    cfg: &ResolvedConfig,
    limit: usize,
) -> Result<(u16, Vec<RawPost>), ChannelFailure> {
    let (resp, html) = fetch_checked(
        client,
        url,
        "text/html,application/xhtml+xml;q=0.9,*/*;q=0.8",
        cfg.max_redirects,
        cfg.max_body_bytes,
    )
    .await?;

    validate_reddit_body(resp.status, &html, "Redlib page")?;
    let mut posts = parse_redlib_listing_html(&html, base_url);
    posts.truncate(limit);
    filter_block_posts(&mut posts, resp.status, "Redlib page")?;
    if posts.is_empty() {
        return Err(ChannelFailure::new(
            FailureKind::Empty,
            Some(resp.status),
            "Redlib page returned 0 posts",
        ));
    }
    Ok((resp.status, posts))
}

pub(super) async fn fetch_redlib_post(
    client: &HttpClient,
    url: &str,
    target: &PostTarget,
    cfg: &ResolvedConfig,
    limit: usize,
) -> Result<(u16, Option<RawPost>, Vec<RawComment>), ChannelFailure> {
    let (resp, html) = fetch_checked(
        client,
        url,
        "text/html,application/xhtml+xml;q=0.9,*/*;q=0.8",
        cfg.max_redirects,
        cfg.max_body_bytes,
    )
    .await?;

    validate_reddit_body(resp.status, &html, "Redlib post page")?;
    let (post, mut comments) = parse_redlib_post_html(&html, target);
    comments.truncate(limit);
    if post.is_none() && comments.is_empty() {
        return Err(ChannelFailure::new(
            FailureKind::Empty,
            Some(resp.status),
            "Redlib post page returned 0 post/comment nodes",
        ));
    }
    Ok((resp.status, post, comments))
}

pub(super) async fn fetch_arctic_shift_posts(
    client: &HttpClient,
    url: &str,
    cfg: &ResolvedConfig,
    limit: usize,
) -> Result<(u16, Vec<RawPost>), ChannelFailure> {
    let (resp, text) = fetch_checked(
        client,
        url,
        "application/json,*/*;q=0.8",
        cfg.max_redirects,
        cfg.max_body_bytes,
    )
    .await?;

    let mut posts = parse_arctic_shift_posts_json(&text)?;
    posts.truncate(limit);
    if posts.is_empty() {
        return Err(ChannelFailure::new(
            FailureKind::Empty,
            Some(resp.status),
            "Arctic Shift returned 0 posts",
        ));
    }
    Ok((resp.status, posts))
}

pub(super) async fn fetch_arctic_shift_post_and_comments(
    client: &HttpClient,
    target: &PostTarget,
    cfg: &ResolvedConfig,
    limit: usize,
) -> Result<(u16, Option<RawPost>, Vec<RawComment>), ChannelFailure> {
    let mut comments_url = format!("{}/api/comments/search", cfg.arctic_shift_base);
    if let Ok(mut parsed) = Url::parse(&comments_url) {
        {
            let mut pairs = parsed.query_pairs_mut();
            pairs.append_pair("link_id", &format!("t3_{}", target.post_id));
            pairs.append_pair("limit", &limit.to_string());
            pairs.append_pair("sort", "asc");
        }
        comments_url = parsed.into();
    }

    let post_url = format!(
        "{}/api/posts/ids?ids={}",
        cfg.arctic_shift_base, target.post_id
    );

    let comments_fut = fetch_checked(
        client,
        &comments_url,
        "application/json,*/*;q=0.8",
        cfg.max_redirects,
        cfg.max_body_bytes,
    );
    let post_fut = fetch_checked(
        client,
        &post_url,
        "application/json,*/*;q=0.8",
        cfg.max_redirects,
        cfg.max_body_bytes,
    );

    let (comments_res, post_res) = tokio::join!(comments_fut, post_fut);
    let (resp, text) = comments_res?;

    let mut comments = parse_arctic_shift_comments_json(&text)?;
    comments.truncate(limit);

    // Best-effort post metadata lookup (ran concurrently with comments)
    let post = match post_res {
        Ok((_r, body)) => parse_arctic_shift_posts_json(&body)
            .ok()
            .and_then(|mut v| v.drain(..).next()),
        Err(_) => None,
    };

    if post.is_none() && comments.is_empty() {
        return Err(ChannelFailure::new(
            FailureKind::Empty,
            Some(resp.status),
            "Arctic Shift returned 0 comments for post",
        ));
    }

    Ok((resp.status, post, comments))
}

pub(super) async fn fetch_site_search_posts(
    client: &HttpClient,
    site_query: &str,
    subreddit: Option<&str>,
    cfg: &ResolvedConfig,
    limit: usize,
) -> Result<(String, u16, Vec<RawPost>), ChannelFailure> {
    if let Some(provider_base) = &cfg.provider_url {
        let endpoint = build_json_search_url(provider_base, site_query);
        let (resp, text) = fetch_checked(
            client,
            &endpoint,
            "application/json,*/*;q=0.8",
            cfg.max_redirects,
            cfg.max_body_bytes,
        )
        .await?;
        let mut posts = parse_json_site_search(&text, subreddit)?;
        posts.truncate(limit);
        if posts.is_empty() {
            return Err(ChannelFailure::new(
                FailureKind::Empty,
                Some(resp.status),
                "site:reddit.com JSON search returned 0 matching Reddit URLs",
            ));
        }
        return Ok((provider_base.clone(), resp.status, posts));
    }

    if let Some(html_override) = &cfg.site_search_html_url_override {
        let html_url = build_html_search_url(html_override, site_query);
        let (resp, html) = fetch_checked(
            client,
            &html_url,
            "text/html,application/xhtml+xml;q=0.9,*/*;q=0.8",
            cfg.max_redirects,
            cfg.max_body_bytes,
        )
        .await?;
        let mut posts = parse_html_site_search(&html, subreddit);
        posts.truncate(limit);
        if posts.is_empty() {
            return Err(ChannelFailure::new(
                FailureKind::Empty,
                Some(resp.status),
                "site:reddit.com HTML search returned 0 matching Reddit URLs",
            ));
        }
        return Ok((html_override.clone(), resp.status, posts));
    }

    let specs = BuiltinEngineSpec::default_for(SearchEngineChoice::Auto);
    match search_builtin_engines(client, &specs, site_query, None, limit.max(10)).await {
        Ok(res) => {
            let mut posts: Vec<RawPost> = res
                .hits
                .into_iter()
                .filter(|hit| url_matches_reddit(&hit.url, subreddit))
                .map(|hit| RawPost {
                    id: extract_post_id_from_url(&hit.url),
                    title: hit.title,
                    author: None,
                    subreddit: extract_subreddit_from_url(&hit.url)
                        .or_else(|| subreddit.map(str::to_owned)),
                    permalink: extract_permalink_from_url(&hit.url),
                    url: hit.url,
                    score: None,
                    num_comments: None,
                    created_utc: None,
                    body: hit.snippet,
                    ..RawPost::default()
                })
                .collect();
            posts.truncate(limit);
            if posts.is_empty() {
                return Err(ChannelFailure::new(
                    FailureKind::Empty,
                    Some(200),
                    format!(
                        "built-in multi-engine search ({}) returned 0 matching Reddit URLs",
                        res.engine.as_str()
                    ),
                ));
            }
            Ok((format!("builtin:{}", res.engine.as_str()), 200, posts))
        }
        Err(err) => {
            let any_blocked = err
                .attempts
                .iter()
                .any(|a| a.outcome == SearchAttemptOutcome::Blocked);
            let all_empty = !err.attempts.is_empty()
                && err
                    .attempts
                    .iter()
                    .all(|a| a.outcome == SearchAttemptOutcome::EmptyResults);
            let status = err.attempts.iter().rev().find_map(|a| a.status);
            let kind = if any_blocked {
                FailureKind::BotWall("search_engine".to_owned())
            } else if all_empty {
                FailureKind::Empty
            } else {
                FailureKind::Transport
            };
            Err(ChannelFailure::new(kind, status, err.to_string()))
        }
    }
}

pub(super) fn build_json_search_url(provider_base: &str, query: &str) -> String {
    let trimmed = provider_base.trim().trim_end_matches('/');
    let base = if trimmed.ends_with("/search") || trimmed.contains('?') {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/search")
    };
    if let Ok(mut parsed) = Url::parse(&base) {
        {
            let mut pairs = parsed.query_pairs_mut();
            pairs.append_pair("q", query);
            pairs.append_pair("format", "json");
        }
        return parsed.into();
    }
    base
}

pub(super) fn build_html_search_url(endpoint: &str, query: &str) -> String {
    if let Ok(mut parsed) = Url::parse(endpoint) {
        parsed.query_pairs_mut().append_pair("q", query);
        return parsed.into();
    }
    endpoint.to_owned()
}
