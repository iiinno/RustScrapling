//! Deterministic localhost MCP test for Issue #127:
//! Connection refused without a proxy returns a host-check hint (not a proxy
//! hint) immediately without wasting 2 seconds on retries.

use std::net::TcpListener;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustscrapling_mcp::{RuntimeBackend, RustScraplingMcp};
use serde_json::{json, Map, Value};

#[tokio::test]
async fn make_request_connection_refused_without_proxy_gives_host_hint_without_retry_delay() {
    let port = {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.local_addr().expect("addr").port()
    };
    let mcp = RustScraplingMcp::with_backend(Arc::new(RuntimeBackend::new()));
    let args: Map<String, Value> = json!({"url": format!("http://127.0.0.1:{port}/")})
        .as_object()
        .cloned()
        .unwrap();

    let started = Instant::now();
    let res = mcp
        .execute_tool("make_request", args)
        .await
        .expect("execute_tool");
    let elapsed = started.elapsed();

    assert_eq!(res.is_error, Some(true));
    assert!(
        elapsed < Duration::from_secs(1),
        "connection refused without proxy must not spend 2s retrying (took {elapsed:?})"
    );
    let text = res
        .content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.as_str())
        .unwrap_or("{}");
    let val: Value = serde_json::from_str(text).expect("error JSON");
    assert_eq!(val["error"]["kind"], "connection_refused", "{val}");
    let hint = val["error"]["hint"]
        .as_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    assert!(
        !hint.contains("proxy"),
        "hint must not recommend proxy when no proxy was used: {hint}"
    );
    assert!(
        hint.contains("host") || hint.contains("port") || hint.contains("reachable"),
        "hint should tell user to check target host/port: {hint}"
    );
}
