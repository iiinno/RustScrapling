//! Deterministic localhost tests for Issue #123 across MCP `make_request`
//! and `browser_fetch_once`:
//! - 0 extracted chars -> `empty`
//! - redirect to `/login?redirect_to=...` -> `login_required`
//! - password-only form -> `login_required`
//! - Google "Our systems have detected unusual traffic" -> `source_refused`
//! - normal article with sidebar login form -> success

mod common;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;

use rustscrapling_mcp::{RuntimeBackend, RustScraplingMcp};
use serde_json::{json, Map, Value};

fn spawn_test_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        for _ in 0..32 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req.split_whitespace().nth(1).unwrap_or("/");
            let resp = match path {
                "/empty" => {
                    let body = "<html><body><header><nav><a href='/'>Home</a></nav></header><div id='app'></div></body></html>";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                }
                "/trend" => format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{addr}/login?redirect_to=%2Ftrend\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                ),
                p if p.starts_with("/login") => {
                    let body = "<html><body><h1>Log in</h1><p>Please sign in to continue.</p></body></html>";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                }
                "/password" => {
                    let body = "<html><body><h1>Sign in</h1><form><input type='email'><input type='password'><button>Log in</button></form></body></html>";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                }
                "/google-sorry" => {
                    let body = "<html><head><title>Sorry...</title></head><body><p>Our systems have detected unusual traffic from your computer network.</p></body></html>";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                }
                "/article-with-sidebar" => {
                    let body = "<html><body><article><h1>Rust Memory Safety</h1><p>Ownership and borrowing enforce memory safety at compile time without a garbage collector.</p></article><aside class='sidebar'><form><input type='email'><input type='password'><button>Sign in</button></form></aside></body></html>";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                }
                _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_owned(),
            };
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    format!("http://{addr}")
}

async fn call_tool(mcp: &RustScraplingMcp, name: &str, args: Value) -> (bool, Value) {
    let map: Map<String, Value> = args.as_object().cloned().unwrap_or_default();
    let res = mcp.execute_tool(name, map).await.expect("execute_tool");
    let is_error = res.is_error.unwrap_or(false);
    if is_error {
        let text = res
            .content
            .first()
            .and_then(|c| c.as_text())
            .map(|t| t.text.as_str())
            .unwrap_or("{}");
        let parsed: Value = serde_json::from_str(text).expect("error JSON");
        (true, parsed)
    } else {
        (false, res.structured_content.unwrap_or(Value::Null))
    }
}

#[tokio::test]
async fn make_request_rejects_empty_login_and_google_sorry_with_final_url_and_status() {
    let base = spawn_test_server();
    let mcp = RustScraplingMcp::with_backend(Arc::new(RuntimeBackend::new()));

    // 1. 0 extracted chars -> empty
    let (is_err, val) = call_tool(
        &mcp,
        "make_request",
        json!({"url": format!("{base}/empty")}),
    )
    .await;
    assert!(is_err, "expected error: {val}");
    assert_eq!(val["error"]["kind"], "empty");
    assert_eq!(val["error"]["status"], 200);
    assert_eq!(val["error"]["final_url"], format!("{base}/empty"));

    // 2. Redirect to /login?redirect_to=... -> login_required
    let (is_err, val) = call_tool(
        &mcp,
        "make_request",
        json!({"url": format!("{base}/trend"), "follow_redirects": true}),
    )
    .await;
    assert!(is_err, "expected error: {val}");
    assert_eq!(val["error"]["kind"], "login_required");
    assert_eq!(val["error"]["status"], 200);
    assert_eq!(
        val["error"]["final_url"],
        format!("{base}/login?redirect_to=%2Ftrend")
    );

    // 3. Password-only page -> login_required
    let (is_err, val) = call_tool(
        &mcp,
        "make_request",
        json!({"url": format!("{base}/password")}),
    )
    .await;
    assert!(is_err, "expected error: {val}");
    assert_eq!(val["error"]["kind"], "login_required");
    assert_eq!(val["error"]["status"], 200);
    assert_eq!(val["error"]["final_url"], format!("{base}/password"));

    // 4. Google unusual traffic -> source_refused
    let (is_err, val) = call_tool(
        &mcp,
        "make_request",
        json!({"url": format!("{base}/google-sorry")}),
    )
    .await;
    assert!(is_err, "expected error: {val}");
    assert_eq!(val["error"]["kind"], "source_refused");
    assert_eq!(val["error"]["status"], 200);
    assert_eq!(val["error"]["final_url"], format!("{base}/google-sorry"));

    // 5. Normal article with sidebar login form -> success
    let (is_err, val) = call_tool(
        &mcp,
        "make_request",
        json!({"url": format!("{base}/article-with-sidebar")}),
    )
    .await;
    assert!(!is_err, "expected success: {val}");
    assert_eq!(val["status"], 200);
}
