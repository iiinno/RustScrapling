//! A CDP server that commits a navigation without ever emitting the main
//! frame's `load`. Obscura v0.2.7 drops the whole load phase when its own
//! navigation lifecycle ends in the failed state, and webscraper.io then read
//! as `Page.loadEventFired` timeout even though the document was parsed. The
//! wait now finishes on `document.readyState`; the caller's deadline is not
//! extended, so a document that never leaves `loading` still times out.
use futures_util::{SinkExt, StreamExt};
use rustscrapling_browser::{BrowserClient, BrowserError};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::Message};

const TARGET: &str = "ready-tab";
const SESSION: &str = "ready-session";

async fn serve_ready_states(states: Vec<&'static str>, probes: Arc<AtomicUsize>) -> String {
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
                | "Emulation.setFocusEmulationEnabled"
                | "Page.stopLoading" => json!({}),
                "Page.navigate" => json!({"frameId":TARGET,"loaderId":"nav-loader"}),
                "Runtime.evaluate" => {
                    let seen = probes.fetch_add(1, Ordering::Relaxed);
                    let state = states.get(seen).copied().unwrap_or("loading");
                    json!({"result":{"type":"string","value":state}})
                }
                "Page.getFrameTree" => {
                    json!({"frameTree":{"frame":{"id":TARGET,"url":"http://example.test/ready"}}})
                }
                "DOM.getDocument" => json!({"root":{
                    "nodeId":1,"backendNodeId":1,"nodeType":9,"nodeName":"#document",
                    "localName":"","nodeValue":""
                }}),
                "DOM.getOuterHTML" => {
                    json!({"outerHTML":"<html><body>parsed without a load event</body></html>"})
                }
                other => panic!("unexpected CDP command: {other}"),
            };
            ws.send(Message::Text(
                json!({"id":request["id"],"result":result})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            if method != "Page.navigate" {
                continue;
            }
            // Commit only: no lifecycle "load", no Page.loadEventFired.
            for event in [
                json!({"method":"Page.lifecycleEvent","sessionId":SESSION,
                    "params":{"frameId":TARGET,"loaderId":"nav-loader","name":"init"}}),
                json!({"method":"Page.frameNavigated","sessionId":SESSION,
                    "params":{"frame":{"id":TARGET,"loaderId":"nav-loader",
                        "url":"http://example.test/ready"}}}),
                json!({"method":"Page.lifecycleEvent","sessionId":SESSION,
                    "params":{"frameId":TARGET,"loaderId":"nav-loader","name":"commit"}}),
            ] {
                ws.send(Message::Text(event.to_string().into()))
                    .await
                    .unwrap();
            }
        }
    });
    endpoint
}

#[tokio::test]
async fn a_committed_document_ends_the_wait_when_ready_state_completes() {
    let probes = Arc::new(AtomicUsize::new(0));
    let endpoint = serve_ready_states(vec!["loading", "complete"], probes.clone()).await;
    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let page = client.open_page(false).await.unwrap();
    let started = Instant::now();
    page.navigate("http://example.test/ready", Duration::from_secs(5))
        .await
        .expect("a parsed document must not need the load event");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "readiness polling must finish well inside the navigation deadline ({:?})",
        started.elapsed()
    );
    assert_eq!(probes.load(Ordering::Relaxed), 2);
    assert!(page
        .source()
        .await
        .unwrap()
        .contains("parsed without a load event"));
}

#[tokio::test]
async fn interactive_needs_a_second_probe_before_it_counts() {
    let probes = Arc::new(AtomicUsize::new(0));
    let endpoint = serve_ready_states(vec!["interactive", "interactive"], probes.clone()).await;
    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let page = client.open_page(false).await.unwrap();
    page.navigate("http://example.test/ready", Duration::from_secs(5))
        .await
        .expect("two interactive probes are a parsed document");
    assert_eq!(probes.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn a_document_stuck_in_loading_still_times_out() {
    let probes = Arc::new(AtomicUsize::new(0));
    let endpoint = serve_ready_states(vec!["loading"; 64], probes.clone()).await;
    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let page = client.open_page(false).await.unwrap();
    let started = Instant::now();
    let error = page
        .navigate("http://example.test/ready", Duration::from_millis(900))
        .await
        .expect_err("polling must not turn an unparsed document into a success");
    assert_eq!(error, BrowserError::Timeout("Page.loadEventFired".into()));
    assert!(
        probes.load(Ordering::Relaxed) > 0,
        "the readiness probe must have run before the timeout"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the caller's deadline must still bound the readiness wait ({:?})",
        started.elapsed()
    );
}

/// Obscura reports the navigation's loader id on the lifecycle stream but a
/// different one on `frameNavigated` for a challenged document (observed on
/// datatracker.ietf.org: the load events were all there, but the frame event
/// never matched, so the wait ran to the deadline).
#[tokio::test]
async fn a_main_frame_commit_lifecycle_commits_without_a_matching_frame_event() {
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
                | "Emulation.setFocusEmulationEnabled"
                | "Page.stopLoading" => json!({}),
                "Page.navigate" => json!({"frameId":TARGET,"loaderId":"nav-loader"}),
                "DOM.getDocument" => json!({"root":{
                    "nodeId":1,"backendNodeId":1,"nodeType":9,"nodeName":"#document",
                    "localName":"","nodeValue":""
                }}),
                "DOM.getOuterHTML" => {
                    json!({"outerHTML":"<html><body>challenged document</body></html>"})
                }
                other => panic!("unexpected CDP command: {other}"),
            };
            ws.send(Message::Text(
                json!({"id":request["id"],"result":result})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            if method != "Page.navigate" {
                continue;
            }
            for event in [
                json!({"method":"Page.lifecycleEvent","sessionId":SESSION,
                    "params":{"frameId":TARGET,"loaderId":"nav-loader","name":"init"}}),
                // The frame event names the about:blank loader, not this one.
                json!({"method":"Page.frameNavigated","sessionId":SESSION,
                    "params":{"frame":{"id":TARGET,"loaderId":"blank-loader",
                        "url":"http://example.test/blocked"}}}),
                json!({"method":"Page.lifecycleEvent","sessionId":SESSION,
                    "params":{"frameId":TARGET,"loaderId":"nav-loader","name":"commit"}}),
                json!({"method":"Page.lifecycleEvent","sessionId":SESSION,
                    "params":{"frameId":TARGET,"loaderId":"nav-loader",
                        "name":"DOMContentLoaded"}}),
                json!({"method":"Page.lifecycleEvent","sessionId":SESSION,
                    "params":{"frameId":TARGET,"loaderId":"nav-loader","name":"load"}}),
                json!({"method":"Page.loadEventFired","sessionId":SESSION,
                    "params":{"timestamp":1.0}}),
            ] {
                ws.send(Message::Text(event.to_string().into()))
                    .await
                    .unwrap();
            }
        }
    });
    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let page = client.open_page(false).await.unwrap();
    let started = Instant::now();
    page.navigate("http://example.test/blocked", Duration::from_secs(5))
        .await
        .expect("the loader-matched commit lifecycle is the commit");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "the load event must end the wait immediately ({:?})",
        started.elapsed()
    );
    assert!(page.source().await.unwrap().contains("challenged document"));
}

