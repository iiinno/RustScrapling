use rustscrapling_fetch::{
    BrowserBackend, BrowserFuture, FetchErrorKind, FetchOptions, FetchResponse, FetchTier, Fetcher,
};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

struct HttpFixture {
    url: String,
    requests: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl HttpFixture {
    fn new(status: u16, content_type: &str, body: &[u8]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/fixture", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&requests);
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let mut response = format!(
            "HTTP/1.1 {status} Fixture\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        response.extend_from_slice(body);
        let worker = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !stopping.load(Ordering::SeqCst) && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        socket
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        socket
                            .set_write_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        let mut request = Vec::new();
                        let mut buffer = [0; 1024];
                        while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                            let size = socket.read(&mut buffer).unwrap();
                            assert!(size > 0, "client closed before sending HTTP headers");
                            request.extend_from_slice(&buffer[..size]);
                            assert!(request.len() <= 16384, "fixture received oversized headers");
                        }
                        count.fetch_add(1, Ordering::SeqCst);
                        socket.write_all(&response).unwrap();
                        return;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("fixture accept failed: {error}"),
                }
            }
        });
        Self {
            url,
            requests,
            stop,
            worker: Some(worker),
        }
    }
}

impl Drop for HttpFixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let joined = worker.join();
            if !thread::panicking() {
                joined.expect("HTTP fixture thread failed");
            }
        }
    }
}

fn client() -> HttpClient {
    HttpClient::new(HttpOptions {
        direct: true,
        retries: 0,
        timeout: Duration::from_secs(3),
        ..Default::default()
    })
    .unwrap()
}

async fn check_content(
    status: u16,
    content_type: &str,
    body: &[u8],
    expected: Option<FetchErrorKind>,
) {
    let fixture = HttpFixture::new(status, content_type, body);
    let fetcher = Fetcher::new(client(), FetchOptions::default());
    let result = fetcher
        .fetch(HttpRequest::get(&fixture.url), FetchTier::Auto)
        .await;
    let learned = fetcher.learned_tier(&fixture.url).await;
    assert_eq!(fixture.requests.load(Ordering::SeqCst), 1);
    match expected {
        None => {
            let response = result.expect("usable content must be a fetch success");
            assert!(response.success(), "usable content was not accepted");
            assert_eq!(learned, Some(FetchTier::Http));
        }
        Some(kind) => {
            let error = result.expect_err("unusable content was returned as fetch success");
            assert_eq!(error.kind, kind, "{error:?}");
            assert_eq!(learned, None, "unusable content poisoned the learned tier");
        }
    }
}

fn article() -> Vec<u8> {
    let prose = "This article explains how a crawler resolves links. ".repeat(20);
    format!("<html><body><article><p>{prose}</p></article></body></html>").into_bytes()
}

struct Browser {
    calls: Arc<AtomicUsize>,
}

