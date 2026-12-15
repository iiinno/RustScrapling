//! Low-level CDP transport. In particular, none of the commands sent here
//! cause chromiumoxide's FrameManager to initialize a page. D-007 prohibits
//! `Runtime.enable` at all (D-007). Explicit evaluation uses only the
//! `Runtime.evaluate` command response, which needs no enabled domain.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chromiumoxide_types::Command as CdpCommand;
use futures_util::stream::{SplitSink, StreamExt};
use futures_util::SinkExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, oneshot, Mutex};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

type Writer = SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, Message>;
type Pending = HashMap<u64, oneshot::Sender<Result<Value, BrowserError>>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserError {
    Io(String),
    Protocol(String),
    Disconnected,
    Timeout(String),
    InvalidArgument(String),
    /// A bot challenge remained after solving was attempted. Kept distinct so
    /// callers can report `blocked` instead of a generic browser failure.
    Blocked(String),
    /// Chrome refused to start because the OS/container sandbox is unavailable
    /// (e.g. running as root without `--no-sandbox` or without user namespaces).
    SandboxUnavailable(String),
}

impl fmt::Display for BrowserError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(msg) => write!(f, "browser I/O error: {msg}"),
            Self::Protocol(msg) => write!(f, "CDP error: {msg}"),
            Self::Disconnected => write!(f, "CDP connection closed"),
            Self::Timeout(command) => write!(f, "CDP operation timed out: {command}"),
            Self::InvalidArgument(msg) => write!(f, "invalid browser argument: {msg}"),
            Self::Blocked(msg) => write!(f, "browser challenge blocked: {msg}"),
            Self::SandboxUnavailable(msg) => write!(f, "browser sandbox unavailable: {msg}"),
        }
    }
}
impl std::error::Error for BrowserError {}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CdpEvent {
    pub method: String,
    #[serde(rename = "sessionId")]
    pub session_id: Option<String>,
    #[serde(default)]
    pub params: Value,
}

const EVENT_BUFFER: usize = 4096;

/// First CDP trace timestamp, so `RUSTSCRAPLING_TRACE_CDP_METHODS` output can
/// be read as a timeline by `bench/diagnose_browser.py`. Method names, ids and
/// timings only: no header, body or cookie value is printed.
fn trace_start() -> &'static std::time::Instant {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now)
}

#[inline]
fn trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("RUSTSCRAPLING_TRACE_CDP_METHODS").is_some())
}

pub(crate) fn trace(message: std::fmt::Arguments<'_>) {
    if trace_enabled() {
        eprintln!("CDP t={}ms {message}", trace_start().elapsed().as_millis());
    }
}

/// High-frequency CDP event domain classification for zero-allocation routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EventDomain {
    Network,
    Page,
    Target,
    Fetch,
    Other,
}

#[inline]
pub(crate) fn classify_event_domain(method: &str) -> EventDomain {
    let b = method.as_bytes();
    if b.starts_with(b"Network.") {
        EventDomain::Network
    } else if b.starts_with(b"Page.") {
        EventDomain::Page
    } else if b.starts_with(b"Target.") {
        EventDomain::Target
    } else if b.starts_with(b"Fetch.") {
        EventDomain::Fetch
    } else {
        EventDomain::Other
    }
}

/// Zero-allocation classification of an incoming CDP WebSocket JSON frame head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameHead<'a> {
    /// Command response (`{"id":...}`).
    Response,
    /// Protocol event (`{"method":"<name>",...}`) borrowing the method slice.
    Event(&'a str),
    /// Non-standard key order or malformed JSON; falls back to full parse.
    Unknown,
}

