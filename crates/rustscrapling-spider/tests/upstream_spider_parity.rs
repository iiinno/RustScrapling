//! Ports of the upstream `tests/spiders` expectations for `Spider`,
//! `Scheduler`, `CrawlerEngine`, `Request`, `CrawlResult` and
//! `LinkExtractor`, expressed against the rustscrapling-spider entry points.
//!
//! Every fetcher here is deterministic. The force-stop test uses a loopback
//! HTTP server on 127.0.0.1 with a fixed delay; no test reaches another host.

use rustscrapling_spider::{
    blocked_status, canonical_url, configured_sessions, crawl, crawl_collected,
    crawl_collected_with_control, crawl_with_control, crawl_with_parser, AddOptions, CrawlControl,
    CrawlItem, CrawlSpec, CrawlStrategy, FetchFuture, FetchPage, Fetcher, FingerprintOptions,
    HookFuture, LinkExtractor, LinkExtractorConfig, ParseFuture, QueuedEntry, RequestFetchFuture,
    Scheduler, SchedulerConfig, SessionConfigError, SessionError, SessionKind, SessionManager,
    SessionSet, SessionSpec, SpiderEvent, SpiderFetchError, SpiderOutput, SpiderParser,
    SpiderRequest, TemplateBase, BLOCKED_CODES, DEFAULT_SESSION, IGNORED_EXTENSIONS,
};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

type Handler = Box<dyn Fn(&SpiderRequest) -> Result<FetchPage, SpiderFetchError> + Send + Sync>;

/// Deterministic fetcher: answers from a closure and records every request it
/// was asked to perform.
struct TestFetcher {
    handler: Handler,
    calls: Mutex<Vec<SpiderRequest>>,
}

impl TestFetcher {
    fn new<F>(handler: F) -> Arc<Self>
    where
        F: Fn(&SpiderRequest) -> Result<FetchPage, SpiderFetchError> + Send + Sync + 'static,
    {
        Arc::new(Self {
            handler: Box::new(handler),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn calls(&self) -> Vec<SpiderRequest> {
        self.calls.lock().unwrap().clone()
    }
}

impl Fetcher for TestFetcher {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move {
            let request = SpiderRequest::new(url);
            self.calls.lock().unwrap().push(request.clone());
            (self.handler)(&request).map_err(|error| error.to_string())
        })
    }

    fn fetch_request<'a>(&'a self, request: &'a SpiderRequest) -> RequestFetchFuture<'a> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(request.clone());
            (self.handler)(request)
        })
    }
}

fn page(request: &SpiderRequest, status: u16, body: &str) -> FetchPage {
    FetchPage {
        status,
        url: request.url.clone(),
        content_type: "text/html".to_string(),
        body: body.to_string(),
        headers: BTreeMap::new(),
    }
}

fn queued(url: &str, priority: i32) -> QueuedEntry {
    QueuedEntry {
        request: SpiderRequest::new(url).priority(priority),
        depth: 0,
    }
}

// ---------------------------------------------------------------------------
// Scheduler (upstream tests/spiders/test_scheduler.py)
// ---------------------------------------------------------------------------

#[test]
fn scheduler_starts_empty_and_orders_by_priority() {
    let mut scheduler = Scheduler::new(SchedulerConfig::default());
    assert_eq!(scheduler.len(), 0);
    assert!(scheduler.is_empty());
    for entry in [
        queued("https://example.com/low", 1),
        queued("https://example.com/high", 10),
        queued("https://example.com/medium", 5),
    ] {
        assert!(scheduler.enqueue(entry));
    }
    assert_eq!(scheduler.len(), 3);
    let mut order = Vec::new();
    while let Some(scheduled) = scheduler.dequeue() {
        order.push(scheduled.request.url);
        scheduler.complete(scheduled.ticket);
    }
    assert_eq!(
        order,
        [
            "https://example.com/high",
            "https://example.com/medium",
            "https://example.com/low"
        ]
    );
    assert!(scheduler.is_empty());
    assert!(scheduler.snapshot().entries.is_empty());

    // Equal priorities keep arrival order.
    for index in 0..3 {
        let url = format!("https://example.com/{index}");
        assert!(scheduler.enqueue(queued(&url, 5)));
    }
    let mut order = Vec::new();
    while let Some(scheduled) = scheduler.dequeue() {
        order.push(scheduled.request.url);
        scheduler.complete(scheduled.ticket);
    }
    assert_eq!(
        order,
        [
            "https://example.com/0",
            "https://example.com/1",
            "https://example.com/2"
        ]
    );
}

#[test]
fn scheduler_filters_duplicates_unless_dont_filter() {
    let mut scheduler = Scheduler::new(SchedulerConfig::default());
    assert!(scheduler.enqueue(queued("https://example.com", 0)));
    assert!(!scheduler.enqueue(queued("https://example.com", 0)));
    assert_eq!(scheduler.len(), 1);

    let duplicate = QueuedEntry {
        request: SpiderRequest::new("https://example.com").dont_filter(true),
        depth: 0,
    };
    assert!(scheduler.enqueue(duplicate));
    assert_eq!(scheduler.len(), 2);

    // A different method is a different request.
    let mut scheduler = Scheduler::new(SchedulerConfig::default());
    assert!(scheduler.enqueue(queued("https://example.com", 0)));
    let post = QueuedEntry {
        request: SpiderRequest::new("https://example.com").method("POST"),
        depth: 0,
    };
    assert!(scheduler.enqueue(post));
    assert_eq!(scheduler.len(), 2);
}

#[test]
fn scheduler_keeps_arrival_order_for_bfs_and_dfs() {
    for (strategy, expected) in [
        (CrawlStrategy::Bfs, [0, 1, 4, 3]),
        (CrawlStrategy::Dfs, [4, 1, 0, 3]),
    ] {
        let mut scheduler = Scheduler::new(SchedulerConfig {
            fingerprint: FingerprintOptions::default(),
            crawl_strategy: strategy,
        });
        let requests: Vec<SpiderRequest> = [5, 5, 10, 1, 5]
            .iter()
            .enumerate()
            .map(|(index, priority)| {
                SpiderRequest::new(format!("https://example.com/{index}")).priority(*priority)
            })
            .collect();
        for request in &requests[..4] {
            let entry = QueuedEntry {
                request: request.clone(),
                depth: 0,
            };
            assert!(scheduler.enqueue(entry));
        }
        let first = scheduler.dequeue().unwrap();
        assert_eq!(first.request.url, requests[2].url);
        scheduler.complete(first.ticket);
        let last = QueuedEntry {
            request: requests[4].clone(),
            depth: 0,
        };
        assert!(scheduler.enqueue(last));

        let mut order = Vec::new();
        while let Some(scheduled) = scheduler.dequeue() {
            order.push(scheduled.request.url);
            scheduler.complete(scheduled.ticket);
        }
        let expectation: Vec<String> = expected
            .iter()
            .map(|index| requests[*index].url.clone())
            .collect();
        assert_eq!(order, expectation, "{strategy:?}");
        assert!(scheduler.is_empty());
        assert!(scheduler.snapshot().entries.is_empty());
    }
}

#[test]
fn scheduler_snapshot_includes_inflight_and_seen() {
    let mut scheduler = Scheduler::new(SchedulerConfig::default());
    for url in [
        "https://example.com/1",
        "https://example.com/2",
        "https://example.com/3",
    ] {
        assert!(scheduler.enqueue(queued(url, 0)));
    }
    let in_flight = scheduler.dequeue().unwrap();
    let snapshot = scheduler.snapshot();
    assert_eq!(snapshot.entries.len(), 3);
    assert!(snapshot
        .entries
        .iter()
        .any(|entry| entry.request.url == in_flight.request.url));
    assert_eq!(snapshot.seen.len(), 3);

    scheduler.complete(in_flight.ticket);
    let snapshot = scheduler.snapshot();
    assert_eq!(snapshot.entries.len(), 2);
    assert_eq!(snapshot.seen.len(), 3);
    assert!(!snapshot
        .entries
        .iter()
        .any(|entry| entry.request.url == in_flight.request.url));

    // Snapshots are copies, and are ordered by priority.
    let mut scheduler = Scheduler::new(SchedulerConfig::default());
    for entry in [
        queued("https://example.com/low", 1),
        queued("https://example.com/high", 10),
        queued("https://example.com/medium", 5),
    ] {
        assert!(scheduler.enqueue(entry));
    }
    assert_eq!(
        scheduler
            .snapshot()
            .entries
            .iter()
            .map(|entry| entry.request.url.clone())
            .collect::<Vec<_>>(),
        [
            "https://example.com/high",
            "https://example.com/medium",
            "https://example.com/low"
        ]
    );
    let mut copy = scheduler.snapshot();
    copy.entries.push(queued("https://modified.example", 0));
    copy.seen.push("new-fingerprint".to_string());
    let fresh = scheduler.snapshot();
    assert_eq!(fresh.entries.len(), 3);
    assert_eq!(fresh.seen.len(), 3);
}

#[test]
fn scheduler_complete_stops_tracking() {
    let mut scheduler = Scheduler::new(SchedulerConfig::default());
    assert!(scheduler.enqueue(queued("https://example.com/1", 0)));
    let scheduled = scheduler.dequeue().unwrap();
    assert_eq!(scheduler.snapshot().entries.len(), 1);
    scheduler.complete(scheduled.ticket);
    assert!(scheduler.snapshot().entries.is_empty());
    // Completing twice, or an unknown ticket, is a no-op.
    scheduler.complete(scheduled.ticket);
    scheduler.complete(9_999);
    assert!(scheduler.snapshot().entries.is_empty());
}