impl BrowserBackend for Browser {
    fn fetch<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(FetchResponse {
                status: 200,
                final_url: url.into(),
                headers: vec![("Content-Type".into(), "text/html; charset=utf-8".into())],
                body: article(),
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

#[tokio::test]
async fn short_plain_content_is_success_and_learned() {
    check_content(200, "text/plain; charset=utf-8", b"OK", None).await;
}

#[tokio::test]
async fn short_html_content_is_success_and_learned() {
    check_content(
        200,
        "text/html; charset=utf-8",
        b"<html><body><p>OK</p></body></html>",
        None,
    )
    .await;
}

#[tokio::test]
async fn unicode_plain_content_is_success_and_learned() {
    check_content(
        200,
        "text/plain; charset=utf-8",
        "研究結果🦀。".as_bytes(),
        None,
    )
    .await;
}

#[tokio::test]
async fn empty_body_is_not_success_or_learned() {
    check_content(
        200,
        "text/plain; charset=utf-8",
        b"",
        Some(FetchErrorKind::Empty),
    )
    .await;
}

#[tokio::test]
async fn unicode_whitespace_is_not_success_or_learned() {
    check_content(
        200,
        "text/plain; charset=utf-8",
        " \t\n\u{3000}\u{a0}".as_bytes(),
        Some(FetchErrorKind::Empty),
    )
    .await;
}

#[tokio::test]
async fn no_content_status_is_accepted_as_bodyless_success() {
    check_content(204, "text/plain; charset=utf-8", b"", None).await;
}

#[tokio::test]
async fn javascript_shell_is_not_success_or_learned() {
    check_content(
        200,
        "text/html; charset=utf-8",
        b"<!doctype html><html><body><div id='app'></div><script src='/app.js'></script></body></html>",
        Some(FetchErrorKind::NeedsRendering),
    )
    .await;
}

#[tokio::test]
async fn metadata_only_is_not_success_or_learned() {
    check_content(
        200,
        "text/html; charset=utf-8",
        b"<!doctype html><html><head><title>Only metadata</title></head><body></body></html>",
        Some(FetchErrorKind::Empty),
    )
    .await;
}

#[tokio::test]
async fn invalid_declared_utf8_html_is_not_success_or_learned() {
    check_content(
        200,
        "text/html; charset=utf-8",
        b"<!doctype html><html><body><p>\x93\xfa\x96\x7b\x8c\xea</p></body></html>",
        Some(FetchErrorKind::DecodeFailed),
    )
    .await;
}

#[tokio::test]
async fn declared_shift_jis_is_decoded_strictly() {
    let (bytes, _, _) = encoding_rs::SHIFT_JIS.encode("研究結果🦀。");
    check_content(200, "text/plain; charset=Shift_JIS", &bytes, None).await;
}

#[tokio::test]
async fn html_meta_shift_jis_is_decoded_strictly() {
    let page = "<html><head><meta charset='Shift_JIS'></head><body><p>研究結果。</p></body></html>";
    let (bytes, _, _) = encoding_rs::SHIFT_JIS.encode(page);
    check_content(200, "text/html", &bytes, None).await;
}

#[tokio::test]
async fn unsupported_declared_charset_is_typed() {
    check_content(
        200,
        "text/plain; charset=x-unknown",
        b"content",
        Some(FetchErrorKind::DecodeFailed),
    )
    .await;
}

#[tokio::test]
async fn declared_utf8_html_with_shift_jis_bytes_is_typed() {
    let (bytes, _, _) = encoding_rs::SHIFT_JIS.encode("<html><body>研究結果</body></html>");
    check_content(
        200,
        "text/html; charset=utf-8",
        &bytes,
        Some(FetchErrorKind::DecodeFailed),
    )
    .await;
}

/// Upstream `ResponseFactory._extract_encoding` only reads the header charset
/// and `Selector.body` keeps a non-document body as raw bytes, so a download
/// without a declared charset is a successful acquisition whatever its bytes
/// are. Binary bodies in particular must not become `decode_failed`.
#[tokio::test]
async fn pdf_body_without_charset_is_success_and_learned() {
    let mut body = b"%PDF-1.4\n%\x93\x8c\x8b\x9e\n1 0 obj\n<< /Type /Catalog >>\nendobj\n".to_vec();
    body.push(0x00);
    body.extend_from_slice(&[0xff, 0xd8, 0xff, 0xe0]);
    check_content(200, "application/pdf", &body, None).await;
}

#[tokio::test]
async fn cp1252_csv_without_charset_is_success_and_learned() {
    check_content(200, "text/csv", b"name,city\nJos\xe9,M\xfcnchen\n", None).await;
}

#[tokio::test]
async fn plain_text_without_charset_is_success_and_learned() {
    check_content(200, "text/plain", b"R\xe9sum\xe9\n", None).await;
}

/// The strict rule still applies to a document: a page whose bytes do not
/// match its charset (here the UTF-8 default) is not a usable page.
#[tokio::test]
async fn html_without_declaration_and_cp1252_bytes_is_typed() {
    check_content(
        200,
        "text/html",
        b"<html><body><p>caf\xe9</p></body></html>",
        Some(FetchErrorKind::DecodeFailed),
    )
    .await;
}

/// An unknown charset label is a `LookupError` while upstream builds the HTML
/// parser, before it reads any body, so it is typed for every content type.
#[tokio::test]
async fn unsupported_charset_on_a_non_document_body_is_typed() {
    check_content(
        200,
        "application/pdf; charset=x-unknown",
        b"%PDF-1.4\n",
        Some(FetchErrorKind::DecodeFailed),
    )
    .await;
}

#[tokio::test]
async fn output_text_keeps_the_upstream_replacement_default() {
    let response = FetchResponse {
        status: 200,
        final_url: "https://example.test/legacy".into(),
        headers: vec![("Content-Type".into(), "text/html; charset=utf-8".into())],
        body: b"<html><body><p>\x93\xfa\x96\x7b\x8c\xea</p></body></html>".to_vec(),
        tier: FetchTier::Http,
        protocol: None,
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
    };
    assert!(!response.success());
    let (text, _) = response.text();
    assert!(text.contains('\u{fffd}'), "text was {text:?}");
}

#[tokio::test]
async fn a_refused_http_page_still_reaches_the_browser_tier() {
    let fixture = HttpFixture::new(403, "text/html; charset=utf-8", b"refused");
    let calls = Arc::new(AtomicUsize::new(0));
    let fetcher = Fetcher::new(client(), FetchOptions::default()).with_browser(Arc::new(Browser {
        calls: Arc::clone(&calls),
    }));
    let response = fetcher
        .fetch(HttpRequest::get(&fixture.url), FetchTier::Auto)
        .await
        .expect("a refusal must not be terminal while a browser remains");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(response.tier, FetchTier::Browser);
    assert!(response.success());
    assert_eq!(fixture.requests.load(Ordering::SeqCst), 1);
}

/// A JavaScript page served over HTTP keeps its navigation text, so it is not
/// empty; it is still too thin to trust while a browser can render it.
const JS_SHELL_WITH_NAV: &[u8] =
    b"<html><body><nav><a href=/>Quotes to Scrape</a> <a href=/login>Login</a></nav>\
<div id=app></div><script>render()</script></body></html>";

struct FailingBrowser {
    calls: Arc<AtomicUsize>,
}

impl BrowserBackend for FailingBrowser {
    fn fetch<'a>(&'a self, _url: &'a str, _headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(rustscrapling_fetch::FetchError::new(
                FetchErrorKind::Browser,
                "Could not initialize CDP browser: Chrome exited before opening a CDP port",
                "check the browser",
            ))
        })
    }
}

