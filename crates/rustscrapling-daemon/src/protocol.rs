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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchResult {
    pub status: u16,
    pub final_url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub tier: FetchTier,
    pub protocol: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<PerformedAction>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitBreakInfo {
    pub enabled: bool,
    pub profile: Option<String>,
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
    /// Call one of the 16 MCP tools on the daemon-hosted executor (browser
    /// and HTTP sessions live in the daemon process across CLI calls).
    Tool {
        name: String,
        arguments: serde_json::Map<String, serde_json::Value>,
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

#[cfg(test)]
mod tests {
    use super::*;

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
    }
}