#[test]
fn scheduler_restore_resumes_order_and_dedupes() {
    for strategy in [CrawlStrategy::Bfs, CrawlStrategy::Dfs] {
        let config = SchedulerConfig {
            fingerprint: FingerprintOptions::default(),
            crawl_strategy: strategy,
        };
        let mut scheduler = Scheduler::new(config);
        let requests: Vec<SpiderRequest> = [1, 5, 5, 1, 5]
            .iter()
            .enumerate()
            .map(|(index, priority)| {
                SpiderRequest::new(format!("https://example.com/{index}")).priority(*priority)
            })
            .collect();
        for request in &requests[..4] {
            let entry = QueuedEntry {
                request: request.clone(),
                depth: 0,
            };
            assert!(scheduler.enqueue(entry));
        }
        let unfinished = scheduler.dequeue().unwrap();
        let snapshot = scheduler.snapshot();
        let saved: Vec<String> = snapshot
            .entries
            .iter()
            .map(|entry| entry.request.url.clone())
            .collect();
        assert!(saved.contains(&unfinished.request.url));

        let mut restored = Scheduler::new(config);
        restored.restore(&snapshot);
        let restored_order: Vec<String> = restored
            .snapshot()
            .entries
            .iter()
            .map(|entry| entry.request.url.clone())
            .collect();
        assert_eq!(restored_order, saved, "{strategy:?}");
        assert!(!restored.enqueue(QueuedEntry {
            request: requests[0].clone(),
            depth: 0,
        }));
        let last = QueuedEntry {
            request: requests[4].clone(),
            depth: 0,
        };
        assert!(restored.enqueue(last));

        let mut resumed = Vec::new();
        while let Some(scheduled) = restored.dequeue() {
            resumed.push(scheduled.request.url);
            restored.complete(scheduled.ticket);
        }
        assert_eq!(resumed.len(), 5);
        assert!(resumed.contains(&unfinished.request.url));
        assert!(restored.is_empty());
    }
}

// ---------------------------------------------------------------------------
// Request (upstream tests/spiders/test_request.py)
// ---------------------------------------------------------------------------

#[test]
fn request_constructor_defaults_and_builders() {
    let request = SpiderRequest::new("https://example.com");
    assert_eq!(request.url, "https://example.com");
    assert_eq!(request.method, "GET");
    assert!(request.callback.is_none());
    assert_eq!(request.priority, 0);
    assert!(!request.dont_filter);
    assert!(request.meta.is_empty());
    assert_eq!(request.retry_count, 0);
    assert!(request.headers.is_empty());
    assert!(request.cookies.is_empty());
    // Upstream `Request.sid` defaults to "" and `_session_kwargs` to {}.
    assert!(request.sid.is_empty());
    assert!(request.params.is_empty());
    assert!(request.session_kwargs.is_empty());

    let rich = SpiderRequest::new("https://example.com/page")
        .callback("detail")
        .priority(10)
        .dont_filter(true)
        .meta("key", serde_json::json!("value"))
        .method("post")
        .header("X-Test", "1")
        .body(b"payload".to_vec())
        .cookie("sid", "abc")
        .retry_count(2);
    assert_eq!(rich.url, "https://example.com/page");
    assert_eq!(rich.callback.as_deref(), Some("detail"));
    assert_eq!(rich.priority, 10);
    assert!(rich.dont_filter);
    assert_eq!(rich.meta["key"], serde_json::json!("value"));
    assert_eq!(rich.method, "post");
    assert_eq!(rich.headers["X-Test"], "1");
    assert_eq!(rich.body.as_deref(), Some(b"payload".as_slice()));
    assert_eq!(rich.cookies["sid"], "abc");
    assert_eq!(rich.retry_count, 2);

    // Upstream `test_request_with_all_parameters`: `sid` and the extra session
    // arguments are kept apart from the request payload.
    let full = SpiderRequest::new("https://example.com/page")
        .sid("my_session")
        .session_kwarg("proxy", "http://proxy:8080")
        .session_kwarg("timeout", 30);
    assert_eq!(full.sid, "my_session");
    assert_eq!(
        full.session_kwargs.keys().collect::<Vec<_>>(),
        vec!["proxy", "timeout"]
    );
    assert_eq!(
        full.session_kwargs["proxy"],
        serde_json::json!("http://proxy:8080")
    );
}

#[test]
fn request_body_helpers_match_upstream_data_and_json() {
    // Upstream `Request(url, json=...)` serializes the payload into the body.
    let json = SpiderRequest::new("https://example.com/api")
        .json(serde_json::json!({"key": "value"}))
        .unwrap();
    assert_eq!(json.body.as_deref(), Some(&b"{\"key\":\"value\"}"[..]));
    // Upstream `Request(url, data={...})` URL-encodes a mapping.
    let form = SpiderRequest::new("https://example.com/api").form(&[("a", "1"), ("b", "x y")]);
    assert_eq!(form.body.as_deref(), Some(&b"a=1&b=x+y"[..]));
    let raw = SpiderRequest::new("https://example.com/api").data("payload");
    assert_eq!(raw.body.as_deref(), Some(&b"payload"[..]));
}

#[test]
fn request_copy_is_independent_and_keeps_retry_state() {
    let original = SpiderRequest::new("https://example.com")
        .callback("detail")
        .priority(5)
        .dont_filter(true)
        .meta("key", serde_json::json!("original"))
        .cookie("sid", "abc")
        .retry_count(1);
    let mut copied = original.copy();
    assert_eq!(copied.url, original.url);
    assert_eq!(copied.callback, original.callback);
    assert_eq!(copied.priority, original.priority);
    assert_eq!(copied.dont_filter, original.dont_filter);
    assert_eq!(copied.cookies, original.cookies);
    assert_eq!(copied.retry_count, original.retry_count);

    copied
        .meta
        .insert("key".to_string(), serde_json::json!("modified"));
    copied
        .meta
        .insert("new".to_string(), serde_json::json!(true));
    assert_eq!(original.meta["key"], serde_json::json!("original"));
    assert!(!original.meta.contains_key("new"));
}

#[test]
fn request_domain_extracts_netloc_with_port() {
    let host = SpiderRequest::new("https://www.example.com/path/page.html?query=1");
    assert_eq!(host.domain().as_deref(), Some("www.example.com"));
    let port = SpiderRequest::new("http://localhost:8080/api");
    assert_eq!(port.domain().as_deref(), Some("localhost:8080"));
    let subdomain = SpiderRequest::new("https://api.v2.example.com/endpoint");
    assert_eq!(subdomain.domain().as_deref(), Some("api.v2.example.com"));
    assert_eq!(SpiderRequest::new("not a url").domain(), None);
}

#[test]
fn request_fingerprint_is_deterministic_and_configurable() {
    let options = FingerprintOptions::default();
    let unsorted = SpiderRequest::new("https://example.com/p?b=2&a=1");
    let sorted = SpiderRequest::new("https://example.com/p?a=1&b=2");
    assert_eq!(
        unsorted.update_fingerprint(options),
        sorted.update_fingerprint(options)
    );
    assert_eq!(
        unsorted.update_fingerprint(options),
        unsorted.update_fingerprint(options)
    );
    let changed = SpiderRequest::new("https://example.com/p?a=1&b=3");
    assert_ne!(
        unsorted.update_fingerprint(options),
        changed.update_fingerprint(options)
    );
    let plain = SpiderRequest::new("https://example.com/p");
    let post = SpiderRequest::new("https://example.com/p").method("POST");
    assert_ne!(
        plain.update_fingerprint(options),
        post.update_fingerprint(options)
    );
    assert_ne!(
        post.clone().body(b"a".to_vec()).update_fingerprint(options),
        post.body(b"b".to_vec()).update_fingerprint(options)
    );
    // Priority is only a scheduling hint.
    assert_eq!(
        plain.clone().priority(9).update_fingerprint(options),
        plain.update_fingerprint(options)
    );
    // Cookies and metadata join the identity only when asked.
    let cookie_request = SpiderRequest::new("https://example.com/p");
    let with_cookie = cookie_request.cookie("sid", "abc");
    assert_eq!(
        with_cookie.update_fingerprint(options),
        plain.update_fingerprint(options)
    );
    let kwargs = FingerprintOptions {
        include_kwargs: true,
        ..FingerprintOptions::default()
    };
    assert_ne!(
        with_cookie.update_fingerprint(kwargs),
        plain.update_fingerprint(kwargs)
    );
    // Fragments and empty queries canonicalize away unless fragments are kept.
    let fragment = SpiderRequest::new("https://example.com/p#top");
    assert_eq!(
        fragment.update_fingerprint(options),
        plain.update_fingerprint(options)
    );
    let kept = FingerprintOptions {
        keep_fragments: true,
        ..FingerprintOptions::default()
    };
    assert_ne!(
        fragment.update_fingerprint(kept),
        plain.update_fingerprint(kept)
    );
    let empty_query = SpiderRequest::new("https://example.com/p?");
    assert_eq!(
        empty_query.update_fingerprint(options),
        plain.update_fingerprint(options)
    );
}

#[test]
fn request_fingerprint_headers_are_case_insensitive_in_name_only() {
    let options = FingerprintOptions {
        include_headers: true,
        ..FingerprintOptions::default()
    };
    let base = SpiderRequest::new("https://example.com");
    let upper = base.clone().header("X-Test", "A");
    let lower = base.clone().header("X-Test", "a");
    assert_ne!(
        upper.update_fingerprint(options),
        lower.update_fingerprint(options)
    );
    let first = SpiderRequest::new("https://example.com")
        .header("Accept", "text/html")
        .header("User-Agent", "x");
    let second = SpiderRequest::new("https://example.com")
        .header("User-Agent", "x")
        .header("Accept", "text/html");
    assert_eq!(
        first.update_fingerprint(options),
        second.update_fingerprint(options)
    );
    let mixed_case = base.header("x-test", "A");
    assert_eq!(
        upper.update_fingerprint(options),
        mixed_case.update_fingerprint(options)
    );
}

