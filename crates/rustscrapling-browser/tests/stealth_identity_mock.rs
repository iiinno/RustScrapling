//! UA-CH and window size payloads without a Chrome binary.
//!
//! G-03's external measurement (run 46218295580) left two identity gaps in the
//! product path: `navigator.userAgentData` was unset, because a
//! `Emulation.setUserAgentOverride` without `userAgentMetadata` empties it, and
//! `window.outerWidth`/`outerHeight` reported the launch window (1280x960)
//! while `screen` was the upstream 1920x1080. Both are fixed by the payloads
//! these tests pin:
//!
//! * the User-Agent override carries the table row's brands and platform, so
//!   `Sec-CH-UA*` and `navigator.userAgentData` are the same identity;
//! * the page asks the browser window to become the emulated screen before the
//!   device metrics override, the way Playwright's `crPage._updateViewport`
//!   does (`Browser.getWindowForTarget` → `Browser.setWindowBounds`).
//!
//! A browser without a window (Obscura, the old headless shell) answers those
//! window commands with an error; the viewport override must still apply.

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::{net::TcpListener, sync::Mutex};
use tokio_tungstenite::{accept_async, tungstenite::Message};

use rustscrapling_browser::{
    fingerprint_for, BrowserClient, PageSettings, FINGERPRINTS, UPSTREAM_VIEWPORT,
};

/// The User-Agent a launched Chrome reports through `Browser.getVersion`
/// (headless, on a Linux runner). The product path overrides exactly this
/// string with `HeadlessChrome/` removed, and the hints must follow it.
const LAUNCHED_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/156.0.0.0 Safari/537.36";

