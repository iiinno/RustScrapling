//! Exercises `solve_cloudflare`'s retry loop without a Chrome executable: the
//! CDP server serves a managed interstitial that clears only after a chosen
//! number of widget presses, and records the commands the solver sends.
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};

use futures_util::{SinkExt, StreamExt};
use rustscrapling_browser::{solve_cloudflare, BrowserClient, BrowserError};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::Message};

const CHALLENGE: &str = "<html><head><title>Just a moment...</title></head><body>\
<div id=\"cf-chl-widget\"><p>Verifying you are human</p></div>\
<script>window._cf_chl_opt={};window.__cf={cType: 'managed'};</script></body></html>";

const CLEARED: &str = "<html><head><title>Cleared</title></head><body>\
<main><h1>Cleared page</h1></main></body></html>";

/// A landing page that loads Turnstile in its head without showing a widget
/// (scrapingcourse.com).
const CLEARED_WITH_TURNSTILE: &str = "<html><head><title>Cleared</title>\
<script src=\"https://challenges.cloudflare.com/turnstile/v0/api.js\" async defer></script>\
</head><body><main><h1>Cleared page</h1></main></body></html>";

/// A page that clears itself after a fixed number of widget presses.
struct Scripted {
    /// Presses the page accepts before it clears; `usize::MAX` never clears.
    clears_after: usize,
    /// The document served once the challenge cleared.
    cleared: &'static str,
    /// `document.readyState` once the challenge cleared; `interactive` is a
    /// landing page that never fires its load event.
    cleared_ready: &'static str,
    presses: AtomicUsize,
    log: Mutex<Vec<String>>,
}

impl Scripted {
    fn new(clears_after: usize) -> Self {
        Self {
            clears_after,
            cleared: CLEARED,
            cleared_ready: "complete",
            presses: AtomicUsize::new(0),
            log: Mutex::new(Vec::new()),
        }
    }

    fn is_cleared(&self) -> bool {
        self.presses.load(Ordering::SeqCst) >= self.clears_after
    }

    fn document(&self) -> &'static str {
        if self.is_cleared() {
            self.cleared
        } else {
            CHALLENGE
        }
    }

    fn count(&self, entry: &str) -> usize {
        self.log
            .lock()
            .expect("CDP log")
            .iter()
            .filter(|seen| seen.as_str() == entry)
            .count()
    }

    /// Entries recorded after the last widget press, which is why the
    /// post-solve stability waits can be told apart from the per-pass ones.
    fn after_the_last_press(&self) -> Vec<String> {
        let log = self.log.lock().expect("CDP log");
        let last = log
            .iter()
            .rposition(|seen| seen == "Input.dispatchMouseEvent(mousePressed)")
            .unwrap_or_else(|| panic!("the solver never pressed the widget: {log:?}"));
        log[last + 1..].to_vec()
    }
}