/// Zero-allocation byte-level CDP frame head classifier.
///
/// Chromium and Obscura emit compact JSON frames starting with either `{"id":`
/// (command responses) or `{"method":"...` (events). Matching those exact
/// prefixes handles >99.9% of traffic in O(1) without scanning large payloads
/// or allocating.
#[inline]
pub(crate) fn classify_frame_head(text: &str) -> FrameHead<'_> {
    let bytes = text.as_bytes();
    // Ultra-fast compact JSON path: `{"id":`
    if bytes.starts_with(br#"{"id":"#) {
        return FrameHead::Response;
    }
    // Ultra-fast compact JSON path: `{"method":"<name>"`
    if bytes.starts_with(br#"{"method":""#) {
        let rest = &bytes[11..];
        let mut i = 0;
        while i < rest.len() {
            let b = rest[i];
            if b == b'"' {
                return FrameHead::Event(&text[11..11 + i]);
            }
            if b == b'\\' {
                return FrameHead::Unknown;
            }
            i += 1;
        }
        return FrameHead::Unknown;
    }
    // Fallback for pretty-printed or whitespace-padded JSON.
    let trimmed = text.trim_start();
    if let Some(after_brace) = trimmed.strip_prefix('{') {
        let after_ws = after_brace.trim_start();
        if after_ws.starts_with(r#""id""#) {
            return FrameHead::Response;
        }
        if let Some(after_key) = after_ws.strip_prefix(r#""method""#) {
            let rest = after_key.trim_start();
            if let Some(rest) = rest.strip_prefix(':') {
                let rest = rest.trim_start();
                if let Some(rest) = rest.strip_prefix('"') {
                    if let Some(end) = rest.find('"') {
                        if !rest.as_bytes()[..end].contains(&b'\\') {
                            return FrameHead::Event(&rest[..end]);
                        }
                    }
                }
            }
        }
    }
    // Secondary fallback when `"method"` is not the first key (e.g. `{"params":...,"method":...}`).
    if let Some(pos) = trimmed.find(r#""method""#) {
        let rest = trimmed[pos + r#""method""#.len()..].trim_start();
        if let Some(rest) = rest.strip_prefix(':') {
            let rest = rest.trim_start();
            if let Some(rest) = rest.strip_prefix('"') {
                if let Some(end) = rest.find('"') {
                    if !rest.as_bytes()[..end].contains(&b'\\') {
                        return FrameHead::Event(&rest[..end]);
                    }
                }
            }
        }
    }
    FrameHead::Unknown
}

/// O(1) compiled-match check for high-volume CDP events that have no consumer
/// in `rustscrapling-browser`. All ignored events are in the `Network.` domain,
/// so `Page.*` / `Target.*` / `Fetch.*` reject in a single prefix check.
#[inline]
pub(crate) fn is_unused_event_method(method: &str) -> bool {
    let Some(suffix) = method.strip_prefix("Network.") else {
        return false;
    };
    matches!(
        suffix,
        "dataReceived"
            | "requestWillBeSentExtraInfo"
            | "responseReceivedExtraInfo"
            | "webSocketFrameReceived"
            | "webSocketFrameSent"
            | "webSocketFrameError"
            | "eventSourceMessageReceived"
            | "resourceChangedPriority"
            | "requestServedFromCache"
            | "responseReceivedEarlyHints"
            | "policyUpdated"
            | "trustTokenOperationDone"
            | "reportingApiReportAdded"
            | "reportingApiReportUpdated"
            | "reportingApiEndpointsChangedForOrigin"
            | "webSocketCreated"
            | "webSocketClosed"
            | "webSocketWillSendHandshakeRequest"
            | "webSocketHandshakeResponseReceived"
    )
}

/// Fast zero-allocation check for high-volume ignored CDP events before
/// paying for a full JSON DOM parse. Handles compact and pretty-printed JSON.
#[inline]
pub(crate) fn is_unused_event_text(text: &str) -> bool {
    matches!(classify_frame_head(text), FrameHead::Event(method) if is_unused_event_method(method))
}

#[derive(Deserialize)]
pub(crate) struct ResponseFrame {
    pub(crate) id: u64,
    pub(crate) result: Option<Value>,
    pub(crate) error: Option<Value>,
}

#[derive(Deserialize)]
struct IncomingFrame {
    id: Option<u64>,
    result: Option<Value>,
    error: Option<Value>,
    method: Option<String>,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    params: Option<Value>,
}

pub(crate) enum ParsedFrame {
    Response(ResponseFrame),
    Event(CdpEvent),
    Ignored,
}

