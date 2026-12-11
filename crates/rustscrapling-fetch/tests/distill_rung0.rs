//! Integration tests for Auto-API Distiller & Ladder Rung 0 promotion (#287).
//!
//! Covers:
//! 1. Distilling backing JSON APIs across 3 representative SPA architectures
//!    (REST article SPA, GraphQL SPA, catalog JSON SPA) and replaying via pure
//!    HTTP/2 (Rung 0) with zero browser launches.
//! 2. Automatic fallback from Rung 0 to browser tier on 403 auth failure or
//!    schema drift, followed by self-healing re-distillation that restores
//!    Rung 0 on subsequent requests.
//! 3. Zero secret/token leakage into persisted playbooks or failure logs.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rustscrapling_fetch::{
    distill_from_exchanges, BrowserBackend, BrowserFuture, CapturedExchange, DistillOptions,
    DistillStore, FetchOptions, FetchResponse, FetchTier, Fetcher,
};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct CountingBrowser {
    calls: Arc<AtomicUsize>,
    html: String,
}

impl BrowserBackend for CountingBrowser {
    fn fetch<'a>(&'a self, url: &'a str, _stealth: bool) -> BrowserFuture<'a> {
        let calls = Arc::clone(&self.calls);
        let html = self.html.clone();
        let url = url.to_owned();
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            let mut resp = FetchResponse::new(
                200,
                url,
                vec![("content-type".into(), "text/html; charset=utf-8".into())],
                html.into_bytes(),
                FetchTier::Browser,
            );
            resp.protocol = Some("CDP".into());
            Ok(resp)
        })
    }
}

async fn spawn_mock_api_server<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
where
    F: Fn(&str, &str) -> (u16, &'static str, String) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let handler = Arc::new(handler);
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let h = Arc::clone(&handler);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let path = parts.next().unwrap_or("/");
                let (status, content_type, body) = h(method, path);
                let reason = match status {
                    200 => "OK",
                    401 => "Unauthorized",
                    403 => "Forbidden",
                    _ => "Error",
                };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });
    (format!("http://{addr}"), handle)
}