async fn serve(stream: tokio::net::TcpStream, state: Arc<Scripted>) {
    let mut socket = accept_async(stream).await.expect("CDP handshake");
    while let Some(Ok(Message::Text(raw))) = socket.next().await {
        let command: Value = serde_json::from_str(&raw).expect("CDP command");
        let method = command["method"].as_str().unwrap_or_default();
        let params = &command["params"];
        let declaration = params["functionDeclaration"].as_str().unwrap_or_default();
        // The stability wait reads `document.readyState` through the utility
        // world; the widget probe is a generic function call.
        let ready_state = declaration.contains("document.readyState");
        let entry = match method {
            "Input.dispatchMouseEvent" => format!(
                "Input.dispatchMouseEvent({})",
                params["type"].as_str().unwrap_or_default()
            ),
            "Runtime.callFunctionOn" if ready_state => {
                "Runtime.callFunctionOn(readyState)".to_owned()
            }
            other => other.to_owned(),
        };
        state.log.lock().expect("CDP log").push(entry);
        let result = match method {
            "Target.createTarget" => json!({"targetId": "cf-tab"}),
            "Target.attachToTarget" => json!({"sessionId": "cf-page"}),
            "Page.enable"
            | "Page.setLifecycleEventsEnabled"
            | "Emulation.setFocusEmulationEnabled"
            | "Runtime.releaseObjectGroup" => json!({}),
            "Page.createIsolatedWorld" => json!({"executionContextId": 7}),
            // No out-of-process frames: the widget lives in the frame tree.
            "Target.getTargets" => json!({"targetInfos": []}),
            // The widget is a child frame on the Turnstile challenge platform;
            // its `<iframe>` element sits at (120, 240). It is gone once the
            // challenge cleared.
            "Page.getFrameTree" if state.is_cleared() => json!({"frameTree": {
                "frame": {"id": "cf-tab", "url": "https://protected.example/"}
            }}),
            "Page.getFrameTree" => json!({"frameTree": {
                "frame": {"id": "cf-tab", "url": "https://protected.example/"},
                "childFrames": [{"frame": {"id": "cf-widget",
                    "url": "https://challenges.cloudflare.com/cdn-cgi/challenge-platform/h/b/turnstile/if/ov2/"}}]
            }}),
            "DOM.getFrameOwner" => json!({"backendNodeId": 42, "nodeId": 0}),
            "DOM.getBoxModel" => json!({"model": {
                "width": 300, "height": 65,
                "border": [120.0, 240.0, 420.0, 240.0, 420.0, 305.0, 120.0, 305.0]
            }}),
            "DOM.getDocument" => json!({"root": {
                "nodeId": 1, "backendNodeId": 1, "nodeType": 9, "nodeName": "#document",
                "localName": "", "nodeValue": ""
            }}),
            "DOM.getOuterHTML" => json!({"outerHTML": state.document()}),
            "Runtime.evaluate" => json!({"result": {"type": "string", "value": "complete"}}),
            "Runtime.callFunctionOn" => {
                let value = if ready_state && state.is_cleared() {
                    json!(state.cleared_ready)
                } else if ready_state {
                    json!("complete")
                } else {
                    Value::Null
                };
                json!({"result": {"type": "object", "value": value}})
            }
            "Input.dispatchMouseEvent" => {
                if params["type"] == "mousePressed" {
                    state.presses.fetch_add(1, Ordering::SeqCst);
                }
                json!({})
            }
            other => panic!("unexpected CDP method: {other}"),
        };
        let reply = json!({"id": command["id"], "result": result});
        socket
            .send(Message::Text(reply.to_string().into()))
            .await
            .expect("CDP reply");
        if method == "Page.setLifecycleEventsEnabled" {
            // A page that never reports `load` makes the solver's stability
            // waits fall back to `document.readyState`, which is what the test
            // observes. `networkIdle` keeps the retry wait immediate.
            let event = json!({"method": "Page.lifecycleEvent", "sessionId": "cf-page",
                "params": {"frameId": "cf-tab", "loaderId": "cf-loader",
                    "name": "networkIdle"}});
            socket
                .send(Message::Text(event.to_string().into()))
                .await
                .expect("lifecycle event");
        }
    }
}

async fn scripted_page(clears_after: usize) -> (BrowserClient, Arc<Scripted>) {
    scripted_page_landing_on(clears_after, CLEARED).await
}

async fn scripted_page_landing_on(
    clears_after: usize,
    cleared: &'static str,
) -> (BrowserClient, Arc<Scripted>) {
    scripted_page_with(clears_after, cleared, "complete").await
}

async fn scripted_page_with(
    clears_after: usize,
    cleared: &'static str,
    cleared_ready: &'static str,
) -> (BrowserClient, Arc<Scripted>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let endpoint = format!("ws://{}", listener.local_addr().expect("addr"));
    let mut scripted = Scripted::new(clears_after);
    scripted.cleared = cleared;
    scripted.cleared_ready = cleared_ready;
    let state = Arc::new(scripted);
    let served = Arc::clone(&state);
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        serve(stream, served).await;
    });
    let client = BrowserClient::connect(&endpoint).await.expect("connect");
    (client, state)
}

/// Upstream `__CF_MAX_SOLVE_ATTEMPTS__` is 3, so a challenge that survives two
/// presses is clicked a third time and clears. The pre-fix cap of two returned
/// `blocked` here, which is what makes this test fail on the old code.
#[tokio::test]
async fn a_challenge_that_survives_two_presses_is_solved_on_the_third() {
    let (client, state) = scripted_page(3).await;
    let page = client.open_page(false).await.expect("page");
    solve_cloudflare(&page, 5_000.0).await.expect("solved");
    assert_eq!(
        state.count("Input.dispatchMouseEvent(mousePressed)"),
        3,
        "the solver must use the upstream three solve passes"
    );
    // After a cleared challenge, `wait_for_parsed` confirms `DOMContentLoaded`
    // (falling back to `document.readyState` when no lifecycle event arrives).
    let settles = state
        .after_the_last_press()
        .into_iter()
        .filter(|entry| entry == "Runtime.callFunctionOn(readyState)")
        .count();
    assert!(
        settles >= 1,
        "the solved page was returned without the parsed-document wait: {:?}",
        state.log.lock().expect("CDP log")
    );
}

