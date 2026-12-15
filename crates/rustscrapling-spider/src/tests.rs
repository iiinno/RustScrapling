use super::*;
use std::sync::Mutex;

struct Mock;
impl Fetcher for Mock {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move {
            Ok(FetchPage {
                headers: Default::default(),
                status: 200,
                url: url.into(),
                content_type: "text/html".into(),
                body: if url.ends_with("/a") {
                    "<a href='/b'>b</a><a href='/b#top'>repeat</a>".into()
                } else {
                    "<p>done</p>".into()
                },
            })
        })
    }
}

#[tokio::test]
async fn dedupe_and_resume() {
    let temp = tempfile::tempdir().unwrap();
    let spec = CrawlSpec {
        start_urls: vec!["https://example.com/a".into()],
        crawldir: Some(temp.path().to_path_buf()),
        ..CrawlSpec::default()
    };
    let mut pages = Vec::new();
    let first = crawl(&spec, Arc::new(Mock), |item| {
        pages.push(item.url.clone());
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(first.successful, 2);
    assert_eq!(pages.len(), 2);
    let second = crawl(&spec, Arc::new(Mock), |_| panic!("should not refetch"))
        .await
        .unwrap();
    assert_eq!(second.successful, 0);
    assert_eq!(second.visited, 2);
}

struct TimedFetcher(Mutex<Vec<Instant>>);

impl Fetcher for TimedFetcher {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move {
            self.0.lock().unwrap().push(Instant::now());
            Ok(FetchPage {
                headers: Default::default(),
                status: 200,
                url: url.into(),
                content_type: "text/plain".into(),
                body: String::new(),
            })
        })
    }
}

#[tokio::test]
async fn per_host_delay_applies_to_fetch_starts_not_batch_construction() {
    let fetcher = Arc::new(TimedFetcher(Mutex::new(Vec::new())));
    let spec = CrawlSpec {
        start_urls: vec![
            "https://example.com/one".into(),
            "https://example.com/two".into(),
            "https://example.com/three".into(),
        ],
        concurrency: 3,
        max_depth: 0,
        delay_ms: 60,
        ..CrawlSpec::default()
    };
    let summary = crawl(&spec, fetcher.clone(), |_| Ok(())).await.unwrap();
    assert_eq!(summary.successful, 3);
    let starts = fetcher.0.lock().unwrap();
    assert_eq!(starts.len(), 3);
    for times in starts.windows(2) {
        assert!(
            times[1].duration_since(times[0]) >= Duration::from_millis(40),
            "requests to one host must not launch together"
        );
    }
}

struct SlowRobotFetcher(Mutex<Vec<(String, Instant)>>);

impl Fetcher for SlowRobotFetcher {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move {
            if url.ends_with("/robots.txt") {
                if url.contains("other.example") {
                    tokio::time::sleep(Duration::from_millis(180)).await;
                }
                return Ok(FetchPage {
                    headers: Default::default(),
                    status: 200,
                    url: url.into(),
                    content_type: "text/plain".into(),
                    body: "User-agent: *\nAllow: /\n".into(),
                });
            }
            self.0.lock().unwrap().push((url.into(), Instant::now()));
            Ok(FetchPage {
                headers: Default::default(),
                status: 200,
                url: url.into(),
                content_type: "text/plain".into(),
                body: String::new(),
            })
        })
    }
}

#[tokio::test]
async fn per_host_delay_survives_slow_batch_preparation() {
    let fetcher = Arc::new(SlowRobotFetcher(Mutex::new(Vec::new())));
    let spec = CrawlSpec {
        start_urls: vec![
            "https://example.com/first".into(),
            "https://other.example/page".into(),
            "https://example.com/second".into(),
        ],
        concurrency: 3,
        max_depth: 0,
        obey_robots: true,
        delay_ms: 90,
        ..CrawlSpec::default()
    };
    assert_eq!(
        crawl(&spec, fetcher.clone(), |_| Ok(()))
            .await
            .unwrap()
            .successful,
        3
    );
    let starts = fetcher.0.lock().unwrap();
    let same_host: Vec<_> = starts
        .iter()
        .filter(|(url, _)| url.contains("example.com"))
        .map(|(_, time)| *time)
        .collect();
    assert_eq!(same_host.len(), 2);
    assert!(same_host[1].duration_since(same_host[0]) >= Duration::from_millis(65));
}

#[test]
fn auto_throttle_backoff_and_recovery_are_bounded() {
    let base = Duration::from_millis(100);
    let mut throttle = HostThrottle::new(base);
    throttle.observe(Some(429), Duration::from_millis(20), base, None);
    assert_eq!(throttle.delay, Duration::from_millis(200));
    throttle.observe(Some(503), Duration::from_millis(10), base, None);
    assert_eq!(throttle.delay, Duration::from_millis(400));
    throttle.observe(Some(200), Duration::from_millis(20), base, None);
    assert_eq!(throttle.delay, Duration::from_millis(325));
    for _ in 0..20 {
        throttle.observe(None, Duration::from_millis(1), base, None);
    }
    assert_eq!(throttle.delay, Duration::from_secs(30));
    for _ in 0..100 {
        throttle.observe(Some(200), Duration::from_millis(2), base, None);
    }
    assert_eq!(throttle.delay, base);
}

#[test]
fn retry_after_seconds_and_http_date_are_bounded() {
    let mut headers = BTreeMap::new();
    headers.insert("rEtRy-AfTeR".into(), " 12 ".into());
    assert_eq!(retry_after_value(&headers), Some(Duration::from_secs(12)));
    for bad in ["NaN", "-1", "86401", "not-a-date"] {
        headers.insert("rEtRy-AfTeR".into(), bad.into());
        assert_eq!(retry_after_value(&headers), None, "{bad}");
    }
    let future = std::time::SystemTime::now() + Duration::from_secs(3);
    headers.insert("rEtRy-AfTeR".into(), httpdate::fmt_http_date(future));
    let parsed = retry_after_value(&headers).expect("HTTP-date is supported");
    assert!(parsed >= Duration::from_secs(1) && parsed <= Duration::from_secs(3));
    // RFC 7231 also allows the obsolete RFC 850 and asctime forms; both are
    // in the past here, so they mean "retry immediately".
    for obsolete in [
        "Sunday, 06-Nov-94 08:49:37 GMT",
        "Sun Nov  6 08:49:37 1994",
        "Wed, 21 Oct 2015 07:28:00 GMT",
    ] {
        headers.insert("rEtRy-AfTeR".into(), obsolete.into());
        assert_eq!(
            retry_after_value(&headers),
            Some(Duration::ZERO),
            "{obsolete}"
        );
    }
    headers.insert("rEtRy-AfTeR".into(), "Wed, 21 Oct 2015 07:28:00 GMT".into());
    assert_eq!(retry_after_value(&headers), Some(Duration::ZERO));
    let far = std::time::SystemTime::now() + Duration::from_secs(2 * 86_400);
    headers.insert("rEtRy-AfTeR".into(), httpdate::fmt_http_date(far));
    assert_eq!(
        retry_after_value(&headers),
        None,
        "more than 24 hours ahead"
    );
}

struct RetryAfterFetcher(Mutex<Vec<Instant>>);

impl Fetcher for RetryAfterFetcher {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move {
            self.0.lock().unwrap().push(Instant::now());
            let throttled = url.ends_with("/first");
            let mut headers = BTreeMap::new();
            if throttled {
                headers.insert("Retry-After".into(), "1".into());
            }
            Ok(FetchPage {
                status: if throttled { 429 } else { 200 },
                url: url.into(),
                content_type: "text/plain".into(),
                body: String::new(),
                headers,
            })
        })
    }
}

#[tokio::test]
async fn concurrent_waiting_request_rechecks_retry_after_backpressure() {
    let fetcher = Arc::new(RetryAfterFetcher(Mutex::new(Vec::new())));
    let spec = CrawlSpec {
        start_urls: vec![
            "https://example.com/first".into(),
            "https://example.com/second".into(),
        ],
        concurrency: 2,
        max_depth: 0,
        auto_throttle: true,
        ..CrawlSpec::default()
    };
    let summary = crawl(&spec, fetcher.clone(), |_| Ok(())).await.unwrap();
    assert_eq!(summary.successful, 1);
    assert_eq!(summary.failed, 1);
    let starts = fetcher.0.lock().unwrap();
    assert_eq!(starts.len(), 2);
    assert!(
        starts[1].duration_since(starts[0]) >= Duration::from_millis(900),
        "Retry-After must delay even a previously waiting concurrent request"
    );
}

#[test]
fn default_auto_throttle_does_not_change_legacy_spec_hash() {
    let default = CrawlSpec::default();
    let json = serde_json::to_value(&default).unwrap();
    assert!(json.get("auto_throttle").is_none());
    assert!(json.get("development_mode").is_none());
    assert!(json.get("development_cache_dir").is_none());
    assert!(json.get("link_allow").is_none());
    assert!(json.get("link_deny").is_none());
    let enabled = CrawlSpec {
        auto_throttle: true,
        ..default.clone()
    };
    assert_ne!(spec_hash(&default).unwrap(), spec_hash(&enabled).unwrap());
    assert!(
        CrawlSpec::from_toml("start_urls=['https://example.com/']\nauto_throttle=true")
            .unwrap()
            .auto_throttle
    );
}

struct OfflineReplaySource(std::sync::atomic::AtomicUsize);

impl Fetcher for OfflineReplaySource {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move {
            use std::sync::atomic::Ordering;
            let calls = self.0.fetch_add(1, Ordering::SeqCst);
            if calls >= 2 {
                return Err("offline source must not be fetched again".into());
            }
            Ok(FetchPage {
                headers: Default::default(),
                status: 200,
                url: url.to_owned(),
                content_type: "text/html".into(),
                body: if url.ends_with("/start") {
                    "<a href='/second'>second</a>".into()
                } else {
                    "<h1>replayed</h1>".into()
                },
            })
        })
    }
}

#[tokio::test]
async fn development_cache_replays_full_crawl_without_checkpoint_short_circuit() {
    use std::sync::atomic::Ordering;
    let temp = tempfile::tempdir().unwrap();
    let source = Arc::new(OfflineReplaySource(std::sync::atomic::AtomicUsize::new(0)));
    let spec = CrawlSpec {
        start_urls: vec!["https://example.org/start".into()],
        max_pages: 2,
        max_depth: 1,
        development_mode: true,
        development_cache_dir: Some(temp.path().join("cached-pages")),
        crawldir: Some(temp.path().join("state")),
        ..CrawlSpec::default()
    };
    let mut original = Vec::new();
    assert_eq!(
        crawl(&spec, source.clone(), |item| {
            original.push(item.body.clone());
            Ok(())
        })
        .await
        .unwrap()
        .successful,
        2
    );
    let mut replayed = Vec::new();
    assert_eq!(
        crawl(&spec, source.clone(), |item| {
            replayed.push(item.body.clone());
            Ok(())
        })
        .await
        .unwrap()
        .successful,
        2
    );
    assert_eq!(original, replayed);
    assert_eq!(source.0.load(Ordering::SeqCst), 2);
    assert!(!temp.path().join("state/crawl-state.json").exists());
}

struct ThrottledFetcher(Mutex<Vec<Instant>>);

