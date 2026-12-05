use rustscrapling_fetch::{
    effective_text_score, is_cjk_char, useful_text_threshold, BrowserBackend, BrowserFuture,
    FetchErrorKind, FetchOptions, FetchResponse, FetchTier, Fetcher,
};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

struct RouteResponse {
    status: u16,
    content_type: String,
    body: Vec<u8>,
}

impl RouteResponse {
    fn html(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            content_type: "text/html; charset=utf-8".into(),
            body: body.into().into_bytes(),
        }
    }

    fn html_bytes(content_type: &str, body: Vec<u8>) -> Self {
        Self {
            status: 200,
            content_type: content_type.into(),
            body,
        }
    }
}

struct MultiRouteFixture {
    base_url: String,
    hits: Arc<Mutex<HashMap<String, usize>>>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl MultiRouteFixture {
    fn new(routes: HashMap<String, RouteResponse>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let hits: Arc<Mutex<HashMap<String, usize>>> = Arc::new(Mutex::new(HashMap::new()));
        let hits_bg = Arc::clone(&hits);
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);

        let worker = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(15);
            while !stopping.load(Ordering::SeqCst) && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        let _ = socket.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = socket.set_write_timeout(Some(Duration::from_secs(2)));
                        let mut request = Vec::new();
                        let mut buffer = [0u8; 1024];
                        while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                            match socket.read(&mut buffer) {
                                Ok(0) | Err(_) => break,
                                Ok(size) => {
                                    request.extend_from_slice(&buffer[..size]);
                                    if request.len() > 16384 {
                                        break;
                                    }
                                }
                            }
                        }
                        let req_text = String::from_utf8_lossy(&request);
                        let path = req_text
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("/")
                            .to_owned();
                        *hits_bg.lock().unwrap().entry(path.clone()).or_default() += 1;

                        let (status, ct, body) = match routes.get(&path) {
                            Some(resp) => (
                                resp.status,
                                resp.content_type.as_str(),
                                resp.body.as_slice(),
                            ),
                            None => (404, "text/plain; charset=utf-8", b"not found".as_slice()),
                        };
                        let mut wire = format!(
                            "HTTP/1.1 {status} OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        )
                        .into_bytes();
                        wire.extend_from_slice(body);
                        let _ = socket.write_all(&wire);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("fixture accept failed: {error}"),
                }
            }
        });

        Self {
            base_url,
            hits,
            stop,
            worker: Some(worker),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    fn hits_for(&self, path: &str) -> usize {
        *self.hits.lock().unwrap().get(path).unwrap_or(&0)
    }
}

impl Drop for MultiRouteFixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct CountingBrowser {
    calls: Arc<AtomicUsize>,
}

impl CountingBrowser {
    fn new() -> (Arc<Self>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Arc::new(Self {
                calls: Arc::clone(&calls),
            }),
            calls,
        )
    }
}