/// Three failed passes are the upstream limit, and D-021 keeps the typed
/// refusal instead of handing the challenge page back as a fetch.
#[tokio::test]
async fn a_challenge_that_never_clears_is_blocked_after_three_passes() {
    let (client, state) = scripted_page(usize::MAX).await;
    let page = client.open_page(false).await.expect("page");
    let error = solve_cloudflare(&page, 5_000.0)
        .await
        .expect_err("a stuck challenge must not be reported as success");
    assert!(
        matches!(error, BrowserError::Blocked(_)),
        "expected a typed `blocked` error, got {error:?}"
    );
    assert!(
        error.to_string().contains("not cleared after 3 attempts"),
        "{error}"
    );
    assert_eq!(
        state.count("Input.dispatchMouseEvent(mousePressed)"),
        3,
        "a fourth solve pass must not start"
    );
}

/// The clear wait polls for up to 10 s. A landing page that only loads
/// Turnstile in its head is already cleared, so the solve returns well before
/// that window ends; reading it as a challenge waited out the whole window.
#[tokio::test]
async fn a_landing_page_that_loads_turnstile_ends_the_clear_wait() {
    let (client, state) = scripted_page_landing_on(1, CLEARED_WITH_TURNSTILE).await;
    let page = client.open_page(false).await.expect("page");
    let started = std::time::Instant::now();
    solve_cloudflare(&page, 5_000.0).await.expect("solved");
    assert_eq!(state.count("Input.dispatchMouseEvent(mousePressed)"), 1);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(6),
        "the solve waited out the clear window: {:?}",
        started.elapsed()
    );
}

/// A landing page that never fires its load event (Stack Overflow stayed
/// `interactive` for over 25 s) is read once it is parsed. Waiting for `load`
/// with the fetch's own 30 s budget turned a cleared challenge into a timeout.
#[tokio::test]
async fn a_landing_page_without_a_load_event_is_read_once_parsed() {
    let (client, state) = scripted_page_with(1, CLEARED, "interactive").await;
    let page = client.open_page(false).await.expect("page");
    let started = std::time::Instant::now();
    solve_cloudflare(&page, 30_000.0)
        .await
        .expect("a parsed landing page is solved");
    assert_eq!(state.count("Input.dispatchMouseEvent(mousePressed)"), 1);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "the solve waited for a load event that never came: {:?}",
        started.elapsed()
    );
}

const PRECURSOR_INTERSTITIAL: &str = "<html><head><title>Just a moment...</title></head><body>\
<script>window._cf_chl_opt = {cRay: 'a6', cType: 'precursor_interstitial'};</script></body></html>";

const REDIRECT_STUB: &str = "<html><head><title>Redirecting</title></head><body></body></html>";

const CANONICAL_ARTICLE: &str = "<html><head><title>Canonical</title></head><body><main>\
<h1>Canonical article content</h1><p>This landing page holds well over one hundred and twenty \
characters of real article text so the post-solve wait exits as soon as it is parsed.</p>\
</main></body></html>";

