//! Browser actions with Playwright-compatible semantics for the pinned
//! Scrapling v0.5 MCP `browser_actions` contract (12 action variants).
//!
//! Element lookup and actionability checks run in a dedicated isolated world
//! (`Page.createIsolatedWorld`), so `Runtime.enable` is never sent and page
//! scripts cannot see the helper functions. Input is delivered through the
//! CDP `Input` domain, i.e. as trusted browser events.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::ax_snapshot::{
    build_ax_snapshot, diff_ax_snapshots, parse_cdp_ax_tree, AxRefMap, AxSnapshot, AxSnapshotDiff,
    AxSnapshotOptions,
};
use crate::keys::{self, KeyDescription};
use crate::proxy::ProxyAuth;
use crate::transport::Connection;
use crate::{BrowserError, BrowserPage};

const INJECTED: &str = include_str!("injected.js");
/// Vendored patchright-core 1.64.3 injected script (Apache-2.0, see NOTICE).
const PLAYWRIGHT_INJECTED: &str = include_str!("../vendor/playwright-injected.js");
const WORLD_NAME: &str = "__rustscrapling_utility__";
const OBJECT_GROUP: &str = "rustscrapling-actions";
/// Retry backoff used while waiting for actionability, in milliseconds.
const BACKOFF_MS: [u64; 5] = [0, 20, 100, 100, 500];
/// The only document a local-document page ever renders, base64 for
/// `Fetch.fulfillRequest`. The data-URL icon makes Chrome skip its favicon
/// request, so no second request exists to answer.
const LOCAL_DOCUMENT_BODY: &str =
    "PCFET0NUWVBFIGh0bWw+PGh0bWw+PGhlYWQ+PGxpbmsgcmVsPSJpY29uIiBocmVmPSJkYXRhOiwiPjwvaGVhZD48Ym9keT48L2JvZHk+PC9odG1sPg==";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

impl MouseButton {
    fn cdp(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Middle => "middle",
        }
    }

    fn mask(self) -> u32 {
        match self {
            Self::Left => 1,
            Self::Right => 2,
            Self::Middle => 4,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElementState {
    Attached,
    Detached,
    Visible,
    Hidden,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadState {
    DomContentLoaded,
    Load,
    NetworkIdle,
}

impl LoadState {
    fn lifecycle_name(self) -> &'static str {
        match self {
            Self::DomContentLoaded => "DOMContentLoaded",
            Self::Load => "load",
            Self::NetworkIdle => "networkIdle",
        }
    }

    /// Returns whether the observed main-frame CDP lifecycle events satisfy
    /// this load state.
    ///
    /// Both Chrome and Obscura v0.2.8+ emit `networkAlmostIdle` alongside
    /// `networkIdle`. Accepting either for [`LoadState::NetworkIdle`] avoids
    /// stalling on persistent background connections while staying compatible
    /// with servers that only emit `networkIdle`.
    fn is_satisfied_by(self, lifecycle: &HashSet<String>) -> bool {
        match self {
            Self::DomContentLoaded => lifecycle.contains("DOMContentLoaded"),
            Self::Load => lifecycle.contains("load"),
            Self::NetworkIdle => {
                lifecycle.contains("networkIdle") || lifecycle.contains("networkAlmostIdle")
            }
        }
    }
}

/// An element selector (Playwright syntax or `aria-ref=<ref>`) or a
/// viewport point in CSS pixels.
#[derive(Clone, Debug, PartialEq)]
pub enum PointerTarget {
    Selector(String),
    Point { x: f64, y: f64 },
}

/// One upstream `BrowserAction` variant. Timeouts are milliseconds; `0`
/// disables the timeout, matching the upstream schema.
#[derive(Clone, Debug, PartialEq)]
pub enum BrowserAction {
    Move {
        target: PointerTarget,
        timeout_ms: f64,
        steps: u32,
    },
    Click {
        target: PointerTarget,
        timeout_ms: f64,
        button: MouseButton,
        click_count: u32,
        delay_ms: f64,
    },
    Wheel {
        delta_x: f64,
        delta_y: f64,
    },
    Textbox {
        target: String,
        value: String,
        clear: bool,
        timeout_ms: f64,
    },
    Checkbox {
        target: String,
        checked: bool,
        timeout_ms: f64,
    },
    Radio {
        target: String,
        timeout_ms: f64,
    },
    /// Select options by label; an empty list clears the selection.
    Combobox {
        target: String,
        labels: Vec<String>,
        timeout_ms: f64,
    },
    PressKey {
        key: String,
    },
    Dialog {
        accept: bool,
        prompt_text: Option<String>,
    },
    WaitTime {
        milliseconds: f64,
    },
    WaitElement {
        target: String,
        state: ElementState,
        timeout_ms: f64,
    },
    WaitLoad {
        state: LoadState,
        timeout_ms: f64,
    },
}

impl BrowserAction {
    /// Whether the action resolves a page element (and remote objects).
    fn uses_element(&self) -> bool {
        match self {
            Self::Move { target, .. } | Self::Click { target, .. } => {
                matches!(target, PointerTarget::Selector(_))
            }
            Self::Textbox { .. }
            | Self::Checkbox { .. }
            | Self::Radio { .. }
            | Self::Combobox { .. }
            | Self::WaitElement { .. } => true,
            Self::Wheel { .. }
            | Self::PressKey { .. }
            | Self::Dialog { .. }
            | Self::WaitTime { .. }
            | Self::WaitLoad { .. } => false,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Move { .. } => "move",
            Self::Click { .. } => "click",
            Self::Wheel { .. } => "wheel",
            Self::Textbox { .. } => "textbox",
            Self::Checkbox { .. } => "checkbox",
            Self::Radio { .. } => "radio",
            Self::Combobox { .. } => "combobox",
            Self::PressKey { .. } => "press_key",
            Self::Dialog { .. } => "dialog",
            Self::WaitTime { .. } => "wait_time",
            Self::WaitElement { .. } => "wait_element",
            Self::WaitLoad { .. } => "wait_load",
        }
    }
}

/// A failed action in a chain. Effects of earlier actions remain.
#[derive(Clone, Debug, PartialEq)]
pub struct ActionError {
    /// 1-based index into the action list.
    pub index: usize,
    pub kind: &'static str,
    pub message: String,
    pub timed_out: bool,
}

impl std::fmt::Display for ActionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Action {} ({}) failed: {}",
            self.index, self.kind, self.message
        )
    }
}

impl std::error::Error for ActionError {}

#[derive(Debug, Clone)]
struct DialogReply {
    index: usize,
    accept: bool,
    prompt_text: Option<String>,
}

#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub(crate) enum NavigationState {
    #[default]
    Idle,
    /// A cross-document main-frame navigation started while `from_loader` was
    /// active. Late lifecycle events still tagged with `from_loader` belong to
    /// the outgoing document and cannot clear this state.
    CrossDocument { from_loader: Option<String> },
}

impl NavigationState {
    pub(crate) fn is_navigating(&self) -> bool {
        matches!(self, Self::CrossDocument { .. })
    }
}

#[derive(Default)]
pub(crate) struct MonitorState {
    pub(crate) loader_id: Option<String>,
    pub(crate) lifecycle: HashSet<String>,
    pub(crate) navigation: NavigationState,
    dialog_replies: VecDeque<DialogReply>,
    dialog_error: Option<(usize, String)>,
    mouse: (f64, f64),
    buttons: u32,
    modifiers: u32,
    /// Utility world keyed by the document loader it was created for.
    world: Option<(Option<String>, i64)>,
    /// Lightweight anonymous isolated world for stealth readiness/DOM probes
    /// (zero injected Playwright bootstrap, keyed by document loader).
    pub(crate) probe_world: Option<(Option<String>, i64)>,
    /// Playwright-compatible frame sequence numbers: the main frame starts
    /// at 0, every attached child frame takes the next number, and a main
    /// frame navigation away from a non-blank URL allocates a new one. ARIA
    /// snapshot refs of documents with a nonzero sequence are prefixed
    /// `f<seq>`, exactly like upstream.
    next_frame_seq: u64,
    main_frame_seq: u64,
    main_url: Option<String>,
    /// Live main-frame URL from `Page.frameNavigated` /
    /// `Page.navigatedWithinDocument`, cleared before each `Page.navigate`.
    pub(crate) navigated_url: Option<String>,
    /// User-Agent applied via `Emulation.setUserAgentOverride`, so clearance
    /// capture can read it without a `Runtime.evaluate` round-trip.
    pub(crate) applied_user_agent: Option<String>,
    /// WAF-safe resource and tracker filter applied to paused CDP requests.
    pub(crate) resource_filter: crate::settings::SmartResourceFilter,
    /// Whether `Fetch.enable` is currently sent for this page, so the domain
    /// is enabled once and disabled only when the last user is gone.
    pub(crate) fetch_enabled: bool,
    /// Proxy credentials a `Fetch.authRequired` challenge is answered with.
    /// `None` leaves challenges to the browser (no interception is on).
    pub(crate) proxy_auth: Option<ProxyAuth>,
    /// While set, this page's documents come from `Fetch.fulfillRequest`:
    /// only the top-level document of `local_origin` is served and every other
    /// request is aborted before it can reach the network.
    pub(crate) local_documents: bool,
    /// The origin the next local document is committed at.
    pub(crate) local_origin: Option<String>,
    /// Interception counters, read back through
    /// `BrowserPage::interception_counts`.
    pub(crate) auth_challenges: u64,
    pub(crate) credentials_provided: u64,
    pub(crate) requests_paused: u64,
}

pub(crate) struct PageMonitor {
    pub(crate) state: StdMutex<MonitorState>,
    pub(crate) changed: Notify,
}