impl Fetcher for ThrottledFetcher {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move {
            let mut starts = self.0.lock().unwrap();
            starts.push(Instant::now());
            let status = if url.ends_with("/one") { 429 } else { 200 };
            Ok(FetchPage {
                headers: Default::default(),
                status,
                url: url.into(),
                content_type: "text/plain".into(),
                body: String::new(),
            })
        })
    }
}

#[tokio::test]
async fn auto_throttle_respects_server_backpressure_between_batches() {
    let fetcher = Arc::new(ThrottledFetcher(Mutex::new(Vec::new())));
    let spec = CrawlSpec {
        start_urls: vec![
            "https://example.com/one".into(),
            "https://example.com/two".into(),
        ],
        max_depth: 0,
        concurrency: 1,
        auto_throttle: true,
        ..CrawlSpec::default()
    };
    let result = crawl(&spec, fetcher.clone(), |_| Ok(())).await.unwrap();
    assert_eq!(result.failed, 1);
    assert_eq!(result.successful, 1);
    let starts = fetcher.0.lock().unwrap();
    assert_eq!(starts.len(), 2);
    assert!(
        starts[1].duration_since(starts[0]) >= Duration::from_millis(180),
        "429 should increase the next same-host delay to around 200ms"
    );
}

#[test]
fn rejects_unsafe_urls_and_dedupes_fragments() {
    assert!(CrawlSpec::from_toml("start_urls=['file:///etc/passwd']").is_err());
    assert!(CrawlSpec::from_toml("start_urls=['https://name:secret@example.com/']").is_err());
    let links = page_links(
        "https://example.com/a",
        "<a href='/b'>b</a><a href='/b#x'>b2</a><a href='javascript:alert(1)'>no</a>",
    );
    assert_eq!(links, vec!["https://example.com/b"]);
}

#[test]
fn respects_html_base_and_bounds_link_discovery() {
    let html = "<html><head><base href='https://example.com/docs/'></head><body>\
        <a href='one#top'>first</a><a href='one#next'>duplicate</a>\
        <a href='two'>second</a><a href='three'>third</a></body></html>";
    assert_eq!(
        page_links_limited("https://example.com/index", html, 2),
        vec![
            "https://example.com/docs/one".to_owned(),
            "https://example.com/docs/two".to_owned(),
        ]
    );
    assert!(page_links_limited("https://example.com/index", html, 0).is_empty());
    assert_eq!(
        page_links_limited(
            "https://example.com/index",
            "<html><head><base href='javascript:alert(1)'></head><body><a href='/safe'>safe</a></body></html>",
            1,
        ),
        vec!["https://example.com/safe".to_owned()]
    );
}

struct LinkFlood;
impl Fetcher for LinkFlood {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move {
            let body = if url.ends_with("/start") {
                (0..2000)
                    .map(|id| format!("<a href='/page/{id}'>Page</a>"))
                    .collect::<String>()
            } else {
                "<p>Done</p>".to_owned()
            };
            Ok(FetchPage {
                headers: Default::default(),
                status: 200,
                url: url.to_owned(),
                content_type: "text/html".into(),
                body,
            })
        })
    }
}

#[tokio::test]
async fn large_link_pages_do_not_grow_queue_beyond_max_pages() {
    let spec = CrawlSpec {
        start_urls: vec!["https://example.com/start".into()],
        max_pages: 3,
        max_depth: 1,
        concurrency: 1,
        ..CrawlSpec::default()
    };
    let mut visited = Vec::new();
    let result = crawl(&spec, Arc::new(LinkFlood), |item| {
        visited.push(item.url.clone());
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(result.visited, 3);
    assert_eq!(result.remaining, 0);
    assert_eq!(visited.len(), 3);
    assert!(visited[1].ends_with("/page/0"));
    assert!(visited[2].ends_with("/page/1"));
}

struct FrontLoadedNavigation;

impl Fetcher for FrontLoadedNavigation {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move {
            let body = if url.ends_with("/start") {
                let mut links = (0..400)
                    .map(|id| format!("<a href='https://outside.example/{id}'>external</a>"))
                    .collect::<String>();
                links.push_str(&"<a href='/start'>already visited</a>".repeat(400));
                links.push_str("<a href='/target'>wanted link</a>");
                links
            } else {
                "<p>target found</p>".to_owned()
            };
            Ok(FetchPage {
                headers: Default::default(),
                status: 200,
                url: url.to_owned(),
                content_type: "text/html".into(),
                body,
            })
        })
    }
}

#[tokio::test]
async fn link_budget_skips_external_and_visited_links_before_counting() {
    let spec = CrawlSpec {
        start_urls: vec!["https://example.com/start".into()],
        max_pages: 2,
        max_depth: 1,
        concurrency: 1,
        ..CrawlSpec::default()
    };
    let mut emitted = Vec::new();
    let result = crawl(&spec, Arc::new(FrontLoadedNavigation), |item| {
        emitted.push(item.clone());
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(result.successful, 2);
    assert_eq!(result.visited, 2);
    assert_eq!(result.remaining, 0);
    assert_eq!(emitted.len(), 2);
    assert_eq!(emitted[0].links, vec!["https://example.com/target"]);
    assert_eq!(emitted[1].url, "https://example.com/target");
}

struct FilteredNavigation;

impl Fetcher for FilteredNavigation {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move {
            let body = if url.ends_with("/start") {
                let mut body = (0..300)
                    .map(|i| format!("<a href='/blog/{i}'>Unwanted</a>"))
                    .collect::<String>();
                body.push_str("<a href='/docs/private'>Denied</a>");
                body.push_str("<a href='/docs/guide'>Allowed</a>");
                body
            } else {
                "<p>Selected document</p>".to_owned()
            };
            Ok(FetchPage {
                status: 200,
                url: url.to_owned(),
                content_type: "text/html".into(),
                body,
                headers: Default::default(),
            })
        })
    }
}

#[tokio::test]
async fn link_allow_deny_filter_before_frontier_budget_without_filtering_seeds() {
    let spec = CrawlSpec {
        start_urls: vec!["https://example.com/start".into()],
        max_pages: 2,
        max_depth: 1,
        concurrency: 1,
        link_allow: vec![r"/docs/".into()],
        link_deny: vec![r"/docs/private(?:/|$)".into()],
        ..CrawlSpec::default()
    };
    let mut urls = Vec::new();
    let summary = crawl(&spec, Arc::new(FilteredNavigation), |page| {
        urls.push(page.url.clone());
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(summary.visited, 2);
    assert_eq!(summary.remaining, 0);
    assert_eq!(
        urls,
        [
            "https://example.com/start",
            "https://example.com/docs/guide"
        ]
    );
}

#[tokio::test]
async fn unsafe_link_regex_is_rejected_before_fetch() {
    let spec = CrawlSpec {
        start_urls: vec!["https://example.com/start".into()],
        link_allow: vec!["(".into()],
        ..CrawlSpec::default()
    };
    let error = crawl(&spec, Arc::new(Mock), |_| panic!("must not emit"))
        .await
        .unwrap_err();
    assert!(error.contains("invalid link_allow regex"));
    let spec = CrawlSpec {
        link_allow: vec!["a".into(); 65],
        ..spec
    };
    assert!(spec.validate().unwrap_err().contains("at most 64"));
}

#[tokio::test]
async fn seed_limit_counts_unique_eligible_urls_not_duplicate_prefixes() {
    let mut seeds = (0..200)
        .map(|id| format!("https://example.com/first#section{id}"))
        .collect::<Vec<_>>();
    seeds.push("https://example.com/second".into());
    let spec = CrawlSpec {
        start_urls: seeds,
        max_pages: 2,
        max_depth: 0,
        concurrency: 1,
        ..CrawlSpec::default()
    };
    let mut urls = Vec::new();
    let result = crawl(&spec, Arc::new(Mock), |item| {
        urls.push(item.url.clone());
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(result.successful, 2);
    assert_eq!(
        urls,
        ["https://example.com/first", "https://example.com/second"]
    );
}

#[test]
fn robots_specificity_and_wildcards() {
    let policy = parse_robots(
        "User-agent: *\nDisallow: /private\nAllow: /private/public\nDisallow: /*.secret$\nDisallow: /search?private=true\n",
    );
    assert!(!robots_permitted(&policy, "/private/key"));
    assert!(robots_permitted(&policy, "/private/public/a"));
    assert!(!robots_permitted(&policy, "/x.secret"));
    assert!(robots_permitted(&policy, "/public"));
    assert!(!robots_permitted(&policy, "/search?private=true"));
    assert!(robots_permitted(&policy, "/search?private=false"));
}

#[test]
fn robots_rule_matches_edge_cases() {
    // Prefix and anchored exact matches
    assert!(robots_rule_matches("", "/anything"));
    assert!(robots_rule_matches("$", ""));
    assert!(!robots_rule_matches("$", "/"));
    assert!(robots_rule_matches("/admin", "/admin"));
    assert!(robots_rule_matches("/admin", "/admin/panel"));
    assert!(!robots_rule_matches("/admin$", "/admin/panel"));
    assert!(robots_rule_matches("/admin$", "/admin"));

    // Multiple wildcards, repeated stars, and backtracking with trailing '$'
    assert!(robots_rule_matches("/*.pdf$", "/a/b.pdf.pdf"));
    assert!(!robots_rule_matches("/*.pdf$", "/a/b.pdf.txt"));
    assert!(robots_rule_matches("/a**b*c$", "/axxxbyyyc"));
    assert!(robots_rule_matches("/a**b*c", "/axxxbyyyc/extra"));
    assert!(!robots_rule_matches("/a*b*c$", "/axxxbyyy"));
    assert!(robots_rule_matches("/*$", "/any/path"));
    assert!(robots_rule_matches("*", "/any/path"));

    // Literal regex metacharacters and non-trailing '$'
    assert!(robots_rule_matches("/price$100", "/price$100/item"));
    assert!(robots_rule_matches("/price$$", "/price$"));
    assert!(!robots_rule_matches("/price$$", "/price$x"));
    assert!(robots_rule_matches("/a.b+c(d)[e]?f", "/a.b+c(d)[e]?f/g"));
    assert!(!robots_rule_matches("/a.b", "/axb"));

    // Multi-byte UTF-8 paths
    assert!(robots_rule_matches("/記事/*$", "/記事/テスト"));
    assert!(!robots_rule_matches("/記事/*終了$", "/記事/テスト"));
}

#[test]
fn robots_pacing_merges_matching_groups_and_ignores_other_agents() {
    let policy = parse_robots_policy(
        "User-agent: *\nDisallow: /everything\nCrawl-delay: 10\n\
         User-agent: RustScrapling\nAllow: /public\nCrawl-delay: 0.15\n\
         User-agent: RustScrapling\nDisallow: /private\nRequest-rate: 2/0.8\n\
         User-agent: OtherBot\nDisallow: /public\nCrawl-delay: 100",
    );
    assert_eq!(policy.minimum_delay, Duration::from_millis(400));
    assert!(!robots_permitted(&policy.rules, "/private/a"));
    assert!(robots_permitted(&policy.rules, "/everything"));
    assert!(robots_permitted(&policy.rules, "/public"));
    let general = parse_robots_policy(
        "User-agent: *\nDisallow: /private\nCrawl-delay: 0.25\nRequest-rate: 2/0.8",
    );
    assert_eq!(general.minimum_delay, Duration::from_millis(400));
    assert!(!robots_permitted(&general.rules, "/private"));
}

#[test]
fn robots_invalid_pacing_values_cannot_panic_or_stall_crawler() {
    for invalid in ["NaN", "inf", "-1", "1e300", "86401", "abcd"] {
        assert_eq!(robots_seconds(invalid), None, "{invalid}");
    }
    for invalid in ["0/5", "2/NaN", "-5/10", "5/999999", "oops"] {
        assert_eq!(robots_request_rate(invalid), None, "{invalid}");
    }
    assert_eq!(
        robots_request_rate("3/1"),
        Some(Duration::from_nanos(333_333_334))
    );
}

struct RobotPacingFetcher(Mutex<Vec<Instant>>);

impl Fetcher for RobotPacingFetcher {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move {
            if url.ends_with("/robots.txt") {
                return Ok(FetchPage {
                    headers: Default::default(),
                    status: 200,
                    url: url.to_owned(),
                    content_type: "text/plain".into(),
                    body: "User-agent: *\nAllow: /\nCrawl-delay: 0.04\nRequest-rate: 1/0.12".into(),
                });
            }
            self.0.lock().unwrap().push(Instant::now());
            Ok(FetchPage {
                headers: Default::default(),
                status: 200,
                url: url.into(),
                content_type: "text/plain".into(),
                body: String::new(),
            })
        })
    }
}

#[tokio::test]
async fn robots_request_rate_is_enforced_without_other_delay() {
    let fetcher = Arc::new(RobotPacingFetcher(Mutex::new(Vec::new())));
    let spec = CrawlSpec {
        start_urls: vec![
            "https://example.com/one".into(),
            "https://example.com/two".into(),
            "https://example.com/three".into(),
        ],
        max_depth: 0,
        concurrency: 3,
        obey_robots: true,
        delay_ms: 0,
        auto_throttle: false,
        ..CrawlSpec::default()
    };
    let summary = crawl(&spec, fetcher.clone(), |_| Ok(())).await.unwrap();
    assert_eq!(summary.successful, 3);
    let starts = fetcher.0.lock().unwrap();
    assert_eq!(starts.len(), 3);
    for pair in starts.windows(2) {
        assert!(pair[1].duration_since(pair[0]) >= Duration::from_millis(95));
    }
}

#[derive(Default)]
struct RobotsProbe {
    robots: Mutex<Vec<(String, Instant, Instant)>>,
    pages: Mutex<Vec<Instant>>,
}

impl Fetcher for RobotsProbe {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move {
            if url.ends_with("/robots.txt") {
                let started = Instant::now();
                tokio::time::sleep(Duration::from_millis(120)).await;
                self.robots
                    .lock()
                    .unwrap()
                    .push((url.to_owned(), started, Instant::now()));
                return Ok(FetchPage {
                    headers: Default::default(),
                    status: 200,
                    url: url.to_owned(),
                    content_type: "text/plain".into(),
                    body: "User-agent: *\nAllow: /\n".into(),
                });
            }
            self.pages.lock().unwrap().push(Instant::now());
            Ok(FetchPage {
                headers: Default::default(),
                status: 200,
                url: url.into(),
                content_type: "text/plain".into(),
                body: String::new(),
            })
        })
    }
}