/// After a press, a challenge that clears via a real navigation must wait for
/// the landing document to finish parsing (`DOMContentLoaded`), and must not
/// stall waiting for `load` or `networkIdle` that never fire (D-059).
#[tokio::test]
async fn a_challenge_that_clears_via_navigation_waits_for_the_landing_document_to_parse() {
    use std::sync::atomic::AtomicU8;
    use std::time::{Duration, Instant};

    // 0 = challenge, 1 = navigating, 2 = landing loading, 3 = landing parsed
    let phase = Arc::new(AtomicU8::new(0));
    let phase_server = Arc::clone(&phase);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let endpoint = format!("ws://{}", listener.local_addr().expect("addr"));
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut socket = accept_async(stream).await.expect("CDP handshake");
        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
        loop {
            tokio::select! {
                Some(event) = ev_rx.recv() => {
                    let _ = socket.send(Message::Text(event.to_string().into())).await;
                }
                msg = socket.next() => {
                    let Some(Ok(Message::Text(raw))) = msg else { break };
                    let command: Value = serde_json::from_str(&raw).expect("CDP command");
                    let method = command["method"].as_str().unwrap_or_default();
                    let params = &command["params"];
                    let cur = phase_server.load(Ordering::SeqCst);
                    let result = match method {
                        "Target.createTarget" => json!({"targetId": "cf-tab"}),
                        "Target.attachToTarget" => json!({"sessionId": "cf-page"}),
                        "Page.enable"
                        | "Page.setLifecycleEventsEnabled"
                        | "Emulation.setFocusEmulationEnabled"
                        | "Runtime.releaseObjectGroup" => json!({}),
                        "Page.createIsolatedWorld" => json!({"executionContextId": 7}),
                        "Target.getTargets" => json!({"targetInfos": []}),
                        "Page.getFrameTree" if cur >= 2 => json!({"frameTree": {
                            "frame": {"id": "cf-tab", "url": "https://protected.example/"}
                        }}),
                        "Page.getFrameTree" => json!({"frameTree": {
                            "frame": {"id": "cf-tab", "url": "https://protected.example/"},
                            "childFrames": [{"frame": {"id": "cf-widget",
                                "url": "https://challenges.cloudflare.com/cdn-cgi/challenge-platform/h/b/turnstile/if/ov2/"}}]
                        }}),
                        "DOM.getFrameOwner" => json!({"backendNodeId": 42, "nodeId": 0}),
                        "DOM.getBoxModel" => json!({"model": {
                            "width": 300, "height": 65,
                            "border": [120.0, 240.0, 420.0, 240.0, 420.0, 305.0, 120.0, 305.0]
                        }}),
                        "DOM.getDocument" => json!({"root": {
                            "nodeId": 1, "backendNodeId": 1, "nodeType": 9, "nodeName": "#document",
                            "localName": "", "nodeValue": ""
                        }}),
                        "DOM.getOuterHTML" => json!({"outerHTML": if cur >= 2 { CLEARED } else { CHALLENGE }}),
                        "Runtime.evaluate" => json!({"result": {"type": "string", "value": "complete"}}),
                        "Runtime.callFunctionOn" => {
                            let ready = match cur {
                                0 | 1 => "complete",
                                2 => "loading",
                                _ => "interactive",
                            };
                            json!({"result": {"type": "object", "value": ready}})
                        }
                        "Input.dispatchMouseEvent" => {
                            if params["type"] == "mouseReleased" {
                                let p = Arc::clone(&phase_server);
                                let tx = ev_tx.clone();
                                tokio::spawn(async move {
                                    tokio::time::sleep(Duration::from_millis(200)).await;
                                    p.store(1, Ordering::SeqCst);
                                    let _ = tx.send(json!({
                                        "method": "Page.frameStartedNavigating",
                                        "sessionId": "cf-page",
                                        "params": {"frameId": "cf-tab"}
                                    }));
                                    tokio::time::sleep(Duration::from_millis(200)).await;
                                    p.store(2, Ordering::SeqCst);
                                    let _ = tx.send(json!({
                                        "method": "Page.frameNavigated",
                                        "sessionId": "cf-page",
                                        "params": {"frame": {
                                            "id": "cf-tab",
                                            "loaderId": "landing-loader",
                                            "url": "https://protected.example/"
                                        }}
                                    }));
                                    tokio::time::sleep(Duration::from_millis(250)).await;
                                    p.store(3, Ordering::SeqCst);
                                    let _ = tx.send(json!({
                                        "method": "Page.lifecycleEvent",
                                        "sessionId": "cf-page",
                                        "params": {
                                            "frameId": "cf-tab",
                                            "loaderId": "landing-loader",
                                            "name": "DOMContentLoaded"
                                        }
                                    }));
                                });
                            }
                            json!({})
                        }
                        other => panic!("unexpected CDP method: {other}"),
                    };
                    let reply = json!({"id": command["id"], "result": result});
                    let _ = socket.send(Message::Text(reply.to_string().into())).await;
                }
            }
        }
    });

    let client = BrowserClient::connect(&endpoint).await.expect("connect");
    let page = client.open_page(false).await.expect("page");
    let started = Instant::now();
    solve_cloudflare(&page, 15_000.0).await.expect("solved");
    let elapsed = started.elapsed();
    assert_eq!(
        phase.load(Ordering::SeqCst),
        3,
        "solver returned before the landing document parsed (phase={})",
        phase.load(Ordering::SeqCst)
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "solver waited for load/networkIdle that never came: {elapsed:?}"
    );
}

