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
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum InFlightResource {
    /// `document_of` is the frame a `Document` request loads, so the entry can
    /// be dropped when that frame leaves the session.
    Data {
        empty: bool,
        document_of: Option<String>,
    },
    Script {
        empty: bool,
        blocking: bool,
    },
    Stylesheet,
}

/// Classify a `Network.*` event that names a resource `type`.
pub(crate) fn classify_request(params: &Value) -> Option<InFlightResource> {
    let text = |key: &str| params.get(key).and_then(Value::as_str);
    match text("type") {
        kind @ (None | Some("Document" | "XHR" | "Fetch" | "EventSource")) => {
            Some(InFlightResource::Data {
                empty: false,
                document_of: kind
                    .is_some_and(|kind| kind == "Document")
                    .then(|| text("frameId").map(str::to_owned))
                    .flatten(),
            })
        }
        Some("Script") => Some(InFlightResource::Script {
            empty: false,
            blocking: false,
        }),
        Some("Stylesheet") => Some(InFlightResource::Stylesheet),
        _ => None,
    }
}

/// Forget the document request of the frame a `Page.frameDetached` names.
///
/// A cross-site iframe moves to its own process once its response arrives
/// (`reason: "swap"`), and the rest of its events, `Network.loadingFinished`
/// included, go to the new target's session. Kept here, the request would look
/// in flight forever and hold every thin page to the full content wait.
pub(crate) fn forget_detached_document(
    in_flight: &mut HashMap<String, InFlightResource>,
    params: &Value,
) {
    let Some(detached) = params.get("frameId").and_then(Value::as_str) else {
        return;
    };
    in_flight.retain(|_, resource| {
        !matches!(resource, InFlightResource::Data { document_of: Some(frame), .. } if frame == detached)
    });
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
    /// Set while the tab is parked on `about:blank` (D-066). Events are then
    /// ignored, so the record stays that of the fetched page until the next
    /// navigation clears it.
    pub(crate) parked: Option<ParkedPage>,
}