#[test]
fn request_fingerprint_includes_params() {
    let options = FingerprintOptions::default();
    // Upstream `test_fingerprint_includes_params`.
    let one = SpiderRequest::new("https://example.com/p?a=1").param("skip", 1);
    let two = SpiderRequest::new("https://example.com/p?a=1").param("skip", 2);
    let plain = SpiderRequest::new("https://example.com/p?skip=2&a=1");
    assert_ne!(
        one.update_fingerprint(options),
        two.update_fingerprint(options)
    );
    assert_eq!(
        two.update_fingerprint(options),
        plain.update_fingerprint(options)
    );
    // Upstream `test_fingerprint_params_override_existing_query_key`.
    let replaced = SpiderRequest::new("https://example.com/p?skip=0").param("skip", 1);
    assert_eq!(
        replaced.update_fingerprint(options),
        SpiderRequest::new("https://example.com/p?skip=1").update_fingerprint(options)
    );
    // Upstream `test_fingerprint_params_keep_fragment`.
    let kept = FingerprintOptions {
        keep_fragments: true,
        ..FingerprintOptions::default()
    };
    let with_fragment = SpiderRequest::new("https://example.com/p#top").param("skip", 1);
    let explicit = SpiderRequest::new("https://example.com/p?skip=1#top");
    let no_params = SpiderRequest::new("https://example.com/p#top");
    assert_eq!(
        with_fragment.update_fingerprint(kept),
        explicit.update_fingerprint(kept)
    );
    assert_ne!(
        with_fragment.update_fingerprint(options),
        no_params.update_fingerprint(options)
    );
    // Upstream `test_fingerprint_params_bool_and_list_values`.
    let shaped = SpiderRequest::new("https://example.com/p")
        .param("flag", true)
        .param("tag", serde_json::json!(["x", "y"]));
    let spelled = SpiderRequest::new("https://example.com/p?flag=true&tag=x&tag=y");
    assert_eq!(
        shaped.update_fingerprint(options),
        spelled.update_fingerprint(options)
    );
    // A value that cannot be encoded is a typed rejection, not a guess.
    let unsupported = SpiderRequest::new("https://example.com/p")
        .param("nested", serde_json::json!({"a": 1}))
        .param("nothing", serde_json::Value::Null);
    assert!(unsupported.merged_url().is_none());
}

#[test]
fn request_fingerprint_preserves_falsy_json_bodies() {
    let options = FingerprintOptions::default();
    let url = "https://example.com/api";
    let empty = SpiderRequest::new(url).method("POST");
    let mut seen = std::collections::BTreeSet::new();
    // Upstream `test_fingerprint_preserves_falsy_json_bodies` and
    // `test_fingerprint_distinguishes_empty_json_values`.
    for payload in [
        serde_json::json!({}),
        serde_json::json!([]),
        serde_json::json!(false),
        serde_json::json!(0),
        serde_json::json!(""),
    ] {
        let body = SpiderRequest::new(url)
            .method("POST")
            .json(payload)
            .unwrap();
        assert_ne!(
            body.update_fingerprint(options),
            empty.update_fingerprint(options)
        );
        assert!(seen.insert(body.update_fingerprint(options)));
    }
    assert_eq!(seen.len(), 5);
}

#[test]
fn request_fingerprint_include_kwargs_uses_session_arguments() {
    let kwargs = FingerprintOptions {
        include_kwargs: true,
        ..FingerprintOptions::default()
    };
    // Upstream `test_fingerprint_include_kwargs_uses_kwarg_values`.
    let one = SpiderRequest::new("https://example.com").session_kwarg("timeout", 1);
    let two = SpiderRequest::new("https://example.com").session_kwarg("timeout", 2);
    assert_ne!(
        one.update_fingerprint(kwargs),
        two.update_fingerprint(kwargs)
    );
    // Upstream `test_fingerprint_include_kwargs_handles_non_primitive_values`
    // without the opaque object Rust does not have: two equal mappings match,
    // a different mapping does not.
    let p1 = SpiderRequest::new("https://example.com")
        .session_kwarg("proxies", serde_json::json!({"http": "p1"}));
    let p1_again = SpiderRequest::new("https://example.com")
        .session_kwarg("proxies", serde_json::json!({"http": "p1"}));
    let p2 = SpiderRequest::new("https://example.com")
        .session_kwarg("proxies", serde_json::json!({"http": "p2"}));
    assert_eq!(
        p1.update_fingerprint(kwargs),
        p1_again.update_fingerprint(kwargs)
    );
    assert_ne!(p1.update_fingerprint(kwargs), p2.update_fingerprint(kwargs));
    // Upstream folds `data` and `json` into the body only, so a kwarg with
    // either name cannot change the identity on its own.
    let with_data = SpiderRequest::new("https://example.com")
        .method("POST")
        .session_kwarg("data", serde_json::json!({"a": 1}));
    assert_eq!(
        with_data.update_fingerprint(kwargs),
        SpiderRequest::new("https://example.com")
            .method("POST")
            .update_fingerprint(kwargs)
    );
    // Upstream `meta` is not a session kwarg: it never joins the identity.
    let with_meta =
        SpiderRequest::new("https://example.com").meta("key", serde_json::json!("value"));
    assert_eq!(
        with_meta.update_fingerprint(kwargs),
        SpiderRequest::new("https://example.com").update_fingerprint(kwargs)
    );
    // Cookies and headers are session kwargs upstream, so they count here too.
    let with_cookie = SpiderRequest::new("https://example.com").cookie("sid", "abc");
    assert_ne!(
        with_cookie.update_fingerprint(kwargs),
        SpiderRequest::new("https://example.com").update_fingerprint(kwargs)
    );
}

// ---------------------------------------------------------------------------
// SessionManager and configure_sessions (upstream tests/spiders/test_session.py)
// ---------------------------------------------------------------------------

/// A parser whose session configuration is scripted by the test.
struct SessionParser {
    name: &'static str,
    extra: Vec<(&'static str, SessionSpec, bool)>,
    fail: Option<&'static str>,
}

impl SessionParser {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            extra: Vec::new(),
            fail: None,
        }
    }

    fn with(mut self, id: &'static str, spec: SessionSpec, lazy: bool) -> Self {
        self.extra.push((id, spec, lazy));
        self
    }

    fn failing(mut self, message: &'static str) -> Self {
        self.fail = Some(message);
        self
    }
}

impl SpiderParser for SessionParser {
    fn parse<'a>(&'a self, _page: &'a CrawlItem) -> ParseFuture<'a> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn spider_name(&self) -> &str {
        self.name
    }

    fn configure_sessions(&self, manager: &mut SessionManager<SessionSpec>) -> Result<(), String> {
        if let Some(message) = self.fail {
            return Err(message.to_string());
        }
        for (id, spec, lazy) in &self.extra {
            let mut options = AddOptions::new();
            if *lazy {
                options = options.lazy();
            }
            manager
                .add(*id, *spec, options)
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }
}

#[test]
fn session_manager_starts_empty_without_a_default() {
    let manager: SessionManager<SessionSpec> = SessionManager::new();
    assert_eq!(manager.len(), 0);
    assert!(manager.is_empty());
    assert!(!manager.contains("test"));
    assert!(manager.session_ids().is_empty());
    // Upstream `RuntimeError("No sessions registered")`.
    assert_eq!(manager.default_session_id(), Err(SessionError::NoSessions));
    assert_eq!(
        SessionError::NoSessions.to_string(),
        "No sessions registered"
    );
}

#[test]
fn session_manager_keeps_insertion_order_and_the_first_default() {
    let mut manager = SessionManager::new();
    manager
        .add("first", SessionSpec::static_session(), AddOptions::new())
        .unwrap();
    assert_eq!(manager.len(), 1);
    assert!(manager.contains("first"));
    assert_eq!(manager.session_ids(), vec!["first".to_string()]);
    assert_eq!(manager.default_session_id(), Ok("first"));

    let mut manager = SessionManager::new();
    for id in ["one", "two", "three"] {
        manager
            .add(id, SessionSpec::static_session(), AddOptions::new())
            .unwrap();
    }
    assert_eq!(
        manager.session_ids(),
        vec!["one".to_string(), "two".to_string(), "three".to_string()]
    );
    assert_eq!(manager.default_session_id(), Ok("one"));
    // Upstream `test_explicit_default_session`.
    let mut manager = SessionManager::new();
    manager
        .add("first", SessionSpec::static_session(), AddOptions::new())
        .unwrap();
    manager
        .add(
            "second",
            SessionSpec::browser(),
            AddOptions::new().as_default(),
        )
        .unwrap();
    assert_eq!(manager.default_session_id(), Ok("second"));
    assert_eq!(manager.get("second").unwrap().kind, SessionKind::Browser);
}

#[test]
fn session_manager_rejects_duplicates_and_reports_missing_ids() {
    let mut manager = SessionManager::new();
    manager
        .add("test", SessionSpec::static_session(), AddOptions::new())
        .unwrap();
    let duplicate = manager
        .add("test", SessionSpec::static_session(), AddOptions::new())
        .unwrap_err();
    assert_eq!(duplicate, SessionError::AlreadyRegistered("test".into()));
    assert_eq!(duplicate.to_string(), "Session 'test' already registered");
    let missing = manager.get("other").unwrap_err();
    assert_eq!(
        missing,
        SessionError::NotFound {
            id: "other".into(),
            available: vec!["test".into()],
        }
    );
    assert_eq!(
        missing.to_string(),
        "Session 'other' not found. Available: test"
    );
}

#[test]
fn session_manager_pop_reassigns_the_default_and_forgets_lazy() {
    let mut manager = SessionManager::new();
    manager
        .add("one", SessionSpec::static_session(), AddOptions::new())
        .unwrap();
    manager
        .add(
            "two",
            SessionSpec::static_session(),
            AddOptions::new().as_default(),
        )
        .unwrap();
    manager
        .add("three", SessionSpec::browser(), AddOptions::new().lazy())
        .unwrap();
    assert_eq!(manager.default_session_id(), Ok("two"));
    assert!(manager.is_lazy("three"));
    assert!(!manager.is_lazy("one"));
    manager.pop("two").unwrap();
    assert_eq!(manager.default_session_id(), Ok("one"));
    manager.remove("one").unwrap();
    assert_eq!(manager.default_session_id(), Ok("three"));
    manager.pop("three").unwrap();
    assert!(manager.is_empty());
    assert!(!manager.is_lazy("three"));
    assert_eq!(manager.default_session_id(), Err(SessionError::NoSessions));
    assert!(manager.pop("three").is_err());
}

#[test]
fn configure_sessions_registers_the_default_static_session() {
    let parser = StreamParser {
        seen: Mutex::new(Vec::new()),
    };
    let manager = configured_sessions(&parser).unwrap();
    assert_eq!(manager.session_ids(), vec![DEFAULT_SESSION.to_string()]);
    assert_eq!(manager.default_session_id(), Ok(DEFAULT_SESSION));
    let spec = manager.get(DEFAULT_SESSION).unwrap();
    assert_eq!(spec.kind, SessionKind::Static);
    assert!(!manager.is_lazy(DEFAULT_SESSION));
}

#[test]
fn configure_sessions_honors_an_override_and_wraps_failures() {
    let custom = SessionParser::new("Custom")
        .with(DEFAULT_SESSION, SessionSpec::static_session(), false)
        .with("browser", SessionSpec::browser(), true);
    let manager = configured_sessions(&custom).unwrap();
    assert_eq!(
        manager.session_ids(),
        vec!["default".to_string(), "browser".to_string()]
    );
    assert_eq!(manager.get("browser").unwrap().kind, SessionKind::Browser);
    assert!(manager.is_lazy("browser"));

    // Upstream `SessionConfigurationError(f"Error in {cls}.configure_sessions(): {e}")`.
    let failing = SessionParser::new("Broken").failing("boom");
    let error = configured_sessions(&failing).unwrap_err();
    assert_eq!(
        error.to_string(),
        "Error in Broken.configure_sessions(): boom"
    );
    assert!(matches!(error, SessionConfigError::Configure { .. }));

    // Upstream `f"{cls}.configure_sessions() did not add any sessions"`.
    let empty = SessionParser::new("Empty");
    let error = configured_sessions(&empty).unwrap_err();
    assert_eq!(
        error.to_string(),
        "Empty.configure_sessions() did not add any sessions"
    );
    assert!(matches!(error, SessionConfigError::NoSessions { .. }));
}

#[test]
fn spider_init_requires_a_name_and_registers_sessions() {
    let spec = || CrawlSpec {
        start_urls: vec!["https://example.com/".into()],
        allowed_domains: vec!["example.com".into()],
        crawldir: None,
        ..CrawlSpec::default()
    };
    // Upstream `ValueError(f"{cls} must have a name.")`.
    let error = TemplateBase::new("", spec()).unwrap_err();
    assert!(error.contains("must have a name"), "{error}");
    let mut base = TemplateBase::new("named", spec()).unwrap();
    assert_eq!(base.name(), "named");
    // Upstream `Spider.__init__` runs `configure_sessions` and keeps the
    // resulting default session; the log counter is registered the same way.
    assert_eq!(base.sessions(), vec![DEFAULT_SESSION.to_string()]);
    assert_eq!(base.default_session_id(), DEFAULT_SESSION);
    assert!(base.log_levels_counter().is_empty());
    base.record_log("debug");
    assert_eq!(base.log_levels_counter().get("debug").copied(), Some(1));
    // Re-running `configure_sessions` restores a single default session.
    base.add_session("browser");
    assert_eq!(base.sessions().len(), 2);
    base.configure_sessions().unwrap();
    assert_eq!(base.sessions(), vec![DEFAULT_SESSION.to_string()]);
    // `crawldir` is the checkpoint directory of the specification.
    let checkpointed = CrawlSpec {
        start_urls: vec!["https://example.com/".into()],
        crawldir: Some(std::path::PathBuf::from("/tmp/rustscrapling-spider-test")),
        ..CrawlSpec::default()
    };
    let base = TemplateBase::new("checkpointed", checkpointed).unwrap();
    assert_eq!(
        base.spec().crawldir.as_deref(),
        Some(std::path::Path::new("/tmp/rustscrapling-spider-test"))
    );
}

#[tokio::test]
async fn session_set_routes_requests_by_sid_and_counts_them() {
    let default = TestFetcher::new(|request| Ok(page(request, 200, "<p>default</p>")));
    let browser = TestFetcher::new(|request| Ok(page(request, 200, "<p>browser</p>")));
    let sessions = SessionSet::new(
        vec![
            ("default".to_string(), default.clone()),
            ("browser".to_string(), browser.clone()),
        ],
        "default",
    )
    .unwrap();
    // Upstream `SessionManager.fetch`: an empty `sid` uses the default session.
    let implicit = sessions
        .fetch_request(&SpiderRequest::new("https://example.com/"))
        .await
        .unwrap();
    assert_eq!(implicit.body, "<p>default</p>");
    let explicit = sessions
        .fetch_request(&SpiderRequest::new("https://example.com/").sid("browser"))
        .await
        .unwrap();
    assert_eq!(explicit.body, "<p>browser</p>");
    assert_eq!(default.calls().len(), 1);
    assert_eq!(browser.calls().len(), 1);
    let counts = sessions.request_counts();
    assert_eq!(counts.get("default").copied(), Some(1));
    assert_eq!(counts.get("browser").copied(), Some(1));

    // Upstream raises when the id is not registered; the Rust error is typed.
    let unknown = sessions
        .fetch_request(&SpiderRequest::new("https://example.com/").sid("missing"))
        .await
        .unwrap_err();
    assert_eq!(unknown, SpiderFetchError::UnknownSession("missing".into()));
    assert!(
        unknown.to_string().contains("configure_sessions"),
        "{unknown}"
    );
    // A default that is not registered is refused when the set is built.
    assert!(SessionSet::new(vec![("only".to_string(), default.clone())], "default").is_err());
}

struct SidParser;

impl SpiderParser for SidParser {
    fn parse<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
        Box::pin(async move {
            if page.url.ends_with("/start") {
                Ok(vec![SpiderOutput::Request(
                    SpiderRequest::new("/second").sid("browser"),
                )])
            } else {
                Ok(Vec::new())
            }
        })
    }