/// A non-interactive interstitial (`precursor_interstitial`, Stack Overflow)
/// exits as soon as its navigation commits and parses, without 1 s fixed
/// sleeps or a 3 s load grace (D-059).
#[tokio::test]
async fn a_non_interactive_interstitial_exits_on_navigation_without_load_or_network_idle() {
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    let cleared = Arc::new(AtomicBool::new(false));
    let cleared_server = Arc::clone(&cleared);
    let scheduled = Arc::new(AtomicBool::new(false));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let endpoint = format!("ws://{}", listener.local_addr().expect("addr"));
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut socket = accept_async(stream).await.expect("CDP handshake");
        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
        loop {
            tokio::select! {
                Some(event) = ev_rx.recv() => {
                    let _ = socket.send(Message::Text(event.to_string().into())).await;
                }
                msg = socket.next() => {
                    let Some(Ok(Message::Text(raw))) = msg else { break };
                    let command: Value = serde_json::from_str(&raw).expect("CDP command");
                    let method = command["method"].as_str().unwrap_or_default();
                    let is_cleared = cleared_server.load(Ordering::SeqCst);
                    let result = match method {
                        "Target.createTarget" => json!({"targetId": "cf-tab"}),
                        "Target.attachToTarget" => json!({"sessionId": "cf-page"}),
                        "Page.enable"
                        | "Page.setLifecycleEventsEnabled"
                        | "Emulation.setFocusEmulationEnabled"
                        | "Runtime.releaseObjectGroup" => json!({}),
                        "Page.createIsolatedWorld" => json!({"executionContextId": 7}),
                        "DOM.getDocument" => json!({"root": {
                            "nodeId": 1, "backendNodeId": 1, "nodeType": 9, "nodeName": "#document",
                            "localName": "", "nodeValue": ""
                        }}),
                        "DOM.getOuterHTML" => {
                            if !scheduled.swap(true, Ordering::SeqCst) {
                                let flag = Arc::clone(&cleared_server);
                                let tx = ev_tx.clone();
                                tokio::spawn(async move {
                                    tokio::time::sleep(Duration::from_millis(250)).await;
                                    let _ = tx.send(json!({
                                        "method": "Page.frameStartedNavigating",
                                        "sessionId": "cf-page",
                                        "params": {"frameId": "cf-tab"}
                                    }));
                                    tokio::time::sleep(Duration::from_millis(150)).await;
                                    flag.store(true, Ordering::SeqCst);
                                    let _ = tx.send(json!({
                                        "method": "Page.frameNavigated",
                                        "sessionId": "cf-page",
                                        "params": {"frame": {
                                            "id": "cf-tab",
                                            "loaderId": "so-landing",
                                            "url": "https://stackoverflow.example/q/1"
                                        }}
                                    }));
                                    let _ = tx.send(json!({
                                        "method": "Page.lifecycleEvent",
                                        "sessionId": "cf-page",
                                        "params": {
                                            "frameId": "cf-tab",
                                            "loaderId": "so-landing",
                                            "name": "DOMContentLoaded"
                                        }
                                    }));
                                });
                            }
                            json!({"outerHTML": if is_cleared { CANONICAL_ARTICLE } else { PRECURSOR_INTERSTITIAL }})
                        }
                        "Runtime.callFunctionOn" => {
                            json!({"result": {"type": "object", "value": "interactive"}})
                        }
                        other => panic!("unexpected CDP method: {other}"),
                    };
                    let reply = json!({"id": command["id"], "result": result});
                    let _ = socket.send(Message::Text(reply.to_string().into())).await;
                }
            }
        }
    });

    let client = BrowserClient::connect(&endpoint).await.expect("connect");
    let page = client.open_page(false).await.expect("page");
    let started = Instant::now();
    solve_cloudflare(&page, 15_000.0).await.expect("solved");
    let elapsed = started.elapsed();
    assert!(
        cleared.load(Ordering::SeqCst),
        "must wait for interstitial to clear"
    );
    assert!(
        elapsed >= Duration::from_millis(350),
        "returned before navigation finished: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_millis(2_500),
        "waited for fixed 1 s sleep or 3 s load grace: {elapsed:?}"
    );
}

