//! Helpers shared by the MCP integration test binaries.
//!
//! Every binary that declares `mod common;` compiles its own copy, so a helper
//! one binary does not call is still dead code there.
#![allow(dead_code)]

use rmcp::model::CallToolResult;
use serde_json::Value;

/// The text block a tool result carries.
pub fn text(result: &CallToolResult) -> String {
    serde_json::to_value(&result.content[0]).unwrap()["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// The typed error kind an MCP call reported, panicking if it succeeded.
pub fn error_kind(result: &CallToolResult) -> String {
    assert_eq!(result.is_error, Some(true), "{result:?}");
    let parsed: Value = serde_json::from_str(&text(result)).expect("typed error JSON");
    parsed["error"]["kind"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}
