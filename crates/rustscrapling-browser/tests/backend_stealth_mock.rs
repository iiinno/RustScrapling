//! Mock CDP tests for Track L3-04 (De-Obscura Phase 2):
//! - `BrowserBackend` capability isolation (`Chrome` vs `Obscura` vs `External`)
//! - Isolated world evaluation (`Page.createIsolatedWorld` + `Runtime.evaluate`
//!   with `contextId`, cached per loader, stale-context recovery, zero `Runtime.enable`)
//! - Fast-path `InitScript` CDP framing and tightened `chrome_launch_args`.

use std::path::Path;
use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use rustscrapling_browser::{
    chrome_launch_args, fingerprint_for, upstream_launch_args, BrowserBackend, BrowserClient,
    BrowserError, InitScript, LaunchOptions, PageSettings, INIT_SCRIPT_CDP_METHOD,
    UPSTREAM_VIEWPORT,
};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;

struct MockBehavior {
    ignore_timezone: bool,
    stale_first_context_eval: bool,
}

async fn spawn_mock_cdp(
    backend: BrowserBackend,
    behavior: MockBehavior,
) -> (BrowserClient, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/devtools/browser", listener.local_addr().unwrap());
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&recorded);
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        let mut timezone = "UTC".to_owned();
        let mut next_context_id: i64 = 100;
        let mut stale_triggered = false;

        while let Some(Ok(Message::Text(text))) = socket.next().await {
            let command: Value = serde_json::from_str(&text).unwrap();
            log.lock().await.push(command.clone());
            let method = command["method"].as_str().unwrap_or_default();
            let id = command["id"].clone();

            if method == "Runtime.evaluate"
                && behavior.stale_first_context_eval
                && !stale_triggered
                && command["params"].get("contextId").is_some()
            {
                stale_triggered = true;
                let err_resp = json!({
                    "id": id,
                    "error": {
                        "code": -32000,
                        "message": "Cannot find context with specified id"
                    }
                });
                socket
                    .send(Message::Text(err_resp.to_string().into()))
                    .await
                    .unwrap();
                continue;
            }

            let result = match method {
                "Target.createTarget" => json!({"targetId": "T1"}),
                "Target.attachToTarget" => json!({"sessionId": "S1"}),
                "Browser.getVersion" => json!({
                    "userAgent": "Mozilla/5.0 HeadlessChrome/156.0.0.0 Safari/537.36",
                    "product": "HeadlessChrome/156.0.0.0",
                    "protocolVersion": "1.3"
                }),
                "Browser.getWindowForTarget" => json!({
                    "windowId": 7,
                    "bounds": {"left": 0, "top": 0, "width": 1280, "height": 960, "windowState": "normal"}
                }),
                "Emulation.setTimezoneOverride" => {
                    if !behavior.ignore_timezone {
                        timezone = command["params"]["timezoneId"]
                            .as_str()
                            .unwrap_or("UTC")
                            .to_owned();
                    }
                    json!({})
                }
                "Page.createIsolatedWorld" => {
                    next_context_id += 1;
                    json!({"executionContextId": next_context_id})
                }
                "Runtime.evaluate" => {
                    let expr = command["params"]["expression"].as_str().unwrap_or_default();
                    if expr.contains("resolvedOptions().timeZone") {
                        json!({"result": {"type": "string", "value": timezone}})
                    } else {
                        let ctx = command["params"]["contextId"].as_i64().unwrap_or(0);
                        json!({"result": {"type": "object", "value": {"ctx": ctx, "ok": true}}})
                    }
                }
                _ => json!({}),
            };

            socket
                .send(Message::Text(
                    json!({"id": id, "result": result}).to_string().into(),
                ))
                .await
                .unwrap();
        }
    });
    let client = BrowserClient::connect_with_backend(&endpoint, backend)
        .await
        .unwrap();
    (client, recorded)
}

fn methods(commands: &[Value]) -> Vec<&str> {
    commands
        .iter()
        .map(|c| c["method"].as_str().unwrap_or_default())
        .collect()
}

#[tokio::test]
async fn chrome_backend_skips_obscura_timezone_verification_round_trip() {
    let (client, recorded) = spawn_mock_cdp(
        BrowserBackend::Chrome,
        MockBehavior {
            ignore_timezone: false,
            stale_first_context_eval: false,
        },
    )
    .await;
    assert_eq!(client.backend(), BrowserBackend::Chrome);
    assert!(!client.capabilities().requires_timezone_verification);

    let page = client.open_page(false).await.unwrap();
    assert_eq!(page.backend(), BrowserBackend::Chrome);
    recorded.lock().await.clear();

    let entry = fingerprint_for(0);
    page.apply_settings(&PageSettings {
        viewport: Some(UPSTREAM_VIEWPORT),
        ..entry.page_settings()
    })
    .await
    .unwrap();

    let commands = recorded.lock().await.clone();
    let sent_methods = methods(&commands);
    assert!(sent_methods.contains(&"Emulation.setTimezoneOverride"));
    assert!(sent_methods.contains(&"Browser.getWindowForTarget"));
    assert!(sent_methods.contains(&"Target.setAutoAttach"));
    // Chrome fast path must NOT issue an extra Runtime.evaluate timezone readback.
    assert!(
        !sent_methods.contains(&"Runtime.evaluate"),
        "Chrome should skip Obscura timezone verification probe: {sent_methods:?}"
    );
    assert!(!sent_methods.contains(&"Runtime.enable"));
}