#[tokio::test]
async fn a_thin_http_page_is_rendered_by_the_browser() {
    let fixture = HttpFixture::new(200, "text/html; charset=utf-8", JS_SHELL_WITH_NAV);
    let calls = Arc::new(AtomicUsize::new(0));
    let fetcher = Fetcher::new(client(), FetchOptions::default()).with_browser(Arc::new(Browser {
        calls: Arc::clone(&calls),
    }));
    let response = fetcher
        .fetch(HttpRequest::get(&fixture.url), FetchTier::Auto)
        .await
        .expect("the rendered page must be returned");
    assert_eq!(calls.load(Ordering::SeqCst), 1, "the browser was not asked");
    assert_eq!(response.tier, FetchTier::Browser);
    assert_eq!(response.body, article());
}

/// A JavaScript app whose server HTML carries over 200 visible characters of
/// menus and footer while its main region is a spinner (note.com's shape).
fn nav_heavy_shell() -> Vec<u8> {
    let links = "<a href=/tag/x>Trending topic link</a> ".repeat(8);
    format!(
        "<html><head><title>Example app title</title></head><body>\
         <header><nav>{links}</nav></header><main id=main><h1>app</h1>\
         <div class=spinner></div></main><footer><nav>{links}</nav></footer>\
         <script src=/app.js></script></body></html>"
    )
    .into_bytes()
}

#[tokio::test]
async fn menus_and_footers_do_not_make_an_empty_app_page_look_rendered() {
    let body = nav_heavy_shell();
    let fixture = HttpFixture::new(200, "text/html; charset=utf-8", &body);
    let calls = Arc::new(AtomicUsize::new(0));
    let fetcher = Fetcher::new(client(), FetchOptions::default()).with_browser(Arc::new(Browser {
        calls: Arc::clone(&calls),
    }));
    let response = fetcher
        .fetch(HttpRequest::get(&fixture.url), FetchTier::Auto)
        .await
        .expect("the rendered page must be returned");
    assert_eq!(calls.load(Ordering::SeqCst), 1, "the browser was not asked");
    assert_eq!(response.tier, FetchTier::Browser);
}

