use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FetchTier {
    Auto,
    Http,
    Browser,
    Headed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchRequest {
    pub url: String,
    #[serde(default = "default_method")]
    pub method: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: Option<Vec<u8>>,
    #[serde(default = "default_tier")]
    pub tier: FetchTier,
    /// Daemon-selected route for `auto` (D-049, #42). Never read from a client.
    #[serde(skip)]
    pub learned_route: bool,
    /// Speculatively hedge HTTP + Browser on re-probe (#93). Never read from a client.
    #[serde(skip)]
    pub hedge_browser: bool,
}

fn default_method() -> String {
    "GET".into()
}
fn default_tier() -> FetchTier {
    FetchTier::Auto
}

impl FetchRequest {
    pub fn get(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            method: default_method(),
            headers: BTreeMap::new(),
            body: None,
            tier: FetchTier::Auto,
            learned_route: false,
            hedge_browser: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PerformedAction {
    pub kind: String,
    pub target: String,
}

/// Non-secret metadata recorded when a fetch used an authenticated grant (#122).
/// Never carries cookie values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthMetadata {
    pub session: String,
    pub domain: String,
    pub cookies_sent: usize,
    #[serde(default)]
    pub refreshed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchResult {
    pub status: u16,
    pub final_url: String,
    pub headers: Vec<(String, String)>,
    #[serde(with = "body_base64")]
    pub body: Vec<u8>,
    pub tier: FetchTier,
    pub protocol: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<PerformedAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<AuthMetadata>,
}

/// `FetchResult::body` travels as a base64 string. As a JSON array of numbers
/// it took up to four bytes per body byte, so a PDF of about 5 MB no longer
/// fit in one IPC frame. Arrays written by an older daemon or kept in an older
/// response cache still load.
mod body_base64 {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use serde::de::{self, SeqAccess, Visitor};
    use serde::{Deserializer, Serializer};
    use std::cell::RefCell;

    const INITIAL_B64_SCRATCH: usize = 4096;
    const MAX_RETAINED_B64_SCRATCH: usize = 256 * 1024;

    thread_local! {
        static B64_SCRATCH: RefCell<String> = RefCell::new(String::with_capacity(INITIAL_B64_SCRATCH));
    }

    pub fn serialize<S: Serializer>(body: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        if body.is_empty() {
            return serializer.serialize_str("");
        }
        B64_SCRATCH.with(|cell| {
            if let Ok(mut scratch) = cell.try_borrow_mut() {
                scratch.clear();
                STANDARD.encode_string(body, &mut scratch);
                let result = serializer.serialize_str(&scratch);
                if scratch.capacity() > MAX_RETAINED_B64_SCRATCH {
                    *scratch = String::with_capacity(INITIAL_B64_SCRATCH);
                }
                result
            } else {
                serializer.serialize_str(&STANDARD.encode(body))
            }
        })
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        deserializer.deserialize_any(BodyVisitor)
    }

    struct BodyVisitor;

    impl<'de> Visitor<'de> for BodyVisitor {
        type Value = Vec<u8>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a base64 string or an array of bytes")
        }

        fn visit_str<E: de::Error>(self, value: &str) -> Result<Vec<u8>, E> {
            STANDARD.decode(value).map_err(E::custom)
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<u8>, A::Error> {
            let mut body = Vec::new();
            while let Some(byte) = seq.next_element()? {
                body.push(byte);
            }
            Ok(body)
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitBreakInfo {
    pub enabled: bool,
    pub profile: Option<String>,
}

/// Atomic telemetry snapshot for the daemon's warm browser-context pool
/// (De-Obscura Pillar B). Absent from older daemons, where all fields default
/// to zero.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WarmPoolStatus {
    #[serde(default)]
    pub warm_hits: u64,
    #[serde(default)]
    pub cold_spawns: u64,
    #[serde(default)]
    pub evictions: u64,
    #[serde(default)]
    pub memory_evictions: u64,
    #[serde(default)]
    pub active_slots: u64,
    #[serde(default)]
    pub idle_slots: u64,
    #[serde(default)]
    pub avg_acquire_us: u64,
    /// Estimated RSS (MiB) of currently checked-out slots across all backends.
    #[serde(default)]
    pub active_estimated_rss_mib: u64,
    /// Estimated RSS (MiB) of idle warm slots retained across all backends.
    #[serde(default)]
    pub idle_estimated_rss_mib: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub pid: u32,
    pub address: String,
    pub requests: u64,
    pub upstream_requests: u64,
    pub coalesced_requests: u64,
    pub cache_entries: usize,
    pub learned_sites: usize,
    /// The daemon fetches only public destinations (D-042). Absent from an
    /// older daemon's answer, which is read as `false`.
    #[serde(default)]
    pub public_only: bool,
    /// LimitBreak mode and selected profile (D-060). Absent from an older
    /// daemon's answer, which is read as disabled.
    #[serde(default)]
    pub limitbreak: LimitBreakInfo,
    /// Number of idle browsers closed to reclaim memory (#109).
    #[serde(default)]
    pub browsers_closed_idle: u64,
    /// Number of requests that had to relaunch a browser after an idle close (#109).
    #[serde(default)]
    pub browser_idle_relaunches: u64,
    /// Number of failed `fetch` requests (#154).
    #[serde(default)]
    pub fetch_errors: u64,
    /// Number of HTTP session requests (`session_make_request`, `make_request`) (#154).
    #[serde(default)]
    pub session_http: u64,
    /// Number of failed HTTP session requests (#154).
    #[serde(default)]
    pub session_http_errors: u64,
    /// Number of browser session requests (`browser_fetch`, `browser_fetch_once`) (#154).
    #[serde(default)]
    pub session_browser: u64,
    /// Number of failed browser session requests (#154).
    #[serde(default)]
    pub session_browser_errors: u64,
    /// Warm browser context pool telemetry (De-Obscura Pillar B). Absent from
    /// an older daemon's answer, which is read as all zeroes.
    #[serde(default)]
    pub warm_pool: WarmPoolStatus,
}

/// Sanitized metadata for one completed upstream daemon fetch.
/// Request and response headers, body, credentials and query strings are not recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkRecord {
    pub url: String,
    pub method: String,
    pub status: u16,
    pub tier: FetchTier,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum DaemonRequest {
    Status,
    Stop,
    Fetch {
        request: FetchRequest,
    },
    NetworkSearch {
        url_contains: String,
        limit: usize,
    },
    /// Call one of the MCP tools on the daemon-hosted executor (browser
    /// and HTTP sessions live in the daemon process across CLI calls).
    Tool {
        name: String,
        arguments: serde_json::Map<String, serde_json::Value>,
    },
    /// Ask the daemon to release any open browser handles for an auth profile
    /// before interactive `auth login` / `auth add` (#122 M2).
    AuthRelease {
        session: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum DaemonResponse {
    Status(Status),
    Stopping,
    Fetch(FetchResult),
    NetworkSearch(Vec<NetworkRecord>),
    /// The MCP `CallToolResult` serialized as JSON.
    Tool(serde_json::Value),
    AuthReleased {
        session: String,
        released: bool,
    },
    Error(DaemonError),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonError {
    pub kind: String,
    pub message: String,
    pub hint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
}

impl DaemonError {
    pub fn new(kind: &str, message: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
            hint: String::new(),
            status: None,
        }
    }
}

impl std::fmt::Display for DaemonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)
    }
}
impl std::error::Error for DaemonError {}

/// Serialize `value` as a single newline-delimited JSON IPC frame into a
/// reusable `buf`, enforcing `max_len` (excluding the trailing `\n`).
pub fn encode_ipc_frame_into<T: Serialize>(
    value: &T,
    buf: &mut Vec<u8>,
    max_len: usize,
) -> Result<(), DaemonError> {
    buf.clear();
    serde_json::to_writer(&mut *buf, value).map_err(|e| DaemonError::new("io", e.to_string()))?;
    if buf.len() > max_len {
        return Err(DaemonError::new(
            "size",
            format!("IPC frame exceeds {}MiB", max_len / (1024 * 1024)),
        ));
    }
    buf.push(b'\n');
    Ok(())
}

/// Deserialize a single newline-delimited JSON IPC frame from `frame`
/// (with or without a trailing `\n` / `\r\n`) without copying into an
/// intermediate `String` or `Vec<u8>`.
#[inline]
pub fn decode_ipc_frame<'a, T: Deserialize<'a>>(frame: &'a [u8]) -> Result<T, DaemonError> {
    let trimmed = frame.strip_suffix(b"\n").unwrap_or(frame);
    let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
    serde_json::from_slice(trimmed).map_err(|e| DaemonError::new("parse", e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fetch_result(body: Vec<u8>) -> FetchResult {
        FetchResult {
            status: 200,
            final_url: "https://example.com/a.pdf".into(),
            headers: vec![("content-type".into(), "application/pdf".into())],
            body,
            tier: FetchTier::Http,
            protocol: None,
            actions: Vec::new(),
            auth: None,
        }
    }

    #[test]
    fn fetch_body_travels_as_base64_and_legacy_arrays_still_load() {
        let body: Vec<u8> = (0..=255u8).cycle().take(3000).collect();
        let encoded = serde_json::to_vec(&fetch_result(body.clone())).unwrap();
        assert!(
            encoded.len() < body.len() * 4 / 3 + 400,
            "{}",
            encoded.len()
        );
        let decoded: FetchResult = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded.body, body);

        let mut legacy = serde_json::to_value(fetch_result(Vec::new())).unwrap();
        legacy["body"] = serde_json::json!([37, 80, 68, 70]);
        let decoded: FetchResult = serde_json::from_value(legacy).unwrap();
        assert_eq!(decoded.body, b"%PDF");
    }

    #[test]
    fn source_status_preserves_legacy_error_wire() {
        let legacy = r#"{"kind":"empty","message":"empty body","hint":"inspect"}"#;
        let mut error: DaemonError = serde_json::from_str(legacy).unwrap();
        assert_eq!(error.status, None);
        assert!(serde_json::to_value(&error)
            .unwrap()
            .get("status")
            .is_none());
        error.status = Some(204);
        let encoded = serde_json::to_vec(&error).unwrap();
        let decoded: DaemonError = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded.status, Some(204));
        assert_eq!(decoded.kind, "empty");
    }

    #[test]
    fn legacy_status_defaults_route_and_error_counters_to_zero() {
        let legacy = r#"{
            "pid": 42,
            "address": "127.0.0.1:9999",
            "requests": 3,
            "upstream_requests": 2,
            "coalesced_requests": 1,
            "cache_entries": 1,
            "learned_sites": 1
        }"#;
        let status: Status = serde_json::from_str(legacy).unwrap();
        assert_eq!(status.requests, 3);
        assert_eq!(status.upstream_requests, 2);
        assert_eq!(status.coalesced_requests, 1);
        assert_eq!(status.fetch_errors, 0);
        assert_eq!(status.session_http, 0);
        assert_eq!(status.session_http_errors, 0);
        assert_eq!(status.session_browser, 0);
        assert_eq!(status.session_browser_errors, 0);
        assert_eq!(status.warm_pool, WarmPoolStatus::default());
    }
}
