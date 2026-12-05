use rustscrapling_fetch::{
    FetchAttemptKind, FetchErrorKind, FetchOptions, FetchTier, Fetcher, LearningStore,
    WarmupPreference,
};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

static TEST_DB_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_db_path(label: &str) -> std::path::PathBuf {
    let seq = TEST_DB_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "rustscrapling_warmup_{label}_{}_{seq}.db",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    path
}

#[derive(Debug, Clone)]
struct RecordedRequest {
    path: String,
    headers: HashMap<String, String>,
}

fn parse_http_request(raw: &str) -> RecordedRequest {
    let mut lines = raw.lines();
    let request_line = lines.next().unwrap_or_default();
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .to_owned();
    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    RecordedRequest { path, headers }
}

fn article_html(title: &str) -> String {
    let prose = format!(
        "{title}: This deep page article requires a valid session cookie and homepage referer. "
    )
    .repeat(12);
    format!("<html><head><title>{title}</title></head><body><article><p>{prose}</p></article></body></html>")
}

async fn spawn_server<F>(handler: F) -> (String, Arc<Mutex<Vec<RecordedRequest>>>)
where
    F: Fn(&RecordedRequest) -> (String, Vec<(&'static str, String)>, String)
        + Send
        + Sync
        + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));
    let log_bg = Arc::clone(&log);
    let handler = Arc::new(handler);

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let log_req = Arc::clone(&log_bg);
            let handler_req = Arc::clone(&handler);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let raw = String::from_utf8_lossy(&buf[..n]);
                let req = parse_http_request(&raw);
                log_req.lock().unwrap().push(req.clone());
                let (status_line, headers, body) = handler_req(&req);
                let mut resp = format!("HTTP/1.1 {status_line}\r\n");
                for (k, v) in headers {
                    resp.push_str(&format!("{k}: {v}\r\n"));
                }
                resp.push_str(&format!(
                    "Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                ));
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    (format!("http://{addr}"), log)
}

#[tokio::test]
async fn deep_page_403_waf_succeeds_after_homepage_warmup_and_learns_host_preference() {
    let origin_holder: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let origin_for_handler = Arc::clone(&origin_holder);

    let (origin, log) = spawn_server(move |req| {
        let expected_referer = format!("{}/", origin_for_handler.lock().unwrap());
        if req.path == "/" {
            return (
                "200 OK".to_owned(),
                vec![
                    ("Content-Type", "text/html; charset=utf-8".to_owned()),
                    (
                        "Set-Cookie",
                        "waf_session=warm-token-131; Path=/; HttpOnly".to_owned(),
                    ),
                ],
                "<html><body><h1>Homepage</h1></body></html>".to_owned(),
            );
        }
        let has_cookie = req
            .headers
            .get("cookie")
            .is_some_and(|c| c.contains("waf_session=warm-token-131"));
        let has_referer = req
            .headers
            .get("referer")
            .is_some_and(|r| r == &expected_referer);
        if has_cookie && has_referer {
            (
                "200 OK".to_owned(),
                vec![("Content-Type", "text/html; charset=utf-8".to_owned())],
                article_html("Unlocked Deep Page"),
            )
        } else {
            (
                "403 Forbidden".to_owned(),
                vec![
                    ("Content-Type", "text/html; charset=utf-8".to_owned()),
                    ("X-DataDome", "protected".to_owned()),
                ],
                "<html><body>Access denied without session warmup</body></html>".to_owned(),
            )
        }
    })
    .await;
    *origin_holder.lock().unwrap() = origin.clone();

    let db_path = temp_db_path("waf_success");
    let client = HttpClient::new(HttpOptions {
        direct: true,
        ..Default::default()
    })
    .unwrap();
    let fetcher = Fetcher::new(client, FetchOptions::default())
        .with_learning_db(&db_path)
        .unwrap();

    let deep_url = format!("{origin}/articles/deep-page");
    let resp = fetcher
        .fetch(HttpRequest::get(&deep_url), FetchTier::Auto)
        .await
        .expect("deep page should succeed after automatic homepage warmup");

    assert_eq!(resp.status, 200);
    assert_eq!(resp.tier, FetchTier::Http);
    assert!(String::from_utf8_lossy(&resp.body).contains("Unlocked Deep Page"));

    // (b) Warmup attempt is recorded clearly in `attempts`.
    assert_eq!(resp.attempts.len(), 3);
    assert_eq!(resp.attempts[0].kind, FetchAttemptKind::Initial);
    assert_eq!(resp.attempts[0].url, deep_url);
    assert_eq!(resp.attempts[0].status, Some(403));
    assert!(!resp.attempts[0].success);

    assert_eq!(resp.attempts[1].kind, FetchAttemptKind::HomepageWarmup);
    assert_eq!(resp.attempts[1].url, format!("{origin}/"));
    assert_eq!(resp.attempts[1].status, Some(200));
    assert!(resp.attempts[1].success);

    assert_eq!(resp.attempts[2].kind, FetchAttemptKind::WarmupRetry);
    assert_eq!(resp.attempts[2].url, deep_url);
    assert_eq!(resp.attempts[2].status, Some(200));
    assert!(resp.attempts[2].success);

    // Verify wire sequence: initial deep -> `/` warmup -> deep with Referer + Cookie.
    {
        let recorded = log.lock().unwrap();
        assert_eq!(recorded.len(), 3);
        assert_eq!(recorded[0].path, "/articles/deep-page");
        assert_eq!(recorded[1].path, "/");
        assert_eq!(recorded[2].path, "/articles/deep-page");
        assert_eq!(
            recorded[2].headers.get("referer").map(String::as_str),
            Some(format!("{origin}/").as_str())
        );
        assert!(recorded[2]
            .headers
            .get("cookie")
            .is_some_and(|c| c.contains("waf_session=warm-token-131")));
    }

    // (c) Learning store records host warmup preference in memory and SQLite.
    assert_eq!(
        fetcher.warmup_preference(&deep_url).await,
        WarmupPreference::PreferWarmup
    );
    let store = LearningStore::open(&db_path).unwrap();
    let stats = store
        .warmup_stats("127.0.0.1")
        .unwrap()
        .expect("warmup stats should be persisted in SQLite");
    assert_eq!(stats.attempts, 1);
    assert_eq!(stats.successes, 1);
    assert_eq!(stats.failures, 0);
    assert_eq!(
        store.warmup_preference("127.0.0.1").unwrap(),
        WarmupPreference::PreferWarmup
    );

    // A fresh Fetcher loading the same SQLite DB proactively warms up before
    // hitting a second deep page (2 wire requests instead of 3).
    log.lock().unwrap().clear();
    let client2 = HttpClient::new(HttpOptions {
        direct: true,
        ..Default::default()
    })
    .unwrap();
    let fetcher2 = Fetcher::new(client2, FetchOptions::default())
        .with_learning_db(&db_path)
        .unwrap();
    let deep_url_2 = format!("{origin}/articles/second-page");
    let resp2 = fetcher2
        .fetch(HttpRequest::get(&deep_url_2), FetchTier::Auto)
        .await
        .expect("proactive warmup should succeed immediately");
    assert_eq!(resp2.status, 200);
    assert_eq!(resp2.attempts.len(), 2);
    assert_eq!(resp2.attempts[0].kind, FetchAttemptKind::HomepageWarmup);
    assert_eq!(resp2.attempts[1].kind, FetchAttemptKind::WarmupRetry);
    {
        let recorded = log.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].path, "/");
        assert_eq!(recorded[1].path, "/articles/second-page");
    }

    let _ = std::fs::remove_file(&db_path);
}

