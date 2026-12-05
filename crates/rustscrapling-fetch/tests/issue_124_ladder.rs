//! Deterministic localhost tests for Issue #124:
//! - Unresponsive browser tier times out within budget and carries over the
//!   usable HTTP result with `degraded: {"reason": "browser_timeout", "tier_tried": "browser"}`.
//! - DNS failure and connection refused return the HTTP error immediately
//!   without starting the browser (`browser_calls == 0`) and preserve `dns`.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustscrapling_fetch::{
    BrowserBackend, BrowserFuture, DegradedInfo, FetchErrorKind, FetchOptions, FetchTier, Fetcher,
};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};

fn http_client() -> HttpClient {
    HttpClient::new(HttpOptions {
        direct: true,
        retries: 0,
        timeout: Duration::from_secs(5),
        connect_timeout: Duration::from_secs(2),
        ..HttpOptions::default()
    })
    .expect("http client")
}

struct HangingBrowser {
    calls: Arc<AtomicUsize>,
}

impl BrowserBackend for HangingBrowser {
    fn fetch<'a>(&'a self, _url: &'a str, _headed: bool) -> BrowserFuture<'a> {
        let calls = Arc::clone(&self.calls);
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_secs(30)).await;
            unreachable!("browser timeout should cancel before 30s")
        })
    }
}

#[tokio::test]
async fn unresponsive_browser_carries_over_http_result_with_degraded_metadata() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let thin_body = b"<html><body><main><p>Short HTTP content</p></main><script>hydrate()</script></body></html>";
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                thin_body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.write_all(thin_body);
        }
    });

    let calls = Arc::new(AtomicUsize::new(0));
    let options = FetchOptions {
        browser_timeout: Some(Duration::from_millis(200)),
        ..FetchOptions::default()
    };
    let fetcher = Fetcher::new(http_client(), options).with_browser(Arc::new(HangingBrowser {
        calls: Arc::clone(&calls),
    }));

    let started = Instant::now();
    let resp = fetcher
        .fetch(HttpRequest::get(format!("http://{addr}/")), FetchTier::Auto)
        .await
        .expect("usable HTTP result must be carried over when browser times out");
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(3),
        "browser timeout did not bound wait: {elapsed:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(resp.tier, FetchTier::Http);
    assert_eq!(resp.body, thin_body);
    assert_eq!(
        resp.degraded,
        Some(DegradedInfo {
            reason: "browser_timeout".into(),
            tier_tried: "browser".into(),
        })
    );
}

#[tokio::test]
async fn dns_failure_returns_dns_without_starting_browser() {
    let calls = Arc::new(AtomicUsize::new(0));
    let fetcher = Fetcher::new(http_client(), FetchOptions::default()).with_browser(Arc::new(
        HangingBrowser {
            calls: Arc::clone(&calls),
        },
    ));

    let err = fetcher
        .fetch(
            HttpRequest::get("http://this-domain-does-not-exist-xyz123.invalid/"),
            FetchTier::Auto,
        )
        .await
        .expect_err("non-existent domain must fail");

    assert_eq!(err.kind, FetchErrorKind::Dns, "err={err:?}");
    assert_eq!(err.kind.as_str(), "dns");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "DNS failure must not escalate to browser"
    );
}

#[tokio::test]
async fn connection_refused_returns_immediately_without_starting_browser() {
    // Bind and immediately drop a loopback listener so the port refuses connections.
    let port = {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.local_addr().expect("addr").port()
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let fetcher = Fetcher::new(http_client(), FetchOptions::default()).with_browser(Arc::new(
        HangingBrowser {
            calls: Arc::clone(&calls),
        },
    ));

    let err = fetcher
        .fetch(
            HttpRequest::get(format!("http://127.0.0.1:{port}/")),
            FetchTier::Auto,
        )
        .await
        .expect_err("closed loopback port must fail");

    assert_eq!(err.kind, FetchErrorKind::Transport, "err={err:?}");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "connection refused must not escalate to browser"
    );
}
