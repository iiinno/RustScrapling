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
    out.push('\n');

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
            serde_json::to_string_pretty(payload).map_err(|e| format!("serializing JSON: {e}"))?
                + "\n"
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