/// End-to-end `get_solving_cloudflare`: a post-solve 403 redirect stub (D-043)
/// is waited out until the 200 canonical document commits and parses, without
/// paying 5 s `networkIdle` or 3 s `load` waits (D-059).
#[tokio::test]
async fn a_post_solve_redirect_stub_is_waited_out_before_reading_the_page() {
    use rustscrapling_browser::BrowserGetOptions;
    use std::sync::atomic::AtomicU8;
    use std::time::{Duration, Instant};

    // 0 = challenge (403), 1 = intermediate redirect stub (403), 2 = canonical (200)
    let stage = Arc::new(AtomicU8::new(0));
    let stage_server = Arc::clone(&stage);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let endpoint = format!("ws://{}", listener.local_addr().expect("addr"));
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut socket = accept_async(stream).await.expect("CDP handshake");
        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
        loop {
            tokio::select! {
                Some(event) = ev_rx.recv() => {
                    let _ = socket.send(Message::Text(event.to_string().into())).await;
                }
                msg = socket.next() => {
                    let Some(Ok(Message::Text(raw))) = msg else { break };
                    let command: Value = serde_json::from_str(&raw).expect("CDP command");
                    let method = command["method"].as_str().unwrap_or_default();
                    let cur = stage_server.load(Ordering::SeqCst);
                    let result = match method {
                        "Target.createTarget" => json!({"targetId": "cf-tab"}),
                        "Target.attachToTarget" => json!({"sessionId": "cf-page"}),
                        "Page.enable"
                        | "Page.setLifecycleEventsEnabled"
                        | "Emulation.setFocusEmulationEnabled"
                        | "Network.enable"
                        | "Runtime.releaseObjectGroup" => json!({}),
                        "Page.createIsolatedWorld" => json!({"executionContextId": 7}),
                        "Page.navigate" => {
                            let st = Arc::clone(&stage_server);
                            let tx = ev_tx.clone();
                            tokio::spawn(async move {
                                let _ = tx.send(json!({
                                    "method": "Network.responseReceived",
                                    "sessionId": "cf-page",
                                    "params": {
                                        "requestId": "req-chl",
                                        "type": "Document",
                                        "response": {
                                            "url": "https://protected.example/q/1",
                                            "status": 403,
                                            "headers": {}
                                        }
                                    }
                                }));
                                let _ = tx.send(json!({
                                    "method": "Page.frameNavigated",
                                    "sessionId": "cf-page",
                                    "params": {"frame": {
                                        "id": "cf-tab",
                                        "loaderId": "chl-loader",
                                        "url": "https://protected.example/q/1"
                                    }}
                                }));
                                let _ = tx.send(json!({
                                    "method": "Page.lifecycleEvent",
                                    "sessionId": "cf-page",
                                    "params": {"frameId": "cf-tab", "loaderId": "chl-loader", "name": "load"}
                                }));
                                // 150ms later, interstitial clears into a 403 stub,
                                // then 300ms after that redirects to the 200 canonical page.
                                tokio::time::sleep(Duration::from_millis(150)).await;
                                st.store(1, Ordering::SeqCst);
                                let _ = tx.send(json!({
                                    "method": "Page.frameNavigated",
                                    "sessionId": "cf-page",
                                    "params": {"frame": {
                                        "id": "cf-tab",
                                        "loaderId": "stub-loader",
                                        "url": "https://protected.example/q/1"
                                    }}
                                }));
                                let _ = tx.send(json!({
                                    "method": "Page.lifecycleEvent",
                                    "sessionId": "cf-page",
                                    "params": {"frameId": "cf-tab", "loaderId": "stub-loader", "name": "DOMContentLoaded"}
                                }));
                                tokio::time::sleep(Duration::from_millis(300)).await;
                                let _ = tx.send(json!({
                                    "method": "Page.frameStartedNavigating",
                                    "sessionId": "cf-page",
                                    "params": {"frameId": "cf-tab"}
                                }));
                                tokio::time::sleep(Duration::from_millis(100)).await;
                                st.store(2, Ordering::SeqCst);
                                let _ = tx.send(json!({
                                    "method": "Network.responseReceived",
                                    "sessionId": "cf-page",
                                    "params": {
                                        "requestId": "req-canon",
                                        "type": "Document",
                                        "response": {
                                            "url": "https://protected.example/canonical",
                                            "status": 200,
                                            "headers": {}
                                        }
                                    }
                                }));
                                let _ = tx.send(json!({
                                    "method": "Page.frameNavigated",
                                    "sessionId": "cf-page",
                                    "params": {"frame": {
                                        "id": "cf-tab",
                                        "loaderId": "canon-loader",
                                        "url": "https://protected.example/canonical"
                                    }}
                                }));
                                let _ = tx.send(json!({
                                    "method": "Page.lifecycleEvent",
                                    "sessionId": "cf-page",
                                    "params": {"frameId": "cf-tab", "loaderId": "canon-loader", "name": "DOMContentLoaded"}
                                }));
                            });
                            json!({"frameId": "cf-tab", "loaderId": "chl-loader"})
                        }
                        "Page.getFrameTree" => {
                            let url = if cur >= 2 {
                                "https://protected.example/canonical"
                            } else {
                                "https://protected.example/q/1"
                            };
                            json!({"frameTree": {"frame": {"id": "cf-tab", "url": url}}})
                        }
                        "DOM.getDocument" => json!({"root": {
                            "nodeId": 1, "backendNodeId": 1, "nodeType": 9, "nodeName": "#document",
                            "localName": "", "nodeValue": ""
                        }}),
                        "DOM.getOuterHTML" => {
                            let html = match cur {
                                0 => PRECURSOR_INTERSTITIAL,
                                1 => REDIRECT_STUB,
                                _ => CANONICAL_ARTICLE,
                            };
                            json!({"outerHTML": html})
                        }
                        "Runtime.evaluate" => {
                            let len = if cur >= 2 { 180 } else { 0 };
                            json!({"result": {"type": "number", "value": len}})
                        }
                        "Runtime.callFunctionOn" => {
                            json!({"result": {"type": "object", "value": "interactive"}})
                        }
                        other => panic!("unexpected CDP method: {other}"),
                    };
                    let reply = json!({"id": command["id"], "result": result});
                    let _ = socket.send(Message::Text(reply.to_string().into())).await;
                }
            }
        }
    });

    let client = BrowserClient::connect(&endpoint).await.expect("connect");
    let started = Instant::now();
    let response = client
        .get_solving_cloudflare(
            "https://protected.example/q/1",
            BrowserGetOptions {
                capture_network: true,
                capture_network_bodies: false,
                ..BrowserGetOptions::default()
            },
            15_000.0,
        )
        .await
        .expect("fetched");
    let elapsed = started.elapsed();
    assert_eq!(
        response.status,
        Some(200),
        "must not return the intermediate 403 stub"
    );
    assert_eq!(response.final_url, "https://protected.example/canonical");
    assert!(
        response.body.contains("Canonical article content"),
        "{}",
        response.body
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "post-solve wait paid fixed networkIdle/load penalties: {elapsed:?}"
    );
}