    fn request_session(&self, request: &SpiderRequest) -> Option<String> {
        Some(if request.sid.is_empty() {
            DEFAULT_SESSION.to_string()
        } else {
            request.sid.clone()
        })
    }
}

#[tokio::test]
async fn crawl_reports_requests_per_session() {
    let fetcher = TestFetcher::new(|request| Ok(page(request, 200, "<p>ok</p>")));
    let spec = CrawlSpec {
        start_urls: vec!["https://example.com/start".into()],
        max_depth: 1,
        ..CrawlSpec::default()
    };
    let summary = crawl_with_parser(&spec, fetcher, &SidParser, |_| Ok(()))
        .await
        .unwrap();
    // The seed request carries no `sid`, so it uses the default session; the
    // follow-up names the browser session explicitly.
    assert_eq!(
        summary.sessions_requests_count.get(DEFAULT_SESSION),
        Some(&1)
    );
    assert_eq!(summary.sessions_requests_count.get("browser"), Some(&1));
}

// ---------------------------------------------------------------------------
// LinkExtractor (upstream tests/spiders/test_links.py)
// ---------------------------------------------------------------------------

const HTML_BASIC: &str = r#"<html><body>
  <a href="/posts/1">post 1</a>
  <a href="/posts/2">post 2</a>
  <a href="https://other.com/page">external</a>
  <a href="/about">about</a>
  <a href="mailto:x@example.com">mail</a>
  <a href="javascript:alert(1)">js</a>
  <a href="/file.pdf">pdf</a>
  <area href="/area-link">area</area>
  <link rel="stylesheet" href="/style.css">
</body></html>"#;

#[test]
fn link_extractor_extracts_default_tags_and_skips_binary_links() {
    let extractor = LinkExtractor::default();
    let urls = extractor
        .extract("https://example.com/page", HTML_BASIC)
        .unwrap();
    for expected in [
        "https://example.com/posts/1",
        "https://example.com/posts/2",
        "https://example.com/about",
        "https://example.com/area-link",
        "https://other.com/page",
    ] {
        assert!(urls.iter().any(|url| url.as_str() == expected), "{urls:?}");
    }
    assert!(!urls.iter().any(|url| url.starts_with("mailto:")));
    assert!(!urls.iter().any(|url| url.starts_with("javascript:")));
    assert!(!urls.iter().any(|url| url.ends_with(".pdf")));
    assert!(!urls.iter().any(|url| url.ends_with(".css")));

    let relative = extractor
        .extract("https://example.com/sub/", "<a href='foo/bar'>x</a>")
        .unwrap();
    assert_eq!(relative, ["https://example.com/sub/foo/bar"]);
    let matching_all = extractor
        .extract(
            "https://example.com/page",
            "<a href='/anything'>x</a><a href='/else'>y</a>",
        )
        .unwrap();
    assert_eq!(matching_all.len(), 2);
    assert!(IGNORED_EXTENSIONS.contains(&"pdf"));
}

#[test]
fn link_extractor_applies_allow_deny_and_domains() {
    let allow = LinkExtractor::new(LinkExtractorConfig {
        allow: vec!["/posts/".to_string()],
        ..LinkExtractorConfig::default()
    })
    .unwrap();
    let extracted = allow.extract("https://example.com/page", HTML_BASIC);
    assert_eq!(
        extracted.unwrap(),
        ["https://example.com/posts/1", "https://example.com/posts/2"]
    );

    let deny = LinkExtractor::new(LinkExtractorConfig {
        allow: vec!["/posts/".to_string()],
        deny: vec!["/posts/2".to_string()],
        ..LinkExtractorConfig::default()
    })
    .unwrap();
    let extracted = deny.extract("https://example.com/page", HTML_BASIC);
    assert_eq!(extracted.unwrap(), ["https://example.com/posts/1"]);

    let domains = LinkExtractor::new(LinkExtractorConfig {
        allow_domains: vec!["example.com".to_string()],
        ..LinkExtractorConfig::default()
    })
    .unwrap();
    let urls = domains
        .extract("https://example.com/page", HTML_BASIC)
        .unwrap();
    assert!(urls.iter().all(|url| url.contains("example.com")));
    assert!(!urls.iter().any(|url| url.contains("other.com")));
    let subdomains = domains
        .extract(
            "https://example.com/page",
            "<a href='https://api.example.com/x'>a</a><a href='https://other.com/y'>b</a>",
        )
        .unwrap();
    assert_eq!(subdomains, ["https://api.example.com/x"]);

    let denied = LinkExtractor::new(LinkExtractorConfig {
        deny_domains: vec!["other.com".to_string()],
        ..LinkExtractorConfig::default()
    })
    .unwrap();
    let urls = denied
        .extract("https://example.com/page", HTML_BASIC)
        .unwrap();
    assert!(!urls.iter().any(|url| url.contains("other.com")));
    assert!(urls
        .iter()
        .any(|url| url.as_str() == "https://example.com/posts/1"));
}

