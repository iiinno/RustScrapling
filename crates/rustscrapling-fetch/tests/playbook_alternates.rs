use rustscrapling_fetch::{
    AlternateFormat, AlternateRule, AlternateTrigger, BrowserBackend, BrowserFuture, ContentInput,
    FetchErrorKind, FetchOptions, FetchResponse, FetchTier, Fetcher, PlaybookIndex, PlaybookSpec,
};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn spawn_router<F>(handler: F) -> String
where
    F: Fn(&str) -> (u16, &'static str, String) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (status, content_type, body) = handler(path);
                let reason = match status {
                    200 => "OK",
                    403 => "Forbidden",
                    500 => "Internal Server Error",
                    _ => "Error",
                };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    format!("http://127.0.0.1:{}", addr.port())
}

fn local_http_client() -> HttpClient {
    HttpClient::new(HttpOptions {
        direct: true,
        block_internal_destinations: false,
        ..HttpOptions::default()
    })
    .expect("http client")
}

#[tokio::test]
async fn blocked_primary_falls_back_to_json_alternate_and_learns_per_host() {
    let primary_hits = Arc::new(AtomicUsize::new(0));
    let alt_hits = Arc::new(AtomicUsize::new(0));
    let p_hits = Arc::clone(&primary_hits);
    let a_hits = Arc::clone(&alt_hits);

    let base = spawn_router(move |path| match path {
        "/r/rust" => {
            p_hits.fetch_add(1, Ordering::SeqCst);
            (
                403,
                "text/html; charset=utf-8",
                "<html><body><h1>Access Denied</h1><p>Blocked by WAF</p></body></html>".into(),
            )
        }
        "/r/rust.json" => {
            a_hits.fetch_add(1, Ordering::SeqCst);
            let payload = r#"{"kind":"Listing","data":{"children":[{"data":{"title":"RustScrapling Alternates","subreddit":"rust","author":"ferris","score":420,"selftext":"Official JSON endpoint returns clean structured posts quickly without blocking."}}]}}"#;
            (200, "application/json", payload.into())
        }
        _ => (404, "text/plain", "not found".into()),
    })
    .await;

    let pb = PlaybookSpec {
        contract_version: 1,
        id: "local-reddit".into(),
        domain_pattern: "127.0.0.1".into(),
        preferred_tier: None,
        wait_selector: None,
        headers: BTreeMap::new(),
        extract_selectors: BTreeMap::new(),
        alternates: vec![AlternateRule {
            id: "local_json".into(),
            rewrite: "{url}.json".into(),
            format: AlternateFormat::Json,
            when: AlternateTrigger::BlockedOrTimeout,
        }],
        consent_selectors: Vec::new(),
        expand_selectors: Vec::new(),
        scroll: None,
        auth: None,
    };
    let index = PlaybookIndex::build(vec![pb]).expect("playbook index");

    let db_path = std::env::temp_dir().join(format!(
        "rustscrapling_alt_learn_{}.sqlite",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&db_path);

    let fetcher = Fetcher::new(local_http_client(), FetchOptions::default())
        .with_playbooks(index.clone())
        .with_learning_db(&db_path)
        .expect("learning db");

    // 1st request: primary returns 403 -> falls back to .json alternate.
    let target = format!("{base}/r/rust");
    let resp = fetcher
        .fetch(HttpRequest::get(&target), FetchTier::Auto)
        .await
        .expect("alternate fallback should succeed");

    assert_eq!(resp.status, 200);
    let source = resp.source.as_ref().expect("source metadata must be set");
    assert_eq!(source.via, "alternate");
    assert_eq!(source.alternate_id.as_deref(), Some("local_json"));
    assert_eq!(source.url, format!("{base}/r/rust.json"));

    let decoded = ContentInput::from(&resp).extract(None).expect("extract");
    let extracted = decoded.extracted.expect("extracted page");
    assert!(extracted.text.contains("RustScrapling Alternates"));
    assert!(extracted.text.contains("Official JSON endpoint"));
    // Initial request (+ at most 1 reactive homepage-warmup retry) before alternate fallback.
    let hits_after_first = primary_hits.load(Ordering::SeqCst);
    assert!(
        (1..=2).contains(&hits_after_first),
        "expected 1..=2 primary hits before alternate fallback, got {hits_after_first}"
    );
    assert_eq!(alt_hits.load(Ordering::SeqCst), 1);

    // 2nd request with a fresh Fetcher sharing the SQLite learning DB:
    // learned host alternate should be tried directly without hitting primary!
    let fetcher2 = Fetcher::new(local_http_client(), FetchOptions::default())
        .with_playbooks(index)
        .with_learning_db(&db_path)
        .expect("reload learning db");
    assert_eq!(
        fetcher2.learned_alternate(&target).await.as_deref(),
        Some("local_json")
    );

    let resp2 = fetcher2
        .fetch(HttpRequest::get(&target), FetchTier::Auto)
        .await
        .expect("learned alternate should succeed");
    assert_eq!(
        resp2
            .source
            .as_ref()
            .and_then(|s| s.alternate_id.as_deref()),
        Some("local_json")
    );
    assert_eq!(
        primary_hits.load(Ordering::SeqCst),
        hits_after_first,
        "learned alternate must bypass primary"
    );
    assert_eq!(alt_hits.load(Ordering::SeqCst), 2);

    let _ = std::fs::remove_file(&db_path);
}

#[tokio::test]
async fn all_alternates_failing_returns_primary_error() {
    let base = spawn_router(|path| match path {
        "/blocked" => (
            403,
            "text/html; charset=utf-8",
            "<html><body>Access Denied</body></html>".into(),
        ),
        "/blocked.json" => (500, "application/json", r#"{"error":"down"}"#.into()),
        _ => (404, "text/plain", "not found".into()),
    })
    .await;

    let pb = PlaybookSpec {
        contract_version: 1,
        id: "local-fail".into(),
        domain_pattern: "127.0.0.1".into(),
        preferred_tier: None,
        wait_selector: None,
        headers: BTreeMap::new(),
        extract_selectors: BTreeMap::new(),
        alternates: vec![AlternateRule {
            id: "broken_json".into(),
            rewrite: "{url}.json".into(),
            format: AlternateFormat::Json,
            when: AlternateTrigger::BlockedOrTimeout,
        }],
        consent_selectors: Vec::new(),
        expand_selectors: Vec::new(),
        scroll: None,
        auth: None,
    };
    let fetcher = Fetcher::new(local_http_client(), FetchOptions::default())
        .with_playbooks(PlaybookIndex::build(vec![pb]).unwrap());

    let err = fetcher
        .fetch(HttpRequest::get(format!("{base}/blocked")), FetchTier::Auto)
        .await
        .expect_err("must return primary error when all alternates fail");
    assert_eq!(err.kind, FetchErrorKind::Blocked);
}

#[tokio::test]
async fn amphtml_discovery_serves_first_party_amp_page_when_primary_blocked() {
    let base = spawn_router(|path| match path {
        "/story" => (
            403,
            "text/html; charset=utf-8",
            r#"<!doctype html><html><head><link rel="amphtml" href="/amp/story"></head><body><h1>Access Denied</h1></body></html>"#.into(),
        ),
        "/amp/story" => (
            200,
            "text/html; charset=utf-8",
            format!(
                "<!doctype html><html><head><title>AMP Story</title></head><body><article><h1>AMP Story</h1><p>{}</p></article></body></html>",
                "This is the full first-party AMP article body served cleanly. ".repeat(10)
            ),
        ),
        _ => (404, "text/plain", "not found".into()),
    })
    .await;

    let fetcher = Fetcher::new(local_http_client(), FetchOptions::default());
    let resp = fetcher
        .fetch(HttpRequest::get(format!("{base}/story")), FetchTier::Auto)
        .await
        .expect("amphtml alternate should succeed");

    let source = resp.source.as_ref().expect("source metadata");
    assert_eq!(source.via, "alternate");
    assert_eq!(source.alternate_id.as_deref(), Some("amphtml"));
    assert_eq!(source.url, format!("{base}/amp/story"));
    let (text, _) = resp.text();
    assert!(text.contains("full first-party AMP article body"));
}

struct CountingBrowser {
    calls: Arc<AtomicUsize>,
    body: String,
}

impl BrowserBackend for CountingBrowser {
    fn fetch<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
        let calls = Arc::clone(&self.calls);
        let body = self.body.clone();
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(FetchResponse::new(
                200,
                url,
                vec![("content-type".into(), "text/html; charset=utf-8".into())],
                body.into_bytes(),
                FetchTier::Browser,
            ))
        })
    }
}