#[derive(Clone)]
pub(crate) struct ParkedPage {
    /// DOM of a failed fetch, read before the tab left the page.
    pub(crate) source: Option<String>,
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
            parked: None,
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
        self.parked = None;
    }

    pub(crate) fn observe(&mut self, event: &CdpEvent) {
        if self.parked.is_some() {
            return;
        }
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
                if let Some(resource) = classify_request(&event.params) {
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
            "Page.frameDetached" => forget_detached_document(&mut self.in_flight, &event.params),
            "Network.responseReceived" => {
                if let Some(id) = id {
                    let empty = is_empty_response(&event.params);
                    if let Some(slot) = self.in_flight.get_mut(id) {
                        match slot {
                            InFlightResource::Data { empty: flag, .. }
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

// ============================================================================
// Zero-Browser Auto-API Learning: Passive CDP API Candidate Recorder (L4-10)
// ============================================================================

/// Default maximum number of distinct API candidates retained per navigation.
pub const DEFAULT_MAX_API_CANDIDATES: usize = 64;
const MAX_PENDING_API_REQUESTS: usize = 512;
const MAX_RICHNESS_JSON_NODES: usize = 2048;
const MAX_NDJSON_SAMPLE_LINES: usize = 16;

/// A credential-safe, read-only structured API endpoint passively observed
/// during browser navigation for downstream HTTP playbook synthesis.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CapturedApiEndpoint {
    /// Sanitized HTTP(S) URL (userinfo, fragment, and sensitive query params removed).
    pub url: String,
    /// Normalized uppercase HTTP method (`"GET"` or safe read-only GraphQL `"POST"`).
    pub method: String,
    /// Successful 2xx HTTP status code (excluding empty 204/205).
    pub status: u16,
    /// Normalized MIME type (e.g. `"application/json"`, `"application/rss+xml"`).
    pub content_type: String,
    /// Allow-listed, credential-stripped request headers safe to replay.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub safe_headers: BTreeMap<String, String>,
    /// Optional sanitized read-only GraphQL request payload for `POST` endpoints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_body: Option<String>,
    /// Observed response payload size in bytes.
    pub body_size: usize,
    /// Structured content richness score in `0.0..=1.0`.
    pub json_richness_score: f64,
    /// Distinct structured field/tag count observed in the response payload.
    pub field_count: usize,
    /// Total meaningful text bytes extracted from the response payload.
    pub text_bytes: usize,
}

#[derive(Debug, Clone)]
struct PendingApiRequest {
    url: String,
    method: String,
    safe_headers: BTreeMap<String, String>,
    request_content_type: Option<String>,
    request_body: Option<String>,
    status: Option<u16>,
    response_content_type: Option<String>,
    sensitive: bool,
    eligible: bool,
}

/// Lightweight passive recorder that observes browser CDP network events (or
/// direct request/response snapshots), filters out analytics, telemetry, ads,
/// binary assets, errors, and credentials, and retains ranked-ready API
/// candidates for HTTP playbook synthesis.
#[derive(Debug, Clone)]
pub struct ApiCandidateRecorder {
    max_candidates: usize,
    candidates: Vec<CapturedApiEndpoint>,
    seen_keys: HashSet<String>,
    pending: HashMap<String, PendingApiRequest>,
    pending_order: VecDeque<String>,
    total_observed: usize,
    filtered_out: usize,
}

impl Default for ApiCandidateRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl ApiCandidateRecorder {
    /// Create a recorder with the default candidate cap (`64`).
    pub fn new() -> Self {
        Self::with_max_candidates(DEFAULT_MAX_API_CANDIDATES)
    }

    /// Create a recorder with a custom maximum candidate capacity.
    pub fn with_max_candidates(max_candidates: usize) -> Self {
        Self {
            max_candidates: max_candidates.max(1),
            candidates: Vec::new(),
            seen_keys: HashSet::new(),
            pending: HashMap::new(),
            pending_order: VecDeque::new(),
            total_observed: 0,
            filtered_out: 0,
        }
    }

    /// Passively observe a raw CDP network event (`Network.requestWillBeSent`,
    /// `Network.responseReceived`, `Network.loadingFailed`).
    pub fn observe_cdp_event(&mut self, event: &CdpEvent) {
        let Some(request_id) = event
            .params
            .get("requestId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && id.len() <= 128)
        else {
            return;
        };

        match event.method.as_str() {
            "Network.requestWillBeSent" => {
                self.total_observed = self.total_observed.saturating_add(1);
                let Some(request) = event.params.get("request").filter(|v| v.is_object()) else {
                    self.filtered_out = self.filtered_out.saturating_add(1);
                    return;
                };
                let Some(raw_url) = request.get("url").and_then(Value::as_str) else {
                    self.filtered_out = self.filtered_out.saturating_add(1);
                    return;
                };
                let method = request
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("GET")
                    .trim()
                    .to_ascii_uppercase();
                let raw_headers = request
                    .get("headers")
                    .and_then(Value::as_object)
                    .map(json_object_to_header_map)
                    .unwrap_or_default();
                let req_ct = raw_headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                    .map(|(_, v)| v.clone());
                let raw_post_data = request
                    .get("postData")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());

                if is_api_noise_url(raw_url)
                    || !is_safe_readonly_method(&method, raw_url, req_ct.as_deref(), raw_post_data)
                {
                    self.filtered_out = self.filtered_out.saturating_add(1);
                    return;
                }
                let Some(clean_url) = sanitize_candidate_url(raw_url) else {
                    self.filtered_out = self.filtered_out.saturating_add(1);
                    return;
                };

                let sanitized_post =
                    raw_post_data.and_then(|body| sanitized_request_body(body, req_ct.as_deref()));
                if method == "POST" && raw_post_data.is_some() && sanitized_post.is_none() {
                    self.filtered_out = self.filtered_out.saturating_add(1);
                    return;
                }

                let safe_headers = strip_sensitive_headers(&raw_headers);
                self.insert_pending(
                    request_id.to_owned(),
                    PendingApiRequest {
                        url: clean_url,
                        method,
                        safe_headers,
                        request_content_type: req_ct,
                        request_body: sanitized_post,
                        status: None,
                        response_content_type: None,
                        sensitive: false,
                        eligible: false,
                    },
                );
            }
            "Network.responseReceived" => {
                let Some(entry) = self.pending.get_mut(request_id) else {
                    return;
                };
                let Some(response) = event.params.get("response").filter(|v| v.is_object()) else {
                    entry.eligible = false;
                    self.filtered_out = self.filtered_out.saturating_add(1);
                    return;
                };
                let status = response
                    .get("status")
                    .and_then(Value::as_f64)
                    .filter(|v| (100.0..=599.0).contains(v))
                    .map(|v| v as u16);
                let Some(status) = status else {
                    entry.eligible = false;
                    self.filtered_out = self.filtered_out.saturating_add(1);
                    return;
                };
                if !(200..=299).contains(&status) || matches!(status, 204 | 205) {
                    entry.eligible = false;
                    self.filtered_out = self.filtered_out.saturating_add(1);
                    return;
                }

                // Mark responses that issue auth challenges as sensitive.
                let resp_headers = response.get("headers").and_then(Value::as_object);
                if resp_headers.is_some_and(|hdrs| {
                    hdrs.keys().any(|k| {
                        k.eq_ignore_ascii_case("www-authenticate")
                            || k.eq_ignore_ascii_case("proxy-authenticate")
                    })
                }) {
                    entry.sensitive = true;
                    entry.eligible = false;
                    self.filtered_out = self.filtered_out.saturating_add(1);
                    return;
                }

                let mime = response
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        resp_headers.and_then(|hdrs| {
                            hdrs.iter()
                                .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                                .and_then(|(_, v)| v.as_str())
                        })
                    })
                    .unwrap_or("");
                if !is_supported_api_content_type(mime) {
                    entry.eligible = false;
                    self.filtered_out = self.filtered_out.saturating_add(1);
                    return;
                }

                entry.status = Some(status);
                entry.response_content_type = Some(normalize_mime_type(mime));
                entry.eligible = true;
            }
            "Network.loadingFailed" if self.pending.remove(request_id).is_some() => {
                self.filtered_out = self.filtered_out.saturating_add(1);
            }
            _ => {}
        }
    }

    /// Attach a response body for a previously observed CDP `request_id`.
    /// Returns `true` if the endpoint was promoted into `candidates`.
    pub fn record_response_body(&mut self, request_id: &str, body: &str) -> bool {
        let Some(entry) = self.pending.remove(request_id) else {
            return false;
        };
        if !entry.eligible || entry.sensitive {
            return false;
        }
        let Some(status) = entry.status else {
            return false;
        };
        let Some(content_type) = entry.response_content_type else {
            return false;
        };
        if body.is_empty() || body.len() > MAX_NETWORK_BODY_BYTES {
            self.filtered_out = self.filtered_out.saturating_add(1);
            return false;
        }
        if entry.method == "POST"
            && !is_safe_readonly_method(
                &entry.method,
                &entry.url,
                entry.request_content_type.as_deref(),
                entry.request_body.as_deref(),
            )
        {
            self.filtered_out = self.filtered_out.saturating_add(1);
            return false;
        }
        self.push_candidate(
            entry.url,
            entry.method,
            status,
            content_type,
            entry.safe_headers,
            entry.request_body,
            body,
        )
    }

    /// Directly evaluate and record a single observed request/response pair.
    /// Returns `true` if the endpoint passed all filters and was recorded.
    #[allow(clippy::too_many_arguments)]
    pub fn record_observed(
        &mut self,
        url: &str,
        method: &str,
        status: u16,
        content_type: &str,
        request_headers: &BTreeMap<String, String>,
        request_body: Option<&str>,
        response_body: &str,
    ) -> bool {
        self.total_observed = self.total_observed.saturating_add(1);

        if !(200..=299).contains(&status) || matches!(status, 204 | 205) {
            self.filtered_out = self.filtered_out.saturating_add(1);
            return false;
        }
        if response_body.is_empty() || response_body.len() > MAX_NETWORK_BODY_BYTES {
            self.filtered_out = self.filtered_out.saturating_add(1);
            return false;
        }
        if !is_supported_api_content_type(content_type) || is_api_noise_url(url) {
            self.filtered_out = self.filtered_out.saturating_add(1);
            return false;
        }

        let norm_method = method.trim().to_ascii_uppercase();
        let req_ct = request_headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            .map(|(_, v)| v.as_str());
        if !is_safe_readonly_method(&norm_method, url, req_ct, request_body) {
            self.filtered_out = self.filtered_out.saturating_add(1);
            return false;
        }
        let Some(clean_url) = sanitize_candidate_url(url) else {
            self.filtered_out = self.filtered_out.saturating_add(1);
            return false;
        };

        let sanitized_post = match request_body.filter(|s| !s.is_empty()) {
            Some(raw) => {
                let effective_ct = req_ct.or(Some("application/json"));
                let sanitized = sanitized_request_body(raw, effective_ct);
                if sanitized.is_none() {
                    self.filtered_out = self.filtered_out.saturating_add(1);
                    return false;
                }
                sanitized
            }
            None => None,
        };

        let safe_headers = strip_sensitive_headers(request_headers);
        let norm_ct = normalize_mime_type(content_type);
        self.push_candidate(
            clean_url,
            norm_method,
            status,
            norm_ct,
            safe_headers,
            sanitized_post,
            response_body,
        )
    }

    /// Borrow all captured credential-safe API candidates.
    pub fn candidates(&self) -> &[CapturedApiEndpoint] {
        &self.candidates
    }

    /// Drain and return all captured candidates.
    pub fn take_candidates(&mut self) -> Vec<CapturedApiEndpoint> {
        self.seen_keys.clear();
        std::mem::take(&mut self.candidates)
    }

    /// Reset all recorded candidates, pending state, and counters.
    pub fn clear(&mut self) {
        self.candidates.clear();
        self.seen_keys.clear();
        self.pending.clear();
        self.pending_order.clear();
        self.total_observed = 0;
        self.filtered_out = 0;
    }

    /// Total number of requests observed since creation or last `clear()`.
    pub fn total_observed(&self) -> usize {
        self.total_observed
    }

    /// Number of observed requests rejected by noise, error, method, or MIME filters.
    pub fn filtered_out(&self) -> usize {
        self.filtered_out
    }

    fn insert_pending(&mut self, request_id: String, entry: PendingApiRequest) {
        while self.pending.len() >= MAX_PENDING_API_REQUESTS {
            let Some(oldest) = self.pending_order.pop_front() else {
                break;
            };
            self.pending.remove(&oldest);
        }
        self.pending_order.push_back(request_id.clone());
        self.pending.insert(request_id, entry);
    }

    #[allow(clippy::too_many_arguments)]
    fn push_candidate(
        &mut self,
        url: String,
        method: String,
        status: u16,
        content_type: String,
        safe_headers: BTreeMap<String, String>,
        request_body: Option<String>,
        response_body: &str,
    ) -> bool {
        let dedup_key = format!("{method} {url}");
        if !self.seen_keys.insert(dedup_key) {
            return false;
        }
        let (score, field_count, text_bytes) =
            score_api_payload_richness(response_body, &content_type);
        if score <= 0.0 {
            self.filtered_out = self.filtered_out.saturating_add(1);
            return false;
        }

        let endpoint = CapturedApiEndpoint {
            url,
            method,
            status,
            content_type,
            safe_headers,
            request_body,
            body_size: response_body.len(),
            json_richness_score: score,
            field_count,
            text_bytes,
        };

        if self.candidates.len() < self.max_candidates {
            self.candidates.push(endpoint);
            return true;
        }

        // If full, replace the lowest-scoring candidate only when strictly richer.
        if let Some((min_idx, min_cand)) =
            self.candidates.iter().enumerate().min_by(|(_, a), (_, b)| {
                a.json_richness_score
                    .partial_cmp(&b.json_richness_score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
        {
            if endpoint.json_richness_score > min_cand.json_richness_score {
                self.candidates[min_idx] = endpoint;
                return true;
            }
        }
        false
    }
}

fn json_object_to_header_map(obj: &serde_json::Map<String, Value>) -> BTreeMap<String, String> {
    obj.iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
        .collect()
}

fn normalize_mime_type(content_type: &str) -> String {
    content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// Returns `true` when `content_type` is a structured JSON, NDJSON, RSS, Atom,
/// or XML API response type suitable for playbook synthesis.
pub fn is_supported_api_content_type(content_type: &str) -> bool {
    let mime = content_type.split(';').next().unwrap_or("").trim();
    if mime.is_empty() {
        return false;
    }
    ends_with_ascii_ignore_case(mime, "+json")
        || ends_with_ascii_ignore_case(mime, "+xml")
        || [
            "application/json",
            "text/json",
            "application/x-ndjson",
            "application/ndjson",
            "application/jsonl",
            "application/jsonlines",
            "application/xml",
            "text/xml",
        ]
        .iter()
        .any(|allowed| mime.eq_ignore_ascii_case(allowed))
}

/// Returns `true` when a URL points to analytics, telemetry, ads, trackers,
/// authentication endpoints, or static/binary assets rather than content APIs.
pub fn is_api_noise_url(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return true;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return true;
    }
    let Some(host) = parsed.host_str() else {
        return true;
    };
    if crate::settings::is_tracker_url(url) || crate::net_guard::is_ad_domain_or_subdomain(host) {
        return true;
    }

    const NOISE_HOST_FRAGMENTS: [&[u8]; 18] = [
        b"analytics",
        b"telemetry",
        b"metrics",
        b"beacon",
        b"doubleclick",
        b"googlesyndication",
        b"googletagmanager",
        b"google-analytics",
        b"sentry.io",
        b"datadoghq",
        b"segment.io",
        b"segment.com",
        b"mixpanel",
        b"amplitude.com",
        b"hotjar",
        b"clarity.ms",
        b"adservice",
        b"pagead",
    ];
    let host_bytes = host.as_bytes();
    if NOISE_HOST_FRAGMENTS
        .iter()
        .any(|frag| contains_ascii_ignore_case(host_bytes, frag))
    {
        return true;
    }

    let path = parsed.path();
    let path_bytes = path.as_bytes();
    const NOISE_PATH_SEGMENTS: [&[u8]; 28] = [
        b"/collect",
        b"/beacon",
        b"/telemetry",
        b"/analytics",
        b"/metrics",
        b"/pixel",
        b"/track",
        b"/tracking",
        b"/events",
        b"/log",
        b"/logs",
        b"/sentry",
        b"/heartbeat",
        b"/ping",
        b"/health",
        b"/manifest.json",
        b"/service-worker",
        b"/sw.js",
        b"/favicon",
        b"/auth/",
        b"/oauth",
        b"/token",
        b"/login",
        b"/signin",
        b"/sign-in",
        b"/logout",
        b"/password",
        b"/session",
    ];
    if NOISE_PATH_SEGMENTS
        .iter()
        .any(|seg| contains_ascii_ignore_case(path_bytes, seg))
    {
        return true;
    }

    const BINARY_OR_STATIC_EXTS: [&str; 28] = [
        ".png", ".jpg", ".jpeg", ".gif", ".webp", ".svg", ".ico", ".avif", ".bmp", ".woff",
        ".woff2", ".ttf", ".otf", ".eot", ".css", ".js", ".mjs", ".cjs", ".map", ".mp4", ".webm",
        ".mp3", ".wav", ".ogg", ".pdf", ".zip", ".gz", ".wasm",
    ];
    BINARY_OR_STATIC_EXTS
        .iter()
        .any(|ext| ends_with_ascii_ignore_case(path, ext))
}

/// Returns `true` if `name` is a sensitive or credential-bearing HTTP header
/// that MUST NEVER be stored in a synthesized playbook.
pub fn is_sensitive_header_name(name: &str) -> bool {
    const SENSITIVE_FRAGMENTS: [&[u8]; 14] = [
        b"auth",
        b"cookie",
        b"token",
        b"secret",
        b"apikey",
        b"api-key",
        b"api_key",
        b"csrf",
        b"xsrf",
        b"session",
        b"passwd",
        b"password",
        b"credential",
        b"signature",
    ];
    let bytes = name.as_bytes();
    SENSITIVE_FRAGMENTS
        .iter()
        .any(|frag| contains_ascii_ignore_case(bytes, frag))
}

/// Strip all sensitive/credential headers and keep only allow-listed, safe
/// replay headers (`accept`, `accept-language`, `content-type`, `origin`,
/// `referer`, `user-agent`, `x-requested-with`, `sec-ch-ua*`, `sec-fetch-*`,
/// `sec-gpc`).
pub fn strip_sensitive_headers(headers: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    const PLAYBOOK_SAFE_HEADERS: &[&str] = &[
        "accept",
        "accept-language",
        "content-type",
        "origin",
        "referer",
        "user-agent",
        "x-requested-with",
    ];
    headers
        .iter()
        .filter_map(|(name, value)| {
            if is_sensitive_header_name(name) {
                return None;
            }
            let allowed = PLAYBOOK_SAFE_HEADERS
                .iter()
                .any(|safe| name.eq_ignore_ascii_case(safe))
                || starts_with_ascii_ignore_case(name, "sec-ch-ua")
                || starts_with_ascii_ignore_case(name, "sec-fetch-")
                || name.eq_ignore_ascii_case("sec-gpc");
            if !allowed || value.len() > 256 {
                return None;
            }
            let clean_val = if name.eq_ignore_ascii_case("referer") {
                redact_network_url(value)
            } else if credential_marker(value) {
                return None;
            } else {
                value.clone()
            };
            Some((name.to_ascii_lowercase(), clean_val))
        })
        .collect()
}

/// Sanitize a candidate API URL: strip userinfo, fragment, and sensitive query
/// parameters while preserving safe content query parameters for synthesis.
pub fn sanitize_candidate_url(raw: &str) -> Option<String> {
    let mut url = url::Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return None;
    }
    if !url.username().is_empty() {
        let _ = url.set_username("");
    }
    if url.password().is_some() {
        let _ = url.set_password(None);
    }
    url.set_fragment(None);

    let safe_pairs: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, v)| !is_sensitive_query_key(k) && !credential_marker(v))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if safe_pairs.is_empty() {
        url.set_query(None);
    } else {
        url.query_pairs_mut().clear().extend_pairs(safe_pairs);
    }

    let out = url.to_string();
    (out.len() <= 2048).then_some(out)
}

fn is_sensitive_query_key(key: &str) -> bool {
    is_sensitive_json_key(key)
        || [
            "key",
            "sig",
            "signature",
            "csrf",
            "xsrf",
            "sid",
            "auth",
            "access_token",
            "refresh_token",
        ]
        .iter()
        .any(|s| key.eq_ignore_ascii_case(s))
}

/// Returns `true` only for read-only `GET` requests or safe read-only GraphQL
/// `POST` queries (explicitly rejecting GraphQL mutations/subscriptions and
/// non-GraphQL `POST`/`PUT`/`PATCH`/`DELETE` requests).
pub fn is_safe_readonly_method(
    method: &str,
    url: &str,
    content_type: Option<&str>,
    request_body: Option<&str>,
) -> bool {
    if method.eq_ignore_ascii_case("GET") {
        return true;
    }
    if !method.eq_ignore_ascii_case("POST") {
        return false;
    }
    let is_graphql_endpoint = contains_ascii_ignore_case(url.as_bytes(), b"/graphql")
        || contains_ascii_ignore_case(url.as_bytes(), b"/gql")
        || content_type
            .is_some_and(|ct| contains_ascii_ignore_case(ct.as_bytes(), b"application/graphql"));
    if !is_graphql_endpoint {
        return false;
    }
    match request_body.map(str::trim).filter(|s| !s.is_empty()) {
        Some(body) => {
            let bytes = body.as_bytes();
            if contains_ascii_ignore_case(bytes, b"mutation")
                || contains_ascii_ignore_case(bytes, b"subscription")
            {
                return false;
            }
            contains_ascii_ignore_case(bytes, b"query")
                || contains_ascii_ignore_case(bytes, b"operationname")
                || contains_ascii_ignore_case(bytes, b"persistedquery")
        }
        None => {
            contains_ascii_ignore_case(url.as_bytes(), b"query=")
                || contains_ascii_ignore_case(url.as_bytes(), b"extensions=")
        }
    }
}

/// Compute a structured content richness score in `0.0..=1.0`, along with
/// `(distinct_field_count, meaningful_text_bytes)`, for JSON, NDJSON, or
/// RSS/Atom/XML payloads.
pub fn score_api_payload_richness(body: &str, content_type: &str) -> (f64, usize, usize) {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return (0.0, 0, 0);
    }
    let mime = normalize_mime_type(content_type);
    if mime.contains("ndjson") || mime.contains("jsonl") {
        return score_ndjson_richness(trimmed);
    }
    if mime.contains("xml") || mime.contains("rss") || mime.contains("atom") {
        return score_xml_feed_richness(trimmed);
    }
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        return score_json_value_richness(&value, trimmed.len());
    }
    (0.0, 0, 0)
}

fn score_ndjson_richness(trimmed: &str) -> (f64, usize, usize) {
    let mut stats = JsonRichnessStats::default();
    let mut parsed_lines = 0usize;
    for line in trimmed.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if parsed_lines >= MAX_NDJSON_SAMPLE_LINES {
            break;
        }
        if let Ok(val) = serde_json::from_str::<Value>(line) {
            visit_json_richness(&val, &mut stats);
            parsed_lines += 1;
        }
    }
    if parsed_lines == 0 {
        return (0.0, 0, 0);
    }
    finalize_json_richness(&stats, trimmed.len())
}