impl PageMonitor {
    pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, MonitorState> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

/// Aborts the page monitor when the owning page is dropped.
pub(crate) struct MonitorGuard(pub(crate) tokio::task::AbortHandle);

impl Drop for MonitorGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Track main-frame lifecycle events and answer JavaScript dialogs in the
/// background. A dialog without a queued `dialog` action is dismissed, which
/// is the Playwright default the upstream server inherits; this also keeps a
/// blocking `alert()` from wedging subsequent CDP input commands.
pub(crate) fn spawn_monitor(
    connection: &Arc<Connection>,
    session_id: String,
    main_frame: String,
) -> (Arc<PageMonitor>, MonitorGuard) {
    let monitor = Arc::new(PageMonitor {
        state: StdMutex::new(MonitorState {
            next_frame_seq: 1,
            ..MonitorState::default()
        }),
        changed: Notify::new(),
    });
    let mut events = connection.subscribe();
    let weak = Arc::downgrade(connection);
    let shared = Arc::clone(&monitor);
    let task = tokio::spawn(async move {
        loop {
            let event = match events.recv().await {
                Ok(event) => event,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            };
            // The page's own detach arrives on its parent session and names
            // this session in its params. A `Target.detachedFromTarget` inside
            // this session is a child (an out-of-process iframe or a worker)
            // leaving, which happens on most cross-site navigations; stopping
            // there left the page without lifecycle events and its paused
            // requests unanswered (D-057).
            if event.method == "Target.detachedFromTarget"
                && event.params.get("sessionId").and_then(Value::as_str)
                    == Some(session_id.as_str())
            {
                break;
            }
            if event.session_id.as_deref() != Some(session_id.as_str()) {
                continue;
            }
            match event.method.as_str() {
                "Page.lifecycleEvent" => {
                    let frame = event.params.get("frameId").and_then(Value::as_str);
                    if frame != Some(main_frame.as_str()) {
                        continue;
                    }
                    let loader = event
                        .params
                        .get("loaderId")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let name = event
                        .params
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let mut state = shared.lock();
                    if name == "init" || state.loader_id != loader {
                        state.loader_id = loader;
                        state.lifecycle.clear();
                    }
                    if name != "init" {
                        state.lifecycle.insert(name.to_owned());
                    }
                    if matches!(name, "DOMContentLoaded" | "load") {
                        let stale_outgoing = matches!(
                            &state.navigation,
                            NavigationState::CrossDocument {
                                from_loader: Some(prev),
                            } if state.loader_id.as_deref() == Some(prev.as_str())
                        );
                        if !stale_outgoing {
                            state.navigation = NavigationState::Idle;
                        }
                    }
                    drop(state);
                    shared.changed.notify_waiters();
                }
                "Page.frameAttached" => {
                    let mut state = shared.lock();
                    state.next_frame_seq += 1;
                    drop(state);
                    shared.changed.notify_waiters();
                }
                "Page.frameDetached" | "Target.attachedToTarget" | "Target.detachedFromTarget" => {
                    shared.changed.notify_waiters();
                }
                "Page.frameStartedNavigating" => {
                    if event.params.get("frameId").and_then(Value::as_str)
                        == Some(main_frame.as_str())
                    {
                        let same_document = matches!(
                            event.params.get("navigationType").and_then(Value::as_str),
                            Some("sameDocument" | "historySameDocument")
                        );
                        if !same_document {
                            let mut state = shared.lock();
                            let from_loader = state.loader_id.clone();
                            state.navigation = NavigationState::CrossDocument { from_loader };
                            drop(state);
                            shared.changed.notify_waiters();
                        }
                    }
                }
                "Page.frameStoppedLoading" => {
                    if event.params.get("frameId").and_then(Value::as_str)
                        == Some(main_frame.as_str())
                    {
                        shared.lock().navigation = NavigationState::Idle;
                        shared.changed.notify_waiters();
                    }
                }
                "Page.frameNavigated" => {
                    if event.params.pointer("/frame/parentId").is_none() {
                        let mut state = shared.lock();
                        state.world = None;
                        state.navigation = NavigationState::Idle;
                        let url = event
                            .params
                            .pointer("/frame/url")
                            .and_then(Value::as_str)
                            .map(|base| {
                                let fragment = event
                                    .params
                                    .pointer("/frame/urlFragment")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default();
                                if fragment.is_empty() {
                                    base.to_owned()
                                } else {
                                    format!("{base}{fragment}")
                                }
                            });
                        if state
                            .main_url
                            .as_deref()
                            .is_some_and(|previous| previous != "about:blank")
                        {
                            state.main_frame_seq = state.next_frame_seq;
                            state.next_frame_seq += 1;
                        }
                        state.main_url = url.clone();
                        state.navigated_url = url;
                        let loader = event
                            .params
                            .pointer("/frame/loaderId")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        if loader.is_some() && state.loader_id != loader {
                            state.loader_id = loader;
                            state.lifecycle.clear();
                        }
                        drop(state);
                        shared.changed.notify_waiters();
                    }
                }
                "Page.navigatedWithinDocument" => {
                    if event.params.get("frameId").and_then(Value::as_str)
                        == Some(main_frame.as_str())
                    {
                        let mut state = shared.lock();
                        state.navigation = NavigationState::Idle;
                        if let Some(url) = event.params.get("url").and_then(Value::as_str) {
                            state.navigated_url = Some(url.to_owned());
                        }
                        drop(state);
                        shared.changed.notify_waiters();
                    }
                }
                "Page.javascriptDialogOpening" => {
                    let reply = shared.lock().dialog_replies.pop_front();
                    let Some(connection) = weak.upgrade() else {
                        break;
                    };
                    let session = session_id.clone();
                    let shared = Arc::clone(&shared);
                    // Answer from a separate task: the connection reader must
                    // keep delivering the response while we wait for it.
                    tokio::spawn(async move {
                        let (accept, prompt, index) = match &reply {
                            Some(reply) => (reply.accept, reply.prompt_text.clone(), reply.index),
                            None => (false, None, 0),
                        };
                        let mut params = json!({ "accept": accept });
                        if let Some(prompt) = prompt {
                            params["promptText"] = prompt.into();
                        }
                        let result = connection
                            .send("Page.handleJavaScriptDialog", params, Some(&session))
                            .await;
                        if let (Err(error), true) = (result, index > 0) {
                            let mut state = shared.lock();
                            state.dialog_error.get_or_insert((index, error.to_string()));
                        }
                        shared.changed.notify_waiters();
                    });
                }
                // A proxy that asks for credentials: answer with the launch's
                // `proxy.username`/`password` (what Playwright does inside the
                // browser). Without credentials a challenge is cancelled, so
                // the request fails instead of waiting for an answer that
                // never comes. The values are sent only in this response.
                "Fetch.authRequired" => {
                    let Some(request) = event
                        .params
                        .get("requestId")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                    else {
                        continue;
                    };
                    let source = event
                        .params
                        .pointer("/authChallenge/source")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let auth = {
                        let mut state = shared.lock();
                        state.auth_challenges += 1;
                        let auth = state.proxy_auth.clone();
                        if auth.is_some() && source == "Proxy" {
                            state.credentials_provided += 1;
                        }
                        auth
                    };
                    let auth_challenge_response = match (&auth, source.as_str()) {
                        (Some(auth), "Proxy") => json!({
                            "response": "ProvideCredentials",
                            "username": auth.username(),
                            "password": auth.password(),
                        }),
                        // A site challenge is not the proxy's: cancelling is
                        // what a browser without stored credentials does, and
                        // it keeps the request from hanging.
                        _ => json!({ "response": "CancelAuth" }),
                    };
                    let Some(connection) = weak.upgrade() else {
                        break;
                    };
                    let session = session_id.clone();
                    tokio::spawn(async move {
                        let _ = connection
                            .send(
                                "Fetch.continueWithAuth",
                                json!({
                                    "requestId": request,
                                    "authChallengeResponse": auth_challenge_response,
                                }),
                                Some(&session),
                            )
                            .await;
                    });
                }
                "Fetch.requestPaused" => {
                    let Some(request) = event
                        .params
                        .get("requestId")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                    else {
                        continue;
                    };
                    let (resource_filter, local_documents, local_origin) = {
                        let mut state = shared.lock();
                        state.requests_paused += 1;
                        (
                            state.resource_filter,
                            state.local_documents,
                            state.local_origin.clone(),
                        )
                    };
                    let request_url = event.params.pointer("/request/url").and_then(Value::as_str);
                    let resource_type = event.params.get("resourceType").and_then(Value::as_str);
                    let block =
                        resource_filter.should_block(request_url.unwrap_or(""), resource_type);
                    // A local-document page is answered from this process only:
                    // its navigation commits at the origin the caller asked for
                    // and every other request is aborted, so a state file can
                    // never steer the browser to a server.
                    let serve = local_documents
                        && local_origin.is_some_and(|origin| {
                            event.params.get("resourceType").and_then(Value::as_str)
                                == Some("Document")
                                && event
                                    .params
                                    .pointer("/request/url")
                                    .and_then(Value::as_str)
                                    .and_then(|url| url::Url::parse(url).ok())
                                    .is_some_and(|url| url.origin().ascii_serialization() == origin)
                        });
                    let abort = local_documents && !serve;
                    let Some(connection) = weak.upgrade() else {
                        break;
                    };
                    let session = session_id.clone();
                    tokio::spawn(async move {
                        let (method, params) = if serve {
                            (
                                "Fetch.fulfillRequest",
                                json!({
                                    "requestId": request,
                                    "responseCode": 200,
                                    "responseHeaders": [
                                        {"name": "Content-Type", "value": "text/html; charset=utf-8"},
                                        {"name": "Cache-Control", "value": "no-store"},
                                    ],
                                    "body": LOCAL_DOCUMENT_BODY,
                                }),
                            )
                        } else if abort || block {
                            (
                                "Fetch.failRequest",
                                json!({
                                    "requestId": request,
                                    "errorReason": if abort { "Aborted" } else { "BlockedByClient" },
                                }),
                            )
                        } else {
                            ("Fetch.continueRequest", json!({ "requestId": request }))
                        };
                        let _ = connection.send(method, params, Some(&session)).await;
                    });
                }
                "Inspector.detached" => break,
                _ => {}
            }
        }
    });
    (monitor, MonitorGuard(task.abort_handle()))
}

/// Outcome of one attempt in a retry loop.
enum Attempt {
    /// Not actionable yet; wait and retry. The text describes the state.
    Retry(String),
    /// A non-recoverable error.
    Fail(BrowserError),
}

impl From<BrowserError> for Attempt {
    fn from(error: BrowserError) -> Self {
        if is_context_gone(&error) {
            Attempt::Retry("execution context was destroyed".into())
        } else {
            Attempt::Fail(error)
        }
    }
}

fn is_context_gone(error: &BrowserError) -> bool {
    let text = error.to_string();
    text.contains("Cannot find context")
        || text.contains("Execution context was destroyed")
        || text.contains("Cannot find object with id")
        || text.contains("Could not find node with given id")
        || text.contains("No node with given id")
        || text.contains("Node is detached")
}

struct Waiter {
    deadline: Option<Instant>,
    timeout_ms: f64,
    attempt: usize,
    /// The most recent reason the target was not actionable.
    last: Option<String>,
}

impl Waiter {
    fn new(timeout_ms: f64) -> Self {
        Self {
            deadline: deadline(timeout_ms),
            timeout_ms,
            attempt: 0,
            last: None,
        }
    }