#[test]
fn link_extractor_canonicalizes_strips_and_dedupes() {
    let extractor = LinkExtractor::default();
    let sorted = extractor
        .extract("https://example.com/page", "<a href='/x?b=2&a=1'>x</a>")
        .unwrap();
    assert_eq!(sorted, ["https://example.com/x?a=1&b=2"]);
    let fragment = extractor
        .extract("https://example.com/page", "<a href='/x#section'>x</a>")
        .unwrap();
    assert_eq!(fragment, ["https://example.com/x"]);

    let keeping = LinkExtractor::new(LinkExtractorConfig {
        keep_fragment: true,
        ..LinkExtractorConfig::default()
    })
    .unwrap();
    let kept = keeping
        .extract("https://example.com/page", "<a href='/x#section'>x</a>")
        .unwrap();
    assert_eq!(kept, ["https://example.com/x#section"]);

    let raw = LinkExtractor::new(LinkExtractorConfig {
        canonicalize: false,
        ..LinkExtractorConfig::default()
    })
    .unwrap();
    let untouched = raw
        .extract("https://example.com/page", "<a href='/x?b=2&a=1#f'>x</a>")
        .unwrap();
    assert_eq!(untouched, ["https://example.com/x?b=2&a=1#f"]);

    let deduped = extractor
        .extract(
            "https://example.com/page",
            "<a href='/x'>a</a><a href='/x'>b</a><a href='/x?'>c</a>",
        )
        .unwrap();
    assert_eq!(deduped, ["https://example.com/x"]);
    let stripped = extractor
        .extract("https://example.com/page", "<a href='  /spaced  '>x</a>")
        .unwrap();
    assert_eq!(stripped, ["https://example.com/spaced"]);
    assert_eq!(
        canonical_url("https://example.com/x?", false).as_deref(),
        Some("https://example.com/x")
    );
}

#[test]
fn link_extractor_matches_applies_url_filters() {
    let allow = LinkExtractor::new(LinkExtractorConfig {
        allow: vec!["/posts/".to_string()],
        ..LinkExtractorConfig::default()
    })
    .unwrap();
    assert!(allow.matches("https://example.com/posts/1"));
    assert!(!allow.matches("https://example.com/about"));

    let deny = LinkExtractor::new(LinkExtractorConfig {
        deny: vec!["/admin".to_string()],
        ..LinkExtractorConfig::default()
    })
    .unwrap();
    assert!(!deny.matches("https://example.com/admin/x"));
    assert!(deny.matches("https://example.com/posts/1"));

    let domains = LinkExtractor::new(LinkExtractorConfig {
        allow_domains: vec!["example.com".to_string()],
        ..LinkExtractorConfig::default()
    })
    .unwrap();
    assert!(domains.matches("https://api.example.com/x"));
    assert!(!domains.matches("https://other.com/x"));

    let defaults = LinkExtractor::default();
    assert!(!defaults.matches("https://example.com/file.pdf"));
    assert!(defaults.matches("https://example.com/page"));
    assert!(!defaults.matches("mailto:x@example.com"));
    assert!(!defaults.matches("javascript:void(0)"));
    assert!(!defaults.matches("ftp://example.com/x"));

    let sorted = LinkExtractor::new(LinkExtractorConfig {
        allow: vec!["a=1&b=2$".to_string()],
        ..LinkExtractorConfig::default()
    })
    .unwrap();
    assert!(sorted.matches("https://example.com/x?b=2&a=1"));
}

#[test]
fn link_extractor_custom_tags_attrs_and_extension_set() {
    let stylesheet = "<link rel='stylesheet' href='/style.css'><a href='/page'>p</a>";
    let extractor = LinkExtractor::new(LinkExtractorConfig {
        tags: vec!["link".to_string()],
        deny_extensions: Some(Vec::new()),
        ..LinkExtractorConfig::default()
    })
    .unwrap();
    let urls = extractor
        .extract("https://example.com/page", stylesheet)
        .unwrap();
    assert_eq!(urls, ["https://example.com/style.css"]);

    let defaults = LinkExtractor::default();
    let binaries = defaults
        .extract(
            "https://example.com/page",
            "<a href='/a.pdf'>pdf</a><a href='/b.zip'>zip</a><a href='/c.png'>png</a><a href='/d'>ok</a>",
        )
        .unwrap();
    assert_eq!(binaries, ["https://example.com/d"]);
    let archive = defaults
        .extract(
            "https://example.com/page",
            "<a href='/dataset.tar.gz'>archive</a><a href='/d'>ok</a>",
        )
        .unwrap();
    assert_eq!(archive, ["https://example.com/d"]);

    let only_zip = LinkExtractor::new(LinkExtractorConfig {
        deny_extensions: Some(vec!["zip".to_string()]),
        ..LinkExtractorConfig::default()
    })
    .unwrap();
    let urls = only_zip
        .extract(
            "https://example.com/page",
            "<a href='/a.pdf'>pdf</a><a href='/b.zip'>zip</a>",
        )
        .unwrap();
    assert_eq!(urls, ["https://example.com/a.pdf"]);

    let compound = LinkExtractor::new(LinkExtractorConfig {
        deny_extensions: Some(vec!["tar.gz".to_string()]),
        ..LinkExtractorConfig::default()
    })
    .unwrap();
    assert!(!compound.matches("https://example.com/dataset.tar.gz"));
    assert!(compound.matches("https://example.com/dataset.gz"));
}

#[test]
fn link_extractor_restrict_selectors_scope_the_document() {
    let css = LinkExtractor::new(LinkExtractorConfig {
        restrict_css: vec!["main".to_string()],
        ..LinkExtractorConfig::default()
    })
    .unwrap();
    let urls = css
        .extract(
            "https://example.com/page",
            "<nav><a href='/nav'>n</a></nav><main><a href='/x'>x</a></main>",
        )
        .unwrap();
    assert_eq!(urls, ["https://example.com/x"]);

    let xpath = LinkExtractor::new(LinkExtractorConfig {
        restrict_xpath: vec!["//div".to_string()],
        ..LinkExtractorConfig::default()
    })
    .unwrap();
    let urls = xpath
        .extract(
            "https://example.com/page",
            "<div><a href='/x'>x</a></div><aside><a href='/y'>y</a></aside>",
        )
        .unwrap();
    assert_eq!(urls, ["https://example.com/x"]);

    let invalid = LinkExtractor::new(LinkExtractorConfig {
        allow: vec!["(".to_string()],
        ..LinkExtractorConfig::default()
    });
    assert!(matches!(invalid, Err(SpiderFetchError::InvalidRequest(_))));
}

// ---------------------------------------------------------------------------
// Spider hooks and stream (upstream tests/spiders/test_spider.py)
// ---------------------------------------------------------------------------

struct StreamParser {
    seen: Mutex<Vec<String>>,
}

impl SpiderParser for StreamParser {
    fn parse<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
        Box::pin(async move {
            self.seen.lock().unwrap().push(page.url.clone());
            let mut outputs = vec![SpiderOutput::Item(serde_json::json!({"page": page.url}))];
            if page.url.ends_with("/start") {
                outputs.push(SpiderOutput::Request(SpiderRequest::new("/next")));
            }
            Ok(outputs)
        })
    }
}

#[tokio::test]
async fn parser_receives_pages_and_streams_items() {
    let fetcher = TestFetcher::new(|request| Ok(page(request, 200, "<p>ok</p>")));
    let spec = CrawlSpec {
        start_urls: vec!["https://example.com/start".into()],
        max_depth: 1,
        ..CrawlSpec::default()
    };
    let parser = StreamParser {
        seen: Mutex::new(Vec::new()),
    };
    let mut events: Vec<String> = Vec::new();
    let summary = crawl_with_parser(&spec, fetcher.clone(), &parser, |event| {
        match event {
            SpiderEvent::Page(page) => events.push(format!("page:{}", page.url)),
            SpiderEvent::Item(item) => {
                let url = item["page"].as_str().unwrap_or_default();
                events.push(format!("item:{url}"));
            }
        }
        Ok(())
    })
    .await
    .unwrap();

    assert_eq!(summary.visited, 2);
    assert_eq!(summary.successful, 2);
    assert_eq!(summary.items_scraped, 2);
    // Items stream out while the crawl is still running.
    assert_eq!(events.len(), 4);
    assert_eq!(events[0], "page:https://example.com/start");
    assert_eq!(events[1], "item:https://example.com/start");
    assert_eq!(events[2], "page:https://example.com/next");
    assert_eq!(events[3], "item:https://example.com/next");
    assert_eq!(parser.seen.lock().unwrap().len(), 2);
    assert_eq!(fetcher.calls().len(), 2);
}

#[derive(Default)]
struct LifecycleParser {
    starts: Mutex<Vec<bool>>,
    closes: Mutex<usize>,
}

impl SpiderParser for LifecycleParser {
    fn parse<'a>(&'a self, _page: &'a CrawlItem) -> ParseFuture<'a> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn on_start<'a>(&'a self, resuming: bool) -> HookFuture<'a> {
        Box::pin(async move {
            self.starts.lock().unwrap().push(resuming);
            Ok(())
        })
    }

    fn on_close<'a>(&'a self) -> HookFuture<'a> {
        Box::pin(async move {
            *self.closes.lock().unwrap() += 1;
            Ok(())
        })
    }
}

#[tokio::test]
async fn on_start_reports_resumption_and_on_close_runs_once() {
    let temp = tempfile::tempdir().unwrap();
    let spec = CrawlSpec {
        start_urls: vec!["https://example.com/one".into()],
        max_depth: 0,
        crawldir: Some(temp.path().to_path_buf()),
        ..CrawlSpec::default()
    };
    let parser = LifecycleParser::default();
    let fetcher = TestFetcher::new(|request| Ok(page(request, 200, "<p>ok</p>")));
    crawl_with_parser(&spec, fetcher.clone(), &parser, |_| Ok(()))
        .await
        .unwrap();
    crawl_with_parser(&spec, fetcher.clone(), &parser, |_| Ok(()))
        .await
        .unwrap();

    assert_eq!(*parser.starts.lock().unwrap(), [false, true]);
    assert_eq!(*parser.closes.lock().unwrap(), 2);
    // The resumed run reused the checkpoint instead of fetching again.
    assert_eq!(fetcher.calls().len(), 1);
}

struct FailingParser {
    closes: Mutex<usize>,
}

impl SpiderParser for FailingParser {
    fn parse<'a>(&'a self, _page: &'a CrawlItem) -> ParseFuture<'a> {
        Box::pin(async { Err("parser exploded".to_string()) })
    }

    fn on_error<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
        Box::pin(async move {
            Err(format!(
                "giving up: {}",
                page.error.clone().unwrap_or_default()
            ))
        })
    }

    fn on_close<'a>(&'a self) -> HookFuture<'a> {
        Box::pin(async move {
            *self.closes.lock().unwrap() += 1;
            Ok(())
        })
    }
}