fn score_json_value_richness(value: &Value, raw_len: usize) -> (f64, usize, usize) {
    let mut stats = JsonRichnessStats::default();
    visit_json_richness(value, &mut stats);
    finalize_json_richness(&stats, raw_len)
}

#[derive(Default)]
struct JsonRichnessStats {
    nodes: usize,
    unique_keys: HashSet<String>,
    text_bytes: usize,
    prose_strings: usize,
    content_key_hits: usize,
    noise_key_hits: usize,
    array_items: usize,
}

fn visit_json_richness(value: &Value, stats: &mut JsonRichnessStats) {
    if stats.nodes >= MAX_RICHNESS_JSON_NODES {
        return;
    }
    stats.nodes += 1;
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                if stats.nodes >= MAX_RICHNESS_JSON_NODES {
                    break;
                }
                if stats.unique_keys.len() < 128 && stats.unique_keys.insert(k.clone()) {
                    if is_high_signal_content_key(k) {
                        stats.content_key_hits += 1;
                    } else if is_noise_json_key(k) {
                        stats.noise_key_hits += 1;
                    }
                }
                visit_json_richness(v, stats);
            }
        }
        Value::Array(items) => {
            stats.array_items = stats.array_items.saturating_add(items.len());
            for item in items.iter().take(64) {
                if stats.nodes >= MAX_RICHNESS_JSON_NODES {
                    break;
                }
                visit_json_richness(item, stats);
            }
        }
        Value::String(s) => {
            let t = s.trim();
            if t.len() >= 4
                && !starts_with_ascii_ignore_case(t, "http://")
                && !starts_with_ascii_ignore_case(t, "https://")
            {
                stats.text_bytes = stats.text_bytes.saturating_add(t.len());
                if t.len() >= 24 && t.contains(' ') {
                    stats.prose_strings += 1;
                }
            }
        }
        _ => {}
    }
}

