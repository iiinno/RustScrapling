//! RustScrapling-native MCP extension tools (beyond upstream Scrapling's pinned
//! 16-tool `tools.json` catalog):
//! - `auth_status`: read-only summary of granted domains/sessions (never cookie values)
//! - `auth_request`: returns user CLI commands + elicitation payload for login (#122 M3)
//! - Authenticated-domain mutation guard for `browser_actions`, `browser_evaluate`,
//!   and `browser_save_state` (#122 §3.6 / §3.7).

use std::sync::{Arc, OnceLock};

use rmcp::model::{CallToolResult, Tool, ToolAnnotations};
use rustscrapling_extract::outline::{
    estimate_tokens, extract_outline, parse_markdown_sections, select_section, SectionSelectError,
};
use rustscrapling_fetch::auth::{
    daemon_auth_enabled, normalize_domain, normalize_session_name, AuthProvider, AuthStore,
    DEFAULT_AUTH_SESSION,
};
use serde_json::{json, Map, Value};

use crate::backend::BackendError;

/// Environment variable that opts into mutating browser actions or state export
/// on authenticated domains (#122 §3.6 / §3.7). Disabled by default.
pub const ALLOW_AUTH_ACTIONS_ENV: &str = "RUSTSCRAPLING_ALLOW_AUTH_ACTIONS";

fn structured_result(value: Value) -> CallToolResult {
    crate::structured_json_result(value)
}

fn build_tool(
    name: &str,
    title: &str,
    description: &str,
    input_schema: Value,
    read_only: bool,
    idempotent: bool,
    open_world: bool,
) -> Tool {
    let schema = input_schema
        .as_object()
        .expect("extension tool inputSchema must be a JSON object")
        .clone();
    let mut annotations = ToolAnnotations::default();
    annotations.read_only_hint = Some(read_only);
    annotations.destructive_hint = Some(!read_only);
    annotations.idempotent_hint = Some(idempotent);
    annotations.open_world_hint = Some(open_world);
    Tool::new(name.to_owned(), description.to_owned(), Arc::new(schema))
        .with_title(title.to_owned())
        .with_annotations(annotations)
}

/// RustScrapling-specific MCP extension tools appended after upstream's 16 tools.
pub fn extension_tools() -> &'static [Tool] {
    static EXTENSIONS: OnceLock<Vec<Tool>> = OnceLock::new();
    EXTENSIONS.get_or_init(|| {
        vec![
            build_tool(
                "auth_status",
                "Auth Status",
                "Read-only status of granted authenticated domains and sessions (never returns cookie values).",
                json!({
                    "type": "object",
                    "properties": {
                        "domain": {
                            "type": "string",
                            "description": "Optional registrable domain filter (e.g. 'notion.so')."
                        },
                        "session": {
                            "type": "string",
                            "description": "Optional auth session name filter (e.g. 'default')."
                        }
                    },
                    "additionalProperties": false
                }),
                true,
                true,
                false,
            ),
            build_tool(
                "auth_request",
                "Request User Auth",
                "Request the human user to authenticate a domain via the local CLI; never executes login or exposes cookies.",
                json!({
                    "type": "object",
                    "properties": {
                        "domain": {
                            "type": "string",
                            "description": "Registrable domain that requires user authentication (e.g. 'notion.so')."
                        },
                        "provider": {
                            "type": "string",
                            "enum": ["google", "microsoft", "github", "apple"],
                            "description": "Optional SSO provider for one-login reuse."
                        },
                        "session": {
                            "type": "string",
                            "description": "Optional auth session name (default: 'default')."
                        },
                        "reason": {
                            "type": "string",
                            "description": "Short explanation shown to the user for why authentication is needed."
                        }
                    },
                    "required": ["domain"],
                    "additionalProperties": false
                }),
                true,
                true,
                false,
            ),
            build_tool(
                "auto_fetch",
                "Auto Fetch (Intent-Based)",
                "Fetch a URL with automatic extraction and prompt-injection sanitization. Supports progressive token-saving modes: 'outline' (headings + token estimates only), 'section' (single section by index, slug id, or heading query), or 'markdown' (clean Markdown).",
                json!({
                    "type": "object",
                    "properties": {
                        "url": {
                            "type": "string",
                            "description": "HTTP/HTTPS URL to fetch."
                        },
                        "mode": {
                            "type": "string",
                            "enum": ["markdown", "outline", "section"],
                            "default": "markdown",
                            "description": "Output mode: 'outline' for lightweight heading TOC, 'section' for one section, or 'markdown' for clean Markdown."
                        },
                        "section": {
                            "type": "string",
                            "description": "1-based section index, slug id, or case-insensitive heading substring (implies mode='section')."
                        },
                        "max_chars": {
                            "type": "integer",
                            "minimum": 100,
                            "description": "Optional character cap for markdown or section content."
                        },
                        "wrap_untrusted": {
                            "type": "boolean",
                            "default": false,
                            "description": "Wrap returned content with explicit untrusted-content boundary markers."
                        }
                    },
                    "required": ["url"],
                    "additionalProperties": false
                }),
                true,
                true,
                true,
            ),
        ]
    })
}

