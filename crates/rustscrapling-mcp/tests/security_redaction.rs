//! Plan 7.1 / G-11 / D-023: MCP tool output never carries a credential, and
//! hostile servers end in typed errors inside the caller's time budget.
//!
//! The values below are the ones an MCP client would see in a tool result:
//! proxy credentials, `Authorization`/`Cookie` values, URL userinfo and
//! token-shaped query parameters. They must never appear in an error message,
//! and `list_sessions` must not echo a session's proxy or CDP endpoint.

use rustscrapling_mcp::{NetworkPolicy, RuntimeBackend, RustScraplingMcp};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const PROXY_USER: &str = "proxy-alice";
const PROXY_CREDENTIAL: &str = "hunter2-proxy-credential";
const AUTH_TOKEN: &str = "bearer-value-9c1d";
const COOKIE_VALUE: &str = "session-value-88b2";
const QUERY_TOKEN: &str = "query-value-58ae";

const FORBIDDEN: [&str; 5] = [
    PROXY_USER,
    PROXY_CREDENTIAL,
    AUTH_TOKEN,
    COOKIE_VALUE,
    QUERY_TOKEN,
];

async fn call(server: &RustScraplingMcp, tool: &str, args: Value) -> rmcp::model::CallToolResult {
    let arguments = args.as_object().unwrap().clone();
    server.execute_tool(tool, arguments).await.unwrap()
}

fn text(result: &rmcp::model::CallToolResult) -> String {
    let content = serde_json::to_value(&result.content[0]).unwrap();
    content["text"].as_str().unwrap_or_default().to_owned()
}

fn assert_redacted(label: &str, output: &str) {
    for value in FORBIDDEN {
        assert!(!output.contains(value), "{label} leaked {value}");
    }
}

/// A loopback port with nothing listening on it.
async fn closed_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    port
}

fn exposed() -> RustScraplingMcp {
    RustScraplingMcp::with_backend(Arc::new(RuntimeBackend::with_policy(NetworkPolicy {
        block_private: true,
        allowed_internal_hosts: Vec::new(),
    })))
}

/// A single header field of 4 MiB, which no header limit accepts.
async fn oversized_header_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buffer = [0u8; 4096];
                if socket.read(&mut buffer).await.is_err() {
                    return;
                }
                let _ = socket.write_all(b"HTTP/1.1 200 OK\r\n").await;
                let _ = socket.write_all(b"X-Huge: ").await;
                let chunk = vec![b'a'; 32 * 1024];
                for _ in 0..128 {
                    if socket.write_all(&chunk).await.is_err() {
                        return;
                    }
                }
                let _ = socket.write_all(b"\r\nContent-Length: 0\r\n\r\n").await;
            });
        }
    });
    format!("http://{address}")
}

/// Accepts the connection and never answers (slowloris).
async fn stalled_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(10)).await;
                drop(socket);
            });
        }
    });
    format!("http://{address}")
}

#[tokio::test]
async fn proxy_and_request_credentials_never_appear_in_tool_output() {
    let port = closed_port().await;
    let handler = RustScraplingMcp::default();
    let proxy = format!("http://{PROXY_USER}:{PROXY_CREDENTIAL}@127.0.0.1:{port}");
    let auth = format!("Bearer {AUTH_TOKEN}");
    let cookie = format!("sid={COOKIE_VALUE}");
    let result = call(
        &handler,
        "make_request",
        json!({
            "url": "http://example.invalid/private",
            "proxy": proxy,
            "proxy_auth": {"username": PROXY_USER, "password": PROXY_CREDENTIAL},
            "auth": {"username": PROXY_USER, "password": PROXY_CREDENTIAL},
            "headers": {"Authorization": auth, "Cookie": cookie},
            "timeout": 1,
            "retries": 1,
            "retry_delay": 0
        }),
    )
    .await;
    assert_eq!(result.is_error, Some(true), "{result:?}");
    assert_redacted("make_request", &text(&result));

    // Sessions keep their proxy for later requests; neither the listing nor a
    // failing request through it may echo the credential.
    let opened = call(
        &handler,
        "open_request_session",
        json!({"session_id": "cred", "proxy": proxy}),
    )
    .await;
    assert_eq!(opened.is_error, Some(false), "{opened:?}");
    assert_redacted("open_request_session", &text(&opened));
    let listed = call(&handler, "list_sessions", json!({})).await;
    let sessions = serde_json::to_string(&listed.structured_content).unwrap();
    assert_redacted("list_sessions", &sessions);
    let failed = call(
        &handler,
        "session_make_request",
        json!({
            "session_id": "cred",
            "url": "http://example.invalid/private",
            "headers": {"Authorization": auth, "Cookie": cookie},
            "timeout": 1,
            "retries": 1,
            "retry_delay": 0
        }),
    )
    .await;
    assert_eq!(failed.is_error, Some(true), "{failed:?}");
    assert_redacted("session_make_request", &text(&failed));
    call(&handler, "close_session", json!({"session_id": "cred"})).await;
}

#[tokio::test]
async fn url_userinfo_and_token_queries_never_appear_in_tool_output() {
    let handler = RustScraplingMcp::default();
    let port = closed_port().await;
    let credential_url = format!("http://{PROXY_USER}:{PROXY_CREDENTIAL}@127.0.0.1:{port}/private");
    let result = call(
        &handler,
        "make_request",
        json!({"url": credential_url, "retries": 1, "retry_delay": 0}),
    )
    .await;
    assert_eq!(result.is_error, Some(true), "{result:?}");
    assert_redacted("url userinfo", &text(&result));

    let token_url = format!("http://127.0.0.1:{port}/private?access_token={QUERY_TOKEN}");
    let result = call(
        &handler,
        "make_request",
        json!({"url": token_url, "retries": 1, "retry_delay": 0}),
    )
    .await;
    assert_eq!(result.is_error, Some(true), "{result:?}");
    assert_redacted("transport failure", &text(&result));

    // The policy refusal names the host only, never the URL.
    let result = call(
        &exposed(),
        "make_request",
        json!({"url": token_url, "retries": 1, "retry_delay": 0}),
    )
    .await;
    assert_eq!(result.is_error, Some(true), "{result:?}");
    let message = text(&result);
    assert!(message.contains("blocked_by_policy"), "{message}");
    assert_redacted("policy refusal", &message);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hostile_servers_end_in_typed_errors_within_the_budget() {
    let handler = RustScraplingMcp::default();
    let started = Instant::now();
    let url = oversized_header_server().await;
    let result = call(
        &handler,
        "make_request",
        json!({"url": url, "timeout": 5, "retries": 1, "retry_delay": 0}),
    )
    .await;
    assert_eq!(result.is_error, Some(true), "{result:?}");
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(20), "{elapsed:?}");

    let started = Instant::now();
    let url = stalled_server().await;
    let result = call(
        &handler,
        "make_request",
        json!({"url": url, "timeout": 0.3, "retries": 1, "retry_delay": 0}),
    )
    .await;
    assert_eq!(result.is_error, Some(true), "{result:?}");
    let message = text(&result);
    assert!(message.contains("timeout"), "{message}");
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
}