/// Two-stage CDP frame parser: classifies the frame head without allocation,
/// drops unused events and unsubscribed events before invoking `serde_json`,
/// and deserializes responses vs events directly into their specialized types.
#[inline]
pub(crate) fn parse_incoming_frame(
    text: &str,
    has_event_subscribers: bool,
    trace_on: bool,
) -> Option<ParsedFrame> {
    match classify_frame_head(text) {
        FrameHead::Response => serde_json::from_str::<ResponseFrame>(text)
            .ok()
            .map(ParsedFrame::Response),
        FrameHead::Event(method) => {
            if is_unused_event_method(method) {
                return Some(ParsedFrame::Ignored);
            }
            if !has_event_subscribers && !trace_on {
                return Some(ParsedFrame::Ignored);
            }
            serde_json::from_str::<CdpEvent>(text)
                .ok()
                .map(ParsedFrame::Event)
        }
        FrameHead::Unknown => {
            let frame = serde_json::from_str::<IncomingFrame>(text).ok()?;
            if let Some(id) = frame.id {
                Some(ParsedFrame::Response(ResponseFrame {
                    id,
                    result: frame.result,
                    error: frame.error,
                }))
            } else if let Some(method) = frame.method {
                if is_unused_event_method(&method) || (!has_event_subscribers && !trace_on) {
                    return Some(ParsedFrame::Ignored);
                }
                Some(ParsedFrame::Event(CdpEvent {
                    method,
                    session_id: frame.session_id,
                    params: frame.params.unwrap_or(Value::Null),
                }))
            } else {
                Some(ParsedFrame::Ignored)
            }
        }
    }
}

#[derive(Serialize)]
struct OutgoingCommand<'a, P: Serialize + ?Sized> {
    id: u64,
    method: &'a str,
    params: &'a P,
    #[serde(rename = "sessionId", skip_serializing_if = "Option::is_none")]
    session_id: Option<&'a str>,
}

#[inline]
fn is_plain_json_token(s: &str) -> bool {
    s.bytes().all(|b| b >= 0x20 && b != b'"' && b != b'\\')
}

