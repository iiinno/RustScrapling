use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use url::Url;

use super::http_and_health::RedlibInstanceHealth;
use super::*;
use crate::sources_common::{env_non_empty, typed_ladder_error, TtlFileCache};

// ---------------------------------------------------------------------------
// Payload Construction & Output Rendering
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub(super) fn build_listing_payload(
    command: &str,
    request_meta: Value,
    channel: &str,
    channel_instance: Option<String>,
    fetch_path: &str,
    elapsed_ms: u64,
    cache_hit: bool,
    posts: &[RawPost],
    attempts: &[ChannelAttempt],
) -> Value {
    let mut total_collisions = 0usize;
    let mut items = Vec::with_capacity(posts.len());
    let mut timestamps = Vec::new();

    for (idx, p) in posts.iter().enumerate() {
        if let Some(ts) = &p.created_utc {
            timestamps.push(ts.as_str());
        }
        let source_id =
            p.id.as_deref()
                .map(|id| format!("reddit:{channel}:post:{id}"))
                .unwrap_or_else(|| format!("reddit:{channel}:item:{idx}"));
        let (wrapped_title, c1) = wrap_untrusted(&p.title, &source_id);
        let (wrapped_body, c2) = if p.body.is_empty() {
            (String::new(), 0)
        } else {
            wrap_untrusted(&p.body, &source_id)
        };
        total_collisions += c1 + c2;

        let mut item = json!({
            "id": p.id,
            "title": wrapped_title,
            "author": p.author.as_deref().map(strip_control_chars),
            "subreddit": p.subreddit.as_deref().map(strip_control_chars),
            "url": strip_control_chars(&p.url),
            "permalink": p.permalink.as_deref().map(strip_control_chars),
            "score": p.score,
            "num_comments": p.num_comments,
            "created_utc": p.created_utc,
            "body": wrapped_body,
        });
        attach_enriched_post_fields(&mut item, p);
        items.push(item);
    }

    let freshness = newest_timestamp(&timestamps);
    let attempts_json: Vec<Value> = attempts.iter().map(ChannelAttempt::to_json).collect();

    json!({
        "schema_version": 1,
        "command": command,
        "request": request_meta,
        "channel": channel,
        "channel_instance": channel_instance,
        "fetch_path": fetch_path,
        "elapsed_ms": elapsed_ms,
        "cache_hit": cache_hit,
        "freshness": freshness,
        "untrusted_wrapping": {
            "wrapped": true,
            "escaped_marker_collisions": total_collisions,
        },
        "count": items.len(),
        "items": items,
        "attempts": attempts_json,
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_post_payload(
    target: &PostTarget,
    channel: &str,
    channel_instance: Option<String>,
    fetch_path: &str,
    comment_structure: &str,
    elapsed_ms: u64,
    cache_hit: bool,
    post: Option<&RawPost>,
    comments: &[RawComment],
    attempts: &[ChannelAttempt],
) -> Value {
    let mut total_collisions = 0usize;
    let mut timestamps = Vec::new();

    let post_json = post.map(|p| {
        if let Some(ts) = &p.created_utc {
            timestamps.push(ts.as_str());
        }
        let source_id = format!("reddit:{channel}:post:{}", target.post_id);
        let (wrapped_title, c1) = wrap_untrusted(&p.title, &source_id);
        let (wrapped_body, c2) = if p.body.is_empty() {
            (String::new(), 0)
        } else {
            wrap_untrusted(&p.body, &source_id)
        };
        total_collisions += c1 + c2;
        let mut post_obj = json!({
            "id": p.id.as_deref().unwrap_or(&target.post_id),
            "title": wrapped_title,
            "author": p.author.as_deref().map(strip_control_chars),
            "subreddit": p.subreddit.as_deref().or(target.subreddit.as_deref()).map(strip_control_chars),
            "url": strip_control_chars(&p.url),
            "permalink": p.permalink.as_deref().map(strip_control_chars),
            "score": p.score,
            "created_utc": p.created_utc,
            "body": wrapped_body,
        });
        attach_enriched_post_fields(&mut post_obj, p);
        post_obj
    });

    let mut comments_json = Vec::with_capacity(comments.len());
    for (idx, c) in comments.iter().enumerate() {
        if let Some(ts) = &c.created_utc {
            timestamps.push(ts.as_str());
        }
        let source_id =
            c.id.as_deref()
                .map(|cid| format!("reddit:{channel}:comment:{cid}"))
                .unwrap_or_else(|| format!("reddit:{channel}:comment:{idx}"));
        let (wrapped_body, col) = wrap_untrusted(&c.body, &source_id);
        total_collisions += col;
        let mut cobj = json!({
            "id": c.id,
            "parent_id": c.parent_id,
            "author": c.author.as_deref().map(strip_control_chars),
            "score": c.score,
            "created_utc": c.created_utc,
            "depth": c.depth,
            "body": wrapped_body,
        });
        attach_enriched_comment_fields(&mut cobj, c);
        comments_json.push(cobj);
    }

    let freshness = newest_timestamp(&timestamps);
    let attempts_json: Vec<Value> = attempts.iter().map(ChannelAttempt::to_json).collect();

    json!({
        "schema_version": 1,
        "command": "reddit post",
        "request": {
            "post_id": target.post_id,
            "subreddit": target.subreddit,
        },
        "channel": channel,
        "channel_instance": channel_instance,
        "fetch_path": fetch_path,
        "comment_structure": comment_structure,
        "elapsed_ms": elapsed_ms,
        "cache_hit": cache_hit,
        "freshness": freshness,
        "untrusted_wrapping": {
            "wrapped": true,
            "escaped_marker_collisions": total_collisions,
        },
        "post": post_json,
        "comment_count": comments_json.len(),
        "comments": comments_json,
        "attempts": attempts_json,
    })
}

fn attach_enriched_post_fields(target: &mut Value, p: &RawPost) {
    let Some(obj) = target.as_object_mut() else {
        return;
    };
    if let Some(flair) = p.flair.as_deref() {
        obj.insert("flair".into(), json!(strip_control_chars(flair)));
    }
    if let Some(ratio) = p.upvote_ratio {
        obj.insert("upvote_ratio".into(), json!(ratio));
    }
    if let Some(awards) = p.awards {
        obj.insert("awards".into(), json!(awards));
    }
    if p.is_nsfw == Some(true) {
        obj.insert("is_nsfw".into(), json!(true));
    }
    if p.is_spoiler == Some(true) {
        obj.insert("is_spoiler".into(), json!(true));
    }
    if p.is_stickied == Some(true) {
        obj.insert("is_stickied".into(), json!(true));
    }
    if let Some(domain) = p.domain.as_deref() {
        obj.insert("domain".into(), json!(strip_control_chars(domain)));
    }
    if let Some(media_url) = p.media_url.as_deref() {
        obj.insert("media_url".into(), json!(strip_control_chars(media_url)));
    }
    if let Some(crosspost) = p.crosspost_parent.as_deref() {
        obj.insert(
            "crosspost_parent".into(),
            json!(strip_control_chars(crosspost)),
        );
    }
}

fn attach_enriched_comment_fields(target: &mut Value, c: &RawComment) {
    let Some(obj) = target.as_object_mut() else {
        return;
    };
    if let Some(flair) = c.author_flair.as_deref() {
        obj.insert("author_flair".into(), json!(strip_control_chars(flair)));
    }
    if let Some(awards) = c.awards {
        obj.insert("awards".into(), json!(awards));
    }
    if c.is_submitter == Some(true) {
        obj.insert("is_submitter".into(), json!(true));
    }
    if let Some(dist) = c.distinguished.as_deref() {
        obj.insert("distinguished".into(), json!(strip_control_chars(dist)));
    }
    if c.stickied == Some(true) {
        obj.insert("stickied".into(), json!(true));
    }
    if let Some(controversiality) = c.controversiality {
        obj.insert("controversiality".into(), json!(controversiality));
    }
}

pub(super) fn mark_cache_hit(payload: &mut Value, elapsed_ms: u64) {
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("cache_hit".into(), json!(true));
        obj.insert("fetch_path".into(), json!("cache"));
        obj.insert("elapsed_ms".into(), json!(elapsed_ms));
    }
}

pub(super) fn render_markdown(payload: &Value) -> String {
    let mut out = String::new();
    let cmd = payload
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or("reddit");
    let channel = payload
        .get("channel")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let fetch_path = payload
        .get("fetch_path")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let elapsed_ms = payload
        .get("elapsed_ms")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_hit = payload
        .get("cache_hit")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let freshness = payload
        .get("freshness")
        .and_then(Value::as_str)
        .unwrap_or("unknown");

    out.push_str(&format!("# {cmd}\n\n"));
    out.push_str(&format!(
        "- Channel: `{channel}`\n- Fetch path: `{fetch_path}`\n- Elapsed: `{elapsed_ms}ms`\n- Cache hit: `{cache_hit}`\n- Freshness: `{freshness}`\n\n"
    ));

    if let Some(items) = payload.get("items").and_then(Value::as_array) {
        for (i, item) in items.iter().enumerate() {
            let url = item.get("url").and_then(Value::as_str).unwrap_or("");
            let author = item
                .get("author")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let created = item
                .get("created_utc")
                .and_then(Value::as_str)
                .unwrap_or("");
            let title = item.get("title").and_then(Value::as_str).unwrap_or("");
            let body = item.get("body").and_then(Value::as_str).unwrap_or("");

            out.push_str(&format!("## {}. {url}\n", i + 1));
            out.push_str(&format!("Author: `{author}` | Created: `{created}`\n\n"));
            out.push_str(title);
            out.push_str("\n\n");
            if !body.is_empty() {
                out.push_str(body);
                out.push_str("\n\n");
            }
        }
    } else {
        if let Some(post) = payload.get("post").and_then(Value::as_object) {
            out.push_str("## Post\n\n");
            if let Some(title) = post.get("title").and_then(Value::as_str) {
                out.push_str(title);
                out.push_str("\n\n");
            }
            if let Some(body) = post.get("body").and_then(Value::as_str) {
                if !body.is_empty() {
                    out.push_str(body);
                    out.push_str("\n\n");
                }
            }
        }
        if let Some(comments) = payload.get("comments").and_then(Value::as_array) {
            out.push_str(&format!("## Comments ({})\n\n", comments.len()));
            for c in comments {
                let depth = c.get("depth").and_then(Value::as_u64).unwrap_or(0) as usize;
                let indent = "  ".repeat(depth.min(8));
                let author = c.get("author").and_then(Value::as_str).unwrap_or("unknown");
                let created = c.get("created_utc").and_then(Value::as_str).unwrap_or("");
                let body = c.get("body").and_then(Value::as_str).unwrap_or("");
                out.push_str(&format!("{indent}- **{author}** ({created})\n{body}\n\n"));
            }
        }
    }
    out
}

pub(super) fn render_text(payload: &Value) -> String {
    render_markdown(payload)
}

pub(super) fn emit_output(
    payload: &Value,
    format: RedditOutputFormat,
    out_path: Option<&Path>,
) -> Result<(), String> {
    let rendered = match format {
        RedditOutputFormat::Json => {
            let s = serde_json::to_string_pretty(payload)
                .map_err(|e| format!("serializing JSON output: {e}"))?;
            format!("{s}\n")
        }
        RedditOutputFormat::Md => render_markdown(payload),
        RedditOutputFormat::Text => render_text(payload),
    };

    if let Some(path) = out_path {
        std::fs::write(path, &rendered).map_err(|e| format!("writing {}: {e}", path.display()))?;
        println!(
            "{}",
            json!({
                "schema_version": 1,
                "command": payload.get("command").and_then(Value::as_str).unwrap_or("reddit"),
                "channel": payload.get("channel").and_then(Value::as_str),
                "saved_to": path.to_string_lossy(),
                "chars": rendered.chars().count(),
            })
        );
        return Ok(());
    }

    print!("{rendered}");
    Ok(())
}

// ---------------------------------------------------------------------------
// Error Construction (All Channels Exhausted)
// ---------------------------------------------------------------------------

pub(super) fn all_channels_failed_error(
    target_desc: &str,
    attempts: &[ChannelAttempt],
    elapsed_ms: u64,
) -> String {
    let non_skipped: Vec<&ChannelAttempt> = attempts
        .iter()
        .filter(|a| !matches!(a.failure_kind, Some(FailureKind::Skipped)))
        .collect();
    let has_rate_limit = non_skipped
        .iter()
        .any(|a| matches!(a.failure_kind, Some(FailureKind::RateLimited)));
    let has_bot_wall = non_skipped
        .iter()
        .any(|a| matches!(a.failure_kind, Some(FailureKind::BotWall(_))));
    let has_transport = non_skipped
        .iter()
        .any(|a| matches!(a.failure_kind, Some(FailureKind::Transport)));
    let all_empty = !non_skipped.is_empty()
        && non_skipped
            .iter()
            .all(|a| matches!(a.failure_kind, Some(FailureKind::Empty)));

    let direct_blocked_or_429 = non_skipped.iter().any(|a| {
        a.channel.starts_with("reddit_")
            && matches!(
                a.failure_kind,
                Some(FailureKind::RateLimited)
                    | Some(FailureKind::BotWall(_))
                    | Some(FailureKind::HttpStatus(403))
            )
    });
    let fallback_blocked_or_transport = non_skipped.iter().any(|a| {
        !a.channel.starts_with("reddit_")
            && matches!(
                a.failure_kind,
                Some(FailureKind::BotWall(_))
                    | Some(FailureKind::Transport)
                    | Some(FailureKind::HttpStatus(_))
            )
    });

    let blocked_action = "Configure --provider-url (RustXNG/SearXNG), verify arctic_shift (RUSTSCRAPLING_ARCTIC_SHIFT_BASE), or use an authenticated browser session";

    let (kind, hint, suggested_action): (&str, &str, Option<&str>) = if all_empty {
        (
            "empty",
            "All channels responded but returned 0 matching results; broaden the query or check subreddit name",
            None,
        )
    } else if direct_blocked_or_429 && fallback_blocked_or_transport {
        (
            "blocked",
            "Direct Reddit endpoints returned 429/403 and all fallback mirrors (Redlib/Arctic Shift/search) failed; configure --provider-url, check arctic_shift availability, or use an authenticated browser",
            Some(blocked_action),
        )
    } else if has_bot_wall {
        (
            "blocked",
            "Mirror channels hit bot walls (Gandalf/Anubis/Cloudflare); configure --provider-url, check arctic_shift, or use an authenticated browser",
            Some(blocked_action),
        )
    } else if has_rate_limit {
        (
            "rate_limited",
            "Reddit/mirror channels returned HTTP 429; wait before retrying or configure --redlib-instances / --provider-url",
            None,
        )
    } else if has_transport {
        (
            "transport",
            "All channels were unreachable or timed out; check network connectivity or increase --timeout",
            None,
        )
    } else {
        (
            "blocked",
            "All Reddit mirror channels failed; inspect `attempts` for per-channel reasons",
            Some(blocked_action),
        )
    };

    let summary: Vec<String> = attempts
        .iter()
        .map(|a| {
            let reason = a
                .failure_kind
                .as_ref()
                .map(|k| match k {
                    FailureKind::BotWall(p) => format!("bot_wall:{p}"),
                    other => other.as_str().to_owned(),
                })
                .unwrap_or_else(|| a.outcome.clone());
            format!("{}={}", a.channel, reason)
        })
        .collect();

    let message = format!(
        "all Reddit mirror channels failed for {target_desc} ({elapsed_ms}ms): {}",
        summary.join(", ")
    );

    let attempts_json: Vec<Value> = attempts.iter().map(ChannelAttempt::to_json).collect();
    let mut err_obj = serde_json::Map::new();
    err_obj.insert("kind".to_owned(), json!(kind));
    err_obj.insert("message".to_owned(), json!(message));
    err_obj.insert("hint".to_owned(), json!(hint));
    if let Some(action) = suggested_action {
        err_obj.insert("suggested_action".to_owned(), json!(action));
    }
    err_obj.insert("attempts".to_owned(), Value::Array(attempts_json));
    json!({
        "schema_version": 1,
        "error": Value::Object(err_obj),
    })
    .to_string()
}

pub(super) fn typed_error(
    kind: &str,
    message: &str,
    hint: &str,
    attempts: Option<Value>,
) -> String {
    typed_ladder_error(kind, message, hint, None, attempts)
}

// ---------------------------------------------------------------------------
// Disk Caches (Short-TTL Feed Cache & Redlib Health Cache)
// ---------------------------------------------------------------------------

pub(super) fn default_cache_dir() -> PathBuf {
    if let Some(xdg) = env_non_empty("XDG_CACHE_HOME") {
        return PathBuf::from(xdg).join("rustscrapling").join("reddit");
    }
    std::env::temp_dir().join("rustscrapling-reddit-cache")
}

pub(super) fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

pub(super) fn feed_cache_key(parts: &[&str]) -> String {
    sha256_hex(&parts.join("\x1f"))
}

pub(super) fn read_feed_cache(cache_dir: &Path, key: &str, ttl_secs: u64) -> Option<Value> {
    TtlFileCache::new(cache_dir).read_field(&format!("feed_{key}.json"), "payload", ttl_secs)
}

pub(super) fn write_feed_cache(cache_dir: &Path, key: &str, payload: &Value) {
    TtlFileCache::new(cache_dir).write_field(&format!("feed_{key}.json"), "payload", payload);
}

pub(super) fn read_redlib_health_cache(
    cache_dir: &Path,
    fingerprint: &str,
    ttl_secs: u64,
) -> Option<Vec<RedlibInstanceHealth>> {
    let entries_val = TtlFileCache::new(cache_dir).read_field(
        &format!("redlib_health_{fingerprint}.json"),
        "instances",
        ttl_secs,
    )?;
    let entries = entries_val.as_array()?;
    let mut out = Vec::with_capacity(entries.len());
    for e in entries {
        let base_url = e.get("base_url")?.as_str()?.to_owned();
        let healthy = e.get("healthy")?.as_bool()?;
        let latency_ms = e.get("latency_ms").and_then(Value::as_u64).unwrap_or(0);
        let status = e.get("status").and_then(Value::as_u64).map(|v| v as u16);
        let failure_kind = e
            .get("failure_kind")
            .and_then(Value::as_str)
            .map(|k| match k {
                "bot_wall" => FailureKind::BotWall(
                    e.get("bot_wall_provider")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .to_owned(),
                ),
                "rate_limited" => FailureKind::RateLimited,
                "http_status" => FailureKind::HttpStatus(status.unwrap_or(500)),
                "redirect_blocked" => FailureKind::RedirectBlocked,
                _ => FailureKind::Transport,
            });
        let detail = e.get("detail").and_then(Value::as_str).map(str::to_owned);
        out.push(RedlibInstanceHealth {
            base_url,
            healthy,
            latency_ms,
            status,
            failure_kind,
            detail,
        });
    }
    Some(out)
}

pub(super) fn write_redlib_health_cache(
    cache_dir: &Path,
    fingerprint: &str,
    instances: &[RedlibInstanceHealth],
) {
    let rows: Vec<Value> = instances
        .iter()
        .map(|i| {
            json!({
                "base_url": i.base_url,
                "healthy": i.healthy,
                "latency_ms": i.latency_ms,
                "status": i.status,
                "failure_kind": i.failure_kind.as_ref().map(FailureKind::as_str),
                "bot_wall_provider": i.failure_kind.as_ref().and_then(FailureKind::bot_wall_provider),
                "detail": i.detail,
            })
        })
        .collect();
    TtlFileCache::new(cache_dir).write_field(
        &format!("redlib_health_{fingerprint}.json"),
        "instances",
        &Value::Array(rows),
    );
}

// ---------------------------------------------------------------------------
// Input Normalization, URL Helpers & Timestamp / Freshness Utilities
// ---------------------------------------------------------------------------

pub(super) fn has_env_proxy() -> bool {
    [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ]
    .iter()
    .any(|k| env_non_empty(k).is_some())
}

pub fn normalize_subreddit(raw: &str) -> Result<String, String> {
    let trimmed = raw
        .trim()
        .trim_start_matches('/')
        .trim_start_matches("r/")
        .trim_end_matches('/');
    if trimmed.is_empty()
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '-'))
    {
        return Err(typed_error(
            "invalid_arguments",
            &format!("invalid subreddit name: {raw:?}"),
            "Pass a subreddit name such as `rust` or `r/rust`",
            None,
        ));
    }
    Ok(trimmed.to_owned())
}