    fn remaining(&self) -> Option<Duration> {
        self.deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
    }

    fn timeout_error(&self, reason: &str) -> BrowserError {
        let reason = self.last.as_deref().unwrap_or(reason);
        BrowserError::Timeout(format!(
            "Timeout {}ms exceeded; {reason}",
            format_ms(self.timeout_ms)
        ))
    }

    /// Sleep before the next attempt, or fail when the deadline has passed.
    async fn retry(&mut self, reason: &str) -> Result<(), BrowserError> {
        let delay = Duration::from_millis(BACKOFF_MS[self.attempt.min(BACKOFF_MS.len() - 1)]);
        self.attempt += 1;
        self.last = Some(reason.to_owned());
        if let Some(deadline) = self.deadline {
            let now = Instant::now();
            if now >= deadline {
                return Err(self.timeout_error(reason));
            }
            tokio::time::sleep_until((now + delay).min(deadline)).await;
        } else {
            tokio::time::sleep(delay).await;
        }
        Ok(())
    }

    /// Bound a single CDP step by the action deadline.
    async fn bound<T>(
        &self,
        reason: &str,
        future: impl std::future::Future<Output = Result<T, BrowserError>>,
    ) -> Result<T, BrowserError> {
        match self.remaining() {
            Some(remaining) => tokio::time::timeout(remaining, future)
                .await
                .map_err(|_| self.timeout_error(reason))?,
            None => future.await,
        }
    }
}

fn deadline(timeout_ms: f64) -> Option<Instant> {
    if timeout_ms <= 0.0 || !timeout_ms.is_finite() {
        return None;
    }
    let duration = Duration::try_from_secs_f64(timeout_ms / 1000.0).ok()?;
    Instant::now().checked_add(duration)
}

fn format_ms(ms: f64) -> String {
    if ms.fract() == 0.0 && ms.abs() < 1e15 {
        format!("{}", ms as i64)
    } else {
        format!("{ms}")
    }
}

fn millis(ms: f64) -> Duration {
    Duration::try_from_secs_f64(ms.max(0.0) / 1000.0).unwrap_or(Duration::MAX)
}

/// Small non-cryptographic generator for human-like `slowly` delays and
/// minimum-jerk trajectory variation (SplitMix64 + xorshift64).
struct Jitter(u64);

impl Jitter {
    fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);
        let t = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9e37_79b9_7f4a_7c15);
        let c = COUNTER.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
        Self::from_seed(t ^ c)
    }

    fn from_seed(seed: u64) -> Self {
        let mut z = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        Self(if z == 0 { 0x9e37_79b9_7f4a_7c15 } else { z })
    }

    #[inline]
    fn next_unit(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }

    #[inline]
    fn between(&mut self, low: f64, high: f64) -> f64 {
        if high <= low {
            return low;
        }
        low + (high - low) * self.next_unit()
    }
}

/// Configuration for the pure-Rust minimum-jerk human mouse trajectory engine.
///
/// Models point-to-point human hand movement using the Flash & Hogan (1985)
/// quintic minimum-jerk polynomial `s(t) = 10t³ - 15t⁴ + 6t⁵`, combined with
/// a smooth lateral arc, endpoint-attenuated micro-jitter, optional overshoot
/// and settle phase, and Fitts's-law inter-step timing.
#[derive(Clone, Debug, PartialEq)]
pub struct HumanTrajectoryConfig {
    /// Minimum number of primary trajectory samples (clamped to `>= 2`).
    pub min_steps: u32,
    /// Maximum number of primary trajectory samples.
    pub max_steps: u32,
    /// Maximum perpendicular arc bow as a fraction of Euclidean distance.
    pub max_arc_ratio: f64,
    /// Hard cap on perpendicular arc bow in CSS pixels.
    pub max_arc_px: f64,
    /// Maximum per-axis micro-jitter amplitude in CSS pixels (attenuated by
    /// `sin(pi * t)` so start and end points have zero jitter).
    pub max_jitter_px: f64,
    /// Minimum distance (CSS px) before an overshoot+settle phase is added.
    pub overshoot_min_distance: f64,
    /// Overshoot magnitude as `(min_ratio, max_ratio)` of travel distance.
    pub overshoot_ratio_range: (f64, f64),
    /// Hard cap on overshoot distance in CSS pixels (`0.0` disables overshoot).
    pub max_overshoot_px: f64,
    /// Number of corrective settle steps after overshoot.
    pub settle_steps: u32,
    /// Bounds `(min_ms, max_ms)` for total trajectory movement duration.
    pub duration_ms_bounds: (f64, f64),
    /// Pre-click hover settle pause `(min_ms, max_ms)` before `mousePressed`.
    pub pre_click_pause_ms: (f64, f64),
    /// Optional deterministic PRNG seed (for reproducible tests/benchmarks).
    pub seed: Option<u64>,
}

impl Default for HumanTrajectoryConfig {
    fn default() -> Self {
        Self {
            min_steps: 8,
            max_steps: 24,
            max_arc_ratio: 0.06,
            max_arc_px: 24.0,
            max_jitter_px: 1.25,
            overshoot_min_distance: 45.0,
            overshoot_ratio_range: (0.015, 0.045),
            max_overshoot_px: 12.0,
            settle_steps: 4,
            duration_ms_bounds: (95.0, 340.0),
            pre_click_pause_ms: (20.0, 65.0),
            seed: None,
        }
    }
}

impl HumanTrajectoryConfig {
    /// Tuned profile for Cloudflare Turnstile and interactive widget clicks:
    /// realistic minimum-jerk sweep with subtle overshoot/settle while keeping
    /// total latency compact (~110–210 ms).
    pub fn turnstile() -> Self {
        Self {
            min_steps: 10,
            max_steps: 20,
            max_arc_ratio: 0.055,
            max_arc_px: 18.0,
            max_jitter_px: 1.1,
            overshoot_min_distance: 40.0,
            overshoot_ratio_range: (0.015, 0.04),
            max_overshoot_px: 9.0,
            settle_steps: 4,
            duration_ms_bounds: (110.0, 210.0),
            pre_click_pause_ms: (25.0, 55.0),
            seed: None,
        }
    }

    /// Zero-sleep profile for deterministic mock-CDP tests and benchmarks.
    pub fn zero_delay(seed: u64) -> Self {
        Self {
            duration_ms_bounds: (0.0, 0.0),
            pre_click_pause_ms: (0.0, 0.0),
            seed: Some(seed),
            ..Self::default()
        }
    }
}

/// One sample in a planned minimum-jerk pointer trajectory.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrajectoryPoint {
    pub x: f64,
    pub y: f64,
    /// Inter-step delay in milliseconds before dispatching this point.
    pub delay_ms: f64,
}

/// Quintic minimum-jerk progress curve `s(t) = 10t³ - 15t⁴ + 6t⁵` clamped to
/// `t ∈ [0, 1]`. Satisfies `s(0) = 0`, `s(1) = 1`, `s'(0) = s'(1) = 0`, and
/// `s''(0) = s''(1) = 0` with a symmetric bell-shaped velocity profile.
#[inline]
pub fn minimum_jerk_s(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    let t2 = t * t;
    let t3 = t2 * t;
    t3 * (10.0 + t * (-15.0 + 6.0 * t))
}

/// Analytical first derivative `s'(t) = 30t² - 60t³ + 30t⁴ = 30 t² (1 - t)²`
/// of [`minimum_jerk_s`], peaking at `t = 0.5` (`s'(0.5) = 1.875`).
#[inline]
pub fn minimum_jerk_velocity(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    let one_minus_t = 1.0 - t;
    30.0 * t * t * one_minus_t * one_minus_t
}