#[tokio::test]
async fn deep_page_empty_response_triggers_single_homepage_warmup() {
    let origin_holder: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let origin_for_handler = Arc::clone(&origin_holder);

    let (origin, log) = spawn_server(move |req| {
        let expected_referer = format!("{}/", origin_for_handler.lock().unwrap());
        if req.path == "/" {
            return (
                "200 OK".to_owned(),
                vec![
                    ("Content-Type", "text/html; charset=utf-8".to_owned()),
                    ("Set-Cookie", "sid=empty-recovery; Path=/".to_owned()),
                ],
                "<html><body>Home</body></html>".to_owned(),
            );
        }
        let has_cookie = req
            .headers
            .get("cookie")
            .is_some_and(|c| c.contains("sid=empty-recovery"));
        let has_referer = req
            .headers
            .get("referer")
            .is_some_and(|r| r == &expected_referer);
        if has_cookie && has_referer {
            (
                "200 OK".to_owned(),
                vec![("Content-Type", "text/html; charset=utf-8".to_owned())],
                article_html("Recovered From Empty"),
            )
        } else {
            (
                "200 OK".to_owned(),
                vec![("Content-Type", "text/html; charset=utf-8".to_owned())],
                "<html><body></body></html>".to_owned(),
            )
        }
    })
    .await;
    *origin_holder.lock().unwrap() = origin.clone();

    let client = HttpClient::new(HttpOptions {
        direct: true,
        ..Default::default()
    })
    .unwrap();
    let fetcher = Fetcher::new(client, FetchOptions::default());

    let deep_url = format!("{origin}/products/item-42");
    let resp = fetcher
        .fetch(HttpRequest::get(&deep_url), FetchTier::Auto)
        .await
        .expect("empty deep page should recover via homepage warmup");

    assert_eq!(resp.status, 200);
    assert!(String::from_utf8_lossy(&resp.body).contains("Recovered From Empty"));
    assert_eq!(resp.attempts.len(), 3);
    assert_eq!(resp.attempts[0].kind, FetchAttemptKind::Initial);
    assert_eq!(resp.attempts[1].kind, FetchAttemptKind::HomepageWarmup);
    assert_eq!(resp.attempts[2].kind, FetchAttemptKind::WarmupRetry);
    assert_eq!(log.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn failed_warmup_learns_skip_and_never_warms_up_twice() {
    let (origin, log) = spawn_server(|req| {
        if req.path == "/" {
            (
                "200 OK".to_owned(),
                vec![("Content-Type", "text/html; charset=utf-8".to_owned())],
                "<html><body>Home without cookie</body></html>".to_owned(),
            )
        } else {
            (
                "403 Forbidden".to_owned(),
                vec![
                    ("Content-Type", "text/html; charset=utf-8".to_owned()),
                    ("X-DataDome", "protected".to_owned()),
                ],
                "<html><body>Hard blocked</body></html>".to_owned(),
            )
        }
    })
    .await;

    let db_path = temp_db_path("waf_skip");
    let client = HttpClient::new(HttpOptions {
        direct: true,
        ..Default::default()
    })
    .unwrap();
    let fetcher = Fetcher::new(client, FetchOptions::default())
        .with_learning_db(&db_path)
        .unwrap();

    let deep_url = format!("{origin}/secret/page");
    let err1 = fetcher
        .fetch(HttpRequest::get(&deep_url), FetchTier::Auto)
        .await
        .expect_err("hard blocked deep page should fail after single warmup");
    assert_eq!(err1.kind, FetchErrorKind::Blocked);

    // First request tried: deep -> `/` -> deep (at most 1 warmup).
    {
        let recorded = log.lock().unwrap();
        assert_eq!(recorded.len(), 3);
        assert_eq!(recorded.iter().filter(|r| r.path == "/").count(), 1);
    }

    // Learning store records SkipWarmup.
    assert_eq!(
        fetcher.warmup_preference(&deep_url).await,
        WarmupPreference::SkipWarmup
    );
    let store = LearningStore::open(&db_path).unwrap();
    assert_eq!(
        store.warmup_preference("127.0.0.1").unwrap(),
        WarmupPreference::SkipWarmup
    );

    // Second request to the same host skips warmup completely (only 1 request).
    log.lock().unwrap().clear();
    let err2 = fetcher
        .fetch(
            HttpRequest::get(format!("{origin}/secret/page-2")),
            FetchTier::Auto,
        )
        .await
        .expect_err("second request should fail immediately without warmup");
    assert_eq!(err2.kind, FetchErrorKind::Blocked);
    {
        let recorded = log.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].path, "/secret/page-2");
    }

    let _ = std::fs::remove_file(&db_path);
}

#[tokio::test]
async fn root_url_never_triggers_homepage_warmup() {
    let (origin, log) = spawn_server(|_req| {
        (
            "403 Forbidden".to_owned(),
            vec![
                ("Content-Type", "text/html; charset=utf-8".to_owned()),
                ("X-DataDome", "protected".to_owned()),
            ],
            "<html><body>Root blocked</body></html>".to_owned(),
        )
    })
    .await;

    let client = HttpClient::new(HttpOptions {
        direct: true,
        ..Default::default()
    })
    .unwrap();
    let fetcher = Fetcher::new(client, FetchOptions::default());

    let root_url = format!("{origin}/");
    let err = fetcher
        .fetch(HttpRequest::get(&root_url), FetchTier::Auto)
        .await
        .expect_err("blocked root URL should return Blocked without warming up");
    assert_eq!(err.kind, FetchErrorKind::Blocked);

    // Exactly 1 request was sent — zero warmup requests, no infinite loop.
    {
        let recorded = log.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].path, "/");
    }
    assert_eq!(
        fetcher.warmup_preference(&root_url).await,
        WarmupPreference::Unknown
    );
}
