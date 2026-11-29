//! Upstream `SessionManager` semantics through the MCP executor, plus the
//! Obscura timezone regression at the session boundary.
//!
//! Upstream `SessionManager` (scrapling/spiders/session.py) registers named
//! sessions, lists their IDs, looks them up, fetches through the named one and
//! closes them. RustScrapling's registry lives in the MCP backend
//! (`RuntimeBackend`), which manages both HTTP and browser sessions, so the
//! naming and error behaviour is what these tests pin down.

use rustscrapling_browser::{BrowserClient, ObscuraOptions};
use rustscrapling_mcp::RustScraplingMcp;
use serde_json::{json, Value};
use std::path::PathBuf;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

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

/// The typed error kind an MCP call reported, panicking if it succeeded.
fn error_kind(result: &rmcp::model::CallToolResult) -> String {
    assert_eq!(result.is_error, Some(true), "{result:?}");
    let parsed: Value = serde_json::from_str(&text(result)).expect("typed error JSON");
    parsed["error"]["kind"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

fn obscura_binary() -> Option<PathBuf> {
    let path = PathBuf::from(std::env::var_os("RUSTSCRAPLING_OBSCURA_PATH")?);
    assert!(
        path.is_file(),
        "RUSTSCRAPLING_OBSCURA_PATH={} is not a file",
        path.display()
    );
    Some(path)
}

/// One page that writes `navigator.language` into the DOM, so the locale the
/// page really sees is observable from the fetched body.
async fn serve() -> u16 {
    const BODY: &str = "<!doctype html><html><body><p id=\"lang\"></p><script>document.getElementById('lang').textContent = navigator.language;</script></body></html>";
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buffer = vec![0u8; 8192];
                let _ = stream.read(&mut buffer).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{BODY}",
                    BODY.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    port
}

/// `add` / `session_ids` / `get` / `__len__` / `__contains__` / `pop`.
#[tokio::test]
async fn session_manager_registers_lists_looks_up_and_closes_sessions() {
    let handler = RustScraplingMcp::default();
    for (id, ty) in [("alpha", "static"), ("beta", "static")] {
        let opened = call(
            &handler,
            "open_request_session",
            json!({ "session_id": id }),
        )
        .await;
        assert_eq!(opened.is_error, Some(false), "{opened:?}");
        assert_eq!(
            opened.structured_content.unwrap(),
            json!({ "session_id": id, "session_type": ty })
        );
    }

    // add() rejects a duplicate ID instead of replacing the session.
    let duplicate = call(
        &handler,
        "open_request_session",
        json!({ "session_id": "alpha" }),
    )
    .await;
    assert_eq!(error_kind(&duplicate), "duplicate_session");
    assert!(text(&duplicate).contains("alpha"), "{}", text(&duplicate));

    // session_ids: both registrations are visible, list ordering is stable.
    let listed = call(&handler, "list_sessions", json!({})).await;
    assert_eq!(listed.is_error, Some(false), "{listed:?}");
    let sessions = listed.structured_content.unwrap()["result"].clone();
    let ids: Vec<&str> = sessions
        .as_array()
        .expect("result list")
        .iter()
        .map(|session| session["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["alpha", "beta"]);
    assert_eq!(sessions.as_array().unwrap().len(), 2);

    // get(): a known ID resolves, an unknown one lists what is available.
    let fetched = call(
        &handler,
        "session_make_request",
        json!({ "session_id": "beta", "url": "http://127.0.0.1:9/", "timeout": 1, "retries": 1 }),
    )
    .await;
    assert_ne!(
        error_kind(&fetched),
        "session_not_found",
        "beta must resolve: {fetched:?}"
    );
    let missing = call(
        &handler,
        "session_make_request",
        json!({ "session_id": "gamma", "url": "http://127.0.0.1:9/" }),
    )
    .await;
    assert_eq!(error_kind(&missing), "session_not_found");
    assert!(
        text(&missing).contains("list_sessions"),
        "{}",
        text(&missing)
    );

    // pop()/remove(): the close removes exactly one registration.
    let closed = call(&handler, "close_session", json!({ "session_id": "alpha" })).await;
    assert_eq!(closed.is_error, Some(false), "{closed:?}");
    assert!(text(&closed).contains("alpha"));
    let closed = call(&handler, "close_session", json!({ "session_id": "alpha" })).await;
    assert_eq!(error_kind(&closed), "session_not_found");
    let listed = call(&handler, "list_sessions", json!({})).await;
    let ids: Vec<String> = listed.structured_content.unwrap()["result"]
        .as_array()
        .expect("result list")
        .iter()
        .map(|session| session["session_id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids, ["beta"]);
    call(&handler, "close_session", json!({ "session_id": "beta" })).await;
    let listed = call(&handler, "list_sessions", json!({})).await;
    assert_eq!(listed.structured_content.unwrap()["result"], json!([]));
}

/// `fetch` picks the engine from the registered session, not from the caller.
#[tokio::test]
async fn session_fetch_rejects_a_session_of_the_wrong_engine() {
    let handler = RustScraplingMcp::default();
    call(
        &handler,
        "open_request_session",
        json!({ "session_id": "static" }),
    )
    .await;
    let result = call(
        &handler,
        "browser_fetch",
        json!({ "session_id": "static", "url": "http://127.0.0.1:9/" }),
    )
    .await;
    assert_eq!(error_kind(&result), "session_type");
    call(&handler, "close_session", json!({ "session_id": "static" })).await;
}

/// Obscura v0.2.7 accepts `Emulation.setTimezoneOverride` and ignores it.
/// `browser_open` must fail with a typed protocol error and leave no session
/// behind rather than reporting a session whose `timezone_id` is a lie.
#[tokio::test(flavor = "multi_thread")]
async fn browser_open_rejects_the_timezone_obscura_ignores() {
    let Some(path) = obscura_binary() else {
        eprintln!("Obscura unavailable; set RUSTSCRAPLING_OBSCURA_PATH to run this test");
        return;
    };
    let browser = BrowserClient::launch_obscura(ObscuraOptions::new(path))
        .await
        .expect("launch Obscura");
    let handler = RustScraplingMcp::default();
    let result = call(
        &handler,
        "browser_open",
        json!({
            "session_id": "tz",
            "cdp_url": browser.cdp_endpoint(),
            "timezone_id": "Pacific/Kiritimati"
        }),
    )
    .await;
    assert_eq!(error_kind(&result), "browser_protocol");
    assert!(
        text(&result).contains("setTimezoneOverride"),
        "{}",
        text(&result)
    );
    let listed = call(&handler, "list_sessions", json!({})).await;
    assert_eq!(listed.structured_content.unwrap()["result"], json!([]));
    browser.shutdown().await.expect("shutdown");
}

/// `construct_proxy_dict`: authenticated proxies need an upstream-style
/// `{server, username, password}` dictionary. RustScrapling rejects that half
/// of the contract with a typed error instead of dropping the credentials.
#[tokio::test]
async fn proxy_dictionary_authentication_is_a_typed_unsupported_error() {
    let handler = RustScraplingMcp::default();
    let result = call(
        &handler,
        "browser_open",
        json!({
            "session_id": "proxy",
            "executable_path": std::env::current_exe().unwrap(),
            "proxy": { "server": "http://127.0.0.1:9", "username": "u", "password": "p" }
        }),
    )
    .await;
    assert_eq!(error_kind(&result), "unsupported_option");
    assert!(text(&result).contains("proxy"), "{}", text(&result));
}

/// The same path with a setting Obscura implements: no false error.
#[tokio::test(flavor = "multi_thread")]
async fn browser_open_accepts_the_settings_obscura_supports() {
    let Some(path) = obscura_binary() else {
        eprintln!("Obscura unavailable; set RUSTSCRAPLING_OBSCURA_PATH to run this test");
        return;
    };
    let port = serve().await;
    let browser = BrowserClient::launch_obscura(ObscuraOptions::new(path))
        .await
        .expect("launch Obscura");
    let handler = RustScraplingMcp::default();
    let opened = call(
        &handler,
        "browser_open",
        json!({
            "session_id": "locale",
            "cdp_url": browser.cdp_endpoint(),
            "locale": "de-DE"
        }),
    )
    .await;
    assert_eq!(opened.is_error, Some(false), "{opened:?}");
    let fetched = call(
        &handler,
        "browser_fetch",
        json!({
            "session_id": "locale",
            "url": format!("http://127.0.0.1:{port}/"),
            "extraction_type": "text"
        }),
    )
    .await;
    assert_eq!(fetched.is_error, Some(false), "{fetched:?}");
    let body = fetched.structured_content.unwrap()["content"][0]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(body.contains("de-DE"), "{body}");
    call(&handler, "close_session", json!({ "session_id": "locale" })).await;
    browser.shutdown().await.expect("shutdown");
}

/// A mock CDP browser that answers what `browser_open` and `browser_fetch`
/// need and counts the WebSocket clients that connected to it, so a test can
/// tell whether a second browser was started.
async fn counting_mock_cdp() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use futures_util::{SinkExt, StreamExt};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let connections = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&connections);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let Ok(mut socket) = accept_async(stream).await else {
                    return;
                };
                let mut last_url = "about:blank".to_owned();
                while let Some(Ok(message)) = socket.next().await {
                    let Message::Text(text) = message else {
                        continue;
                    };
                    let Ok(command) = serde_json::from_str::<Value>(&text) else {
                        return;
                    };
                    let method = command["method"].as_str().unwrap_or_default().to_owned();
                    let result = match method.as_str() {
                        "Target.createTarget" => json!({"targetId": "mock-tab"}),
                        "Target.attachToTarget" => json!({"sessionId": "mock-session"}),
                        "Page.navigate" => {
                            last_url = command["params"]["url"]
                                .as_str()
                                .unwrap_or_default()
                                .to_owned();
                            json!({})
                        }
                        "Page.getFrameTree" => json!({"frameTree": {"frame": {"url": last_url}}}),
                        "DOM.getDocument" => json!({"root": {
                            "nodeId": 1, "backendNodeId": 1, "nodeType": 9, "nodeName": "#document",
                            "localName": "", "nodeValue": ""
                        }}),
                        "DOM.getOuterHTML" => json!({"outerHTML": "<html><body><main><p>Mock CDP \
                            page for the session start gate, with enough visible text that the \
                            ladder keeps it as the answer.</p></main></body></html>"}),
                        _ => json!({}),
                    };
                    if socket
                        .send(Message::Text(
                            json!({"id": command["id"], "result": result})
                                .to_string()
                                .into(),
                        ))
                        .await
                        .is_err()
                    {
                        return;
                    }
                    if method == "Page.navigate" {
                        for event in [
                            json!({"method":"Network.responseReceived","sessionId":"mock-session","params":{
                                "requestId":"doc","type":"Document","response":{
                                    "url":last_url,"status":200,"mimeType":"text/html",
                                    "headers":{"Content-Type":"text/html"}}}}),
                            json!({"method":"Page.frameNavigated","sessionId":"mock-session","params":{
                                "frame":{"id":"main","url":last_url}}}),
                            json!({"method":"Page.loadEventFired","sessionId":"mock-session","params":{"timestamp":1}}),
                        ] {
                            if socket
                                .send(Message::Text(event.to_string().into()))
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                }
            });
        }
    });
    (endpoint, connections)
}

/// `AsyncStealthySession.start`/`StealthySession.start` refuse a second start
/// with `RuntimeError("Session has been already started")` and touch nothing,
/// so a duplicate `session_id` must be refused *before* a second browser
/// starts. The mock counts CDP clients: a launch would add one.
#[tokio::test(flavor = "multi_thread")]
async fn browser_open_rejects_a_duplicate_session_before_launching_a_second_browser() {
    use std::sync::atomic::Ordering;
    let (endpoint, connections) = counting_mock_cdp().await;
    let handler = RustScraplingMcp::default();
    let opened = call(
        &handler,
        "browser_open",
        json!({"session_id": "dup", "cdp_url": endpoint}),
    )
    .await;
    assert_eq!(opened.is_error, Some(false), "{opened:?}");
    assert_eq!(connections.load(Ordering::SeqCst), 1);

    let duplicate = call(
        &handler,
        "browser_open",
        json!({"session_id": "dup", "cdp_url": endpoint}),
    )
    .await;
    assert_eq!(error_kind(&duplicate), "duplicate_session");
    assert!(text(&duplicate).contains("'dup'"), "{}", text(&duplicate));
    // The refused call never reached the endpoint: no second launch happened.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        connections.load(Ordering::SeqCst),
        1,
        "a duplicate browser_open must not start another browser"
    );

    // The registered session is untouched and still serves a fetch.
    let fetched = call(
        &handler,
        "browser_fetch",
        json!({"session_id": "dup", "url": "http://example.test/", "extraction_type": "text"}),
    )
    .await;
    assert_eq!(fetched.is_error, Some(false), "{fetched:?}");
    call(&handler, "close_session", json!({"session_id": "dup"})).await;
}