/// Plan a pure-Rust minimum-jerk human pointer trajectory from `from` to `to`.
///
/// Guarantees:
/// - Non-empty output whose final point equals `to` exactly (zero residual
///   error at the click target).
/// - All coordinates and delays are finite (`delay_ms >= 0.0`).
/// - Smooth quintic velocity profile with bounded lateral arc, endpoint-zeroed
///   micro-jitter, and optional overshoot + corrective settle phase.
pub fn plan_human_trajectory(
    from: (f64, f64),
    to: (f64, f64),
    config: &HumanTrajectoryConfig,
) -> Vec<TrajectoryPoint> {
    let dx = to.0 - from.0;
    let dy = to.1 - from.1;
    let dist = dx.hypot(dy);
    if !dist.is_finite() || dist < 0.5 {
        return vec![TrajectoryPoint {
            x: to.0,
            y: to.1,
            delay_ms: 0.0,
        }];
    }

    let mut rng = match config.seed {
        Some(seed) => Jitter::from_seed(seed),
        None => Jitter::new(),
    };

    let min_steps = config.min_steps.max(2);
    let max_steps = config.max_steps.max(min_steps);
    let fitts_steps = (6.0 + 3.0 * (1.0 + dist / 12.0).log2()).round() as u32;
    let primary_steps = fitts_steps.clamp(min_steps, max_steps);

    let do_overshoot = config.max_overshoot_px > 0.0
        && config.settle_steps >= 2
        && dist >= config.overshoot_min_distance;

    let ux = dx / dist;
    let uy = dy / dist;
    let nx = -uy;
    let ny = ux;

    let (primary_target, settle_steps) = if do_overshoot {
        let ratio = rng.between(
            config.overshoot_ratio_range.0.max(0.0),
            config.overshoot_ratio_range.1.max(0.0),
        );
        let over_mag = (dist * ratio).min(config.max_overshoot_px).max(1.5);
        let lateral_slip = rng
            .between(-2.5, 2.5)
            .clamp(-over_mag * 0.5, over_mag * 0.5);
        (
            (
                to.0 + ux * over_mag + nx * lateral_slip,
                to.1 + uy * over_mag + ny * lateral_slip,
            ),
            config.settle_steps,
        )
    } else {
        (to, 0)
    };

    let total_steps = primary_steps + settle_steps;
    let mut points = Vec::with_capacity(total_steps as usize);

    // Fitts's-law total duration, bounded by config.
    let (dur_lo, dur_hi) = (
        config.duration_ms_bounds.0.max(0.0),
        config
            .duration_ms_bounds
            .1
            .max(config.duration_ms_bounds.0.max(0.0)),
    );
    let base_duration_ms = if dur_hi <= 0.0 {
        0.0
    } else {
        let fitts_ms = 85.0 + 34.0 * (1.0 + dist / 16.0).log2();
        let jittered = fitts_ms * rng.between(0.9, 1.12);
        jittered.clamp(dur_lo, dur_hi)
    };

    // Split total duration: ~82% primary stroke, ~18% overshoot settle.
    let (primary_dur_ms, settle_dur_ms) = if settle_steps > 0 {
        (base_duration_ms * 0.82, base_duration_ms * 0.18)
    } else {
        (base_duration_ms, 0.0)
    };

    // Lateral arc amplitude for the primary stroke.
    let max_arc = (dist * config.max_arc_ratio.max(0.0)).min(config.max_arc_px.max(0.0));
    let arc_amp = if max_arc > 0.0 {
        rng.between(-max_arc, max_arc)
    } else {
        0.0
    };
    let jitter_cap = config.max_jitter_px.max(0.0);

    // Precompute natural inter-step timing weights (slower near start/end,
    // faster near mid-stroke peak velocity).
    let primary_delays = distribute_step_delays(primary_steps, primary_dur_ms, &mut rng);

    let pdx = primary_target.0 - from.0;
    let pdy = primary_target.1 - from.1;
    let pdist = pdx.hypot(pdy).max(1e-6);
    let pnx = -pdy / pdist;
    let pny = pdx / pdist;

    for step in 1..=primary_steps {
        let t = f64::from(step) / f64::from(primary_steps);
        let s = minimum_jerk_s(t);
        let envelope = (std::f64::consts::PI * t).sin();
        let arc = arc_amp * (std::f64::consts::PI * s).sin();
        let (jx, jy) = if step == primary_steps || jitter_cap <= 0.0 {
            (0.0, 0.0)
        } else {
            (
                rng.between(-jitter_cap, jitter_cap) * envelope,
                rng.between(-jitter_cap, jitter_cap) * envelope,
            )
        };
        let x = if step == primary_steps {
            primary_target.0
        } else {
            from.0 + pdx * s + pnx * arc + jx
        };
        let y = if step == primary_steps {
            primary_target.1
        } else {
            from.1 + pdy * s + pny * arc + jy
        };
        points.push(TrajectoryPoint {
            x,
            y,
            delay_ms: primary_delays[(step - 1) as usize],
        });
    }

    if settle_steps > 0 {
        let settle_delays = distribute_step_delays(settle_steps, settle_dur_ms, &mut rng);
        let sdx = to.0 - primary_target.0;
        let sdy = to.1 - primary_target.1;
        let settle_jitter = (jitter_cap * 0.35).min(0.5);
        for step in 1..=settle_steps {
            let t = f64::from(step) / f64::from(settle_steps);
            let s = minimum_jerk_s(t);
            let envelope = (std::f64::consts::PI * t).sin();
            let (jx, jy) = if step == settle_steps || settle_jitter <= 0.0 {
                (0.0, 0.0)
            } else {
                (
                    rng.between(-settle_jitter, settle_jitter) * envelope,
                    rng.between(-settle_jitter, settle_jitter) * envelope,
                )
            };
            let x = if step == settle_steps {
                to.0
            } else {
                primary_target.0 + sdx * s + jx
            };
            let y = if step == settle_steps {
                to.1
            } else {
                primary_target.1 + sdy * s + jy
            };
            points.push(TrajectoryPoint {
                x,
                y,
                delay_ms: settle_delays[(step - 1) as usize],
            });
        }
    }

    points
}

fn distribute_step_delays(steps: u32, total_ms: f64, rng: &mut Jitter) -> Vec<f64> {
    let n = steps as usize;
    if total_ms <= 0.0 || n == 0 {
        return vec![0.0; n];
    }
    let mut weights = Vec::with_capacity(n);
    let mut sum = 0.0;
    for step in 1..=steps {
        let t = (f64::from(step) - 0.5) / f64::from(steps);
        // Inverse-velocity weighting: endpoints get slightly longer intervals
        // than the fast mid-stroke, plus ±15% natural timing micro-jitter.
        let vel = minimum_jerk_velocity(t);
        let base_w = 1.0 / (0.65 + 0.55 * vel);
        let w = base_w * rng.between(0.85, 1.15);
        weights.push(w);
        sum += w;
    }
    let scale = if sum > 0.0 { total_ms / sum } else { 0.0 };
    for w in &mut weights {
        *w *= scale;
    }
    weights
}

fn js_error(details: &Value) -> String {
    let description = details
        .pointer("/exception/description")
        .and_then(Value::as_str)
        .or_else(|| details.pointer("/exception/value").and_then(Value::as_str))
        .or_else(|| details.get("text").and_then(Value::as_str))
        .unwrap_or("JavaScript error");
    let first = description.lines().next().unwrap_or(description);
    first.strip_prefix("Error: ").unwrap_or(first).to_owned()
}

pub(crate) fn build_playwright_bootstrap(frame_seq: u64) -> std::borrow::Cow<'static, str> {
    use std::borrow::Cow;
    use std::fmt::Write as _;
    use std::sync::OnceLock;

    const PREFIX_HEAD: &str =
        "(() => { if (globalThis.__pw) return true; const module = { exports: {} };\n";
    const PREFIX_MID: &str = "\n;const PlaywrightInjected = module.exports.InjectedScript(); globalThis.__pw = new PlaywrightInjected(globalThis, { isUnderTest: false, sdkLanguage: 'python', testIdAttributeName: 'data-testid', stableRafCount: 1, browserName: 'chromium', isUtilityWorld: true, customEngines: [], frameSeq: ";
    const SUFFIX: &str = " }); return true; })()";

    static BOOTSTRAP_PREFIX: OnceLock<String> = OnceLock::new();
    let prefix = BOOTSTRAP_PREFIX.get_or_init(|| {
        let mut s =
            String::with_capacity(PREFIX_HEAD.len() + PLAYWRIGHT_INJECTED.len() + PREFIX_MID.len());
        s.push_str(PREFIX_HEAD);
        s.push_str(PLAYWRIGHT_INJECTED);
        s.push_str(PREFIX_MID);
        s
    });

    if frame_seq == 0 {
        static BOOTSTRAP_ZERO: OnceLock<String> = OnceLock::new();
        let cached = BOOTSTRAP_ZERO.get_or_init(|| {
            let mut s = String::with_capacity(prefix.len() + 1 + SUFFIX.len());
            s.push_str(prefix);
            s.push('0');
            s.push_str(SUFFIX);
            s
        });
        return Cow::Borrowed(cached.as_str());
    }

    let mut out = String::with_capacity(prefix.len() + 20 + SUFFIX.len());
    out.push_str(prefix);
    let _ = write!(&mut out, "{frame_seq}");
    out.push_str(SUFFIX);
    Cow::Owned(out)
}

impl BrowserPage {
    async fn utility_world(&self) -> Result<i64, BrowserError> {
        let (loader, frame_seq) = {
            let state = self.monitor.lock();
            if let Some((loader, id)) = &state.world {
                if *loader == state.loader_id {
                    return Ok(*id);
                }
            }
            (state.loader_id.clone(), state.main_frame_seq)
        };
        let created = self
            .raw(
                "Page.createIsolatedWorld",
                json!({"frameId": self.main_frame, "worldName": WORLD_NAME,
                    "grantUniveralAccess": true}),
            )
            .await?;
        let id = created
            .get("executionContextId")
            .and_then(Value::as_i64)
            .ok_or_else(|| BrowserError::Protocol("isolated world has no context id".into()))?;
        let installed = self
            .raw(
                "Runtime.evaluate",
                json!({"expression": INJECTED, "contextId": id, "returnByValue": true}),
            )
            .await?;
        if let Some(details) = installed.get("exceptionDetails") {
            return Err(BrowserError::Protocol(format!(
                "utility script failed: {}",
                js_error(details)
            )));
        }
        // Instantiate Playwright's InjectedScript the same way its utility
        // world does, so selectors and ARIA snapshots match upstream exactly.
        let playwright = build_playwright_bootstrap(frame_seq);
        let installed = self
            .raw(
                "Runtime.evaluate",
                json!({"expression": playwright, "contextId": id, "returnByValue": true}),
            )
            .await?;
        if let Some(details) = installed.get("exceptionDetails") {
            return Err(BrowserError::Protocol(format!(
                "selector engine failed: {}",
                js_error(details)
            )));
        }
        self.monitor.lock().world = Some((loader, id));
        Ok(id)
    }

    fn forget_world(&self) {
        self.monitor.lock().world = None;
    }

    /// Call `function` in the utility world; `this` is unset.
    async fn world_call(
        &self,
        function: &str,
        args: &[Value],
        by_value: bool,
    ) -> Result<Value, Attempt> {
        let context = self.utility_world().await?;
        let arguments: Vec<Value> = args.iter().map(|value| json!({"value": value})).collect();
        let result = self
            .raw(
                "Runtime.callFunctionOn",
                json!({"functionDeclaration": function, "executionContextId": context,
                    "arguments": arguments, "returnByValue": by_value, "awaitPromise": true,
                    "objectGroup": OBJECT_GROUP}),
            )
            .await;
        self.finish_call(result)
    }

    /// Call `__rsx.<method>(element, ...args)` for a resolved element.
    async fn element_call(
        &self,
        object_id: &str,
        method: &str,
        args: &[Value],
    ) -> Result<Value, Attempt> {
        let arguments: Vec<Value> = args.iter().map(|value| json!({"value": value})).collect();
        let function =
            format!("function(...args) {{ return globalThis.__rsx.{method}(this, ...args); }}");
        let result = self
            .raw(
                "Runtime.callFunctionOn",
                json!({"functionDeclaration": function, "objectId": object_id,
                    "arguments": arguments, "returnByValue": true, "awaitPromise": true}),
            )
            .await;
        self.finish_call(result)
    }

    fn finish_call(&self, result: Result<Value, BrowserError>) -> Result<Value, Attempt> {
        let value = match result {
            Ok(value) => value,
            Err(error) => {
                if is_context_gone(&error) {
                    self.forget_world();
                }
                return Err(error.into());
            }
        };
        if let Some(details) = value.get("exceptionDetails") {
            let message = js_error(details);
            if message.contains("Execution context was destroyed") {
                self.forget_world();
                return Err(Attempt::Retry(message));
            }
            return Err(Attempt::Fail(BrowserError::InvalidArgument(message)));
        }
        Ok(value.get("result").cloned().unwrap_or(Value::Null))
    }

