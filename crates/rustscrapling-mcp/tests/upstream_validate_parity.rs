//! Upstream `_validators.validate` / `validate_fetch` at the MCP boundary.
//!
//! Pinned source (`scrapling/engines/_browsers/_validators.py`): the removed
//! `capture_xhr` option is refused with `TypeError("capture_xhr was removed;
//! use record_requests=True and session.network.")` before anything else, the
//! remaining options are type-checked against `PlaywrightConfig`/
//! `StealthConfig`, and `StealthConfig.__post_init__` raises the request
//! timeout to 60 s for `solve_cloudflare`.
//!
//! Each case below points at a dead CDP endpoint, so a connection error would
//! be the reported failure if the check ran after the browser was reached:
//! the error kind proves the order.

use rustscrapling_mcp::RustScraplingMcp;
use serde_json::{json, Value};

async fn call(server: &RustScraplingMcp, tool: &str, args: Value) -> rmcp::model::CallToolResult {
    server
        .execute_tool(tool, args.as_object().unwrap().clone())
        .await
        .unwrap()
}

fn text(result: &rmcp::model::CallToolResult) -> String {
    serde_json::to_value(&result.content[0]).unwrap()["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

fn error_kind(result: &rmcp::model::CallToolResult) -> String {
    assert_eq!(result.is_error, Some(true), "{result:?}");
    let parsed: Value = serde_json::from_str(&text(result)).expect("typed error JSON");
    parsed["error"]["kind"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// Nothing listens here, so reaching the browser would be `browser_io`.
const DEAD_CDP: &str = "ws://127.0.0.1:9/devtools/browser/none";

/// Upstream `validate`/`validate_fetch`: `capture_xhr` was removed and names
/// its replacement, whether it is true or false (the check is presence).
#[tokio::test]
async fn the_removed_capture_xhr_option_is_refused_by_name() {
    let mcp = RustScraplingMcp::default();
    for (tool, base) in [
        ("browser_open", json!({"cdp_url": DEAD_CDP})),
        (
            "browser_fetch_once",
            json!({"url": "http://example.test/", "cdp_url": DEAD_CDP}),
        ),
        (
            "browser_fetch",
            json!({"url": "http://example.test/", "session_id": "none"}),
        ),
    ] {
        for removed in [json!(true), json!(false)] {
            let mut args = base.clone();
            args["capture_xhr"] = removed.clone();
            let result = call(&mcp, tool, args).await;
            // A typed `invalid_arguments`, not the schema's "unknown argument":
            // upstream raises this from `validate` before the model is used.
            assert_eq!(
                error_kind(&result),
                "invalid_arguments",
                "{tool}: {removed}"
            );
            assert!(
                text(&result).contains(
                    "capture_xhr was removed; use record_requests=True and session.network."
                ),
                "{tool}: {}",
                text(&result)
            );
        }
    }
}

/// The options the MCP input schema accepts without bounds (a negative
/// `wait`/`timeout`) are refused by the config model, before a browser exists.
#[tokio::test]
async fn out_of_range_config_values_are_refused_before_the_browser() {
    let mcp = RustScraplingMcp::default();
    for (tool, args, needle) in [
        (
            "browser_fetch_once",
            json!({"url": "http://example.test/", "cdp_url": DEAD_CDP, "wait": -1}),
            "'wait' must be a nonnegative number",
        ),
        (
            "browser_fetch_once",
            json!({"url": "http://example.test/", "cdp_url": DEAD_CDP, "timeout": -0.5}),
            "'timeout' must be a nonnegative number",
        ),
        // `browser_fetch` validates its overrides before it looks the session
        // up, exactly like `validate_fetch(kwargs, session, model)`.
        (
            "browser_fetch",
            json!({"url": "http://example.test/", "session_id": "none", "wait": -1}),
            "'wait' must be a nonnegative number",
        ),
    ] {
        let result = call(&mcp, tool, args).await;
        assert_eq!(error_kind(&result), "invalid_arguments", "{tool}");
        assert!(text(&result).contains(needle), "{tool}: {}", text(&result));
    }
}

/// Upstream keeps msgspec's `forbid_unknown_fields=False`, but the MCP tool
/// schema only declares the surface upstream's MCP server exposes: a config
/// field outside it is a typed refusal, never a silently ignored option.
#[tokio::test]
async fn a_config_field_outside_the_tool_schema_is_a_typed_refusal() {
    let mcp = RustScraplingMcp::default();
    for (tool, args, field) in [
        (
            "browser_open",
            json!({"cdp_url": DEAD_CDP, "max_pages": 2}),
            "max_pages",
        ),
        (
            "browser_fetch_once",
            json!({"url": "http://example.test/", "cdp_url": DEAD_CDP, "init_script": "/tmp/init.js"}),
            "init_script",
        ),
        (
            "browser_fetch",
            json!({"url": "http://example.test/", "session_id": "none", "extra_flags": ["--no-sandbox"]}),
            "extra_flags",
        ),
    ] {
        let result = call(&mcp, tool, args).await;
        assert_eq!(error_kind(&result), "invalid_arguments", "{tool}");
        assert!(text(&result).contains(field), "{tool}: {}", text(&result));
    }
}