/// How the mock answers `Browser.getWindowForTarget`.
#[derive(Clone, Copy)]
enum Window {
    /// A browser window in the named state, 1280x960 — the size the launch used
    /// to ask for, so a resize that never happens is visible.
    State(&'static str),
    /// No window at all: the command is refused, as Obscura refuses it.
    None,
}

/// A mock browser that answers the CDP commands a page setup needs and records
/// every command in arrival order.
async fn mock_page(window: Window) -> (BrowserClient, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let recorded = Arc::new(Mutex::new(Vec::<Value>::new()));
    let sent = recorded.clone();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        // The timezone read-back answers with the zone the override last
        // requested, so the emulation check sees a browser that honours it.
        let mut timezone = String::from("UTC");
        while let Some(Ok(Message::Text(raw))) = socket.next().await {
            let command: Value = serde_json::from_str(&raw).unwrap();
            let method = command["method"].as_str().unwrap_or_default().to_owned();
            sent.lock().await.push(command.clone());
            if method == "Browser.getWindowForTarget" && matches!(window, Window::None) {
                let error = json!({"id": command["id"],
                    "error": {"code": -32601, "message": "Browser.getWindowForTarget wasn't found"}});
                socket
                    .send(Message::Text(error.to_string().into()))
                    .await
                    .unwrap();
                continue;
            }
            let result = match method.as_str() {
                "Target.createTarget" => json!({"targetId": "identity-tab"}),
                "Target.attachToTarget" => json!({"sessionId": "identity-page"}),
                "Browser.getVersion" => json!({
                    "userAgent": LAUNCHED_UA,
                    "product": "HeadlessChrome/156.0.0.0",
                    "protocolVersion": "1.3"
                }),
                "Browser.getWindowForTarget" => {
                    let state = match window {
                        Window::State(state) => state,
                        Window::None => "normal",
                    };
                    json!({"windowId": 7, "bounds": {
                        "left": 0, "top": 0, "width": 1280, "height": 960, "windowState": state}})
                }
                "Emulation.setTimezoneOverride" => {
                    timezone = command["params"]["timezoneId"].as_str().unwrap().to_owned();
                    json!({})
                }
                "Runtime.evaluate" => json!({"result": {"value": timezone}}),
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
    let client = BrowserClient::connect(&endpoint).await.unwrap();
    (client, recorded)
}

fn methods(commands: &[Value]) -> Vec<&str> {
    commands
        .iter()
        .map(|command| command["method"].as_str().unwrap_or_default())
        .collect()
}

/// Every parameter object sent with this method, in arrival order.
fn sent(commands: &[Value], method: &str) -> Vec<Value> {
    commands
        .iter()
        .filter(|command| command["method"] == method)
        .map(|command| command["params"].clone())
        .collect()
}

/// The single parameter object sent with this method.
fn only(commands: &[Value], method: &str) -> Value {
    let mut params = sent(commands, method);
    assert_eq!(params.len(), 1, "{method}: {commands:#?}");
    params.remove(0)
}

/// The table's identity reaches the page as one User-Agent, one brand list and
/// one screen size, and the window is resized before the metrics override so
/// `outerWidth`/`outerHeight` can follow the screen.
#[tokio::test]
async fn the_table_identity_reaches_the_page_as_one_identity() {
    let (client, recorded) = mock_page(Window::State("normal")).await;
    let page = client.open_page(false).await.unwrap();
    recorded.lock().await.clear();
    let entry = fingerprint_for(0);
    page.apply_settings(&PageSettings {
        viewport: Some(UPSTREAM_VIEWPORT),
        ..entry.page_settings()
    })
    .await
    .unwrap();
    let commands = recorded.lock().await.clone();
    assert_eq!(
        methods(&commands),
        [
            "Browser.getWindowForTarget",
            "Browser.setWindowBounds",
            "Emulation.setDeviceMetricsOverride",
            "Emulation.setTimezoneOverride",
            "Runtime.evaluate",
            "Emulation.setLocaleOverride",
            "Emulation.setUserAgentOverride",
            // Out-of-process iframes get the same override as they attach.
            "Target.setAutoAttach",
        ],
        "{commands:#?}"
    );

    let bounds = only(&commands, "Browser.setWindowBounds");
    assert_eq!(bounds["windowId"], 7);
    assert_eq!(bounds["bounds"]["width"], UPSTREAM_VIEWPORT.0);
    assert_eq!(bounds["bounds"]["height"], UPSTREAM_VIEWPORT.1);

    // `screen` is the same size as the window, so the two never disagree.
    let metrics = only(&commands, "Emulation.setDeviceMetricsOverride");
    assert_eq!(metrics["width"], UPSTREAM_VIEWPORT.0);
    assert_eq!(metrics["height"], UPSTREAM_VIEWPORT.1);
    assert_eq!(metrics["screenWidth"], UPSTREAM_VIEWPORT.0);
    assert_eq!(metrics["screenHeight"], UPSTREAM_VIEWPORT.1);
    assert_eq!(metrics["deviceScaleFactor"], 1);
    assert_eq!(metrics["mobile"], false);

    let override_params = only(&commands, "Emulation.setUserAgentOverride");
    assert_eq!(override_params["userAgent"], entry.user_agent);
    assert_eq!(override_params["acceptLanguage"], entry.locale);
    let expected_platform = if entry.user_agent.contains("Windows") {
        "Win32"
    } else if entry.user_agent.contains("Mac OS X") {
        "MacIntel"
    } else {
        "Linux x86_64"
    };
    assert_eq!(override_params["platform"], expected_platform);
    let metadata = &override_params["userAgentMetadata"];
    // The metadata brands are the table's `Sec-CH-UA` header, in its order.
    assert_eq!(
        metadata["brands"],
        json!([
            {"brand": "Google Chrome", "version": "149"},
            {"brand": "Chromium", "version": "149"},
            {"brand": "Not_A Brand", "version": "24"},
        ])
    );
    assert_eq!(
        metadata["fullVersionList"],
        json!([
            {"brand": "Google Chrome", "version": "149.0.0.0"},
            {"brand": "Chromium", "version": "149.0.0.0"},
            {"brand": "Not_A Brand", "version": "24.0.0.0"},
        ])
    );
    assert_eq!(metadata["platform"], "Windows");
    assert_eq!(metadata["platformVersion"], "10.0.0");
    assert_eq!(metadata["architecture"], "x86");
    assert_eq!(metadata["bitness"], "64");
    assert_eq!(metadata["model"], "");
    assert_eq!(metadata["mobile"], false);
    assert_eq!(metadata["wow64"], false);
    assert_eq!(metadata["formFactors"], json!(["Desktop"]));
    // The pinned protocol revision removed `fullVersion`; an unknown field is a
    // CDP error, not a silent default.
    assert!(
        metadata.get("fullVersion").is_none(),
        "the protocol has no fullVersion field: {metadata}"
    );
    let _ = page.close().await;
}

/// Every Chromium row advertises its own header, never the first row's: the
/// platform of the row a caller selected is what a detector reads back.
#[tokio::test]
async fn every_chromium_row_keeps_its_own_client_hints() {
    for entry in FINGERPRINTS
        .iter()
        .filter(|entry| !entry.sec_chua.is_empty())
    {
        let (client, recorded) = mock_page(Window::State("normal")).await;
        let page = client.open_page(false).await.unwrap();
        recorded.lock().await.clear();
        page.apply_settings(&entry.page_settings()).await.unwrap();
        let commands = recorded.lock().await.clone();
        let override_params = only(&commands, "Emulation.setUserAgentOverride");
        assert_eq!(override_params["userAgent"], entry.user_agent);
        let metadata = &override_params["userAgentMetadata"];
        assert_eq!(
            metadata["platform"],
            entry.sec_chua_platform.trim_matches('"'),
            "{}",
            entry.user_agent
        );
        assert_eq!(metadata["mobile"], entry.sec_chua_mobile == "?1");
        // No viewport asked for: no window command, and no metrics override
        // either, so a caller's own viewport is never silently replaced.
        assert!(
            !methods(&commands)
                .iter()
                .any(|method| method.starts_with("Browser.setWindowBounds")
                    || method.starts_with("Emulation.setDeviceMetrics")),
            "{}",
            entry.user_agent
        );
        let _ = page.close().await;
    }
}

/// Firefox and Safari send no Client Hints, so their User-Agent override must
/// not advertise Chrome's.
#[tokio::test]
async fn an_engine_without_client_hints_sends_no_metadata() {
    let entry = FINGERPRINTS
        .iter()
        .find(|entry| entry.impersonate == "firefox151")
        .expect("a Firefox identity");
    let (client, recorded) = mock_page(Window::State("normal")).await;
    let page = client.open_page(false).await.unwrap();
    recorded.lock().await.clear();
    page.apply_settings(&entry.page_settings()).await.unwrap();
    let commands = recorded.lock().await.clone();
    let override_params = only(&commands, "Emulation.setUserAgentOverride");
    assert_eq!(override_params["userAgent"], entry.user_agent);
    assert!(
        override_params.get("userAgentMetadata").is_none(),
        "{override_params}"
    );
    let _ = page.close().await;
}

/// The product path names no table row: it overrides the launched Chrome's own
/// User-Agent. The hints then have to describe that Chrome, or the override
/// would leave `navigator.userAgentData` empty. The brands are left out, so
/// Chrome reports its own brand list, GREASE pair and full version: a table
/// brand list names a brand this binary does not ship (D-040).
#[tokio::test]
async fn the_launched_chrome_gets_hints_that_describe_it() {
    let (client, recorded) = mock_page(Window::State("normal")).await;
    let page = client.open_page(false).await.unwrap();
    recorded.lock().await.clear();
    page.apply_settings(&PageSettings {
        headless: true,
        viewport: Some(UPSTREAM_VIEWPORT),
        ..Default::default()
    })
    .await
    .unwrap();
    let commands = recorded.lock().await.clone();
    let override_params = only(&commands, "Emulation.setUserAgentOverride");
    assert_eq!(
        override_params["userAgent"],
        LAUNCHED_UA.replace("HeadlessChrome/", "Chrome/")
    );
    let metadata = &override_params["userAgentMetadata"];
    assert_eq!(metadata["platform"], "Linux");
    assert!(metadata.get("brands").is_none(), "{metadata}");
    assert!(metadata.get("fullVersionList").is_none(), "{metadata}");
    assert_eq!(metadata["architecture"], "x86");
    assert_eq!(metadata["mobile"], false);
    // The widget iframe of a Cloudflare challenge runs out of process and
    // is paused on attach until it has the same override.
    let auto_attach = only(&commands, "Target.setAutoAttach");
    assert_eq!(auto_attach["autoAttach"], true);
    assert_eq!(auto_attach["waitForDebuggerOnStart"], true);
    assert_eq!(auto_attach["flatten"], true);
    let _ = page.close().await;
}

/// A maximised window refuses a size, so Chrome needs the normal state first.
#[tokio::test]
async fn a_maximised_window_is_restored_before_it_is_resized() {
    let (client, recorded) = mock_page(Window::State("maximized")).await;
    let page = client.open_page(false).await.unwrap();
    recorded.lock().await.clear();
    page.apply_settings(&PageSettings {
        viewport: Some(UPSTREAM_VIEWPORT),
        ..Default::default()
    })
    .await
    .unwrap();
    let commands = recorded.lock().await.clone();
    let bounds = sent(&commands, "Browser.setWindowBounds");
    assert_eq!(bounds.len(), 2, "{commands:#?}");
    assert_eq!(bounds[0]["bounds"]["windowState"], "normal");
    assert_eq!(bounds[1]["bounds"]["width"], UPSTREAM_VIEWPORT.0);
    assert_eq!(bounds[1]["bounds"]["height"], UPSTREAM_VIEWPORT.1);
    let _ = page.close().await;
}

/// A CDP server with no browser window still gets the viewport override: the
/// window commands are refused, and nothing else changes.
#[tokio::test]
async fn a_browser_without_a_window_still_gets_the_viewport() {
    let (client, recorded) = mock_page(Window::None).await;
    let page = client.open_page(false).await.unwrap();
    recorded.lock().await.clear();
    page.apply_settings(&PageSettings {
        viewport: Some((1280, 720)),
        ..Default::default()
    })
    .await
    .unwrap();
    let commands = recorded.lock().await.clone();
    assert_eq!(
        methods(&commands),
        [
            "Browser.getWindowForTarget",
            "Emulation.setDeviceMetricsOverride"
        ],
        "{commands:#?}"
    );
    let metrics = only(&commands, "Emulation.setDeviceMetricsOverride");
    assert_eq!(metrics["width"], 1280);
    assert_eq!(metrics["height"], 720);
    assert_eq!(metrics["screenWidth"], 1280);
    assert_eq!(metrics["screenHeight"], 720);
    let _ = page.close().await;
}
