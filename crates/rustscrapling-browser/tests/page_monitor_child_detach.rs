//! A CDP server that, right after the page is enabled, reports a target
//! detaching and then the main frame reaching `networkIdle`.
//!
//! Chrome sends `Target.detachedFromTarget` inside a page session whenever one
//! of the page's children (an out-of-process iframe, a worker) goes away,
//! which happens on most cross-site navigations. The page monitor used to stop
//! on that event, so a warm Chrome tab that had shown medium.com never saw
//! another lifecycle event: the Cloudflare solver's `networkIdle` wait ran to
//! its 30 s deadline (D-057). Only the page's own detach, which arrives on the
//! parent session, ends the monitor.
use futures_util::{SinkExt, StreamExt};
use rustscrapling_browser::{BrowserAction, BrowserClient, LoadState};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::Message};

const TARGET: &str = "detach-tab";
const SESSION: &str = "detach-session";

/// Serve one page; after `Page.enable`, send `detach` and then the main
/// frame's `networkIdle`.
async fn serve(detach: Value) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(socket).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let request: Value = serde_json::from_str(&text).unwrap();
            let method = request["method"].as_str().unwrap_or_default();
            let result = match method {
                "Target.createTarget" => json!({"targetId":TARGET}),
                "Target.attachToTarget" => json!({"sessionId":SESSION}),
                "Page.enable"
                | "Page.setLifecycleEventsEnabled"
                | "Emulation.setFocusEmulationEnabled" => json!({}),
                other => panic!("unexpected CDP command: {other}"),
            };
            ws.send(Message::Text(
                json!({"id":request["id"],"result":result})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            if method != "Page.enable" {
                continue;
            }
            for event in [
                detach.clone(),
                json!({"method":"Page.lifecycleEvent","sessionId":SESSION,
                    "params":{"frameId":TARGET,"loaderId":"loader","name":"networkIdle"}}),
            ] {
                ws.send(Message::Text(event.to_string().into()))
                    .await
                    .unwrap();
            }
        }
    });
    endpoint
}

async fn network_idle_within(endpoint: &str, timeout_ms: f64) -> bool {
    let client = BrowserClient::connect(endpoint).await.unwrap();
    let page = client.open_page(false).await.unwrap();
    page.run_actions(
        &[BrowserAction::WaitLoad {
            state: LoadState::NetworkIdle,
            timeout_ms,
        }],
        false,
    )
    .await
    .is_ok()
}

#[tokio::test]
async fn a_child_target_detaching_does_not_stop_the_page_monitor() {
    let endpoint = serve(
        json!({"method":"Target.detachedFromTarget","sessionId":SESSION,
        "params":{"sessionId":"child-session","targetId":"child-frame"}}),
    )
    .await;
    assert!(
        network_idle_within(&endpoint, 5_000.0).await,
        "networkIdle after a child detach must still reach the page"
    );
}

#[tokio::test]
async fn the_page_detaching_stops_the_page_monitor() {
    let endpoint = serve(json!({"method":"Target.detachedFromTarget",
        "params":{"sessionId":SESSION,"targetId":TARGET}}))
    .await;
    assert!(
        !network_idle_within(&endpoint, 1_000.0).await,
        "events after the page's own detach must not be applied"
    );
}

#[tokio::test]
async fn network_almost_idle_satisfies_network_idle_wait() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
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
                | "Emulation.setFocusEmulationEnabled" => json!({}),
                other => panic!("unexpected CDP command: {other}"),
            };
            ws.send(Message::Text(
                json!({"id": request["id"], "result": result})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            if method == "Page.enable" {
                let event = json!({
                    "method": "Page.lifecycleEvent",
                    "sessionId": SESSION,
                    "params": {
                        "frameId": TARGET,
                        "loaderId": "loader",
                        "name": "networkAlmostIdle"
                    }
                });
                ws.send(Message::Text(event.to_string().into()))
                    .await
                    .unwrap();
            }
        }
    });
    assert!(
        network_idle_within(&endpoint, 5_000.0).await,
        "networkAlmostIdle must satisfy LoadState::NetworkIdle"
    );
}
