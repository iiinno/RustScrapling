//! Fast deterministic mock CDP tests for per-vendor Chrome WAF strategies (#129).
//!
//! Verifies without a real Chrome binary that:
//! 1. Non-Cloudflare WAF interstitials (DataDome, Akamai, PerimeterX, AWS WAF,
//!    Incapsula) settle and succeed once the rendered DOM clears.
//! 2. Unresolved WAF block/challenge pages after Chrome finishes always return
//!    `BrowserError::Blocked` (never `Ok`).

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use futures_util::{SinkExt, StreamExt};
use rustscrapling_browser::{
    BrowserClient, BrowserError, BrowserGetOptions, WafChallengeVendor, WafSolveStrategy,
};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::Message};

const CLEARED_HTML: &str = "<html><head><title>Article</title></head><body>\
<main><h1>Cleared content</h1><p>This page has enough real rendered article text \
to verify that the Chrome WAF settle strategy completed cleanly and returned the \
actual destination document rather than an interstitial.</p></main></body></html>";

struct MockWafState {
    challenge_html: &'static str,
    /// Number of `DOM.getOuterHTML` reads that return `challenge_html` before
    /// switching to `CLEARED_HTML`. `usize::MAX` never clears.
    clears_after_reads: usize,
    reads: AtomicUsize,
}

impl MockWafState {
    fn next_html(&self) -> &'static str {
        let seen = self.reads.fetch_add(1, Ordering::SeqCst);
        if seen >= self.clears_after_reads {
            CLEARED_HTML
        } else {
            self.challenge_html
        }
    }
}

async fn spawn_mock_cdp(challenge_html: &'static str, clears_after_reads: usize) -> BrowserClient {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let endpoint = format!("ws://{}", listener.local_addr().expect("addr"));
    let state = Arc::new(MockWafState {
        challenge_html,
        clears_after_reads,
        reads: AtomicUsize::new(0),
    });

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut socket = accept_async(stream).await.expect("CDP handshake");
        while let Some(Ok(Message::Text(raw))) = socket.next().await {
            let command: Value = serde_json::from_str(&raw).expect("CDP command");
            let method = command["method"].as_str().unwrap_or_default();
            let params = &command["params"];
            let declaration = params["functionDeclaration"].as_str().unwrap_or_default();

            let result = match method {
                "Target.createTarget" => json!({"targetId": "waf-tab"}),
                "Target.attachToTarget" => json!({"sessionId": "waf-page"}),
                "Page.enable"
                | "Page.setLifecycleEventsEnabled"
                | "Emulation.setFocusEmulationEnabled"
                | "Network.enable"
                | "Runtime.releaseObjectGroup" => json!({}),
                "Page.navigate" => json!({"frameId": "waf-tab", "loaderId": "waf-loader"}),
                "Page.createIsolatedWorld" => json!({"executionContextId": 7}),
                "Page.getFrameTree" => json!({"frameTree": {
                    "frame": {"id": "waf-tab", "url": "https://protected.example/page"}
                }}),
                "Target.getTargets" => json!({"targetInfos": []}),
                "DOM.getDocument" => json!({"root": {
                    "nodeId": 1, "backendNodeId": 1, "nodeType": 9, "nodeName": "#document",
                    "localName": "", "nodeValue": ""
                }}),
                "DOM.getOuterHTML" => json!({"outerHTML": state.next_html()}),
                "Runtime.evaluate" => {
                    let expr = params["expression"].as_str().unwrap_or_default();
                    if expr.contains("innerText") || expr.contains("textContent") {
                        json!({"result": {"type": "number", "value": 400}})
                    } else if expr.contains("location.href") {
                        json!({"result": {"type": "string", "value": "https://protected.example/page"}})
                    } else {
                        json!({"result": {"type": "string", "value": "complete"}})
                    }
                }
                "Runtime.callFunctionOn" => {
                    let value = if declaration.contains("document.readyState") {
                        json!("complete")
                    } else {
                        Value::Null
                    };
                    json!({"result": {"type": "object", "value": value}})
                }
                other => panic!("unexpected CDP method in mock WAF test: {other}"),
            };

            let reply = json!({"id": command["id"], "result": result});
            socket
                .send(Message::Text(reply.to_string().into()))
                .await
                .expect("CDP reply");

            if method == "Page.navigate" {
                let events = [
                    json!({
                        "method": "Network.responseReceived",
                        "sessionId": "waf-page",
                        "params": {
                            "requestId": "req-1",
                            "loaderId": "waf-loader",
                            "timestamp": 1.0,
                            "type": "Document",
                            "response": {
                                "url": "https://protected.example/page",
                                "status": 200,
                                "statusText": "OK",
                                "headers": {"content-type": "text/html"}
                            },
                            "frameId": "waf-tab"
                        }
                    }),
                    json!({
                        "method": "Page.frameNavigated",
                        "sessionId": "waf-page",
                        "params": {
                            "frame": {
                                "id": "waf-tab",
                                "loaderId": "waf-loader",
                                "url": "https://protected.example/page"
                            }
                        }
                    }),
                    json!({
                        "method": "Page.lifecycleEvent",
                        "sessionId": "waf-page",
                        "params": {
                            "frameId": "waf-tab",
                            "loaderId": "waf-loader",
                            "name": "DOMContentLoaded"
                        }
                    }),
                    json!({
                        "method": "Page.lifecycleEvent",
                        "sessionId": "waf-page",
                        "params": {
                            "frameId": "waf-tab",
                            "loaderId": "waf-loader",
                            "name": "load"
                        }
                    }),
                ];
                for event in events {
                    socket
                        .send(Message::Text(event.to_string().into()))
                        .await
                        .expect("CDP event");
                }
            }
        }
    });

    BrowserClient::connect(&endpoint)
        .await
        .expect("connect mock CDP")
}

