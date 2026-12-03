use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use rustscrapling_fetch::clearance::{CLEARANCE_COOKIE_HEADER, CLEARANCE_UA_HEADER};
use rustscrapling_fetch::{
    BrowserBackend, BrowserFuture, FetchOptions, FetchResponse, FetchTier, Fetcher,
};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::RwLock;

struct MintingMockBrowser {
    calls: Arc<AtomicUsize>,
    token: Arc<RwLock<String>>,
    html_body: String,
}

impl BrowserBackend for MintingMockBrowser {
    fn fetch<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
        let calls = Arc::clone(&self.calls);
        let token = Arc::clone(&self.token);
        let html_body = self.html_body.clone();
        let url = url.to_owned();
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            let current = token.read().await.clone();
            Ok(FetchResponse {
                status: 200,
                final_url: url,
                headers: vec![
                    ("content-type".into(), "text/html; charset=utf-8".into()),
                    (
                        CLEARANCE_COOKIE_HEADER.into(),
                        format!("cf_clearance={current}"),
                    ),
                    (
                        CLEARANCE_UA_HEADER.into(),
                        "Mozilla/5.0 ClearanceMint".into(),
                    ),
                ],
                body: html_body.into_bytes(),
                tier: FetchTier::Browser,
                protocol: Some("CDP".into()),
            })
        })
    }
}

async fn spawn_clearance_gated_server(active_token: Arc<RwLock<String>>, body: String) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let active_token = Arc::clone(&active_token);
            let body = body.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let expected = format!("cf_clearance={}", active_token.read().await);
                let resp = if req.contains(&expected) {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                } else {
                    let challenge = "<html><head><title>Just a moment...</title></head><body>Checking your browser before accessing. cf-ray</body></html>";
                    format!(
                        "HTTP/1.1 403 Forbidden\r\nContent-Type: text/html; charset=utf-8\r\ncf-ray: 12345-NRT\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        challenge.len(),
                        challenge
                    )
                };
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}/article")
}

#[tokio::test]
async fn browser_mints_clearance_then_http_replays_until_rotated() {
    let active_token = Arc::new(RwLock::new("token-v1".to_owned()));
    let article = format!(
        "<html><body><article><h1>Clearance Mint Test</h1><p>{}</p></article></body></html>",
        "High-speed Rust HTTP fetch after one-time browser clearance minting. ".repeat(10)
    );
    let url = spawn_clearance_gated_server(Arc::clone(&active_token), article.clone()).await;

    let browser_calls = Arc::new(AtomicUsize::new(0));
    let browser = Arc::new(MintingMockBrowser {
        calls: Arc::clone(&browser_calls),
        token: Arc::clone(&active_token),
        html_body: article.clone(),
    });

    let http = HttpClient::new(HttpOptions {
        direct: true,
        retries: 0,
        ..HttpOptions::default()
    })
    .unwrap();
    let fetcher = Fetcher::new(http, FetchOptions::default()).with_browser(browser);

    // 1st request: HTTP gets 403 challenge -> escalates to Browser -> mints token-v1.
    let r1 = fetcher
        .fetch(HttpRequest::get(&url), FetchTier::Auto)
        .await
        .expect("1st fetch succeeds via browser");
    assert_eq!(r1.tier, FetchTier::Browser);
    assert_eq!(browser_calls.load(Ordering::SeqCst), 1);
    assert!(
        !r1.headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case(CLEARANCE_COOKIE_HEADER)
                || k.eq_ignore_ascii_case(CLEARANCE_UA_HEADER)),
        "internal clearance handoff headers must be stripped"
    );

    // 2nd & 3rd requests: downgrade automatically to fast Rust HTTP using minted clearance!
    for _ in 0..2 {
        let r = fetcher
            .fetch(HttpRequest::get(&url), FetchTier::Auto)
            .await
            .expect("cached clearance HTTP fetch succeeds");
        assert_eq!(r.tier, FetchTier::Http);
        assert_eq!(r.status, 200);
    }
    assert_eq!(
        browser_calls.load(Ordering::SeqCst),
        1,
        "browser must not be called while clearance is valid"
    );

    // Server rotates clearance token -> stale HTTP gets 403 -> invalidates & re-mints!
    *active_token.write().await = "token-v2".to_owned();
    let r4 = fetcher
        .fetch(HttpRequest::get(&url), FetchTier::Auto)
        .await
        .expect("4th fetch re-mints via browser");
    assert_eq!(r4.tier, FetchTier::Browser);
    assert_eq!(browser_calls.load(Ordering::SeqCst), 2);

    // 5th request: back to fast Rust HTTP with token-v2!
    let r5 = fetcher
        .fetch(HttpRequest::get(&url), FetchTier::Auto)
        .await
        .expect("5th fetch succeeds on HTTP with refreshed token");
    assert_eq!(r5.tier, FetchTier::Http);
    assert_eq!(browser_calls.load(Ordering::SeqCst), 2);
}
