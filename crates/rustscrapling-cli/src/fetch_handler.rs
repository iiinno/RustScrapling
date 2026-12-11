//! Domain-specific `fetch_handler` plugin dispatch for CLI acquisition (#314).
//!
//! Discovers user-installed plugins from `$RUSTSCRAPLING_PLUGIN_DIR` and
//! `~/.config/rustscrapling/plugins` (never the current working directory and
//! never bundled executables), matches enabled `fetch_handler` plugins by
//! `domain_patterns` + optional `url_pattern`, and applies `when`:
//! - `always`: delegate exclusively to the handler (no fallback on error).
//! - `prefer`: try the handler first; fall back to normal fetch on failure.
//! - `fallback`: run normal fetch first; invoke the handler only on failure.

use std::time::Duration;

use rustscrapling_fetch::{
    DecodedContent, FetchHandlerError, FetchHandlerErrorKind, FetchHandlerOutput, FetchHandlerWhen,
    PluginRegistry,
};
use serde_json::{json, Map, Value};

use crate::network::RequestOptions;

/// Execute `normal_fetch` with `fetch_handler` interception according to any
/// matching user-installed plugin's `when` policy (`always`, `prefer`,
/// `fallback`).
pub(crate) fn run_with_fetch_handler<F>(
    target: &str,
    tier_name: &str,
    options: &RequestOptions,
    normal_fetch: F,
) -> Result<(Value, DecodedContent, Vec<u8>), String>
where
    F: FnOnce() -> Result<(Value, DecodedContent, Vec<u8>), String>,
{
    let registry = PluginRegistry::discover_default().map_err(|msg| {
        json!({
            "schema_version": 1,
            "error": {
                "kind": "plugin",
                "message": msg,
                "hint": "Check plugin manifests under RUSTSCRAPLING_PLUGIN_DIR or ~/.config/rustscrapling/plugins",
            }
        })
        .to_string()
    })?;
    let Some(plugin) = registry
        .match_fetch_handler(target)
        .map_err(|err| format_handler_error(&err))?
    else {
        return normal_fetch();
    };

    let timeout_override = Some(Duration::from_secs(options.timeout));
    let when = plugin.effective_when();
    match when {
        FetchHandlerWhen::Always => {
            let output = registry
                .invoke_fetch_handler(plugin, target, tier_name, timeout_override)
                .map_err(|err| format_handler_error(&err))?;
            Ok(build_handler_document(&plugin.id, when, output))
        }
        FetchHandlerWhen::Prefer => {
            match registry.invoke_fetch_handler(plugin, target, tier_name, timeout_override) {
                Ok(output) => Ok(build_handler_document(&plugin.id, when, output)),
                Err(_) => normal_fetch(),
            }
        }
        FetchHandlerWhen::Fallback => match normal_fetch() {
            Ok(doc) => Ok(doc),
            Err(_normal_err) => {
                let output = registry
                    .invoke_fetch_handler(plugin, target, tier_name, timeout_override)
                    .map_err(|err| format_handler_error(&err))?;
                Ok(build_handler_document(&plugin.id, when, output))
            }
        },
    }
}

/// Convert a [`FetchHandlerOutput`] into the standard CLI document envelope so
/// `--md`, `--text`, `--query`, `--outline`, `--section`, `--max-chars`,
/// `--fields`, and `--wrap-untrusted` all operate identically to normal fetches.
pub(crate) fn build_handler_document(
    plugin_id: &str,
    when: FetchHandlerWhen,
    output: FetchHandlerOutput,
) -> (Value, DecodedContent, Vec<u8>) {
    let headings = extract_markdown_headings(&output.markdown);
    let paragraphs = extract_markdown_paragraphs(&output.markdown);
    let mut metadata = Map::new();
    for (k, v) in output.metadata {
        metadata.insert(k, v);
    }
    if let Some(title) = output.title {
        metadata.insert("title".to_owned(), Value::String(title));
    }
    let tier_label = format!("handler:{plugin_id}");
    let doc = json!({
        "schema_version": 1,
        "url": output.url,
        "status": output.status,
        "tier": tier_label,
        "protocol": tier_label,
        "handler": {
            "id": plugin_id,
            "when": when.as_str(),
        },
        "metadata": Value::Object(metadata),
        "extraction": Value::Null,
        "headings": headings,
        "paragraphs": paragraphs,
        "content": {
            "html": "",
            "text": output.markdown,
            "markdown": output.markdown,
        },
        "truncated": false,
    });
    let decoded = DecodedContent {
        source: output.markdown,
        extracted: None,
        binary: None,
        warnings: Vec::new(),
    };
    (doc, decoded, Vec::new())
}