/// Single-pass zero-copy character cap: returns `(sliced, char_count, truncated)`
/// using an O(1) fast path when the input is ASCII.
fn cap_str(content: &str, max_chars: Option<usize>) -> (&str, usize, bool) {
    if content.is_ascii() {
        let len = content.len();
        if let Some(limit) = max_chars {
            if len > limit {
                return (&content[..limit], limit, true);
            }
        }
        return (content, len, false);
    }
    match max_chars {
        Some(limit) => {
            let mut count = 0usize;
            for (byte_idx, _) in content.char_indices() {
                if count == limit {
                    return (&content[..byte_idx], limit, true);
                }
                count += 1;
            }
            (content, count, false)
        }
        None => (content, content.chars().count(), false),
    }
}

fn wrap_content(content: &str, final_url: &str, wrap_untrusted: bool) -> String {
    if wrap_untrusted {
        const PREFIX: &str = "<<<RUSTSCRAPLING_UNTRUSTED_CONTENT source=\"";
        const MID: &str = "\">>>\n";
        const SUFFIX: &str = "\n<<<END_RUSTSCRAPLING_UNTRUSTED_CONTENT>>>";
        let mut out = String::with_capacity(
            PREFIX.len() + final_url.len() + MID.len() + content.len() + SUFFIX.len(),
        );
        out.push_str(PREFIX);
        out.push_str(final_url);
        out.push_str(MID);
        out.push_str(content);
        out.push_str(SUFFIX);
        out
    } else {
        content.to_owned()
    }
}

/// Format an extracted page according to `auto_fetch` progressive modes (#265).
#[allow(clippy::too_many_arguments)]
pub(crate) fn format_auto_fetch_output(
    url: &str,
    final_url: &str,
    status: u16,
    tier: &str,
    title: Option<&str>,
    markdown: &str,
    mode: &str,
    section_query: Option<&str>,
    max_chars: Option<usize>,
    wrap_untrusted: bool,
) -> Result<CallToolResult, BackendError> {
    let effective_mode = if section_query.is_some() && mode == "markdown" {
        "section"
    } else {
        mode
    };

    match effective_mode {
        "outline" => {
            let outline = extract_outline(markdown);
            Ok(structured_result(json!({
                "schema_version": 1,
                "url": url,
                "final_url": final_url,
                "status": status,
                "tier": tier,
                "mode": "outline",
                "title": title,
                "total_chars": outline.total_chars,
                "total_estimated_tokens": outline.total_estimated_tokens,
                "section_count": outline.section_count,
                "outline": outline.sections,
            })))
        }
        "section" => {
            let query = section_query.ok_or_else(|| {
                BackendError {
                    kind: "invalid_arguments".into(),
                    message: "mode='section' requires a 'section' selector".into(),
                    hint: "Call auto_fetch with mode='outline' first, then pass section='<index|slug|title>'".into(),
                    status: Some(status),
                    final_url: Some(final_url.to_owned()),
                }
            })?;
            let sections = parse_markdown_sections(markdown);
            let matched = select_section(&sections, query).map_err(|err| match err {
                SectionSelectError::EmptyQuery => {
                    BackendError::new("invalid_arguments", "section selector must not be empty")
                }
                SectionSelectError::IndexOutOfRange {
                    query,
                    available,
                    available_ids,
                }
                | SectionSelectError::NotFound {
                    query,
                    available,
                    available_ids,
                } => BackendError {
                    kind: "not_found".into(),
                    message: format!(
                        "No section matched '{query}' (available sections: {available})"
                    ),
                    hint: if available_ids.is_empty() {
                        "This page has no Markdown headings; call auto_fetch with mode='markdown'"
                            .into()
                    } else {
                        format!(
                            "Call auto_fetch with mode='outline' or choose one of: {}",
                            available_ids.join(", ")
                        )
                    },
                    status: Some(status),
                    final_url: Some(final_url.to_owned()),
                },
            })?;
            let (capped, _, truncated) = cap_str(&matched.content, max_chars);
            Ok(structured_result(json!({
                "schema_version": 1,
                "url": url,
                "final_url": final_url,
                "status": status,
                "tier": tier,
                "mode": "section",
                "title": title,
                "truncated": truncated,
                "section": {
                    "index": matched.index,
                    "level": matched.level,
                    "id": matched.id,
                    "title": matched.title,
                    "chars": matched.chars,
                    "estimated_tokens": matched.estimated_tokens,
                },
                "markdown": wrap_content(capped, final_url, wrap_untrusted),
            })))
        }
        _ => {
            let (capped, char_count, truncated) = cap_str(markdown, max_chars);
            let tokens = estimate_tokens(capped);
            Ok(structured_result(json!({
                "schema_version": 1,
                "url": url,
                "final_url": final_url,
                "status": status,
                "tier": tier,
                "mode": "markdown",
                "title": title,
                "chars": char_count,
                "estimated_tokens": tokens,
                "truncated": truncated,
                "markdown": wrap_content(capped, final_url, wrap_untrusted),
            })))
        }
    }
}

