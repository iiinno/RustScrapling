//! Mock CDP tests for Issue #85 (D-048): a synchronous `Page.navigate`
//! (such as Obscura on heavy style-recalculating pages like Reddit) that
//! does not reply until full load must not block reading once the target
//! document has rendered usable, non-interstitial content.
use futures_util::{SinkExt, StreamExt};
use rustscrapling_browser::{BrowserClient, BrowserError, BrowserGetOptions, PageWait};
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

#[tokio::test]
async fn explicit_page_wait_disables_early_ready_short_circuit() {
    let stop_called = Arc::new(AtomicBool::new(false));
    let probe_count = Arc::new(AtomicUsize::new(0));
    let nav_replied = Arc::new(AtomicBool::new(false));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let stop_flag = stop_called.clone();
    let probes = probe_count.clone();
    let nav_flag = nav_replied.clone();
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let (mut sink, mut stream) = accept_async(socket).await.unwrap().split();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Message>();
        let writer = tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if sink.send(msg).await.is_err() {
                    break;
                }
            }
        });
        while let Some(Ok(Message::Text(text))) = stream.next().await {
            let request: Value = serde_json::from_str(&text).unwrap();
            let method = request["method"].as_str().unwrap_or_default();
            if method == "Page.navigate" {
                let nav_id = request["id"].clone();
                let tx_nav = tx.clone();
                let nav_flag = nav_flag.clone();
                // Emit commit immediately so readiness probes start after READY_LOAD_GRACE,
                // then reply to Page.navigate after ~1.2s (after probes already saw ready DOM).
                let commit = json!({
                    "method": "Page.frameNavigated",
                    "sessionId": SESSION,
                    "params": {
                        "frame": {
                            "id": TARGET,
                            "loaderId": "wait-loader",
                            "url": "https://www.reddit.com/r/rust/"
                        }
                    }
                });
                let _ = tx.send(Message::Text(commit.to_string().into()));
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(1200)).await;
                    nav_flag.store(true, Ordering::SeqCst);
                    let ack = json!({
                        "id": nav_id,
                        "result": {"frameId": TARGET, "loaderId": "wait-loader"}
                    });
                    let _ = tx_nav.send(Message::Text(ack.to_string().into()));
                    let commit2 = json!({
                        "method": "Page.frameNavigated",
                        "sessionId": SESSION,
                        "params": {
                            "frame": {
                                "id": TARGET,
                                "loaderId": "wait-loader",
                                "url": "https://www.reddit.com/r/rust/"
                            }
                        }
                    });
                    let _ = tx_nav.send(Message::Text(commit2.to_string().into()));
                    let load = json!({
                        "method": "Page.loadEventFired",
                        "sessionId": SESSION,
                        "params": {"timestamp": 1.0}
                    });
                    let _ = tx_nav.send(Message::Text(load.to_string().into()));
                });
                continue;
            }
            let result = match method {
                "Target.createTarget" => json!({"targetId": TARGET}),
                "Target.attachToTarget" => json!({"sessionId": SESSION}),
                "Page.enable"
                | "Page.setLifecycleEventsEnabled"
                | "Emulation.setFocusEmulationEnabled"
                | "Network.enable" => json!({}),
                "Page.stopLoading" => {
                    stop_flag.store(true, Ordering::SeqCst);
                    json!({})
                }
                "Runtime.evaluate" => {
                    probes.fetch_add(1, Ordering::SeqCst);
                    json!({
                        "result": {
                            "type": "object",
                            "value": {
                                "href": "https://www.reddit.com/r/rust/",
                                "state": "complete",
                                "title": "r/rust",
                                "len": 2000.0
                            }
                        }
                    })
                }
                "DOM.getDocument" => json!({"root": {
                    "nodeId": 1, "backendNodeId": 1, "nodeType": 9, "nodeName": "#document",
                    "localName": "", "nodeValue": ""
                }}),
                "DOM.getOuterHTML" => {
                    json!({"outerHTML": "<html><body><main>Full waited page</main></body></html>"})
                }
                other => panic!("unexpected CDP command: {other}"),
            };
            let _ = tx.send(Message::Text(
                json!({"id": request["id"], "result": result})
                    .to_string()
                    .into(),
            ));
        }
        drop(tx);
        let _ = writer.await;
    });

    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let options = BrowserGetOptions {
        navigation_timeout: Duration::from_secs(10),
        capture_network: false,
        wait: PageWait {
            wait_ms: Some(50),
            ..PageWait::default()
        },
        ..BrowserGetOptions::default()
    };
    let response = client
        .get("https://www.reddit.com/r/rust/", options)
        .await
        .expect("explicit PageWait should complete after Page.navigate ack");
    assert!(
        nav_replied.load(Ordering::SeqCst),
        "explicit PageWait must wait for Page.navigate reply instead of short-circuiting"
    );
    assert!(
        !stop_called.load(Ordering::SeqCst),
        "explicit PageWait must not call Page.stopLoading"
    );
    assert!(response.body.contains("Full waited page"));
}

