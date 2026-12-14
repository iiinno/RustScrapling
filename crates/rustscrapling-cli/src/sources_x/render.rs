use serde_json::Value;

use super::*;

// ---------------------------------------------------------------------------
// Output Formatting (JSON, Markdown, Text, -o receipt, --max-chars)
// ---------------------------------------------------------------------------

pub(super) fn render_post_md(post: &Value) -> String {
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
    let header = if name.is_empty() {
        format!("### @{handle} ({created})")
    } else {
        format!("### {name} (@{handle}, {created})")
    };
    let mut out = format!("{header}\n{url}\n\n{text}\n");
    let mut stats = Vec::new();
    if let Some(v) = post.get("likes").and_then(Value::as_u64) {
        stats.push(format!("likes: {v}"));
    }
    if let Some(v) = post.get("retweets").and_then(Value::as_u64) {
        stats.push(format!("retweets: {v}"));
    }
    if let Some(v) = post.get("replies").and_then(Value::as_u64) {
        stats.push(format!("replies: {v}"));
    }
    if let Some(v) = post.get("views").and_then(Value::as_u64) {
        stats.push(format!("views: {v}"));
    }
    if let Some(v) = post.get("bookmarks").and_then(Value::as_u64) {
        stats.push(format!("bookmarks: {v}"));
    }
    if let Some(v) = post.get("quotes").and_then(Value::as_u64) {
        stats.push(format!("quotes: {v}"));
    }
    if !stats.is_empty() {
        out.push_str(&format!("\n- {}\n", stats.join(" | ")));
    }
    if let Some(media) = post.get("media").and_then(Value::as_array) {
        for m in media {
            let m_url = m.get("url").and_then(Value::as_str).unwrap_or("");
            let kind = m.get("kind").and_then(Value::as_str).unwrap_or("media");
            if let Some(alt) = m.get("alt_text").and_then(Value::as_str) {
                if !alt.is_empty() {
                    out.push_str(&format!("- [{kind}] {m_url} (alt: {alt})\n"));
                    continue;
                }
            }
            if !m_url.is_empty() {
                out.push_str(&format!("- [{kind}] {m_url}\n"));
            }
        }
    }
    if let Some(card) = post.get("card").and_then(Value::as_object) {
        let title = card.get("title").and_then(Value::as_str).unwrap_or("");
        let card_url = card.get("url").and_then(Value::as_str).unwrap_or("");
        if !title.is_empty() || !card_url.is_empty() {
            out.push_str(&format!("\n> Card: {title} {card_url}\n"));
        }
    }
    if let Some(quote) = post.get("quote").and_then(Value::as_object) {
        let q_handle = quote
            .get("author_handle")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let q_text = quote.get("text").and_then(Value::as_str).unwrap_or("");
        if !q_text.is_empty() {
            out.push_str(&format!("\n> Quoted @{q_handle}: {q_text}\n"));
        }
    }
    if let Some(matched) = post.get("all_terms_matched").and_then(Value::as_bool) {
        let cov = post
            .get("term_coverage")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        out.push_str(&format!(
            "\n- all_terms_matched: `{matched}` (coverage: {cov:.2})\n"
        ));
    }
    out
}

