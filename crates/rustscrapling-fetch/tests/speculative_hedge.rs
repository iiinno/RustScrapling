//! Tests for speculative HTTP + Browser hedged requests (#93).

use rustscrapling_fetch::{
    BrowserBackend, BrowserFuture, FetchOptions, FetchResponse, FetchTier, Fetcher,
};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

fn client() -> HttpClient {
    HttpClient::new(HttpOptions {
        direct: true,
        timeout: Duration::from_secs(5),
        ..Default::default()
    })
    .unwrap()
}

fn full_article() -> Vec<u8> {
    format!(
        "<html><body><article><h1>Rendered</h1><p>{}</p></article></body></html>",
        "meaningful rendered article text ".repeat(20)
    )
    .into_bytes()
}

fn thin_js_shell() -> Vec<u8> {
    b"<html><body><div id=\"root\">Loading...</div><script src=\"/app.js\"></script></body></html>"
        .to_vec()
}

fn cloudflare_challenge() -> Vec<u8> {
    b"<html><head><title>Just a moment...</title></head><body><div id=\"cf-wrapper\">Checking your browser before accessing</div></body></html>".to_vec()
}

async fn spawn_http_server<F>(handler: F) -> String
where
    F: Fn(String) -> (u16, Vec<(String, String)>, Vec<u8>, Duration) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let handler = handler.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .to_string();
                let (status, headers, body, delay) = handler(path);
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let reason = match status {
                    200 => "OK",
                    403 => "Forbidden",
                    _ => "Status",
                };
                let mut head = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                for (k, v) in headers {
                    head.push_str(&format!("{k}: {v}\r\n"));
                }
                head.push_str("\r\n");
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&body).await;
            });
        }
    });
    format!("http://{addr}")
}

struct TrackingBrowser {
    delay: Duration,
    body: Vec<u8>,
    started: AtomicUsize,
    completed: AtomicUsize,
    inflight: AtomicUsize,
    peak_inflight: AtomicUsize,
    cloudflare_calls: AtomicUsize,
}

impl TrackingBrowser {
    fn new(delay: Duration, body: Vec<u8>) -> Arc<Self> {
        Arc::new(Self {
            delay,
            body,
            started: AtomicUsize::new(0),
            completed: AtomicUsize::new(0),
            inflight: AtomicUsize::new(0),
            peak_inflight: AtomicUsize::new(0),
            cloudflare_calls: AtomicUsize::new(0),
        })
    }
}