/// A thin JavaScript page with a small amount of real body text (< 200 chars):
/// HTTP returns a usable (non-empty) thin page, so `auto` tries the browser
/// when available and falls back to the thin HTTP page when no browser works.
const THIN_JS_PAGE: &[u8] = b"<html><body><nav><a href=/>Quotes to Scrape</a></nav>\
<main><p>Quotes to Scrape</p></main><script>render()</script></body></html>";

#[tokio::test]
async fn a_thin_http_page_survives_a_browser_that_cannot_start() {
    let fixture = HttpFixture::new(200, "text/html; charset=utf-8", THIN_JS_PAGE);
    let calls = Arc::new(AtomicUsize::new(0));
    let fetcher =
        Fetcher::new(client(), FetchOptions::default()).with_browser(Arc::new(FailingBrowser {
            calls: Arc::clone(&calls),
        }));
    let response = fetcher
        .fetch(HttpRequest::get(&fixture.url), FetchTier::Auto)
        .await
        .expect("the thin page is still better than an error");
    // Browser only: a headed window is not opened to improve a thin page.
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(response.tier, FetchTier::Http);
    assert_eq!(response.body, THIN_JS_PAGE);
}

#[tokio::test]
async fn a_thin_http_page_without_a_browser_is_returned_as_is() {
    let fixture = HttpFixture::new(200, "text/html; charset=utf-8", THIN_JS_PAGE);
    let fetcher = Fetcher::new(client(), FetchOptions::default());
    let response = fetcher
        .fetch(HttpRequest::get(&fixture.url), FetchTier::Auto)
        .await
        .expect("without a browser the HTTP page is the answer");
    assert_eq!(response.tier, FetchTier::Http);
}

#[tokio::test]
async fn a_browser_that_cannot_start_is_named_in_the_refusal() {
    let fixture = HttpFixture::new(403, "text/html; charset=utf-8", b"refused");
    let calls = Arc::new(AtomicUsize::new(0));
    let fetcher =
        Fetcher::new(client(), FetchOptions::default()).with_browser(Arc::new(FailingBrowser {
            calls: Arc::clone(&calls),
        }));
    let error = fetcher
        .fetch(HttpRequest::get(&fixture.url), FetchTier::Auto)
        .await
        .expect_err("every tier failed");
    // Not a Cloudflare challenge: no headed window after the browser failed.
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    // The first refusal stays the typed answer; the browser's failure is said.
    assert_eq!(error.kind, FetchErrorKind::Blocked, "{error:?}");
    assert!(
        error.message.contains("browser tier failed (")
            && error
                .message
                .contains("Chrome exited before opening a CDP port"),
        "{}",
        error.message
    );
}

#[tokio::test]
async fn an_article_behind_a_large_head_is_not_thin() {
    // A news page ships well over 64 KiB of inline styles and scripts before
    // its first paragraph; its article is still there over plain HTTP.
    let mut page = String::from("<!doctype html><html><head><style>");
    page.push_str(&".rule { color: red; }\n".repeat(4_000));
    page.push_str("</style><script>");
    page.push_str(&"window.__state = {\"key\": \"value\"};\n".repeat(4_000));
    page.push_str("</script></head><body><article>");
    page.push_str(&"<p>Article text that arrives after the heavy head.</p>".repeat(20));
    page.push_str("</article></body></html>");
    assert!(page.len() > 128 * 1024);
    let fixture = HttpFixture::new(200, "text/html; charset=utf-8", page.as_bytes());
    let calls = Arc::new(AtomicUsize::new(0));
    let fetcher = Fetcher::new(client(), FetchOptions::default()).with_browser(Arc::new(Browser {
        calls: Arc::clone(&calls),
    }));
    let response = fetcher
        .fetch(HttpRequest::get(&fixture.url), FetchTier::Auto)
        .await
        .expect("the article arrives over HTTP");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "no browser for a complete page"
    );
    assert_eq!(response.tier, FetchTier::Http);
}

