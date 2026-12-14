use std::fmt::Write as _;

use serde_json::Value;

use super::*;

// ---------------------------------------------------------------------------
// Output Formatting (JSON, Markdown, Text, -o receipt, --max-chars)
// ---------------------------------------------------------------------------

fn write_post_md(out: &mut String, post: &Value) {
    let handle = post
        .get("author_handle")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let name = post
        .get("author_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let created = post
        .get("created_at")
        .and_then(Value::as_str)
        .unwrap_or("unknown date");
    let url = post.get("url").and_then(Value::as_str).unwrap_or("");
    let text = post.get("text").and_then(Value::as_str).unwrap_or("");

    if name.is_empty() {
        let _ = writeln!(out, "### @{handle} ({created})");
    } else {
        let _ = writeln!(out, "### {name} (@{handle}, {created})");
    }
    out.push_str(url);
    out.push_str("\n\n");
    out.push_str(text);
    out.push('\n');

    let stat_fields = [
        ("likes", "likes"),
        ("retweets", "retweets"),
        ("replies", "replies"),
        ("views", "views"),
        ("bookmarks", "bookmarks"),
        ("quotes", "quotes"),
    ];
    let mut wrote_stat = false;
    for (key, label) in stat_fields {
        if let Some(v) = post.get(key).and_then(Value::as_u64) {
            if !wrote_stat {
                out.push_str("\n- ");
                wrote_stat = true;
            } else {
                out.push_str(" | ");
            }
            let _ = write!(out, "{label}: {v}");
        }
    }
    if wrote_stat {
        out.push('\n');
    }

    if let Some(media) = post.get("media").and_then(Value::as_array) {
        for m in media {
            let m_url = m.get("url").and_then(Value::as_str).unwrap_or("");
            let kind = m.get("kind").and_then(Value::as_str).unwrap_or("media");
            if let Some(alt) = m.get("alt_text").and_then(Value::as_str) {
                if !alt.is_empty() {
                    let _ = writeln!(out, "- [{kind}] {m_url} (alt: {alt})");
                    continue;
                }
            }
            if !m_url.is_empty() {
                let _ = writeln!(out, "- [{kind}] {m_url}");
            }
        }
    }

    if let Some(card) = post.get("card").and_then(Value::as_object) {
        let title = card.get("title").and_then(Value::as_str).unwrap_or("");
        let card_url = card.get("url").and_then(Value::as_str).unwrap_or("");
        if !title.is_empty() || !card_url.is_empty() {
            let _ = writeln!(out, "\n> Card: {title} {card_url}");
        }
    }

    if let Some(quote) = post.get("quote").and_then(Value::as_object) {
        let q_handle = quote
            .get("author_handle")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let q_text = quote.get("text").and_then(Value::as_str).unwrap_or("");
        if !q_text.is_empty() {
            let _ = writeln!(out, "\n> Quoted @{q_handle}: {q_text}");
        }
    }

    if let Some(matched) = post.get("all_terms_matched").and_then(Value::as_bool) {
        let cov = post
            .get("term_coverage")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let _ = writeln!(
            out,
            "\n- all_terms_matched: `{matched}` (coverage: {cov:.2})"
        );
    }
}

#[allow(dead_code)]
pub(super) fn render_post_md(post: &Value) -> String {
    let mut out = String::with_capacity(512);
    write_post_md(&mut out, post);
    out
}

fn write_profile_md(out: &mut String, profile: &Value) {
    let handle = profile
        .get("handle")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let name = profile.get("name").and_then(Value::as_str).unwrap_or("");
    if name.is_empty() {
        let _ = writeln!(out, "## @{handle}");
    } else {
        let _ = writeln!(out, "## {name} (@{handle})");
    }

    let mut wrote_meta = false;
    for (key, label) in [
        ("followers", "followers"),
        ("following", "following"),
        ("tweets", "tweets"),
        ("likes", "likes"),
    ] {
        if let Some(v) = profile.get(key).and_then(Value::as_u64) {
            if !wrote_meta {
                out.push_str("- ");
                wrote_meta = true;
            } else {
                out.push_str(" | ");
            }
            let _ = write!(out, "{label}: {v}");
        }
    }
    if let Some(v) = profile.get("joined").and_then(Value::as_str) {
        if !wrote_meta {
            out.push_str("- ");
            wrote_meta = true;
        } else {
            out.push_str(" | ");
        }
        let _ = write!(out, "joined: {v}");
    }
    if wrote_meta {
        out.push('\n');
    }

    if let Some(desc) = profile.get("description").and_then(Value::as_str) {
        if !desc.is_empty() {
            out.push('\n');
            out.push_str(desc);
            out.push('\n');
        }
    }
    out.push('\n');
}

#[allow(dead_code)]
pub(super) fn render_profile_md(profile: &Value) -> String {
    let mut out = String::with_capacity(256);
    write_profile_md(&mut out, profile);
    out
}

pub(super) fn render_markdown(payload: &Value) -> String {
    let cmd = payload
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or("x");
    let channel = payload
        .get("channel")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let elapsed = payload
        .get("elapsed_ms")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let freshness = payload
        .get("freshness")
        .and_then(Value::as_str)
        .unwrap_or("n/a");

    let thread = payload.get("thread").and_then(Value::as_array);
    let replies = payload.get("replies").and_then(Value::as_array);
    let trends = payload.get("trends").and_then(Value::as_array);
    let posts = payload
        .get("posts")
        .or_else(|| payload.get("results"))
        .and_then(Value::as_array);

    let est_posts = thread.map_or(0, Vec::len)
        + replies.map_or(0, Vec::len)
        + posts.map_or(0, Vec::len)
        + usize::from(payload.get("post").is_some());
    let est_cap = 512 + est_posts * 384 + trends.map_or(0, Vec::len) * 64;
    let mut out = String::with_capacity(est_cap);

    let _ = writeln!(
        out,
        "# {cmd}\n- channel: `{channel}` | elapsed_ms: `{elapsed}` | freshness: `{freshness}`"
    );
    if let Some(inst) = payload.get("instance").and_then(Value::as_str) {
        let _ = writeln!(out, "- instance: `{inst}`");
    }
    if let Some(all) = payload.get("all_terms_matched").and_then(Value::as_bool) {
        let _ = writeln!(out, "- all_terms_matched: `{all}`");
    }

    let mut wrote_summary = false;
    let push_summary_sep = |out: &mut String, wrote: &mut bool| {
        if !*wrote {
            out.push_str("- ");
            *wrote = true;
        } else {
            out.push_str(" | ");
        }
    };
    if let Some(rc) = payload
        .get("result_count")
        .or_else(|| payload.get("post_count"))
        .or_else(|| payload.get("trend_count"))
        .and_then(Value::as_u64)
    {
        let label = if payload.get("trend_count").is_some() {
            "trends"
        } else {
            "posts"
        };
        push_summary_sep(&mut out, &mut wrote_summary);
        let _ = write!(out, "{label}: `{rc}`");
    }
    if let Some(ua) = payload.get("unique_authors").and_then(Value::as_u64) {
        push_summary_sep(&mut out, &mut wrote_summary);
        let _ = write!(out, "unique_authors: `{ua}`");
    }
    if let Some(hc) = payload.get("hydrated_count").and_then(Value::as_u64) {
        push_summary_sep(&mut out, &mut wrote_summary);
        let _ = write!(out, "hydrated: `{hc}`");
    }
    if let Some(ch) = payload.get("cache_hits").and_then(Value::as_u64) {
        if ch > 0 {
            push_summary_sep(&mut out, &mut wrote_summary);
            let _ = write!(out, "cache_hits: `{ch}`");
        }
    }
    if let Some(tl) = payload.get("top_likes").and_then(Value::as_u64) {
        push_summary_sep(&mut out, &mut wrote_summary);
        let _ = write!(out, "top_likes: `{tl}`");
    }
    if wrote_summary {
        out.push('\n');
    }
    out.push('\n');

    if let Some(profile) = payload.get("profile") {
        write_profile_md(&mut out, profile);
    }
    if let Some(post) = payload.get("post") {
        write_post_md(&mut out, post);
    }
    if let Some(thread) = thread {
        if !thread.is_empty() {
            out.push_str("## Thread\n\n");
            for p in thread {
                write_post_md(&mut out, p);
                out.push('\n');
            }
        }
    }
    if let Some(replies) = replies {
        let _ = writeln!(out, "## Replies ({})\n", replies.len());
        for p in replies {
            write_post_md(&mut out, p);
            out.push('\n');
        }
    }
    if let Some(trends) = trends {
        for (i, t) in trends.iter().enumerate() {
            let rank = t
                .get("rank")
                .and_then(Value::as_u64)
                .unwrap_or((i + 1) as u64);
            let name = t.get("name").and_then(Value::as_str).unwrap_or("");
            let ctx = t.get("context").and_then(Value::as_str).unwrap_or("");
            let vol = t.get("tweet_count").and_then(Value::as_u64);
            match (!ctx.is_empty(), vol) {
                (false, None) => {
                    let _ = writeln!(out, "{rank}. **{name}**");
                }
                (true, None) => {
                    let _ = writeln!(out, "{rank}. **{name}** ({ctx})");
                }
                (false, Some(v)) => {
                    let _ = writeln!(out, "{rank}. **{name}** ({v} posts)");
                }
                (true, Some(v)) => {
                    let _ = writeln!(out, "{rank}. **{name}** ({ctx} · {v} posts)");
                }
            }
        }
        out.push('\n');
    }
    if let Some(posts) = posts {
        for p in posts {
            write_post_md(&mut out, p);
            out.push('\n');
        }
    }
    out
}

pub(super) fn render_text(payload: &Value) -> String {
    let channel = payload
        .get("channel")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let elapsed = payload
        .get("elapsed_ms")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let freshness = payload
        .get("freshness")
        .and_then(Value::as_str)
        .unwrap_or("n/a");

    let mut est_posts = usize::from(payload.get("post").is_some());
    for key in ["thread", "replies", "posts", "results"] {
        if let Some(arr) = payload.get(key).and_then(Value::as_array) {
            est_posts += arr.len();
        }
    }
    let mut out = String::with_capacity(256 + est_posts * 192);
    let _ = write!(
        out,
        "channel={channel} elapsed_ms={elapsed} freshness={freshness}"
    );

    if let Some(profile) = payload.get("profile") {
        let handle = profile
            .get("handle")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let name = profile.get("name").and_then(Value::as_str).unwrap_or("");
        let desc = profile
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        let _ = write!(out, "\n\nprofile=@{handle} ({name})");
        if let Some(n) = profile.get("followers").and_then(Value::as_u64) {
            let _ = write!(out, " followers={n}");
        }
        if !desc.is_empty() {
            out.push('\n');
            out.push_str(desc);
        }
    }

    let push_post = |out: &mut String, p: &Value| {
        let handle = p
            .get("author_handle")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let text = p.get("text").and_then(Value::as_str).unwrap_or("");
        let url = p.get("url").and_then(Value::as_str).unwrap_or("");
        out.push_str("\n\n@");
        out.push_str(handle);
        out.push(' ');
        out.push_str(url);
        out.push('\n');
        out.push_str(text);
    };

    if let Some(p) = payload.get("post") {
        push_post(&mut out, p);
    }
    for key in ["thread", "replies", "posts", "results"] {
        if let Some(arr) = payload.get(key).and_then(Value::as_array) {
            for p in arr {
                push_post(&mut out, p);
            }
        }
    }
    out.push('\n');
    out
}

pub(super) fn emit_output(cfg: &XConfig, payload: &Value) -> Result<(), String> {
    let rendered = match cfg.format {
        XOutputFormat::Json => {
            let mut s =
                serde_json::to_string(payload).map_err(|e| format!("serializing JSON: {e}"))?;
            s.push('\n');
            s
        }
        XOutputFormat::Md => render_markdown(payload),
        XOutputFormat::Text => render_text(payload),
    };

    if let Some(path) = &cfg.out {
        std::fs::write(path, &rendered).map_err(|e| format!("writing {}: {e}", path.display()))?;
        let receipt = json!({
            "schema_version": 1,
            "command": payload.get("command").and_then(Value::as_str).unwrap_or("x"),
            "channel": payload.get("channel"),
            "elapsed_ms": payload.get("elapsed_ms"),
            "freshness": payload.get("freshness"),
            "saved_to": path.to_string_lossy(),
            "chars": rendered.chars().count(),
        });
        println!("{receipt}");
        return Ok(());
    }

    if let Some(limit) = cfg.max_chars {
        if let Some((byte_idx, _)) = rendered.char_indices().nth(limit) {
            let truncated = &rendered[..byte_idx];
            print!("{truncated}");
            if !truncated.ends_with('\n') {
                println!();
            }
            return Ok(());
        }
    }

    print!("{rendered}");
    Ok(())
}
