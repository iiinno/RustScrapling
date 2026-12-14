//! Network recording for a browser page: the bounded response/request history
//! and the credential redaction that guards everything it publishes (D-035).
//!
//! Extracted from `lib.rs` as a pure move: no body, constant or doc comment
//! changed. Everything here is reached from the crate root through the
//! `pub use`/`pub(crate) use` block in `lib.rs`.

use crate::CdpEvent;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

/// Classification of an in-flight request for solved-page stillness tracking.
/// Data requests and scripts hold stillness while in flight and reset the quiet
/// clock on non-empty completion; stylesheets hold stillness only while in
/// flight so static assets finishing after parse never stretch the quiet window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InFlightResource {
    Data { empty: bool },
    Script { empty: bool, blocking: bool },
    Stylesheet,
}

pub(crate) fn classify_request_type(kind: Option<&str>) -> Option<InFlightResource> {
    match kind {
        None | Some("Document" | "XHR" | "Fetch" | "EventSource") => {
            Some(InFlightResource::Data { empty: false })
        }
        Some("Script") => Some(InFlightResource::Script {
            empty: false,
            blocking: false,
        }),
        Some("Stylesheet") => Some(InFlightResource::Stylesheet),
        _ => None,
    }
}

pub(crate) fn is_empty_response(params: &Value) -> bool {
    let status = params.pointer("/response/status").and_then(Value::as_u64);
    if matches!(status, Some(204 | 205 | 304)) {
        return true;
    }
    params
        .pointer("/response/headers")
        .and_then(Value::as_object)
        .and_then(|headers| {
            headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, v)| v.as_str())
        })
        .is_some_and(|len| len.trim() == "0")
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct NetworkRecord {
    /// Redacted URL: userinfo, query and fragment are removed (D-035).
    pub url: String,
    /// HTTP method from `Network.requestWillBeSent`, when observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    pub status: Option<u16>,
    pub resource_type: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub failed: Option<String>,
    /// Request-side headers from `Network.requestWillBeSent`. Upstream
    /// `request.all_headers()` is complete; this keeps only names that never
    /// carry a credential (`sanitized_request_headers`), so every record here
    /// is partial and the MCP part reports that.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub request_headers: BTreeMap<String, String>,
    /// Text request body (`request.postData`), credential-redacted and bounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_body: Option<String>,
    /// Raw URL kept only for `url_pattern` matching. Never serialized, never
    /// printed: `NetworkRecord::filter_url` is the only reader.
    #[serde(skip)]
    filter_url: Option<FilterOnlyUrl>,

    /// CDP request identifier, scoped to this page's session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    /// Small textual XHR/Fetch response, with sensitive JSON fields redacted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
}

impl NetworkRecord {
    /// A record with only its published URL set, for callers that rebuild a
    /// history without a CDP session (tests, replay fixtures). The filter-only
    /// raw URL stays unset, so `url_pattern` matches the redacted URL.
    pub fn from_url(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            ..Self::default()
        }
    }

    /// The URL upstream matches `url_pattern` against: `NetworkRecorder.search`
    /// runs the caller's regex over the raw `record.url`, which still carries
    /// the query string. Rust's public `url` is redacted (D-035), so filtering
    /// has to use the raw value and nothing else may.
    pub fn filter_url(&self) -> &str {
        self.filter_url
            .as_ref()
            .map_or(self.url.as_str(), |raw| raw.0.as_str())
    }
}

/// Raw request URL, kept for `url_pattern` matching only. `Debug` and the
/// serde representation never contain the value.
#[derive(Clone, PartialEq, Eq)]
struct FilterOnlyUrl(String);

impl std::fmt::Debug for FilterOnlyUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

/// Upstream `max_recorded_requests` default (`_browsers/_validators.py`).
/// `record_requests` is the on/off switch and is not a separate limit here:
/// `capture_network`/`open_page(true)` plays that part.
pub const UPSTREAM_MAX_RECORDED_REQUESTS: usize = 1000;
/// Upstream `MAX_BODY_BYTES` (`_browsers/_network.py`): one response body.
pub const UPSTREAM_MAX_BODY_BYTES: usize = 1024 * 1024;
/// Upstream `MAX_TOTAL_BODY_BYTES` (`_browsers/_network.py`): all bodies.
pub const UPSTREAM_MAX_TOTAL_BODY_BYTES: usize = 20 * 1024 * 1024;
pub(crate) const MAX_NETWORK_BODY_BYTES: usize = UPSTREAM_MAX_BODY_BYTES;
pub(crate) const MAX_NETWORK_TOTAL_BODY_BYTES: usize = UPSTREAM_MAX_TOTAL_BODY_BYTES;
/// Document responses kept outside the bounded ring, so a burst of
/// sub-resource events (Obscura reports them all at once after load) cannot
/// evict the navigation's own status and headers.
pub(crate) const MAX_DOCUMENT_RECORDS: usize = 16;
/// Maximum uncaught JS exceptions kept per navigation (`Runtime.exceptionThrown`).
pub(crate) const MAX_JS_EXCEPTIONS: usize = 16;

