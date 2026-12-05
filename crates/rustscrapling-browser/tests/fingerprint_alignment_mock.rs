//! Mock CDP tests verifying Issue #137 browser geo-locale alignment:
//! `Emulation.setTimezoneOverride`, `Emulation.setLocaleOverride`, and
//! `Emulation.setUserAgentOverride` (`acceptLanguage`) stay aligned with HTTP
//! `Accept-Language` and `navigator.language` / `navigator.languages`.

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::{net::TcpListener, sync::Mutex};
use tokio_tungstenite::{accept_async, tungstenite::Message};

use rustscrapling_browser::{navigator_languages_for_accept_language, BrowserClient, PageSettings};

const LAUNCHED_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/156.0.0.0 Safari/537.36";

async fn mock_cdp() -> (BrowserClient, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let recorded = Arc::new(Mutex::new(Vec::<Value>::new()));
    let sent = recorded.clone();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        let mut timezone = String::from("UTC");
        while let Some(Ok(Message::Text(raw))) = socket.next().await {
            let command: Value = serde_json::from_str(&raw).unwrap();
            let method = command["method"].as_str().unwrap_or_default().to_owned();
            sent.lock().await.push(command.clone());
            let result = match method.as_str() {
                "Target.createTarget" => json!({"targetId": "fp-tab"}),
                "Target.attachToTarget" => json!({"sessionId": "fp-page"}),
                "Browser.getVersion" => json!({
                    "userAgent": LAUNCHED_UA,
                    "product": "HeadlessChrome/156.0.0.0",
                    "protocolVersion": "1.3"
                }),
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

#[tokio::test]
async fn browser_apply_settings_aligns_timezone_locale_and_accept_language() {
    let (client, recorded) = mock_cdp().await;
    let page = client.open_page(false).await.unwrap();
    recorded.lock().await.clear();

    let settings = PageSettings {
        headless: true,
        locale: Some("de-DE".into()),
        timezone_id: Some("Europe/Berlin".into()),
        accept_language: Some("de-DE,de;q=0.9,en-US;q=0.8,en;q=0.7".into()),
        ..PageSettings::default()
    };
    page.apply_settings(&settings).await.unwrap();

    let commands = recorded.lock().await.clone();
    let tz_cmd = commands
        .iter()
        .find(|c| c["method"] == "Emulation.setTimezoneOverride")
        .expect("Emulation.setTimezoneOverride sent");
    assert_eq!(tz_cmd["params"]["timezoneId"], "Europe/Berlin");

    let locale_cmd = commands
        .iter()
        .find(|c| c["method"] == "Emulation.setLocaleOverride")
        .expect("Emulation.setLocaleOverride sent");
    assert_eq!(locale_cmd["params"]["locale"], "de-DE");

    let ua_cmd = commands
        .iter()
        .find(|c| c["method"] == "Emulation.setUserAgentOverride")
        .expect("Emulation.setUserAgentOverride sent");
    assert_eq!(
        ua_cmd["params"]["acceptLanguage"],
        "de-DE,de;q=0.9,en-US;q=0.8,en;q=0.7"
    );

    // Verify navigator.language / navigator.languages derivation matches the CDP acceptLanguage.
    let langs = navigator_languages_for_accept_language(
        ua_cmd["params"]["acceptLanguage"].as_str().unwrap(),
    );
    assert_eq!(langs.first().map(String::as_str), Some("de-DE"));
    assert_eq!(langs, vec!["de-DE", "de", "en-US", "en"]);

    // Verify Intl timezone read-back was checked.
    let eval_cmd = commands
        .iter()
        .find(|c| c["method"] == "Runtime.evaluate")
        .expect("Intl timezone readback evaluated");
    assert_eq!(
        eval_cmd["params"]["expression"],
        "Intl.DateTimeFormat().resolvedOptions().timeZone"
    );
}