struct InflightGuard<'a>(&'a AtomicUsize);
impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl BrowserBackend for TrackingBrowser {
    fn fetch<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.started.fetch_add(1, Ordering::SeqCst);
            let cur = self.inflight.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak_inflight.fetch_max(cur, Ordering::SeqCst);
            let _guard = InflightGuard(&self.inflight);
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            self.completed.fetch_add(1, Ordering::SeqCst);
            Ok(FetchResponse {
                status: 200,
                final_url: url.to_string(),
                headers: vec![("content-type".into(), "text/html; charset=utf-8".into())],
                body: self.body.clone(),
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

    fn fetch_cloudflare<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.cloudflare_calls.fetch_add(1, Ordering::SeqCst);
            Ok(FetchResponse {
                status: 200,
                final_url: url.to_string(),
                headers: vec![("content-type".into(), "text/html; charset=utf-8".into())],
                body: self.body.clone(),
                tier: FetchTier::Browser,
                protocol: Some("CDP; fallback=chrome; reason=blocked".into()),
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

#[tokio::test]
async fn hedged_request_hides_http_latency_on_thin_host() {
    let base =
        spawn_http_server(|_| (200, vec![], thin_js_shell(), Duration::from_millis(250))).await;
    let browser = TrackingBrowser::new(Duration::from_millis(300), full_article());

    let seq_fetcher = Fetcher::new(
        client(),
        FetchOptions {
            max_speculative_hedges: 0,
            ..Default::default()
        },
    )
    .with_browser(browser.clone());

    let hedged_fetcher =
        Fetcher::new(client(), FetchOptions::default()).with_browser(browser.clone());
    // Seed host history indicating HTTP previously failed / returned thin.
    hedged_fetcher
        .record_outcome(&format!("{base}/seed"), FetchTier::Http, false, 250)
        .await;
    assert!(
        hedged_fetcher
            .should_hedge_browser(&format!("{base}/page"))
            .await
    );

    let t_seq = Instant::now();
    let r_seq = seq_fetcher
        .fetch_from(HttpRequest::get(format!("{base}/seq")), FetchTier::Http)
        .await
        .unwrap();
    let seq_ms = t_seq.elapsed().as_millis();
    assert_eq!(r_seq.tier, FetchTier::Browser);

    let t_hedged = Instant::now();
    let r_hedged = hedged_fetcher
        .fetch_from(HttpRequest::get(format!("{base}/hedged")), FetchTier::Http)
        .await
        .unwrap();
    let hedged_ms = t_hedged.elapsed().as_millis();
    assert_eq!(r_hedged.tier, FetchTier::Browser);

    // Sequential pays ~250ms HTTP + ~300ms Browser = ~550ms.
    // Hedged runs both concurrently and finishes in ~300ms.
    assert!(
        seq_ms >= 500,
        "expected sequential latency >= 500ms, got {seq_ms}ms"
    );
    assert!(
        hedged_ms + 120 < seq_ms,
        "expected hedged ({hedged_ms}ms) to beat sequential ({seq_ms}ms) by >120ms"
    );
}

#[tokio::test]
async fn hedged_request_cancels_in_flight_browser_when_http_succeeds_first() {
    let base =
        spawn_http_server(|_| (200, vec![], full_article(), Duration::from_millis(15))).await;
    let browser = TrackingBrowser::new(Duration::from_millis(1500), full_article());
    let fetcher = Fetcher::new(client(), FetchOptions::default()).with_browser(browser.clone());

    let started = Instant::now();
    let resp = fetcher
        .fetch_from_hedged(
            HttpRequest::get(format!("{base}/fast-http")),
            FetchTier::Http,
            true,
        )
        .await
        .unwrap();
    let elapsed = started.elapsed();

    assert_eq!(resp.tier, FetchTier::Http);
    assert!(
        elapsed < Duration::from_millis(400),
        "expected fast HTTP win without waiting for browser, took {elapsed:?}"
    );
    assert_eq!(
        browser.completed.load(Ordering::SeqCst),
        0,
        "in-flight browser should have been cancelled before completion"
    );
}

#[tokio::test]
async fn hedged_request_cancels_slow_http_when_browser_succeeds_first() {
    let base =
        spawn_http_server(|_| (200, vec![], full_article(), Duration::from_millis(1500))).await;
    let browser = TrackingBrowser::new(Duration::from_millis(50), full_article());
    let fetcher = Fetcher::new(client(), FetchOptions::default()).with_browser(browser.clone());

    let started = Instant::now();
    let resp = fetcher
        .fetch_from_hedged(
            HttpRequest::get(format!("{base}/slow-http")),
            FetchTier::Http,
            true,
        )
        .await
        .unwrap();
    let elapsed = started.elapsed();

    assert_eq!(resp.tier, FetchTier::Browser);
    assert!(
        elapsed < Duration::from_millis(400),
        "expected fast browser win without waiting for slow HTTP, took {elapsed:?}"
    );
}

#[tokio::test]
async fn speculative_hedge_concurrency_cap_bounds_parallel_browser_starts() {
    // HTTP returns fast usable HTML after 120ms; browser takes 200ms.
    // With cap = 2 and 6 concurrent hedged requests, only at most 2 browsers
    // can be started speculatively at the same time; the remaining 4 fall back
    // to sequential HTTP and never start the browser at all!
    let base =
        spawn_http_server(|_| (200, vec![], full_article(), Duration::from_millis(120))).await;
    let browser = TrackingBrowser::new(Duration::from_millis(250), full_article());
    let fetcher = Arc::new(
        Fetcher::new(
            client(),
            FetchOptions {
                max_speculative_hedges: 2,
                ..Default::default()
            },
        )
        .with_browser(browser.clone()),
    );

    let mut handles = Vec::new();
    for i in 0..6 {
        let fetcher = fetcher.clone();
        let url = format!("{base}/item/{i}");
        handles.push(tokio::spawn(async move {
            fetcher
                .fetch_from_hedged(HttpRequest::get(url), FetchTier::Http, true)
                .await
                .unwrap()
        }));
    }
    for h in handles {
        let resp = h.await.unwrap();
        assert_eq!(resp.tier, FetchTier::Http);
    }

    assert!(
        browser.peak_inflight.load(Ordering::SeqCst) <= 2,
        "peak concurrent speculative browsers exceeded cap: {}",
        browser.peak_inflight.load(Ordering::SeqCst)
    );
    assert!(
        browser.started.load(Ordering::SeqCst) <= 2,
        "requests over cap should fall back to sequential HTTP without starting browser, started={}",
        browser.started.load(Ordering::SeqCst)
    );
}

#[tokio::test]
async fn hedged_http_cloudflare_challenge_routes_to_cloudflare_engine() {
    let base = spawn_http_server(|_| {
        (
            403,
            vec![("cf-mitigated".into(), "challenge".into())],
            cloudflare_challenge(),
            Duration::from_millis(20),
        )
    })
    .await;
    let browser = TrackingBrowser::new(Duration::from_millis(1500), full_article());
    let fetcher = Fetcher::new(client(), FetchOptions::default()).with_browser(browser.clone());

    let started = Instant::now();
    let resp = fetcher
        .fetch_from_hedged(
            HttpRequest::get(format!("{base}/cf")),
            FetchTier::Http,
            true,
        )
        .await
        .unwrap();
    let elapsed = started.elapsed();

    assert_eq!(resp.tier, FetchTier::Browser);
    assert_eq!(
        browser.cloudflare_calls.load(Ordering::SeqCst),
        1,
        "Cloudflare challenge must route to fetch_cloudflare (D-041)"
    );
    assert_eq!(
        browser.completed.load(Ordering::SeqCst),
        0,
        "non-Cloudflare speculative browser should be cancelled once HTTP sees CF challenge"
    );
    assert!(elapsed < Duration::from_millis(400));
}

#[tokio::test]
async fn cold_host_never_speculatively_starts_browser() {
    let base =
        spawn_http_server(|_| (200, vec![], full_article(), Duration::from_millis(20))).await;
    let browser = TrackingBrowser::new(Duration::from_millis(50), full_article());
    let fetcher = Fetcher::new(client(), FetchOptions::default()).with_browser(browser.clone());

    let resp = fetcher
        .fetch(HttpRequest::get(format!("{base}/cold")), FetchTier::Auto)
        .await
        .unwrap();
    assert_eq!(resp.tier, FetchTier::Http);
    assert_eq!(browser.started.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn fifty_url_comparison_hedged_vs_sequential_p90() {
    // Deterministic 50-URL workload modeled after run12:
    // - 35 URLs: HTTP returns usable article (15ms)
    // - 15 URLs: HTTP returns thin JS shell after 180ms; browser renders in 200ms
    let base = spawn_http_server(|path| {
        if path.starts_with("/thin/") {
            (200, vec![], thin_js_shell(), Duration::from_millis(180))
        } else {
            (200, vec![], full_article(), Duration::from_millis(15))
        }
    })
    .await;

    let urls: Vec<String> = (0..50)
        .map(|i| {
            if i % 10 < 3 {
                format!("{base}/thin/{i}")
            } else {
                format!("{base}/ok/{i}")
            }
        })
        .collect();

    let run_mode = |max_hedges: usize| {
        let urls = urls.clone();
        let base = base.clone();
        async move {
            let browser = TrackingBrowser::new(Duration::from_millis(200), full_article());
            let fetcher = Fetcher::new(
                client(),
                FetchOptions {
                    max_speculative_hedges: max_hedges,
                    ..Default::default()
                },
            )
            .with_browser(browser.clone());
            // Seed mixed host history (both HTTP and Browser observed).
            fetcher
                .record_outcome(&format!("{base}/ok/seed"), FetchTier::Http, true, 15)
                .await;
            fetcher
                .record_outcome(&format!("{base}/thin/seed"), FetchTier::Http, false, 180)
                .await;
            fetcher
                .record_outcome(&format!("{base}/thin/seed"), FetchTier::Browser, true, 200)
                .await;

            let mut latencies = Vec::with_capacity(urls.len());
            let mut successes = 0usize;
            for url in &urls {
                let t0 = Instant::now();
                if let Ok(resp) = fetcher
                    .fetch_from(HttpRequest::get(url.clone()), FetchTier::Http)
                    .await
                {
                    if resp.success() {
                        successes += 1;
                    }
                }
                latencies.push(t0.elapsed().as_millis() as u64);
            }
            latencies.sort_unstable();
            let p50 = latencies[latencies.len() / 2];
            let p90 = latencies[(latencies.len() * 9) / 10];
            (
                successes,
                p50,
                p90,
                browser.peak_inflight.load(Ordering::SeqCst),
            )
        }
    };

    let (seq_ok, seq_p50, seq_p90, _) = run_mode(0).await;
    let (hedged_ok, hedged_p50, hedged_p90, peak_hedges) = run_mode(2).await;

    eprintln!(
        "50-URL local benchmark | sequential: ok={seq_ok}/50 p50={seq_p50}ms p90={seq_p90}ms | hedged(cap=2): ok={hedged_ok}/50 p50={hedged_p50}ms p90={hedged_p90}ms peak_browser={peak_hedges}"
    );

    assert_eq!(seq_ok, 50);
    assert_eq!(hedged_ok, 50);
    assert!(
        hedged_p90 * 100 <= seq_p90 * 65,
        "expected hedged p90 ({hedged_p90}ms) to be <= 65% of sequential p90 ({seq_p90}ms)"
    );
}

struct FailingSlotBrowser {
    active: Arc<AtomicUsize>,
    fail_mode: Arc<std::sync::atomic::AtomicBool>,
    delay: Duration,
}

impl BrowserBackend for FailingSlotBrowser {
    fn fetch<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
        let active = Arc::clone(&self.active);
        let fail_mode = Arc::clone(&self.fail_mode);
        let delay = self.delay;
        let url = url.to_owned();
        Box::pin(async move {
            struct Guard(Arc<AtomicUsize>);
            impl Drop for Guard {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::SeqCst);
                }
            }
            active.fetch_add(1, Ordering::SeqCst);
            let _guard = Guard(active);
            tokio::time::sleep(delay).await;
            if fail_mode.load(Ordering::SeqCst) {
                Err(rustscrapling_fetch::FetchError::new(
                    rustscrapling_fetch::FetchErrorKind::Transport,
                    "simulated browser slot error",
                    "retry",
                ))
            } else {
                Ok(FetchResponse::new(
                    200,
                    url,
                    vec![("content-type".into(), "text/html; charset=utf-8".into())],
                    full_article(),
                    FetchTier::Browser,
                ))
            }
        })
    }
}

#[tokio::test]
async fn hedged_browser_failure_records_both_http_and_browser_attempts() {
    let base = spawn_http_server(|_| {
        (
            200,
            vec![("content-type".into(), "text/html; charset=utf-8".into())],
            b"<html><body><script>render();</script></body></html>".to_vec(),
            Duration::from_millis(5),
        )
    })
    .await;
    let active = Arc::new(AtomicUsize::new(0));
    let browser = Arc::new(FailingSlotBrowser {
        active: Arc::clone(&active),
        fail_mode: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        delay: Duration::from_millis(25),
    });
    let fetcher = Fetcher::new(client(), FetchOptions::default()).with_browser(browser);
    let err = fetcher
        .fetch_from_hedged(
            HttpRequest::get(format!("{base}/app")),
            FetchTier::Http,
            true,
        )
        .await
        .expect_err("both http and browser failed");
    assert_eq!(
        err.kind,
        rustscrapling_fetch::FetchErrorKind::NeedsRendering
    );
    assert!(
        err.attempts
            .iter()
            .any(|a| a.tier == "http" && a.kind == "needs_rendering"),
        "expected http attempt in {:?}",
        err.attempts
    );
    assert!(
        err.attempts
            .iter()
            .any(|a| a.tier == "browser" && a.kind == "transport"),
        "expected browser attempt in {:?}",
        err.attempts
    );
    assert_eq!(active.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn hedged_timeout_cancellation_releases_permit_and_browser_slot() {
    let base = spawn_http_server(|_| {
        (
            200,
            vec![("content-type".into(), "text/html; charset=utf-8".into())],
            thin_js_shell(),
            Duration::from_millis(5),
        )
    })
    .await;
    let active = Arc::new(AtomicUsize::new(0));
    let fail_mode = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let browser = Arc::new(FailingSlotBrowser {
        active: Arc::clone(&active),
        fail_mode: Arc::clone(&fail_mode),
        delay: Duration::from_millis(400),
    });
    let options = FetchOptions {
        max_speculative_hedges: 1,
        ..Default::default()
    };
    let fetcher = Fetcher::new(client(), options).with_browser(browser);
    let timed_out = tokio::time::timeout(
        Duration::from_millis(60),
        fetcher.fetch_from_hedged(
            HttpRequest::get(format!("{base}/slow")),
            FetchTier::Http,
            true,
        ),
    )
    .await;
    assert!(
        timed_out.is_err(),
        "first request should be cancelled by stage_timeout"
    );
    assert_eq!(
        active.load(Ordering::SeqCst),
        0,
        "browser slot must be released immediately after timeout drop"
    );
    // Next hedged request with cap=1 must acquire the released permit and succeed.
    let ok = fetcher
        .fetch_from_hedged(
            HttpRequest::get(format!("{base}/next")),
            FetchTier::Http,
            true,
        )
        .await
        .expect("subsequent hedged request should succeed after slot release");
    assert_eq!(ok.tier, FetchTier::Browser);
    assert_eq!(active.load(Ordering::SeqCst), 0);
}