fn finalize_json_richness(stats: &JsonRichnessStats, raw_len: usize) -> (f64, usize, usize) {
    let field_count = stats.unique_keys.len();
    if field_count == 0 && stats.text_bytes == 0 {
        return (0.0, 0, 0);
    }
    let density = (stats.text_bytes as f64 / raw_len.max(1) as f64).min(1.0);
    let field_diversity = (field_count as f64 / 12.0).min(1.0);
    let prose_signal = (stats.prose_strings as f64 / 4.0).min(1.0);
    let content_key_signal = (stats.content_key_hits as f64 / 3.0).min(1.0);
    let list_signal = if stats.array_items >= 2 { 0.1 } else { 0.0 };
    let noise_penalty = if stats.noise_key_hits > 0 && stats.content_key_hits == 0 {
        0.35
    } else {
        0.0
    };

    let raw_score = 0.30 * density
        + 0.25 * field_diversity
        + 0.25 * prose_signal
        + 0.20 * content_key_signal
        + list_signal
        - noise_penalty;
    let clamped = raw_score.clamp(0.0, 1.0);
    (clamped, field_count, stats.text_bytes)
}

fn is_high_signal_content_key(key: &str) -> bool {
    [
        "title",
        "headline",
        "body",
        "content",
        "text",
        "description",
        "summary",
        "article",
        "articles",
        "post",
        "posts",
        "item",
        "items",
        "entry",
        "entries",
        "results",
        "records",
        "products",
        "comments",
        "author",
        "markdown",
        "excerpt",
        "selftext",
    ]
    .iter()
    .any(|k| key.eq_ignore_ascii_case(k))
}

