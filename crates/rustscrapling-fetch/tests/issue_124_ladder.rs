//! Deterministic localhost tests for Issue #124 / PR #151:
//! - Unresponsive browser tier times out within budget and carries over the
//!   usable HTTP result with `degraded: {"reason": "browser_timeout", "tier_tried": "browser"}`.
//! - DNS failure, connection refused, and TLS certificate verification failures
//!   return the HTTP error immediately without starting the browser (`browser_calls == 0`).
//! - TLS handshake failures (TLS alert, handshake EOF/reset) escalate to the
//!   browser tier so real Chrome TLS can succeed.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustscrapling_fetch::{
    BrowserBackend, BrowserFuture, DegradedInfo, FetchErrorKind, FetchOptions, FetchResponse,
    FetchTier, Fetcher,
};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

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

    assert_eq!(err.kind, FetchErrorKind::ConnectionRefused, "err={err:?}");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "connection refused must not escalate to browser"
    );
}

struct SucceedingBrowser {
    calls: Arc<AtomicUsize>,
    body: Vec<u8>,
}

impl BrowserBackend for SucceedingBrowser {
    fn fetch<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
        let calls = Arc::clone(&self.calls);
        let body = self.body.clone();
        let final_url = url.to_owned();
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(FetchResponse {
                status: 200,
                final_url,
                headers: vec![("content-type".into(), "text/html; charset=utf-8".into())],
                body,
                tier: FetchTier::Browser,
                protocol: Some("CDP".into()),
                attempts: Vec::new(),
                source: None,
                actions: Vec::new(),
                clearance: None,
                frames: Vec::new(),
                warnings: Vec::new(),
                degraded: None,
                attempt_metadata: rustscrapling_fetch::AttemptMetadata::default(),
                tier_attempts: Vec::new(),
                fingerprint: None,
            })
        })
    }
}

fn rich_browser_html() -> Vec<u8> {
    format!(
        "<html><body><article><h1>Recovered via Browser</h1><p>{}</p></article></body></html>",
        "Chrome TLS handshake succeeded after HTTP client was rejected. ".repeat(12)
    )
    .into_bytes()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn untrusted_tls_certificate_returns_tls_without_starting_browser() {
    let generated = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![generated.cert.der().clone()],
        rustls::pki_types::PrivatePkcs8KeyDer::from(generated.key_pair.serialize_der()).into(),
    )
    .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            if let Ok(mut tls_stream) = acceptor.accept(stream).await {
                let mut buf = [0u8; 2048];
                let _ = tls_stream.read(&mut buf).await;
                let _ = tls_stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
            }
        }
    });

    let calls = Arc::new(AtomicUsize::new(0));
    let fetcher = Fetcher::new(http_client(), FetchOptions::default()).with_browser(Arc::new(
        SucceedingBrowser {
            calls: Arc::clone(&calls),
            body: rich_browser_html(),
        },
    ));

    let err = fetcher
        .fetch(
            HttpRequest::get(format!("https://localhost:{port}/")),
            FetchTier::Auto,
        )
        .await
        .expect_err("self-signed certificate must fail without escalating to browser");

    assert_eq!(err.kind, FetchErrorKind::TlsHandshake, "err={err:?}");
    assert!(
        err.message.contains("tls certificate verification"),
        "expected cert verification detail in message, got err={err:?}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "TLS certificate verification failure must not launch browser"
    );
    let _ = server.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tls_handshake_alert_escalates_to_browser_and_succeeds() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf).await;
            // TLS 1.2 Alert record (0x15), version 3.3 (0x03, 0x03), length 2,
            // fatal (0x02), handshake_failure (0x28 = 40).
            let _ = stream
                .write_all(&[0x15, 0x03, 0x03, 0x00, 0x02, 0x02, 0x28])
                .await;
            let _ = stream.shutdown().await;
        }
    });

    let calls = Arc::new(AtomicUsize::new(0));
    let expected_body = rich_browser_html();
    let fetcher = Fetcher::new(http_client(), FetchOptions::default()).with_browser(Arc::new(
        SucceedingBrowser {
            calls: Arc::clone(&calls),
            body: expected_body.clone(),
        },
    ));

    let resp = fetcher
        .fetch(
            HttpRequest::get(format!("https://127.0.0.1:{port}/")),
            FetchTier::Auto,
        )
        .await
        .expect("TLS handshake alert must escalate to browser and succeed");

    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "TLS handshake alert must escalate to browser"
    );
    assert_eq!(resp.tier, FetchTier::Browser);
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, expected_body);
    let _ = server.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tls_handshake_eof_escalates_to_browser_and_succeeds() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf).await;
            // Drop/close immediately mid-handshake without sending ServerHello.
            drop(stream);
        }
    });

    let calls = Arc::new(AtomicUsize::new(0));
    let expected_body = rich_browser_html();
    let fetcher = Fetcher::new(http_client(), FetchOptions::default()).with_browser(Arc::new(
        SucceedingBrowser {
            calls: Arc::clone(&calls),
            body: expected_body.clone(),
        },
    ));

    let resp = fetcher
        .fetch(
            HttpRequest::get(format!("https://127.0.0.1:{port}/")),
            FetchTier::Auto,
        )
        .await
        .expect("TLS handshake EOF must escalate to browser and succeed");

    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "TLS handshake EOF must escalate to browser"
    );
    assert_eq!(resp.tier, FetchTier::Browser);
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, expected_body);
    let _ = server.await;
}
