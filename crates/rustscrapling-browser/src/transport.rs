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

/// Fast zero-allocation check for high-volume ignored CDP events before
/// paying for a full JSON DOM parse. Handles compact and pretty-printed JSON.
#[inline]
pub(crate) fn is_unused_event_text(text: &str) -> bool {
    let trimmed = text.trim_start();
    // CDP command responses (including large 400KB+ DOM snapshots) always
    // carry a top-level `"id"` first and never `"method"`. Reject them in O(1)
    // before scanning the payload.
    if let Some(after_brace) = trimmed.strip_prefix('{') {
        let after_ws = after_brace.trim_start();
        if after_ws.starts_with(r#""id""#) {
            return false;
        }
    }
    let Some(pos) = trimmed.find(r#""method""#) else {
        return false;
    };
    let rest = &trimmed[pos + r#""method""#.len()..];
    let rest = rest.trim_start();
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
    let method = &rest[..end];
    UNUSED_EVENTS.contains(&method)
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

/// Fast-path CDP JSON command framing when `params_json` is already valid JSON
/// (e.g. pre-serialized `InitScript` params or `{}`). Avoids constructing an
/// intermediate `serde_json::Value` tree and pre-sizes the output buffer.
pub(crate) fn format_cdp_command_raw_params(
    id: u64,
    method: &str,
    params_json: &str,
    session_id: Option<&str>,
) -> String {
    use std::fmt::Write as _;
    if is_plain_json_token(method) && session_id.is_none_or(is_plain_json_token) {
        let cap = 48 + method.len() + params_json.len() + session_id.map_or(0, |s| s.len() + 16);
        let mut out = String::with_capacity(cap);
        out.push_str(r#"{"id":"#);
        let _ = write!(&mut out, "{id}");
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
    let _ = write!(&mut out, "{id}");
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
        use std::io::Write as _;
        let mut buf =
            Vec::with_capacity(96 + method.len() + session_id.map_or(0, |s| s.len() + 16));
        let _ = write!(&mut buf, r#"{{"id":{id},"method":"{method}","params":"#);
        serde_json::to_writer(&mut buf, params)
            .map_err(|e| BrowserError::Protocol(e.to_string()))?;
        if let Some(sid) = session_id {
            let _ = write!(&mut buf, r#","sessionId":"{sid}""#);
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

/// Events that are delivered for every response chunk but are not part of any
/// consumer here. A page with a few hundred subresources emits thousands of
/// them, and a fixed-capacity broadcast channel silently drops the oldest
/// events when the reader falls behind — including the navigation's own
/// `Network.responseReceived`. Dropping them at the transport keeps the events
/// the network and page monitors actually replay.
const UNUSED_EVENTS: &[&str] = &[
    "Network.dataReceived",
    "Network.requestWillBeSentExtraInfo",
    "Network.responseReceivedExtraInfo",
    "Network.webSocketFrameReceived",
    "Network.webSocketFrameSent",
    "Network.webSocketFrameError",
    "Network.eventSourceMessageReceived",
];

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
            while let Some(message) = reader.next().await {
                let Ok(Message::Text(text)) = message else {
                    continue;
                };
                if is_unused_event_text(&text) {
                    continue;
                }
                let Ok(frame) = serde_json::from_str::<IncomingFrame>(&text) else {
                    continue;
                };
                let Some(this) = weak.upgrade() else {
                    break;
                };
                if let Some(id) = frame.id {
                    trace(format_args!("recv id={id}"));
                    if let Some(sender) = this.pending.lock().await.remove(&id) {
                        let outcome = if let Some(error) = frame.error {
                            Err(BrowserError::Protocol(error.to_string()))
                        } else {
                            Ok(frame.result.unwrap_or_else(|| json!({})))
                        };
                        let _ = sender.send(outcome);
                    }
                } else if let Some(method) = frame.method {
                    if UNUSED_EVENTS.contains(&method.as_str()) {
                        continue;
                    }
                    let event = CdpEvent {
                        method,
                        session_id: frame.session_id,
                        params: frame.params.unwrap_or(Value::Null),
                    };
                    if trace_enabled()
                        && (event.method.starts_with("Page.")
                            || event.method.starts_with("Target."))
                    {
                        trace(format_args!("event {}", event.method));
                    }
                    let _ = this.events.send(event);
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
}