pub(crate) struct NetworkCapture {
    pub(crate) records: VecDeque<NetworkRecord>,
    /// Monotonic index of `records[0]`, allowing O(1) lookup from `record_index`.
    pub(crate) record_base: usize,
    /// Maps `request_id` -> absolute index in `records` (`idx - record_base`).
    pub(crate) record_index: HashMap<String, usize>,
    /// Running total of `record.request_body` bytes across `records`.
    pub(crate) recorded_req_body_bytes: usize,
    /// Running total of `record.body` bytes across `records`.
    pub(crate) recorded_resp_body_bytes: usize,
    /// Ring capacity, upstream `max_recorded_requests`.
    pub(crate) max_records: usize,
    /// Document responses, oldest first. Cleared at the start of every
    /// navigation like `records`, but never evicted by sub-resource traffic.
    pub(crate) documents: VecDeque<NetworkRecord>,
    /// Redacted URL of the navigation in progress. Chrome normally types the
    /// top-level response as "Document"; when it arrives under another type
    /// (some service-worker/early-hints navigations), matching the URL keeps
    /// the status for the caller.
    pub(crate) navigation_url: Option<String>,
    /// Request-side data by CDP request id, bounded like the record list.
    pub(crate) requests: HashMap<String, RecordedRequest>,
    /// FIFO eviction queue `(request_id, seq)` for `requests`.
    pub(crate) request_order: VecDeque<(String, u64)>,
    pub(crate) request_seq: u64,
    /// Bytes held by `requests` bodies, capped by `MAX_NETWORK_TOTAL_BODY_BYTES`.
    pub(crate) request_bytes: usize,
    /// Requests CDP flagged `hasPostData` without sending the body. Their body
    /// is fetched with `Network.getRequestPostData` on the next refresh.
    pub(crate) pending_request_bodies: VecDeque<String>,
    pub(crate) pending_request_bodies_set: HashSet<String>,
    pub(crate) finished: HashSet<String>,
    pub(crate) sensitive: HashSet<String>,
    pub(crate) ready: VecDeque<String>,
    pub(crate) ready_set: HashSet<String>,
    /// Currently in-flight tracked requests (data, script, stylesheet) so
    /// post-solve stillness knows about requests that started before
    /// `DOMContentLoaded`.
    pub(crate) in_flight: HashMap<String, InFlightResource>,
    /// Uncaught JS exceptions observed via `Runtime.exceptionThrown` during
    /// this navigation (passively captured without sending `Runtime.enable`).
    pub(crate) js_exceptions: Vec<String>,
}

/// Request-side data from `Network.requestWillBeSent`.
pub(crate) struct RecordedRequest {
    seq: u64,
    method: Option<String>,
    headers: BTreeMap<String, String>,
    body: Option<String>,
}

impl Default for NetworkCapture {
    fn default() -> Self {
        Self {
            records: VecDeque::new(),
            record_base: 0,
            record_index: HashMap::new(),
            recorded_req_body_bytes: 0,
            recorded_resp_body_bytes: 0,
            max_records: UPSTREAM_MAX_RECORDED_REQUESTS,
            documents: VecDeque::new(),
            navigation_url: None,
            requests: HashMap::new(),
            request_order: VecDeque::new(),
            request_seq: 0,
            request_bytes: 0,
            pending_request_bodies: VecDeque::new(),
            pending_request_bodies_set: HashSet::new(),
            finished: HashSet::new(),
            sensitive: HashSet::new(),
            ready: VecDeque::new(),
            ready_set: HashSet::new(),
            in_flight: HashMap::new(),
            js_exceptions: Vec::new(),
        }
    }
}

impl NetworkCapture {
    fn push_record(&mut self, record: NetworkRecord) {
        if let Some(body) = &record.request_body {
            self.recorded_req_body_bytes = self.recorded_req_body_bytes.saturating_add(body.len());
        }
        if let Some(body) = &record.body {
            self.recorded_resp_body_bytes =
                self.recorded_resp_body_bytes.saturating_add(body.len());
        }
        let abs_idx = self.record_base + self.records.len();
        if let Some(id) = &record.request_id {
            self.record_index.insert(id.clone(), abs_idx);
        }
        self.records.push_back(record);
    }

    fn record_by_id(&self, id: &str) -> Option<&NetworkRecord> {
        let &abs_idx = self.record_index.get(id)?;
        let rel = abs_idx.checked_sub(self.record_base)?;
        self.records.get(rel)
    }

    fn record_by_id_mut(&mut self, id: &str) -> Option<&mut NetworkRecord> {
        let &abs_idx = self.record_index.get(id)?;
        let rel = abs_idx.checked_sub(self.record_base)?;
        self.records.get_mut(rel)
    }

    fn remove_record_by_id(&mut self, id: &str) {
        let Some(abs_idx) = self.record_index.remove(id) else {
            return;
        };
        let Some(rel) = abs_idx.checked_sub(self.record_base) else {
            return;
        };
        if let Some(removed) = self.records.remove(rel) {
            if let Some(body) = &removed.request_body {
                self.recorded_req_body_bytes =
                    self.recorded_req_body_bytes.saturating_sub(body.len());
            }
            if let Some(body) = &removed.body {
                self.recorded_resp_body_bytes =
                    self.recorded_resp_body_bytes.saturating_sub(body.len());
            }
            // Only indices strictly after `abs_idx` shifted down by 1.
            for idx in self.record_index.values_mut() {
                if *idx > abs_idx {
                    *idx -= 1;
                }
            }
        }
    }