#[tokio::test]
async fn on_close_runs_after_a_failed_crawl() {
    let parser = FailingParser {
        closes: Mutex::new(0),
    };
    let fetcher = TestFetcher::new(|request| Ok(page(request, 200, "<p>ok</p>")));
    let spec = CrawlSpec {
        start_urls: vec!["https://example.com/one".into()],
        max_depth: 0,
        ..CrawlSpec::default()
    };
    let error = crawl_with_parser(&spec, fetcher, &parser, |_| Ok(()))
        .await
        .unwrap_err();
    assert!(error.contains("giving up: parser exploded"), "{error}");
    assert_eq!(*parser.closes.lock().unwrap(), 1);
}

#[derive(Default)]
struct ErrorParser {
    errors: Mutex<Vec<String>>,
}

impl SpiderParser for ErrorParser {
    fn parse<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
        Box::pin(async move {
            if page.url.ends_with("/bad-parse") {
                return Err("parse failed".to_string());
            }
            Ok(vec![SpiderOutput::Item(
                serde_json::json!({"page": page.url}),
            )])
        })
    }

    fn on_error<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
        Box::pin(async move {
            self.errors
                .lock()
                .unwrap()
                .push(page.error.clone().unwrap_or_default());
            Ok(Vec::new())
        })
    }
}

#[tokio::test]
async fn on_error_receives_fetch_and_parse_failures() {
    let fetcher = TestFetcher::new(|request| {
        if request.url.ends_with("/bad-fetch") {
            return Err(SpiderFetchError::Backend("connection refused".into()));
        }
        Ok(page(request, 200, "<p>ok</p>"))
    });
    let spec = CrawlSpec {
        start_urls: vec![
            "https://example.com/bad-fetch".into(),
            "https://example.com/bad-parse".into(),
        ],
        max_depth: 0,
        concurrency: 1,
        ..CrawlSpec::default()
    };
    let parser = ErrorParser::default();
    let summary = crawl_with_parser(&spec, fetcher, &parser, |_| Ok(()))
        .await
        .unwrap();
    let errors = parser.errors.lock().unwrap().clone();
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(errors
        .iter()
        .any(|error| error.contains("connection refused")));
    assert!(errors.iter().any(|error| error == "parse failed"));
    assert_eq!(summary.parse_errors, 1);
    assert_eq!(summary.failed, 1);
}

struct ItemFilter;

impl SpiderParser for ItemFilter {
    fn parse<'a>(&'a self, _page: &'a CrawlItem) -> ParseFuture<'a> {
        Box::pin(async {
            Ok(vec![
                SpiderOutput::Item(serde_json::json!({"keep": true})),
                SpiderOutput::Item(serde_json::json!({"drop": true})),
            ])
        })
    }

    fn on_scraped_item(&self, item: serde_json::Value) -> Option<serde_json::Value> {
        if item.get("drop").is_some() {
            return None;
        }
        Some(serde_json::json!({"kept": item}))
    }
}

#[tokio::test]
async fn on_scraped_item_transforms_and_drops_items() {
    let fetcher = TestFetcher::new(|request| Ok(page(request, 200, "<p>ok</p>")));
    let spec = CrawlSpec {
        start_urls: vec!["https://example.com/one".into()],
        max_depth: 0,
        ..CrawlSpec::default()
    };
    let mut items = Vec::new();
    let summary = crawl_with_parser(&spec, fetcher, &ItemFilter, |event| {
        if let SpiderEvent::Item(item) = event {
            items.push(item.clone());
        }
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(summary.items_scraped, 1);
    assert_eq!(summary.items_dropped, 1);
    assert_eq!(items, [serde_json::json!({"kept": {"keep": true}})]);
}

#[test]
fn blocked_status_matches_upstream_codes() {
    for status in [401, 403, 407, 429, 444, 500, 502, 503, 504] {
        assert!(blocked_status(status), "{status}");
    }
    for status in [200, 201, 204, 301, 302, 404] {
        assert!(!blocked_status(status), "{status}");
    }
    assert_eq!(BLOCKED_CODES, [401, 403, 407, 429, 444, 500, 502, 503, 504]);
}

struct BlockingParser {
    blocked: Vec<u16>,
    statuses: Mutex<Vec<u16>>,
    retries: Mutex<Vec<(u32, i32)>>,
}

impl BlockingParser {
    fn new(blocked: &[u16]) -> Self {
        Self {
            blocked: blocked.to_vec(),
            statuses: Mutex::new(Vec::new()),
            retries: Mutex::new(Vec::new()),
        }
    }
}

impl SpiderParser for BlockingParser {
    fn parse<'a>(&'a self, _page: &'a CrawlItem) -> ParseFuture<'a> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn is_blocked(&self, status: u16) -> bool {
        self.statuses.lock().unwrap().push(status);
        self.blocked.contains(&status)
    }

    fn retry_blocked_request(&self, request: SpiderRequest, _status: u16) -> SpiderRequest {
        self.retries
            .lock()
            .unwrap()
            .push((request.retry_count, request.priority));
        request
    }
}

#[tokio::test]
async fn blocked_responses_retry_with_lower_priority() {
    let attempts = Arc::new(Mutex::new(0usize));
    let counter = Arc::clone(&attempts);
    let fetcher = TestFetcher::new(move |request| {
        let mut attempts = counter.lock().unwrap();
        *attempts += 1;
        let status = if *attempts <= 2 { 429 } else { 200 };
        Ok(page(request, status, "<p>ok</p>"))
    });
    let spec = CrawlSpec {
        start_urls: vec!["https://example.com/one".into()],
        max_depth: 0,
        max_blocked_retries: 3,
        ..CrawlSpec::default()
    };
    let parser = BlockingParser::new(&[429]);
    let summary = crawl_with_parser(&spec, fetcher.clone(), &parser, |_| Ok(()))
        .await
        .unwrap();

    assert_eq!(summary.successful, 1);
    assert_eq!(summary.failed, 0);
    assert_eq!(summary.blocked_requests, 2);
    assert_eq!(summary.retries, 2);
    let calls = fetcher.calls();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[1].retry_count, 1);
    assert_eq!(calls[1].priority, -1);
    assert!(calls[1].dont_filter);
    assert_eq!(calls[2].retry_count, 2);
    assert_eq!(calls[2].priority, -2);
    assert_eq!(*parser.retries.lock().unwrap(), vec![(1, -1), (2, -2)]);
}

#[tokio::test]
async fn blocked_retries_stop_at_the_configured_maximum() {
    let fetcher = TestFetcher::new(|request| Ok(page(request, 503, "<p>busy</p>")));
    let spec = CrawlSpec {
        start_urls: vec!["https://example.com/one".into()],
        max_depth: 0,
        max_blocked_retries: 1,
        ..CrawlSpec::default()
    };
    let parser = BlockingParser::new(&[503]);
    let summary = crawl_with_parser(&spec, fetcher.clone(), &parser, |_| Ok(()))
        .await
        .unwrap();
    assert_eq!(fetcher.calls().len(), 2);
    assert_eq!(summary.blocked_requests, 2);
    assert_eq!(summary.retries, 1);
    assert_eq!(summary.failed, 1);
    // The blocked page never reaches `parse`.
    assert_eq!(parser.statuses.lock().unwrap().len(), 2);
}

// ---------------------------------------------------------------------------
// CrawlResult (upstream tests/spiders/test_result.py)
// ---------------------------------------------------------------------------

struct ItemParser;

impl SpiderParser for ItemParser {
    fn parse<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
        Box::pin(async move {
            Ok(vec![SpiderOutput::Item(
                serde_json::json!({"page": page.url}),
            )])
        })
    }
}

#[tokio::test]
async fn completed_crawl_collects_items_and_reports_completion() {
    let fetcher = TestFetcher::new(|request| Ok(page(request, 200, "<p>ok</p>")));
    let spec = CrawlSpec {
        start_urls: vec![
            "https://example.com/one".into(),
            "https://example.com/two".into(),
        ],
        max_depth: 0,
        concurrency: 1,
        ..CrawlSpec::default()
    };
    let result = crawl_collected(&spec, fetcher, &ItemParser).await.unwrap();
    assert!(result.completed());
    assert!(!result.paused);
    assert!(!result.is_empty());
    assert_eq!(result.len(), 2);
    assert_eq!(result.iter().count(), 2);
    let collected: Vec<serde_json::Value> = result.iter().cloned().collect();
    assert_eq!(
        collected,
        [
            serde_json::json!({"page": "https://example.com/one"}),
            serde_json::json!({"page": "https://example.com/two"})
        ]
    );
    assert_eq!(result.summary.items_scraped, 2);
    assert_eq!(result.summary.visited, 2);
}

#[tokio::test]
async fn paused_crawl_reports_incomplete_result() {
    let temp = tempfile::tempdir().unwrap();
    let spec = CrawlSpec {
        start_urls: vec![
            "https://example.com/one".into(),
            "https://example.com/two".into(),
        ],
        max_depth: 0,
        concurrency: 1,
        crawldir: Some(temp.path().to_path_buf()),
        ..CrawlSpec::default()
    };
    let control = CrawlControl::new();
    control.request_pause();
    let fetcher = TestFetcher::new(|request| Ok(page(request, 200, "<p>ok</p>")));
    let result = crawl_collected_with_control(&spec, fetcher.clone(), &ItemParser, &control)
        .await
        .unwrap();
    assert!(!result.completed());
    assert!(result.paused);
    assert!(result.is_empty());
    assert_eq!(result.summary.remaining, 2);
    assert!(fetcher.calls().is_empty());
    assert!(temp.path().join("crawl-state.json").is_file());

    let resumed = crawl_collected(&spec, fetcher.clone(), &ItemParser)
        .await
        .unwrap();
    assert!(resumed.completed());
    assert_eq!(resumed.len(), 2);
    assert_eq!(fetcher.calls().len(), 2);
}