#[tokio::test]
async fn a_short_static_page_does_not_start_a_browser() {
    let fixture = HttpFixture::new(
        200,
        "text/html; charset=utf-8",
        b"<html><body><p>Short static notice.</p></body></html>",
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let fetcher = Fetcher::new(client(), FetchOptions::default()).with_browser(Arc::new(Browser {
        calls: Arc::clone(&calls),
    }));
    let response = fetcher
        .fetch(HttpRequest::get(&fixture.url), FetchTier::Auto)
        .await
        .expect("a short page is still a page");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "rendering cannot add text without scripts"
    );
    assert_eq!(response.tier, FetchTier::Http);
}

fn html_defect(body: &str) -> Option<FetchErrorKind> {
    rustscrapling_fetch::content_defect(
        200,
        &[("content-type".into(), "text/html; charset=utf-8".into())],
        body.as_bytes(),
        FetchTier::Http,
        "https://example.test/r/rust/",
    )
    .map(|error| error.kind)
}

#[test]
fn a_bot_check_served_as_200_is_a_refusal() {
    // Reddit's interstitial: 200, ~160 KiB of scripts and a one-line prompt.
    let mut page = String::from("<!doctype html><html><head><title>Reddit</title><script>");
    page.push_str(&"var telemetry = 1;\n".repeat(8_000));
    page.push_str(
        "</script></head><body><div><h1>Prove your humanity</h1><p>We\u{2019}re committed to \
         safety and security. But not for bots. Complete the challenge below and let us know \
         you\u{2019}re a real person.</p></div><footer>Reddit, Inc. All rights reserved.</footer>\
         </body></html>",
    );
    assert_eq!(html_defect(&page), Some(FetchErrorKind::Blocked));
}

#[test]
fn an_article_about_captchas_is_not_a_bot_check() {
    let mut page = String::from("<html><body><article><h1>Why sites ask: are you a robot?</h1>");
    page.push_str(
        &"<p>CAPTCHA prompts such as prove your humanity are studied here.</p>".repeat(60),
    );
    page.push_str("</article></body></html>");
    assert_eq!(html_defect(&page), None);
}

/// Records whether each call asked for a headed window and fails it.
struct HeadedRecorder {
    headed: Arc<std::sync::Mutex<Vec<bool>>>,
}

impl BrowserBackend for HeadedRecorder {
    fn fetch<'a>(&'a self, _url: &'a str, headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.headed.lock().unwrap().push(headed);
            Err(rustscrapling_fetch::FetchError {
                kind: FetchErrorKind::Blocked,
                message: "still refused".into(),
                hint: String::new(),
                status: Some(403),
                final_url: None,
                attempts: Vec::new(),
                waf_vendor: None,
                retry_after_s: None,
                deadline: None,
            })
        })
    }
}

async fn headed_calls(body: &'static [u8]) -> Vec<bool> {
    let fixture = HttpFixture::new(403, "text/html; charset=utf-8", body);
    let headed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let fetcher =
        Fetcher::new(client(), FetchOptions::default()).with_browser(Arc::new(HeadedRecorder {
            headed: Arc::clone(&headed),
        }));
    let _ = fetcher
        .fetch(HttpRequest::get(&fixture.url), FetchTier::Auto)
        .await
        .expect_err("every tier failed");
    let calls = headed.lock().unwrap().clone();
    calls
}

#[tokio::test]
async fn only_a_cloudflare_challenge_opens_a_headed_window() {
    assert_eq!(
        headed_calls(b"<html><body>refused</body></html>").await,
        [false]
    );
    assert_eq!(
        headed_calls(
            b"<html><head><title>Just a moment...</title></head>\
<body>Cloudflare</body></html>"
        )
        .await,
        [false, true]
    );
}