    fn remove_from_ready(&mut self, id: &str) {
        if self.ready_set.remove(id) {
            self.ready.retain(|ready| ready != id);
        }
    }

    /// Drop the oldest response and the per-request state only it owned.
    pub(crate) fn evict_oldest(&mut self) {
        if let Some(evicted) = self.records.pop_front() {
            self.record_base += 1;
            if let Some(body) = &evicted.request_body {
                self.recorded_req_body_bytes =
                    self.recorded_req_body_bytes.saturating_sub(body.len());
            }
            if let Some(body) = &evicted.body {
                self.recorded_resp_body_bytes =
                    self.recorded_resp_body_bytes.saturating_sub(body.len());
            }
            if let Some(old) = evicted.request_id {
                self.record_index.remove(&old);
                self.finished.remove(&old);
                self.sensitive.remove(&old);
                self.remove_from_ready(&old);
            }
        }
    }

    pub(crate) fn clear(&mut self) {
        self.records.clear();
        self.record_base = 0;
        self.record_index.clear();
        self.recorded_req_body_bytes = 0;
        self.recorded_resp_body_bytes = 0;
        self.documents.clear();
        self.navigation_url = None;
        self.requests.clear();
        self.request_order.clear();
        self.request_seq = 0;
        self.request_bytes = 0;
        self.pending_request_bodies.clear();
        self.pending_request_bodies_set.clear();
        self.finished.clear();
        self.sensitive.clear();
        self.ready.clear();
        self.ready_set.clear();
        self.in_flight.clear();
        self.js_exceptions.clear();
    }