async fn serve_post_commit_probes(
    probes_seq: Vec<Value>,
    probes: Arc<AtomicUsize>,
    stop_called: Arc<std::sync::atomic::AtomicBool>,
) -> String {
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
                "Page.stopLoading" => {
                    stop_called.store(true, Ordering::SeqCst);
                    json!({})
                }
                "Page.navigate" => json!({"frameId":TARGET,"loaderId":"nav-loader"}),
                "Runtime.evaluate" => {
                    let seen = probes.fetch_add(1, Ordering::SeqCst);
                    let val = probes_seq
                        .get(seen)
                        .or_else(|| probes_seq.last())
                        .cloned()
                        .unwrap_or_else(
                            || json!({"href":"http://example.test/ready","state":"loading","title":"","len":0}),
                        );
                    json!({"result":{"type":"object","value":val}})
                }
                "DOM.getDocument" => json!({"root":{
                    "nodeId":1,"backendNodeId":1,"nodeType":9,"nodeName":"#document",
                    "localName":"","nodeValue":""
                }}),
                "DOM.getOuterHTML" => {
                    json!({"outerHTML":"<html><body><main>Stable loading article body</main></body></html>"})
                }
                other => panic!("unexpected CDP command: {other}"),
            };
            ws.send(Message::Text(
                json!({"id":request["id"],"result":result})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            if method != "Page.navigate" {
                continue;
            }
            for event in [
                json!({"method":"Page.lifecycleEvent","sessionId":SESSION,
                    "params":{"frameId":TARGET,"loaderId":"nav-loader","name":"init"}}),
                json!({"method":"Page.frameNavigated","sessionId":SESSION,
                    "params":{"frame":{"id":TARGET,"loaderId":"nav-loader",
                        "url":"http://example.test/ready"}}}),
                json!({"method":"Page.lifecycleEvent","sessionId":SESSION,
                    "params":{"frameId":TARGET,"loaderId":"nav-loader","name":"commit"}}),
            ] {
                ws.send(Message::Text(event.to_string().into()))
                    .await
                    .unwrap();
            }
        }
    });
    endpoint
}

#[tokio::test]
async fn a_committed_document_stuck_in_loading_exits_early_when_content_stabilizes() {
    let probes = Arc::new(AtomicUsize::new(0));
    let stop_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let endpoint = serve_post_commit_probes(
        vec![json!({
            "href": "http://example.test/ready",
            "state": "loading",
            "title": "Article",
            "len": 1600.0
        })],
        probes.clone(),
        stop_called.clone(),
    )
    .await;
    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let page = client.open_page(false).await.unwrap();
    let started = Instant::now();
    page.navigate("http://example.test/ready", Duration::from_secs(10))
        .await
        .expect("committed page with stable substantial text must not burn the full deadline");
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "post-commit stable-loading exit took too long ({:?})",
        started.elapsed()
    );
    assert_eq!(probes.load(Ordering::SeqCst), 4);
    assert!(stop_called.load(Ordering::SeqCst));
    assert!(page
        .source()
        .await
        .unwrap()
        .contains("Stable loading article body"));
}

#[tokio::test]
async fn a_committed_document_stuck_in_loading_with_thin_text_still_times_out() {
    let probes = Arc::new(AtomicUsize::new(0));
    let stop_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let endpoint = serve_post_commit_probes(
        vec![json!({
            "href": "http://example.test/ready",
            "state": "loading",
            "title": "Loading...",
            "len": 200.0
        })],
        probes.clone(),
        stop_called.clone(),
    )
    .await;
    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let page = client.open_page(false).await.unwrap();
    let error = page
        .navigate("http://example.test/ready", Duration::from_millis(1200))
        .await
        .expect_err("thin loading page below stability floor must still time out");
    assert_eq!(error, BrowserError::Timeout("Page.loadEventFired".into()));
    assert!(probes.load(Ordering::SeqCst) >= 1);
}