fn reddit_like_playbook() -> PlaybookIndex {
    let pb = PlaybookSpec {
        contract_version: 1,
        id: "local-reddit-ladder".into(),
        domain_pattern: "127.0.0.1".into(),
        preferred_tier: None,
        wait_selector: None,
        headers: BTreeMap::new(),
        extract_selectors: BTreeMap::new(),
        alternates: vec![
            AlternateRule {
                id: "local_json".into(),
                rewrite: "{url}.json".into(),
                format: AlternateFormat::Json,
                when: AlternateTrigger::BlockedOrTimeout,
            },
            AlternateRule {
                id: "local_rss".into(),
                rewrite: "{url}.rss".into(),
                format: AlternateFormat::Rss,
                when: AlternateTrigger::BlockedOrTimeout,
            },
        ],
        consent_selectors: Vec::new(),
        expand_selectors: Vec::new(),
        scroll: None,
        auth: None,
    };
    PlaybookIndex::build(vec![pb]).expect("playbook index")
}

#[tokio::test]
async fn blocked_http_uses_playbook_alternate_before_browser_escalation() {
    let browser_calls = Arc::new(AtomicUsize::new(0));
    let base = spawn_router(|path| match path {
        "/r/rust" => (
            403,
            "text/html; charset=utf-8",
            "<html><body><h1>Access Denied</h1><p>Blocked by WAF</p></body></html>".into(),
        ),
        "/r/rust.json" => (
            200,
            "application/json",
            r#"{"kind":"Listing","data":{"children":[{"data":{"title":"Cold Fast Path","subreddit":"rust","author":"ferris","score":99,"selftext":"Resolved via HTTP playbook alternate without ever launching Obscura or Chrome."}}]}}"#.into(),
        ),
        _ => (404, "text/plain", "not found".into()),
    })
    .await;

    let browser = Arc::new(CountingBrowser {
        calls: Arc::clone(&browser_calls),
        body: "<html><body><main><p>Browser fallback content that should not be needed.</p></main></body></html>".into(),
    });
    let fetcher = Fetcher::new(local_http_client(), FetchOptions::default())
        .with_browser(browser)
        .with_playbooks(reddit_like_playbook());

    let resp = fetcher
        .fetch(HttpRequest::get(format!("{base}/r/rust")), FetchTier::Auto)
        .await
        .expect("playbook alternate should succeed before browser");

    assert_eq!(resp.status, 200);
    assert_eq!(
        browser_calls.load(Ordering::SeqCst),
        0,
        "browser must not be invoked when HTTP playbook alternate succeeds"
    );
    let source = resp.source.as_ref().expect("source metadata");
    assert_eq!(source.via, "alternate");
    assert_eq!(source.alternate_id.as_deref(), Some("local_json"));
    let (text, _) = resp.text();
    assert!(text.contains("Cold Fast Path"));
}

