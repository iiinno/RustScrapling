use rustscrapling_fetch::{
    BrowserBackend, BrowserFuture, BrowserLadder, FetchOptions, FetchResponse, FetchTier, Fetcher,
    HedgeMode,
};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

struct DelayedHttpServer {
    url: String,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl DelayedHttpServer {
    fn new(delay: Duration, status: u16, body: Vec<u8>) -> Self {
        Self::with_headers(delay, status, Vec::new(), body)
    }

    fn with_headers(
        delay: Duration,
        status: u16,
        extra_headers: Vec<(String, String)>,
        body: Vec<u8>,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/page", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let worker = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(15);
            while !stopping.load(Ordering::SeqCst) && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        let body = body.clone();
                        let extra_headers = extra_headers.clone();
                        thread::spawn(move || {
                            let _ = socket.set_read_timeout(Some(Duration::from_secs(2)));
                            let _ = socket.set_write_timeout(Some(Duration::from_secs(2)));
                            let mut buf = [0u8; 1024];
                            let mut req = Vec::new();
                            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                                match socket.read(&mut buf) {
                                    Ok(0) | Err(_) => return,
                                    Ok(n) => req.extend_from_slice(&buf[..n]),
                                }
                            }
                            if !delay.is_zero() {
                                thread::sleep(delay);
                            }
                            let mut head = format!(
                                "HTTP/1.1 {status} OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n",
                                body.len()
                            );
                            for (name, value) in &extra_headers {
                                head.push_str(&format!("{name}: {value}\r\n"));
                            }
                            head.push_str("\r\n");
                            let mut resp = head.into_bytes();
                            resp.extend_from_slice(&body);
                            let _ = socket.write_all(&resp);
                        });
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url,
            stop,
            worker: Some(worker),
        }
    }
}

impl Drop for DelayedHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn client() -> HttpClient {
    HttpClient::new(HttpOptions {
        direct: true,
        retries: 0,
        timeout: Duration::from_secs(5),
        ..Default::default()
    })
    .unwrap()
}

fn article(tag: &str) -> Vec<u8> {
    let prose = format!("Rendered {tag} content with plenty of real prose text. ").repeat(12);
    format!("<html><body><article><p>{prose}</p></article></body></html>").into_bytes()
}

const THIN_JS_SHELL: &[u8] =
    b"<html><body><div id='app'>Loading</div><script>render()</script></body></html>";

const CLOUDFLARE_CHALLENGE: &[u8] =
    b"<html><head><title>Just a moment...</title></head><body>Cloudflare</body></html>";

struct ScriptedBrowser {
    delay: Duration,
    status: u16,
    body: Vec<u8>,
    calls: Arc<AtomicUsize>,
    in_flight: Arc<AtomicUsize>,
    peak_in_flight: Arc<AtomicUsize>,
    cancelled: Arc<AtomicUsize>,
}

impl ScriptedBrowser {
    fn new(delay: Duration, status: u16, body: Vec<u8>) -> Arc<Self> {
        Arc::new(Self {
            delay,
            status,
            body,
            calls: Arc::new(AtomicUsize::new(0)),
            in_flight: Arc::new(AtomicUsize::new(0)),
            peak_in_flight: Arc::new(AtomicUsize::new(0)),
            cancelled: Arc::new(AtomicUsize::new(0)),
        })
    }
}

struct InFlightGuard {
    in_flight: Arc<AtomicUsize>,
    cancelled: Arc<AtomicUsize>,
    completed: bool,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        if !self.completed {
            self.cancelled.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl BrowserBackend for ScriptedBrowser {
    fn fetch<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
        let delay = self.delay;
        let status = self.status;
        let body = self.body.clone();
        let calls = Arc::clone(&self.calls);
        let in_flight = Arc::clone(&self.in_flight);
        let peak = Arc::clone(&self.peak_in_flight);
        let cancelled = Arc::clone(&self.cancelled);
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            let mut guard = InFlightGuard {
                in_flight,
                cancelled,
                completed: false,
            };
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            guard.completed = true;
            Ok(FetchResponse {
                status,
                final_url: url.into(),
                headers: vec![("Content-Type".into(), "text/html; charset=utf-8".into())],
                body,
                tier: FetchTier::Browser,
                protocol: Some("CDP".into()),
                clearance: None,
            })
        })
    }
}

#[tokio::test]
async fn slow_thin_http_overlaps_with_speculative_browser() {
    let server = DelayedHttpServer::new(Duration::from_millis(900), 200, THIN_JS_SHELL.to_vec());
    let browser = ScriptedBrowser::new(Duration::from_millis(500), 200, article("obscura"));
    let fetcher = Fetcher::new(client(), FetchOptions::default()).with_browser(browser.clone());
    let started = Instant::now();
    let response = fetcher
        .fetch(HttpRequest::get(&server.url), FetchTier::Auto)
        .await
        .expect("speculative browser should render the page");
    let elapsed = started.elapsed();
    assert_eq!(response.tier, FetchTier::Browser);
    assert_eq!(browser.calls.load(Ordering::SeqCst), 1);
    assert!(
        elapsed < Duration::from_millis(1250),
        "expected overlapped HTTP+browser under 1250ms, took {elapsed:?}"
    );
}