/// Static subresources (`Image`) arriving after a solved short landing page
/// must not reset `Stillness` and stretch the wait out to the 8 s ceiling.
#[tokio::test]
async fn a_non_data_subresource_does_not_reset_solved_page_stillness() {
    use rustscrapling_browser::BrowserGetOptions;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    let cleared = Arc::new(AtomicBool::new(false));
    let cleared_server = Arc::clone(&cleared);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let endpoint = format!("ws://{}", listener.local_addr().expect("addr"));
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut socket = accept_async(stream).await.expect("CDP handshake");
        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
        loop {
            tokio::select! {
                Some(event) = ev_rx.recv() => {
                    let _ = socket.send(Message::Text(event.to_string().into())).await;
                }
                msg = socket.next() => {
                    let Some(Ok(Message::Text(raw))) = msg else { break };
                    let command: Value = serde_json::from_str(&raw).expect("CDP command");
                    let method = command["method"].as_str().unwrap_or_default();
                    let is_cleared = cleared_server.load(Ordering::SeqCst);
                    let result = match method {
                        "Target.createTarget" => json!({"targetId": "cf-tab"}),
                        "Target.attachToTarget" => json!({"sessionId": "cf-page"}),
                        "Page.enable"
                        | "Page.setLifecycleEventsEnabled"
                        | "Emulation.setFocusEmulationEnabled"
                        | "Network.enable"
                        | "Runtime.releaseObjectGroup" => json!({}),
                        "Page.createIsolatedWorld" => json!({"executionContextId": 7}),
                        "Page.navigate" => {
                            let flag = Arc::clone(&cleared_server);
                            let tx = ev_tx.clone();
                            tokio::spawn(async move {
                                let _ = tx.send(json!({
                                    "method": "Page.frameNavigated",
                                    "sessionId": "cf-page",
                                    "params": {"frame": {
                                        "id": "cf-tab",
                                        "loaderId": "chl-loader",
                                        "url": "https://short.example/"
                                    }}
                                }));
                                let _ = tx.send(json!({
                                    "method": "Page.lifecycleEvent",
                                    "sessionId": "cf-page",
                                    "params": {"frameId": "cf-tab", "loaderId": "chl-loader", "name": "load"}
                                }));
                                tokio::time::sleep(Duration::from_millis(100)).await;
                                flag.store(true, Ordering::SeqCst);
                                let _ = tx.send(json!({
                                    "method": "Network.responseReceived",
                                    "sessionId": "cf-page",
                                    "params": {
                                        "requestId": "req-short",
                                        "type": "Document",
                                        "response": {
                                            "url": "https://short.example/",
                                            "status": 200,
                                            "headers": {}
                                        }
                                    }
                                }));
                                let _ = tx.send(json!({
                                    "method": "Page.frameNavigated",
                                    "sessionId": "cf-page",
                                    "params": {"frame": {
                                        "id": "cf-tab",
                                        "loaderId": "short-loader",
                                        "url": "https://short.example/"
                                    }}
                                }));
                                let _ = tx.send(json!({
                                    "method": "Page.lifecycleEvent",
                                    "sessionId": "cf-page",
                                    "params": {"frameId": "cf-tab", "loaderId": "short-loader", "name": "DOMContentLoaded"}
                                }));
                                // Emit periodic Image, Script, and 204 XHR/Fetch telemetry beacons
                                // while Stillness runs (mirrors scrapingcourse.com's gtag + RUM).
                                for i in 0..20 {
                                    tokio::time::sleep(Duration::from_millis(250)).await;
                                    let (id, kind, url, status) = match i % 3 {
                                        0 => (format!("img-{i}"), "Image", "https://short.example/a.svg", 200),
                                        1 => (format!("scr-{i}"), "Script", "https://short.example/beacon.js", 200),
                                        _ => (format!("rum-{i}"), "XHR", "https://short.example/cdn-cgi/rum?", 204),
                                    };
                                    if tx.send(json!({
                                        "method": "Network.requestWillBeSent",
                                        "sessionId": "cf-page",
                                        "params": {"requestId": id, "type": kind,
                                            "request": {"url": url}}
                                    })).is_err() {
                                        break;
                                    }
                                    let _ = tx.send(json!({
                                        "method": "Network.responseReceived",
                                        "sessionId": "cf-page",
                                        "params": {
                                            "requestId": id,
                                            "type": kind,
                                            "response": {"url": url, "status": status, "headers": {}}
                                        }
                                    }));
                                    let _ = tx.send(json!({
                                        "method": "Network.loadingFinished",
                                        "sessionId": "cf-page",
                                        "params": {"requestId": id, "encodedDataLength": if status == 204 { 0 } else { 128 }}
                                    }));
                                }
                            });
                            json!({"frameId": "cf-tab", "loaderId": "chl-loader"})
                        }
                        "Page.getFrameTree" => json!({"frameTree": {
                            "frame": {"id": "cf-tab", "url": "https://short.example/"}
                        }}),
                        "DOM.getDocument" => json!({"root": {
                            "nodeId": 1, "backendNodeId": 1, "nodeType": 9, "nodeName": "#document",
                            "localName": "", "nodeValue": ""
                        }}),
                        "DOM.getOuterHTML" => {
                            json!({"outerHTML": if is_cleared { CLEARED } else { PRECURSOR_INTERSTITIAL }})
                        }
                        "Runtime.evaluate" => json!({"result": {"type": "number", "value": 45}}),
                        "Runtime.callFunctionOn" => {
                            json!({"result": {"type": "object", "value": "complete"}})
                        }
                        other => panic!("unexpected CDP method: {other}"),
                    };
                    let reply = json!({"id": command["id"], "result": result});
                    let _ = socket.send(Message::Text(reply.to_string().into())).await;
                }
            }
        }
    });

    let client = BrowserClient::connect(&endpoint).await.expect("connect");
    let started = Instant::now();
    let response = client
        .get_solving_cloudflare(
            "https://short.example/",
            BrowserGetOptions {
                capture_network: true,
                capture_network_bodies: false,
                ..BrowserGetOptions::default()
            },
            15_000.0,
        )
        .await
        .expect("fetched");
    let elapsed = started.elapsed();
    assert_eq!(response.status, Some(200));
    assert!(response.body.contains("Cleared page"));
    assert!(
        elapsed < Duration::from_secs(3),
        "Image subresources reset Stillness and delayed exit: {elapsed:?}"
    );
}