#[tokio::test]
async fn reddit_json_blocked_falls_back_to_rss_alternate_before_browser() {
    let browser_calls = Arc::new(AtomicUsize::new(0));
    let rss_hits = Arc::new(AtomicUsize::new(0));
    let r_hits = Arc::clone(&rss_hits);

    let base = spawn_router(move |path| match path {
        "/r/rust" => (
            403,
            "text/html; charset=utf-8",
            "<html><body><h1>Access Denied</h1></body></html>".into(),
        ),
        "/r/rust.json" => (
            429,
            "application/json",
            r#"{"message":"Too Many Requests"}"#.into(),
        ),
        "/r/rust.rss" => {
            r_hits.fetch_add(1, Ordering::SeqCst);
            (
                200,
                "application/atom+xml; charset=utf-8",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>r/rust</title>
  <entry>
    <title>RSS Fast-Path Recovery</title>
    <content type="html">&lt;p&gt;Atom feed delivers structured subreddit posts reliably under one second when JSON is rate-limited.&lt;/p&gt;</content>
  </entry>
</feed>"#
                    .into(),
            )
        }
        _ => (404, "text/plain", "not found".into()),
    })
    .await;

    let browser = Arc::new(CountingBrowser {
        calls: Arc::clone(&browser_calls),
        body: "<html><body><main><p>Browser fallback</p></main></body></html>".into(),
    });
    let fetcher = Fetcher::new(local_http_client(), FetchOptions::default())
        .with_browser(browser)
        .with_playbooks(reddit_like_playbook());

    let target = format!("{base}/r/rust");
    let resp = fetcher
        .fetch(HttpRequest::get(&target), FetchTier::Auto)
        .await
        .expect("RSS alternate should succeed when JSON is 429");

    assert_eq!(resp.status, 200);
    assert_eq!(browser_calls.load(Ordering::SeqCst), 0);
    let source = resp.source.as_ref().expect("source metadata");
    assert_eq!(source.via, "alternate");
    assert_eq!(source.alternate_id.as_deref(), Some("local_rss"));
    assert_eq!(source.url, format!("{base}/r/rust.rss"));

    let decoded = ContentInput::from(&resp).extract(None).expect("extract");
    let extracted = decoded.extracted.expect("extracted page");
    assert!(extracted.text.contains("RSS Fast-Path Recovery"));
    assert_eq!(rss_hits.load(Ordering::SeqCst), 1);

    // Subsequent hedged daemon fetch must use learned RSS alternate without launching browser.
    let resp2 = fetcher
        .fetch_from_hedged(HttpRequest::get(&target), FetchTier::Http, true)
        .await
        .expect("hedged fetch should use learned RSS alternate");
    assert_eq!(
        resp2
            .source
            .as_ref()
            .and_then(|s| s.alternate_id.as_deref()),
        Some("local_rss")
    );
    assert_eq!(browser_calls.load(Ordering::SeqCst), 0);
    assert_eq!(rss_hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn all_alternates_failing_still_escalates_to_browser() {
    let browser_calls = Arc::new(AtomicUsize::new(0));
    let json_hits = Arc::new(AtomicUsize::new(0));
    let j_hits = Arc::clone(&json_hits);

    let base = spawn_router(move |path| match path {
        "/r/rust" => (
            403,
            "text/html; charset=utf-8",
            "<html><body><h1>Access Denied</h1></body></html>".into(),
        ),
        "/r/rust.json" => {
            j_hits.fetch_add(1, Ordering::SeqCst);
            (
                429,
                "application/json",
                r#"{"error":"rate_limited"}"#.into(),
            )
        }
        "/r/rust.rss" => (500, "text/plain", "upstream error".into()),
        _ => (404, "text/plain", "not found".into()),
    })
    .await;

    let browser = Arc::new(CountingBrowser {
        calls: Arc::clone(&browser_calls),
        body: format!(
            "<html><head><title>Rendered r/rust</title></head><body><main><p>{}</p></main></body></html>",
            "Browser rendered full page body when all HTTP alternates failed. ".repeat(6)
        ),
    });
    let fetcher = Fetcher::new(local_http_client(), FetchOptions::default())
        .with_browser(browser)
        .with_playbooks(reddit_like_playbook());

    let resp = fetcher
        .fetch(HttpRequest::get(format!("{base}/r/rust")), FetchTier::Auto)
        .await
        .expect("browser fallback should succeed when alternates fail");

    assert_eq!(resp.status, 200);
    assert_eq!(resp.tier, FetchTier::Browser);
    assert_eq!(browser_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        json_hits.load(Ordering::SeqCst),
        1,
        "failing alternate should be attempted once before browser escalation"
    );
}