fn fast_strategy(vendor: WafChallengeVendor) -> WafSolveStrategy {
    let mut strategy = vendor.default_strategy();
    strategy.challenge_settle_timeout_ms = 400;
    strategy.passive_wait_ms = 120;
    strategy.max_settle_cycles = 2;
    strategy.poll_interval_ms = 25;
    strategy
}

#[tokio::test]
async fn non_cloudflare_waf_challenges_clear_after_js_settle_wait() {
    let cases = [
        (
            WafChallengeVendor::DataDome,
            "<html><script src='https://geo.captcha-delivery.com/c.js'></script></html>",
        ),
        (
            WafChallengeVendor::Akamai,
            "<html><title>Access Denied</title>Reference #18.abc.edgesuite.net</html>",
        ),
        (
            WafChallengeVendor::PerimeterX,
            "<html><div id='px-captcha'></div><script src='https://captcha.px-cdn.net/a.js'></script></html>",
        ),
        (
            WafChallengeVendor::AwsWaf,
            "<html><script src='https://token.awswaf.com/challenge.js'></script></html>",
        ),
        (
            WafChallengeVendor::Incapsula,
            "<html><body>Request unsuccessful. Incapsula incident ID: 777</body></html>",
        ),
    ];

    for (vendor, challenge_html) in cases {
        let client = spawn_mock_cdp(challenge_html, 2).await;
        let strategy = fast_strategy(vendor);
        let resp = client
            .get_solving_waf(
                "https://protected.example/page",
                BrowserGetOptions {
                    capture_network: true,
                    capture_network_bodies: false,
                    ..Default::default()
                },
                vendor,
                strategy,
                1_000.0,
            )
            .await
            .unwrap_or_else(|e| panic!("vendor {vendor} should clear after settle: {e:?}"));
        assert_eq!(resp.status, Some(200));
        assert!(resp.body.contains("Cleared content"), "vendor {vendor}");
        let _ = client.shutdown().await;
    }
}

#[tokio::test]
async fn unresolved_waf_block_page_returns_blocked_error_never_ok() {
    let cases = [
        (
            WafChallengeVendor::DataDome,
            "<html><script src='https://geo.captcha-delivery.com/c.js'></script></html>",
        ),
        (
            WafChallengeVendor::Akamai,
            "<html><title>Access Denied</title>Reference #18.abc.edgesuite.net</html>",
        ),
        (
            WafChallengeVendor::PerimeterX,
            "<html><div id='px-captcha'></div><script src='https://captcha.px-cdn.net/a.js'></script></html>",
        ),
        (
            WafChallengeVendor::AwsWaf,
            "<html><script src='https://token.awswaf.com/challenge.js'></script></html>",
        ),
        (
            WafChallengeVendor::Incapsula,
            "<html><body>Request unsuccessful. Incapsula incident ID: 777</body></html>",
        ),
    ];

    for (vendor, challenge_html) in cases {
        let client = spawn_mock_cdp(challenge_html, usize::MAX).await;
        let strategy = fast_strategy(vendor);
        let err = client
            .get_solving_waf(
                "https://protected.example/page",
                BrowserGetOptions {
                    capture_network: true,
                    capture_network_bodies: false,
                    ..Default::default()
                },
                vendor,
                strategy,
                1_000.0,
            )
            .await
            .expect_err("unresolved WAF page must return Blocked, never Ok");
        match err {
            BrowserError::Blocked(msg) => {
                assert!(
                    msg.contains(vendor.as_str()),
                    "Blocked message should name vendor {vendor}: {msg}"
                );
            }
            other => panic!("expected BrowserError::Blocked for {vendor}, got {other:?}"),
        }
        let _ = client.shutdown().await;
    }
}