// ---------------------------------------------------------------------------
// Spider start/pause/stats and the engine (upstream test_engine.py)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn start_urls_seed_depth_zero_requests() {
    let fetcher = TestFetcher::new(|request| Ok(page(request, 200, "<p>ok</p>")));
    let spec = CrawlSpec {
        start_urls: vec![
            "https://example.com/1".into(),
            "https://example.com/2#frag".into(),
            "https://example.com/1".into(),
        ],
        max_depth: 0,
        concurrency: 1,
        ..CrawlSpec::default()
    };
    let mut depths = Vec::new();
    let summary = crawl(&spec, fetcher.clone(), |item| {
        depths.push(item.depth);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(summary.successful, 2);
    assert_eq!(depths, [0, 0]);
    let mut urls: Vec<String> = fetcher
        .calls()
        .into_iter()
        .map(|request| request.url)
        .collect();
    urls.sort();
    assert_eq!(urls, ["https://example.com/1", "https://example.com/2"]);
}

#[tokio::test]
async fn crawl_spec_initialization_configures_bounds_and_checkpoints() {
    let fetcher = TestFetcher::new(|request| Ok(page(request, 200, "<p>ok</p>")));
    let error = crawl(&CrawlSpec::default(), fetcher.clone(), |_| Ok(()))
        .await
        .unwrap_err();
    assert!(error.contains("start_urls must not be empty"), "{error}");
    let invalid = CrawlSpec::from_toml("start_urls=['https://example.com']\nconcurrency=0");
    assert!(invalid.unwrap_err().contains("concurrency must be 1..=64"));

    let temp = tempfile::tempdir().unwrap();
    let spec = CrawlSpec {
        start_urls: vec!["https://example.com/x".into()],
        max_depth: 0,
        crawldir: Some(temp.path().to_path_buf()),
        ..CrawlSpec::default()
    };
    crawl(&spec, fetcher, |_| Ok(())).await.unwrap();
    assert!(temp.path().join("crawl-state.json").is_file());
}

#[tokio::test]
async fn engine_initialization_applies_spec_settings() {
    let fetcher = TestFetcher::new(|request| {
        if request.url.ends_with("/robots.txt") {
            return Ok(FetchPage {
                status: 200,
                url: request.url.clone(),
                content_type: "text/plain".to_string(),
                body: "User-agent: *\nDisallow: /private\n".to_string(),
                headers: BTreeMap::new(),
            });
        }
        let body = "<a href='/private'>p</a><a href='https://outside.example/x'>o</a>";
        Ok(page(request, 200, body))
    });
    let spec = CrawlSpec {
        start_urls: vec!["https://example.com/start".into()],
        allowed_domains: vec!["example.com".to_string()],
        obey_robots: true,
        max_depth: 1,
        concurrency: 1,
        ..CrawlSpec::default()
    };
    let summary = crawl(&spec, fetcher.clone(), |_| Ok(())).await.unwrap();
    assert_eq!(summary.robots_disallowed, 1);
    assert_eq!(summary.failed, 1);
    assert_eq!(summary.visited, 2);
    let calls = fetcher.calls();
    assert_eq!(calls.len(), 2);
    assert!(calls
        .iter()
        .any(|request| request.url.ends_with("/robots.txt")));
    assert!(!calls
        .iter()
        .any(|request| request.url.contains("outside.example")));
}

#[tokio::test]
async fn crawl_summary_exposes_upstream_counters() {
    struct CountingParser;

    impl SpiderParser for CountingParser {
        fn parse<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
            Box::pin(async move {
                if !page.url.ends_with("/ok") {
                    return Ok(Vec::new());
                }
                Ok(vec![
                    SpiderOutput::Request(SpiderRequest::new("https://elsewhere.example/x")),
                    SpiderOutput::Item(serde_json::json!({"page": page.url})),
                    SpiderOutput::Item(serde_json::json!({"drop": true})),
                ])
            })
        }

        fn on_scraped_item(&self, item: serde_json::Value) -> Option<serde_json::Value> {
            if item.get("drop").is_some() {
                return None;
            }
            Some(item)
        }
    }

    let fetcher = TestFetcher::new(|request| {
        if request.url.ends_with("/blocked") {
            return Ok(page(request, 403, "<p>denied</p>"));
        }
        Ok(page(request, 200, "<p>ok</p>"))
    });
    let spec = CrawlSpec {
        start_urls: vec![
            "https://example.com/ok".into(),
            "https://example.com/blocked".into(),
        ],
        allowed_domains: vec!["example.com".to_string()],
        max_depth: 1,
        concurrency: 1,
        ..CrawlSpec::default()
    };
    let summary = crawl_with_parser(&spec, fetcher, &CountingParser, |_| Ok(()))
        .await
        .unwrap();
    assert_eq!(summary.visited, 2);
    assert_eq!(summary.successful, 1);
    assert_eq!(summary.failed, 1);
    assert_eq!(summary.remaining, 0);
    assert_eq!(summary.items_scraped, 1);
    assert_eq!(summary.items_dropped, 1);
    assert_eq!(summary.offsite_requests, 1);
    assert_eq!(summary.blocked_requests, 1);
    assert_eq!(summary.robots_disallowed, 0);
    assert_eq!(summary.parse_errors, 0);
    assert!(!summary.paused);
}

#[tokio::test]
async fn paused_crawl_saves_a_checkpoint_and_resumes() {
    let temp = tempfile::tempdir().unwrap();
    let spec = CrawlSpec {
        start_urls: vec![
            "https://example.com/one".into(),
            "https://example.com/two".into(),
        ],
        max_depth: 0,
        concurrency: 1,
        crawldir: Some(temp.path().to_path_buf()),
        ..CrawlSpec::default()
    };
    let control = CrawlControl::new();
    let fetcher = TestFetcher::new(|request| Ok(page(request, 200, "<p>ok</p>")));
    let summary = crawl_with_control(&spec, fetcher.clone(), &control, |_| {
        control.request_pause();
        Ok(())
    })
    .await
    .unwrap();
    assert!(summary.paused);
    assert_eq!(summary.visited, 1);
    assert_eq!(summary.remaining, 1);
    assert_eq!(fetcher.calls().len(), 1);

    let resumed = crawl(&spec, fetcher.clone(), |_| Ok(())).await.unwrap();
    assert!(!resumed.paused);
    assert_eq!(resumed.visited, 2);
    assert_eq!(resumed.successful, 1);
    assert_eq!(fetcher.calls().len(), 2);
}

#[tokio::test]
async fn forced_stop_ends_the_crawl_immediately() {
    let spec = CrawlSpec {
        start_urls: vec![
            "https://example.com/1".into(),
            "https://example.com/2".into(),
            "https://example.com/3".into(),
        ],
        max_depth: 0,
        concurrency: 1,
        ..CrawlSpec::default()
    };
    let control = CrawlControl::new();
    let fetcher = TestFetcher::new(|request| Ok(page(request, 200, "<p>ok</p>")));
    let summary = crawl_with_control(&spec, fetcher.clone(), &control, |_| {
        control.request_pause();
        control.request_pause();
        Ok(())
    })
    .await
    .unwrap();
    assert!(!summary.paused);
    assert_eq!(summary.successful, 1);
    assert_eq!(summary.remaining, 2);
    assert_eq!(fetcher.calls().len(), 1);
    assert!(control.force_stop());
}

#[test]
fn pause_requests_are_graceful_before_they_force() {
    let control = CrawlControl::new();
    assert!(!control.pause_requested());
    assert!(!control.force_stop());
    control.request_pause();
    assert!(control.pause_requested());
    assert!(!control.force_stop());
    control.request_pause();
    assert!(control.force_stop());
    // A third call is a no-op.
    control.request_pause();
    assert!(control.force_stop());
}

// ---------------------------------------------------------------------------
// Force-stop checkpoint preservation
// (upstream tests/spiders/test_force_stop_checkpoint.py)
// ---------------------------------------------------------------------------

type DelayFn = Arc<dyn Fn(&str) -> std::time::Duration + Send + Sync>;