/// Robots policy is per host and is needed before the first page of that
/// host starts. Fetching it from inside the fill loop made every new host a
/// synchronous round trip (G-05: +57.7 s over 115 hosts), so the queued
/// hosts are prefetched together and each host is asked exactly once.
#[tokio::test]
async fn robots_txt_is_prefetched_once_per_host_and_concurrently() {
    let fetcher = Arc::new(RobotsProbe::default());
    let spec = CrawlSpec {
        start_urls: vec![
            "https://one.example/a".into(),
            "https://two.example/b".into(),
            "https://one.example/c".into(),
        ],
        max_depth: 0,
        concurrency: 2,
        obey_robots: true,
        delay_ms: 0,
        ..CrawlSpec::default()
    };
    let summary = crawl(&spec, fetcher.clone(), |_| Ok(())).await.unwrap();
    assert_eq!(summary.successful, 3);
    let robots = fetcher.robots.lock().unwrap();
    assert_eq!(robots.len(), 2, "one robots.txt request per host");
    let first_finished = robots.iter().map(|(_, _, end)| *end).min().unwrap();
    let last_finished = robots.iter().map(|(_, _, end)| *end).max().unwrap();
    let last_started = robots.iter().map(|(_, start, _)| *start).max().unwrap();
    assert!(
        last_started < first_finished,
        "robots.txt requests of different hosts must overlap, not queue up"
    );
    drop(robots);
    let pages = fetcher.pages.lock().unwrap();
    assert_eq!(pages.len(), 3);
    assert!(
        pages.iter().all(|start| *start >= last_finished),
        "no page may start before its host's robots policy is known"
    );
}

struct RobotFetcher;
impl Fetcher for RobotFetcher {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move {
            Ok(FetchPage {
                headers: Default::default(),
                status: 200,
                url: url.into(),
                content_type: "text/plain".into(),
                body: "User-agent: *\nDisallow: /search?private=true\n".into(),
            })
        })
    }
}

#[tokio::test]
async fn robots_rules_cover_query_parameters() {
    let backend: Arc<dyn Fetcher> = Arc::new(RobotFetcher);
    let mut cache = HashMap::new();
    let blocked = Url::parse("https://example.com/search?private=true").unwrap();
    let allowed = Url::parse("https://example.com/search?private=false").unwrap();
    assert!(!robots_allowed(&blocked, &backend, &mut cache).await);
    assert!(robots_allowed(&allowed, &backend, &mut cache).await);
}

#[test]
fn resume_rejects_mismatched_spec_and_recovers_backup() {
    let dir = tempfile::tempdir().unwrap();
    let spec = CrawlSpec {
        start_urls: vec!["https://example.org/one".into()],
        crawldir: Some(dir.path().to_path_buf()),
        ..CrawlSpec::default()
    };
    persist(&spec, &Progress::default()).unwrap();
    let other = CrawlSpec {
        start_urls: vec!["https://example.org/two".into()],
        ..spec.clone()
    };
    assert_eq!(
        restore(&other).unwrap_err(),
        CheckpointError::Foreign("checkpoint belongs to a different crawl specification".into())
    );
    let file = state_path(&spec).unwrap();
    std::fs::copy(&file, file.with_extension("json.bak")).unwrap();
    std::fs::write(&file, b"{incomplete").unwrap();
    assert!(restore(&spec).unwrap().is_some());
}

#[cfg(unix)]
#[test]
fn checkpoint_is_private_and_never_reads_a_state_symlink() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let dir = tempfile::tempdir().unwrap();
    let crawldir = dir.path().join("private-state");
    let spec = CrawlSpec {
        start_urls: vec!["https://example.org/one?token=sensitive".into()],
        crawldir: Some(crawldir.clone()),
        ..CrawlSpec::default()
    };
    persist(&spec, &Progress::default()).unwrap();
    let state = state_path(&spec).unwrap();
    assert_eq!(
        std::fs::metadata(&crawldir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&state).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // Legacy checkpoints with public permissions are secured on read.
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(restore(&spec).unwrap().is_some());
    assert_eq!(
        std::fs::metadata(&state).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let unrelated = dir.path().join("unrelated.json");
    std::fs::write(&unrelated, b"not a crawl checkpoint").unwrap();
    std::fs::remove_file(&state).unwrap();
    symlink(&unrelated, &state).unwrap();
    assert!(restore(&spec)
        .unwrap_err()
        .to_string()
        .contains("not a symlink"));
    assert_eq!(
        std::fs::read(&unrelated).unwrap(),
        b"not a crawl checkpoint"
    );
}

struct CallbackFixture(Mutex<Vec<String>>);

impl Fetcher for CallbackFixture {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move {
            self.0.lock().unwrap().push(url.to_owned());
            Ok(FetchPage {
                headers: Default::default(),
                status: 200,
                url: url.to_owned(),
                content_type: "text/html".into(),
                body: if url.ends_with("/robots.txt") {
                    "User-agent: *\nDisallow: /blocked\n".into()
                } else {
                    "<a href='/html-only'>Do not follow automatically</a>".into()
                },
            })
        })
    }
}

struct FollowUpParser;

impl SpiderParser for FollowUpParser {
    fn parse<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
        Box::pin(async move {
            tokio::task::yield_now().await;
            let mut outputs = vec![SpiderOutput::Item(serde_json::json!({
                "page": page.url,
                "depth": page.depth,
            }))];
            if page.url.ends_with("/start") {
                for next in [
                    "#self",
                    "/next#one",
                    "https://example.com/next#two",
                    "https://example.com/denied",
                    "https://elsewhere.example/escape",
                    "https://name:secret@example.com/private",
                    "file:///local/private",
                    "/blocked",
                    "/overflow",
                ] {
                    outputs.push(SpiderOutput::Request(SpiderRequest::new(next)));
                }
            } else {
                outputs.push(SpiderOutput::Request(SpiderRequest::new("/too-deep")));
            }
            Ok(outputs)
        })
    }
}

#[tokio::test]
async fn custom_parser_streams_items_and_routes_requests_through_frontier_guards() {
    let fetcher = Arc::new(CallbackFixture(Mutex::new(Vec::new())));
    let spec = CrawlSpec {
        start_urls: vec!["https://example.com/start".into()],
        max_pages: 3,
        max_depth: 1,
        concurrency: 1,
        obey_robots: true,
        link_deny: vec!["/denied".into()],
        ..CrawlSpec::default()
    };
    let mut page_urls = Vec::new();
    let mut emitted_items = Vec::new();
    let summary = crawl_with_parser(&spec, fetcher.clone(), &FollowUpParser, |event| {
        match event {
            SpiderEvent::Page(page) => page_urls.push((page.url.clone(), page.error.clone())),
            SpiderEvent::Item(item) => emitted_items.push(item.clone()),
        }
        Ok(())
    })
    .await
    .unwrap();

    assert_eq!(summary.visited, 3);
    assert_eq!(summary.successful, 2);
    assert_eq!(summary.failed, 1); // blocked by robots
    assert_eq!(summary.remaining, 0);
    assert_eq!(page_urls.len(), 3);
    assert_eq!(page_urls[0].0, "https://example.com/start");
    assert_eq!(page_urls[1].0, "https://example.com/next");
    assert_eq!(page_urls[2].0, "https://example.com/blocked");
    assert!(page_urls[2].1.as_ref().unwrap().contains("robots"));
    assert_eq!(
        emitted_items,
        [
            serde_json::json!({"page": "https://example.com/start", "depth": 0}),
            serde_json::json!({"page": "https://example.com/next", "depth": 1}),
        ]
    );
    let fetched = fetcher.0.lock().unwrap();
    assert_eq!(
        fetched
            .iter()
            .filter(|url| url.ends_with("/robots.txt"))
            .count(),
        1
    );
    assert!(!fetched.iter().any(|url| url.ends_with("/blocked")));
    assert!(!fetched.iter().any(|url| url.ends_with("/html-only")));
    assert!(!fetched.iter().any(|url| url.ends_with("/too-deep")));
    assert!(!fetched.iter().any(|url| url.ends_with("/denied")));
    assert!(!fetched.iter().any(|url| url.contains("elsewhere.example")));
}