#[tokio::test]
async fn issue_123_chrome_only_zero_extracted_chars_is_empty() {
    let fixture = HttpFixture::new(200, "text/html; charset=utf-8", JS_SHELL_WITH_NAV);
    let fetcher = Fetcher::new(client(), FetchOptions::default());
    let err = fetcher
        .fetch(HttpRequest::get(&fixture.url), FetchTier::Http)
        .await
        .expect_err("chrome-only HTML with 0 extracted chars must fail as empty");
    assert_eq!(err.kind, FetchErrorKind::Empty);
    assert_eq!(err.status, Some(200));
    assert_eq!(err.final_url.as_deref(), Some(fixture.url.as_str()));
}

#[tokio::test]
async fn issue_123_redirect_to_login_url_is_login_required() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        for _ in 0..4 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req.split_whitespace().nth(1).unwrap_or("/");
            if path == "/trend" {
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{addr}/login?redirect_to=%2Ftrend\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
            } else {
                let body =
                    "<html><body><h1>Log in</h1><p>Please sign in to continue.</p></body></html>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        }
    });
    let fetcher = Fetcher::new(client(), FetchOptions::default());
    let err = fetcher
        .fetch(
            HttpRequest::get(format!("http://{addr}/trend")),
            FetchTier::Auto,
        )
        .await
        .expect_err("redirect to /login must fail as login_required");
    assert_eq!(err.kind, FetchErrorKind::LoginRequired);
    assert_eq!(err.kind.as_str(), "login_required");
    assert_eq!(err.status, Some(200));
    assert_eq!(
        err.final_url.as_deref(),
        Some(format!("http://{addr}/login?redirect_to=%2Ftrend").as_str())
    );
}

#[tokio::test]
async fn issue_123_password_form_only_is_login_required_but_sidebar_article_succeeds() {
    let password_only = b"<html><body><h1>Sign In</h1><form><input type='email' name='u'><input type='password' name='p'><button>Log in</button></form></body></html>";
    let fixture = HttpFixture::new(200, "text/html; charset=utf-8", password_only);
    let fetcher = Fetcher::new(client(), FetchOptions::default());
    let err = fetcher
        .fetch(HttpRequest::get(&fixture.url), FetchTier::Auto)
        .await
        .expect_err("password-only page must fail as login_required");
    assert_eq!(err.kind, FetchErrorKind::LoginRequired);
    assert_eq!(err.status, Some(200));
    assert_eq!(err.final_url.as_deref(), Some(fixture.url.as_str()));

    let article_with_sidebar = b"<html><body><article><h1>Systems Programming in Rust</h1>\
        <p>Ownership and borrowing guarantee memory safety without a garbage collector across concurrent workloads.</p></article>\
        <aside class='sidebar'><form><input type='email'><input type='password'><button>Sign in</button></form></aside></body></html>";
    let ok_fixture = HttpFixture::new(200, "text/html; charset=utf-8", article_with_sidebar);
    let resp = fetcher
        .fetch(HttpRequest::get(&ok_fixture.url), FetchTier::Auto)
        .await
        .expect("normal article with sidebar login form must succeed");
    assert_eq!(resp.status, 200);
}

#[tokio::test]
async fn issue_123_google_unusual_traffic_is_source_refused() {
    let body = b"<html><head><title>Sorry...</title></head><body>\
        <div>Our systems have detected unusual traffic from your computer network. \
        This page checks to see if it's really you sending the requests, and not a robot.</div></body></html>";
    let fixture = HttpFixture::new(200, "text/html; charset=utf-8", body);
    let calls = Arc::new(AtomicUsize::new(0));
    let fetcher = Fetcher::new(client(), FetchOptions::default()).with_browser(Arc::new(Browser {
        calls: Arc::clone(&calls),
    }));
    let err = fetcher
        .fetch(HttpRequest::get(&fixture.url), FetchTier::Auto)
        .await
        .expect_err("Google unusual traffic block must return source_refused");
    assert_eq!(err.kind, FetchErrorKind::Blocked);
    assert_eq!(err.kind.as_str(), "source_refused");
    assert_eq!(err.waf_vendor, Some(rustscrapling_fetch::WafVendor::Google));
    assert_eq!(err.status, Some(200));
    assert_eq!(err.final_url.as_deref(), Some(fixture.url.as_str()));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "non-bypassable Google /sorry/ block must not escalate to browser"
    );
}

