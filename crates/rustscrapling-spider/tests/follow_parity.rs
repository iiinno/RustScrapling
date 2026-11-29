//! Ports of the upstream `Response.follow` expectations across the crate
//! boundary (`tests/spiders/test_request.py::TestResponseFollow`):
//! `rustscrapling_fetch::response::Response::follow` produces the next
//! request, `SpiderRequest::try_from` builds the spider request, and
//! `CrawlItem::response` restores the upstream callback input
//! (`response.request`).
//!
//! Every fetcher here is deterministic and answers from a closure; the crawl
//! test only uses `example.com` URLs the mock serves, so nothing reaches the
//! network.

use rustscrapling_fetch::response::{FollowOptions, RequestContext, Response};
use rustscrapling_spider::{
    crawl_with_parser, CrawlItem, CrawlSpec, FetchFuture, FetchPage, Fetcher, ParseFuture,
    RequestFetchFuture, SpiderOutput, SpiderParser, SpiderRequest,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

type Handler = Box<dyn Fn(&SpiderRequest) -> Result<FetchPage, String> + Send + Sync>;

/// Deterministic fetcher: answers from a closure and records every request.
struct TestFetcher {
    handler: Handler,
    calls: Mutex<Vec<SpiderRequest>>,
}

impl TestFetcher {
    fn new<F>(handler: F) -> Arc<Self>
    where
        F: Fn(&SpiderRequest) -> Result<FetchPage, String> + Send + Sync + 'static,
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
            (self.handler)(&request)
        })
    }

    fn fetch_request<'a>(&'a self, request: &'a SpiderRequest) -> RequestFetchFuture<'a> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(request.clone());
            (self.handler)(request).map_err(rustscrapling_spider::SpiderFetchError::Backend)
        })
    }
}

fn page(request: &SpiderRequest, body: &str) -> Result<FetchPage, String> {
    Ok(FetchPage {
        status: 200,
        url: request.url.clone(),
        content_type: "text/html".to_string(),
        body: body.to_string(),
        headers: BTreeMap::new(),
    })
}

/// The upstream callback input: the page as a `Response` carrying the request
/// that produced it.
fn page_response(url: &str, body: &str, origin: &SpiderRequest) -> Response {
    let item = CrawlItem {
        url: url.to_string(),
        depth: 0,
        status: Some(200),
        links: Vec::new(),
        error: None,
        body: Some(body.to_string()),
        callback: origin.callback.clone(),
        meta: origin.meta.clone(),
    };
    item.response(origin).expect("the page builds a response")
}