/// Stack-only ASCII decimal formatting for CDP command IDs (avoids `core::fmt`).
#[inline]
fn push_u64_ascii_bytes(buf: &mut Vec<u8>, mut n: u64) {
    let mut tmp = [0u8; 20];
    let mut i = tmp.len();
    loop {
        i -= 1;
        tmp[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    buf.extend_from_slice(&tmp[i..]);
}

#[inline]
fn push_u64_ascii_str(out: &mut String, mut n: u64) {
    let mut tmp = [0u8; 20];
    let mut i = tmp.len();
    loop {
        i -= 1;
        tmp[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    // SAFETY: `tmp[i..]` contains only ASCII digits `'0'..='9'`.
    let digits = std::str::from_utf8(&tmp[i..]).unwrap_or("0");
    out.push_str(digits);
}

/// Fast-path CDP JSON command framing when `params_json` is already valid JSON
/// (e.g. pre-serialized `InitScript` params or `{}`). Avoids constructing an
/// intermediate `serde_json::Value` tree and pre-sizes the output buffer.
pub(crate) fn format_cdp_command_raw_params(
    id: u64,
    method: &str,
    params_json: &str,
    session_id: Option<&str>,
) -> String {
    if is_plain_json_token(method) && session_id.is_none_or(is_plain_json_token) {
        let cap = 48 + method.len() + params_json.len() + session_id.map_or(0, |s| s.len() + 16);
        let mut out = String::with_capacity(cap);
        out.push_str(r#"{"id":"#);
        push_u64_ascii_str(&mut out, id);
        out.push_str(r#","method":""#);
        out.push_str(method);
        out.push_str(r#"","params":"#);
        out.push_str(params_json);
        if let Some(sid) = session_id {
            out.push_str(r#","sessionId":""#);
            out.push_str(sid);
            out.push('"');
        }
        out.push('}');
        return out;
    }
    let cap = 64 + method.len() + params_json.len() + session_id.map_or(0, |s| s.len() + 20);
    let mut out = String::with_capacity(cap);
    out.push_str(r#"{"id":"#);
    push_u64_ascii_str(&mut out, id);
    out.push_str(r#","method":"#);
    out.push_str(&serde_json::to_string(method).unwrap_or_else(|_| r#""""#.to_owned()));
    out.push_str(r#","params":"#);
    out.push_str(params_json);
    if let Some(sid) = session_id {
        out.push_str(r#","sessionId":"#);
        out.push_str(&serde_json::to_string(sid).unwrap_or_else(|_| r#""""#.to_owned()));
    }
    out.push('}');
    out
}

/// Fast-path CDP JSON command framing for any `Serialize` params struct without
/// building an intermediate `serde_json::Value` map.
pub(crate) fn format_cdp_command_params<P: Serialize + ?Sized>(
    id: u64,
    method: &str,
    params: &P,
    session_id: Option<&str>,
) -> Result<String, BrowserError> {
    if is_plain_json_token(method) && session_id.is_none_or(is_plain_json_token) {
        let mut buf =
            Vec::with_capacity(128 + method.len() + session_id.map_or(0, |s| s.len() + 16));
        buf.extend_from_slice(br#"{"id":"#);
        push_u64_ascii_bytes(&mut buf, id);
        buf.extend_from_slice(br#","method":""#);
        buf.extend_from_slice(method.as_bytes());
        buf.extend_from_slice(br#"","params":"#);
        serde_json::to_writer(&mut buf, params)
            .map_err(|e| BrowserError::Protocol(e.to_string()))?;
        if let Some(sid) = session_id {
            buf.extend_from_slice(br#","sessionId":""#);
            buf.extend_from_slice(sid.as_bytes());
            buf.push(b'"');
        }
        buf.push(b'}');
        return String::from_utf8(buf).map_err(|e| BrowserError::Protocol(e.to_string()));
    }
    serde_json::to_string(&OutgoingCommand {
        id,
        method,
        params,
        session_id,
    })
    .map_err(|e| BrowserError::Protocol(e.to_string()))
}

pub(crate) struct Connection {
    writer: Mutex<Writer>,
    pending: Mutex<Pending>,
    next_id: AtomicU64,
    events: broadcast::Sender<CdpEvent>,
    history: Mutex<Vec<String>>,
    /// Set when the WebSocket's reader ends: the browser exited, crashed or
    /// was killed, and every later command would fail.
    closed: Arc<AtomicBool>,
}

impl Connection {
    pub async fn connect(endpoint: &str) -> Result<Arc<Self>, BrowserError> {
        // A remote CDP endpoint exposes all browser state, including cookies.
        // Allow direct remote connections only with TLS; a plaintext endpoint
        // must be reached through an explicit loopback tunnel.
        let url =
            url::Url::parse(endpoint).map_err(|e| BrowserError::InvalidArgument(e.to_string()))?;
        if !matches!(url.scheme(), "ws" | "wss") {
            return Err(BrowserError::InvalidArgument(
                "CDP endpoint must be ws(s)".into(),
            ));
        }
        let host = url.host_str().unwrap_or_default();
        if url.scheme() == "ws" && !matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1") {
            return Err(BrowserError::InvalidArgument(
                "remote CDP requires wss:// or a local tunnel".into(),
            ));
        }
        let (websocket, _) = connect_async(endpoint)
            .await
            .map_err(|e| BrowserError::Io(e.to_string()))?;
        let (writer, mut reader) = websocket.split();
        let (events, _) = broadcast::channel(EVENT_BUFFER);
        let this = Arc::new(Self {
            writer: Mutex::new(writer),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(0),
            events,
            history: Mutex::new(Vec::new()),
            closed: Arc::new(AtomicBool::new(false)),
        });
        let weak = Arc::downgrade(&this);
        let closed = Arc::clone(&this.closed);
        tokio::spawn(async move {
            let trace_on = trace_enabled();
            while let Some(message) = reader.next().await {
                let Ok(Message::Text(text)) = message else {
                    continue;
                };
                let Some(this) = weak.upgrade() else {
                    break;
                };
                let has_subscribers = this.events.receiver_count() > 0;
                let Some(parsed) = parse_incoming_frame(&text, has_subscribers, trace_on) else {
                    continue;
                };
                match parsed {
                    ParsedFrame::Response(resp) => {
                        if trace_on {
                            trace(format_args!("recv id={}", resp.id));
                        }
                        if let Some(sender) = this.pending.lock().await.remove(&resp.id) {
                            let outcome = if let Some(error) = resp.error {
                                Err(BrowserError::Protocol(error.to_string()))
                            } else {
                                Ok(resp.result.unwrap_or_else(|| json!({})))
                            };
                            let _ = sender.send(outcome);
                        }
                    }
                    ParsedFrame::Event(event) => {
                        if trace_on
                            && matches!(
                                classify_event_domain(&event.method),
                                EventDomain::Page | EventDomain::Target
                            )
                        {
                            trace(format_args!("event {}", event.method));
                        }
                        let _ = this.events.send(event);
                    }
                    ParsedFrame::Ignored => {}
                }
            }
            closed.store(true, Ordering::SeqCst);
            if let Some(this) = weak.upgrade() {
                for (_, sender) in this.pending.lock().await.drain() {
                    let _ = sender.send(Err(BrowserError::Disconnected));
                }
            }
        });
        Ok(this)
    }

    /// Whether the browser end of the WebSocket has gone away.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<CdpEvent> {
        self.events.subscribe()
    }

    pub async fn history(&self) -> Vec<String> {
        self.history.lock().await.clone()
    }

    pub async fn send_typed<C: CdpCommand>(
        &self,
        command: C,
        session_id: Option<&str>,
    ) -> Result<C::Response, BrowserError> {
        let method = command.identifier();
        let params =
            serde_json::to_value(command).map_err(|e| BrowserError::Protocol(e.to_string()))?;
        let result = self.send(&method, params, session_id).await?;
        C::response_from_value(result).map_err(|e| BrowserError::Protocol(e.to_string()))
    }

    pub async fn send(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<Value, BrowserError> {
        self.send_with_timeout(method, params, session_id, Duration::from_secs(20))
            .await
    }

    /// Dispatch a CDP command without waiting for its response, returning
    /// its request id and response channel. Callers that abandon waiting
    /// before a response arrives should call [`Self::cancel_pending`].
    pub async fn dispatch(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
        write_timeout: Duration,
    ) -> Result<(u64, oneshot::Receiver<Result<Value, BrowserError>>), BrowserError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (sender, receiver) = oneshot::channel();
        self.pending.lock().await.insert(id, sender);
        if trace_enabled() {
            trace(format_args!("send id={id} method={method}"));
        }
        self.history.lock().await.push(method.to_owned());
        let payload = format_cdp_command_params(id, method, &params, session_id)?;
        let data = Message::Text(payload.into());
        let deadline = tokio::time::Instant::now() + write_timeout;
        match tokio::time::timeout_at(deadline, async move {
            self.writer.lock().await.send(data).await
        })
        .await
        {
            Ok(Ok(())) => Ok((id, receiver)),
            Ok(Err(error)) => {
                self.pending.lock().await.remove(&id);
                Err(BrowserError::Io(error.to_string()))
            }
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err(BrowserError::Timeout(method.into()))
            }
        }
    }

    /// Remove an abandoned pending CDP command so it does not linger in the
    /// pending map when a caller exits early (e.g. early content-ready nav).
    pub async fn cancel_pending(&self, id: u64) {
        self.pending.lock().await.remove(&id);
    }

    /// Use an explicit response timeout for optional body capture. Unlike
    /// canceling `send()` from outside, this removes the pending CDP sender
    /// before returning and avoids accumulating abandoned requests.
    pub async fn send_with_timeout(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
        response_timeout: Duration,
    ) -> Result<Value, BrowserError> {
        self.send_params(method, &params, session_id, response_timeout)
            .await
    }

    /// Fast-path typed command send: serializes `params` directly into the CDP
    /// JSON frame without constructing an intermediate `serde_json::Value`.
    pub async fn send_params<P: Serialize + ?Sized>(
        &self,
        method: &str,
        params: &P,
        session_id: Option<&str>,
        response_timeout: Duration,
    ) -> Result<Value, BrowserError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let payload = format_cdp_command_params(id, method, params, session_id)?;
        self.send_framed(id, method, payload, response_timeout)
            .await
    }

    /// Fast-path command send for pre-serialized JSON params (e.g. `InitScript`).
    pub async fn send_raw_params(
        &self,
        method: &str,
        params_json: &str,
        session_id: Option<&str>,
        response_timeout: Duration,
    ) -> Result<Value, BrowserError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let payload = format_cdp_command_raw_params(id, method, params_json, session_id);
        self.send_framed(id, method, payload, response_timeout)
            .await
    }

    async fn send_framed(
        &self,
        id: u64,
        method: &str,
        payload: String,
        response_timeout: Duration,
    ) -> Result<Value, BrowserError> {
        let (sender, receiver) = oneshot::channel();
        self.pending.lock().await.insert(id, sender);
        if trace_enabled() {
            trace(format_args!("send id={id} method={method}"));
        }
        self.history.lock().await.push(method.to_owned());
        let data = Message::Text(payload.into());
        let deadline = tokio::time::Instant::now() + response_timeout;
        match tokio::time::timeout_at(deadline, async move {
            self.writer.lock().await.send(data).await
        })
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                self.pending.lock().await.remove(&id);
                return Err(BrowserError::Io(error.to_string()));
            }
            Err(_) => {
                self.pending.lock().await.remove(&id);
                return Err(BrowserError::Timeout(method.into()));
            }
        }
        match tokio::time::timeout_at(deadline, receiver).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(BrowserError::Disconnected),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err(BrowserError::Timeout(method.into()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unused_event_fast_filter_matches_noisy_cdp_events() {
        assert!(is_unused_event_text(
            r#"{"method":"Network.dataReceived","params":{"requestId":"1","dataLength":4096}}"#
        ));
        assert!(is_unused_event_text(
            r#"{ "method" : "Network.responseReceivedExtraInfo", "params": {} }"#
        ));
        assert!(!is_unused_event_text(
            r#"{"method":"Network.responseReceived","params":{"requestId":"1"}}"#
        ));
        assert!(!is_unused_event_text(r#"{"id":7,"result":{}}"#));
    }

    #[test]
    fn incoming_frame_parses_response_and_event_single_pass() {
        let resp: IncomingFrame =
            serde_json::from_str(r#"{"id":42,"result":{"ok":true}}"#).unwrap();
        assert_eq!(resp.id, Some(42));
        assert_eq!(resp.result.unwrap()["ok"], true);
        assert!(resp.method.is_none());

        let evt: IncomingFrame = serde_json::from_str(
            r#"{"method":"Page.loadEventFired","sessionId":"s1","params":{"timestamp":1.5}}"#,
        )
        .unwrap();
        assert!(evt.id.is_none());
        assert_eq!(evt.method.as_deref(), Some("Page.loadEventFired"));
        assert_eq!(evt.session_id.as_deref(), Some("s1"));
    }

    #[test]
    fn frame_head_classifier_routes_compact_pretty_and_reordered_frames() {
        assert_eq!(
            classify_frame_head(r#"{"id":123,"result":{"ok":true}}"#),
            FrameHead::Response
        );
        assert_eq!(
            classify_frame_head(r#"{ "id" : 456, "result": {} }"#),
            FrameHead::Response
        );
        assert_eq!(
            classify_frame_head(r#"{"method":"Network.dataReceived","params":{"len":1024}}"#),
            FrameHead::Event("Network.dataReceived")
        );
        assert_eq!(
            classify_frame_head(r#"{"params":{},"method":"Page.frameNavigated"}"#),
            FrameHead::Event("Page.frameNavigated")
        );
        assert_eq!(classify_frame_head("not json"), FrameHead::Unknown);
    }

    #[test]
    fn unused_event_filter_drops_noisy_network_events_and_keeps_active_ones() {
        for noisy in [
            "Network.dataReceived",
            "Network.requestWillBeSentExtraInfo",
            "Network.responseReceivedExtraInfo",
            "Network.resourceChangedPriority",
            "Network.requestServedFromCache",
            "Network.responseReceivedEarlyHints",
            "Network.policyUpdated",
            "Network.reportingApiReportAdded",
            "Network.webSocketCreated",
        ] {
            assert!(
                is_unused_event_method(noisy),
                "expected {noisy} to be filtered"
            );
        }
        for active in [
            "Network.requestWillBeSent",
            "Network.responseReceived",
            "Network.loadingFinished",
            "Network.loadingFailed",
            "Page.frameNavigated",
            "Page.lifecycleEvent",
            "Page.loadEventFired",
            "Target.attachedToTarget",
            "Fetch.requestPaused",
        ] {
            assert!(
                !is_unused_event_method(active),
                "expected {active} to be kept"
            );
        }
    }

    #[test]
    fn parse_incoming_frame_skips_parse_when_unsubscribed_or_unused() {
        let noisy = r#"{"method":"Network.resourceChangedPriority","params":{"requestId":"1"}}"#;
        assert!(matches!(
            parse_incoming_frame(noisy, true, false),
            Some(ParsedFrame::Ignored)
        ));

        let active_evt =
            r#"{"method":"Page.loadEventFired","sessionId":"s1","params":{"timestamp":1.5}}"#;
        // Without subscribers or tracing, event is dropped with zero JSON DOM parse.
        assert!(matches!(
            parse_incoming_frame(active_evt, false, false),
            Some(ParsedFrame::Ignored)
        ));
        // With subscribers, event parses directly into CdpEvent.
        match parse_incoming_frame(active_evt, true, false) {
            Some(ParsedFrame::Event(ev)) => {
                assert_eq!(ev.method, "Page.loadEventFired");
                assert_eq!(ev.session_id.as_deref(), Some("s1"));
                assert_eq!(ev.params["timestamp"], 1.5);
            }
            _ => panic!("expected ParsedFrame::Event"),
        }

        // Responses always parse even when there are no event subscribers.
        match parse_incoming_frame(r#"{"id":99,"result":{"frameId":"f1"}}"#, false, false) {
            Some(ParsedFrame::Response(resp)) => {
                assert_eq!(resp.id, 99);
                assert_eq!(resp.result.unwrap()["frameId"], "f1");
            }
            _ => panic!("expected ParsedFrame::Response"),
        }
    }

    #[test]
    fn event_domain_classifier_identifies_high_frequency_domains() {
        assert_eq!(
            classify_event_domain("Network.responseReceived"),
            EventDomain::Network
        );
        assert_eq!(
            classify_event_domain("Page.lifecycleEvent"),
            EventDomain::Page
        );
        assert_eq!(
            classify_event_domain("Target.attachedToTarget"),
            EventDomain::Target
        );
        assert_eq!(
            classify_event_domain("Fetch.requestPaused"),
            EventDomain::Fetch
        );
        assert_eq!(
            classify_event_domain("Runtime.exceptionThrown"),
            EventDomain::Other
        );
    }

    #[test]
    fn fast_u64_command_formatting_matches_serde_json() {
        for id in [0u64, 1, 9, 10, 42, 999_999, u64::MAX] {
            let raw = format_cdp_command_raw_params(id, "Page.enable", "{}", Some("S1"));
            let parsed: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(parsed["id"], id);
            assert_eq!(parsed["method"], "Page.enable");
            assert_eq!(parsed["sessionId"], "S1");
            assert_eq!(parsed["params"], json!({}));

            let via_params = format_cdp_command_params(
                id,
                "Page.navigate",
                &json!({"url": "https://a.test"}),
                Some("S1"),
            )
            .unwrap();
            let parsed2: Value = serde_json::from_str(&via_params).unwrap();
            assert_eq!(parsed2["id"], id);
            assert_eq!(parsed2["method"], "Page.navigate");
            assert_eq!(parsed2["sessionId"], "S1");
            assert_eq!(parsed2["params"]["url"], "https://a.test");
        }
    }

    /// Release micro-benchmark: 100,000 CDP frame parses/dispatches (legacy vs fast path).
    /// Run with:
    ///   CARGO_SAFE_JOBS=2 ./scripts/cargo-safe test --release -p rustscrapling-browser --lib bench_cdp_100k_frames -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench_cdp_100k_frames() {
        use std::hint::black_box;
        use std::time::Instant;

        // Realistic 10-frame mix: 50% noisy Network.* events, 20% command responses,
        // 30% active Network/Page/Target events.
        const FRAMES: [&str; 10] = [
            r#"{"method":"Network.dataReceived","sessionId":"S1","params":{"requestId":"r1","timestamp":1.1,"dataLength":4096,"encodedDataLength":2048}}"#,
            r#"{"method":"Network.responseReceivedExtraInfo","sessionId":"S1","params":{"requestId":"r1","headers":{"content-type":"text/html","cache-control":"max-age=60"}}}"#,
            r#"{"method":"Network.resourceChangedPriority","sessionId":"S1","params":{"requestId":"r2","newPriority":"High","timestamp":1.2}}"#,
            r#"{"method":"Network.requestServedFromCache","sessionId":"S1","params":{"requestId":"r3"}}"#,
            r#"{"method":"Network.requestWillBeSentExtraInfo","sessionId":"S1","params":{"requestId":"r4","associatedCookies":[],"headers":{"accept":"*/*"}}}"#,
            r#"{"id":42,"result":{"result":{"type":"object","value":{"href":"https://example.test/","state":"complete","title":"Example","len":2400}}}}"#,
            r#"{"id":43,"result":{"frameId":"F1","loaderId":"L1"}}"#,
            r#"{"method":"Network.responseReceived","sessionId":"S1","params":{"requestId":"r5","type":"Document","response":{"url":"https://example.test/","status":200}}}"#,
            r#"{"method":"Page.lifecycleEvent","sessionId":"S1","params":{"frameId":"F1","loaderId":"L1","name":"DOMContentLoaded","timestamp":1.3}}"#,
            r#"{"method":"Target.attachedToTarget","params":{"sessionId":"S2","targetInfo":{"targetId":"T2","type":"iframe"}}}"#,
        ];

        const LEGACY_UNUSED: &[&str] = &[
            "Network.dataReceived",
            "Network.requestWillBeSentExtraInfo",
            "Network.responseReceivedExtraInfo",
            "Network.webSocketFrameReceived",
            "Network.webSocketFrameSent",
            "Network.webSocketFrameError",
            "Network.eventSourceMessageReceived",
        ];

        let legacy_unused_check = |text: &str| -> bool {
            let trimmed = text.trim_start();
            if let Some(after_brace) = trimmed.strip_prefix('{') {
                if after_brace.trim_start().starts_with(r#""id""#) {
                    return false;
                }
            }
            let Some(pos) = trimmed.find(r#""method""#) else {
                return false;
            };
            let rest = trimmed[pos + r#""method""#.len()..].trim_start();
            let Some(rest) = rest.strip_prefix(':') else {
                return false;
            };
            let rest = rest.trim_start();
            let Some(rest) = rest.strip_prefix('"') else {
                return false;
            };
            let Some(end) = rest.find('"') else {
                return false;
            };
            LEGACY_UNUSED.contains(&&rest[..end])
        };

        let iters = 100_000usize;
        // BEFORE: legacy linear filter + monolithic IncomingFrame parse on all non-filtered frames.
        let t0 = Instant::now();
        let mut legacy_hits = 0usize;
        for i in 0..iters {
            let text = black_box(FRAMES[i % FRAMES.len()]);
            if legacy_unused_check(text) {
                continue;
            }
            if let Ok(frame) = serde_json::from_str::<IncomingFrame>(text) {
                if frame.id.is_some() {
                    legacy_hits += 1;
                } else if let Some(m) = frame.method {
                    if !LEGACY_UNUSED.contains(&m.as_str()) {
                        legacy_hits += 1;
                    }
                }
            }
        }
        let before_ms = t0.elapsed().as_secs_f64() * 1e3;

        // AFTER (active subscribers): zero-alloc head classifier + compiled match + specialized parse.
        let t1 = Instant::now();
        let mut after_hits = 0usize;
        for i in 0..iters {
            let text = black_box(FRAMES[i % FRAMES.len()]);
            if let Some(parsed) = parse_incoming_frame(text, true, false) {
                match parsed {
                    ParsedFrame::Response(_) | ParsedFrame::Event(_) => after_hits += 1,
                    ParsedFrame::Ignored => {}
                }
            }
        }
        let after_sub_ms = t1.elapsed().as_secs_f64() * 1e3;

        // AFTER (unsubscribed fast path): skips event JSON parse entirely.
        let t2 = Instant::now();
        let mut after_unsub_hits = 0usize;
        for i in 0..iters {
            let text = black_box(FRAMES[i % FRAMES.len()]);
            if let Some(ParsedFrame::Response(_)) = parse_incoming_frame(text, false, false) {
                after_unsub_hits += 1;
            }
        }
        let after_unsub_ms = t2.elapsed().as_secs_f64() * 1e3;

        println!("=== bench_cdp_100k_frames (100,000 frames, release) ===");
        println!(
            "BEFORE (legacy filter + IncomingFrame): {before_ms:.3} ms (dispatched={legacy_hits})"
        );
        println!(
            "AFTER  (fast path, subscribed):         {after_sub_ms:.3} ms ({:.2}x speedup, dispatched={after_hits})",
            before_ms / after_sub_ms
        );
        println!(
            "AFTER  (fast path, unsubscribed):       {after_unsub_ms:.3} ms ({:.2}x speedup, dispatched={after_unsub_hits})",
            before_ms / after_unsub_ms
        );
        assert_eq!(after_hits, 50_000);
        assert_eq!(after_unsub_hits, 20_000);
    }
}