#[tokio::test]
async fn immediate_hedge_overlaps_from_zero_and_cancels_loser() {
    let server = DelayedHttpServer::new(Duration::from_millis(350), 200, THIN_JS_SHELL.to_vec());
    let browser = ScriptedBrowser::new(Duration::from_millis(250), 200, article("obscura"));
    let fetcher = Fetcher::new(client(), FetchOptions::default()).with_browser(browser.clone());
    let started = Instant::now();
    let response = fetcher
        .fetch_from_with_hedge(
            HttpRequest::get(&server.url),
            FetchTier::Http,
            HedgeMode::Immediate,
        )
        .await
        .expect("browser should win the immediate hedge");
    let elapsed = started.elapsed();
    assert_eq!(response.tier, FetchTier::Browser);
    assert_eq!(browser.calls.load(Ordering::SeqCst), 1);
    assert!(
        elapsed < Duration::from_millis(450),
        "expected immediate hedge to finish in ~250ms, took {elapsed:?}"
    );

    // Conversely, when HTTP returns a full usable page quickly during an
    // immediate hedge, HTTP wins and cancels the slower browser future.
    let fast_http = DelayedHttpServer::new(Duration::from_millis(40), 200, article("http"));
    let slow_browser = ScriptedBrowser::new(Duration::from_millis(600), 200, article("obscura"));
    let fetcher =
        Fetcher::new(client(), FetchOptions::default()).with_browser(slow_browser.clone());
    let started = Instant::now();
    let response = fetcher
        .fetch_from_with_hedge(
            HttpRequest::get(&fast_http.url),
            FetchTier::Http,
            HedgeMode::Immediate,
        )
        .await
        .expect("usable HTTP should win immediately");
    let elapsed = started.elapsed();
    assert_eq!(response.tier, FetchTier::Http);
    assert_eq!(slow_browser.cancelled.load(Ordering::SeqCst), 1);
    assert!(
        elapsed < Duration::from_millis(300),
        "HTTP win should cancel slow browser, took {elapsed:?}"
    );
}

#[tokio::test]
async fn thin_or_challenge_browser_is_never_returned_early_as_fake_success() {
    let http_ok = DelayedHttpServer::new(Duration::from_millis(160), 200, article("http-real"));

    // Case 1: browser finishes first with a thin JS shell; must wait for HTTP.
    let thin_browser =
        ScriptedBrowser::new(Duration::from_millis(20), 200, THIN_JS_SHELL.to_vec());
    let fetcher =
        Fetcher::new(client(), FetchOptions::default()).with_browser(thin_browser.clone());
    let response = fetcher
        .fetch_from_with_hedge(
            HttpRequest::get(&http_ok.url),
            FetchTier::Http,
            HedgeMode::Immediate,
        )
        .await
        .expect("full HTTP article should beat early thin browser");
    assert_eq!(response.tier, FetchTier::Http);
    assert!(String::from_utf8_lossy(&response.body).contains("http-real"));

    // Case 2: browser finishes first with a Cloudflare 403 challenge; must wait for HTTP.
    let cf_browser = ScriptedBrowser::new(
        Duration::from_millis(20),
        403,
        CLOUDFLARE_CHALLENGE.to_vec(),
    );
    let fetcher = Fetcher::new(client(), FetchOptions::default()).with_browser(cf_browser.clone());
    let response = fetcher
        .fetch_from_with_hedge(
            HttpRequest::get(&http_ok.url),
            FetchTier::Http,
            HedgeMode::Immediate,
        )
        .await
        .expect("full HTTP article should beat early browser challenge");
    assert_eq!(response.tier, FetchTier::Http);
    assert!(String::from_utf8_lossy(&response.body).contains("http-real"));
}