/// `close()` resets the session to not-started, so `start()` succeeds again
/// (upstream `_base.py`: `playwright = None`, `_is_alive = False`). In this
/// port the registration is the started session: closing it frees the ID.
#[tokio::test(flavor = "multi_thread")]
async fn browser_open_after_close_session_starts_a_new_session() {
    use std::sync::atomic::Ordering;
    let (endpoint, connections) = counting_mock_cdp().await;
    let handler = RustScraplingMcp::default();
    let opened = call(
        &handler,
        "browser_open",
        json!({"session_id": "again", "cdp_url": endpoint}),
    )
    .await;
    assert_eq!(opened.is_error, Some(false), "{opened:?}");
    let closed = call(&handler, "close_session", json!({"session_id": "again"})).await;
    assert_eq!(closed.is_error, Some(false), "{closed:?}");

    let reopened = call(
        &handler,
        "browser_open",
        json!({"session_id": "again", "cdp_url": endpoint}),
    )
    .await;
    assert_eq!(reopened.is_error, Some(false), "{reopened:?}");
    assert_eq!(connections.load(Ordering::SeqCst), 2);

    // The re-started session owns a fresh page that still fetches.
    let fetched = call(
        &handler,
        "browser_fetch",
        json!({"session_id": "again", "url": "http://example.test/next", "extraction_type": "text"}),
    )
    .await;
    assert_eq!(fetched.is_error, Some(false), "{fetched:?}");
    let body = fetched.structured_content.unwrap()["content"][0]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(body.contains("Mock CDP page"), "{body}");
    call(&handler, "close_session", json!({"session_id": "again"})).await;
}