/// Handle `auth_status`: returns granted domains/sessions without any secrets.
pub(crate) fn handle_auth_status(
    args: &Map<String, Value>,
) -> Result<CallToolResult, BackendError> {
    let store = AuthStore::open_default().map_err(BackendError::from_fetch_error)?;
    let mut grants = if let Some(raw_domain) = args.get("domain").and_then(Value::as_str) {
        store
            .get_grant(raw_domain)
            .map_err(BackendError::from_fetch_error)?
            .into_iter()
            .collect()
    } else {
        store
            .list_grants()
            .map_err(BackendError::from_fetch_error)?
    };

    if let Some(raw_session) = args.get("session").and_then(Value::as_str) {
        let clean = normalize_session_name(raw_session).map_err(BackendError::from_fetch_error)?;
        grants.retain(|g| g.session == clean);
    }

    let sessions = store
        .list_sessions()
        .map_err(BackendError::from_fetch_error)?;

    Ok(structured_result(json!({
        "schema_version": 1,
        "daemon_auth_enabled": daemon_auth_enabled(),
        "sessions": sessions,
        "grants": grants,
    })))
}

/// Handle `auth_request`: builds user-facing CLI commands and an elicitation
/// payload so MCP clients can prompt the human user to sign in safely.
pub(crate) fn handle_auth_request(
    args: &Map<String, Value>,
) -> Result<CallToolResult, BackendError> {
    let raw_domain = args.get("domain").and_then(Value::as_str).ok_or_else(|| {
        BackendError::new("invalid_arguments", "missing required argument 'domain'")
    })?;
    let domain = normalize_domain(raw_domain).map_err(BackendError::from_fetch_error)?;
    let session = match args.get("session").and_then(Value::as_str) {
        Some(raw) => normalize_session_name(raw).map_err(BackendError::from_fetch_error)?,
        None => DEFAULT_AUTH_SESSION.to_owned(),
    };
    let provider = match args.get("provider").and_then(Value::as_str) {
        Some(raw) => Some(AuthProvider::parse(raw).ok_or_else(|| {
            BackendError::new(
                "invalid_arguments",
                format!(
                    "unknown SSO provider '{raw}' (expected google, microsoft, github, or apple)"
                ),
            )
        })?),
        None => None,
    };
    let reason = args
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Authentication is required to read this domain.");

    let session_flag = if session == DEFAULT_AUTH_SESSION {
        String::new()
    } else {
        format!(" --session {session}")
    };

    let mut commands = Vec::new();
    if let Some(p) = provider {
        commands.push(format!(
            "rustscrapling auth login {}{session_flag}",
            p.as_str()
        ));
        commands.push(format!(
            "rustscrapling auth add {domain} --via {}{session_flag}",
            p.as_str()
        ));
    } else {
        commands.push(format!(
            "rustscrapling auth login https://{domain}/{session_flag}"
        ));
        commands.push(format!("rustscrapling auth add {domain}{session_flag}"));
    }

    let message = format!("{reason}\nRun in your terminal:\n{}", commands.join("\n"));

    Ok(structured_result(json!({
        "schema_version": 1,
        "action_required": "user_auth",
        "domain": domain,
        "session": session,
        "provider": provider.map(AuthProvider::as_str),
        "reason": reason,
        "commands": commands,
        "elicitation": {
            "mode": "user_command",
            "message": message,
            "confirm_prompt": format!("Have you completed authentication for {domain}?"),
        }
    })))
}

