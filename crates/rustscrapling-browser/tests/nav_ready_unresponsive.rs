//! Mock CDP tests for Issue #85 (upstream `h4ckf0r0day/obscura#1721`):
//! early detection of a wedged/unresponsive CDP server during `Page.navigate`
//! without penalizing slow-but-alive navigations, transient CDP errors, or
//! active event streams.
use futures_util::{SinkExt, StreamExt};
use rustscrapling_browser::{BrowserClient, BrowserError};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::Message};

const TARGET: &str = "unresponsive-nav-tab";
const SESSION: &str = "unresponsive-nav-session";

enum ProbeAction {
    /// Drop the request without replying so the probe times out.
    Ignore,
    /// Drop the request and emit a session-scoped CDP event after `delay`.
    IgnoreAndEmitEvent(Duration),
    /// Reply with a `Runtime.evaluate` value object.
    Reply(Value),
    /// Reply with a CDP protocol error object.
    ProtocolError(i64, &'static str),
    /// Immediately close the WebSocket connection.
    Disconnect,
}

async fn serve_probe_script(
    emit_commit: bool,
    probe_count: Arc<AtomicUsize>,
    script: impl Fn(usize) -> ProbeAction + Send + Sync + 'static,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let script = Arc::new(script);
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
                if emit_commit {
                    let commit = json!({
                        "method": "Page.frameNavigated",
                        "sessionId": SESSION,
                        "params": {
                            "frame": {
                                "id": TARGET,
                                "loaderId": "stalled-loader",
                                "url": "https://www.reddit.com/r/rust/"
                            }
                        }
                    });
                    let _ = tx.send(Message::Text(commit.to_string().into()));
                }
                continue;
            }
            if method == "Runtime.evaluate" {
                let idx = probe_count.fetch_add(1, Ordering::SeqCst);
                match script(idx) {
                    ProbeAction::Ignore => {}
                    ProbeAction::IgnoreAndEmitEvent(delay) => {
                        let tx_ev = tx.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(delay).await;
                            let ev = json!({
                                "method": "Page.lifecycleEvent",
                                "sessionId": SESSION,
                                "params": {
                                    "frameId": TARGET,
                                    "loaderId": "stalled-loader",
                                    "name": "DOMContentLoaded"
                                }
                            });
                            let _ = tx_ev.send(Message::Text(ev.to_string().into()));
                        });
                    }
                    ProbeAction::Reply(val) => {
                        let resp = json!({
                            "id": request["id"],
                            "result": {"result": {"type": "object", "value": val}}
                        });
                        let _ = tx.send(Message::Text(resp.to_string().into()));
                    }
                    ProbeAction::ProtocolError(code, msg) => {
                        let resp = json!({
                            "id": request["id"],
                            "error": {"code": code, "message": msg}
                        });
                        let _ = tx.send(Message::Text(resp.to_string().into()));
                    }
                    ProbeAction::Disconnect => {
                        drop(tx);
                        writer.abort();
                        return;
                    }
                }
                continue;
            }
            let result = match method {
                "Target.createTarget" => json!({"targetId": TARGET}),
                "Target.attachToTarget" => json!({"sessionId": SESSION}),
                "Page.enable"
                | "Page.setLifecycleEventsEnabled"
                | "Emulation.setFocusEmulationEnabled"
                | "Page.stopLoading" => json!({}),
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
    endpoint
}

fn loading_probe() -> Value {
    json!({
        "href": "https://www.reddit.com/r/rust/",
        "state": "loading",
        "title": "Loading...",
        "len": 10.0
    })
}

fn ready_probe() -> Value {
    json!({
        "href": "https://www.reddit.com/r/rust/",
        "state": "complete",
        "title": "r/rust",
        "len": 1500.0
    })
}

