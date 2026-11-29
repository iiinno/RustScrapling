//! Upstream `additional_args` through the MCP executor, over a real CDP
//! WebSocket transport that records the commands a Chrome page receives.
//!
//! Upstream applies the caller's Playwright context options last
//! (`_base.py`: `self._context_options.update(config.additional_args)`), so the
//! order of the recorded commands is the contract: the session setting arrives
//! first and the `additional_args` value that repeats it arrives after.
use futures_util::{SinkExt, StreamExt};
use rmcp::model::CallToolResult;
use rustscrapling_mcp::RustScraplingMcp;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::{net::TcpListener, sync::Mutex};
use tokio_tungstenite::{accept_async, tungstenite::Message};

async fn call(server: &RustScraplingMcp, name: &str, args: Value) -> CallToolResult {
    server
        .execute_tool(name, args.as_object().unwrap().clone())
        .await
        .unwrap()
}

fn text(result: &CallToolResult) -> String {
    serde_json::to_value(&result.content[0]).unwrap()["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

fn error_kind(result: &CallToolResult) -> String {
    assert_eq!(result.is_error, Some(true), "{result:?}");
    let parsed: Value = serde_json::from_str(&text(result)).expect("typed error JSON");
    parsed["error"]["kind"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// A mock browser: answers the CDP commands a navigation needs, and records
/// every command in arrival order so the test can read what the page got.
async fn mock_cdp() -> (String, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let commands = Arc::new(Mutex::new(Vec::<Value>::new()));
    let recorded = Arc::clone(&commands);
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        let mut last_url = "about:blank".to_owned();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let command: Value = serde_json::from_str(&text).unwrap();
            let method = command["method"].as_str().unwrap_or_default().to_owned();
            recorded.lock().await.push(command.clone());
            let result = match method.as_str() {
                "Target.createTarget" => json!({"targetId":"mock-tab"}),
                "Target.attachToTarget" => json!({"sessionId":"mock-args-session"}),
                "Page.navigate" => {
                    last_url = command["params"]["url"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    json!({})
                }
                "Page.getFrameTree" => json!({"frameTree":{"frame":{"url":last_url}}}),
                "DOM.getDocument" => json!({"root":{
                    "nodeId":1,"backendNodeId":1,"nodeType":9,"nodeName":"#document",
                    "localName":"","nodeValue":""
                }}),
                "DOM.getOuterHTML" => json!({"outerHTML":
                    "<html><body><main><p>Mock CDP page with more than two hundred characters of \
                     visible text, so the ladder's thin-content rule never applies to this \
                     fixture and the page is returned exactly as the mock rendered it.</p></main>\
                     </body></html>"
                }),
                _ => json!({}),
            };
            ws.send(Message::Text(
                json!({"id":command["id"],"result":result})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            if method == "Page.navigate" {
                for event in [
                    json!({"method":"Network.responseReceived","sessionId":"mock-args-session","params":{
                        "requestId":"doc","type":"Document","response":{
                            "url":last_url,"status":200,"mimeType":"text/html",
                            "headers":{"Content-Type":"text/html"}}}}),
                    json!({"method":"Page.frameNavigated","sessionId":"mock-args-session","params":{
                        "frame":{"id":"main","url":last_url}}}),
                    json!({"method":"Page.loadEventFired","sessionId":"mock-args-session","params":{"timestamp":1}}),
                ] {
                    ws.send(Message::Text(event.to_string().into()))
                        .await
                        .unwrap();
                }
            }
        }
    });
    (endpoint, commands)
}

/// The parameters of every recorded command with this method, in order.
fn params(commands: &[Value], method: &str) -> Vec<Value> {
    commands
        .iter()
        .filter(|command| command["method"] == method)
        .map(|command| command["params"].clone())
        .collect()
}

#[tokio::test]
async fn additional_args_are_applied_after_the_session_settings() {
    let (endpoint, commands) = mock_cdp().await;
    let mcp = RustScraplingMcp::default();
    let fetched = call(
        &mcp,
        "browser_fetch_once",
        json!({
            "url": "http://example.test/page",
            "cdp_url": endpoint,
            // The session setting, then the caller's override of the same key.
            "locale": "en-US",
            "additional_args": {
                "viewport": {"width": 800, "height": 600},
                "screen": {"width": 900, "height": 700},
                "device_scale_factor": 2,
                "is_mobile": true,
                "has_touch": true,
                "locale": "ja-JP",
                "user_agent": "RustScrapling-args-test",
                "extra_http_headers": {"X-Args": "one"},
                "ignore_https_errors": true,
                "java_script_enabled": true,
                "permissions": ["geolocation"],
                "geolocation": {"latitude": 35.0, "longitude": 139.0, "accuracy": 5.0}
            }
        }),
    )
    .await;
    assert_eq!(fetched.is_error, Some(false), "{fetched:?}");
    let commands = commands.lock().await.clone();

    // `additional_args` win over the session setting they repeat.
    let locales = params(&commands, "Emulation.setLocaleOverride");
    let locales: Vec<&str> = locales
        .iter()
        .filter_map(|params| params["locale"].as_str())
        .collect();
    assert_eq!(locales, ["en-US", "ja-JP"], "{locales:?}");
    let agents = params(&commands, "Emulation.setUserAgentOverride");
    assert_eq!(
        agents.last().unwrap()["userAgent"],
        "RustScrapling-args-test"
    );

    // The context options a CDP page can take, with their CDP shapes.
    let metrics = params(&commands, "Emulation.setDeviceMetricsOverride");
    assert_eq!(metrics.len(), 1, "{metrics:?}");
    assert_eq!(metrics[0]["width"], 800);
    assert_eq!(metrics[0]["height"], 600);
    assert_eq!(metrics[0]["deviceScaleFactor"], json!(2.0));
    assert_eq!(metrics[0]["mobile"], true);
    assert_eq!(metrics[0]["screenWidth"], 900);
    assert_eq!(metrics[0]["screenHeight"], 700);
    assert_eq!(
        params(&commands, "Emulation.setTouchEmulationEnabled")[0]["enabled"],
        true
    );
    // `java_script_enabled` is the inverse of the CDP switch.
    assert_eq!(
        params(&commands, "Emulation.setScriptExecutionDisabled")[0]["value"],
        false
    );
    assert_eq!(
        params(&commands, "Security.setIgnoreCertificateErrors")[0]["ignore"],
        true
    );
    let headers = params(&commands, "Network.setExtraHTTPHeaders");
    assert!(
        headers
            .iter()
            .any(|params| params["headers"]["X-Args"] == "one"),
        "{headers:?}"
    );
    assert_eq!(
        params(&commands, "Browser.grantPermissions")[0]["permissions"],
        json!(["geolocation"])
    );
    let geo = &params(&commands, "Emulation.setGeolocationOverride")[0];
    assert_eq!(geo["latitude"], 35.0);
    assert_eq!(geo["longitude"], 139.0);
    assert_eq!(geo["accuracy"], 5.0);
}

/// An option this port cannot apply is named before a browser is reached: the
/// endpoint below has nothing listening, so a connection error would be the
/// reported failure if the parse came later.
#[tokio::test]
async fn refused_additional_args_name_themselves_before_the_browser() {
    let mcp = RustScraplingMcp::default();
    let dead = "ws://127.0.0.1:9/devtools/browser/none";
    for (additional_args, kind, needle) in [
        (
            json!({"storage_state": "state.json"}),
            "unsupported_option",
            "storage_state",
        ),
        // A supported key with a value this port cannot apply.
        (json!({"viewport": "big"}), "invalid_arguments", "viewport"),
        // A non-object never reaches the backend: the tool's own inputSchema
        // rejects it first, still by name.
        (json!("viewport"), "invalid_arguments", "additional_args"),
    ] {
        let result = call(
            &mcp,
            "browser_fetch_once",
            json!({
                "url": "http://example.test/",
                "cdp_url": dead,
                "additional_args": additional_args
            }),
        )
        .await;
        assert_eq!(error_kind(&result), kind, "{additional_args}");
        assert!(
            text(&result).contains(needle),
            "{additional_args}: {}",
            text(&result)
        );
    }
}

/// `browser_open` owns the session's page, so its `additional_args` must reach
/// that page once, before the first fetch.
#[tokio::test]
async fn browser_open_gives_the_session_page_the_additional_args() {
    let (endpoint, commands) = mock_cdp().await;
    let mcp = RustScraplingMcp::default();
    let opened = call(
        &mcp,
        "browser_open",
        json!({
            "session_id": "args",
            "cdp_url": endpoint,
            "additional_args": {"viewport": {"width": 640, "height": 480}, "has_touch": true}
        }),
    )
    .await;
    assert_eq!(opened.is_error, Some(false), "{opened:?}");
    {
        let commands = commands.lock().await.clone();
        let metrics = params(&commands, "Emulation.setDeviceMetricsOverride");
        assert_eq!(metrics.len(), 1, "{metrics:?}");
        assert_eq!(metrics[0]["width"], 640);
        assert_eq!(metrics[0]["height"], 480);
    }
    let fetched = call(
        &mcp,
        "browser_fetch",
        json!({"session_id": "args", "url": "http://example.test/next"}),
    )
    .await;
    assert_eq!(fetched.is_error, Some(false), "{fetched:?}");
    let closed = call(&mcp, "close_session", json!({"session_id": "args"})).await;
    assert_eq!(closed.is_error, Some(false), "{closed:?}");
}