#[tokio::test]
async fn custom_parser_respects_max_pages_and_legacy_checkpoint_resume() {
    let directory = tempfile::tempdir().unwrap();
    let spec = CrawlSpec {
        start_urls: vec!["https://example.com/start".into()],
        max_pages: 2,
        max_depth: 2,
        crawldir: Some(directory.path().to_path_buf()),
        ..CrawlSpec::default()
    };
    let first = crawl_with_parser(
        &spec,
        Arc::new(CallbackFixture(Mutex::new(Vec::new()))),
        &FollowUpParser,
        |_| Ok(()),
    )
    .await
    .unwrap();
    assert_eq!(first.successful, 2);
    assert_eq!(first.visited, 2);
    assert_eq!(first.remaining, 0);
    let restored = restore(&spec).unwrap().unwrap();
    assert_eq!(restored.visited_hashes.len(), 2);
    assert!(restored.queue.is_empty());
    // Both crawl variants use the original checkpoint format and spec hash.
    let second = crawl(&spec, Arc::new(Mock), |_| panic!("must not refetch"))
        .await
        .unwrap();
    assert_eq!(second.visited, 2);
    assert_eq!(second.successful, 0);
    let third = crawl_with_parser(&spec, Arc::new(Mock), &FollowUpParser, |_| {
        panic!("must not parse or refetch")
    })
    .await
    .unwrap();
    assert_eq!(third.visited, 2);
}

struct RedirectFixture;

impl Fetcher for RedirectFixture {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move {
            Ok(FetchPage {
                headers: Default::default(),
                status: 200,
                url: if url.ends_with("/start") {
                    "https://example.com/final/sub/page".into()
                } else {
                    url.into()
                },
                content_type: "text/plain".into(),
                body: "ok".into(),
            })
        })
    }
}

struct RelativeParser;

impl SpiderParser for RelativeParser {
    fn parse<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
        Box::pin(async move {
            if page.depth == 0 {
                Ok(vec![SpiderOutput::Request(SpiderRequest::new("child"))])
            } else {
                Ok(Vec::new())
            }
        })
    }
}

#[tokio::test]
async fn relative_parser_requests_resolve_from_redirect_destination() {
    let spec = CrawlSpec {
        start_urls: vec!["https://example.com/start".into()],
        max_pages: 2,
        max_depth: 1,
        link_allow: vec!["/final/sub/child".into()],
        ..CrawlSpec::default()
    };
    let mut pages = Vec::new();
    let summary = crawl_with_parser(&spec, Arc::new(RedirectFixture), &RelativeParser, |e| {
        if let SpiderEvent::Page(page) = e {
            pages.push(page.url.clone());
        }
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(summary.visited, 2);
    assert_eq!(
        pages,
        [
            "https://example.com/start",
            "https://example.com/final/sub/child"
        ]
    );
}

struct RichRecorder(Mutex<Vec<SpiderRequest>>);

impl Fetcher for RichRecorder {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move { panic!("rich path must call fetch_request, got URL-only {url}") })
    }

    fn fetch_request<'a>(&'a self, request: &'a SpiderRequest) -> RequestFetchFuture<'a> {
        Box::pin(async move {
            self.0.lock().unwrap().push(request.clone());
            Ok(FetchPage {
                headers: Default::default(),
                status: 200,
                url: request.url.clone(),
                content_type: "text/plain".into(),
                body: "ok".into(),
            })
        })
    }
}

struct RichParser;

impl SpiderParser for RichParser {
    fn parse<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
        Box::pin(async move {
            if page.depth != 0 {
                return Ok(Vec::new());
            }
            let post = SpiderRequest::new("/same#fragment")
                .method("post")
                .header("x-test", "first")
                .body(b"alpha".to_vec())
                .priority(10);
            Ok(vec![
                SpiderOutput::Request(SpiderRequest::new("/same")),
                SpiderOutput::Request(post.clone()),
                // Changed scheduling priority cannot bypass dedupe.
                SpiderOutput::Request(post.priority(20)),
                SpiderOutput::Request(
                    SpiderRequest::new("/same")
                        .method("POST")
                        .header("x-test", "first")
                        .body(b"beta".to_vec())
                        .priority(5),
                ),
                SpiderOutput::Request(
                    SpiderRequest::new("/same")
                        .method("POST")
                        .header("x-test", "first")
                        .body(b"gamma".to_vec())
                        .priority(5),
                ),
                SpiderOutput::Request(
                    SpiderRequest::new("/same")
                        .method("POST")
                        .header("x-test", "second")
                        .body(b"alpha".to_vec())
                        .priority(7),
                ),
                SpiderOutput::Request(
                    SpiderRequest::new("/same")
                        .method("PUT")
                        .header("x-test", "first")
                        .body(b"alpha".to_vec())
                        .priority(1),
                ),
            ])
        })
    }
}

#[tokio::test]
async fn rich_requests_reach_fetcher_with_headers_body_priority_and_distinct_dedupe() {
    let fetcher = Arc::new(RichRecorder(Mutex::new(Vec::new())));
    let spec = CrawlSpec {
        start_urls: vec!["https://example.org/start".into()],
        max_pages: 7,
        max_depth: 1,
        concurrency: 1,
        ..CrawlSpec::default()
    };
    let summary = crawl_with_parser(&spec, fetcher.clone(), &RichParser, |_| Ok(()))
        .await
        .unwrap();
    assert_eq!(summary.visited, 7);
    assert_eq!(summary.successful, 7);
    let recorded = fetcher.0.lock().unwrap();
    assert_eq!(recorded.len(), 7);
    assert_eq!(recorded[0].url, "https://example.org/start");
    assert_eq!(
        recorded[1..].iter().map(|r| r.priority).collect::<Vec<_>>(),
        [10, 7, 5, 5, 1, 0]
    );
    assert_eq!(recorded[1].method, "POST");
    assert_eq!(recorded[1].body.as_deref(), Some(b"alpha".as_slice()));
    assert_eq!(recorded[1].headers["x-test"], "first");
    assert_eq!(recorded[1].url, "https://example.org/same");
    assert_eq!(recorded[2].headers["x-test"], "second");
    assert_eq!(recorded[3].body.as_deref(), Some(b"beta".as_slice()));
    assert_eq!(recorded[4].body.as_deref(), Some(b"gamma".as_slice()));
    assert_eq!(recorded[5].method, "PUT");
    assert_eq!(recorded[6].method, "GET");
}

#[tokio::test]
async fn legacy_fetcher_does_not_silently_convert_rich_requests_to_get() {
    let error = Mock
        .fetch_request(&SpiderRequest::new("https://example.org/").method("POST"))
        .await
        .unwrap_err();
    assert!(matches!(error, SpiderFetchError::Unsupported(_)));
    assert!(Mock
        .fetch_request(&SpiderRequest::new("https://example.org/"))
        .await
        .is_ok());
    assert!(Mock
        .fetch_request(&SpiderRequest::new("https://example.org/").method("get"))
        .await
        .is_ok());
}

#[tokio::test]
async fn sensitive_requests_require_explicit_checkpoint_opt_in() {
    let dir = tempfile::tempdir().unwrap();
    let spec = CrawlSpec {
        start_urls: vec!["https://example.org/start".into()],
        crawldir: Some(dir.path().to_path_buf()),
        max_pages: 6,
        ..CrawlSpec::default()
    };
    let fetcher = Arc::new(RichRecorder(Mutex::new(Vec::new())));
    let error = crawl_with_parser(&spec, fetcher, &RichParser, |_| Ok(()))
        .await
        .unwrap_err();
    assert!(error.contains("persist_sensitive_requests"));
    assert!(!error.contains("first"));
    assert!(!state_path(&spec).unwrap().exists());
    // Priority/method alone have no sensitive checkpoint payload.
    let request = SpiderRequest::new("https://example.org/next")
        .method("DELETE")
        .priority(4);
    assert!(request.ensure_checkpoint_privacy(&spec).is_ok());
    assert!(matches!(
        request
            .header("Authorization", "secret")
            .ensure_checkpoint_privacy(&spec),
        Err(SpiderFetchError::SensitivePersistenceDenied)
    ));
}

#[test]
fn header_case_identity_and_debug_redaction() {
    let mut valid_extension_method = SpiderRequest::new("https://example.org/").method("m-search");
    valid_extension_method.validate_fields().unwrap();
    assert_eq!(valid_extension_method.method, "M-SEARCH");
    let mut left = SpiderRequest::new("https://example.org/x?token=not-for-logs")
        .method("post")
        .header("X-Z", "private-value")
        .header("x-a", "another-private-value")
        .body(b"private-body".to_vec());
    let mut right = SpiderRequest::new("https://example.org/x?token=not-for-logs")
        .method("POST")
        .header("x-z", "private-value")
        .header("X-A", "another-private-value")
        .body(b"private-body".to_vec());
    // Upstream hashes the raw `method` argument, so the crawler's transport
    // normalization (uppercase, before any fingerprint is taken) is what
    // makes the two spellings the same request.
    left.validate_fields().unwrap();
    right.validate_fields().unwrap();
    let options = FingerprintOptions {
        include_headers: true,
        ..FingerprintOptions::default()
    };
    assert_eq!(
        left.update_fingerprint(options),
        right.update_fingerprint(options)
    );
    let debug = format!("{left:?}");
    for secret in ["not-for-logs", "private-value", "private-body"] {
        assert!(!debug.contains(secret));
    }
    let mut duplicate = SpiderRequest::new("https://example.org/x")
        .header("X-Key", "one")
        .header("x-key", "two");
    assert_eq!(
        duplicate.validate_fields(),
        Err(SpiderFetchError::InvalidRequest("invalid request headers"))
    );
}

#[test]
fn frontier_payload_budget_is_bounded_and_preserves_state_on_failure() {
    let spec = CrawlSpec {
        start_urls: vec!["https://example.org/start".into()],
        max_pages: 10,
        max_depth: 1,
        ..CrawlSpec::default()
    };
    let rules = LinkRules::compile(&spec).unwrap();
    let visited = HashSet::new();
    let mut scheduler = Scheduler::new(SchedulerConfig::default());
    let mut payload_bytes = 0;
    for i in 0..4 {
        let outcome = enqueue_spider_request(
            SpiderRequest::new(format!("/upload-{i}"))
                .method("POST")
                .body(vec![42; 8 * 1024 * 1024]),
            "https://example.org/start",
            0,
            &spec,
            &rules,
            Frontier {
                visited: &visited,
                legacy_visited: &HashSet::new(),
                scheduler: &mut scheduler,
                reserved_payload_bytes: &mut payload_bytes,
            },
        )
        .unwrap();
        assert_eq!(outcome, EnqueueOutcome::Queued);
    }
    assert_eq!(payload_bytes, MAX_RESERVED_REQUEST_PAYLOAD_BYTES);
    let error = enqueue_spider_request(
        SpiderRequest::new("/upload-extra")
            .method("POST")
            .body(vec![42; 1]),
        "https://example.org/start",
        0,
        &spec,
        &rules,
        Frontier {
            visited: &visited,
            legacy_visited: &HashSet::new(),
            scheduler: &mut scheduler,
            reserved_payload_bytes: &mut payload_bytes,
        },
    )
    .unwrap_err();
    assert!(error.contains("32 MiB"));
    assert_eq!(scheduler.len(), 4);
    assert_eq!(payload_bytes, MAX_RESERVED_REQUEST_PAYLOAD_BYTES);
}

struct InflightBudgetParser;

