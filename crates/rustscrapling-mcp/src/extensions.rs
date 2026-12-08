//! RustScrapling-native MCP extension tools (beyond upstream Scrapling's pinned
//! 16-tool `tools.json` catalog):
//! - `auth_status`: read-only summary of granted domains/sessions (never cookie values)
//! - `auth_request`: returns user CLI commands + elicitation payload for login (#122 M3)
//! - Authenticated-domain mutation guard for `browser_actions`, `browser_evaluate`,
//!   and `browser_save_state` (#122 §3.6 / §3.7).

use std::sync::{Arc, OnceLock};

use rmcp::model::{CallToolResult, ContentBlock, Tool, ToolAnnotations};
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
    let text = value.to_string();
    let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
    result.structured_content = Some(value);
    result
}

fn build_tool(
    name: &str,
    title: &str,
    description: &str,
    input_schema: Value,
    read_only: bool,
) -> Tool {
    let schema = input_schema
        .as_object()
        .expect("extension tool inputSchema must be a JSON object")
        .clone();
    let mut annotations = ToolAnnotations::default();
    annotations.read_only_hint = Some(read_only);
    annotations.destructive_hint = Some(!read_only);
    annotations.open_world_hint = Some(false);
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
            ),
        ]
    })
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
        assert_eq!(exts.len(), 2);
        assert_eq!(exts[0].name, "auth_status");
        assert_eq!(exts[1].name, "auth_request");
        for tool in exts {
            assert_eq!(
                tool.annotations.as_ref().unwrap().read_only_hint,
                Some(true)
            );
            assert!(!tool.description.as_deref().unwrap_or("").is_empty());
        }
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
}
