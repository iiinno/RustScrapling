use rustscrapling_fetch::{
    AimdConfig, FetchErrorKind, FetchOptions, FetchTier, Fetcher, HostRateController, WafVendor,
};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

type MockResponse = (String, Vec<(String, String)>, String);

async fn spawn_sequence_server(responses: Vec<MockResponse>) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);

    tokio::spawn(async move {
        for (status_line, headers, body) in responses {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            hits_bg.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf).await;
            let mut raw = format!("HTTP/1.1 {status_line}\r\n");
            for (k, v) in headers {
                raw.push_str(&format!("{k}: {v}\r\n"));
            }
            raw.push_str(&format!(
                "Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            ));
            let _ = stream.write_all(raw.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });

    (format!("http://{addr}/"), hits)
}

fn usable_article() -> String {
    format!(
        "<html><body><main><p>{}</p></main></body></html>",
        "Rate-limit retry succeeded with usable article content. ".repeat(10)
    )
}

#[tokio::test]
async fn retry_after_short_wait_on_429_succeeds_and_records_attempts() {
    let (url, hits) = spawn_sequence_server(vec![
        (
            "429 Too Many Requests".into(),
            vec![
                ("Content-Type".into(), "text/plain".into()),
                ("Retry-After".into(), "1".into()),
            ],
            "slow down".into(),
        ),
        (
            "200 OK".into(),
            vec![("Content-Type".into(), "text/html; charset=utf-8".into())],
            usable_article(),
        ),
    ])
    .await;

    let client = HttpClient::new(HttpOptions {
        direct: true,
        timeout: Duration::from_secs(5),
        ..Default::default()
    })
    .unwrap();
    let fetcher = Fetcher::new(
        client,
        FetchOptions {
            request_budget: Some(Duration::from_secs(5)),
            ..Default::default()
        },
    );

    let started = Instant::now();
    let resp = fetcher
        .fetch(HttpRequest::get(&url), FetchTier::Auto)
        .await
        .expect("short Retry-After should wait and succeed");
    let elapsed = started.elapsed();

    assert_eq!(resp.status, 200);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert!(
        elapsed >= Duration::from_millis(900),
        "must honor Retry-After: 1s wait, got {elapsed:?}"
    );
    assert_eq!(resp.attempt_metadata.total, 2);
    assert!(
        resp.attempt_metadata.rate_limit_waits >= 1,
        "expected rate_limit_waits >= 1, got {:?}",
        resp.attempt_metadata
    );
    assert!(
        resp.attempt_metadata.rate_limit_wait_ms >= 900,
        "expected rate_limit_wait_ms >= 900, got {:?}",
        resp.attempt_metadata
    );
}

#[tokio::test]
async fn retry_after_http_date_on_503_honors_wait_and_records_attempts() {
    // Past HTTP-date means "retry immediately" (Duration::ZERO), verifying
    // HTTP-date parsing on 503 without adding wall-clock delay.
    let (url, hits) = spawn_sequence_server(vec![
        (
            "503 Service Unavailable".into(),
            vec![
                ("Content-Type".into(), "text/plain".into()),
                ("Retry-After".into(), "Sun, 06 Nov 1994 08:49:37 GMT".into()),
            ],
            "temporarily unavailable".into(),
        ),
        (
            "200 OK".into(),
            vec![("Content-Type".into(), "text/html; charset=utf-8".into())],
            usable_article(),
        ),
    ])
    .await;

    let client = HttpClient::new(HttpOptions {
        direct: true,
        timeout: Duration::from_secs(5),
        ..Default::default()
    })
    .unwrap();
    let fetcher = Fetcher::new(client, FetchOptions::default());

    let resp = fetcher
        .fetch(HttpRequest::get(&url), FetchTier::Auto)
        .await
        .expect("503 with past HTTP-date Retry-After should retry immediately");

    assert_eq!(resp.status, 200);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(resp.attempt_metadata.total, 2);
    assert_eq!(resp.attempt_metadata.rate_limit_waits, 1);
}

#[tokio::test]
async fn retry_after_exceeding_deadline_returns_typed_rate_limited_immediately() {
    let (url, hits) = spawn_sequence_server(vec![(
        "429 Too Many Requests".into(),
        vec![
            ("Content-Type".into(), "text/plain".into()),
            ("Retry-After".into(), "120".into()),
        ],
        "rate limit exceeded".into(),
    )])
    .await;

    let client = HttpClient::new(HttpOptions {
        direct: true,
        timeout: Duration::from_secs(5),
        ..Default::default()
    })
    .unwrap();
    let fetcher = Fetcher::new(
        client,
        FetchOptions {
            request_budget: Some(Duration::from_millis(500)),
            ..Default::default()
        },
    );

    let started = Instant::now();
    let err = fetcher
        .fetch(HttpRequest::get(&url), FetchTier::Auto)
        .await
        .expect_err("Retry-After exceeding budget must fail immediately");
    let elapsed = started.elapsed();

    assert_eq!(err.kind, FetchErrorKind::RateLimited);
    assert_eq!(err.kind.as_str(), "rate_limited");
    assert_eq!(err.status, Some(429));
    assert_eq!(err.retry_after_s, Some(120));
    assert_eq!(err.waf_vendor, None);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(
        elapsed < Duration::from_millis(450),
        "must not sleep past deadline; elapsed={elapsed:?}"
    );
}

#[tokio::test]
async fn waf_429_stays_classified_as_blocked_with_waf_vendor() {
    let (url, hits) = spawn_sequence_server(vec![(
        "429 Too Many Requests".into(),
        vec![
            ("Content-Type".into(), "text/html".into()),
            ("X-DataDome".into(), "protected".into()),
            ("Retry-After".into(), "60".into()),
        ],
        "<html><body>DataDome challenge</body></html>".into(),
    )])
    .await;

    let client = HttpClient::new(HttpOptions {
        direct: true,
        timeout: Duration::from_secs(5),
        ..Default::default()
    })
    .unwrap();
    let fetcher = Fetcher::new(
        client,
        FetchOptions {
            request_budget: Some(Duration::from_millis(500)),
            ..Default::default()
        },
    );

    let started = Instant::now();
    let err = fetcher
        .fetch(HttpRequest::get(&url), FetchTier::Auto)
        .await
        .expect_err("WAF 429 must stay Blocked");
    let elapsed = started.elapsed();

    assert_eq!(err.kind, FetchErrorKind::Blocked);
    assert_eq!(err.status, Some(429));
    assert_eq!(err.waf_vendor, Some(WafVendor::DataDome));
    assert_eq!(err.retry_after_s, None);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(
        elapsed < Duration::from_millis(450),
        "WAF 429 must not sleep on Retry-After; elapsed={elapsed:?}"
    );
}

#[test]
fn aimd_controller_backoff_and_gradual_recovery() {
    let controller = HostRateController::new(AimdConfig {
        max_concurrency: 4,
        min_concurrency: 1,
        base_interval: Duration::from_millis(50),
        initial_backoff_interval: Duration::from_millis(100),
        max_interval: Duration::from_secs(10),
        interval_backoff_factor: 2.0,
        recovery_success_threshold: 3,
        interval_recovery_step: Duration::from_millis(50),
        ..AimdConfig::default()
    });

    let host = "throttle.example.test";
    let start = controller.snapshot(host);
    assert_eq!(start.concurrency_limit, 4);
    assert_eq!(start.interval, Duration::from_millis(50));

    // Multiplicative decrease on concurrency and multiplicative increase on interval
    let wait1 = controller.record_rate_limited(host, None);
    assert_eq!(wait1, Duration::from_millis(100));
    let after1 = controller.snapshot(host);
    assert_eq!(after1.concurrency_limit, 2);
    assert_eq!(after1.interval, Duration::from_millis(100));

    let wait2 = controller.record_rate_limited(host, None);
    assert_eq!(wait2, Duration::from_millis(200));
    let after2 = controller.snapshot(host);
    assert_eq!(after2.concurrency_limit, 1);
    assert_eq!(after2.interval, Duration::from_millis(200));

    // Explicit Retry-After overrides returned wait while still backing off AIMD state
    let wait3 = controller.record_rate_limited(host, Some(Duration::from_secs(5)));
    assert_eq!(wait3, Duration::from_secs(5));
    let after3 = controller.snapshot(host);
    assert_eq!(after3.concurrency_limit, 1);
    assert_eq!(after3.interval, Duration::from_millis(400));

    // Gradual additive recovery after consecutive successes
    controller.record_success(host);
    controller.record_success(host);
    assert_eq!(controller.snapshot(host).concurrency_limit, 1);
    assert_eq!(
        controller.snapshot(host).interval,
        Duration::from_millis(400)
    );

    controller.record_success(host);
    let recovered = controller.snapshot(host);
    assert_eq!(recovered.concurrency_limit, 2);
    assert_eq!(recovered.interval, Duration::from_millis(350));
    assert_eq!(recovered.consecutive_successes, 0);
}