    pub(crate) fn observe(&mut self, event: &CdpEvent) {
        if event.method == "Runtime.exceptionThrown" {
            if self.js_exceptions.len() < MAX_JS_EXCEPTIONS {
                if let Some(snippet) = extract_js_exception(&event.params) {
                    self.js_exceptions.push(snippet);
                }
            }
            return;
        }
        let id = event
            .params
            .get("requestId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && id.len() <= 128);
        match event.method.as_str() {
            "Network.requestWillBeSent" => {
                // A redirect names the next navigation URL before its
                // response arrives.
                if event.params.get("redirectResponse").is_some() {
                    if let Some(url) = event.params.pointer("/request/url").and_then(Value::as_str)
                    {
                        self.navigation_url = Some(redact_network_url(url));
                    }
                }
                let Some(id) = id else { return };
                let kind = event.params.get("type").and_then(Value::as_str);
                if let Some(resource) = classify_request_type(kind) {
                    self.in_flight.insert(id.to_owned(), resource);
                }
                self.record_request(id, event.params.get("request"));
            }
            "Page.frameNavigated" => {
                if event.params.pointer("/frame/parentId").is_none() {
                    // Requests belonging to the replaced document cannot affect
                    // the new document's stillness once it commits.
                    self.in_flight.clear();
                    if let Some(url) = event
                        .params
                        .pointer("/frame/url")
                        .and_then(Value::as_str)
                        .filter(|url| *url != "about:blank")
                    {
                        self.navigation_url = Some(redact_network_url(url));
                    }
                }
            }
            "Network.responseReceived" => {
                if let Some(id) = id {
                    let empty = is_empty_response(&event.params);
                    if let Some(slot) = self.in_flight.get_mut(id) {
                        match slot {
                            InFlightResource::Data { empty: flag }
                            | InFlightResource::Script { empty: flag, .. } => *flag = empty,
                            InFlightResource::Stylesheet => {}
                        }
                    }
                    self.remove_record_by_id(id);
                    self.finished.remove(id);
                    self.sensitive.remove(id);
                    self.remove_from_ready(id);
                }
                if let Some(id) = id {
                    if event
                        .params
                        .pointer("/response/headers")
                        .and_then(Value::as_object)
                        .is_some_and(|headers| {
                            headers.keys().any(|name| {
                                [
                                    "set-cookie",
                                    "www-authenticate",
                                    "proxy-authenticate",
                                    "authorization",
                                    "proxy-authorization",
                                    "cookie",
                                ]
                                .iter()
                                .any(|sensitive| name.eq_ignore_ascii_case(sensitive))
                            })
                        })
                    {
                        self.sensitive.insert(id.to_owned());
                    }
                }
                while self.records.len() >= self.max_records.max(1) {
                    self.evict_oldest();
                }
                let mut record = record_network(event);
                if let Some(id) = id {
                    self.attach_request(id, &mut record);
                }
                let navigation_response = record.resource_type.as_deref() == Some("Document")
                    || self
                        .navigation_url
                        .as_deref()
                        .is_some_and(|url| record.url == url);
                if navigation_response {
                    if self.documents.len() == MAX_DOCUMENT_RECORDS {
                        self.documents.pop_front();
                    }
                    let mut document = record.clone();
                    // The caller's status lookup selects Document records; this
                    // is the navigation's own response whatever type CDP used.
                    document.resource_type = Some("Document".into());
                    self.documents.push_back(document);
                }
                self.push_record(record);
            }
            "Network.loadingFinished" => {
                let Some(id) = id else {
                    return;
                };
                self.in_flight.remove(id);
                let Some(record) = self.record_by_id(id) else {
                    return;
                };
                let eligible = eligible_api_body(record);
                self.finished.insert(id.to_owned());
                if event
                    .params
                    .get("encodedDataLength")
                    .and_then(Value::as_f64)
                    .is_some_and(|len| !len.is_finite() || len > MAX_NETWORK_BODY_BYTES as f64)
                {
                    return;
                }
                if eligible && !self.sensitive.contains(id) && self.ready_set.insert(id.to_owned())
                {
                    self.ready.push_back(id.to_owned());
                }
            }
            "Network.loadingFailed" => {
                if let Some(id) = id {
                    self.in_flight.remove(id);
                    self.finished.insert(id.to_owned());
                    self.remove_from_ready(id);
                    if let Some(record) = self.record_by_id_mut(id) {
                        record.failed = event
                            .params
                            .get("errorText")
                            .and_then(Value::as_str)
                            .map(safe_network_error);
                        return;
                    }
                }
                while self.records.len() >= self.max_records.max(1) {
                    self.evict_oldest();
                }
                let mut record = record_network(event);
                if let Some(id) = id {
                    self.attach_request(id, &mut record);
                }
                self.push_record(record);
            }
            _ => {}
        }
    }

    /// Store the request side of `Network.requestWillBeSent`: method, the
    /// allow-listed and redacted headers, and the text body when CDP sent it.
    fn record_request(&mut self, id: &str, request: Option<&Value>) {
        let request = request.filter(|request| request.is_object());
        let method = request
            .and_then(|request| request.get("method"))
            .and_then(Value::as_str)
            .filter(|method| method.len() <= 32)
            .map(str::to_owned);
        let raw_headers = request.and_then(|request| request.get("headers"));
        let content_type = request_content_type(raw_headers);
        let body = request
            .and_then(|request| request.get("postData"))
            .and_then(Value::as_str)
            .filter(|post| !post.is_empty())
            .and_then(|post| sanitized_request_body(post, content_type));
        // Upstream's `request.post_data_buffer` always carries the body;
        // Chrome omits it for streams and large uploads, so the refresh loop
        // asks for it separately (`Network.getRequestPostData`).
        if body.is_none()
            && content_type.is_some_and(is_text_content_type)
            && request
                .and_then(|request| request.get("hasPostData"))
                .and_then(Value::as_bool)
                == Some(true)
            && self.pending_request_bodies.len() < self.max_records.max(1) * 4
            && self.pending_request_bodies_set.insert(id.to_owned())
        {
            self.pending_request_bodies.push_back(id.to_owned());
        }
        let bytes = body.as_ref().map_or(0, |body| body.len());
        self.request_seq = self.request_seq.wrapping_add(1);
        let seq = self.request_seq;
        let recorded = RecordedRequest {
            seq,
            method,
            headers: sanitized_request_headers(raw_headers),
            body,
        };
        if let Some(prev) = self.requests.insert(id.to_owned(), recorded) {
            self.request_bytes = self
                .request_bytes
                .saturating_sub(prev.body.map_or(0, |body| body.len()));
        }
        self.request_order.push_back((id.to_owned(), seq));
        self.request_bytes = self.request_bytes.saturating_add(bytes);
        self.trim_requests();
    }

    /// Drop the oldest request-side entries past the count cap or the total
    /// body budget, so a POST flood cannot grow this ring without bound.
    fn trim_requests(&mut self) {
        let cap = self.max_records.max(1) * 4;
        while self.requests.len() > cap || self.request_bytes > MAX_NETWORK_TOTAL_BODY_BYTES {
            let Some((old_id, old_seq)) = self.request_order.pop_front() else {
                break;
            };
            if self
                .requests
                .get(&old_id)
                .is_some_and(|entry| entry.seq == old_seq)
            {
                if let Some(dropped) = self.requests.remove(&old_id) {
                    self.request_bytes = self
                        .request_bytes
                        .saturating_sub(dropped.body.map_or(0, |body| body.len()));
                }
            }
        }
    }

    /// Copy the request side of `id` onto the record its response produced.
    fn attach_request(&mut self, id: &str, record: &mut NetworkRecord) {
        let Some(entry) = self.requests.get_mut(id) else {
            return;
        };
        record.method = entry.method.clone();
        record.request_headers = entry.headers.clone();
        // Take the body so the ring and the record never hold two copies.
        let body = entry.body.take();
        let Some(body) = body else {
            return;
        };
        self.request_bytes = self.request_bytes.saturating_sub(body.len());
        if self.recorded_req_body_bytes.saturating_add(body.len()) > MAX_NETWORK_TOTAL_BODY_BYTES {
            return;
        }
        record.request_body = Some(body);
    }

    #[cfg(test)]
    pub(crate) fn recorded_request_body_bytes(&self) -> usize {
        self.recorded_req_body_bytes
    }

    pub(crate) fn take_pending_request_bodies(&mut self) -> Vec<String> {
        self.pending_request_bodies_set.clear();
        self.pending_request_bodies.drain(..).collect()
    }

    /// The request's own `Content-Type`, needed to decide whether a body
    /// fetched after the fact can be shown as text.
    pub(crate) fn request_content_type(&self, id: &str) -> Option<String> {
        self.requests.get(id).and_then(|entry| {
            entry
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
                .map(|(_, value)| value.clone())
        })
    }

    /// Attach a body fetched with `Network.getRequestPostData` to the ring and
    /// to the record the response already produced.
    pub(crate) fn store_request_body(&mut self, id: &str, body: String) {
        let fits =
            self.recorded_req_body_bytes.saturating_add(body.len()) <= MAX_NETWORK_TOTAL_BODY_BYTES;
        let stored = self
            .requests
            .get_mut(id)
            .filter(|entry| entry.body.is_none())
            .map(|entry| {
                entry.body = Some(body.clone());
                body.len()
            });
        if let Some(bytes) = stored {
            self.request_bytes = self.request_bytes.saturating_add(bytes);
            self.trim_requests();
        }
        if !fits {
            return;
        }
        if let Some(record) = self.record_by_id_mut(id) {
            if record.request_body.is_none() {
                let len = body.len();
                record.request_body = Some(body);
                self.recorded_req_body_bytes = self.recorded_req_body_bytes.saturating_add(len);
            }
        }
    }

    pub(crate) fn awaiting_api_completion(&self) -> bool {
        self.records.iter().any(|record| {
            eligible_api_body(record)
                && record
                    .request_id
                    .as_ref()
                    .is_some_and(|id| !self.finished.contains(id) && !self.sensitive.contains(id))
        })
    }

    pub(crate) fn take_ready(&mut self) -> Vec<String> {
        self.ready_set.clear();
        self.ready.drain(..).collect()
    }

    pub(crate) fn store_body(&mut self, id: &str, body: String) {
        if self.sensitive.contains(id) {
            return;
        }
        if body.len() > MAX_NETWORK_BODY_BYTES
            || self.recorded_resp_body_bytes.saturating_add(body.len())
                > MAX_NETWORK_TOTAL_BODY_BYTES
        {
            return;
        }
        if let Some(record) = self.record_by_id_mut(id) {
            if record.failed.is_none() {
                let old_len = record.body.as_ref().map_or(0, String::len);
                let new_len = body.len();
                record.body = Some(body);
                self.recorded_resp_body_bytes = self
                    .recorded_resp_body_bytes
                    .saturating_sub(old_len)
                    .saturating_add(new_len);
            }
        }
    }
}

pub(crate) fn record_network(event: &CdpEvent) -> NetworkRecord {
    let response = event.params.get("response").unwrap_or(&Value::Null);
    let request = event.params.get("request").unwrap_or(&Value::Null);
    let raw_url = response
        .get("url")
        .or_else(|| request.get("url"))
        .and_then(Value::as_str);
    let (url, filter_url) = raw_url
        .map(redact_and_filter_network_url)
        .unwrap_or_else(|| (String::new(), None));
    let status = response
        .get("status")
        .and_then(Value::as_f64)
        .filter(|v| (100.0..=599.0).contains(v))
        .map(|v| v as u16);
    let headers = response
        .get("headers")
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(key, value)| {
                    // Never store Set-Cookie, Authorization, proxy auth or
                    // arbitrary application headers with credential values.
                    // Keep non-credential WAF diagnostic headers so mid-response
                    // drops during a challenge can still be classified (#149).
                    let is_allowed = [
                        "content-type",
                        "content-length",
                        "server",
                        "cf-mitigated",
                        "cf-ray",
                        "x-datadome",
                        "x-dd-b",
                        "x-dd-type",
                        "x-amzn-waf-action",
                        "x-iinfo",
                        "x-cdn",
                    ]
                    .iter()
                    .any(|allowed| key.eq_ignore_ascii_case(allowed))
                        || starts_with_ascii_ignore_case(key, "x-akamai-")
                        || starts_with_ascii_ignore_case(key, "x-px-");
                    if !is_allowed {
                        return None;
                    }
                    let value = value.as_str().filter(|value| value.len() <= 256)?;
                    Some((key.clone(), value.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default();
    NetworkRecord {
        method: None,
        url,
        status,
        headers,
        request_headers: BTreeMap::new(),
        request_body: None,
        filter_url,
        resource_type: event
            .params
            .get("type")
            .and_then(Value::as_str)
            .filter(|kind| kind.len() <= 32)
            .map(str::to_owned),
        failed: event
            .params
            .get("errorText")
            .and_then(Value::as_str)
            .map(safe_network_error),
        request_id: event
            .params
            .get("requestId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && id.len() <= 128)
            .map(str::to_owned),
        mime_type: response
            .get("mimeType")
            .and_then(Value::as_str)
            .filter(|kind| kind.len() <= 128)
            .map(str::to_owned),
        body: None,
    }
}

/// Request header names that never carry a credential. Upstream returns
/// `request.all_headers()` in full; every name outside this list is dropped
/// instead of shown, because an unknown name (`X-Api-Key`) can carry one.
const RECORDED_REQUEST_HEADERS: &[&str] = &[
    "accept",
    "accept-encoding",
    "accept-language",
    "cache-control",
    "connection",
    "content-length",
    "content-type",
    "dnt",
    "origin",
    "pragma",
    "priority",
    "referer",
    "upgrade-insecure-requests",
    "user-agent",
    "x-requested-with",
];

/// Request-side headers, allow-listed by name and redacted by value.
/// `Referer` goes through the same redaction as a recorded URL, since it can
/// carry a query string with a token in it.
pub(crate) fn contains_ascii_ignore_case(haystack: &[u8], needle: &[u8]) -> bool {
    let Some((&first, rest)) = needle.split_first() else {
        return true;
    };
    if needle.len() > haystack.len() {
        return false;
    }
    let first_lower = first.to_ascii_lowercase();
    let limit = haystack.len() - needle.len();
    for i in 0..=limit {
        if haystack[i].to_ascii_lowercase() == first_lower
            && haystack[i + 1..i + needle.len()].eq_ignore_ascii_case(rest)
        {
            return true;
        }
    }
    false
}

pub(crate) fn starts_with_ascii_ignore_case(s: &str, prefix: &str) -> bool {
    s.as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
}

pub(crate) fn ends_with_ascii_ignore_case(s: &str, suffix: &str) -> bool {
    let bytes = s.as_bytes();
    let suffix = suffix.as_bytes();
    bytes.len() >= suffix.len() && bytes[bytes.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}

pub(crate) fn sanitized_request_headers(headers: Option<&Value>) -> BTreeMap<String, String> {
    let Some(headers) = headers.and_then(Value::as_object) else {
        return BTreeMap::new();
    };
    headers
        .iter()
        .filter_map(|(name, value)| {
            let allowed = RECORDED_REQUEST_HEADERS
                .iter()
                .any(|allowed| name.eq_ignore_ascii_case(allowed))
                || starts_with_ascii_ignore_case(name, "sec-ch-ua")
                || starts_with_ascii_ignore_case(name, "sec-fetch-")
                || name.eq_ignore_ascii_case("sec-gpc");
            if !allowed {
                return None;
            }
            let value = value.as_str().filter(|value| value.len() <= 256)?;
            let value = if name.eq_ignore_ascii_case("referer") {
                redact_network_url(value)
            } else if credential_marker(value) {
                "[REDACTED]".to_owned()
            } else {
                value.to_owned()
            };
            Some((name.clone(), value))
        })
        .collect()
}

fn request_content_type(headers: Option<&Value>) -> Option<&str> {
    headers
        .and_then(Value::as_object)?
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .and_then(|(_, value)| value.as_str())
}

/// Values that look like a credential are never shown. The markers mirror the
/// ones the response-body scrubber treats as secrets.
fn credential_marker(text: &str) -> bool {
    const MARKERS: [&[u8]; 10] = [
        b"bearer ",
        b"basic ",
        b"authorization:",
        b"set-cookie",
        b"password",
        b"token=",
        b"api_key=",
        b"apikey=",
        b"secret=",
        b"session=",
    ];
    let bytes = text.as_bytes();
    MARKERS
        .iter()
        .any(|marker| contains_ascii_ignore_case(bytes, marker))
}

/// Upstream `ResponseFactory._text_content`: only bodies that can be shown as
/// text are recorded at all.
fn is_text_content_type(content_type: &str) -> bool {
    let value = content_type.split(';').next().unwrap_or("").trim();
    starts_with_ascii_ignore_case(value, "text/")
        || ends_with_ascii_ignore_case(value, "+json")
        || ends_with_ascii_ignore_case(value, "+xml")
        || [
            "application/json",
            "application/xml",
            "application/javascript",
            "application/x-javascript",
            "application/graphql",
            "application/x-www-form-urlencoded",
        ]
        .iter()
        .any(|allowed| value.eq_ignore_ascii_case(allowed))
}

/// Upstream keeps `request.post_data_buffer` as raw bytes. Rust stores text, so
/// the same rules as a captured response body apply: only text content types,
/// bounded size, credential fields redacted.
pub(crate) fn sanitized_request_body(raw: &str, content_type: Option<&str>) -> Option<String> {
    if raw.is_empty() || raw.len() > MAX_NETWORK_BODY_BYTES {
        return None;
    }
    let content_type = content_type?;
    if !is_text_content_type(content_type) {
        return None;
    }
    let body = if contains_ascii_ignore_case(content_type.as_bytes(), b"json") {
        let mut parsed: Value = serde_json::from_str(raw).ok()?;
        redact_json_values(&mut parsed);
        serde_json::to_string(&parsed).ok()?
    } else if starts_with_ascii_ignore_case(
        content_type.trim_start(),
        "application/x-www-form-urlencoded",
    ) {
        redacted_form_body(raw)
    } else if credential_marker(raw) {
        // Plain text cannot be field-redacted safely; drop it whole.
        return None;
    } else {
        raw.to_owned()
    };
    (body.len() <= MAX_NETWORK_BODY_BYTES).then_some(body)
}

/// Form fields are redacted by name and by value: a field whose name looks
/// like a credential, or whose value does, loses its value and nothing else.
fn redacted_form_body(raw: &str) -> String {
    let mut pairs = Vec::new();
    for pair in raw.split('&') {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        if is_sensitive_json_key(name) || credential_marker(value) {
            pairs.push(format!("{name}=[REDACTED]"));
        } else {
            pairs.push(pair.to_owned());
        }
    }
    pairs.join("&")
}

fn redact_and_filter_network_url(raw: &str) -> (String, Option<FilterOnlyUrl>) {
    let Ok(mut url) = url::Url::parse(raw) else {
        return ("[redacted]".into(), None);
    };
    if !matches!(url.scheme(), "http" | "https") {
        return (format!("{}:[redacted]", url.scheme()), None);
    }
    let filter = (raw.len() <= 2048).then(|| FilterOnlyUrl(raw.to_owned()));
    if !url.username().is_empty() {
        let _ = url.set_username("");
    }
    if url.password().is_some() {
        let _ = url.set_password(None);
    }
    if url.query().is_some() {
        url.set_query(None);
    }
    if url.fragment().is_some() {
        url.set_fragment(None);
    }
    const AUTH_SEGMENTS: [&[u8]; 8] = [
        b"/auth/",
        b"/oauth",
        b"/token",
        b"/login",
        b"/signin",
        b"/sign-in",
        b"/password",
        b"/session",
    ];
    let path_bytes = url.path().as_bytes();
    if AUTH_SEGMENTS
        .iter()
        .any(|segment| contains_ascii_ignore_case(path_bytes, segment))
    {
        url.set_path("/[redacted-auth-path]");
    }
    let value = url.as_str();
    let redacted = if value.len() > 2048 {
        "[redacted:long-url]".into()
    } else {
        value.to_owned()
    };
    (redacted, filter)
}

pub(crate) fn redact_network_url(raw: &str) -> String {
    let Ok(mut url) = url::Url::parse(raw) else {
        return "[redacted]".into();
    };
    if !matches!(url.scheme(), "http" | "https") {
        return format!("{}:[redacted]", url.scheme());
    }
    if !url.username().is_empty() {
        let _ = url.set_username("");
    }
    if url.password().is_some() {
        let _ = url.set_password(None);
    }
    if url.query().is_some() {
        url.set_query(None);
    }
    if url.fragment().is_some() {
        url.set_fragment(None);
    }
    const AUTH_SEGMENTS: [&[u8]; 8] = [
        b"/auth/",
        b"/oauth",
        b"/token",
        b"/login",
        b"/signin",
        b"/sign-in",
        b"/password",
        b"/session",
    ];
    let path_bytes = url.path().as_bytes();
    if AUTH_SEGMENTS
        .iter()
        .any(|segment| contains_ascii_ignore_case(path_bytes, segment))
    {
        url.set_path("/[redacted-auth-path]");
    }
    let value = url.as_str();
    if value.len() > 2048 {
        "[redacted:long-url]".into()
    } else {
        value.to_owned()
    }
}

fn safe_network_error(error: &str) -> String {
    if error.len() <= 128
        && error.starts_with("net::ERR_")
        && error
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b':' | b'_'))
    {
        error.to_owned()
    } else {
        "[redacted error]".into()
    }
}

fn eligible_api_body(record: &NetworkRecord) -> bool {
    if !matches!(record.resource_type.as_deref(), Some("XHR" | "Fetch"))
        || record.failed.is_some()
        || record.url.contains("redacted-auth-path")
    {
        return false;
    }
    let mime = record
        .mime_type
        .as_deref()
        .or_else(|| {
            record
                .headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("content-type"))
                .map(|(_, value)| value.as_str())
        })
        .unwrap_or("");
    if !(starts_with_ascii_ignore_case(mime, "application/json")
        || contains_ascii_ignore_case(mime.as_bytes(), b"+json")
        || starts_with_ascii_ignore_case(mime, "text/json")
        || starts_with_ascii_ignore_case(mime, "text/plain"))
    {
        return false;
    }
    !record.headers.iter().any(|(key, value)| {
        key.eq_ignore_ascii_case("content-length")
            && value
                .parse::<usize>()
                .is_ok_and(|len| len > MAX_NETWORK_BODY_BYTES)
    })
}

fn is_sensitive_json_key(key: &str) -> bool {
    const SENSITIVE: [&[u8]; 12] = [
        b"password",
        b"passwd",
        b"secret",
        b"token",
        b"apikey",
        b"accesskey",
        b"authorization",
        b"credential",
        b"cookie",
        b"session",
        b"privatekey",
        b"jwt",
    ];
    if key.len() <= 64 {
        let mut stack = [0u8; 64];
        let mut len = 0usize;
        for b in key.bytes() {
            if b.is_ascii_alphanumeric() {
                stack[len] = b.to_ascii_lowercase();
                len += 1;
            }
        }
        let compact = &stack[..len];
        return SENSITIVE
            .iter()
            .any(|word| compact.windows(word.len()).any(|w| w == *word));
    }
    let compact: Vec<u8> = key
        .bytes()
        .filter(u8::is_ascii_alphanumeric)
        .map(|b| b.to_ascii_lowercase())
        .collect();
    SENSITIVE
        .iter()
        .any(|word| compact.windows(word.len()).any(|w| w == *word))
}

fn redact_json_values(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, entry) in map {
                if is_sensitive_json_key(key) {
                    *entry = Value::String("[REDACTED]".into());
                } else {
                    redact_json_values(entry);
                }
            }
        }
        Value::Array(values) => values.iter_mut().for_each(redact_json_values),
        Value::String(text) => {
            const MARKERS: [&[u8]; 5] = [
                b"bearer ",
                b"authorization:",
                b"token=",
                b"password=",
                b"api_key=",
            ];
            let bytes = text.as_bytes();
            if MARKERS
                .iter()
                .any(|marker| contains_ascii_ignore_case(bytes, marker))
            {
                *text = "[REDACTED]".into();
            }
        }
        _ => {}
    }
}