fn is_noise_json_key(key: &str) -> bool {
    [
        "error",
        "errors",
        "ping",
        "pong",
        "telemetry",
        "analytics",
        "experiments",
        "feature_flags",
        "featureflags",
        "pixel",
        "beacon",
    ]
    .iter()
    .any(|k| key.eq_ignore_ascii_case(k))
}

fn score_xml_feed_richness(trimmed: &str) -> (f64, usize, usize) {
    let bytes = trimmed.as_bytes();
    let has_feed_root = contains_ascii_ignore_case(bytes, b"<rss")
        || contains_ascii_ignore_case(bytes, b"<feed")
        || contains_ascii_ignore_case(bytes, b"<rdf:rdf")
        || contains_ascii_ignore_case(bytes, b"<?xml");
    if !has_feed_root {
        return (0.0, 0, 0);
    }

    let mut tag_hits = 0usize;
    for tag in [
        b"<item".as_slice(),
        b"<entry".as_slice(),
        b"<title".as_slice(),
        b"<description".as_slice(),
        b"<content".as_slice(),
        b"<summary".as_slice(),
        b"<link".as_slice(),
    ] {
        if contains_ascii_ignore_case(bytes, tag) {
            tag_hits += 1;
        }
    }

    let mut in_tag = false;
    let mut text_bytes = 0usize;
    for &b in bytes {
        match b {
            b'<' => in_tag = true,
            b'>' => in_tag = false,
            _ if !in_tag && !b.is_ascii_whitespace() => text_bytes += 1,
            _ => {}
        }
    }
    if tag_hits == 0 || text_bytes < 16 {
        return (0.0, tag_hits, text_bytes);
    }
    let density = (text_bytes as f64 / trimmed.len().max(1) as f64).min(1.0);
    let tag_score = (tag_hits as f64 / 5.0).min(1.0);
    let score = (0.55 * tag_score + 0.45 * density).clamp(0.0, 1.0);
    (score, tag_hits, text_bytes)
}