#[tokio::test]
async fn hedge_never_launches_chrome_secondary_speculatively_d041() {
    // 1. Primary (Obscura) hits Cloudflare in 20ms while HTTP succeeds in 160ms.
    //    Chrome (secondary) must NEVER be started during the hedge.
    let http_ok = DelayedHttpServer::new(Duration::from_millis(160), 200, article("http"));
    let obscura = ScriptedBrowser::new(
        Duration::from_millis(20),
        403,
        CLOUDFLARE_CHALLENGE.to_vec(),
    );
    let chrome = ScriptedBrowser::new(Duration::from_millis(50), 200, article("chrome"));
    let ladder = BrowserLadder::with_fallback(obscura.clone(), "obscura", chrome.clone(), "chrome");
    let fetcher = Fetcher::new(client(), FetchOptions::default()).with_browser(ladder);
    let response = fetcher
        .fetch_from_with_hedge(
            HttpRequest::get(&http_ok.url),
            FetchTier::Http,
            HedgeMode::Immediate,
        )
        .await
        .expect("HTTP should succeed without starting Chrome");
    assert_eq!(response.tier, FetchTier::Http);
    assert_eq!(
        chrome.calls.load(Ordering::SeqCst),
        0,
        "Chrome must never launch during a speculative hedge (D-041)"
    );

    // 2. HTTP sees a Cloudflare challenge in 20ms while Obscura is slow (700ms).
    //    Obscura is cancelled immediately and Chrome clears the challenge.
    let http_cf = DelayedHttpServer::with_headers(
        Duration::from_millis(20),
        403,
        vec![("cf-mitigated".into(), "challenge".into())],
        CLOUDFLARE_CHALLENGE.to_vec(),
    );
    let slow_obscura = ScriptedBrowser::new(Duration::from_millis(700), 200, article("obscura"));
    let chrome = ScriptedBrowser::new(Duration::from_millis(50), 200, article("chrome"));
    let ladder = BrowserLadder::with_fallback(
        slow_obscura.clone(),
        "obscura",
        chrome.clone(),
        "chrome",
    );
    let fetcher = Fetcher::new(client(), FetchOptions::default()).with_browser(ladder);
    let started = Instant::now();
    let response = fetcher
        .fetch_from_with_hedge(
            HttpRequest::get(&http_cf.url),
            FetchTier::Http,
            HedgeMode::Immediate,
        )
        .await
        .expect("Chrome should clear the Cloudflare challenge");
    let elapsed = started.elapsed();
    assert_eq!(response.tier, FetchTier::Browser);
    assert!(String::from_utf8_lossy(&response.body).contains("chrome"));
    assert_eq!(chrome.calls.load(Ordering::SeqCst), 1);
    assert_eq!(slow_obscura.cancelled.load(Ordering::SeqCst), 1);
    assert!(
        elapsed < Duration::from_millis(450),
        "HTTP CF challenge should cancel slow Obscura and go straight to Chrome, took {elapsed:?}"
    );

    // 3. HTTP returns thin JS shell (100ms) and Obscura hits CF (30ms).
    //    After both settle, Chrome clears Cloudflare once and wins.
    let http_thin =
        DelayedHttpServer::new(Duration::from_millis(100), 200, THIN_JS_SHELL.to_vec());
    let cf_obscura = ScriptedBrowser::new(
        Duration::from_millis(30),
        403,
        CLOUDFLARE_CHALLENGE.to_vec(),
    );
    let chrome = ScriptedBrowser::new(Duration::from_millis(40), 200, article("chrome"));
    let ladder =
        BrowserLadder::with_fallback(cf_obscura.clone(), "obscura", chrome.clone(), "chrome");
    let fetcher = Fetcher::new(client(), FetchOptions::default()).with_browser(ladder);
    let response = fetcher
        .fetch_from_with_hedge(
            HttpRequest::get(&http_thin.url),
            FetchTier::Http,
            HedgeMode::Immediate,
        )
        .await
        .expect("Chrome should clear CF discovered by hedged Obscura");
    assert_eq!(response.tier, FetchTier::Browser);
    assert!(String::from_utf8_lossy(&response.body).contains("chrome"));
    assert_eq!(cf_obscura.calls.load(Ordering::SeqCst), 1);
    assert_eq!(chrome.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn concurrent_hedges_respect_max_concurrent_hedges() {
    let server = DelayedHttpServer::new(Duration::from_millis(260), 200, article("http"));
    let browser = ScriptedBrowser::new(Duration::from_millis(450), 200, article("obscura"));
    let fetcher = Fetcher::new(
        client(),
        FetchOptions {
            hedge_delay: Some(Duration::from_millis(20)),
            max_concurrent_hedges: 1,
            ..Default::default()
        },
    )
    .with_browser(browser.clone());

    let f1 = fetcher.fetch(HttpRequest::get(&server.url), FetchTier::Auto);
    let f2 = fetcher.fetch(HttpRequest::get(&server.url), FetchTier::Auto);
    let f3 = fetcher.fetch(HttpRequest::get(&server.url), FetchTier::Auto);
    let (r1, r2, r3) = tokio::join!(f1, f2, f3);
    assert!(r1.is_ok() && r2.is_ok() && r3.is_ok());
    assert!(
        browser.peak_in_flight.load(Ordering::SeqCst) <= 1,
        "peak hedged browsers was {}, expected <= 1",
        browser.peak_in_flight.load(Ordering::SeqCst)
    );
    assert_eq!(
        browser.calls.load(Ordering::SeqCst),
        1,
        "only the 1 request that acquired the hedge permit should launch Obscura"
    );
}