#[tokio::test]
async fn wedged_cdp_server_fails_fast_with_unresponsive_timeout() {
    let probe_count = Arc::new(AtomicUsize::new(0));
    let endpoint = serve_probe_script(false, probe_count.clone(), |_| ProbeAction::Ignore).await;

    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let page = client.open_page(false).await.unwrap();
    let started = Instant::now();
    let err = page
        .navigate("https://www.reddit.com/r/rust/", Duration::from_secs(30))
        .await
        .expect_err("wedged CDP server must fail fast before 30 s deadline");

    let elapsed = started.elapsed();
    assert_eq!(
        err,
        BrowserError::Timeout("Page.navigate (CDP unresponsive)".into())
    );
    assert_eq!(probe_count.load(Ordering::SeqCst), 6);
    assert!(
        elapsed < Duration::from_secs(14),
        "unresponsive CDP server took too long to abort: {elapsed:?}"
    );
}

#[tokio::test]
async fn slow_but_alive_cdp_server_does_not_trip_unresponsive_limit() {
    let probe_count = Arc::new(AtomicUsize::new(0));
    // Reply to 7 probes (> UNRESPONSIVE_PROBE_LIMIT of 6) with "loading" before
    // returning ready content on probe #8.
    let endpoint = serve_probe_script(true, probe_count.clone(), |idx| {
        if idx < 7 {
            ProbeAction::Reply(loading_probe())
        } else {
            ProbeAction::Reply(ready_probe())
        }
    })
    .await;

    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let page = client.open_page(false).await.unwrap();
    page.navigate("https://www.reddit.com/r/rust/", Duration::from_secs(20))
        .await
        .expect("alive CDP server answering probes must not trip unresponsive timeout");
    assert_eq!(probe_count.load(Ordering::SeqCst), 8);
}

#[tokio::test]
async fn cdp_protocol_error_on_probe_resets_consecutive_timeout_count() {
    let probe_count = Arc::new(AtomicUsize::new(0));
    // 4 timeouts, then a transient CDP protocol error (e.g. redirect destroying
    // the execution context), then 3 more timeouts (7 total > 6, never 6 in a
    // row), then ready content.
    let endpoint = serve_probe_script(true, probe_count.clone(), |idx| match idx {
        0..=3 => ProbeAction::Ignore,
        4 => ProbeAction::ProtocolError(-32000, "Execution context was destroyed"),
        5..=7 => ProbeAction::Ignore,
        _ => ProbeAction::Reply(ready_probe()),
    })
    .await;

    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let page = client.open_page(false).await.unwrap();
    page.navigate("https://www.reddit.com/r/rust/", Duration::from_secs(30))
        .await
        .expect("CDP protocol error proves server liveness and must reset timeout streak");
    assert_eq!(probe_count.load(Ordering::SeqCst), 9);
}

#[tokio::test]
async fn session_event_between_timed_out_probes_resets_counter() {
    let probe_count = Arc::new(AtomicUsize::new(0));
    // 4 timeouts; emit a session CDP event during the interval after probe #4
    // times out (~950 ms after dispatch, between 800 ms timeout and 1300 ms
    // next probe), then 3 more timeouts (7 total > 6, never 6 consecutive),
    // then ready content.
    let endpoint = serve_probe_script(true, probe_count.clone(), |idx| match idx {
        0..=2 => ProbeAction::Ignore,
        3 => ProbeAction::IgnoreAndEmitEvent(Duration::from_millis(950)),
        4..=6 => ProbeAction::Ignore,
        _ => ProbeAction::Reply(ready_probe()),
    })
    .await;

    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let page = client.open_page(false).await.unwrap();
    page.navigate("https://www.reddit.com/r/rust/", Duration::from_secs(30))
        .await
        .expect("session event proves server liveness and must reset timeout streak");
    assert_eq!(probe_count.load(Ordering::SeqCst), 8);
}

#[tokio::test]
async fn disconnect_during_probe_aborts_promptly() {
    let probe_count = Arc::new(AtomicUsize::new(0));
    let endpoint = serve_probe_script(true, probe_count.clone(), |_| ProbeAction::Disconnect).await;

    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let page = client.open_page(false).await.unwrap();
    let started = Instant::now();
    let err = page
        .navigate("https://www.reddit.com/r/rust/", Duration::from_secs(30))
        .await
        .expect_err("closing transport during probe must abort immediately");

    assert_eq!(err, BrowserError::Disconnected);
    assert_eq!(probe_count.load(Ordering::SeqCst), 1);
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "disconnect during probe waited too long: {:?}",
        started.elapsed()
    );
}
