//! Obscura (Rust headless CDP browser) through the MCP executor.
//!
//! These tests run only when `RUSTSCRAPLING_OBSCURA_PATH` points at an Obscura
//! executable (pinned v0.2.7 in CI). Without it they print a skip note and
//! return, so the default workspace run stays independent of a 75 MiB download.
//! The Chrome-only suites in `session_reuse_chrome_e2e.rs` and
//! `browser_options.rs` keep their own opt-in; nothing there is disabled.
//!
//!   RUSTSCRAPLING_OBSCURA_PATH=/path/obscura \
//!     cargo test -p rustscrapling-mcp --test obscura_cdp_e2e
use rustscrapling_browser::{BrowserClient, ObscuraOptions};
use rustscrapling_mcp::RustScraplingMcp;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const PAGE: &str = r#"<!doctype html><html><body><main>
<h1 id="title">Obscura MCP</h1><p id="js"></p>
<script>localStorage.setItem('token', 'obscura-initial');
document.getElementById('js').textContent = 'rendered-by-js';</script>
</main></body></html>"#;

fn obscura_path() -> Option<std::path::PathBuf> {
    let path = std::path::PathBuf::from(std::env::var_os("RUSTSCRAPLING_OBSCURA_PATH")?);
    // A configured path that is not a usable file is a misconfiguration, not a
    // reason to skip silently.
    assert!(
        path.is_file(),
        "RUSTSCRAPLING_OBSCURA_PATH={} is not a file",
        path.display()
    );
    Some(path)
}

/// Serve one fixed page on loopback; returns the port.
async fn serve() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buffer = vec![0u8; 8192];
                let size = stream.read(&mut buffer).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..size]).to_string();
                let path = request.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let body = if path.starts_with("/favicon") {
                    String::new()
                } else {
                    PAGE.to_owned()
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nSet-Cookie: obscura_session=private; Path=/\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    port
}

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

/// Launch the browser under test and hand its CDP endpoint to the MCP server,
/// which attaches with `cdp_url` exactly as it would to an operator-managed
/// Chrome. The launcher itself is the code path `--obscura-path` uses.
async fn start_obscura(path: std::path::PathBuf) -> BrowserClient {
    BrowserClient::launch_obscura(ObscuraOptions::new(path))
        .await
        .expect("Obscura must start and publish its ready file")
}

fn skip(test: &str) {
    eprintln!("{test}: skipped (set RUSTSCRAPLING_OBSCURA_PATH to an Obscura executable)");
}