pub(super) fn render_profile_md(profile: &Value) -> String {
    let handle = profile
        .get("handle")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let name = profile.get("name").and_then(Value::as_str).unwrap_or("");
    let header = if name.is_empty() {
        format!("## @{handle}")
    } else {
        format!("## {name} (@{handle})")
    };
    let mut out = format!("{header}\n");
    let mut meta = Vec::new();
    if let Some(v) = profile.get("followers").and_then(Value::as_u64) {
        meta.push(format!("followers: {v}"));
    }
    if let Some(v) = profile.get("following").and_then(Value::as_u64) {
        meta.push(format!("following: {v}"));
    }
    if let Some(v) = profile.get("tweets").and_then(Value::as_u64) {
        meta.push(format!("tweets: {v}"));
    }
    if let Some(v) = profile.get("likes").and_then(Value::as_u64) {
        meta.push(format!("likes: {v}"));
    }
    if let Some(v) = profile.get("joined").and_then(Value::as_str) {
        meta.push(format!("joined: {v}"));
    }
    if !meta.is_empty() {
        out.push_str(&format!("- {}\n", meta.join(" | ")));
    }
    if let Some(desc) = profile.get("description").and_then(Value::as_str) {
        if !desc.is_empty() {
            out.push_str(&format!("\n{desc}\n"));
        }
    }
    out.push('\n');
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

    let mut out = format!(
        "# {cmd}\n- channel: `{channel}` | elapsed_ms: `{elapsed}` | freshness: `{freshness}`\n"
    );
    if let Some(inst) = payload.get("instance").and_then(Value::as_str) {
        out.push_str(&format!("- instance: `{inst}`\n"));
    }
    if let Some(all) = payload.get("all_terms_matched").and_then(Value::as_bool) {
        out.push_str(&format!("- all_terms_matched: `{all}`\n"));
    }
    let mut summary_parts = Vec::new();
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
        summary_parts.push(format!("{label}: `{rc}`"));
    }
    if let Some(ua) = payload.get("unique_authors").and_then(Value::as_u64) {
        summary_parts.push(format!("unique_authors: `{ua}`"));
    }
    if let Some(hc) = payload.get("hydrated_count").and_then(Value::as_u64) {
        summary_parts.push(format!("hydrated: `{hc}`"));
    }
    if let Some(ch) = payload.get("cache_hits").and_then(Value::as_u64) {
        if ch > 0 {
            summary_parts.push(format!("cache_hits: `{ch}`"));
        }
    }
    if let Some(tl) = payload.get("top_likes").and_then(Value::as_u64) {
        summary_parts.push(format!("top_likes: `{tl}`"));
    }
    if !summary_parts.is_empty() {
        out.push_str(&format!("- {}\n", summary_parts.join(" | ")));
    }
    out.push('\n');

    if let Some(profile) = payload.get("profile") {
        out.push_str(&render_profile_md(profile));
    }
    if let Some(post) = payload.get("post") {
        out.push_str(&render_post_md(post));
    }
    if let Some(thread) = payload.get("thread").and_then(Value::as_array) {
        if !thread.is_empty() {
            out.push_str("## Thread\n\n");
            for p in thread {
                out.push_str(&render_post_md(p));
                out.push('\n');
            }
        }
    }
    if let Some(replies) = payload.get("replies").and_then(Value::as_array) {
        out.push_str(&format!("## Replies ({})\n\n", replies.len()));
        for p in replies {
            out.push_str(&render_post_md(p));
            out.push('\n');
        }
    }
    if let Some(trends) = payload.get("trends").and_then(Value::as_array) {
        for (i, t) in trends.iter().enumerate() {
            let rank = t
                .get("rank")
                .and_then(Value::as_u64)
                .unwrap_or((i + 1) as u64);
            let name = t.get("name").and_then(Value::as_str).unwrap_or("");
            let ctx = t.get("context").and_then(Value::as_str).unwrap_or("");
            let vol = t.get("tweet_count").and_then(Value::as_u64);
            let mut meta = Vec::new();
            if !ctx.is_empty() {
                meta.push(ctx.to_owned());
            }
            if let Some(v) = vol {
                meta.push(format!("{v} posts"));
            }
            if meta.is_empty() {
                out.push_str(&format!("{rank}. **{name}**\n"));
            } else {
                out.push_str(&format!("{rank}. **{name}** ({})\n", meta.join(" · ")));
            }
        }
        out.push('\n');
    }
    if let Some(posts) = payload
        .get("posts")
        .or_else(|| payload.get("results"))
        .and_then(Value::as_array)
    {
        for p in posts {
            out.push_str(&render_post_md(p));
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

    let mut lines = vec![format!(
        "channel={channel} elapsed_ms={elapsed} freshness={freshness}"
    )];
    if let Some(profile) = payload.get("profile") {
        let handle = profile
            .get("handle")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let name = profile.get("name").and_then(Value::as_str).unwrap_or("");
        let followers = profile
            .get("followers")
            .and_then(Value::as_u64)
            .map(|n| format!(" followers={n}"))
            .unwrap_or_default();
        let desc = profile
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        if desc.is_empty() {
            lines.push(format!("profile=@{handle} ({name}){followers}"));
        } else {
            lines.push(format!("profile=@{handle} ({name}){followers}\n{desc}"));
        }
    }
    let mut push_post = |p: &Value| {
        let handle = p
            .get("author_handle")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let text = p.get("text").and_then(Value::as_str).unwrap_or("");
        let url = p.get("url").and_then(Value::as_str).unwrap_or("");
        lines.push(format!("@{handle} {url}\n{text}"));
    };
    if let Some(p) = payload.get("post") {
        push_post(p);
    }
    for key in ["thread", "replies", "posts", "results"] {
        if let Some(arr) = payload.get(key).and_then(Value::as_array) {
            for p in arr {
                push_post(p);
            }
        }
    }
    lines.join("\n\n") + "\n"
}

pub(super) fn emit_output(cfg: &XConfig, payload: &Value) -> Result<(), String> {
    let rendered = match cfg.format {
        XOutputFormat::Json => {
            serde_json::to_string(payload).map_err(|e| format!("serializing JSON: {e}"))? + "\n"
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
        if rendered.chars().count() > limit {
            let truncated: String = rendered.chars().take(limit).collect();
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