/// Format a [`FetchHandlerError`] as a structured JSON CLI error envelope.
pub(crate) fn format_handler_error(err: &FetchHandlerError) -> String {
    let (kind, hint) = match err.kind {
        FetchHandlerErrorKind::Timeout => (
            "timeout",
            "Increase timeout_ms in the fetch_handler manifest or --timeout, or optimize the handler command",
        ),
        FetchHandlerErrorKind::InvalidPattern => (
            "invalid_arguments",
            "Fix the url_pattern regular expression in the fetch_handler plugin manifest",
        ),
        FetchHandlerErrorKind::Spawn => (
            "plugin",
            "Verify the fetch_handler entry command exists and is executable without a shell",
        ),
        FetchHandlerErrorKind::NonZeroExit => (
            "plugin",
            "Inspect the fetch_handler stderr output and exit status",
        ),
        FetchHandlerErrorKind::OutputLimit => (
            "plugin",
            "Reduce the fetch_handler stdout/stderr size below the 16 MiB safety cap",
        ),
        FetchHandlerErrorKind::InvalidJson => (
            "plugin",
            "Return valid JSON on stdout matching the fetch_handler contract",
        ),
        FetchHandlerErrorKind::HandlerFailed => (
            "plugin",
            "Check the fetch_handler error message or switch 'when' to 'prefer' to allow normal fallback",
        ),
        FetchHandlerErrorKind::InvalidResponse => (
            "plugin",
            "Ensure the fetch_handler returns a JSON object with a non-empty 'markdown' field",
        ),
    };
    let mut error_obj = Map::new();
    error_obj.insert("kind".to_owned(), Value::String(kind.to_owned()));
    error_obj.insert(
        "handler_id".to_owned(),
        Value::String(err.plugin_id.clone()),
    );
    error_obj.insert(
        "handler_error_kind".to_owned(),
        Value::String(err.kind.as_str().to_owned()),
    );
    if let Some(code) = err.exit_code {
        error_obj.insert("exit_code".to_owned(), json!(code));
    }
    error_obj.insert("message".to_owned(), Value::String(err.message.clone()));
    error_obj.insert("hint".to_owned(), Value::String(hint.to_owned()));
    json!({
        "schema_version": 1,
        "error": Value::Object(error_obj),
    })
    .to_string()
}

fn extract_markdown_headings(markdown: &str) -> Vec<String> {
    let mut headings = Vec::new();
    let mut in_fence = false;
    for line in markdown.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) {
            let rest = &trimmed[hashes..];
            if rest.starts_with(' ') || rest.starts_with('\t') {
                let title = rest.trim().trim_end_matches('#').trim();
                if !title.is_empty() {
                    headings.push(title.to_owned());
                }
            }
        }
    }
    headings
}

fn extract_markdown_paragraphs(markdown: &str) -> Vec<String> {
    let mut paragraphs = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in markdown.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !current.is_empty() {
                paragraphs.push(current.join("\n"));
                current.clear();
            }
        } else {
            current.push(trimmed);
        }
    }
    if !current.is_empty() {
        paragraphs.push(current.join("\n"));
    }
    paragraphs
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn extracts_headings_skipping_fenced_code_and_splits_paragraphs() {
        let md = "# Main Title\n\nIntro paragraph.\n\n```bash\n# not a heading\n```\n\n## Details\n\nSecond paragraph.";
        assert_eq!(
            extract_markdown_headings(md),
            vec!["Main Title".to_owned(), "Details".to_owned()]
        );
        let paras = extract_markdown_paragraphs(md);
        assert_eq!(paras.len(), 5);
        assert_eq!(paras[1], "Intro paragraph.");
        assert_eq!(paras[4], "Second paragraph.");
    }

    #[test]
    fn build_handler_document_sets_handler_tier_and_metadata() {
        let mut metadata = BTreeMap::new();
        metadata.insert("author".to_owned(), json!("Ada"));
        let out = FetchHandlerOutput {
            status: 200,
            url: "https://example.test/video".to_owned(),
            title: Some("Sample Transcript".to_owned()),
            markdown: "# Sample Transcript\n\nHello world.".to_owned(),
            metadata,
        };
        let (doc, decoded, body) = build_handler_document("yt-stub", FetchHandlerWhen::Prefer, out);
        assert!(body.is_empty());
        assert_eq!(doc["tier"], "handler:yt-stub");
        assert_eq!(doc["status"], 200);
        assert_eq!(doc["handler"]["id"], "yt-stub");
        assert_eq!(doc["handler"]["when"], "prefer");
        assert_eq!(doc["metadata"]["title"], "Sample Transcript");
        assert_eq!(doc["metadata"]["author"], "Ada");
        assert_eq!(doc["headings"], json!(["Sample Transcript"]));
        assert_eq!(doc["content"]["markdown"], decoded.source);
    }

    #[test]
    fn format_handler_error_emits_typed_json_with_exit_code() {
        let err = FetchHandlerError::new(
            "broken-handler",
            FetchHandlerErrorKind::NonZeroExit,
            "exited with status 42",
        )
        .with_exit_code(Some(42));
        let parsed: Value = serde_json::from_str(&format_handler_error(&err)).unwrap();
        assert_eq!(parsed["schema_version"], 1);
        assert_eq!(parsed["error"]["kind"], "plugin");
        assert_eq!(parsed["error"]["handler_id"], "broken-handler");
        assert_eq!(parsed["error"]["handler_error_kind"], "non_zero_exit");
        assert_eq!(parsed["error"]["exit_code"], 42);

        let timeout_err =
            FetchHandlerError::new("slow", FetchHandlerErrorKind::Timeout, "timed out");
        let parsed_timeout: Value =
            serde_json::from_str(&format_handler_error(&timeout_err)).unwrap();
        assert_eq!(parsed_timeout["error"]["kind"], "timeout");
        assert_eq!(parsed_timeout["error"]["handler_error_kind"], "timeout");
        assert!(parsed_timeout["error"].get("exit_code").is_none());
    }
}