#[tokio::test(flavor = "multi_thread")]
async fn fetch_once_renders_javascript() {
    let Some(path) = obscura_path() else {
        return skip("fetch_once_renders_javascript");
    };
    let port = serve().await;
    let browser = start_obscura(path).await;
    let handler = RustScraplingMcp::default();
    let fetched = call(
        &handler,
        "browser_fetch_once",
        json!({
            "url": format!("http://127.0.0.1:{port}/"),
            "cdp_url": browser.cdp_endpoint(),
            "extraction_type": "text",
        }),
    )
    .await;
    assert_eq!(fetched.is_error, Some(false), "{fetched:?}");
    let result = fetched.structured_content.unwrap();
    let content = result["content"][0].as_str().unwrap_or_default().to_owned();
    assert!(content.contains("Obscura MCP"), "{content}");
    // Only a browser that executed the inline script can see this text.
    assert!(content.contains("rendered-by-js"), "{content}");
    assert_eq!(result["status"], json!(200));
    browser.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn session_open_fetch_extract_and_screenshot() {
    let Some(path) = obscura_path() else {
        return skip("session_open_fetch_extract_and_screenshot");
    };
    let port = serve().await;
    let browser = start_obscura(path).await;
    let handler = RustScraplingMcp::default();
    let opened = call(
        &handler,
        "browser_open",
        json!({"session_id": "obscura", "cdp_url": browser.cdp_endpoint()}),
    )
    .await;
    assert_eq!(opened.is_error, Some(false), "{opened:?}");

    let fetched = call(
        &handler,
        "browser_fetch",
        json!({
            "session_id": "obscura",
            "url": format!("http://127.0.0.1:{port}/"),
            "extraction_type": "text",
            "main_content_only": false,
        }),
    )
    .await;
    assert_eq!(fetched.is_error, Some(false), "{fetched:?}");
    let fetched = fetched.structured_content.unwrap();
    assert_eq!(fetched["status"], json!(200), "{fetched}");
    let content = fetched["content"][0]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(content.contains("rendered-by-js"), "{content}");

    // The ARIA snapshot is the upstream `extract` default and runs in the
    // isolated utility world, so it also proves the JS bridge works.
    let extracted = call(
        &handler,
        "browser_extract",
        json!({"session_id": "obscura", "extraction_type": "snapshot"}),
    )
    .await;
    assert_eq!(extracted.is_error, Some(false), "{extracted:?}");
    let snapshot = text(&extracted);
    assert!(snapshot.contains("Obscura MCP"), "{snapshot}");

    // Render-enabled builds answer Page.captureScreenshot.
    let shot = call(
        &handler,
        "browser_screenshot",
        json!({"session_id": "obscura"}),
    )
    .await;
    assert_eq!(shot.is_error, Some(false), "{shot:?}");
    let blocks = serde_json::to_value(&shot.content).unwrap();
    let images = blocks
        .as_array()
        .expect("content array")
        .iter()
        .filter(|block| block["type"] == "image")
        .count();
    assert_eq!(images, 1, "{shot:?}");

    let closed = call(&handler, "close_session", json!({"session_id": "obscura"})).await;
    assert_eq!(closed.is_error, Some(false), "{closed:?}");
    browser.shutdown().await.unwrap();
}

/// Obscura's CDP server has no `DOMStorage` domain and answers
/// `Storage.getStorageKeyForFrame` with `{}` instead of a storage key, so the
/// CDP storage path cannot run. `browser_save_state` and `browser_load_state`
/// fall back to `Runtime.evaluate` for the active origin's localStorage and
/// keep using `Storage.getCookies` / `Storage.setCookies` for cookies, so both
/// halves of the state file still round-trip; `Runtime.enable` is never sent
/// (D-007) and each response says which path ran.
#[tokio::test(flavor = "multi_thread")]
async fn state_roundtrips_through_runtime_evaluate() {
    let Some(path) = obscura_path() else {
        return skip("state_roundtrips_through_runtime_evaluate");
    };
    let port = serve().await;
    let state_dir = std::env::temp_dir().join(format!(
        "rustscrapling-obscura-state-{}",
        std::process::id()
    ));
    // Keep the credential-bearing state file out of the user's home.
    std::env::set_var("RUSTSCRAPLING_STATE_DIR", &state_dir);
    let _ = std::fs::remove_dir_all(&state_dir);
    let browser = start_obscura(path).await;
    let handler = RustScraplingMcp::default();
    let opened = call(
        &handler,
        "browser_open",
        json!({"session_id": "obscura", "cdp_url": browser.cdp_endpoint()}),
    )
    .await;
    assert_eq!(opened.is_error, Some(false), "{opened:?}");
    let fetched = call(
        &handler,
        "browser_fetch",
        json!({"session_id": "obscura", "url": format!("http://127.0.0.1:{port}/")}),
    )
    .await;
    assert_eq!(fetched.is_error, Some(false), "{fetched:?}");

    // Seed a cookie from the page itself: `Storage.getCookies` is supported
    // even though `DOMStorage` is not.
    let seeded = call(
        &handler,
        "browser_evaluate",
        json!({"session_id": "obscura",
            "expression": "() => { document.cookie = 'obscura_session=private; path=/'; \
                           return [localStorage.getItem('token'), document.cookie]; }"}),
    )
    .await;
    assert_eq!(seeded.is_error, Some(false), "{seeded:?}");
    assert!(
        text(&seeded).contains("obscura_session=private"),
        "{}",
        text(&seeded)
    );

    let saved = call(
        &handler,
        "browser_save_state",
        json!({"session_id": "obscura", "path": "obscura.json"}),
    )
    .await;
    assert_eq!(saved.is_error, Some(false), "{saved:?}");
    let saved = saved.structured_content.unwrap();
    assert_eq!(saved["local_storage_via"], json!("runtime_evaluate"));
    let written = std::fs::read_to_string(state_dir.join("obscura.json")).expect("state file");
    // The page seeded localStorage and a cookie; both must be in the file.
    assert!(written.contains("obscura-initial"), "{written}");
    assert!(written.contains("obscura_session"), "{written}");
    assert!(
        written.contains(&format!("http://127.0.0.1:{port}")),
        "{written}"
    );

    // A state file for another origin is refused before anything is modified.
    std::fs::write(
        state_dir.join("mismatch.json"),
        json!({"version": 2, "cookies": [{"name": "sid", "value": "foreign",
            "domain": "different.test", "path": "/"}], "origins": [{
            "origin": "https://different.test",
            "local_storage": [{"name": "token", "value": "foreign"}],
        }]})
        .to_string(),
    )
    .unwrap();
    let denied = call(
        &handler,
        "browser_load_state",
        json!({"session_id": "obscura", "path": "mismatch.json"}),
    )
    .await;
    assert_eq!(error_kind(&denied), "invalid_arguments", "{denied:?}");
    assert!(text(&denied).contains("origin"), "{}", text(&denied));
    let unchanged = call(
        &handler,
        "browser_evaluate",
        json!({"session_id": "obscura",
            "expression": "() => [localStorage.getItem('token'), document.cookie]"}),
    )
    .await;
    let unchanged = text(&unchanged);
    assert!(unchanged.contains("obscura-initial"), "{unchanged}");
    assert!(!unchanged.contains("foreign"), "{unchanged}");

    // Change both halves, then restore the saved state over them.
    let changed = call(
        &handler,
        "browser_evaluate",
        json!({
            "session_id": "obscura",
            "expression": "() => { localStorage.setItem('token','changed-token'); \
                           document.cookie = 'obscura_session=changed; path=/'; \
                           return [localStorage.getItem('token'), document.cookie]; }"
        }),
    )
    .await;
    assert_eq!(changed.is_error, Some(false), "{changed:?}");
    assert!(
        text(&changed).contains("changed-token"),
        "{}",
        text(&changed)
    );

    let loaded = call(
        &handler,
        "browser_load_state",
        json!({"session_id": "obscura", "path": "obscura.json"}),
    )
    .await;
    assert_eq!(loaded.is_error, Some(false), "{loaded:?}");
    let loaded = loaded.structured_content.unwrap();
    assert_eq!(loaded["local_storage_via"], json!("runtime_evaluate"));
    let restored = call(
        &handler,
        "browser_evaluate",
        json!({
            "session_id": "obscura",
            "expression": "() => [localStorage.getItem('token'), document.cookie]"
        }),
    )
    .await;
    let restored = text(&restored);
    assert!(restored.contains("obscura-initial"), "{restored}");
    assert!(restored.contains("obscura_session=private"), "{restored}");

    let closed = call(&handler, "close_session", json!({"session_id": "obscura"})).await;
    assert_eq!(closed.is_error, Some(false), "{closed:?}");
    browser.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&state_dir);
}
