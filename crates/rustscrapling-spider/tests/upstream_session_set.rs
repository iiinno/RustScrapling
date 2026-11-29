//! Upstream `SessionManager.start` and `SessionManager.fetch` timing, checked
//! against the spider-side `SessionSet`.
//!
//! Upstream keeps session objects and starts them with `__aenter__`:
//! `start()` starts every registration that is not `lazy` and not alive, and
//! `fetch()` starts a `lazy` one on its first request. `SessionSet` builds a
//! fetcher instead of entering a context manager, so "built" is "started" and
//! these tests pin the same timing with a factory that records every build.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use rustscrapling_spider::{
    configured_sessions, crawl_with_parser, AddOptions, CrawlItem, CrawlSpec, FetchFuture,
    FetchPage, Fetcher, ParseFuture, RequestFetchFuture, SessionManager, SessionSet, SessionSpec,
    SpiderFetchError, SpiderOutput, SpiderParser, SpiderRequest,
};

/// Deterministic fetcher that answers with its own name and records calls.
struct NamedFetcher {
    name: String,
    calls: Mutex<Vec<SpiderRequest>>,
}

impl NamedFetcher {
    fn new(name: &str) -> Arc<Self> {
        Arc::new(Self {
            name: name.to_string(),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn page(&self, request: &SpiderRequest) -> FetchPage {
        FetchPage {
            status: 200,
            url: request.url.clone(),
            content_type: "text/html".to_string(),
            body: format!("<p>{}</p>", self.name),
            headers: BTreeMap::new(),
        }
    }
}

impl Fetcher for NamedFetcher {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move {
            let request = SpiderRequest::new(url);
            self.calls.lock().unwrap().push(request.clone());
            Ok(self.page(&request))
        })
    }

    fn fetch_request<'a>(&'a self, request: &'a SpiderRequest) -> RequestFetchFuture<'a> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(request.clone());
            Ok(self.page(request))
        })
    }
}

/// The factory `SessionSet::build` receives, recording build order.
#[derive(Clone, Default)]
struct Builds(Arc<Mutex<Vec<String>>>);

impl Builds {
    fn order(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }

    fn factory(
        &self,
    ) -> impl Fn(&str, SessionSpec) -> Result<Arc<dyn Fetcher>, String> + Send + Sync + 'static
    {
        let builds = self.clone();
        move |id: &str, _spec: SessionSpec| {
            builds.0.lock().unwrap().push(id.to_string());
            let fetcher: Arc<dyn Fetcher> = NamedFetcher::new(id);
            Ok(fetcher)
        }
    }
}

fn manager() -> SessionManager<SessionSpec> {
    let mut manager = SessionManager::new();
    manager
        .add("default", SessionSpec::static_session(), AddOptions::new())
        .unwrap();
    manager
        .add("browser", SessionSpec::browser(), AddOptions::new())
        .unwrap();
    manager
        .add("later", SessionSpec::browser(), AddOptions::new().lazy())
        .unwrap();
    manager
}

/// `SessionSet::build` registers the factory without starting anything, and
/// `start()` (upstream `SessionManager.start`) starts exactly the non-lazy
/// registrations, once.
#[tokio::test]
async fn start_builds_the_non_lazy_sessions_once() {
    let builds = Builds::default();
    let sessions = SessionSet::build(&manager(), builds.factory()).unwrap();
    assert_eq!(sessions.session_ids(), ["default", "browser", "later"]);
    assert!(sessions.is_lazy("later"));
    assert!(!sessions.is_started());
    // Registering is not starting: upstream `add` only stores the object.
    assert!(builds.order().is_empty(), "{:?}", builds.order());

    let report = sessions.start().unwrap();
    assert_eq!(report.started, ["default", "browser"]);
    assert_eq!(report.deferred, ["later"]);
    assert!(sessions.is_started());
    assert_eq!(builds.order(), ["default", "browser"]);
    assert_eq!(sessions.started_sessions(), ["browser", "default"]);

    // Upstream returns early when `_started` is already true.
    let again = sessions.start().unwrap();
    assert!(again.started.is_empty());
    assert!(again.deferred.is_empty());
    assert_eq!(builds.order(), ["default", "browser"]);
}

/// Upstream `SessionManager.fetch`: a `lazy` session starts on its first
/// request, and never twice.
#[tokio::test]
async fn a_lazy_session_is_started_by_its_first_request() {
    let builds = Builds::default();
    let sessions = SessionSet::build(&manager(), builds.factory()).unwrap();

    let page = sessions
        .fetch_request(&SpiderRequest::new("https://example.com/").sid("later"))
        .await
        .unwrap();
    assert_eq!(page.body, "<p>later</p>");
    assert_eq!(builds.order(), ["later"]);
    assert_eq!(sessions.request_counts().get("later"), Some(&1));

    // The built fetcher is reused, so the factory runs once per session.
    let page = sessions
        .fetch_request(&SpiderRequest::new("https://example.com/").sid("later"))
        .await
        .unwrap();
    assert_eq!(page.body, "<p>later</p>");
    assert_eq!(builds.order(), ["later"]);
    assert_eq!(sessions.request_counts().get("later"), Some(&2));

    // A non-lazy registration whose `start` never ran is built on first use
    // too, so a missing `start` does not turn into a fetch failure.
    let page = sessions
        .fetch_request(&SpiderRequest::new("https://example.com/").sid("browser"))
        .await
        .unwrap();
    assert_eq!(page.body, "<p>browser</p>");
    assert_eq!(builds.order(), ["later", "browser"]);
}