pub fn parse_post_target(
    raw_target: &str,
    subreddit_opt: Option<&str>,
) -> Result<PostTarget, String> {
    let trimmed = raw_target.trim();
    if trimmed.is_empty() {
        return Err(typed_error(
            "invalid_arguments",
            "post target cannot be empty",
            "Pass a Reddit post URL or post ID (e.g. https://www.reddit.com/r/rust/comments/abc123/)",
            None,
        ));
    }

    let explicit_sub = match subreddit_opt {
        Some(s) => Some(normalize_subreddit(s)?),
        None => None,
    };

    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let parsed = Url::parse(trimmed).map_err(|e| {
            typed_error(
                "invalid_arguments",
                &format!("invalid post URL {trimmed:?}: {e}"),
                "Pass a valid Reddit or Redlib post URL",
                None,
            )
        })?;
        return parse_post_path(parsed.path(), explicit_sub);
    }

    if trimmed.contains("/comments/") {
        return parse_post_path(trimmed, explicit_sub);
    }

    let bare = trimmed.strip_prefix("t3_").unwrap_or(trimmed);
    if bare.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Ok(PostTarget {
            subreddit: explicit_sub,
            post_id: bare.to_owned(),
        });
    }

    Err(typed_error(
        "invalid_arguments",
        &format!("could not parse Reddit post target: {raw_target:?}"),
        "Pass a Reddit post URL (`.../r/<sub>/comments/<id>/...`) or bare alphanumeric post ID",
        None,
    ))
}