    async fn release_objects(&self) {
        let _ = self
            .raw(
                "Runtime.releaseObjectGroup",
                json!({"objectGroup": OBJECT_GROUP}),
            )
            .await;
    }

    /// Resolve a strict single-element selector. `Ok(None)` means no match.
    async fn resolve(&self, selector: &str, retarget: bool) -> Result<Option<String>, Attempt> {
        let function = r#"function(selector, retarget) {
            const found = globalThis.__rsx.query(selector);
            if (found.length > 1) throw new Error(globalThis.__rsx.strictError(selector, found));
            if (!found.length) return null;
            return retarget ? globalThis.__rsx.retarget(found[0], 'follow-label') : found[0];
        }"#;
        let result = self
            .world_call(function, &[json!(selector), json!(retarget)], false)
            .await?;
        Ok(result
            .get("objectId")
            .and_then(Value::as_str)
            .map(str::to_owned))
    }

    async fn count(&self, selector: &str) -> Result<(usize, bool), Attempt> {
        let function = r#"function(selector) {
            const found = globalThis.__rsx.query(selector);
            return [found.length, found.length === 1 && globalThis.__rsx.isVisible(found[0])];
        }"#;
        let result = self.world_call(function, &[json!(selector)], true).await?;
        let pair = result.get("value").and_then(Value::as_array);
        let count = pair
            .and_then(|pair| pair.first())
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let visible = pair
            .and_then(|pair| pair.get(1))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Ok((count, visible))
    }

    async fn element_states(&self, object_id: &str, states: &[&str]) -> Result<(), Attempt> {
        let result = self
            .element_call(object_id, "check", &[json!(states)])
            .await?;
        match result.get("value").and_then(Value::as_str) {
            Some("ok") => Ok(()),
            Some(reason) => Err(Attempt::Retry(reason.to_owned())),
            None => Err(Attempt::Fail(BrowserError::Protocol(
                "element state unavailable".into(),
            ))),
        }
    }

    /// Scroll an element into view and return a hit-tested click point.
    async fn click_point(&self, object_id: &str) -> Result<(f64, f64), Attempt> {
        let stable = self.element_call(object_id, "stableRect", &[]).await?;
        if stable.get("value") != Some(&Value::Bool(true)) {
            return Err(Attempt::Retry("element is not stable".into()));
        }
        self.raw(
            "DOM.scrollIntoViewIfNeeded",
            json!({ "objectId": object_id }),
        )
        .await?;
        let quads = self
            .raw("DOM.getContentQuads", json!({ "objectId": object_id }))
            .await?;
        let metrics = self.raw("Page.getLayoutMetrics", json!({})).await?;
        let width = metrics
            .pointer("/cssLayoutViewport/clientWidth")
            .and_then(Value::as_f64)
            .unwrap_or(f64::MAX);
        let height = metrics
            .pointer("/cssLayoutViewport/clientHeight")
            .and_then(Value::as_f64)
            .unwrap_or(f64::MAX);
        let mut point = None;
        for quad in quads
            .get("quads")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(values) = quad.as_array().filter(|values| values.len() == 8) else {
                continue;
            };
            let coords: Vec<f64> = values.iter().filter_map(Value::as_f64).collect();
            if coords.len() != 8 || coords.iter().any(|value| !value.is_finite()) {
                continue;
            }
            // Clip the quad's bounding box to the viewport and take its centre.
            let xs = [coords[0], coords[2], coords[4], coords[6]];
            let ys = [coords[1], coords[3], coords[5], coords[7]];
            let left = xs.iter().copied().fold(f64::INFINITY, f64::min).max(0.0);
            let right = xs
                .iter()
                .copied()
                .fold(f64::NEG_INFINITY, f64::max)
                .min(width);
            let top = ys.iter().copied().fold(f64::INFINITY, f64::min).max(0.0);
            let bottom = ys
                .iter()
                .copied()
                .fold(f64::NEG_INFINITY, f64::max)
                .min(height);
            if right - left >= 1.0 && bottom - top >= 1.0 {
                point = Some(((left + right) / 2.0, (top + bottom) / 2.0));
                break;
            }
        }
        let Some((x, y)) = point else {
            return Err(Attempt::Retry("element is outside of the viewport".into()));
        };
        let hit = self
            .element_call(object_id, "hitTarget", &[json!(x), json!(y)])
            .await?;
        match hit.get("value").and_then(Value::as_str) {
            Some("ok") => Ok((x, y)),
            Some(reason) => Err(Attempt::Retry(reason.to_owned())),
            None => Err(Attempt::Fail(BrowserError::Protocol(
                "hit target check failed".into(),
            ))),
        }
    }

    /// Wait until `selector` resolves to an element passing `states`, then
    /// return its remote object id. Used by every element action.
    async fn actionable(
        &self,
        waiter: &mut Waiter,
        selector: &str,
        retarget: bool,
        states: &[&str],
    ) -> Result<String, BrowserError> {
        loop {
            let attempt = async {
                let Some(object) = self.resolve(selector, retarget).await? else {
                    return Err(Attempt::Retry(format!("waiting for locator({selector:?})")));
                };
                self.element_states(&object, states).await?;
                Ok(object)
            };
            match waiter
                .bound("waiting for element", attempt_result(attempt))
                .await?
            {
                Ok(object) => return Ok(object),
                Err(reason) => waiter.retry(&reason).await?,
            }
        }
    }

    async fn mouse_event(
        &self,
        kind: &str,
        x: f64,
        y: f64,
        button: Option<MouseButton>,
        click_count: u32,
    ) -> Result<(), BrowserError> {
        let (buttons, modifiers) = {
            let mut state = self.monitor.lock();
            if let Some(button) = button {
                match kind {
                    "mousePressed" => state.buttons |= button.mask(),
                    "mouseReleased" => state.buttons &= !button.mask(),
                    _ => {}
                }
            }
            state.mouse = (x, y);
            (state.buttons, state.modifiers)
        };
        self.raw(
            "Input.dispatchMouseEvent",
            json!({"type": kind, "x": x, "y": y, "modifiers": modifiers,
                "button": button.map_or("none", MouseButton::cdp), "buttons": buttons,
                "clickCount": click_count}),
        )
        .await?;
        Ok(())
    }

    async fn mouse_move(&self, x: f64, y: f64, steps: u32) -> Result<(), BrowserError> {
        let (from_x, from_y) = self.monitor.lock().mouse;
        let steps = steps.max(1);
        for step in 1..=steps {
            let ratio = f64::from(step) / f64::from(steps);
            self.mouse_event(
                "mouseMoved",
                from_x + (x - from_x) * ratio,
                from_y + (y - from_y) * ratio,
                None,
                0,
            )
            .await?;
        }
        Ok(())
    }

    /// Move the pointer to `(x, y)` along a minimum-jerk human trajectory
    /// (`s(t) = 10t³ - 15t⁴ + 6t⁵`) with bounded micro-jitter, optional
    /// overshoot/settle, and natural inter-step timing via raw CDP
    /// `Input.dispatchMouseEvent` (zero `Runtime.enable`).
    ///
    /// If the pointer is still at the cold origin `(0, 0)`, an initial entry
    /// position offset inside the viewport is seeded so the first move does
    /// not originate from the top-left corner `(0, 0)`.
    pub async fn human_mouse_move(
        &self,
        x: f64,
        y: f64,
        config: &HumanTrajectoryConfig,
    ) -> Result<(), BrowserError> {
        let mut from = self.monitor.lock().mouse;
        if from.0 == 0.0 && from.1 == 0.0 && x.hypot(y) >= 1.0 {
            let mut rng = match config.seed {
                Some(seed) => Jitter::from_seed(seed ^ 0xa5a5_5a5a_f0f0_0f0f),
                None => Jitter::new(),
            };
            let angle = rng.between(0.0, std::f64::consts::TAU);
            let radius = rng.between(140.0, 290.0);
            let start_x = (x + angle.cos() * radius).clamp(24.0, 1896.0);
            let start_y = (y + angle.sin() * radius).clamp(24.0, 1056.0);
            self.mouse_event("mouseMoved", start_x, start_y, None, 0)
                .await?;
            from = (start_x, start_y);
        }
        let trajectory = plan_human_trajectory(from, (x, y), config);
        for pt in trajectory {
            if pt.delay_ms > 0.0 {
                tokio::time::sleep(millis(pt.delay_ms)).await;
            }
            self.mouse_event("mouseMoved", pt.x, pt.y, None, 0).await?;
        }
        Ok(())
    }

    /// Move along a minimum-jerk human trajectory to `(x, y)`, pause briefly
    /// to hover/settle, then dispatch `mousePressed` / `mouseReleased` via raw
    /// CDP `Input.dispatchMouseEvent` (zero `Runtime.enable`).
    pub async fn human_click_point(
        &self,
        x: f64,
        y: f64,
        button: MouseButton,
        click_count: u32,
        delay_ms: f64,
        config: &HumanTrajectoryConfig,
    ) -> Result<(), BrowserError> {
        self.human_mouse_move(x, y, config).await?;
        let (pause_lo, pause_hi) = (
            config.pre_click_pause_ms.0.max(0.0),
            config
                .pre_click_pause_ms
                .1
                .max(config.pre_click_pause_ms.0.max(0.0)),
        );
        if pause_hi > 0.0 {
            let mut rng = match config.seed {
                Some(seed) => Jitter::from_seed(seed ^ 0x517c_c1b7_2722_0a95),
                None => Jitter::new(),
            };
            let pause = rng.between(pause_lo, pause_hi);
            if pause > 0.0 {
                tokio::time::sleep(millis(pause)).await;
            }
        }
        for count in 1..=click_count.max(1) {
            self.mouse_event("mousePressed", x, y, Some(button), count)
                .await?;
            if delay_ms > 0.0 {
                tokio::time::sleep(millis(delay_ms)).await;
            }
            self.mouse_event("mouseReleased", x, y, Some(button), count)
                .await?;
            if delay_ms > 0.0 && count < click_count {
                tokio::time::sleep(millis(delay_ms)).await;
            }
        }
        Ok(())
    }

    async fn mouse_click(
        &self,
        x: f64,
        y: f64,
        button: MouseButton,
        click_count: u32,
        delay_ms: f64,
    ) -> Result<(), BrowserError> {
        self.mouse_move(x, y, 1).await?;
        for count in 1..=click_count.max(1) {
            self.mouse_event("mousePressed", x, y, Some(button), count)
                .await?;
            if delay_ms > 0.0 {
                tokio::time::sleep(millis(delay_ms)).await;
            }
            self.mouse_event("mouseReleased", x, y, Some(button), count)
                .await?;
            if delay_ms > 0.0 && count < click_count {
                tokio::time::sleep(millis(delay_ms)).await;
            }
        }
        Ok(())
    }

    /// Release a button left pressed by a cancelled or failed click.
    async fn release_button(&self, button: MouseButton) {
        let (pressed, (x, y)) = {
            let state = self.monitor.lock();
            (state.buttons & button.mask() != 0, state.mouse)
        };
        if pressed {
            let _ = self
                .mouse_event("mouseReleased", x, y, Some(button), 1)
                .await;
        }
    }

    async fn element_pointer(
        &self,
        selector: &str,
        timeout_ms: f64,
        enabled: bool,
        retarget: bool,
    ) -> Result<(f64, f64), BrowserError> {
        Ok(self
            .element_pointer_target(selector, timeout_ms, enabled, retarget)
            .await?
            .0)
    }

    /// Click an element and confirm a trusted pointer event reached its
    /// document. If none did (input dropped, e.g. while a cold compositor
    /// has not yet presented the new document), wait for frames and retry;
    /// nothing reached the page, so a retry cannot double-apply the click.
    async fn element_click(
        &self,
        selector: &str,
        timeout_ms: f64,
        button: MouseButton,
        click_count: u32,
        delay_ms: f64,
    ) -> Result<(), BrowserError> {
        const ATTEMPTS: u32 = 4;
        let started = std::time::Instant::now();
        for attempt in 1..=ATTEMPTS {
            let remaining = (timeout_ms - started.elapsed().as_secs_f64() * 1000.0).max(1.0);
            let ((x, y), object) = self
                .element_pointer_target(selector, remaining, true, false)
                .await?;
            let armed = self.element_call(&object, "armProbe", &[]).await.is_ok();
            let result = self.mouse_click(x, y, button, click_count, delay_ms).await;
            if result.is_err() {
                self.release_button(button).await;
                return result;
            }
            if !armed {
                return Ok(());
            }
            match self.element_call(&object, "readProbe", &[]).await {
                // Delivered, or the document went away (navigation): done.
                Ok(value) if value.get("value").and_then(Value::as_u64) != Some(0) => return Ok(()),
                Err(_) => return Ok(()),
                Ok(_) if attempt < ATTEMPTS => {
                    let _ = self.element_call(&object, "nextFrame", &[]).await;
                    tokio::time::sleep(millis(50.0 * f64::from(attempt))).await;
                }
                Ok(_) => {}
            }
        }
        Err(BrowserError::Protocol(format!(
            "click on {selector:?} was not delivered to the page after {ATTEMPTS} attempts"
        )))
    }

    async fn element_pointer_target(
        &self,
        selector: &str,
        timeout_ms: f64,
        enabled: bool,
        retarget: bool,
    ) -> Result<((f64, f64), String), BrowserError> {
        let mut waiter = Waiter::new(timeout_ms);
        let states: &[&str] = if enabled {
            &["visible", "enabled"]
        } else {
            &["visible"]
        };
        loop {
            let object = self
                .actionable(&mut waiter, selector, retarget, states)
                .await?;
            match waiter
                .bound(
                    "scrolling into view",
                    attempt_result(self.click_point(&object)),
                )
                .await?
            {
                Ok(point) => return Ok((point, object)),
                Err(reason) => waiter.retry(&reason).await?,
            }
        }
    }

    async fn key_event(
        &self,
        kind: &str,
        description: &KeyDescription,
    ) -> Result<(), BrowserError> {
        let modifiers = self.monitor.lock().modifiers;
        let mut params = json!({"type": kind, "modifiers": modifiers,
            "windowsVirtualKeyCode": description.key_code, "nativeVirtualKeyCode": description.key_code,
            "code": description.code, "key": description.key, "location": description.location,
            "isKeypad": description.location == 3, "autoRepeat": false});
        if kind != "keyUp" && !description.text.is_empty() {
            params["text"] = description.text.clone().into();
            params["unmodifiedText"] = description.text.clone().into();
        }
        self.raw("Input.dispatchKeyEvent", params).await?;
        Ok(())
    }

    async fn key_down(&self, key: &str) -> Result<(), BrowserError> {
        let modifiers = self.monitor.lock().modifiers;
        let description = keys::describe(key, modifiers)?;
        if let Some(bit) = keys::modifier_bit(&description.key) {
            self.monitor.lock().modifiers |= bit;
        }
        let kind = if description.text.is_empty() {
            "rawKeyDown"
        } else {
            "keyDown"
        };
        self.key_event(kind, &description).await
    }

    async fn key_up(&self, key: &str) -> Result<(), BrowserError> {
        let modifiers = self.monitor.lock().modifiers;
        let description = keys::describe(key, modifiers)?;
        if let Some(bit) = keys::modifier_bit(&description.key) {
            self.monitor.lock().modifiers &= !bit;
        }
        self.key_event("keyUp", &description).await
    }

    /// Press a key or shortcut such as `Enter`, `a` or `ControlOrMeta+A`.
    pub async fn press_shortcut(&self, shortcut: &str) -> Result<(), BrowserError> {
        let tokens = keys::split_shortcut(shortcut)?;
        let (modifiers, key) = tokens.split_at(tokens.len() - 1);
        for modifier in modifiers {
            self.key_down(modifier).await?;
        }
        let pressed = async {
            self.key_down(&key[0]).await?;
            self.key_up(&key[0]).await
        }
        .await;
        for modifier in modifiers.iter().rev() {
            let _ = self.key_up(modifier).await;
        }
        pressed
    }

    /// Type text at the current focus, one character at a time. Characters
    /// absent from the US layout are inserted with `Input.insertText`.
    async fn type_characters(
        &self,
        text: &str,
        jitter: Option<&mut Jitter>,
    ) -> Result<(), BrowserError> {
        let mut jitter = jitter;
        let mut buffer = [0u8; 4];
        for character in text.chars() {
            let as_str: &str = character.encode_utf8(&mut buffer);
            let key = match as_str {
                "\n" | "\r" => Some("Enter"),
                other if keys::has_key(other) && other.chars().count() == 1 => Some(other),
                _ => None,
            };
            match key {
                Some(key) => {
                    self.key_down(key).await?;
                    if let Some(jitter) = jitter.as_deref_mut() {
                        tokio::time::sleep(millis(jitter.between(50.0, 150.0))).await;
                    }
                    self.key_up(key).await?;
                }
                None => {
                    self.raw("Input.insertText", json!({ "text": as_str }))
                        .await?;
                    if let Some(jitter) = jitter.as_deref_mut() {
                        tokio::time::sleep(millis(jitter.between(50.0, 150.0))).await;
                    }
                }
            }
        }
        Ok(())
    }

    async fn checked_state(
        &self,
        waiter: &mut Waiter,
        selector: &str,
    ) -> Result<bool, BrowserError> {
        loop {
            let attempt = async {
                let Some(object) = self.resolve(selector, true).await? else {
                    return Err(Attempt::Retry(format!("waiting for locator({selector:?})")));
                };
                let state = self.element_call(&object, "checkedState", &[]).await?;
                Ok(state.get("value") == Some(&Value::Bool(true)))
            };
            match waiter
                .bound("reading checked state", attempt_result(attempt))
                .await?
            {
                Ok(state) => return Ok(state),
                Err(reason) => waiter.retry(&reason).await?,
            }
        }
    }

    async fn set_checked(
        &self,
        selector: &str,
        checked: bool,
        timeout_ms: f64,
    ) -> Result<(), BrowserError> {
        let mut waiter = Waiter::new(timeout_ms);
        if self.checked_state(&mut waiter, selector).await? == checked {
            return Ok(());
        }
        let remaining = waiter
            .remaining()
            .map_or(0.0, |left| left.as_secs_f64() * 1000.0)
            .max(if waiter.deadline.is_some() { 1.0 } else { 0.0 });
        let (x, y) = self
            .element_pointer(selector, remaining, true, false)
            .await
            .map_err(|error| match error {
                BrowserError::Timeout(_) => {
                    waiter.timeout_error("waiting for element to be clickable")
                }
                other => other,
            })?;
        if let Err(error) = self.mouse_click(x, y, MouseButton::Left, 1, 0.0).await {
            self.release_button(MouseButton::Left).await;
            return Err(error);
        }
        if self.checked_state(&mut waiter, selector).await? != checked {
            return Err(BrowserError::InvalidArgument(
                "Clicking the checkbox did not change its state".into(),
            ));
        }
        Ok(())
    }

    async fn fill(
        &self,
        selector: &str,
        value: &str,
        timeout_ms: f64,
        jitter: Option<&mut Jitter>,
    ) -> Result<(), BrowserError> {
        let mut waiter = Waiter::new(timeout_ms);
        let slow = jitter.is_some();
        let object = self
            .actionable(
                &mut waiter,
                selector,
                true,
                &["visible", "enabled", "editable"],
            )
            .await?;
        let initial = if slow { "" } else { value };
        let prepared = self
            .element_call(&object, "fillPrepare", &[json!(initial)])
            .await
            .map_err(attempt_error)?;
        if prepared.get("value").and_then(Value::as_str) == Some("type") {
            if initial.is_empty() {
                self.press_shortcut("Delete").await?;
            } else {
                self.raw("Input.insertText", json!({ "text": initial }))
                    .await?;
            }
        }
        if slow && !value.is_empty() {
            self.type_characters(value, jitter).await?;
        }
        Ok(())
    }

    async fn press_sequentially(
        &self,
        selector: &str,
        value: &str,
        timeout_ms: f64,
        jitter: Option<&mut Jitter>,
    ) -> Result<(), BrowserError> {
        let mut waiter = Waiter::new(timeout_ms);
        let object = self.actionable(&mut waiter, selector, true, &[]).await?;
        self.element_call(&object, "focus", &[])
            .await
            .map_err(attempt_error)?;
        self.type_characters(value, jitter).await
    }

    async fn select_labels(
        &self,
        selector: &str,
        labels: &[String],
        timeout_ms: f64,
    ) -> Result<(), BrowserError> {
        let mut waiter = Waiter::new(timeout_ms);
        loop {
            let object = self
                .actionable(&mut waiter, selector, true, &["visible", "enabled"])
                .await?;
            let selected = self
                .element_call(&object, "selectOptions", &[json!(labels)])
                .await;
            match selected {
                Ok(value) if value.get("value").and_then(Value::as_str) == Some("ok") => {
                    return Ok(())
                }
                Ok(_) => waiter.retry("did not find some options").await?,
                Err(Attempt::Retry(reason)) => waiter.retry(&reason).await?,
                Err(Attempt::Fail(error)) => return Err(error),
            }
        }
    }

    async fn wait_element(
        &self,
        selector: &str,
        state: ElementState,
        timeout_ms: f64,
    ) -> Result<(), BrowserError> {
        let mut waiter = Waiter::new(timeout_ms);
        loop {
            let reason = match waiter
                .bound("waiting for element", attempt_result(self.count(selector)))
                .await?
            {
                Ok((count, _)) if count > 1 => {
                    return Err(BrowserError::InvalidArgument(format!(
                        "strict mode violation: locator({selector:?}) resolved to {count} elements"
                    )))
                }
                Ok((count, visible)) => {
                    let done = match state {
                        ElementState::Attached => count == 1,
                        ElementState::Detached => count == 0,
                        ElementState::Visible => visible,
                        ElementState::Hidden => !visible,
                    };
                    if done {
                        return Ok(());
                    }
                    format!("waiting for locator({selector:?}) to be {state:?}").to_lowercase()
                }
                Err(reason) => reason,
            };
            waiter.attempt = waiter.attempt.max(2);
            waiter.retry(&reason).await?;
        }
    }

    async fn wait_load(&self, state: LoadState, timeout_ms: f64) -> Result<(), BrowserError> {
        let waiter = Waiter::new(timeout_ms);
        let wanted = state.lifecycle_name();
        let wait = async {
            loop {
                let notified = self.monitor.changed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if state.is_satisfied_by(&self.monitor.lock().lifecycle) {
                    return Ok(());
                }
                // Lifecycle events can predate this page monitor (e.g. an
                // externally attached page); fall back to readyState.
                if state != LoadState::NetworkIdle {
                    let ready = self
                        .world_call("function() { return document.readyState; }", &[], true)
                        .await;
                    if let Ok(value) = ready {
                        let ready = value.get("value").and_then(Value::as_str).unwrap_or("");
                        if ready == "complete"
                            || (state == LoadState::DomContentLoaded && ready == "interactive")
                        {
                            return Ok(());
                        }
                    }
                }
                let _ = tokio::time::timeout(Duration::from_millis(100), notified).await;
            }
        };
        waiter
            .bound(&format!("waiting for load state {wanted:?}"), wait)
            .await
    }

    async fn run_one(
        &self,
        index: usize,
        action: &BrowserAction,
        jitter: &mut Option<Jitter>,
    ) -> Result<(), BrowserError> {
        match action {
            BrowserAction::Dialog {
                accept,
                prompt_text,
            } => {
                self.monitor.lock().dialog_replies.push_back(DialogReply {
                    index,
                    accept: *accept,
                    prompt_text: prompt_text.clone(),
                });
                Ok(())
            }
            BrowserAction::WaitTime { milliseconds } => {
                tokio::time::sleep(millis(*milliseconds)).await;
                Ok(())
            }
            BrowserAction::WaitElement {
                target,
                state,
                timeout_ms,
            } => self.wait_element(target, *state, *timeout_ms).await,
            BrowserAction::WaitLoad { state, timeout_ms } => {
                self.wait_load(*state, *timeout_ms).await
            }
            BrowserAction::PressKey { key } => self.press_shortcut(key).await,
            BrowserAction::Wheel { delta_x, delta_y } => {
                let ((x, y), buttons, modifiers) = {
                    let state = self.monitor.lock();
                    (state.mouse, state.buttons, state.modifiers)
                };
                self.raw(
                    "Input.dispatchMouseEvent",
                    json!({"type": "mouseWheel", "x": x, "y": y, "deltaX": delta_x,
                        "deltaY": delta_y, "modifiers": modifiers, "buttons": buttons}),
                )
                .await?;
                Ok(())
            }
            BrowserAction::Move {
                target,
                timeout_ms,
                steps,
            } => match target {
                PointerTarget::Point { x, y } => {
                    if jitter.is_some() {
                        let cfg = HumanTrajectoryConfig::default();
                        self.human_mouse_move(*x, *y, &cfg).await
                    } else {
                        self.mouse_move(*x, *y, *steps).await
                    }
                }
                PointerTarget::Selector(selector) => {
                    let (x, y) = self
                        .element_pointer(selector, *timeout_ms, false, false)
                        .await?;
                    if jitter.is_some() {
                        let cfg = HumanTrajectoryConfig::default();
                        self.human_mouse_move(x, y, &cfg).await
                    } else {
                        self.mouse_move(x, y, 1).await
                    }
                }
            },
            BrowserAction::Click {
                target,
                timeout_ms,
                button,
                click_count,
                delay_ms,
            } => match target {
                PointerTarget::Point { x, y } => {
                    let result = if jitter.is_some() {
                        let cfg = HumanTrajectoryConfig::default();
                        self.human_click_point(*x, *y, *button, *click_count, *delay_ms, &cfg)
                            .await
                    } else {
                        self.mouse_click(*x, *y, *button, *click_count, *delay_ms)
                            .await
                    };
                    if result.is_err() {
                        self.release_button(*button).await;
                    }
                    result
                }
                PointerTarget::Selector(selector) => {
                    self.element_click(selector, *timeout_ms, *button, *click_count, *delay_ms)
                        .await
                }
            },
            BrowserAction::Textbox {
                target,
                value,
                clear,
                timeout_ms,
            } => {
                if *clear {
                    self.fill(target, value, *timeout_ms, jitter.as_mut()).await
                } else {
                    self.press_sequentially(target, value, *timeout_ms, jitter.as_mut())
                        .await
                }
            }
            BrowserAction::Checkbox {
                target,
                checked,
                timeout_ms,
            } => self.set_checked(target, *checked, *timeout_ms).await,
            BrowserAction::Radio { target, timeout_ms } => {
                self.set_checked(target, true, *timeout_ms).await
            }
            BrowserAction::Combobox {
                target,
                labels,
                timeout_ms,
            } => self.select_labels(target, labels, *timeout_ms).await,
        }
    }

    /// Run an ordered action chain. Stops at the first failure; effects of
    /// completed actions remain. Queued dialog replies expire when the call
    /// returns. With `slowly`, waits 100–300 ms between actions and 50–150 ms
    /// per typed character.
    pub async fn run_actions(
        &self,
        actions: &[BrowserAction],
        slowly: bool,
    ) -> Result<(), ActionError> {
        {
            let mut state = self.monitor.lock();
            state.dialog_replies.clear();
            state.dialog_error = None;
        }
        let mut jitter = slowly.then(Jitter::new);
        let mut outcome = Ok(());
        for (offset, action) in actions.iter().enumerate() {
            let index = offset + 1;
            if let (Some(jitter), true) = (jitter.as_mut(), index > 1) {
                tokio::time::sleep(millis(jitter.between(100.0, 300.0))).await;
            }
            let result = self.run_one(index, action, &mut jitter).await;
            if action.uses_element() {
                self.release_objects().await;
            }
            if let Err(error) = result {
                outcome = Err(ActionError {
                    index,
                    kind: action.kind(),
                    timed_out: matches!(error, BrowserError::Timeout(_)),
                    message: action_message(error),
                });
                break;
            }
            if let Some((dialog_index, message)) = self.monitor.lock().dialog_error.take() {
                outcome = Err(ActionError {
                    index: dialog_index,
                    kind: "dialog",
                    timed_out: false,
                    message,
                });
                break;
            }
        }
        {
            let mut state = self.monitor.lock();
            state.dialog_replies.clear();
            if outcome.is_ok() {
                if let Some((index, message)) = state.dialog_error.take() {
                    outcome = Err(ActionError {
                        index,
                        kind: "dialog",
                        timed_out: false,
                        message,
                    });
                }
            }
        }
        outcome
    }

    /// Playwright-style `page.evaluate(expression, arg)`: a function
    /// expression is invoked with `arg`, other expressions are evaluated;
    /// promises are awaited and the JSON value is returned (`undefined` →
    /// `null`). `isolated` runs in the utility world (same DOM, separate JS
    /// globals); otherwise in the page's main world, reached through
    /// `DOM.resolveNode` so `Runtime.enable` is still never sent.
    pub async fn evaluate_expression(
        &self,
        expression: &str,
        arg: Option<&Value>,
        isolated: bool,
    ) -> Result<Value, BrowserError> {
        const FUNCTION: &str = r#"async function(expression, arg) {
            let source = expression.trim();
            if (/^(async)?\s*function(\s|\()/.test(source)) source = '(' + source + ')';
            let result = (0, eval)(source);
            if (typeof result === 'function') result = result(arg);
            result = await result;
            return result === undefined ? null : result;
        }"#;
        let arguments =
            json!([{"value": expression}, {"value": arg.cloned().unwrap_or(Value::Null)}]);
        let mut params = json!({"functionDeclaration": FUNCTION, "arguments": arguments,
            "returnByValue": true, "awaitPromise": true});
        if isolated {
            params["executionContextId"] = json!(self.utility_world().await?);
        } else {
            let document = self.raw("DOM.getDocument", json!({"depth": 0})).await?;
            let node = document
                .pointer("/root/nodeId")
                .and_then(Value::as_u64)
                .ok_or_else(|| BrowserError::Protocol("DOM root node missing".into()))?;
            let resolved = self
                .raw(
                    "DOM.resolveNode",
                    json!({"nodeId": node, "objectGroup": OBJECT_GROUP}),
                )
                .await?;
            params["objectId"] = resolved
                .pointer("/object/objectId")
                .cloned()
                .ok_or_else(|| BrowserError::Protocol("document object unavailable".into()))?;
        }
        let result = self.raw("Runtime.callFunctionOn", params).await;
        if !isolated {
            self.release_objects().await;
        }
        let result = result?;
        if let Some(details) = result.get("exceptionDetails") {
            return Err(BrowserError::InvalidArgument(js_error(details)));
        }
        let remote = result.get("result").cloned().unwrap_or(Value::Null);
        if let Some(unserializable) = remote.get("unserializableValue").and_then(Value::as_str) {
            return Err(BrowserError::InvalidArgument(format!(
                "Result is not JSON-compatible: {unserializable}"
            )));
        }
        Ok(remote.get("value").cloned().unwrap_or(Value::Null))
    }

    /// Playwright `aria_snapshot(mode="ai")` of the page body or of the one
    /// element matching `selector` (strict). Refs (`e1`, `e2`, ...) become
    /// valid `aria-ref=<ref>` targets until the next snapshot. Content of
    /// iframes is not yet merged into the snapshot.
    pub async fn aria_snapshot(
        &self,
        selector: Option<&str>,
        depth: Option<i64>,
        boxes: bool,
        timeout_ms: f64,
    ) -> Result<String, BrowserError> {
        let mut waiter = Waiter::new(timeout_ms);
        let function = "function(selector, depth, boxes) { return globalThis.__rsx.snapshot(selector, depth, boxes); }";
        let args = [json!(selector), json!(depth), json!(boxes)];
        loop {
            match waiter
                .bound(
                    "capturing ARIA snapshot",
                    attempt_result(self.world_call(function, &args, true)),
                )
                .await?
            {
                Ok(value) => match value.get("value").and_then(Value::as_str) {
                    Some(snapshot) => return Ok(snapshot.to_owned()),
                    None => waiter.retry("waiting for document body").await?,
                },
                Err(reason) => waiter.retry(&reason).await?,
            }
        }
    }

    /// Fetch the raw CDP accessibility tree payload directly over the transport
    /// without enabling `Runtime`.
    ///
    /// Uses `Accessibility.getPartialAXTree` when `backend_node_id` is provided
    /// and `Accessibility.getFullAXTree` otherwise.
    pub async fn cdp_ax_tree_raw(
        &self,
        backend_node_id: Option<i64>,
        max_depth: Option<usize>,
    ) -> Result<Value, BrowserError> {
        if let Some(id) = backend_node_id {
            self.raw(
                "Accessibility.getPartialAXTree",
                json!({
                    "backendNodeId": id,
                    "fetchRelatives": true,
                }),
            )
            .await
        } else {
            let params = match max_depth {
                Some(depth) => json!({ "depth": depth }),
                None => json!({}),
            };
            self.raw("Accessibility.getFullAXTree", params).await
        }
    }

    /// Capture a CDP-native pruned AXTree snapshot with stable short refs
    /// (`e0..eN`).
    ///
    /// When `selector` is `Some`, resolves the target element and requests
    /// `Accessibility.getPartialAXTree` scoped to that node; when `selector` is
    /// `None` and `options.root_backend_node_id` is `Some`, requests
    /// `Accessibility.getPartialAXTree` for that backend node; otherwise
    /// requests `Accessibility.getFullAXTree`.
    pub async fn cdp_ax_snapshot(
        &self,
        selector: Option<&str>,
        options: &AxSnapshotOptions,
        prev_refs: Option<&AxRefMap>,
        timeout_ms: f64,
    ) -> Result<AxSnapshot, BrowserError> {
        let mut waiter = Waiter::new(timeout_ms);
        let (raw, effective_opts) = if let Some(sel) = selector {
            let result = async {
                let object = self.actionable(&mut waiter, sel, false, &[]).await?;
                let described = waiter
                    .bound(
                        "describing scoped AXTree root node",
                        self.raw("DOM.describeNode", json!({ "objectId": object })),
                    )
                    .await?;
                let backend_id = described
                    .pointer("/node/backendNodeId")
                    .and_then(Value::as_i64);
                let raw = waiter
                    .bound(
                        "fetching partial CDP AXTree",
                        self.raw(
                            "Accessibility.getPartialAXTree",
                            json!({
                                "objectId": object,
                                "fetchRelatives": true,
                            }),
                        ),
                    )
                    .await?;
                let mut opts = options.clone();
                if backend_id.is_some() {
                    opts.root_backend_node_id = backend_id;
                }
                Ok::<(Value, AxSnapshotOptions), BrowserError>((raw, opts))
            }
            .await;
            self.release_objects().await;
            result?
        } else {
            let raw = waiter
                .bound(
                    "fetching CDP AXTree",
                    self.cdp_ax_tree_raw(options.root_backend_node_id, options.max_depth),
                )
                .await?;
            (raw, options.clone())
        };

        let nodes = parse_cdp_ax_tree(&raw)
            .map_err(|err| BrowserError::Protocol(format!("invalid CDP AXTree payload: {err}")))?;
        Ok(build_ax_snapshot(&nodes, &effective_opts, prev_refs))
    }

    /// Capture a CDP-native AXTree snapshot preserving refs from `prev` and
    /// return both the new snapshot and its incremental diff.
    pub async fn cdp_ax_snapshot_diff(
        &self,
        selector: Option<&str>,
        options: &AxSnapshotOptions,
        prev: &AxSnapshot,
        timeout_ms: f64,
    ) -> Result<(AxSnapshot, AxSnapshotDiff), BrowserError> {
        let next = self
            .cdp_ax_snapshot(selector, options, Some(&prev.refs), timeout_ms)
            .await?;
        let diff = diff_ax_snapshots(prev, &next);
        Ok((next, diff))
    }

    /// Screenshot one element (strict selector or `aria-ref=<ref>`), after
    /// waiting for it to be visible and scrolling it into view.
    pub async fn element_screenshot(
        &self,
        selector: &str,
        image_type: &str,
        quality: Option<u8>,
        timeout_ms: f64,
    ) -> Result<String, BrowserError> {
        if !matches!(image_type, "png" | "jpeg") || (image_type == "png" && quality.is_some()) {
            return Err(BrowserError::InvalidArgument(
                "invalid screenshot format or quality".into(),
            ));
        }
        let mut waiter = Waiter::new(timeout_ms);
        let result = async {
            let object = self
                .actionable(&mut waiter, selector, false, &["visible"])
                .await?;
            self.raw("DOM.scrollIntoViewIfNeeded", json!({ "objectId": object }))
                .await?;
            // Playwright waits for webfonts before every capture.
            self.wait_for_fonts(&mut waiter).await;
            let rect = self
                .element_call(&object, "pageRect", &[])
                .await
                .map_err(attempt_error)?;
            let values: Vec<f64> = rect
                .get("value")
                .and_then(Value::as_array)
                .map(|values| values.iter().filter_map(Value::as_f64).collect())
                .unwrap_or_default();
            let [x, y, width, height] = values[..] else {
                return Err(BrowserError::Protocol("element box unavailable".into()));
            };
            // Playwright rounds the element box outward to whole CSS pixels
            // and only captures beyond the viewport for a box larger than it.
            let left = x.floor();
            let top = y.floor();
            let clip_width = (x + width).ceil() - left;
            let clip_height = (y + height).ceil() - top;
            let oversized = clip_width > 8192.0 || clip_height > 8192.0;
            if oversized
                || !(clip_width >= 1.0 && clip_height >= 1.0)
                || !left.is_finite()
                || !top.is_finite()
            {
                return Err(BrowserError::InvalidArgument(
                    "element screenshot must be 1-8192 CSS pixels per axis".into(),
                ));
            }
            let beyond = self
                .box_exceeds_viewport(width, height)
                .await
                .map_err(attempt_error)?;
            let mut args = json!({"format": image_type, "fromSurface": true,
                "captureBeyondViewport": beyond,
                "clip": {"x": left, "y": top, "width": clip_width,
                    "height": clip_height, "scale": 1}});
            if let Some(quality) = quality {
                args["quality"] = json!(quality.min(100));
            }
            waiter
                .bound(
                    "capturing element screenshot",
                    self.capture_screenshot(args),
                )
                .await
        }
        .await;
        self.release_objects().await;
        result
    }

    /// Playwright's `screenshotElement` compares the element box with the
    /// utility world's `window.innerWidth`/`innerHeight` before choosing
    /// whether the capture has to go beyond the viewport.
    async fn box_exceeds_viewport(&self, width: f64, height: f64) -> Result<bool, Attempt> {
        let function = "function() { return [window.innerWidth, window.innerHeight]; }";
        let value = self.world_call(function, &[], true).await?;
        let values: Vec<f64> = value
            .get("value")
            .and_then(Value::as_array)
            .map(|values| values.iter().filter_map(Value::as_f64).collect())
            .unwrap_or_default();
        let [viewport_width, viewport_height] = values[..] else {
            return Err(Attempt::Fail(BrowserError::Protocol(
                "viewport size unavailable".into(),
            )));
        };
        Ok(width > viewport_width || height > viewport_height)
    }

    /// Playwright waits for `document.fonts.ready` before a screenshot; a
    /// failure or timeout only means the fonts are still loading.
    async fn wait_for_fonts(&self, waiter: &mut Waiter) {
        let function = "function() { return document.fonts.ready.then(() => true); }";
        let fonts = self.world_call(function, &[], true);
        let _ = waiter
            .bound("waiting for fonts", attempt_result(fonts))
            .await;
    }

    /// Resolve a Playwright-style selector or `aria-ref` to exactly one
    /// element and return its outer HTML (strict mode, waits up to timeout).
    pub async fn element_outer_html(
        &self,
        selector: &str,
        timeout_ms: f64,
    ) -> Result<String, BrowserError> {
        let mut waiter = Waiter::new(timeout_ms);
        let object = self.actionable(&mut waiter, selector, false, &[]).await?;
        let html = self
            .element_call(&object, "outerHTML", &[])
            .await
            .map_err(attempt_error);
        self.release_objects().await;
        Ok(html?
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned())
    }
}

async fn attempt_result<T>(
    future: impl std::future::Future<Output = Result<T, Attempt>>,
) -> Result<Result<T, String>, BrowserError> {
    match future.await {
        Ok(value) => Ok(Ok(value)),
        Err(Attempt::Retry(reason)) => Ok(Err(reason)),
        Err(Attempt::Fail(error)) => Err(error),
    }
}

fn attempt_error(attempt: Attempt) -> BrowserError {
    match attempt {
        Attempt::Retry(reason) => BrowserError::Protocol(reason),
        Attempt::Fail(error) => error,
    }
}

fn action_message(error: BrowserError) -> String {
    match error {
        BrowserError::InvalidArgument(message)
        | BrowserError::Timeout(message)
        | BrowserError::Protocol(message)
        | BrowserError::Io(message)
        | BrowserError::Blocked(message)
        | BrowserError::SandboxUnavailable(message) => message,
        BrowserError::Disconnected => "Target page, context or browser has been closed".into(),
    }
}