pub(crate) fn sanitized_api_body(raw: &str, mime_type: Option<&str>) -> Option<String> {
    if raw.len() > MAX_NETWORK_BODY_BYTES {
        return None;
    }
    let mime = mime_type?;
    if contains_ascii_ignore_case(mime.as_bytes(), b"json") {
        let mut parsed: Value = serde_json::from_str(raw).ok()?;
        redact_json_values(&mut parsed);
        let serialized = serde_json::to_string(&parsed).ok()?;
        (serialized.len() <= MAX_NETWORK_BODY_BYTES).then_some(serialized)
    } else if starts_with_ascii_ignore_case(mime.trim_start(), "text/plain") {
        // Plain text cannot be field-redacted safely; drop obvious credentials.
        const MARKERS: [&[u8]; 8] = [
            b"bearer ",
            b"authorization",
            b"set-cookie",
            b"password",
            b"secret",
            b"token=",
            b"api_key",
            b"session=",
        ];
        let bytes = raw.as_bytes();
        if MARKERS
            .iter()
            .any(|marker| contains_ascii_ignore_case(bytes, marker))
        {
            None
        } else {
            Some(raw.to_owned())
        }
    } else {
        None
    }
}

#[cfg(test)]
mod ascii_matching_tests {
    use super::*;

