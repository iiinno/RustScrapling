//! Mock CDP tests for Issue #85 (D-048): a synchronous `Page.navigate`
//! (such as Obscura on heavy style-recalculating pages like Reddit) that
//! does not reply until full load must not block reading once the target
//! document has rendered usable, non-interstitial content.
use futures_util::{SinkExt, StreamExt};
use rustscrapling_browser::{BrowserClient, BrowserError};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::Message};

const TARGET: &str = "pending-nav-tab";
const SESSION: &str = "pending-nav-session";

async fn serve_stalled_navigate(
    probes_seq: Vec<Value>,
    emit_commit: bool,
    stop_called: Arc<AtomicBool>,
    probe_count: Arc<AtomicUsize>,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(socket).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let request: Value = serde_json::from_str(&text).unwrap();
            let method = request["method"].as_str().unwrap_or_default();
            if method == "Page.navigate" {
                // Intentionally never send a response for Page.navigate,
                // reproducing Obscura stalling on synchronous navigation.
                if emit_commit {
                    let commit = json!({
                        "method": "Page.frameNavigated",
                        "sessionId": SESSION,
                        "params": {
                            "frame": {
                                "id": TARGET,
                                "loaderId": "slow-loader",
                                "url": "https://www.reddit.com/r/rust/"
                            }
                        }
                    });
                    let _ = ws.send(Message::Text(commit.to_string().into())).await;
                }
                continue;
            }
            let result = match method {
                "Target.createTarget" => json!({"targetId": TARGET}),
                "Target.attachToTarget" => json!({"sessionId": SESSION}),
                "Page.enable"
                | "Page.setLifecycleEventsEnabled"
                | "Emulation.setFocusEmulationEnabled" => json!({}),
                "Page.stopLoading" => {
                    stop_called.store(true, Ordering::SeqCst);
                    json!({})
                }
                "Runtime.evaluate" => {
                    let idx = probe_count.fetch_add(1, Ordering::SeqCst);
                    let val = probes_seq
                        .get(idx)
                        .or_else(|| probes_seq.last())
                        .cloned()
                        .unwrap_or_else(
                            || json!({"href":"about:blank","state":"loading","title":"","len":0}),
                        );
                    json!({"result": {"type": "object", "value": val}})
                }
                "DOM.getDocument" => json!({"root": {
                    "nodeId": 1, "backendNodeId": 1, "nodeType": 9, "nodeName": "#document",
                    "localName": "", "nodeValue": ""
                }}),
                "DOM.getOuterHTML" => {
                    json!({"outerHTML": "<html><body><main>Rendered Rust subreddit posts</main></body></html>"})
                }
                other => panic!("unexpected CDP command: {other}"),
            };
            let _ = ws
                .send(Message::Text(
                    json!({"id": request["id"], "result": result})
                        .to_string()
                        .into(),
                ))
                .await;
        }
    });
    endpoint
}

#[tokio::test]
async fn synchronous_page_navigate_returns_early_when_content_is_ready() {
    let stop_called = Arc::new(AtomicBool::new(false));
    let probe_count = Arc::new(AtomicUsize::new(0));
    let endpoint = serve_stalled_navigate(
        vec![json!({
            "href": "https://www.reddit.com/r/rust/",
            "state": "complete",
            "title": "r/rust",
            "len": 1500.0
        })],
        true,
        stop_called.clone(),
        probe_count.clone(),
    )
    .await;

    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let page = client.open_page(false).await.unwrap();
    let started = Instant::now();
    page.navigate("https://www.reddit.com/r/rust/", Duration::from_secs(10))
        .await
        .expect("ready content must unblock a stalled synchronous Page.navigate");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "early-ready exit took too long: {:?}",
        started.elapsed()
    );
    assert!(stop_called.load(Ordering::SeqCst));
    assert_eq!(probe_count.load(Ordering::SeqCst), 1);
    assert!(page
        .source()
        .await
        .unwrap()
        .contains("Rendered Rust subreddit posts"));
}