fn kwargs_of(value: Value) -> BTreeMap<String, Value> {
    value
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

#[test]
fn follow_context_folds_headers_and_cookies_into_the_session_arguments() {
    // Upstream keeps `headers` and `cookies` among `Request._session_kwargs`,
    // where `follow` inherits them; the spider models them as fields.
    let request = SpiderRequest::new("https://example.com/login")
        .sid("default")
        .callback("detail")
        .priority(4)
        .header("X-Token", "abc")
        .cookie("session", "abc")
        .meta("page", json!(1))
        .session_kwarg("proxy", json!("http://proxy:8080"));

    let context = request.follow_context();
    assert_eq!(context.url, "https://example.com/login");
    assert_eq!(context.sid, "default");
    assert_eq!(context.callback.as_deref(), Some("detail"));
    assert_eq!(context.priority, 4);
    assert_eq!(
        serde_json::to_value(&context.meta).unwrap(),
        json!({"page": 1})
    );
    assert_eq!(
        serde_json::to_value(&context.session_kwargs).unwrap(),
        json!({
            "headers": {"X-Token": "abc"},
            "cookies": {"session": "abc"},
            "proxy": "http://proxy:8080",
        })
    );

    // An explicit session argument wins over the modelled field, so a request
    // that set it on purpose keeps that value.
    let explicit = SpiderRequest::new("https://example.com/login")
        .header("X-Token", "abc")
        .session_kwarg("headers", json!({"X-Other": "1"}));
    assert_eq!(
        explicit.follow_context().session_kwargs.get("headers"),
        Some(&json!({"X-Other": "1"}))
    );
}

#[test]
fn a_followed_request_is_a_plain_get_with_the_referer() {
    let origin = SpiderRequest::new("https://example.com/login")
        .method("POST")
        .body("q=1")
        .param("page", json!("1"))
        .header("X-Token", "abc")
        .header("Content-Length", "3")
        .sid("detail")
        .callback("detail")
        .priority(5)
        .meta("page", json!(1));
    let response = page_response("https://example.com/login", "<html></html>", &origin);

    let followed = SpiderRequest::try_from(
        response
            .follow("/detail?id=2", FollowOptions::default())
            .unwrap(),
    )
    .unwrap();

    assert_eq!(followed.url, "https://example.com/detail?id=2");
    // method/data/json/params are never inherited (upstream
    // `_NON_INHERITABLE_KWARGS`), so the link is a plain GET.
    assert_eq!(followed.method, "GET");
    assert!(followed.body.is_none());
    assert!(followed.params.is_empty());
    assert_eq!(followed.sid, "detail");
    assert_eq!(followed.callback.as_deref(), Some("detail"));
    assert_eq!(followed.priority, 5);
    assert!(!followed.dont_filter);
    assert_eq!(followed.meta.get("page"), Some(&json!(1)));
    // The referer flow lands in the headers the transport sends, and the
    // inherited body length is gone.
    assert_eq!(
        followed.headers.get("referer").map(String::as_str),
        Some("https://example.com/login")
    );
    assert_eq!(
        followed.headers.get("X-Token").map(String::as_str),
        Some("abc")
    );
    assert!(!followed
        .headers
        .keys()
        .any(|name| name.eq_ignore_ascii_case("content-length")));
    // Browser-only arguments stay session arguments for a session fetcher.
    assert_eq!(
        serde_json::to_value(&followed.session_kwargs).unwrap(),
        json!({
            "extra_headers": {"referer": "https://example.com/login"},
            "google_search": false,
        })
    );
}

#[test]
fn explicit_follow_arguments_are_mapped_back_to_the_request_fields() {
    let origin = SpiderRequest::new("https://example.com/search");
    let response = page_response("https://example.com/search", "<html></html>", &origin);

    let options = FollowOptions {
        sid: "detail".into(),
        callback: Some("parse_detail".into()),
        priority: Some(9),
        dont_filter: true,
        meta: kwargs_of(json!({"page": 2})),
        session_kwargs: kwargs_of(json!({
            "method": "POST",
            "json": {"q": "books"},
            "params": {"page": 2},
            "headers": {"Content-Type": "application/json"},
        })),
        ..FollowOptions::default()
    };
    let followed = SpiderRequest::try_from(response.follow("/next", options).unwrap()).unwrap();

    assert_eq!(followed.url, "https://example.com/next");
    assert_eq!(followed.method, "POST");
    assert_eq!(
        followed.body.as_deref(),
        Some(
            serde_json::to_vec(&json!({"q": "books"}))
                .unwrap()
                .as_slice()
        )
    );
    assert_eq!(followed.params.get("page"), Some(&json!(2)));
    assert_eq!(
        followed.headers.get("Content-Type").map(String::as_str),
        Some("application/json")
    );
    // The referer flow writes into the same headers mapping.
    assert_eq!(
        followed.headers.get("referer").map(String::as_str),
        Some("https://example.com/search")
    );
    assert_eq!(followed.sid, "detail");
    assert_eq!(followed.callback.as_deref(), Some("parse_detail"));
    assert_eq!(followed.priority, 9);
    assert!(followed.dont_filter);
    assert_eq!(followed.meta.get("page"), Some(&json!(2)));
    // The mapping is not left behind as a duplicate session argument.
    assert!(!followed.session_kwargs.contains_key("headers"));
    assert!(!followed.session_kwargs.contains_key("json"));
}

#[test]
fn a_form_body_from_follow_is_url_encoded_in_call_order() {
    let origin = SpiderRequest::new("https://example.com/login");
    let response = page_response("https://example.com/login", "<html></html>", &origin);

    let options = FollowOptions {
        referer_flow: false,
        session_kwargs: kwargs_of(json!({
            "method": "POST",
            "data": {"q": "books", "page": 2, "flag": true},
        })),
        ..FollowOptions::default()
    };
    let followed = SpiderRequest::try_from(response.follow("/search", options).unwrap()).unwrap();

    assert_eq!(followed.method, "POST");
    assert_eq!(
        followed.body.as_deref(),
        Some(b"q=books&page=2&flag=True".as_slice())
    );
    assert!(followed.session_kwargs.is_empty());
}

#[test]
fn arguments_the_spider_cannot_model_are_refused() {
    let origin = SpiderRequest::new("https://example.com/login");
    let response = page_response("https://example.com/login", "<html></html>", &origin);

    // `data` as a list of pairs is not a shape the spider sends verbatim.
    let options = FollowOptions {
        referer_flow: false,
        session_kwargs: kwargs_of(json!({"data": [["q", "books"]]})),
        ..FollowOptions::default()
    };
    let followed = response.follow("/search", options).unwrap();
    let error = SpiderRequest::try_from(followed).unwrap_err();
    assert!(matches!(
        error,
        rustscrapling_spider::SpiderFetchError::InvalidRequest(_)
    ));

    // Header values are strings on the wire.
    let options = FollowOptions {
        referer_flow: false,
        session_kwargs: kwargs_of(json!({"headers": {"X-Count": 1}})),
        ..FollowOptions::default()
    };
    let followed = response.follow("/search", options).unwrap();
    let error = SpiderRequest::try_from(followed).unwrap_err();
    assert!(matches!(
        error,
        rustscrapling_spider::SpiderFetchError::InvalidRequest(_)
    ));
}

#[test]
fn a_crawl_item_without_a_status_cannot_build_a_response() {
    let origin = SpiderRequest::new("https://example.com/failed");
    let item = CrawlItem {
        url: origin.url.clone(),
        depth: 0,
        status: None,
        links: Vec::new(),
        error: Some("blocked by response status 403".into()),
        body: None,
        callback: None,
        meta: Default::default(),
    };
    let error = item.response(&origin).unwrap_err();
    assert!(matches!(
        error,
        rustscrapling_spider::SpiderFetchError::InvalidRequest(_)
    ));
}

struct FollowParser;

impl SpiderParser for FollowParser {
    fn parse<'a>(&'a self, _page: &'a CrawlItem) -> ParseFuture<'a> {
        // The plain hook has no request, so it cannot follow; upstream would
        // raise `TypeError("This response has no request set yet.")`.
        Box::pin(async { Ok(Vec::new()) })
    }

    fn parse_response<'a>(
        &'a self,
        page: &'a CrawlItem,
        request: &'a SpiderRequest,
    ) -> ParseFuture<'a> {
        Box::pin(async move {
            // Only the seed follows; the followed page yields nothing, so the
            // crawl settles after the second fetch.
            if !page.url.ends_with("/start") {
                return Ok(Vec::new());
            }
            let response = page.response(request).map_err(|error| error.to_string())?;
            let followed = response
                .follow("/detail", FollowOptions::default())
                .map_err(|error| error.to_string())?;
            let request = SpiderRequest::try_from(followed).map_err(|error| error.to_string())?;
            Ok(vec![SpiderOutput::Request(request)])
        })
    }
}