#[tokio::test]
async fn obscura_backend_verifies_timezone_and_skips_unsupported_chrome_commands() {
    let (client, recorded) = spawn_mock_cdp(
        BrowserBackend::Obscura,
        MockBehavior {
            ignore_timezone: true,
            stale_first_context_eval: false,
        },
    )
    .await;
    assert_eq!(client.backend(), BrowserBackend::Obscura);
    assert!(client.capabilities().requires_timezone_verification);
    assert!(!client.capabilities().supports_window_bounds);
    assert!(!client.capabilities().supports_child_frame_auto_attach);

    let page = client.open_page(false).await.unwrap();
    recorded.lock().await.clear();

    let err = page
        .apply_settings(&PageSettings {
            viewport: Some(UPSTREAM_VIEWPORT),
            timezone_id: Some("America/New_York".into()),
            ..PageSettings::default()
        })
        .await
        .expect_err("Obscura must reject an ignored timezone override");
    assert!(
        matches!(&err, BrowserError::Protocol(msg) if msg.contains("setTimezoneOverride")),
        "{err:?}"
    );

    let commands = recorded.lock().await.clone();
    let sent_methods = methods(&commands);
    assert!(
        !sent_methods.contains(&"Browser.getWindowForTarget"),
        "Obscura must skip unsupported window bounds commands: {sent_methods:?}"
    );
    assert!(
        sent_methods.contains(&"Runtime.evaluate"),
        "Obscura must verify timezone override via JS readback: {sent_methods:?}"
    );
}

#[tokio::test]
async fn isolated_world_evaluation_caches_context_and_recovers_from_stale_context() {
    let (client, recorded) = spawn_mock_cdp(
        BrowserBackend::Chrome,
        MockBehavior {
            ignore_timezone: false,
            stale_first_context_eval: true,
        },
    )
    .await;
    let page = client.open_page(false).await.unwrap();
    recorded.lock().await.clear();

    // First call creates context 101 -> stale error -> recreates context 102 -> succeeds.
    let first = page.evaluate_isolated("({ ok: true })").await.unwrap();
    assert_eq!(first["ctx"], 102);
    assert_eq!(first["ok"], true);

    // Second call reuses cached context 102 without calling Page.createIsolatedWorld again.
    let second = page.evaluate_isolated("({ ok: true })").await.unwrap();
    assert_eq!(second["ctx"], 102);

    let commands = recorded.lock().await.clone();
    let create_worlds: Vec<&Value> = commands
        .iter()
        .filter(|c| c["method"] == "Page.createIsolatedWorld")
        .collect();
    assert_eq!(
        create_worlds.len(),
        2,
        "expected initial + 1 retry createIsolatedWorld"
    );
    for cmd in &create_worlds {
        assert_eq!(cmd["params"]["worldName"], "");
        assert_eq!(cmd["params"]["grantUniveralAccess"], true);
    }
    assert!(
        !methods(&commands).contains(&"Runtime.enable"),
        "Runtime.enable must never be sent"
    );
}

#[tokio::test]
async fn fast_path_init_script_framing_preserves_exact_js_source() {
    let js = "window.__stealth = \"quoted\\\\path\\nline2 日本語\";";
    let script = InitScript::from_source(js);
    let (client, recorded) = spawn_mock_cdp(
        BrowserBackend::Chrome,
        MockBehavior {
            ignore_timezone: false,
            stale_first_context_eval: false,
        },
    )
    .await;
    let client = client.with_init_script(Some(script));
    let _page = client.open_page(false).await.unwrap();

    let commands = recorded.lock().await.clone();
    let init_cmd = commands
        .iter()
        .find(|c| c["method"] == INIT_SCRIPT_CDP_METHOD)
        .expect("init_script CDP command sent");
    assert_eq!(init_cmd["params"]["source"], js);
}

#[test]
fn tightened_chrome_launch_args_deduplicates_base_switches_and_enforces_stealth() {
    let mut options = LaunchOptions::new("/usr/bin/chromium");
    options.extra_args = upstream_launch_args(true);
    options.extra_args.push("--enable-automation".to_owned());
    options.extra_args.push("--headless=new".to_owned());

    let args = chrome_launch_args(&options, Path::new("/tmp/profile"));
    assert!(!args.iter().any(|a| a == "--enable-automation"));
    assert_eq!(
        args.iter()
            .filter(|a| a.as_str() == "--no-first-run")
            .count(),
        1
    );
    assert_eq!(
        args.iter()
            .filter(|a| a.as_str() == "--no-default-browser-check")
            .count(),
        1
    );
    assert_eq!(
        args.iter()
            .filter(|a| a.as_str() == "--disable-background-networking")
            .count(),
        1
    );
    assert_eq!(
        args.iter()
            .filter(|a| a.as_str() == "--headless=new")
            .count(),
        1
    );
    assert_eq!(
        args.iter()
            .filter(|a| a.starts_with("--disable-blink-features="))
            .count(),
        1
    );
    assert!(args
        .iter()
        .any(|a| a.starts_with("--disable-blink-features=") && a.contains("AutomationControlled")));

    // Even with empty extra_args, AutomationControlled is always disabled.
    let minimal = chrome_launch_args(
        &LaunchOptions::new("/usr/bin/chromium"),
        Path::new("/tmp/p"),
    );
    assert!(minimal
        .iter()
        .any(|a| a == "--disable-blink-features=AutomationControlled"));
}