#[cfg(test)]
mod api_candidate_recorder_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn recorder_captures_json_and_strips_sensitive_headers() {
        let mut recorder = ApiCandidateRecorder::new();
        let mut headers = BTreeMap::new();
        headers.insert("Accept".into(), "application/json".into());
        headers.insert("Accept-Language".into(), "en-US,en;q=0.9".into());
        headers.insert("Authorization".into(), "Bearer super-secret-jwt".into());
        headers.insert("Cookie".into(), "session=abc123; theme=dark".into());
        headers.insert("X-Api-Key".into(), "sk-live-12345".into());
        headers.insert("X-Csrf-Token".into(), "csrf-xyz".into());
        headers.insert(
            "Referer".into(),
            "https://example.com/posts/12345?token=secret".into(),
        );

        let body = r#"{"id":12345,"title":"Zero-Browser API Learning","author":"Ferris","body":"This article explains how passive CDP observation turns dynamic browser visits into fast HTTP playbooks."}"#;
        let accepted = recorder.record_observed(
            "https://example.com/api/v1/posts/12345?include=comments&api_key=leakme",
            "GET",
            200,
            "application/json; charset=utf-8",
            &headers,
            None,
            body,
        );
        assert!(accepted);
        assert_eq!(recorder.candidates().len(), 1);
        let cand = &recorder.candidates()[0];
        assert_eq!(cand.method, "GET");
        assert_eq!(cand.status, 200);
        assert_eq!(cand.content_type, "application/json");
        assert_eq!(
            cand.url,
            "https://example.com/api/v1/posts/12345?include=comments"
        );
        assert!(cand.json_richness_score > 0.5);
        assert!(cand.safe_headers.contains_key("accept"));
        assert!(cand.safe_headers.contains_key("accept-language"));
        assert_eq!(
            cand.safe_headers.get("referer").map(String::as_str),
            Some("https://example.com/posts/12345")
        );
        for forbidden in [
            "authorization",
            "cookie",
            "x-api-key",
            "x-csrf-token",
            "Authorization",
            "Cookie",
            "X-Api-Key",
            "X-Csrf-Token",
        ] {
            assert!(
                !cand.safe_headers.contains_key(forbidden),
                "sensitive header {forbidden} leaked"
            );
        }
    }

    #[test]
    fn recorder_filters_analytics_ads_binaries_errors_and_mutations() {
        let mut recorder = ApiCandidateRecorder::new();
        let headers = BTreeMap::new();
        let rich = r#"{"title":"Hello World","body":"Some rich article prose with enough words to score well."}"#;

        // Analytics / tracking / ads
        assert!(!recorder.record_observed(
            "https://www.google-analytics.com/g/collect?v=2",
            "GET",
            200,
            "application/json",
            &headers,
            None,
            rich,
        ));
        assert!(!recorder.record_observed(
            "https://example.com/telemetry/events",
            "GET",
            200,
            "application/json",
            &headers,
            None,
            rich,
        ));
        // Binary asset / wrong MIME
        assert!(!recorder.record_observed(
            "https://example.com/assets/hero.png",
            "GET",
            200,
            "image/png",
            &headers,
            None,
            rich,
        ));
        // Error response
        assert!(!recorder.record_observed(
            "https://example.com/api/v1/posts/404",
            "GET",
            404,
            "application/json",
            &headers,
            None,
            rich,
        ));
        // Non-GraphQL POST
        assert!(!recorder.record_observed(
            "https://example.com/api/v1/posts",
            "POST",
            200,
            "application/json",
            &headers,
            Some(r#"{"title":"New"}"#),
            rich,
        ));
        // GraphQL mutation POST must be rejected
        assert!(!recorder.record_observed(
            "https://example.com/graphql",
            "POST",
            200,
            "application/json",
            &headers,
            Some(r#"{"query":"mutation DeletePost { deletePost(id: 1) }"}"#),
            rich,
        ));
        // GraphQL read-only query POST must be accepted
        assert!(recorder.record_observed(
            "https://example.com/graphql",
            "POST",
            200,
            "application/json",
            &headers,
            Some(r#"{"operationName":"GetPost","query":"query GetPost($id: ID!) { post(id: $id) { title body } }","variables":{"id":"12345"}}"#),
            rich,
        ));
        assert_eq!(recorder.candidates().len(), 1);
        assert_eq!(recorder.filtered_out(), 6);
    }

    #[test]
    fn recorder_handles_cdp_event_lifecycle_and_rss_xml() {
        let mut recorder = ApiCandidateRecorder::new();
        recorder.observe_cdp_event(&CdpEvent {
            method: "Network.requestWillBeSent".into(),
            session_id: Some("s1".into()),
            params: json!({
                "requestId": "req-1",
                "type": "Fetch",
                "request": {
                    "url": "https://blog.example.org/feed.rss",
                    "method": "GET",
                    "headers": {
                        "Accept": "application/rss+xml",
                        "X-Api-Key": "secret-key",
                        "Cookie": "sid=xyz"
                    }
                }
            }),
        });
        recorder.observe_cdp_event(&CdpEvent {
            method: "Network.responseReceived".into(),
            session_id: Some("s1".into()),
            params: json!({
                "requestId": "req-1",
                "type": "Fetch",
                "response": {
                    "url": "https://blog.example.org/feed.rss",
                    "status": 200,
                    "mimeType": "application/rss+xml",
                    "headers": { "content-type": "application/rss+xml; charset=utf-8" }
                }
            }),
        });
        let rss = r#"<?xml version="1.0"?><rss version="2.0"><channel><title>Tech Blog</title><item><title>Fast Scraping</title><description>Bypassing browsers with synthesized playbooks.</description></item></channel></rss>"#;
        assert!(recorder.record_response_body("req-1", rss));
        let cands = recorder.take_candidates();
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].content_type, "application/rss+xml");
        assert!(cands[0].json_richness_score > 0.4);
        assert!(!cands[0].safe_headers.contains_key("x-api-key"));
        assert!(!cands[0].safe_headers.contains_key("cookie"));
    }
}