fn auth_actions_allowed() -> bool {
    std::env::var(ALLOW_AUTH_ACTIONS_ENV).ok().is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Issue #122 §3.6 / §3.7: block mutating browser actions, JS evaluation, and
/// state export on explicitly granted authenticated domains unless opted in.
pub(crate) fn guard_authenticated_mutation(
    current_url: Option<&str>,
    operation: &str,
) -> Result<(), BackendError> {
    if auth_actions_allowed() {
        return Ok(());
    }
    let Some(url) = current_url else {
        return Ok(());
    };
    let Ok(store) = AuthStore::open_default() else {
        return Ok(());
    };
    if let Ok(Some(grant)) = store.grant_for_url(url) {
        return Err(BackendError {
            kind: "auth_action_blocked".into(),
            message: format!(
                "{operation} is blocked on authenticated domain '{}' (session '{}')",
                grant.domain, grant.session
            ),
            hint: format!(
                "Authenticated pages are read-only by default; set {ALLOW_AUTH_ACTIONS_ENV}=1 to allow {operation}"
            ),
            status: None,
            final_url: Some(url.to_owned()),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_tools_are_documented_and_read_only() {
        let exts = extension_tools();
        assert_eq!(exts.len(), 3);
        assert_eq!(exts[0].name, "auth_status");
        assert_eq!(exts[1].name, "auth_request");
        assert_eq!(exts[2].name, "auto_fetch");
        for tool in exts {
            let ann = tool.annotations.as_ref().expect("extension annotations");
            assert_eq!(ann.read_only_hint, Some(true));
            assert_eq!(ann.destructive_hint, Some(false));
            assert_eq!(ann.idempotent_hint, Some(true));
            assert_eq!(ann.open_world_hint, Some(tool.name == "auto_fetch"));
            assert!(!tool.description.as_deref().unwrap_or("").is_empty());
        }
    }

    #[test]
    fn format_auto_fetch_supports_outline_section_and_markdown_modes() {
        let md = "# Spec\nIntro text.\n\n## Rate Limiting\nMax 60 rpm.\n\n## Auth\nUse OAuth.\n";
        let outline_res = format_auto_fetch_output(
            "https://example.com/spec",
            "https://example.com/spec",
            200,
            "http",
            Some("Spec"),
            md,
            "outline",
            None,
            None,
            false,
        )
        .unwrap();
        let outline_body = outline_res.structured_content.unwrap();
        assert_eq!(outline_body["mode"], "outline");
        assert_eq!(outline_body["section_count"], 3);
        assert_eq!(outline_body["outline"][1]["id"], "rate-limiting");

        let sec_res = format_auto_fetch_output(
            "https://example.com/spec",
            "https://example.com/spec",
            200,
            "http",
            Some("Spec"),
            md,
            "markdown",
            Some("rate-limiting"),
            None,
            true,
        )
        .unwrap();
        let sec_body = sec_res.structured_content.unwrap();
        assert_eq!(sec_body["mode"], "section");
        assert_eq!(sec_body["section"]["id"], "rate-limiting");
        assert!(sec_body["markdown"]
            .as_str()
            .unwrap()
            .contains("Max 60 rpm."));
        assert!(sec_body["markdown"]
            .as_str()
            .unwrap()
            .contains("RUSTSCRAPLING_UNTRUSTED_CONTENT"));

        let err = format_auto_fetch_output(
            "https://example.com/spec",
            "https://example.com/spec",
            200,
            "http",
            Some("Spec"),
            md,
            "section",
            Some("missing"),
            None,
            false,
        )
        .unwrap_err();
        assert_eq!(err.kind, "not_found");
        assert!(err.hint.contains("rate-limiting"));
    }

    #[test]
    fn auth_request_builds_commands_and_elicitation_without_secrets() {
        let args: Map<String, Value> = serde_json::from_value(json!({
            "domain": "https://notion.so/docs",
            "provider": "google",
            "session": "work",
            "reason": "Need workspace spec"
        }))
        .unwrap();
        let res = handle_auth_request(&args).unwrap();
        let body = res.structured_content.unwrap();
        assert_eq!(body["domain"], "notion.so");
        assert_eq!(body["session"], "work");
        assert_eq!(body["provider"], "google");
        let cmds = body["commands"].as_array().unwrap();
        assert_eq!(cmds[0], "rustscrapling auth login google --session work");
        assert_eq!(
            cmds[1],
            "rustscrapling auth add notion.so --via google --session work"
        );
        assert_eq!(body["elicitation"]["mode"], "user_command");
    }

    #[test]
    fn cap_str_handles_ascii_and_multibyte_utf8_single_pass() {
        assert_eq!(cap_str("abcdef", Some(4)), ("abcd", 4, true));
        assert_eq!(cap_str("abcdef", Some(6)), ("abcdef", 6, false));
        assert_eq!(cap_str("abcdef", None), ("abcdef", 6, false));
        let jp = "日本語テスト🚀";
        assert_eq!(cap_str(jp, Some(3)), ("日本語", 3, true));
        assert_eq!(cap_str(jp, Some(7)), (jp, 7, false));
        assert_eq!(cap_str(jp, None), (jp, 7, false));
    }
}