#[tokio::test]
async fn page_navigate_error_text_fails_immediately_without_early_readiness() {
    let stop_called = Arc::new(AtomicBool::new(false));
    let probe_count = Arc::new(AtomicUsize::new(0));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let stop_flag = stop_called.clone();
    let probes = probe_count.clone();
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
                "Page.navigate" => {
                    json!({"frameId": TARGET, "errorText": "net::ERR_NAME_NOT_RESOLVED"})
                }
                "Page.stopLoading" => {
                    stop_flag.store(true, Ordering::SeqCst);
                    json!({})
                }
                "Runtime.evaluate" => {
                    probes.fetch_add(1, Ordering::SeqCst);
                    json!({"result": {"type": "object", "value": {}}})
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

    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let page = client.open_page(false).await.unwrap();
    let err = page
        .navigate("https://nonexistent.invalid/", Duration::from_secs(10))
        .await
        .expect_err("Page.navigate errorText must fail navigation");
    assert_eq!(
        err,
        BrowserError::Protocol("net::ERR_NAME_NOT_RESOLVED".into())
    );
    assert_eq!(probe_count.load(Ordering::SeqCst), 0);
    assert!(!stop_called.load(Ordering::SeqCst));
}

#[tokio::test]
async fn normal_fast_page_navigate_completes_without_probing() {
    let stop_called = Arc::new(AtomicBool::new(false));
    let probe_count = Arc::new(AtomicUsize::new(0));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let stop_flag = stop_called.clone();
    let probes = probe_count.clone();
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(socket).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let request: Value = serde_json::from_str(&text).unwrap();
            let method = request["method"].as_str().unwrap_or_default();
            if method == "Page.navigate" {
                let ack = json!({
                    "id": request["id"],
                    "result": {"frameId": TARGET, "loaderId": "fast-loader"}
                });
                let _ = ws.send(Message::Text(ack.to_string().into())).await;
                let commit = json!({
                    "method": "Page.frameNavigated",
                    "sessionId": SESSION,
                    "params": {
                        "frame": {
                            "id": TARGET,
                            "loaderId": "fast-loader",
                            "url": "https://example.test/"
                        }
                    }
                });
                let _ = ws.send(Message::Text(commit.to_string().into())).await;
                let load = json!({
                    "method": "Page.loadEventFired",
                    "sessionId": SESSION,
                    "params": {"timestamp": 1.0}
                });
                let _ = ws.send(Message::Text(load.to_string().into())).await;
                continue;
            }
            let result = match method {
                "Target.createTarget" => json!({"targetId": TARGET}),
                "Target.attachToTarget" => json!({"sessionId": SESSION}),
                "Page.enable"
                | "Page.setLifecycleEventsEnabled"
                | "Emulation.setFocusEmulationEnabled" => json!({}),
                "Page.stopLoading" => {
                    stop_flag.store(true, Ordering::SeqCst);
                    json!({})
                }
                "Runtime.evaluate" => {
                    probes.fetch_add(1, Ordering::SeqCst);
                    json!({"result": {"type": "object", "value": {}}})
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

    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let page = client.open_page(false).await.unwrap();
    let started = Instant::now();
    page.navigate("https://example.test/", Duration::from_secs(10))
        .await
        .expect("normal fast Page.navigate must succeed");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(probe_count.load(Ordering::SeqCst), 0);
    assert!(!stop_called.load(Ordering::SeqCst));
}