pub(super) fn parse_post_path(
    path: &str,
    explicit_sub: Option<String>,
) -> Result<PostTarget, String> {
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let mut sub = explicit_sub;
    let mut post_id = None;

    for i in 0..segs.len() {
        if segs[i].eq_ignore_ascii_case("r") && i + 1 < segs.len() && sub.is_none() {
            sub = Some(segs[i + 1].to_owned());
        }
        if segs[i].eq_ignore_ascii_case("comments") && i + 1 < segs.len() {
            let candidate = segs[i + 1]
                .trim_end_matches(".rss")
                .trim_end_matches(".json");
            if !candidate.is_empty() && candidate.chars().all(|c| c.is_ascii_alphanumeric()) {
                post_id = Some(candidate.to_owned());
                break;
            }
        }
    }

    let Some(post_id) = post_id else {
        return Err(typed_error(
            "invalid_arguments",
            &format!("URL path does not contain a `/comments/<id>` segment: {path:?}"),
            "Pass a Reddit post URL containing `/comments/<id>`",
            None,
        ));
    };

    Ok(PostTarget {
        subreddit: sub,
        post_id,
    })
}

pub(super) fn resolve_url_against(base: &str, href: &str) -> String {
    if href.starts_with("http://") || href.starts_with("https://") {
        return href.to_owned();
    }
    if let Ok(base_url) = Url::parse(base) {
        if let Ok(joined) = base_url.join(href) {
            return joined.into();
        }
    }
    href.to_owned()
}