fn temp_store(label: &str) -> (std::path::PathBuf, Arc<DistillStore>) {
    let dir = std::env::temp_dir().join(format!("rscr_distill_it_{label}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    (dir.clone(), Arc::new(DistillStore::new(dir)))
}

#[tokio::test]
async fn distills_and_replays_three_spa_architectures_at_rung0_without_browser() {
    let (base, server) = spawn_mock_api_server(|method, path| match (method, path) {
        // SPA 1: REST article detail API
        ("GET", "/api/v1/posts/101?lang=ja") => (
            200,
            "application/json",
            r#"{"post":{"id":101,"title":"RustScrapling REST SPA","body":"Direct HTTP/2 replay bypasses headless browser rendering completely."}}"#.into(),
        ),
        ("GET", "/api/v1/posts/202?lang=ja") => (
            200,
            "application/json",
            r#"{"post":{"id":202,"title":"Second Article 202","body":"Dynamic path template resolves new article IDs automatically."}}"#.into(),
        ),
        // SPA 2: GraphQL endpoint
        ("POST", "/graphql") => (
            200,
            "application/json",
            r#"{"data":{"feed":[{"title":"GraphQL Distillation","summary":"GraphQL POST payloads are preserved cleanly with secrets stripped."}]}}"#.into(),
        ),
        // SPA 3: Catalog array JSON endpoint
        ("GET", "/catalog/items.json") => (
            200,
            "application/json",
            r#"[{"name":"Edge Sensor X1","description":"Low-latency catalog array endpoint distilled from SPA network traffic."}]"#.into(),
        ),
        // Page shells (thin JS shells that would otherwise require a browser)
        _ => (
            200,
            "text/html",
            "<html><body><div id='app'>Loading...</div></body></html>".into(),
        ),
    })
    .await;

    let (dir, store) = temp_store("three_spas");

    // 1. Distill SPA 1 (REST article)
    let rest_res = distill_from_exchanges(
        &format!("{base}/posts/101"),
        "RustScrapling REST SPA Direct HTTP/2 replay bypasses headless browser rendering completely.",
        &[CapturedExchange {
            url: format!("{base}/api/v1/posts/101?lang=ja&utm_source=feed&token=SECRET_REST_TOKEN"),
            method: "GET".into(),
            status: Some(200),
            resource_type: Some("Fetch".into()),
            mime_type: Some("application/json".into()),
            request_headers: BTreeMap::from([
                ("Accept".into(), "application/json".into()),
                ("Authorization".into(), "Bearer SECRET_JWT_TOKEN_12345".into()),
            ]),
            response_body: Some(
                r#"{"post":{"id":101,"title":"RustScrapling REST SPA","body":"Direct HTTP/2 replay bypasses headless browser rendering completely."}}"#
                    .into(),
            ),
            ..Default::default()
        }],
        &DistillOptions::default(),
    )
    .expect("distill REST SPA");
    store.save(&rest_res.playbook).unwrap();

    // 2. Distill SPA 2 (GraphQL)
    let gql_res = distill_from_exchanges(
        &format!("{base}/feed"),
        "GraphQL Distillation GraphQL POST payloads are preserved cleanly with secrets stripped.",
        &[CapturedExchange {
            url: format!("{base}/graphql"),
            method: "POST".into(),
            status: Some(200),
            resource_type: Some("Fetch".into()),
            mime_type: Some("application/json".into()),
            request_headers: BTreeMap::from([
                ("Content-Type".into(), "application/json".into()),
                ("X-CSRF-Token".into(), "SECRET_CSRF_VALUE".into()),
            ]),
            request_body: Some(
                r#"{"operationName":"FeedQuery","query":"query FeedQuery { feed { title summary } }"}"#
                    .into(),
            ),
            response_body: Some(
                r#"{"data":{"feed":[{"title":"GraphQL Distillation","summary":"GraphQL POST payloads are preserved cleanly with secrets stripped."}]}}"#
                    .into(),
            ),
            ..Default::default()
        }],
        &DistillOptions::default(),
    )
    .expect("distill GraphQL SPA");
    assert!(gql_res.playbook.endpoint.is_graphql);
    store.save(&gql_res.playbook).unwrap();

    // 3. Distill SPA 3 (Catalog JSON array)
    let cat_res = distill_from_exchanges(
        &format!("{base}/catalog"),
        "Edge Sensor X1 Low-latency catalog array endpoint distilled from SPA network traffic.",
        &[CapturedExchange {
            url: format!("{base}/catalog/items.json"),
            method: "GET".into(),
            status: Some(200),
            resource_type: Some("XHR".into()),
            mime_type: Some("application/json".into()),
            response_body: Some(
                r#"[{"name":"Edge Sensor X1","description":"Low-latency catalog array endpoint distilled from SPA network traffic."}]"#
                    .into(),
            ),
            ..Default::default()
        }],
        &DistillOptions::default(),
    )
    .expect("distill Catalog SPA");
    assert!(cat_res.playbook.endpoint.expects_array_root);
    store.save(&cat_res.playbook).unwrap();

    // Verify all 3 SPAs replay purely over HTTP/2 at Rung 0 with ZERO browser invocations.
    let browser_calls = Arc::new(AtomicUsize::new(0));
    let browser = Arc::new(CountingBrowser {
        calls: Arc::clone(&browser_calls),
        html: "<html><body>fallback</body></html>".into(),
    });
    let http = HttpClient::new(HttpOptions {
        timeout: Duration::from_secs(5),
        direct: true,
        ..HttpOptions::default()
    })
    .unwrap();
    let fetcher = Fetcher::new(http, FetchOptions::default())
        .with_browser(browser)
        .with_distill_store(Arc::clone(&store));

    // SPA 1 with a brand-new dynamic ID (/posts/202)
    let r1 = fetcher
        .fetch(
            HttpRequest::get(format!("{base}/posts/202")),
            FetchTier::Auto,
        )
        .await
        .expect("Rung 0 REST replay");
    assert_eq!(
        r1.source.as_ref().map(|s| s.via.as_str()),
        Some("distilled_api")
    );
    let body1 = String::from_utf8_lossy(&r1.body);
    assert!(body1.contains("Second Article 202"));

    // SPA 2 (GraphQL)
    let r2 = fetcher
        .fetch(HttpRequest::get(format!("{base}/feed")), FetchTier::Auto)
        .await
        .expect("Rung 0 GraphQL replay");
    assert_eq!(
        r2.source.as_ref().map(|s| s.via.as_str()),
        Some("distilled_api")
    );
    assert!(String::from_utf8_lossy(&r2.body).contains("GraphQL Distillation"));

    // SPA 3 (Catalog JSON array)
    let r3 = fetcher
        .fetch(HttpRequest::get(format!("{base}/catalog")), FetchTier::Auto)
        .await
        .expect("Rung 0 Catalog replay");
    assert_eq!(
        r3.source.as_ref().map(|s| s.via.as_str()),
        Some("distilled_api")
    );
    assert!(String::from_utf8_lossy(&r3.body).contains("Edge Sensor X1"));

    assert_eq!(
        browser_calls.load(Ordering::SeqCst),
        0,
        "Rung 0 must not invoke browser when distilled playbooks succeed"
    );

    // Ensure no secrets leaked to any persisted file on disk.
    for entry in std::fs::read_dir(&dir).unwrap().flatten() {
        let content = std::fs::read_to_string(entry.path()).unwrap();
        assert!(!content.contains("SECRET_REST_TOKEN"));
        assert!(!content.contains("SECRET_JWT_TOKEN_12345"));
        assert!(!content.contains("SECRET_CSRF_VALUE"));
    }

    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn broken_rung0_falls_back_to_browser_and_self_heals_via_redistillation() {
    let (base, server) = spawn_mock_api_server(|_method, path| match path {
        // Old API now returns 403 Forbidden (auth/endpoint rotated)
        "/api/v1/news" => (403, "application/json", r#"{"error":"forbidden"}"#.into()),
        // New v2 API works cleanly
        "/api/v2/news" => (
            200,
            "application/json",
            r#"{"items":[{"title":"Self Healed Headline","body":"Playbook automatically migrated to API v2 after 403 fallback."}]}"#.into(),
        ),
        // Page URL returns thin JS shell so Auto escalates to Browser
        _ => (
            200,
            "text/html",
            "<html><body><div id='root'></div><script>boot()</script></body></html>".into(),
        ),
    })
    .await;

    let (dir, store) = temp_store("self_heal");

    // Seed stale-to-be v1 playbook
    let v1 = distill_from_exchanges(
        &format!("{base}/news"),
        "Old Headline Content from v1 endpoint",
        &[CapturedExchange {
            url: format!("{base}/api/v1/news"),
            method: "GET".into(),
            status: Some(200),
            resource_type: Some("Fetch".into()),
            mime_type: Some("application/json".into()),
            response_body: Some(
                r#"{"items":[{"title":"Old Headline Content from v1 endpoint"}]}"#.into(),
            ),
            ..Default::default()
        }],
        &DistillOptions::default(),
    )
    .unwrap();
    let pb_id = v1.playbook.id.clone();
    store.save(&v1.playbook).unwrap();

    let browser_calls = Arc::new(AtomicUsize::new(0));
    let browser_html = "<html><body><main><h1>Self Healed Headline</h1><p>Playbook automatically migrated to API v2 after 403 fallback and delivered enough visible text to satisfy the article extractor cleanly.</p></main></body></html>";
    let browser = Arc::new(CountingBrowser {
        calls: Arc::clone(&browser_calls),
        html: browser_html.into(),
    });
    let http = HttpClient::new(HttpOptions {
        timeout: Duration::from_secs(5),
        direct: true,
        ..HttpOptions::default()
    })
    .unwrap();
    let fetcher = Fetcher::new(http, FetchOptions::default())
        .with_browser(browser)
        .with_distill_store(Arc::clone(&store));

    // Request 1: Rung 0 hits 403 -> marks playbook stale -> automatically falls back to browser!
    let fallback_resp = fetcher
        .fetch(HttpRequest::get(format!("{base}/news")), FetchTier::Auto)
        .await
        .expect("should fall back to browser on Rung 0 403");
    assert_eq!(fallback_resp.tier, FetchTier::Browser);
    assert_eq!(browser_calls.load(Ordering::SeqCst), 1);

    let after_fail = store.get(&pb_id).unwrap().unwrap();
    assert!(after_fail.stale, "playbook must be marked stale after 403");
    assert!(after_fail
        .last_failure_reason
        .as_deref()
        .unwrap_or("")
        .contains("403"));

    // Self-heal using the exchanges captured during the fallback browser render.
    let healed = store
        .self_heal_from_exchanges(
            &format!("{base}/news"),
            "Self Healed Headline Playbook automatically migrated to API v2 after 403 fallback.",
            &[CapturedExchange {
                url: format!("{base}/api/v2/news"),
                method: "GET".into(),
                status: Some(200),
                resource_type: Some("Fetch".into()),
                mime_type: Some("application/json".into()),
                response_body: Some(
                    r#"{"items":[{"title":"Self Healed Headline","body":"Playbook automatically migrated to API v2 after 403 fallback."}]}"#
                        .into(),
                ),
                ..Default::default()
            }],
            &DistillOptions::default(),
        )
        .expect("self-heal should re-distill v2 endpoint");
    assert!(!healed.playbook.stale);
    assert_eq!(healed.playbook.id, pb_id);
    assert!(healed
        .playbook
        .endpoint
        .url_template
        .ends_with("/api/v2/news"));

    // Request 2: Rung 0 now succeeds on v2 with zero additional browser calls!
    let healed_resp = fetcher
        .fetch(HttpRequest::get(format!("{base}/news")), FetchTier::Auto)
        .await
        .expect("self-healed Rung 0 should succeed");
    assert_eq!(
        healed_resp.source.as_ref().map(|s| s.via.as_str()),
        Some("distilled_api")
    );
    assert!(String::from_utf8_lossy(&healed_resp.body).contains("Self Healed Headline"));
    assert_eq!(browser_calls.load(Ordering::SeqCst), 1);

    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}
