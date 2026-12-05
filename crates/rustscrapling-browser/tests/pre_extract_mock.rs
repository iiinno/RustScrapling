//! Fast deterministic mock-CDP tests for pre-extraction interactions (#133):
//! - CMP reject-only dismissal (never accept-all) & unknown fixed overlay hiding
//! - In-page expand button filtering (max 3 clicks, refuses login/buy/submit/external)
//! - Bounded lazy-load scroll (early stabilization & max step termination)
//! - `actions` metadata serialization (omitted when empty)

use futures_util::{SinkExt, StreamExt};
use rustscrapling_browser::{
    BrowserClient, BrowserGetOptions, PerformedActionKind, PreExtractOptions,
};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio_tungstenite::{accept_async, tungstenite::Message};

const TARGET: &str = "pre-extract-tab";
const SESSION: &str = "pre-extract-session";

async fn serve_mock_cdp<F>(eval_handler: F) -> String
where
    F: Fn(&str) -> Value + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let handler = Arc::new(eval_handler);
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(socket).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let request: Value = serde_json::from_str(&text).unwrap();
            let method = request["method"].as_str().unwrap_or_default();
            let result = match method {
                "Target.createTarget" => json!({"targetId": TARGET}),
                "Target.attachToTarget" => json!({"sessionId": SESSION}),
                "Page.enable"
                | "Page.setLifecycleEventsEnabled"
                | "Emulation.setFocusEmulationEnabled"
                | "Network.enable" => json!({}),
                "Page.navigate" => json!({"frameId": TARGET, "loaderId": "nav-loader"}),
                "Page.getFrameTree" => {
                    json!({"frameTree":{"frame":{"id": TARGET, "url": "https://example.test/article"}}})
                }
                "DOM.getDocument" => json!({"root":{
                    "nodeId": 1, "backendNodeId": 1, "nodeType": 9, "nodeName": "#document",
                    "localName": "", "nodeValue": ""
                }}),
                "DOM.getOuterHTML" => {
                    json!({"outerHTML": "<html><body><article><p>Full expanded article prose.</p></article></body></html>"})
                }
                "Runtime.evaluate" => {
                    let expr = request["params"]["expression"].as_str().unwrap_or_default();
                    let val = handler(expr);
                    json!({"result": {"value": val}})
                }
                other => panic!("unexpected CDP method: {other}"),
            };
            ws.send(Message::Text(
                json!({"id": request["id"], "result": result})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            if method == "Page.navigate" {
                for ev in [
                    json!({"method":"Network.responseReceived","sessionId":SESSION,"params":{"requestId":"doc","type":"Document","response":{"url":"https://example.test/article","status":200,"mimeType":"text/html","headers":{"Content-Type":"text/html"}}}}),
                    json!({"method":"Page.frameNavigated","sessionId":SESSION,"params":{"frame":{"id":TARGET,"loaderId":"nav-loader","url":"https://example.test/article"}}}),
                    json!({"method":"Page.loadEventFired","sessionId":SESSION,"params":{"timestamp":1.0}}),
                ] {
                    ws.send(Message::Text(ev.to_string().into())).await.unwrap();
                }
            }
        }
    });
    endpoint
}

fn fast_pre_extract_options() -> BrowserGetOptions {
    BrowserGetOptions {
        navigation_timeout: Duration::from_secs(5),
        capture_network: true,
        capture_network_bodies: false,
        pre_extract: PreExtractOptions {
            scroll_settle_ms: 0,
            interaction_settle_ms: 0,
            ..PreExtractOptions::default()
        },
        ..BrowserGetOptions::default()
    }
}