pub(super) fn extract_permalink_from_url(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    let path = parsed.path();
    if path.contains("/comments/") {
        Some(path.to_owned())
    } else {
        None
    }
}

pub(super) fn extract_subreddit_from_url(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    let segs: Vec<&str> = parsed.path().split('/').filter(|s| !s.is_empty()).collect();
    for i in 0..segs.len() {
        if segs[i].eq_ignore_ascii_case("r") && i + 1 < segs.len() {
            return Some(segs[i + 1].to_owned());
        }
    }
    None
}

pub(super) fn extract_post_id_from_url(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    let segs: Vec<&str> = parsed.path().split('/').filter(|s| !s.is_empty()).collect();
    for i in 0..segs.len() {
        if segs[i].eq_ignore_ascii_case("comments") && i + 1 < segs.len() {
            return Some(
                segs[i + 1]
                    .trim_end_matches(".rss")
                    .trim_end_matches(".json")
                    .to_owned(),
            );
        }
    }
    None
}

pub(super) fn extract_comment_id_from_url(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    let segs: Vec<&str> = parsed.path().split('/').filter(|s| !s.is_empty()).collect();
    for i in 0..segs.len() {
        if segs[i].eq_ignore_ascii_case("comments") && i + 3 < segs.len() {
            return Some(segs[i + 3].to_owned());
        }
    }
    None
}