    #[test]
    fn zero_alloc_ascii_helpers_match_case_insensitively() {
        assert!(contains_ascii_ignore_case(b"Application/JSON", b"json"));
        assert!(contains_ascii_ignore_case(b"BEARER secret", b"bearer "));
        assert!(contains_ascii_ignore_case(b"anything", b""));
        assert!(!contains_ascii_ignore_case(b"short", b"longer_needle"));
        assert!(!contains_ascii_ignore_case(b"text/html", b"json"));

        assert!(starts_with_ascii_ignore_case(
            "APPLICATION/JSON; charset=utf-8",
            "application/json"
        ));
        assert!(starts_with_ascii_ignore_case("Text/Plain", "text/plain"));
        assert!(!starts_with_ascii_ignore_case("text", "text/plain"));
        assert!(!starts_with_ascii_ignore_case("日本語/plain", "text/"));

        assert!(ends_with_ascii_ignore_case("application/ld+JSON", "+json"));
        assert!(ends_with_ascii_ignore_case("application/atom+XML", "+xml"));
        assert!(!ends_with_ascii_ignore_case("+j", "+json"));
        assert!(!ends_with_ascii_ignore_case("日本語", "+json"));
    }

    #[test]
    fn sensitive_json_key_handles_short_and_long_keys() {
        assert!(is_sensitive_json_key("api_key"));
        assert!(is_sensitive_json_key("X-Access-Token"));
        assert!(is_sensitive_json_key("userPasswordHash"));
        assert!(!is_sensitive_json_key("display_name"));
        let long_safe = "a".repeat(80);
        assert!(!is_sensitive_json_key(&long_safe));
        let long_secret = format!("{}_Secret_Value", "a".repeat(70));
        assert!(is_sensitive_json_key(&long_secret));
    }