impl SpiderParser for InflightBudgetParser {
    fn parse<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
        Box::pin(async move {
            let count = match page.depth {
                0 => 4,
                1 => 2,
                _ => 0,
            };
            Ok((0..count)
                .map(|index| {
                    SpiderOutput::Request(
                        SpiderRequest::new(format!(
                            "/depth-{}/child-{index}-{}",
                            page.depth,
                            page.url.len()
                        ))
                        .method("POST")
                        .body(vec![index as u8; 8 * 1024 * 1024]),
                    )
                })
                .collect())
        })
    }
}

#[tokio::test]
async fn completed_request_releases_capacity_but_inflight_requests_stay_reserved() {
    let spec = CrawlSpec {
        start_urls: vec!["https://example.org/start".into()],
        max_depth: 2,
        max_pages: 10,
        concurrency: 2,
        ..CrawlSpec::default()
    };
    let error = crawl_with_parser(
        &spec,
        Arc::new(RichRecorder(Mutex::new(Vec::new()))),
        &InflightBudgetParser,
        |_| Ok(()),
    )
    .await
    .unwrap_err();
    assert!(error.contains("32 MiB"));
}

#[tokio::test]
async fn checkpoint_restores_rich_requests_without_changing_legacy_get_shape() {
    let dir = tempfile::tempdir().unwrap();
    let spec = CrawlSpec {
        start_urls: vec!["https://example.org/seed".into()],
        crawldir: Some(dir.path().to_path_buf()),
        persist_sensitive_requests: true,
        max_pages: 3,
        concurrency: 1,
        ..CrawlSpec::default()
    };
    let rich = SpiderRequest::new("https://example.org/seed")
        .method("POST")
        .header("x-test", "secret")
        .body(b"persisted".to_vec())
        .priority(9);
    persist(
        &spec,
        &Progress {
            queue: vec![
                StoredRequest::Legacy(("https://example.org/seed".into(), 0)),
                StoredRequest::Rich {
                    request: Box::new(rich.clone()),
                    depth: 1,
                },
            ],
            ..Progress::default()
        },
    )
    .unwrap();
    let bytes = std::fs::read(state_path(&spec).unwrap()).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        json["queue"][0],
        serde_json::json!(["https://example.org/seed", 0])
    );
    assert_eq!(
        json["queue"][1]["request"]["body"],
        serde_json::json!([112, 101, 114, 115, 105, 115, 116, 101, 100])
    );
    let fetcher = Arc::new(RichRecorder(Mutex::new(Vec::new())));
    let result = crawl(&spec, fetcher.clone(), |_| Ok(())).await.unwrap();
    assert_eq!(result.visited, 2);
    {
        let calls = fetcher.0.lock().unwrap();
        assert_eq!(
            &calls[..],
            &[rich, SpiderRequest::new("https://example.org/seed")]
        );
    }
    let resumed = restore(&spec).unwrap().unwrap();
    assert!(resumed.queue.is_empty());
    assert_eq!(resumed.visited_hashes.len(), 2);
    let repeated = crawl(&spec, Arc::new(Mock), |_| panic!("unexpected refetch"))
        .await
        .unwrap();
    assert_eq!(repeated.visited, 2);
}

#[tokio::test]
async fn auto_fetcher_sends_method_headers_and_body_over_real_local_http() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/submit", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let size = stream.read(&mut chunk).unwrap();
            if size == 0 {
                break;
            }
            bytes.extend_from_slice(&chunk[..size]);
            if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                let header = String::from_utf8_lossy(&bytes[..end]);
                let length = header
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .and_then(|v| v.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if bytes.len() >= end + 4 + length {
                    break;
                }
            }
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nok")
            .unwrap();
        String::from_utf8(bytes).unwrap()
    });
    let http = rustscrapling_http::HttpClient::new(rustscrapling_http::HttpOptions {
        retries: 0,
        direct: true,
        ..rustscrapling_http::HttpOptions::default()
    })
    .unwrap();
    let fetcher = AutoFetcher(rustscrapling_fetch::Fetcher::new(
        http,
        rustscrapling_fetch::FetchOptions::default(),
    ));
    let request = SpiderRequest::new(url)
        .method("POST")
        .header("X-Spider-Test", "present")
        .body(b"real-wire-body".to_vec());
    let page = fetcher.fetch_request(&request).await.unwrap();
    assert_eq!(page.status, 200);
    assert_eq!(page.body, "ok");
    let wire = server.join().unwrap();
    assert!(wire.starts_with("POST /submit HTTP/1.1"), "{wire}");
    assert!(wire.to_ascii_lowercase().contains("x-spider-test: present"));
    assert!(wire.ends_with("real-wire-body"));
}
use serde_json::json;

struct HookRecorder(Mutex<Vec<SpiderRequest>>);

impl Fetcher for HookRecorder {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move { panic!("unexpected URL-only fetch {url}") })
    }

    fn fetch_request<'a>(&'a self, request: &'a SpiderRequest) -> RequestFetchFuture<'a> {
        Box::pin(async move {
            self.0.lock().unwrap().push(request.clone());
            if request.url.ends_with("/fail") {
                return Err(SpiderFetchError::Backend("connection refused".into()));
            }
            Ok(FetchPage {
                headers: Default::default(),
                status: 200,
                url: request.url.clone(),
                content_type: "text/plain".into(),
                body: "ok".into(),
            })
        })
    }
}

struct HookParser(Mutex<Vec<String>>);

impl SpiderParser for HookParser {
    fn parse<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
        Box::pin(async move {
            self.0.lock().unwrap().push(format!(
                "parse:{}:{}",
                page.callback.as_deref().unwrap_or("parse"),
                page.meta.get("n").map_or(String::new(), |n| n.to_string())
            ));
            match page.callback.as_deref() {
                None => Ok(vec![
                    SpiderOutput::Request(
                        SpiderRequest::new("/detail")
                            .callback("detail")
                            .meta("n", json!(7))
                            .cookie("sid", "abc"),
                    ),
                    // Same URL again: filtered unless dont_filter.
                    SpiderOutput::Request(SpiderRequest::new("/detail").callback("detail")),
                    SpiderOutput::Request(
                        SpiderRequest::new("/start")
                            .dont_filter(true)
                            .callback("again"),
                    ),
                    SpiderOutput::Request(SpiderRequest::new("/fail").callback("never")),
                    SpiderOutput::Item(json!({"keep": true})),
                    SpiderOutput::Item(json!({"drop": true})),
                ]),
                Some("detail") => Err("detail parser failed".into()),
                _ => Ok(Vec::new()),
            }
        })
    }

    fn on_error<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
        Box::pin(async move {
            self.0.lock().unwrap().push(format!(
                "error:{}:{}",
                page.callback.as_deref().unwrap_or("parse"),
                page.error.as_deref().unwrap_or_default()
            ));
            Ok(vec![SpiderOutput::Item(json!({"recovered": page.url}))])
        })
    }

    fn on_scraped_item(&self, item: serde_json::Value) -> Option<serde_json::Value> {
        (item.get("drop").is_none()).then_some(item)
    }
}

#[tokio::test]
async fn callbacks_meta_dont_filter_cookies_and_error_hooks() {
    let fetcher = Arc::new(HookRecorder(Mutex::new(Vec::new())));
    let parser = HookParser(Mutex::new(Vec::new()));
    let spec = CrawlSpec {
        start_urls: vec!["https://example.org/start".into()],
        max_pages: 10,
        max_depth: 2,
        concurrency: 1,
        ..CrawlSpec::default()
    };
    let mut items = Vec::new();
    let summary = crawl_with_parser(&spec, fetcher.clone(), &parser, |event| {
        if let SpiderEvent::Item(value) = event {
            items.push(value.clone());
        }
        Ok(())
    })
    .await
    .unwrap();
    let log = parser.0.lock().unwrap().clone();
    assert!(log.contains(&"parse:parse:".to_owned()), "{log:?}");
    assert!(log.contains(&"parse:detail:7".to_owned()), "{log:?}");
    assert!(
        log.contains(&"parse:again:".to_owned()),
        "dont_filter refetch: {log:?}"
    );
    assert!(
        log.contains(&"error:detail:detail parser failed".to_owned()),
        "{log:?}"
    );
    assert!(
        log.iter()
            .any(|entry| entry.starts_with("error:never:") && entry.contains("connection refused")),
        "{log:?}"
    );
    assert_eq!(summary.parse_errors, 1);
    assert!(items.contains(&json!({"keep": true})));
    assert!(
        !items.contains(&json!({"drop": true})),
        "on_scraped_item drops items"
    );
    assert!(items.iter().any(|item| item.get("recovered").is_some()));
    let requests = fetcher.0.lock().unwrap().clone();
    let detail: Vec<_> = requests
        .iter()
        .filter(|r| r.url.ends_with("/detail"))
        .collect();
    assert_eq!(detail.len(), 1, "duplicate /detail is filtered");
    assert_eq!(
        detail[0].headers.get("Cookie").map(String::as_str),
        Some("sid=abc")
    );
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.url.ends_with("/start"))
            .count(),
        2
    );
}

/// Upstream `Spider.__init__(interval=300.0)` and
/// `CrawlerEngine._is_checkpoint_time`: the periodic save needs a crawldir,
/// a positive interval, and enough elapsed time.
#[test]
fn the_checkpoint_interval_defaults_to_300_and_0_disables_it() {
    let spec = CrawlSpec::default();
    assert_eq!(spec.checkpoint_interval_secs, 300.0);
    assert_eq!(spec.logging_level, SpiderLogLevel::Debug);
    assert_eq!(spec.logging_format, DEFAULT_LOGGING_FORMAT);

    let checkpointed = CrawlSpec {
        crawldir: Some(PathBuf::from("/tmp/rustscrapling-interval-test")),
        ..CrawlSpec::default()
    };
    assert!(!checkpoint_due(&checkpointed, Duration::from_secs(299)));
    assert!(checkpoint_due(&checkpointed, Duration::from_secs(300)));
    assert!(checkpoint_due(&checkpointed, Duration::from_secs(301)));

    // Upstream `interval == 0` turns the periodic save off entirely.
    let off = CrawlSpec {
        checkpoint_interval_secs: 0.0,
        ..checkpointed.clone()
    };
    assert!(!checkpoint_due(&off, Duration::from_secs(100_000)));

    // Without a crawldir the checkpoint system is disabled.
    let no_dir = CrawlSpec {
        checkpoint_interval_secs: 1.0,
        ..CrawlSpec::default()
    };
    assert!(!checkpoint_due(&no_dir, Duration::from_secs(100)));

    // A negative or non-finite interval is refused, like upstream
    // `CheckpointManager.__init__`.
    for invalid in [-1.0, f64::NAN, f64::INFINITY] {
        let spec = CrawlSpec {
            start_urls: vec!["https://example.org/".into()],
            checkpoint_interval_secs: invalid,
            ..CrawlSpec::default()
        };
        let error = spec.validate().unwrap_err();
        assert!(
            error.contains("Checkpoints interval must be equal or greater than 0."),
            "{error}"
        );
    }
    // A specification able to save periodically passes validation.
    let spec = CrawlSpec {
        start_urls: vec!["https://example.org/".into()],
        checkpoint_interval_secs: 0.0,
        ..CrawlSpec::default()
    };
    assert!(spec.validate().is_ok());
}

