//! Upstream browser-fetcher `additional_args` without a Chrome executable.
//!
//! Upstream applies the caller's Playwright context options last
//! (`_base.py`: `self._context_options.update(config.additional_args)`), so the
//! port must overwrite the session settings it can map and refuse the rest.

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::{net::TcpListener, sync::Mutex};
use tokio_tungstenite::{accept_async, tungstenite::Message};

use rustscrapling_browser::{
    parse_additional_args, AdditionalArgs, AdditionalArgsError, BrowserClient, BrowserError,
};

async fn mock_page() -> (BrowserClient, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let recorded = Arc::new(Mutex::new(Vec::<Value>::new()));
    let sent = recorded.clone();
    let _server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        // The timezone read-back gets whatever the override last requested, so
        // the emulation check sees a browser that honours it.
        let mut timezone = String::from("UTC");
        while let Some(Ok(Message::Text(raw))) = socket.next().await {
            let command: Value = serde_json::from_str(&raw).unwrap();
            let result = match command["method"].as_str().unwrap() {
                "Target.createTarget" => json!({"targetId": "options-tab"}),
                "Target.attachToTarget" => json!({"sessionId": "options-page"}),
                "Emulation.setTimezoneOverride" => {
                    timezone = command["params"]["timezoneId"].as_str().unwrap().to_owned();
                    json!({})
                }
                "Runtime.evaluate" => json!({"result": {"value": timezone}}),
                "Target.closeTarget"
                | "Page.enable"
                | "Page.setLifecycleEventsEnabled"
                | "Emulation.setFocusEmulationEnabled"
                | "Network.enable"
                | "Network.setExtraHTTPHeaders"
                | "Network.setBlockedURLs"
                | "Emulation.setLocaleOverride"
                | "Emulation.setUserAgentOverride"
                | "Target.setAutoAttach"
                | "Emulation.setDeviceMetricsOverride"
                | "Emulation.setTouchEmulationEnabled"
                | "Security.setIgnoreCertificateErrors"
                | "Emulation.setScriptExecutionDisabled"
                | "Browser.grantPermissions"
                | "Browser.resetPermissions"
                | "Emulation.setGeolocationOverride" => json!({}),
                other => panic!("unexpected CDP method: {other}"),
            };
            sent.lock().await.push(command.clone());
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
    let client = BrowserClient::connect(&endpoint).await.unwrap();
    (client, recorded)
}

/// Every option with a CDP equivalent is applied, in the order the session
/// settings are refined by the caller.
#[tokio::test]
async fn every_supported_option_reaches_the_page() {
    let (client, recorded) = mock_page().await;
    let page = client.open_page(false).await.unwrap();
    recorded.lock().await.clear();
    let args = parse_additional_args(&json!({
        "timezone_id": "Asia/Tokyo",
        "locale": "ja-JP",
        "user_agent": "agent/1",
        "viewport": {"width": 1280, "height": 720},
        "screen": {"width": 2560, "height": 1440},
        "device_scale_factor": 2,
        "is_mobile": true,
        "has_touch": true,
        "ignore_https_errors": true,
        "java_script_enabled": false,
        "extra_http_headers": {"x-extra": "1"},
        "permissions": ["geolocation", "notifications", "clipboard-read"],
        "geolocation": {"latitude": 35.68, "longitude": 139.76, "accuracy": 20}
    }))
    .expect("supported options parse");
    page.apply_additional_args(&args).await.unwrap();

    let commands = recorded.lock().await.clone();
    let methods: Vec<&str> = commands
        .iter()
        .map(|command| command["method"].as_str().unwrap())
        .collect();
    assert_eq!(
        methods,
        [
            "Emulation.setTimezoneOverride",
            "Runtime.evaluate",
            "Emulation.setLocaleOverride",
            "Emulation.setUserAgentOverride",
            "Target.setAutoAttach",
            "Emulation.setDeviceMetricsOverride",
            "Emulation.setTouchEmulationEnabled",
            "Security.setIgnoreCertificateErrors",
            "Emulation.setScriptExecutionDisabled",
            "Network.enable",
            "Network.setExtraHTTPHeaders",
            "Browser.grantPermissions",
            "Emulation.setGeolocationOverride",
        ],
        "{commands:#?}"
    );
    let params = |method: &str| {
        commands
            .iter()
            .find(|command| command["method"] == method)
            .unwrap_or_else(|| panic!("{method} was not sent"))["params"]
            .clone()
    };
    assert_eq!(
        params("Emulation.setTimezoneOverride")["timezoneId"],
        "Asia/Tokyo"
    );
    assert_eq!(params("Emulation.setLocaleOverride")["locale"], "ja-JP");
    assert_eq!(
        params("Emulation.setUserAgentOverride")["userAgent"],
        "agent/1"
    );
    // The caller's viewport, scale and screen win over the session's 1920x1080.
    let metrics = params("Emulation.setDeviceMetricsOverride");
    assert_eq!(metrics["width"], 1280);
    assert_eq!(metrics["height"], 720);
    assert_eq!(metrics["deviceScaleFactor"], 2.0);
    assert_eq!(metrics["mobile"], true);
    assert_eq!(metrics["screenWidth"], 2560);
    assert_eq!(metrics["screenHeight"], 1440);
    assert_eq!(
        params("Emulation.setTouchEmulationEnabled")["enabled"],
        true
    );
    assert_eq!(
        params("Security.setIgnoreCertificateErrors")["ignore"],
        true
    );
    assert_eq!(
        params("Emulation.setScriptExecutionDisabled")["value"],
        true,
        "java_script_enabled=false disables script execution"
    );
    assert_eq!(
        params("Network.setExtraHTTPHeaders")["headers"]["x-extra"],
        "1"
    );
    // Playwright permission names become CDP permission types.
    assert_eq!(
        params("Browser.grantPermissions")["permissions"],
        json!(["geolocation", "notifications", "clipboardReadWrite"])
    );
    let geolocation = params("Emulation.setGeolocationOverride");
    assert_eq!(geolocation["latitude"], 35.68);
    assert_eq!(geolocation["longitude"], 139.76);
    assert_eq!(geolocation["accuracy"], 20.0);
    let _ = page.close().await;
}

/// Nothing given means nothing sent: the session settings stay in force.
#[tokio::test]
async fn no_options_send_no_commands() {
    let (client, recorded) = mock_page().await;
    let page = client.open_page(false).await.unwrap();
    recorded.lock().await.clear();
    page.apply_additional_args(&AdditionalArgs::default())
        .await
        .unwrap();
    assert!(recorded.lock().await.is_empty());
    let _ = page.close().await;
}

/// A known Playwright option without a CDP equivalent is a typed refusal, and
/// the page is left untouched.
#[tokio::test]
async fn unsupported_options_are_refused_before_anything_is_applied() {
    let (client, recorded) = mock_page().await;
    let page = client.open_page(false).await.unwrap();
    recorded.lock().await.clear();
    match page
        .apply_additional_args_json(&json!({"locale": "ja-JP", "storage_state": "state.json"}))
        .await
    {
        Err(BrowserError::InvalidArgument(message)) => {
            assert!(
                message.contains("unsupported additional_args option 'storage_state'"),
                "{message}"
            );
        }
        other => panic!("{other:?}"),
    }
    assert!(
        recorded.lock().await.is_empty(),
        "a refused option must not half-apply the others"
    );
    assert!(matches!(
        parse_additional_args(&json!({"proxy": {"server": "http://127.0.0.1:9"}})),
        Err(AdditionalArgsError::Unsupported { .. })
    ));
    let _ = page.close().await;
}