/// Loopback HTTP/1.1 server. Every request path is recorded before the
/// configured delay, so a client cancelled mid-flight is still visible, and the
/// delay itself is what keeps a request in flight when the crawl is stopped.
struct Loopback {
    base: String,
    seen: Arc<Mutex<Vec<String>>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Loopback {
    fn start(delays: DelayFn) -> Self {
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, Ordering};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let seen = Arc::clone(&seen);
            let stop = Arc::clone(&stop);
            let delays = Arc::clone(&delays);
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let seen = Arc::clone(&seen);
                            let delays = Arc::clone(&delays);
                            std::thread::spawn(move || serve(stream, seen, delays));
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            })
        };
        Self {
            base: format!("http://{addr}"),
            seen,
            stop,
            thread: Some(thread),
        }
    }

    fn hits(&self, path: &str) -> usize {
        let seen = self.seen.lock().unwrap();
        seen.iter()
            .filter(|request| request.as_str() == path)
            .count()
    }

    /// Wait until `path` was requested at least `count` times.
    fn wait_for(&self, path: &str, count: usize) -> usize {
        for _ in 0..400 {
            let hits = self.hits(path);
            if hits >= count {
                return hits;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        self.hits(path)
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn serve(mut stream: std::net::TcpStream, seen: Arc<Mutex<Vec<String>>>, delays: DelayFn) {
    use std::io::{BufRead, BufReader, Write};
    let Ok(clone) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(clone);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() {
        return;
    }
    loop {
        let mut header = String::new();
        match reader.read_line(&mut header) {
            Ok(0) | Err(_) => break,
            Ok(_) if header == "\r\n" => break,
            Ok(_) => {}
        }
    }
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .to_string();
    seen.lock().unwrap().push(path.clone());
    std::thread::sleep(delays(&path));
    let body = "<html><body>ok</body></html>";
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

/// Blocking loopback client, run on the blocking pool so the crawl stays async.
struct LoopbackFetcher;

impl Fetcher for LoopbackFetcher {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move {
            let url = url.to_string();
            tokio::task::spawn_blocking(move || loopback_get(&url))
                .await
                .map_err(|error| error.to_string())?
        })
    }
}

fn loopback_get(url: &str) -> Result<FetchPage, String> {
    use std::io::{Read, Write};
    let rest = url
        .strip_prefix("http://")
        .ok_or("the loopback fetcher only speaks http")?;
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    let mut stream = std::net::TcpStream::connect(authority).map_err(|error| error.to_string())?;
    let request = format!("GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .map_err(|error| error.to_string())?;
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .map_err(|error| error.to_string())?;
    let (head, body) = response
        .split_once("\r\n\r\n")
        .ok_or("malformed loopback response")?;
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or("malformed loopback status line")?;
    Ok(FetchPage {
        status,
        url: url.to_string(),
        content_type: "text/html".to_string(),
        body: body.to_string(),
        headers: BTreeMap::new(),
    })
}

/// Upstream regression: a forced stop must keep every dispatched request in
/// the checkpoint. The old frontier also wrote them into `visited`, so the next
/// run dropped them and the page was lost.
#[tokio::test]
async fn forced_stop_keeps_inflight_requests_for_the_next_run() {
    let delays: DelayFn = Arc::new(|path| {
        if path == "/slow" {
            std::time::Duration::from_millis(300)
        } else {
            std::time::Duration::ZERO
        }
    });
    let server = Loopback::start(delays);
    let temp = tempfile::tempdir().unwrap();
    let spec = CrawlSpec {
        start_urls: vec![
            format!("{}/slow", server.base),
            format!("{}/fast", server.base),
        ],
        max_depth: 0,
        concurrency: 2,
        crawldir: Some(temp.path().to_path_buf()),
        ..CrawlSpec::default()
    };
    let fetcher: Arc<dyn Fetcher> = Arc::new(LoopbackFetcher);
    let control = CrawlControl::new();
    let summary = crawl_with_control(&spec, Arc::clone(&fetcher), &control, |item| {
        if item.url.ends_with("/fast") {
            // Two Ctrl+C presses: the second one forces an immediate stop while
            // `/slow` is still in flight.
            control.request_pause();
            control.request_pause();
        }
        Ok(())
    })
    .await
    .unwrap();
    assert!(control.force_stop());
    assert_eq!(server.wait_for("/slow", 1), 1);
    assert_eq!(server.wait_for("/fast", 1), 1);
    assert_eq!(summary.successful, 1);

    let resumed = crawl(&spec, Arc::clone(&fetcher), |_| Ok(()))
        .await
        .unwrap();
    assert_eq!(
        server.wait_for("/slow", 2),
        2,
        "an in-flight request is fetched again instead of being lost"
    );
    assert_eq!(resumed.successful, 1);
    assert_eq!(server.hits("/fast"), 1);
    assert_eq!(summary.remaining, 1, "the frontier still holds /slow");
    assert!(summary.paused);
}

// ---------------------------------------------------------------------------
// Checkpoint migration and validation
// ---------------------------------------------------------------------------

/// A `crawl-state.json` written before request fingerprints used URL-only
/// hashes and had no format marker. Resuming it must not refetch its pages.
#[tokio::test]
async fn legacy_checkpoint_hashes_still_deduplicate_after_resume() {
    let temp = tempfile::tempdir().unwrap();
    let spec = CrawlSpec {
        start_urls: vec!["https://example.com/two".into()],
        max_depth: 1,
        concurrency: 1,
        crawldir: Some(temp.path().to_path_buf()),
        ..CrawlSpec::default()
    };
    let legacy_hash = rustscrapling_spider::legacy_checkpoint_hash("https://example.com/one");
    let state = serde_json::json!({
        "visited_hashes": [legacy_hash.clone()],
        "queue": [["https://example.com/two", 0]],
    });
    let state_path = temp.path().join("crawl-state.json");
    std::fs::write(&state_path, serde_json::to_vec(&state).unwrap()).unwrap();

    let fetcher = TestFetcher::new(|request| Ok(page(request, 200, "<a href='/one'>one</a>")));
    let backend: Arc<dyn Fetcher> = fetcher.clone();
    let summary = crawl(&spec, backend, |_| Ok(())).await.unwrap();
    assert_eq!(summary.successful, 1);
    let requested: Vec<String> = fetcher
        .calls()
        .into_iter()
        .map(|request| request.url)
        .collect();
    assert_eq!(requested, ["https://example.com/two"]);

    // The rewritten checkpoint marks the new format and keeps the legacy hash
    // so those URLs stay filtered on later resumes.
    let rewritten: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
    assert_eq!(rewritten["fingerprint_format"], "request-v1");
    assert_eq!(
        rewritten["legacy_visited_hashes"],
        serde_json::json!([legacy_hash])
    );

    let backend: Arc<dyn Fetcher> = fetcher.clone();
    let repeated = crawl(&spec, backend, |_| panic!("must not refetch"))
        .await
        .unwrap();
    assert_eq!(repeated.successful, 0);
}

/// Write `raw` as the checkpoint and return the error the crawl reports.
async fn checkpoint_error(spec: &CrawlSpec, state: &std::path::Path, raw: &str) -> String {
    std::fs::write(state, raw.as_bytes()).unwrap();
    let fetcher = TestFetcher::new(|request| Ok(page(request, 200, "")));
    let backend: Arc<dyn Fetcher> = fetcher.clone();
    let error = crawl(spec, backend, |_| Ok(())).await.unwrap_err();
    assert!(fetcher.calls().is_empty());
    error
}

/// Malformed or hostile checkpoints are reported, never silently restarted.
#[tokio::test]
async fn corrupt_checkpoints_fail_with_explicit_messages() {
    let temp = tempfile::tempdir().unwrap();
    let spec = CrawlSpec {
        start_urls: vec!["https://example.com/one".into()],
        crawldir: Some(temp.path().to_path_buf()),
        ..CrawlSpec::default()
    };
    let state = temp.path().join("crawl-state.json");

    let malformed_hash = r#"{"visited_hashes": ["not-a-hash"], "queue": []}"#;
    let error = checkpoint_error(&spec, &state, malformed_hash).await;
    assert!(error.contains("malformed visited hash"), "{error}");

    let bad_url = r#"{"visited_hashes": [], "queue": [["not a url", 0]]}"#;
    let error = checkpoint_error(&spec, &state, bad_url).await;
    assert!(error.contains("invalid URL"), "{error}");

    let too_deep = r#"{"visited_hashes": [], "queue": [["https://example.com/one", 9]]}"#;
    let error = checkpoint_error(&spec, &state, too_deep).await;
    assert!(error.contains("deeper than max_depth"), "{error}");

    let unknown_format = r#"{"fingerprint_format": "v9", "visited_hashes": [], "queue": []}"#;
    let error = checkpoint_error(&spec, &state, unknown_format).await;
    let message = "unsupported crawl state fingerprint format";
    assert!(error.contains(message), "{error}");

    let missing_queue = r#"{"visited_hashes": []}"#;
    let error = checkpoint_error(&spec, &state, missing_queue).await;
    assert!(error.contains("invalid crawl state"), "{error}");
}

// ---------------------------------------------------------------------------
// LinkExtractor.restrict_css / restrict_xpath (upstream tests/spiders/test_links.py)
// ---------------------------------------------------------------------------

fn restricted(css: &[&str], xpath: &[&str]) -> LinkExtractor {
    LinkExtractor::new(LinkExtractorConfig {
        restrict_css: css.iter().map(|value| (*value).to_string()).collect(),
        restrict_xpath: xpath.iter().map(|value| (*value).to_string()).collect(),
        ..LinkExtractorConfig::upstream_defaults()
    })
    .unwrap()
}

#[test]
fn link_extractor_restrict_css_scopes_extraction() {
    let html = r#"
        <html><body>
            <nav><a href="/nav-link">n</a></nav>
            <main><a href="/main-link">m</a></main>
        </body></html>
        "#;
    let urls = restricted(&["main"], &[])
        .extract("https://example.com/", html)
        .unwrap();
    assert_eq!(urls, ["https://example.com/main-link"]);
}

#[test]
fn link_extractor_restrict_xpath_scopes_extraction() {
    let html = r#"
        <html><body>
            <div id="header"><a href="/h">h</a></div>
            <div id="content"><a href="/c">c</a></div>
        </body></html>
        "#;
    let urls = restricted(&[], &["//div[@id=\"content\"]"])
        .extract("https://example.com/", html)
        .unwrap();
    assert_eq!(urls, ["https://example.com/c"]);
}

#[test]
fn link_extractor_restrict_matches_the_link_itself() {
    let html = r#"
        <html><body>
            <div id="nav"><a class="next" href="/next">next</a></div>
            <a class="other" href="/other">other</a>
        </body></html>
        "#;
    assert_eq!(
        restricted(&["a.next"], &[])
            .extract("https://example.com/", html)
            .unwrap(),
        ["https://example.com/next"]
    );
    assert_eq!(
        restricted(&[], &["//a[@class=\"next\"]"])
            .extract("https://example.com/", html)
            .unwrap(),
        ["https://example.com/next"]
    );
}

#[test]
fn link_extractor_restrict_container_and_link_keep_order_without_duplicates() {
    let html = r#"
        <html><body>
            <div id="nav"><a href="/first">first</a><a class="next" href="/next">next</a></div>
            <a href="/outer"><area href="/inner"></a>
        </body></html>
        "#;
    assert_eq!(
        restricted(&["#nav"], &[])
            .extract("https://example.com/", html)
            .unwrap(),
        ["https://example.com/first", "https://example.com/next"]
    );
    // The matched <a> contributes its own link, then the links inside it.
    assert_eq!(
        restricted(&["a[href='/outer']"], &[])
            .extract("https://example.com/", html)
            .unwrap(),
        ["https://example.com/outer", "https://example.com/inner"]
    );
    // A container and the links inside it are both matched; each link once.
    assert_eq!(
        restricted(&["#nav, #nav a"], &[])
            .extract("https://example.com/", html)
            .unwrap(),
        ["https://example.com/first", "https://example.com/next"]
    );
}

#[test]
fn link_extractor_restrict_matching_nothing_extracts_nothing() {
    let html = r#"
        <html><body>
            <nav><a href="/nav-link">n</a></nav>
            <main><a href="/main-link">m</a></main>
        </body></html>
        "#;
    assert!(restricted(&[".pagination"], &[])
        .extract("https://example.com/", html)
        .unwrap()
        .is_empty());
    assert!(restricted(&[], &["//div[@class=\"pagination\"]"])
        .extract("https://example.com/", html)
        .unwrap()
        .is_empty());
    assert!(restricted(&[".pagination"], &["//aside"])
        .extract("https://example.com/", html)
        .unwrap()
        .is_empty());
}

#[test]
fn link_extractor_restrict_rejects_invalid_expressions() {
    assert!(matches!(
        restricted(&["["], &[]).extract("https://example.com/", "<html></html>"),
        Err(SpiderFetchError::InvalidRequest(
            "invalid restrict_css selector"
        ))
    ));
    assert!(matches!(
        restricted(&[], &["//["]).extract("https://example.com/", "<html></html>"),
        Err(SpiderFetchError::InvalidRequest(
            "invalid restrict_xpath expression"
        ))
    ));
}