/// A `logging_format` upstream's `Formatter` would reject cannot be
/// configured, and the interval is not part of the checkpoint identity.
#[test]
fn logging_settings_are_validated_and_stay_out_of_the_spec_hash() {
    let spec = CrawlSpec {
        start_urls: vec!["https://example.org/".into()],
        logging_format: "%(process)d %(message)s".into(),
        ..CrawlSpec::default()
    };
    let error = spec.validate().unwrap_err();
    assert!(error.contains("invalid logging configuration"), "{error}");

    let baseline = CrawlSpec {
        start_urls: vec!["https://example.org/".into()],
        ..CrawlSpec::default()
    };
    let changed = CrawlSpec {
        checkpoint_interval_secs: 1.0,
        logging_level: SpiderLogLevel::Error,
        logging_format: "%(message)s".into(),
        logging_date_format: "%Y/%m/%d %H:%M:%S".into(),
        log_file: Some(PathBuf::from("/tmp/spider.log")),
        ..baseline.clone()
    };
    assert_eq!(spec_hash(&baseline).unwrap(), spec_hash(&changed).unwrap());
    // Reading a specification still takes the settings from TOML.
    let parsed = CrawlSpec::from_toml(
        "start_urls = [\"https://example.org/\"]\ncheckpoint_interval_secs = 0.0\nlogging_level = \"warning\"\n",
    )
    .unwrap();
    assert_eq!(parsed.checkpoint_interval_secs, 0.0);
    assert_eq!(parsed.logging_level, SpiderLogLevel::Warning);
}

#[test]
fn information_gain_bm25_and_unicode_cjk_relevance() {
    let config = InformationGainConfig::from_query("transformer attention 強化学習");
    let scorer = InformationGainScorer::new(config);

    let relevant_anchor = scorer.score_candidate(
        "https://example.org/blog/post-1",
        "Transformer Attention Mechanisms in Practice",
    );
    let relevant_path = scorer.score_candidate(
        "https://example.org/notes/transformer-attention-guide",
        "Read more",
    );
    let cjk_relevant = scorer.score_candidate(
        "https://example.org/ja/article",
        "最新の強化学習アルゴリズムと実装ガイド",
    );
    let unrelated = scorer.score_candidate(
        "https://example.org/cooking/pasta-recipes",
        "Best Homemade Tomato Sauce",
    );

    assert!(relevant_anchor.bm25_relevance > 0.0);
    assert!(relevant_path.bm25_relevance > 0.0);
    assert!(
        relevant_anchor.bm25_relevance > relevant_path.bm25_relevance,
        "anchor text weight (2.0) should outscore URL path weight (1.0)"
    );
    assert!(
        cjk_relevant.bm25_relevance > 0.0,
        "Unicode CJK bigram tokenization should match compound Japanese anchor text"
    );
    assert_eq!(unrelated.bm25_relevance, 0.0);
    assert!(relevant_anchor.priority > unrelated.priority);
}

#[test]
fn information_gain_primary_source_boost_and_seo_penalty() {
    let config = InformationGainConfig::from_query("rust async runtime");
    let scorer = InformationGainScorer::new(config);

    let arxiv_pdf = scorer.score_candidate(
        "https://arxiv.org/pdf/2401.12345.pdf",
        "Rust Async Runtime Formal Verification",
    );
    let github_repo = scorer.score_candidate(
        "https://github.com/tokio-rs/tokio",
        "Tokio Rust Async Runtime",
    );
    let rfc_doc = scorer.score_candidate(
        "https://www.rfc-editor.org/rfc/rfc9110.html",
        "HTTP Semantics Specification",
    );
    let ac_jp = scorer.score_candidate(
        "https://www.u-tokyo.ac.jp/research/rust-runtime.pdf",
        "Systems Paper",
    );
    let docs_sub = scorer.score_candidate(
        "https://docs.rs/tokio/latest/tokio/",
        "Tokio Rust Async Runtime Documentation",
    );
    let dev_sub = scorer.score_candidate(
        "https://developer.mozilla.org/en-US/docs/Web/HTTP",
        "HTTP Reference",
    );
    let seo_farm = scorer.score_candidate(
        "https://www.quora.com/What-is-rust-async-runtime",
        "Rust Async Runtime Answers",
    );
    let tag_page = scorer.score_candidate(
        "https://randomblog.example/tag/rust-async-runtime",
        "Rust Async Runtime Tag Archive",
    );

    assert!(arxiv_pdf.primary_source_boost > github_repo.primary_source_boost);
    assert!(github_repo.primary_source_boost > 0.0);
    assert!(rfc_doc.primary_source_boost > 0.0);
    assert!(ac_jp.primary_source_boost > 0.0);
    assert!(docs_sub.primary_source_boost > 0.0);
    assert!(dev_sub.primary_source_boost > 0.0);
    assert!(seo_farm.penalty > 0.0);
    assert!(tag_page.penalty > 0.0);
    assert!(arxiv_pdf.priority > github_repo.priority);
    assert!(github_repo.priority > seo_farm.priority);
    assert!(docs_sub.priority > tag_page.priority);
}

#[test]
fn information_gain_domain_diversity_decay_prevents_hogging() {
    let config = InformationGainConfig::from_query("vector search hnsw");
    let mut scorer = InformationGainScorer::new(config);

    let first_noisy = scorer.score_and_record(
        "https://noisy-site.example/vector-search-hnsw-1",
        "Vector Search HNSW Guide",
    );
    let mut last_noisy = first_noisy;
    for i in 2..=20 {
        let s = scorer.score_and_record(
            &format!("https://noisy-site.example/vector-search-hnsw-{i}"),
            "Vector Search HNSW Guide",
        );
        assert!(
            s.total < last_noisy.total,
            "domain diversity decay must strictly lower repeated-domain score at #{i}"
        );
        last_noisy = s;
    }

    let fresh_domain = scorer.score_candidate(
        "https://fresh-lab.example/vector-search-hnsw",
        "Vector Search HNSW Guide",
    );
    assert!(
        fresh_domain.priority > last_noisy.priority,
        "fresh domain ({}) must outrank 20th candidate from noisy domain ({})",
        fresh_domain.priority,
        last_noisy.priority
    );
    assert_eq!(
        scorer.domain_count("https://noisy-site.example/anything"),
        20
    );
}

#[test]
fn scheduler_with_information_gain_orders_research_frontier() {
    let ig = InformationGainConfig::from_query("simhash deduplication crawler");
    let mut scheduler = Scheduler::with_information_gain(SchedulerConfig::default(), ig);

    assert!(scheduler.enqueue_with_anchor(
        QueuedEntry {
            request: SpiderRequest::new("https://www.quora.com/simhash-deduplication"),
            depth: 1,
        },
        "SimHash Deduplication Q&A",
    ));
    assert!(scheduler.enqueue_with_anchor(
        QueuedEntry {
            request: SpiderRequest::new("https://blog.example/simhash-notes"),
            depth: 1,
        },
        "SimHash Crawler Notes",
    ));
    assert!(scheduler.enqueue_with_anchor(
        QueuedEntry {
            request: SpiderRequest::new("https://arxiv.org/pdf/2401.99999.pdf"),
            depth: 1,
        },
        "SimHash Near-Duplicate Deduplication for Web Crawlers",
    ));
    // Duplicate URL must be rejected without incrementing domain count.
    assert!(!scheduler.enqueue_with_anchor(
        QueuedEntry {
            request: SpiderRequest::new("https://arxiv.org/pdf/2401.99999.pdf"),
            depth: 1,
        },
        "Duplicate arXiv PDF",
    ));
    assert_eq!(
        scheduler
            .information_gain()
            .unwrap()
            .domain_count("https://arxiv.org/"),
        1
    );

    // Enqueue via standard `enqueue` using `meta["anchor_text"]`.
    assert!(scheduler.enqueue(QueuedEntry {
        request: SpiderRequest::new("https://github.com/org/simhash-rs").meta(
            "anchor_text",
            serde_json::Value::String("SimHash Deduplication Library".into()),
        ),
        depth: 1,
    }));

    // Verify snapshot/restore preserves information-gain priority order.
    let snap = scheduler.snapshot();
    let mut restored = Scheduler::new(SchedulerConfig::default());
    restored.restore(&snap);

    let first = restored.dequeue().unwrap();
    let second = restored.dequeue().unwrap();
    let third = restored.dequeue().unwrap();
    let fourth = restored.dequeue().unwrap();

    assert_eq!(first.request.url, "https://arxiv.org/pdf/2401.99999.pdf");
    assert_eq!(second.request.url, "https://github.com/org/simhash-rs");
    assert_eq!(third.request.url, "https://blog.example/simhash-notes");
    assert_eq!(
        fourth.request.url,
        "https://www.quora.com/simhash-deduplication"
    );
}

#[test]
fn crawl_spec_information_gain_preserves_legacy_spec_hash() {
    let baseline = CrawlSpec {
        start_urls: vec!["https://example.org/".into()],
        ..CrawlSpec::default()
    };
    let parsed = CrawlSpec::from_toml(
        "start_urls = [\"https://example.org/\"]\n\
         [information_gain]\n\
         query_terms = [\"rust\", \"spider\"]\n\
         primary_source_boost = 3.0\n",
    )
    .unwrap();
    assert!(baseline.information_gain.is_none());
    let ig = parsed.information_gain.as_ref().unwrap();
    assert_eq!(ig.query_terms, vec!["rust", "spider"]);
    assert_eq!(ig.primary_source_boost, 3.0);
    assert_ne!(spec_hash(&baseline).unwrap(), spec_hash(&parsed).unwrap());
}

#[test]
fn simhash_rejects_exact_and_syndicated_near_duplicates() {
    let original = r#"
        <html><head><title>Original News</title><style>.ad{display:none}</style></head>
        <body>
          <nav>Home | Tech | Science</nav>
          <article>
            <h1>Distributed Crawler Frontier Optimization in Modern Systems</h1>
            <p>Large scale research crawlers require efficient frontier prioritization,
            politeness scheduling, and rapid near duplicate detection to avoid wasting
            bandwidth on syndicated mirrors and boilerplate aggregator pages across the web.
            Using sixty four bit SimHash fingerprints with multi index pigeonhole hashing,
            engines can prune near identical documents in sub microsecond latency while
            maintaining exact recall for Hamming distances up to three bits.</p>
            <p>Furthermore, primary source boosting prioritizes peer reviewed PDF papers,
            arXiv preprints, RFC standards, and open source repositories over content farms.</p>
          </article>
          <footer>Copyright 2026 Original Publisher</footer>
        </body></html>
    "#;

    // Syndicated clone: different header/nav/footer/aside/script + minor text tweak.
    let syndicated_mirror = r#"
        <html><head><title>Mirror Daily</title><script>track("ad-mirror");</script></head>
        <body>
          <aside class="sidebar">Subscribe Now</aside>
          <main>
            <h1>Distributed Crawler Frontier Optimization in Modern Systems</h1>
            <p>Large scale research crawlers require efficient frontier prioritization,
            politeness scheduling, and rapid near duplicate detection to avoid wasting
            bandwidth on syndicated mirrors and boilerplate aggregator pages across the web.
            Using sixty four bit SimHash fingerprints with multi index pigeonhole hashing,
            engines can prune near identical documents in sub microsecond latency while
            maintaining exact recall for Hamming distances up to three bits.</p>
            <p>Furthermore, primary source boosting prioritizes peer reviewed PDF papers,
            arXiv preprints, RFC standards, and open source repositories over content farms.</p>
          </main>
          <footer>Syndicated via Mirror Network</footer>
        </body></html>
    "#;

    let unrelated = r#"
        <html><body>
          <h1>Sourdough Bread Fermentation and Hydration Ratios</h1>
          <p>Baking artisan loaves at seventy eight percent hydration demands careful bulk
          fermentation, stretch and fold intervals, Dutch oven steam trapping, and thorough
          cooling on a wire rack before slicing the caramelized crust.</p>
        </body></html>
    "#;

    let mut index = SimHashIndex::new();
    let first = index.check_and_insert_text(original);
    assert!(!first.is_near_duplicate);
    assert_eq!(index.len(), 1);

    let mirror = index.check_and_insert_text(syndicated_mirror);
    assert!(
        mirror.is_near_duplicate,
        "syndicated mirror should be pruned (hamming={})",
        hamming_distance(first.fingerprint, mirror.fingerprint)
    );
    assert!(mirror.hamming_distance.unwrap() <= DEFAULT_SIMHASH_MAX_DISTANCE);
    assert_eq!(index.len(), 1);

    let distinct = index.check_and_insert_text(unrelated);
    assert!(!distinct.is_near_duplicate);
    assert!(hamming_distance(first.fingerprint, distinct.fingerprint) > 10);
    assert_eq!(index.len(), 2);
}