pub(super) fn url_has_comment_id(url: &str, post_id: &str) -> bool {
    extract_comment_id_from_url(url).is_some_and(|cid| cid != post_id)
}

pub(super) fn parse_int_prefix(s: &str) -> Option<i64> {
    let token = s.split_whitespace().next()?;
    let cleaned = token.replace(',', "");
    if let Some(k) = cleaned
        .strip_suffix('k')
        .or_else(|| cleaned.strip_suffix('K'))
    {
        return k.parse::<f64>().ok().map(|v| (v * 1000.0) as i64);
    }
    cleaned.parse::<i64>().ok()
}

pub(super) fn parse_uint_prefix(s: &str) -> Option<u64> {
    parse_int_prefix(s).and_then(|v| u64::try_from(v).ok())
}

pub(super) fn value_to_iso_utc(val: &Value) -> Option<String> {
    if let Some(n) = val.as_i64() {
        return Some(unix_secs_to_iso_utc(n));
    }
    if let Some(f) = val.as_f64() {
        return Some(unix_secs_to_iso_utc(f as i64));
    }
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(n) = trimmed.parse::<i64>() {
            return Some(unix_secs_to_iso_utc(n));
        }
        return Some(normalize_timestamp_str(trimmed));
    }
    None
}

pub(super) fn normalize_timestamp_str(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(prefix) = trimmed.strip_suffix("+00:00") {
        return format!("{prefix}Z");
    }
    trimmed.to_owned()
}

pub(super) fn newest_timestamp(timestamps: &[&str]) -> Option<String> {
    let mut best: Option<&str> = None;
    let mut best_key: Option<BTreeMap<usize, String>> = None;
    for &ts in timestamps {
        let trimmed = ts.trim();
        if trimmed.is_empty() {
            continue;
        }
        // ISO-8601 UTC strings compare lexicographically.
        let mut key = BTreeMap::new();
        key.insert(0, trimmed.to_owned());
        if best_key.as_ref().is_none_or(|b| key > *b) {
            best = Some(trimmed);
            best_key = Some(key);
        }
    }
    best.map(str::to_owned)
}