    #[test]
    fn sanitized_api_and_request_bodies_redact_without_lowering_payload() {
        let json_body = r#"{"user":"Alice","Auth_Token":"abc","note":"Bearer XYZ"}"#;
        let sanitized = sanitized_api_body(json_body, Some("APPLICATION/JSON; charset=utf-8"))
            .expect("json body");
        assert!(sanitized.contains("\"Alice\""));
        assert!(!sanitized.contains("abc"));
        assert!(!sanitized.contains("XYZ"));

        assert_eq!(
            sanitized_api_body("Hello World", Some("TEXT/PLAIN; charset=utf-8")),
            Some("Hello World".to_owned())
        );
        assert_eq!(
            sanitized_api_body("Authorization: Bearer 123", Some("TEXT/PLAIN")),
            None
        );

        let form = sanitized_request_body(
            "q=rust&Password=123",
            Some("Application/X-WWW-Form-Urlencoded"),
        )
        .expect("form body");
        assert_eq!(form, "q=rust&Password=[REDACTED]");
    }
}

/// Extract a bounded single-line summary from a CDP `Runtime.exceptionThrown` event.
pub(crate) fn extract_js_exception(params: &Value) -> Option<String> {
    let description = params
        .pointer("/exceptionDetails/exception/description")
        .and_then(Value::as_str)
        .and_then(|s| s.lines().find(|line| !line.trim().is_empty()))
        .map(str::trim);
    let text = params
        .pointer("/exceptionDetails/text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let raw = description.or(text)?;
    let snippet: String = raw.chars().take(240).collect();
    if snippet.is_empty() {
        None
    } else {
        Some(snippet)
    }
}

#[cfg(test)]
mod exception_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn runtime_exception_thrown_is_captured_and_cleared() {
        let mut capture = NetworkCapture::default();
        capture.observe(&CdpEvent {
            method: "Runtime.exceptionThrown".into(),
            session_id: Some("s1".into()),
            params: json!({
                "exceptionDetails": {
                    "text": "Uncaught",
                    "exception": {
                        "type": "object",
                        "subtype": "error",
                        "description": "TypeError: Cannot read properties of undefined (reading 'foo')\n    at app.js:12:3"
                    }
                }
            }),
        });
        assert_eq!(
            capture.js_exceptions,
            vec!["TypeError: Cannot read properties of undefined (reading 'foo')"]
        );
        capture.clear();
        assert!(capture.js_exceptions.is_empty());
    }
}