#[test]
fn simhash_index_exact_recall_for_all_hamming_distances_up_to_3() {
    let mut index = SimHashIndex::new();
    let base: u64 = 0x1234_5678_9abc_def0;
    assert!(index.insert(base));

    // Distance 0 (exact)
    assert!(!index.insert(base));
    // Distance 1 in band 0
    assert!(!index.insert(base ^ (1u64 << 3)));
    // Distance 2 across bands 0 and 2
    assert!(!index.insert(base ^ (1u64 << 5) ^ (1u64 << 37)));
    // Distance 3 across bands 0, 1, 3 (band 2 remains identical -> pigeonhole match!)
    let dist3 = base ^ (1u64 << 1) ^ (1u64 << 20) ^ (1u64 << 60);
    assert_eq!(hamming_distance(base, dist3), 3);
    assert!(!index.insert(dist3));

    // Distance 4 across all 4 bands -> MUST NOT be rejected when max_distance == 3
    let dist4 = base ^ (1u64 << 2) ^ (1u64 << 18) ^ (1u64 << 34) ^ (1u64 << 50);
    assert_eq!(hamming_distance(base, dist4), 4);
    assert!(index.insert(dist4));
    assert_eq!(index.len(), 2);
}

#[test]
fn simhash_handles_unicode_cjk_and_empty_text() {
    assert_eq!(compute_simhash(""), 0);
    assert_eq!(compute_simhash("<div><span></span></div>"), 0);

    let ja_a = "大規模研究クローラでは情報利得スコアとシムハッシュ近傍重複排除が極めて重要である。一次情報源を優先して収集することでノイズを削減し、学術論文や公式仕様書やオープンソース実装への参照を効率的に辿ることができる。さらにドメイン多様性減衰を導入することで単一の低品質サイトがフロンティアを占有する問題を防ぎ、再現可能なチェックポイントと共に安定したクロールを実現する。";
    let ja_b = "【転載】大規模研究クローラでは情報利得スコアとシムハッシュ近傍重複排除が極めて重要である。一次情報源を優先して収集することでノイズを削減し、学術論文や公式仕様書やオープンソース実装への参照を効率的に辿ることができる。さらにドメイン多様性減衰を導入することで単一の低品質サイトがフロンティアを占有する問題を防ぎ、再現可能なチェックポイントと共に安定したクロールを実現する。";
    let fp_a = compute_simhash(ja_a);
    let fp_b = compute_simhash(ja_b);
    assert_ne!(fp_a, 0);
    assert!(
        hamming_distance(fp_a, fp_b) <= 3,
        "CJK syndicated text should be near-duplicate (dist={})",
        hamming_distance(fp_a, fp_b)
    );
}

#[test]
fn extract_research_leads_from_academic_html() {
    let html = r#"
        <!doctype html>
        <html>
        <head>
          <link rel="canonical" href="/papers/2026/frontier-crawler?b=2&amp;a=1#top" />
          <link rel="alternate" type="application/rss+xml; charset=utf-8" href="/feeds/papers.rss" />
          <link rel="alternate" type="application/atom+xml" href="https://lab.example/atom.xml" />
          <link rel="alternate" type="text/html" href="/ja/page" />
          <meta name="citation_doi" content="doi:10.1145/3292500.3330701" />
          <meta name="citation_arxiv_id" content="arXiv:2401.12345v2" />
          <meta name="citation_pdf_url" content="/pdfs/frontier-crawler.pdf" />
          <style>/* 10.9999/ignored-in-style */</style>
          <script>const ignored = "10.8888/ignored-in-js";</script>
          <script type="application/ld+json">{"sameAs": "https://doi.org/10.1038/s41586-023-06091-8"}</script>
        </head>
        <body>
          <p>See also 10.1109/TPAMI.2024.1234567, arXiv:2305.10403, and
          <a href="https://arxiv.org/abs/1706.03762">Attention Is All You Need</a>.</p>
          <p>Download <a href="downloads/appendix.PDF">Appendix PDF</a> or
          <a href="https://arxiv.org/pdf/2401.12345v2.pdf">arXiv PDF</a>.</p>
          <p>Code: <a href="https://github.com/iiinno/RustScrapling">RustScrapling</a>,
          ignore <a href="https://github.com/login">Login</a> and
          <a href="https://github.com/features">Features</a>.</p>
        </body>
        </html>
    "#;

    let leads = extract_research_leads(html, "https://lab.example/papers/2026/");
    assert_eq!(
        leads.canonical_url.as_deref(),
        Some("https://lab.example/papers/2026/frontier-crawler?a=1&b=2")
    );
    assert_eq!(
        leads.feed_urls,
        vec![
            "https://lab.example/feeds/papers.rss",
            "https://lab.example/atom.xml",
        ]
    );
    assert_eq!(
        leads.dois,
        vec![
            "10.1145/3292500.3330701",
            "10.1038/s41586-023-06091-8",
            "10.1109/TPAMI.2024.1234567",
        ]
    );
    assert_eq!(
        leads.arxiv_ids,
        vec!["2401.12345v2", "2305.10403", "1706.03762"]
    );
    assert_eq!(
        leads.pdf_urls,
        vec![
            "https://lab.example/pdfs/frontier-crawler.pdf",
            "https://lab.example/papers/2026/downloads/appendix.PDF",
            "https://arxiv.org/pdf/2401.12345v2.pdf",
        ]
    );
    assert_eq!(
        leads.github_urls,
        vec!["https://github.com/iiinno/RustScrapling"]
    );
    assert!(!leads.is_empty());
    let follow = leads.to_follow_urls();
    assert!(follow.contains(&"https://doi.org/10.1145/3292500.3330701".to_string()));
    assert!(follow.contains(&"https://arxiv.org/abs/1706.03762".to_string()));
}

#[test]
fn extract_research_leads_from_plain_text_and_markdown() {
    let text = "\
        References:\n\
        - Paper A: https://doi.org/10.48550/arXiv.2303.08774.\n\
        - Paper B (arXiv:2402.01234) and https://arxiv.org/pdf/2402.01234.pdf\n\
        - Repo: https://github.com/rust-lang/rust/releases/tag/1.80.0\n\
        - Standalone DOI: (10.1002/(SICI)1097-4571).\n\
    ";
    let leads = extract_research_leads(text, "");
    assert_eq!(
        leads.dois,
        vec!["10.48550/arXiv.2303.08774", "10.1002/(SICI)1097-4571"]
    );
    assert_eq!(leads.arxiv_ids, vec!["2402.01234"]);
    assert_eq!(leads.pdf_urls, vec!["https://arxiv.org/pdf/2402.01234.pdf"]);
    assert_eq!(
        leads.github_urls,
        vec!["https://github.com/rust-lang/rust/releases/tag/1.80.0"]
    );
}