#[tokio::test]
async fn synchronous_page_navigate_waits_through_js_challenge_before_returning() {
    let stop_called = Arc::new(AtomicBool::new(false));
    let probe_count = Arc::new(AtomicUsize::new(0));
    let endpoint = serve_stalled_navigate(
        vec![
            // First probe sees Reddit's js_challenge=1 interstitial: must NOT exit.
            json!({
                "href": "https://www.reddit.com/r/rust/?js_challenge=1",
                "state": "complete",
                "title": "Reddit",
                "len": 400.0
            }),
            // Second probe sees the real page in interactive state: needs confirmation.
            json!({
                "href": "https://www.reddit.com/r/rust/",
                "state": "interactive",
                "title": "r/rust",
                "len": 1800.0
            }),
            // Third probe confirms interactive state with substantial content: ready!
            json!({
                "href": "https://www.reddit.com/r/rust/",
                "state": "interactive",
                "title": "r/rust",
                "len": 1950.0
            }),
        ],
        true,
        stop_called.clone(),
        probe_count.clone(),
    )
    .await;

    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let page = client.open_page(false).await.unwrap();
    let started = Instant::now();
    page.navigate("https://www.reddit.com/r/rust/", Duration::from_secs(10))
        .await
        .expect("should finish after challenge clears and content stabilizes");
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "expected early exit after 3 probes, took {:?}",
        started.elapsed()
    );
    assert_eq!(probe_count.load(Ordering::SeqCst), 3);
    assert!(stop_called.load(Ordering::SeqCst));
}

#[tokio::test]
async fn synchronous_page_navigate_still_times_out_when_document_stays_thin() {
    let stop_called = Arc::new(AtomicBool::new(false));
    let probe_count = Arc::new(AtomicUsize::new(0));
    let endpoint = serve_stalled_navigate(
        vec![json!({
            "href": "https://www.reddit.com/r/rust/",
            "state": "complete",
            "title": "Loading...",
            "len": 12.0
        })],
        true,
        stop_called.clone(),
        probe_count.clone(),
    )
    .await;

    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let page = client.open_page(false).await.unwrap();
    let err = page
        .navigate(
            "https://www.reddit.com/r/rust/",
            Duration::from_millis(1600),
        )
        .await
        .expect_err("thin document must not falsely complete navigation");
    assert_eq!(err, BrowserError::Timeout("Page.navigate".into()));
    assert!(probe_count.load(Ordering::SeqCst) >= 1);
    assert!(!stop_called.load(Ordering::SeqCst));
}

#[tokio::test]
async fn synchronous_page_navigate_exits_early_when_loading_content_stabilizes() {
    let stop_called = Arc::new(AtomicBool::new(false));
    let probe_count = Arc::new(AtomicUsize::new(0));
    let endpoint = serve_stalled_navigate(
        vec![
            // Content is still growing while readyState stays "loading".
            json!({
                "href": "https://www.reddit.com/r/rust/",
                "state": "loading",
                "title": "r/rust",
                "len": 600.0
            }),
            // Content reaches ~1500 chars and stabilizes across 4 consecutive probes
            // (with tiny live-ticker jitter on probe 3).
            json!({
                "href": "https://www.reddit.com/r/rust/",
                "state": "loading",
                "title": "r/rust",
                "len": 1500.0
            }),
            json!({
                "href": "https://www.reddit.com/r/rust/",
                "state": "loading",
                "title": "r/rust",
                "len": 1508.0
            }),
            json!({
                "href": "https://www.reddit.com/r/rust/",
                "state": "loading",
                "title": "r/rust",
                "len": 1500.0
            }),
            json!({
                "href": "https://www.reddit.com/r/rust/",
                "state": "loading",
                "title": "r/rust",
                "len": 1502.0
            }),
        ],
        true,
        stop_called.clone(),
        probe_count.clone(),
    )
    .await;

    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let page = client.open_page(false).await.unwrap();
    let started = Instant::now();
    page.navigate("https://www.reddit.com/r/rust/", Duration::from_secs(15))
        .await
        .expect("stable substantial content in loading state must unblock Page.navigate");
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "stable-loading early exit took too long: {:?}",
        started.elapsed()
    );
    assert_eq!(probe_count.load(Ordering::SeqCst), 5);
    assert!(stop_called.load(Ordering::SeqCst));
    assert!(page
        .source()
        .await
        .unwrap()
        .contains("Rendered Rust subreddit posts"));
}