impl BrowserBackend for CountingBrowser {
    fn fetch<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let prose = "Rendered by browser fallback engine for dynamic page. ".repeat(10);
            Ok(FetchResponse {
                status: 200,
                final_url: url.into(),
                headers: vec![("Content-Type".into(), "text/html; charset=utf-8".into())],
                body: format!("<html><body><article><p>{prose}</p></article></body></html>")
                    .into_bytes(),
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

fn http_client(options: HttpOptions) -> HttpClient {
    HttpClient::new(HttpOptions {
        direct: true,
        retries: 0,
        timeout: Duration::from_secs(3),
        ..options
    })
    .unwrap()
}

fn long_english_article(marker: &str) -> String {
    let prose = format!(
        "{marker} This real destination article explains how client-side redirects are resolved on the HTTP tier. "
    )
    .repeat(6);
    format!("<!doctype html><html><body><article><p>{prose}</p></article></body></html>")
}

#[tokio::test]
async fn meta_refresh_redirect_followed_on_http_tier_with_zero_browser_launches() {
    let mut routes = HashMap::new();
    routes.insert(
        "/start".into(),
        RouteResponse::html(
            r#"<!doctype html><html><head><meta http-equiv="refresh" content="0;url=/step2"></head><body></body></html>"#,
        ),
    );
    routes.insert(
        "/step2".into(),
        RouteResponse::html(
            r#"<!doctype html><html><head><META HTTP-EQUIV="Refresh" CONTENT="2; URL='/real-page'"></head><body><p>Redirecting...</p></body></html>"#,
        ),
    );
    routes.insert(
        "/real-page".into(),
        RouteResponse::html(long_english_article("META_DEST_OK")),
    );

    let fixture = MultiRouteFixture::new(routes);
    let (browser, browser_calls) = CountingBrowser::new();
    let fetcher = Fetcher::new(http_client(HttpOptions::default()), FetchOptions::default())
        .with_browser(browser);

    let resp = fetcher
        .fetch(HttpRequest::get(fixture.url("/start")), FetchTier::Auto)
        .await
        .expect("meta refresh chain should succeed on HTTP tier");

    assert_eq!(resp.tier, FetchTier::Http);
    assert_eq!(resp.final_url, fixture.url("/real-page"));
    assert!(String::from_utf8_lossy(&resp.body).contains("META_DEST_OK"));
    assert_eq!(browser_calls.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.hits_for("/start"), 1);
    assert_eq!(fixture.hits_for("/step2"), 1);
    assert_eq!(fixture.hits_for("/real-page"), 1);
}

#[tokio::test]
async fn trivial_js_location_replace_followed_on_http_tier_with_zero_browser_launches() {
    let mut routes = HashMap::new();
    routes.insert(
        "/js-replace".into(),
        RouteResponse::html(
            r#"<!doctype html><html><head><script>window.location.replace("/js-href");</script></head><body></body></html>"#,
        ),
    );
    routes.insert(
        "/js-href".into(),
        RouteResponse::html(
            r#"<!doctype html><html><head><script>/* jump */ location.href = '/final-js?ok=1';</script></head><body><noscript>Enable JS</noscript></body></html>"#,
        ),
    );
    routes.insert(
        "/final-js?ok=1".into(),
        RouteResponse::html(long_english_article("JS_DEST_OK")),
    );

    let fixture = MultiRouteFixture::new(routes);
    let (browser, browser_calls) = CountingBrowser::new();
    let fetcher = Fetcher::new(http_client(HttpOptions::default()), FetchOptions::default())
        .with_browser(browser);

    let resp = fetcher
        .fetch(
            HttpRequest::get(fixture.url("/js-replace")),
            FetchTier::Auto,
        )
        .await
        .expect("trivial JS redirect should succeed on HTTP tier");

    assert_eq!(resp.tier, FetchTier::Http);
    assert_eq!(resp.final_url, fixture.url("/final-js?ok=1"));
    assert!(String::from_utf8_lossy(&resp.body).contains("JS_DEST_OK"));
    assert_eq!(browser_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn redirect_loop_and_hop_limit_stop_safely_without_browser_launch() {
    let mut routes = HashMap::new();
    routes.insert(
        "/loop-a".into(),
        RouteResponse::html(
            r#"<html><head><meta http-equiv="refresh" content="0;url=/loop-b"></head><body></body></html>"#,
        ),
    );
    routes.insert(
        "/loop-b".into(),
        RouteResponse::html(
            r#"<html><head><script>location.replace("/loop-a");</script></head><body></body></html>"#,
        ),
    );
    routes.insert(
        "/h1".into(),
        RouteResponse::html(
            r#"<html><head><meta http-equiv="refresh" content="0;url=/h2"></head><body></body></html>"#,
        ),
    );
    routes.insert(
        "/h2".into(),
        RouteResponse::html(
            r#"<html><head><meta http-equiv="refresh" content="0;url=/h3"></head><body></body></html>"#,
        ),
    );
    routes.insert(
        "/h3".into(),
        RouteResponse::html(
            r#"<html><head><meta http-equiv="refresh" content="0;url=/h4"></head><body></body></html>"#,
        ),
    );
    routes.insert(
        "/h4".into(),
        RouteResponse::html(
            r#"<html><head><meta http-equiv="refresh" content="0;url=/h5"></head><body></body></html>"#,
        ),
    );
    routes.insert(
        "/h5".into(),
        RouteResponse::html(long_english_article("SHOULD_NOT_REACH")),
    );

    let fixture = MultiRouteFixture::new(routes);
    let (browser, browser_calls) = CountingBrowser::new();
    let fetcher = Fetcher::new(http_client(HttpOptions::default()), FetchOptions::default())
        .with_browser(browser);

    let loop_err = fetcher
        .fetch(HttpRequest::get(fixture.url("/loop-a")), FetchTier::Auto)
        .await
        .expect_err("redirect loop must fail");
    assert_eq!(loop_err.kind, FetchErrorKind::InvalidRequest);
    assert!(loop_err.message.contains("loop"), "{loop_err:?}");
    assert_eq!(browser_calls.load(Ordering::SeqCst), 0);

    let hop_err = fetcher
        .fetch(HttpRequest::get(fixture.url("/h1")), FetchTier::Auto)
        .await
        .expect_err("more than 3 client-side redirects must fail");
    assert_eq!(hop_err.kind, FetchErrorKind::InvalidRequest);
    assert_eq!(fixture.hits_for("/h5"), 0);
    assert_eq!(browser_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn client_redirect_to_internal_ip_is_blocked_by_safe_redirects_and_d042() {
    let mut routes = HashMap::new();
    routes.insert(
        "/meta-to-loopback".into(),
        RouteResponse::html(
            r#"<html><head><meta http-equiv="refresh" content="0;url=/secret"></head><body></body></html>"#,
        ),
    );
    routes.insert(
        "/js-to-metadata".into(),
        RouteResponse::html(
            r#"<html><head><script>window.location = "http://169.254.169.254/latest/meta-data/";</script></head><body></body></html>"#,
        ),
    );
    routes.insert(
        "/secret".into(),
        RouteResponse::html(long_english_article("INTERNAL_SECRET")),
    );

    let fixture = MultiRouteFixture::new(routes);
    let (browser, browser_calls) = CountingBrowser::new();

    // 1. `safe_redirects: true` blocks client-side redirect to 127.0.0.1.
    let safe_fetcher = Fetcher::new(
        http_client(HttpOptions {
            safe_redirects: true,
            ..Default::default()
        }),
        FetchOptions::default(),
    )
    .with_browser(Arc::clone(&browser) as Arc<dyn BrowserBackend>);

    let err = safe_fetcher
        .fetch(
            HttpRequest::get(fixture.url("/meta-to-loopback")),
            FetchTier::Auto,
        )
        .await
        .expect_err("safe_redirects must block client-side redirect to loopback");
    assert_eq!(err.kind, FetchErrorKind::Blocked);
    assert_eq!(fixture.hits_for("/secret"), 0);
    assert_eq!(browser_calls.load(Ordering::SeqCst), 0);

    // 2. D-042 (`block_internal_destinations: true` with allowlisted 127.0.0.1 fixture)
    //    still blocks client-side JS redirect to link-local cloud metadata IP.
    let d042_fetcher = Fetcher::new(
        http_client(HttpOptions {
            block_internal_destinations: true,
            allowed_internal_hosts: vec!["127.0.0.1".into()],
            ..Default::default()
        }),
        FetchOptions::default(),
    )
    .with_browser(browser);

    let err = d042_fetcher
        .fetch(
            HttpRequest::get(fixture.url("/js-to-metadata")),
            FetchTier::Auto,
        )
        .await
        .expect_err("D-042 must block client-side redirect to 169.254.169.254");
    assert_eq!(err.kind, FetchErrorKind::Blocked);
    assert_eq!(browser_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn concise_japanese_article_accepted_on_http_without_false_escalation() {
    // 64-character Japanese notice with an analytics script tag.
    // Under a raw 200-char Latin threshold this would be misclassified as a thin JS shell.
    let jp_notice = "本日のシステムメンテナンスは午前3時から午前5時まで実施されます。作業中は一部サービスをご利用いただけません。ご不便をおかけします。";
    assert!(jp_notice.chars().count() < 100);
    assert!(effective_text_score(jp_notice) >= useful_text_threshold(jp_notice));
    assert!(is_cjk_char('本') && is_cjk_char('あ') && is_cjk_char('ア') && is_cjk_char('한'));
    assert!(!is_cjk_char('A'));

    let jp_html = format!(
        r#"<!doctype html><html lang="ja"><head><title>お知らせ</title><script src="/analytics.js"></script></head><body><main><p>{jp_notice}</p></main></body></html>"#
    );
    let sjis_src = format!(
        r#"<!doctype html><html lang="ja"><head><meta charset="Shift_JIS"><script src="/analytics.js"></script></head><body><main><p>{jp_notice}</p></main></body></html>"#
    );
    let sjis_bytes = encoding_rs::SHIFT_JIS.encode(&sjis_src).0.into_owned();
    // Tiny Japanese loading shell (~18 chars) should still escalate to browser.
    let jp_shell = r#"<!doctype html><html lang="ja"><head><script src="/app.js"></script></head><body><div id="app">読み込み中です。しばらくお待ちください。</div></body></html>"#;

    let mut routes = HashMap::new();
    routes.insert("/jp-notice".into(), RouteResponse::html(jp_html));
    routes.insert(
        "/jp-sjis".into(),
        RouteResponse::html_bytes("text/html", sjis_bytes),
    );
    routes.insert("/jp-shell".into(), RouteResponse::html(jp_shell));

    let fixture = MultiRouteFixture::new(routes);
    let (browser, browser_calls) = CountingBrowser::new();
    let fetcher = Fetcher::new(http_client(HttpOptions::default()), FetchOptions::default())
        .with_browser(browser);

    // Concise UTF-8 Japanese article: accepted on HTTP with 0 browser launches.
    let resp = fetcher
        .fetch(HttpRequest::get(fixture.url("/jp-notice")), FetchTier::Auto)
        .await
        .expect("concise Japanese article should succeed on HTTP tier");
    assert_eq!(resp.tier, FetchTier::Http);
    assert_eq!(browser_calls.load(Ordering::SeqCst), 0);

    // Concise Shift_JIS Japanese article: accepted on HTTP with 0 browser launches.
    let resp_sjis = fetcher
        .fetch(HttpRequest::get(fixture.url("/jp-sjis")), FetchTier::Auto)
        .await
        .expect("concise Shift_JIS Japanese article should succeed on HTTP tier");
    assert_eq!(resp_sjis.tier, FetchTier::Http);
    assert_eq!(browser_calls.load(Ordering::SeqCst), 0);

    // Genuine thin Japanese JS loading stub: still escalates to browser.
    let resp_shell = fetcher
        .fetch(HttpRequest::get(fixture.url("/jp-shell")), FetchTier::Auto)
        .await
        .expect("thin Japanese JS shell should escalate to browser");
    assert_eq!(resp_shell.tier, FetchTier::Browser);
    assert_eq!(browser_calls.load(Ordering::SeqCst), 1);
}