#[test]
fn bench_loop4_08_infogain_50k_candidates() {
    let config = InformationGainConfig::from_query(
        "transformer attention sparse retrieval citation graph rust crawler",
    );
    let mut scorer = InformationGainScorer::new(config);

    let templates: [(&str, &str); 8] = [
        (
            "https://arxiv.org/pdf/2401.{i}.pdf",
            "Sparse Retrieval and Transformer Attention for Citation Graphs",
        ),
        (
            "https://github.com/research-org/rust-crawler-{i}",
            "High-throughput Rust Crawler with BM25 Frontier",
        ),
        (
            "https://doi.org/10.1145/3534678.{i}",
            "ACM SIGKDD Information Gain Crawling",
        ),
        (
            "https://docs.rs/rustscrapling/{i}/index.html",
            "RustScrapling Spider API Reference",
        ),
        (
            "https://www.u-tokyo.ac.jp/papers/nlp-{i}.pdf",
            "University Technical Report on Citation Chaining",
        ),
        (
            "https://www.quora.com/What-is-transformer-attention-{i}",
            "Quora Aggregator Q&A Thread",
        ),
        (
            "https://www.pinterest.com/pin/crawler-infographic-{i}",
            "Pinterest Pin Board",
        ),
        (
            "https://blog-{d}.example.org/posts/retrieval-notes-{i}",
            "Engineering Notes on Sparse Retrieval and Crawlers",
        ),
    ];

    let candidates: Vec<(String, &'static str)> = (0..50_000usize)
        .map(|i| {
            let (url_tpl, anchor) = templates[i % templates.len()];
            let url = url_tpl
                .replace("{i}", &i.to_string())
                .replace("{d}", &(i % 500).to_string());
            (url, anchor)
        })
        .collect();

    let start = Instant::now();
    let mut priority_acc: i64 = 0;
    for (url, anchor) in &candidates {
        let score = scorer.score_and_record(url, anchor);
        priority_acc += i64::from(score.priority);
    }
    let elapsed = start.elapsed();
    let us_per_item = elapsed.as_secs_f64() * 1e6 / candidates.len() as f64;
    let items_per_sec = candidates.len() as f64 / elapsed.as_secs_f64().max(1e-9);
    eprintln!(
        "[bench_loop4_08_infogain_50k] n=50000 elapsed={:.3}ms ({:.3} us/candidate, {:.0} candidates/s) acc={priority_acc}",
        elapsed.as_secs_f64() * 1000.0,
        us_per_item,
        items_per_sec
    );
    assert_ne!(priority_acc, 0);
}

#[test]
fn bench_loop4_08_simhash_10k_near_duplicate_checks() {
    let mut index = SimHashIndex::with_capacity(10_000, DEFAULT_SIMHASH_MAX_DISTANCE);
    let mut fingerprints = Vec::with_capacity(10_000);
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    for i in 0..10_000usize {
        if i >= 100 && i % 5 == 0 {
            // 20% near-duplicates with 3 bit flips across distinct bands from a novel entry
            let base = fingerprints[i - 99];
            let flipped =
                base ^ (1u64 << (i % 16)) ^ (1u64 << (16 + (i % 16))) ^ (1u64 << (48 + (i % 16)));
            fingerprints.push(flipped);
        } else {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let fp = state ^ (state >> 29);
            fingerprints.push(fp);
        }
    }

    let start = Instant::now();
    let mut pruned = 0usize;
    let mut inserted = 0usize;
    for &fp in &fingerprints {
        if index.insert(fp) {
            inserted += 1;
        } else {
            pruned += 1;
        }
    }
    let elapsed = start.elapsed();
    let ns_per_check = elapsed.as_secs_f64() * 1e9 / fingerprints.len() as f64;
    let checks_per_sec = fingerprints.len() as f64 / elapsed.as_secs_f64().max(1e-9);
    eprintln!(
        "[bench_loop4_08_simhash_10k] n=10000 inserted={inserted} pruned={pruned} elapsed={:.3}ms ({:.1} ns/check, {:.0} checks/s)",
        elapsed.as_secs_f64() * 1000.0,
        ns_per_check,
        checks_per_sec
    );
    assert!(
        pruned >= 1980,
        "expected >=1980 near-dups pruned, got {pruned}"
    );
    assert_eq!(inserted + pruned, 10_000);
}

#[test]
fn bench_loop4_08_citation_extraction_300kb_html() {
    let mut html = String::with_capacity(320_000);
    html.push_str(
        "<!doctype html><html><head>\
         <link rel=\"canonical\" href=\"https://research.example.org/survey/2026/frontier\" />\
         <link rel=\"alternate\" type=\"application/atom+xml\" href=\"/feeds/atom.xml\" />\
         <meta name=\"citation_doi\" content=\"10.1145/3600000.3600001\" />\
         <meta name=\"citation_pdf_url\" content=\"/papers/frontier-2026.pdf\" />\
         <style>body{font-family:sans-serif;color:#222;margin:0;padding:0;}</style>\
         <script>window.__DATA__ = { ignored: '10.9999/skipme' };</script>\
         </head><body><main>\n",
    );
    let mut idx = 0usize;
    while html.len() < 305_000 {
        html.push_str(&format!(
            "<section id=\"ref-{idx}\"><h2>Section {idx}: Large-Scale Information Retrieval</h2>\
             <p>Prior work in distributed web crawling and citation chaining demonstrates substantial \
             gains in recall when combining BM25 frontier scoring with primary source identification \
             (see DOI 10.1145/3534678.{idx:04} and arXiv:2401.{arxiv:05}v1). Implementation details \
             and evaluation benchmarks are published at \
             <a href=\"https://github.com/research-lab/crawler-bench-{repo}\">GitHub Repository</a> \
             alongside the <a href=\"/papers/ref-{idx}.pdf\">full PDF preprint</a> and \
             <a href=\"https://arxiv.org/abs/2308.{arxiv:05}\">arXiv abstract</a>.</p>\
             <p>Additional experimental notes cover politeness delays, robots.txt compliance, \
             bloom/simhash deduplication, and reproducible checkpoint serialization across clusters.</p>\
             </section>\n",
            idx = idx,
            arxiv = 10000 + (idx % 89999),
            repo = idx % 120,
        ));
        idx += 1;
    }
    html.push_str("</main></body></html>");
    let size_bytes = html.len();
    assert!(size_bytes >= 300_000, "html size={size_bytes}");

    let iters = 10usize;
    let start = Instant::now();
    let mut last_total = 0usize;
    for _ in 0..iters {
        let leads = extract_research_leads(&html, "https://research.example.org/survey/2026/");
        last_total = leads.total_leads();
    }
    let elapsed = start.elapsed();
    let ms_per_doc = elapsed.as_secs_f64() * 1000.0 / iters as f64;
    let mb_per_sec =
        (size_bytes * iters) as f64 / (1024.0 * 1024.0) / elapsed.as_secs_f64().max(1e-9);
    eprintln!(
        "[bench_loop4_08_citation_300kb] size={}B iters={iters} leads={last_total} elapsed={:.3}ms/doc ({:.1} MiB/s)",
        size_bytes,
        ms_per_doc,
        mb_per_sec
    );
    assert!(last_total > 500);
}

#[test]
fn adaptive_stopping_triggers_after_two_consecutive_saturated_steps() {
    let mut tracker = AdaptiveStoppingTracker::new(AdaptiveStoppingConfig {
        query_terms: vec!["rust".into(), "async".into(), "tokio".into()],
        critical_terms: Vec::new(),
        coverage_threshold: 0.80,
        min_marginal_novelty: 0.15,
        consecutive_saturated_steps: 2,
        min_docs: 2,
    });

    let doc1 = "Rust async runtime benchmarks with Tokio work-stealing scheduler and epoll IO. \
                Detailed throughput measurements across 64 worker threads and zero-copy buffers.";
    let d1 = tracker.observe_document(doc1);
    assert!((d1.coverage - 1.0).abs() < 1e-9);
    assert!(d1.gap_items.is_empty());
    assert!(!d1.should_stop, "must not stop on first doc");

    // Near-duplicate mirror #1: low marginal novelty -> consecutive_saturated = 1
    let doc2 = "Rust async runtime benchmarks with Tokio work-stealing scheduler and epoll IO. \
                Detailed throughput measurements across 64 worker threads and zero-copy buffers!";
    let d2 = tracker.observe_document(doc2);
    assert!(d2.marginal_novelty < 0.15);
    assert_eq!(d2.consecutive_saturated, 1);
    assert!(!d2.should_stop, "requires 2 consecutive saturated steps");

    // Near-duplicate mirror #2: low marginal novelty -> consecutive_saturated = 2 -> stop!
    let doc3 = "Rust async runtime benchmarks with Tokio work-stealing scheduler and epoll IO. \
                Detailed throughput measurements across 64 worker threads and zero-copy buffers.";
    let d3 = tracker.observe_document(doc3);
    assert!(d3.marginal_novelty < 0.15);
    assert_eq!(d3.consecutive_saturated, 2);
    assert!(
        d3.should_stop,
        "should stop after 2 consecutive saturated steps"
    );
    assert!(tracker.should_stop());
}

#[test]
fn adaptive_stopping_blocks_premature_stop_while_critical_gap_items_uncovered() {
    // 5 terms total: 4 covered => coverage = 0.80 (>= threshold),
    // but critical term "benchmark" is still missing!
    let mut tracker = AdaptiveStoppingTracker::new(AdaptiveStoppingConfig {
        query_terms: vec![
            "rust".into(),
            "http3".into(),
            "quic".into(),
            "tls".into(),
            "benchmark".into(),
        ],
        critical_terms: vec!["benchmark".into()],
        coverage_threshold: 0.80,
        min_marginal_novelty: 0.15,
        consecutive_saturated_steps: 2,
        min_docs: 2,
    });

    let base_no_bench = "Rust HTTP3 and QUIC transport with modern TLS 1.3 handshake optimization \
                         and multiplexed stream flow control for web scraping workloads.";
    let d1 = tracker.observe_document(base_no_bench);
    assert!((d1.coverage - 0.80).abs() < 1e-9);
    assert_eq!(d1.critical_gap_items, vec!["benchmark"]);
    assert!(!d1.should_stop);

    // Even after 3 identical redundant docs, critical gap prevents premature stopping.
    for _ in 0..3 {
        let d = tracker.observe_document(base_no_bench);
        assert!(
            !d.should_stop,
            "must NOT stop while critical gap_items remain uncovered"
        );
        assert_eq!(d.critical_gap_items, vec!["benchmark"]);
        assert_eq!(d.consecutive_saturated, 0);
    }

    // Once a document covers "benchmark", critical gap clears.
    let with_bench = "Comprehensive benchmark evaluation of Rust HTTP3 QUIC TLS throughput: \
                      p50 latency 12ms and p99 latency 48ms across 10k concurrent connections.";
    let d_cov = tracker.observe_document(with_bench);
    assert!((d_cov.coverage - 1.0).abs() < 1e-9);
    assert!(d_cov.critical_gap_items.is_empty());
    assert!(
        !d_cov.should_stop,
        "newly covered doc resets saturation streak"
    );

    // Two subsequent redundant docs now allow stopping cleanly.
    let _ = tracker.observe_document(with_bench);
    let d_stop = tracker.observe_document(with_bench);
    assert!(d_stop.should_stop);
}

#[test]
fn adaptive_stopping_handles_cjk_query_and_resets_on_novel_doc() {
    let mut tracker = AdaptiveStoppingTracker::from_query("量子コンピュータ 誤り訂正 2026");
    let d1 = tracker.observe_document(
        "2026年の量子コンピュータ研究では表面符号による誤り訂正が大幅に前進し論理量子ビットの安定性が向上した。",
    );
    assert!((d1.coverage - 1.0).abs() < 1e-9, "coverage={}", d1.coverage);
    assert!(d1.gap_items.is_empty());

    // 1 redundant doc -> consecutive_saturated = 1
    let d2 = tracker.observe_document(
        "2026年の量子コンピュータ研究では表面符号による誤り訂正が大幅に前進し論理量子ビットの安定性が向上した。",
    );
    assert_eq!(d2.consecutive_saturated, 1);
    assert!(!d2.should_stop);

    // 1 genuinely novel doc -> resets consecutive_saturated back to 0!
    let d3 = tracker.observe_document(
        "Superconducting transmon cryostats operating at 15 millikelvin face wiring thermal load \
         bottlenecks that photonic interconnects and cryo-CMOS controllers aim to alleviate.",
    );
    assert!(
        d3.marginal_novelty >= 0.15,
        "novel doc should have high Hamming novelty: {}",
        d3.marginal_novelty
    );
    assert_eq!(d3.consecutive_saturated, 0);
    assert!(!d3.should_stop);
}

#[tokio::test]
async fn spider_crawl_stops_early_when_adaptive_stopping_saturates() {
    struct SaturatedMockFetcher;
    impl Fetcher for SaturatedMockFetcher {
        fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
            Box::pin(async move {
                // Every page carries identical body content covering all query terms,
                // so after 3 sequential fetches (1 initial + 2 consecutive saturated),
                // adaptive stopping halts the 10-URL crawl early.
                let body = "<html><body><article><h1>RustScrapling Adaptive Stopping</h1>\
                    <p>RustScrapling adaptive stopping tracks query coverage and 64-bit SimHash \
                    saturation across crawled pages to prevent wasted hops on syndicated mirrors.</p>\
                    </article></body></html>"
                    .to_owned();
                Ok(FetchPage {
                    status: 200,
                    url: url.to_owned(),
                    content_type: "text/html".to_owned(),
                    body,
                    headers: BTreeMap::new(),
                })
            })
        }
    }

    let start_urls: Vec<String> = (0..10)
        .map(|i| format!("https://example.com/page-{i}"))
        .collect();
    let spec = CrawlSpec {
        start_urls,
        allowed_domains: vec!["example.com".to_owned()],
        max_pages: 10,
        max_depth: 0,
        concurrency: 1,
        adaptive_stopping: Some(AdaptiveStoppingConfig::from_query(
            "RustScrapling adaptive stopping",
        )),
        ..CrawlSpec::default()
    };

    let mut visited = 0usize;
    let summary = crawl(&spec, Arc::new(SaturatedMockFetcher), |_item| {
        visited += 1;
        Ok(())
    })
    .await
    .expect("crawl succeeds");

    assert_eq!(
        visited, 3,
        "should stop early after 1 initial + 2 saturated docs"
    );
    assert_eq!(summary.successful, 3);
}
