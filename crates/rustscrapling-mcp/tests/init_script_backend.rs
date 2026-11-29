//! Upstream `init_script` through the MCP executor, without a Chrome binary.
//!
//! `init_script` is a session keyword upstream's per-fetch parameter set does
//! not expose (`StealthFetchParams` in `_browsers/_types.py`), so the pinned MCP
//! catalog has no field for it. It travels as a launch setting of the server the
//! CLI owns, the same way `dns_over_https` does (D-034, D-035), and reaches every
//! page a session opens before the page's own scripts.

use futures_util::{SinkExt, StreamExt};
use rustscrapling_browser::{InitScript, INIT_SCRIPT_CDP_METHOD};
use rustscrapling_mcp::{RuntimeBackend, RustScraplingMcp};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::{net::TcpListener, sync::Mutex};
use tokio_tungstenite::{accept_async, tungstenite::Message};

/// A CDP endpoint that answers the commands `browser_open` sends over an
/// attached browser and records them.
async fn mock_cdp() -> (String, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let recorded = Arc::new(Mutex::new(Vec::<Value>::new()));
    let sent = recorded.clone();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(raw))) = socket.next().await {
            let command: Value = serde_json::from_str(&raw).unwrap();
            sent.lock().await.push(command.clone());
            let result = match command["method"].as_str().unwrap() {
                "Target.createTarget" => json!({"targetId": "init-tab"}),
                "Target.attachToTarget" => json!({"sessionId": "init-session"}),
                _ => json!({}),
            };
            socket
                .send(Message::Text(
                    json!({"id": command["id"], "result": result})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
        }
    });
    (endpoint, recorded)
}

/// The launch setting reaches the attached browser's page, with the file's
/// source, before the session's first navigation.
#[tokio::test]
async fn browser_open_registers_the_configured_script() {
    let (endpoint, recorded) = mock_cdp().await;
    let source = "window.__rustscrapling_init = 'backend';\n";
    let server = RustScraplingMcp::with_backend(Arc::new(
        RuntimeBackend::new().with_init_script(Some(InitScript::from_source(source))),
    ));
    let result = server
        .execute_tool(
            "browser_open",
            json!({"session_id": "init", "cdp_url": endpoint})
                .as_object()
                .unwrap()
                .clone(),
        )
        .await
        .expect("browser_open runs");
    assert_ne!(result.is_error, Some(true), "{result:?}");
    let commands = recorded.lock().await.clone();
    let registrations: Vec<&Value> = commands
        .iter()
        .filter(|command| command["method"] == INIT_SCRIPT_CDP_METHOD)
        .collect();
    assert_eq!(registrations.len(), 1, "{commands:?}");
    assert_eq!(registrations[0]["params"]["source"], json!(source));
    assert_eq!(registrations[0]["sessionId"], "init-session");
    assert!(
        !commands
            .iter()
            .any(|command| command["method"] == "Page.navigate"),
        "the registration must precede the session's navigation: {commands:?}"
    );
}

/// Without the launch setting nothing is registered, so an ordinary session
/// keeps the page's own scripts first.
#[tokio::test]
async fn browser_open_without_the_setting_registers_nothing() {
    let (endpoint, recorded) = mock_cdp().await;
    let server = RustScraplingMcp::with_backend(Arc::new(RuntimeBackend::new()));
    let result = server
        .execute_tool(
            "browser_open",
            json!({"session_id": "plain", "cdp_url": endpoint})
                .as_object()
                .unwrap()
                .clone(),
        )
        .await
        .expect("browser_open runs");
    assert_ne!(result.is_error, Some(true), "{result:?}");
    assert!(
        !recorded
            .lock()
            .await
            .iter()
            .any(|command| command["method"] == INIT_SCRIPT_CDP_METHOD),
        "no init script was configured"
    );
}
