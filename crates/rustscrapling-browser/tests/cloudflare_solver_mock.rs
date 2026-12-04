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
    // Upstream `_wait_for_page_stability(page, True, False)` runs after a
    // cleared challenge: a `load` and a `domcontentloaded` wait.
    let settles = state
        .after_the_last_press()
        .into_iter()
        .filter(|entry| entry == "Runtime.callFunctionOn(readyState)")
        .count();
    assert!(
        settles >= 2,
        "the solved page was returned without the stability waits: {:?}",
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