#[tokio::test]
async fn pre_extract_clicks_reject_only_expands_max_three_and_scrolls_until_stable() {
    let clicked_consent = Arc::new(Mutex::new(Vec::<usize>::new()));
    let clicked_expand = Arc::new(Mutex::new(Vec::<usize>::new()));
    let scroll_calls = Arc::new(AtomicUsize::new(0));
    let expand_round = Arc::new(AtomicUsize::new(0));

    let consent_log = Arc::clone(&clicked_consent);
    let expand_log = Arc::clone(&clicked_expand);
    let scroll_counter = Arc::clone(&scroll_calls);
    let expand_counter = Arc::clone(&expand_round);

    let endpoint = serve_mock_cdp(move |expr| {
        // 1. Thin-page main_text probe
        if expr.contains("document.querySelector('main, [role=main]')") && !expr.contains("scrollHeight") {
            return json!(1500);
        }
        // 2. Consent probe
        if expr.contains("__rsPreExtractConsent = refs") {
            return json!({
                "candidates": [
                    {
                        "index": 0, "cmp": "onetrust", "selector": "#onetrust-accept-btn-handler",
                        "tag": "button", "text": "Accept All Cookies", "id": "onetrust-accept-btn-handler",
                        "classes": "", "is_fixed_overlay": false, "is_clickable_control": true
                    },
                    {
                        "index": 1, "cmp": "onetrust", "selector": "#onetrust-reject-all-handler",
                        "tag": "button", "text": "Reject All", "id": "onetrust-reject-all-handler",
                        "classes": "", "is_fixed_overlay": false, "is_clickable_control": true
                    }
                ]
            });
        }
        // 3. Consent click
        if expr.contains("const refs = window.__rsPreExtractConsent") && expr.contains("el.click()") {
            let idx = if expr.contains("refs[1]") { 1 } else { 0 };
            consent_log.try_lock().unwrap().push(idx);
            return json!(true);
        }
        // 4. Expand probe: mix of dangerous controls and 5 safe expand buttons
        if expr.contains("__rsPreExtractExpand = refs") {
            let round = expand_counter.fetch_add(1, Ordering::SeqCst);
            let mut candidates = vec![
                json!({
                    "index": 0, "selector": "button.login", "tag": "button", "button_type": "button",
                    "text": "ログインして続きを読む", "href": null, "resolved_href": null,
                    "target_attr": "", "in_form": false, "has_form_action": false, "onclick": "",
                    "id": "login-more", "classes": "login", "from_playbook": false
                }),
                json!({
                    "index": 1, "selector": "a.external", "tag": "a", "button_type": "",
                    "text": "Read more", "href": "https://other.example/full",
                    "resolved_href": "https://other.example/full",
                    "target_attr": "", "in_form": false, "has_form_action": false, "onclick": "",
                    "id": "", "classes": "external", "from_playbook": false
                }),
                json!({
                    "index": 2, "selector": "input.submit", "tag": "input", "button_type": "submit",
                    "text": "Read more", "href": null, "resolved_href": null,
                    "target_attr": "", "in_form": true, "has_form_action": false, "onclick": "",
                    "id": "", "classes": "submit", "from_playbook": false
                }),
                json!({
                    "index": 3, "selector": "button.buy", "tag": "button", "button_type": "button",
                    "text": "Buy to Read more", "href": null, "resolved_href": null,
                    "target_attr": "", "in_form": false, "has_form_action": false, "onclick": "",
                    "id": "", "classes": "buy", "from_playbook": false
                }),
            ];
            // Provide 5 safe expand buttons remaining across rounds (simulating DOM marking clicked ones).
            let safe_labels = ["続きを読む", "Read more", "もっと見る", "Show more", "Read more"];
            for (offset, label) in safe_labels.iter().enumerate().skip(round) {
                candidates.push(json!({
                    "index": 10 + offset,
                    "selector": format!("button.expand-{offset}"),
                    "tag": "button",
                    "button_type": "button",
                    "text": label,
                    "href": null,
                    "resolved_href": null,
                    "target_attr": "",
                    "in_form": false,
                    "has_form_action": false,
                    "onclick": "",
                    "id": "",
                    "classes": format!("expand-{offset}"),
                    "from_playbook": false
                }));
            }
            return json!({
                "page_url": "https://example.test/article",
                "candidates": candidates
            });
        }
        // 5. Expand click
        if expr.contains("const refs = window.__rsPreExtractExpand") && expr.contains("el.click()") {
            let idx = (10..15)
                .find(|i| expr.contains(&format!("refs[{i}]")))
                .unwrap_or(999);
            expand_log.try_lock().unwrap().push(idx);
            return json!(true);
        }
        // 6. Scroll measure: grows on scroll 1 and 2, stabilizes on scroll 3
        if expr.contains("scrollHeight") {
            let scrolled = scroll_counter.load(Ordering::SeqCst);
            let (h, y, t) = match scrolled {
                0 => (2000, 0, 500),
                1 => (2800, 800, 900),
                2 => (3500, 1600, 1400),
                _ => (3500, 2400, 1400), // stabilized
            };
            return json!({
                "scroll_height": h,
                "client_height": 800,
                "scroll_top": y,
                "text_len": t
            });
        }
        // 7. Scroll action
        if expr.contains("window.scrollTo") {
            scroll_counter.fetch_add(1, Ordering::SeqCst);
            return json!(true);
        }
        json!(null)
    })
    .await;

    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let response = client
        .get("https://example.test/article", fast_pre_extract_options())
        .await
        .unwrap();

    // Consent clicked index 1 (Reject All), NEVER index 0 (Accept All).
    assert_eq!(*clicked_consent.lock().await, vec![1]);

    // Expand clicked ONLY safe buttons 10, 11, 12 (strict max 3, never dangerous 0..3 or 4th/5th).
    assert_eq!(*clicked_expand.lock().await, vec![10, 11, 12]);

    // Scroll performed 3 attempts (steps 1 & 2 grew, step 3 stabilized and stopped early before step 4).
    assert_eq!(scroll_calls.load(Ordering::SeqCst), 3);

    // Recorded actions: 1 consent + 3 expand + 2 productive scrolls = 6 actions.
    assert_eq!(response.actions.len(), 6, "{:?}", response.actions);
    assert_eq!(response.actions[0].kind, PerformedActionKind::Consent);
    assert!(response.actions[0].target.contains("onetrust"));
    assert_eq!(response.actions[1].kind, PerformedActionKind::Expand);
    assert_eq!(response.actions[2].kind, PerformedActionKind::Expand);
    assert_eq!(response.actions[3].kind, PerformedActionKind::Expand);
    assert_eq!(response.actions[4].kind, PerformedActionKind::Scroll);
    assert_eq!(response.actions[5].kind, PerformedActionKind::Scroll);

    // Verify JSON serialization contract.
    let serialized = serde_json::to_value(&response).unwrap();
    let arr = serialized["actions"].as_array().unwrap();
    assert_eq!(arr.len(), 6);
    assert_eq!(arr[0]["kind"], "consent");
    assert_eq!(arr[1]["kind"], "expand");
    assert_eq!(arr[4]["kind"], "scroll");
}