struct ThinScriptedBrowser {
    calls: Arc<AtomicUsize>,
}

impl BrowserBackend for ThinScriptedBrowser {
    fn fetch<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(FetchResponse::new(
                200,
                url,
                vec![("Content-Type".into(), "text/html; charset=utf-8".into())],
                b"<html><body><header><h1>Example App</h1></header><main><p>Loading items...</p></main><script>setTimeout(render, 10000);</script></body></html>"
                    .to_vec(),
                FetchTier::Browser,
            )
            .with_protocol("CDP"))
        })
    }
}

#[tokio::test]
async fn a_scripted_browser_page_that_stays_thin_returns_typed_thin_error() {
    let fixture = HttpFixture::new(200, "text/html; charset=utf-8", JS_SHELL_WITH_NAV);
    let calls = Arc::new(AtomicUsize::new(0));
    let fetcher = Fetcher::new(client(), FetchOptions::default()).with_browser(Arc::new(
        ThinScriptedBrowser {
            calls: Arc::clone(&calls),
        },
    ));
    let error = fetcher
        .fetch(HttpRequest::get(&fixture.url), FetchTier::Auto)
        .await
        .expect_err(
            "a scripted page that stays thin after browser render must not be a fake success",
        );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(error.kind, FetchErrorKind::ThinContent);
    assert_eq!(error.kind.as_str(), "thin");
    assert_eq!(
        fetcher.learned_tier(&fixture.url).await,
        None,
        "a thin browser failure must not poison the learned tier"
    );
}

#[test]
fn a_short_static_browser_page_without_scripts_remains_success() {
    let defect = rustscrapling_fetch::content_defect(
        200,
        &[("content-type".into(), "text/html; charset=utf-8".into())],
        b"<html><body><h1>You bypassed the challenge</h1></body></html>",
        FetchTier::Browser,
        "https://example.test/cleared",
    );
    assert!(
        defect.is_none(),
        "static short browser page should remain valid: {defect:?}"
    );
}

#[test]
fn pdf_defect_skips_html_charset_decoding_and_challenge_scan() {
    // Regression for #218: a binary PDF whose raw stream happens to contain
    // HTML challenge text must not be decoded as HTML or scanned by chardetng.
    let mut pdf = b"%PDF-1.7\n%\xFF\xFE\xFD\n".to_vec();
    pdf.extend_from_slice(b"<html>Checking your browser before accessing</html>");
    let defect = rustscrapling_fetch::content_defect(
        200,
        &[("content-type".into(), "application/pdf".into())],
        &pdf,
        FetchTier::Http,
        "https://example.test/doc.pdf",
    );
    assert!(
        defect.is_none(),
        "PDF should skip HTML defect scan: {defect:?}"
    );
    let headers = vec![("content-type".into(), "application/pdf".into())];
    let input = rustscrapling_fetch::ContentInput::new(
        200,
        &headers,
        &pdf,
        FetchTier::Http,
        "https://example.test/doc.pdf",
    );
    assert!(input.warnings().is_empty());
}

#[test]
fn empty_placeholder_mount_with_inline_script_returns_typed_thin_error() {
    // Regression for #220: delayed-JS pages without a literal "Loading..."
    // label leave an empty placeholder container beside a sizable inline script.
    let script_payload = "var items = [".to_owned() + &"\"item\",".repeat(60) + "];";
    let html = format!(
        "<html><body><div class=\"header-box\"><h1>Catalog</h1><p><a href=\"/login\">Login</a></p></div>\
         <script>setTimeout(function(){{{script_payload}}}, 10000);</script>\
         <div id=\"itemsPlaceholder\"></div></body></html>"
    );
    let defect = rustscrapling_fetch::content_defect(
        200,
        &[("content-type".into(), "text/html; charset=utf-8".into())],
        html.as_bytes(),
        FetchTier::Browser,
        "https://example.test/js-delayed",
    )
    .expect("unrendered empty placeholder must fail with thin");
    assert_eq!(defect.kind, FetchErrorKind::ThinContent);
    assert_eq!(defect.kind.as_str(), "thin");
}