/// Upstream `fetch`: `request.sid or default_session_id`, and an unknown id is
/// an error rather than a silent fallback.
#[tokio::test]
async fn requests_route_by_sid_and_an_unknown_sid_is_typed() {
    let builds = Builds::default();
    let sessions = SessionSet::build(&manager(), builds.factory()).unwrap();
    assert_eq!(sessions.default_session_id(), "default");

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
    // `Fetcher::fetch` (URL only) uses the default session too.
    let legacy = sessions.fetch("https://example.com/").await.unwrap();
    assert_eq!(legacy.body, "<p>default</p>");

    let unknown = sessions
        .fetch_request(&SpiderRequest::new("https://example.com/").sid("missing"))
        .await
        .unwrap_err();
    assert_eq!(
        unknown,
        SpiderFetchError::UnknownSession("missing".to_string())
    );
    assert_eq!(
        sessions.request_counts().into_iter().collect::<Vec<_>>(),
        vec![("browser".to_string(), 1), ("default".to_string(), 2)]
    );
    assert!(!sessions.is_lazy("missing"));
}

/// A factory failure is a typed backend error, and `start` does not report a
/// partial start as complete.
#[test]
fn a_factory_failure_is_reported_and_start_stays_incomplete() {
    let sessions = SessionSet::build(&manager(), |id: &str, _spec: SessionSpec| {
        Err(format!("cannot build '{id}'"))
    })
    .unwrap();
    let error = sessions.start().unwrap_err();
    match error {
        SpiderFetchError::Backend(message) => assert_eq!(message, "cannot build 'default'"),
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(!sessions.is_started());
    assert!(sessions.started_sessions().is_empty());
}

/// An explicitly built set is already usable, so `start` has nothing to start.
#[test]
fn an_explicitly_built_set_starts_nothing() {
    let default: Arc<dyn Fetcher> = NamedFetcher::new("default");
    let browser: Arc<dyn Fetcher> = NamedFetcher::new("browser");
    let sessions = SessionSet::new(
        vec![
            ("default".to_string(), default),
            ("browser".to_string(), browser),
        ],
        "default",
    )
    .unwrap();
    let report = sessions.start().unwrap();
    assert!(report.started.is_empty());
    assert!(report.deferred.is_empty());
    assert!(sessions.is_started());
    assert_eq!(sessions.started_sessions().len(), 2);
}

/// Parser that reports the metadata it saw and follows one request with an
/// explicit `sid`.
struct MetaParser(Mutex<Vec<(String, Option<String>)>>);

impl SpiderParser for MetaParser {
    fn parse<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
        Box::pin(async move {
            let value = page
                .meta
                .get("tag")
                .and_then(|value| value.as_str())
                .map(str::to_owned);
            self.0.lock().unwrap().push((page.url.clone(), value));
            if page.url.ends_with("/start") {
                let mut request = SpiderRequest::new("https://example.com/second").sid("browser");
                request
                    .meta
                    .insert("tag".to_string(), serde_json::json!("child"));
                Ok(vec![SpiderOutput::Request(request)])
            } else {
                Ok(Vec::new())
            }
        })
    }

    fn request_session(&self, request: &SpiderRequest) -> Option<String> {
        Some(if request.sid.is_empty() {
            "default".to_string()
        } else {
            request.sid.clone()
        })
    }
}

/// Upstream `fetch` returns a response whose `meta` is
/// `{**request.meta, **response.meta}`; the parse callback therefore sees the
/// request metadata, including on a request routed to a non-default session.
#[tokio::test]
async fn the_routed_request_meta_reaches_the_parse_callback() {
    let builds = Builds::default();
    let sessions: Arc<dyn Fetcher> =
        Arc::new(SessionSet::build(&manager(), builds.factory()).unwrap());
    let spec = CrawlSpec {
        start_urls: vec!["https://example.com/start".into()],
        max_depth: 1,
        ..CrawlSpec::default()
    };
    let parser = MetaParser(Mutex::new(Vec::new()));
    let summary = crawl_with_parser(&spec, sessions, &parser, |_| Ok(()))
        .await
        .unwrap();
    let seen = parser.0.lock().unwrap().clone();
    assert_eq!(
        seen,
        vec![
            ("https://example.com/start".to_string(), None),
            (
                "https://example.com/second".to_string(),
                Some("child".to_string())
            ),
        ]
    );
    assert_eq!(summary.sessions_requests_count.get("default"), Some(&1));
    assert_eq!(summary.sessions_requests_count.get("browser"), Some(&1));
}

/// Upstream `Spider.configure_sessions` registers the specs; the set that a
/// crawl uses keeps their `lazy` flags and the first registration as default.
#[test]
fn configured_sessions_keep_the_registered_specs() {
    struct BrowserSpider;

    impl SpiderParser for BrowserSpider {
        fn parse<'a>(&'a self, _page: &'a CrawlItem) -> ParseFuture<'a> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn configure_sessions(
            &self,
            manager: &mut SessionManager<SessionSpec>,
        ) -> Result<(), String> {
            manager
                .add("browser", SessionSpec::browser(), AddOptions::new())
                .map_err(|error| error.to_string())?;
            Ok(())
        }
    }

    let manager = configured_sessions(&BrowserSpider).unwrap();
    assert_eq!(manager.session_ids(), ["browser"]);
    assert_eq!(manager.default_session_id(), Ok("browser"));
    assert_eq!(
        manager.get("browser").map(|spec| spec.kind),
        Ok(rustscrapling_spider::SessionKind::Browser)
    );
}