#[tokio::test]
async fn empty_actions_are_omitted_from_serialized_response_and_accept_only_is_ignored() {
    let endpoint = serve_mock_cdp(move |expr| {
        if expr.contains("document.querySelector('main, [role=main]')") && !expr.contains("scrollHeight") {
            return json!(1500);
        }
        // Only an Accept-All button exists -> must NOT be clicked.
        if expr.contains("__rsPreExtractConsent = refs") {
            return json!({
                "candidates": [
                    {
                        "index": 0, "cmp": "didomi", "selector": "#didomi-notice-agree-button",
                        "tag": "button", "text": "Agree & Close", "id": "didomi-notice-agree-button",
                        "classes": "", "is_fixed_overlay": false, "is_clickable_control": true
                    }
                ]
            });
        }
        if expr.contains("__rsPreExtractExpand = refs") {
            return json!({"page_url": "https://example.test/article", "candidates": []});
        }
        // Page fits viewport -> no scroll needed.
        if expr.contains("scrollHeight") {
            return json!({"scroll_height": 700, "client_height": 800, "scroll_top": 0, "text_len": 500});
        }
        json!(null)
    })
    .await;

    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let response = client
        .get("https://example.test/article", fast_pre_extract_options())
        .await
        .unwrap();

    assert!(response.actions.is_empty(), "{:?}", response.actions);
    let serialized = serde_json::to_value(&response).unwrap();
    assert!(
        serialized.get("actions").is_none(),
        "empty actions must be omitted from JSON: {serialized}"
    );
}

#[tokio::test]
async fn scroll_terminates_at_max_scroll_steps_on_infinite_feed() {
    let scroll_calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&scroll_calls);

    let endpoint = serve_mock_cdp(move |expr| {
        if expr.contains("document.querySelector('main, [role=main]')")
            && !expr.contains("scrollHeight")
        {
            return json!(1500);
        }
        if expr.contains("__rsPreExtractConsent = refs") {
            return json!({"candidates": []});
        }
        if expr.contains("__rsPreExtractExpand = refs") {
            return json!({"page_url": "https://example.test/feed", "candidates": []});
        }
        if expr.contains("scrollHeight") {
            let n = counter.load(Ordering::SeqCst) as u64;
            return json!({
                "scroll_height": 2000 + n * 1000,
                "client_height": 800,
                "scroll_top": n * 800,
                "text_len": 500 + n * 400
            });
        }
        if expr.contains("window.scrollTo") {
            counter.fetch_add(1, Ordering::SeqCst);
            return json!(true);
        }
        json!(null)
    })
    .await;

    let mut opts = fast_pre_extract_options();
    opts.pre_extract.max_scroll_steps = 3;

    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let response = client.get("https://example.test/feed", opts).await.unwrap();

    assert_eq!(scroll_calls.load(Ordering::SeqCst), 3);
    assert_eq!(response.actions.len(), 3);
    assert!(response
        .actions
        .iter()
        .all(|a| a.kind == PerformedActionKind::Scroll));
}