#[tokio::test]
async fn a_parser_follows_links_with_the_upstream_referer_flow() {
    let fetcher = TestFetcher::new(|request: &SpiderRequest| {
        if request.url.ends_with("/start") {
            page(
                request,
                "<html><body><a href='/detail'>detail</a></body></html>",
            )
        } else {
            page(request, "<html><body>detail</body></html>")
        }
    });
    let spec = CrawlSpec {
        start_urls: vec!["https://example.com/start".into()],
        allowed_domains: vec!["example.com".into()],
        ..CrawlSpec::default()
    };

    let summary = crawl_with_parser(&spec, fetcher.clone(), &FollowParser, |_| Ok(()))
        .await
        .unwrap();
    assert_eq!(summary.successful, 2);

    let calls = fetcher.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].url, "https://example.com/start");
    assert_eq!(calls[1].url, "https://example.com/detail");
    assert_eq!(
        calls[1].headers.get("referer").map(String::as_str),
        Some("https://example.com/start")
    );
    // The followed link is a plain GET, not the seed's method or body.
    assert_eq!(calls[1].method, "GET");
    assert!(calls[1].body.is_none());
}

/// `RequestContext` is re-exported from the fetch crate, so a parser can build
/// one without depending on the module path.
#[test]
fn the_request_context_is_reachable_from_the_crate_root() {
    let context: RequestContext = rustscrapling_fetch::RequestContext::default();
    assert!(context.session_kwargs.is_empty());
}
