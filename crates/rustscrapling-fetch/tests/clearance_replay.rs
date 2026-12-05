//! D-049: a Cloudflare clearance collected by the browser tier is replayed
//! over HTTP, and dropped when the site stops accepting it.
use rustscrapling_fetch::{
    BrowserBackend, BrowserFuture, Clearance, FetchOptions, FetchResponse, FetchTier, Fetcher,
};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use serde_json::json;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) Chrome/156.0.0.0 Safari/537.36";

fn article() -> Vec<u8> {
    let prose = "A page behind Cloudflare, read once the challenge is passed. ".repeat(20);
    format!("<html><body><article><p>{prose}</p></article></body></html>").into_bytes()
}

/// A Cloudflare-like site: the page for `cf_clearance=token-v{version}` sent
/// with [`AGENT`], the challenge for anything else.
struct Site {
    url: String,
    version: Arc<AtomicUsize>,
    requests: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Site {
    fn new() -> Self {
        Self::serving(article())
    }

    fn serving(page: Vec<u8>) -> Self {
        Self::serving_pages(vec![("/page", page)])
    }

    /// Several pages by path; `url` is the first one's.
    fn serving_pages(pages: Vec<(&str, Vec<u8>)>) -> Self {
        let pages: Vec<(String, Vec<u8>)> = pages
            .into_iter()
            .map(|(path, body)| (path.to_owned(), body))
            .collect();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}{}", listener.local_addr().unwrap(), pages[0].0);
        let version = Arc::new(AtomicUsize::new(1));
        let requests = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (current, count, stopping) = (
            Arc::clone(&version),
            Arc::clone(&requests),
            Arc::clone(&stop),
        );
        let worker = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !stopping.load(Ordering::SeqCst) && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        socket.set_nonblocking(false).unwrap();
                        socket
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        let mut request = Vec::new();
                        let mut buffer = [0; 4096];
                        while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                            let size = socket.read(&mut buffer).unwrap_or(0);
                            if size == 0 {
                                break;
                            }
                            request.extend_from_slice(&buffer[..size]);
                        }
                        count.fetch_add(1, Ordering::SeqCst);
                        let head = String::from_utf8_lossy(&request).to_ascii_lowercase();
                        let token =
                            format!("cf_clearance=token-v{}", current.load(Ordering::SeqCst));
                        let cleared = head.contains(&token)
                            && head
                                .contains(&format!("user-agent: {}", AGENT.to_ascii_lowercase()));
                        let path = head.split_whitespace().nth(1).unwrap_or("/").to_owned();
                        let page = pages
                            .iter()
                            .find(|(at, _)| *at == path)
                            .map_or_else(|| pages[0].1.clone(), |(_, body)| body.clone());
                        let (status, extra, body) = if cleared {
                            ("200 OK", "", page)
                        } else {
                            (
                                "403 Forbidden",
                                "cf-mitigated: challenge\r\n",
                                b"<html><head><title>Just a moment...</title></head><body>cloudflare</body></html>"
                                    .to_vec(),
                            )
                        };
                        let mut response = format!(
                            "HTTP/1.1 {status}\r\n{extra}Content-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        )
                        .into_bytes();
                        response.extend_from_slice(&body);
                        let _ = socket.write_all(&response);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("site accept failed: {error}"),
                }
            }
        });
        Self {
            url,
            version,
            requests,
            stop,
            worker: Some(worker),
        }
    }
}

impl Drop for Site {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Chrome that clears the challenge: the page, and the clearance the site
/// currently issues.
struct Chrome {
    calls: Arc<AtomicUsize>,
    version: Arc<AtomicUsize>,
    rendered: Vec<u8>,
}

impl BrowserBackend for Chrome {
    fn fetch<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let cookie = json!({
                "name": "cf_clearance",
                "value": format!("token-v{}", self.version.load(Ordering::SeqCst)),
                "domain": "127.0.0.1",
                "path": "/",
                "expires": -1.0,
                "secure": false,
            });
            Ok(FetchResponse {
                status: 200,
                final_url: url.into(),
                headers: vec![("Content-Type".into(), "text/html; charset=utf-8".into())],
                body: self.rendered.clone(),
                tier: FetchTier::Browser,
                protocol: Some("CDP".into()),
                attempts: Vec::new(),
                source: None,
                actions: Vec::new(),
                clearance: Clearance::from_cdp_cookies(&[cookie], url, AGENT),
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

fn fetcher(site: &Site, calls: &Arc<AtomicUsize>, http: HttpOptions) -> Fetcher {
    rendering(site, calls, http, article())
}

fn rendering(
    site: &Site,
    calls: &Arc<AtomicUsize>,
    http: HttpOptions,
    rendered: Vec<u8>,
) -> Fetcher {
    Fetcher::new(HttpClient::new(http).unwrap(), FetchOptions::default()).with_browser(Arc::new(
        Chrome {
            calls: Arc::clone(calls),
            version: Arc::clone(&site.version),
            rendered,
        },
    ))
}

#[tokio::test]
async fn a_short_page_is_replayed_when_the_browser_read_no_more() {
    // scrapingcourse.com's cleared page has 55 characters of text and a
    // script; it is the whole page, in Chrome and over HTTP alike.
    let short = b"<html><body><main><h1>Challenge</h1><h2>You bypassed the challenge!</h2></main>\
        <script>console.log(1)</script></body></html>"
        .to_vec();
    let site = Site::serving(short.clone());
    let calls = Arc::new(AtomicUsize::new(0));
    let fetcher = rendering(&site, &calls, HttpOptions::default(), short);
    let get = || fetcher.fetch(HttpRequest::get(site.url.clone()), FetchTier::Auto);
    assert_eq!(get().await.unwrap().tier, FetchTier::Browser);
    assert_eq!(get().await.unwrap().tier, FetchTier::Http);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_page_the_browser_had_to_render_is_still_read_by_the_browser() {
    // Over HTTP the page is an empty application shell; Chrome rendered it.
    let site = Site::serving(shell());
    let calls = Arc::new(AtomicUsize::new(0));
    let fetcher = rendering(&site, &calls, HttpOptions::default(), article());
    let get = || fetcher.fetch(HttpRequest::get(site.url.clone()), FetchTier::Auto);
    for _ in 0..3 {
        assert_eq!(get().await.unwrap().tier, FetchTier::Browser);
    }
    // The first try over HTTP, then one replay per page: the plain HTTP tier,
    // which would only be challenged, is not asked again.
    assert_eq!(site.requests.load(Ordering::SeqCst), 3);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn a_short_page_does_not_vouch_for_another_page_of_the_host() {
    // scrapingcourse.com: the cleared challenge page is 55 characters, and
    // /javascript-rendering is a 49-character shell until rendered. The
    // first page's measure must not let the second through.
    let site = Site::serving_pages(vec![("/challenge", short_page()), ("/app", shell())]);
    let calls = Arc::new(AtomicUsize::new(0));
    let fetcher = rendering(&site, &calls, HttpOptions::default(), short_page());
    let challenge = site.url.clone();
    let app = challenge.replace("/challenge", "/app");
    let get = |url: &str| fetcher.fetch(HttpRequest::get(url.to_owned()), FetchTier::Auto);
    assert_eq!(get(&challenge).await.unwrap().tier, FetchTier::Browser);
    assert_eq!(get(&challenge).await.unwrap().tier, FetchTier::Http);
    assert_eq!(get(&app).await.unwrap().tier, FetchTier::Browser);
    // The clearance still works for the short page.
    assert_eq!(get(&challenge).await.unwrap().tier, FetchTier::Http);
}

fn shell() -> Vec<u8> {
    b"<html><body><div id=app>Loading the application, please wait a moment</div><script src=/app.js></script></body></html>".to_vec()
}

fn short_page() -> Vec<u8> {
    b"<html><body><main><h1>Challenge</h1><h2>You bypassed the challenge!</h2></main>\
        <script>console.log(1)</script></body></html>"
        .to_vec()
}

#[tokio::test]
async fn a_cleared_host_is_read_over_http_until_its_clearance_runs_out() {
    let site = Site::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let fetcher = fetcher(&site, &calls, HttpOptions::default());
    let get = || fetcher.fetch(HttpRequest::get(site.url.clone()), FetchTier::Auto);

    let first = get().await.unwrap();
    assert_eq!(first.tier, FetchTier::Browser);
    assert!(
        first.clearance.is_none(),
        "the clearance stays with the fetcher"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    for _ in 0..2 {
        let replayed = get().await.unwrap();
        assert_eq!(replayed.tier, FetchTier::Http);
        assert_eq!(replayed.status, 200);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1, "no browser while it holds");

    // The site rotates its clearance: the refused replay goes to Chrome,
    // which collects the new one, and HTTP carries on with it.
    site.version.store(2, Ordering::SeqCst);
    assert_eq!(get().await.unwrap().tier, FetchTier::Browser);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(get().await.unwrap().tier, FetchTier::Http);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_callers_own_agent_is_not_replaced_by_the_clearance() {
    let site = Site::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let fetcher = fetcher(&site, &calls, HttpOptions::default());
    fetcher
        .fetch(HttpRequest::get(site.url.clone()), FetchTier::Auto)
        .await
        .unwrap();
    let own = fetcher
        .fetch(
            HttpRequest::get(site.url.clone()).header("User-Agent", "caller/1"),
            FetchTier::Auto,
        )
        .await
        .unwrap();
    assert_eq!(own.tier, FetchTier::Browser);
}

#[tokio::test]
async fn a_public_only_client_never_sends_a_replay_to_an_internal_address() {
    let site = Site::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let guarded = HttpOptions {
        block_internal_destinations: true,
        ..HttpOptions::default()
    };
    let fetcher = fetcher(&site, &calls, guarded);
    for _ in 0..2 {
        let _ = fetcher
            .fetch(HttpRequest::get(site.url.clone()), FetchTier::Auto)
            .await;
    }
    assert_eq!(
        site.requests.load(Ordering::SeqCst),
        0,
        "the guard refuses the replay like any other HTTP request"
    );
}

/// Multi-WAF localhost server that requires specific clearance cookie(s)
/// AND aligned User-Agent + Sec-CH-UA Chrome major version, otherwise returns
/// a vendor-specific refusal (403, 429, 202, or 200 WAF interstitial).
struct MultiWafSite {
    url: String,
    version: Arc<AtomicUsize>,
    requests: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl MultiWafSite {
    fn new(
        required_cookies: Vec<&'static str>,
        refusal_status: &'static str,
        refusal_headers: &'static str,
        refusal_body: &'static [u8],
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/item", listener.local_addr().unwrap());
        let version = Arc::new(AtomicUsize::new(1));
        let requests = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (current, count, stopping) = (
            Arc::clone(&version),
            Arc::clone(&requests),
            Arc::clone(&stop),
        );
        let page = article();
        let worker = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !stopping.load(Ordering::SeqCst) && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        socket.set_nonblocking(false).unwrap();
                        socket
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        let mut request = Vec::new();
                        let mut buffer = [0; 4096];
                        while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                            let size = socket.read(&mut buffer).unwrap_or(0);
                            if size == 0 {
                                break;
                            }
                            request.extend_from_slice(&buffer[..size]);
                        }
                        count.fetch_add(1, Ordering::SeqCst);
                        let head = String::from_utf8_lossy(&request).to_ascii_lowercase();
                        let ver = current.load(Ordering::SeqCst);
                        let cookies_ok = required_cookies
                            .iter()
                            .all(|name| head.contains(&format!("{name}=tok-v{ver}")));
                        let ua_ok = head
                            .contains(&format!("user-agent: {}", AGENT.to_ascii_lowercase()))
                            && head.contains("sec-ch-ua:")
                            && head.contains("\"156\"");
                        let (status, extra, body) = if cookies_ok && ua_ok {
                            ("200 OK", "", page.as_slice())
                        } else {
                            (refusal_status, refusal_headers, refusal_body)
                        };
                        let mut response = format!(
                            "HTTP/1.1 {status}\r\n{extra}Content-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        )
                        .into_bytes();
                        response.extend_from_slice(body);
                        let _ = socket.write_all(&response);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("multi-waf site accept failed: {error}"),
                }
            }
        });
        Self {
            url,
            version,
            requests,
            stop,
            worker: Some(worker),
        }
    }
}

impl Drop for MultiWafSite {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct MultiWafBrowser {
    plain_calls: Arc<AtomicUsize>,
    cloudflare_calls: Arc<AtomicUsize>,
    version: Arc<AtomicUsize>,
    cookie_names: Vec<&'static str>,
}

impl BrowserBackend for MultiWafBrowser {
    fn fetch<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.plain_calls.fetch_add(1, Ordering::SeqCst);
            let ver = self.version.load(Ordering::SeqCst);
            let cookies: Vec<serde_json::Value> = self
                .cookie_names
                .iter()
                .map(|name| {
                    json!({
                        "name": name,
                        "value": format!("tok-v{ver}"),
                        "domain": "127.0.0.1",
                        "path": "/",
                        "expires": -1.0,
                        "secure": false,
                    })
                })
                .collect();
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
                clearance: Clearance::from_cdp_cookies(&cookies, url, AGENT),
                frames: Vec::new(),
                warnings: Vec::new(),
                degraded: None,
                attempt_metadata: rustscrapling_fetch::AttemptMetadata::default(),
                tier_attempts: Vec::new(),
                fingerprint: None,
            })
        })
    }

    fn fetch_cloudflare<'a>(&'a self, url: &'a str, headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.cloudflare_calls.fetch_add(1, Ordering::SeqCst);
            self.fetch(url, headed).await
        })
    }
}

#[tokio::test]
async fn multi_waf_clearances_replay_over_http_and_evict_on_refusal_then_resolve() {
    type Case = (
        &'static str,
        Vec<&'static str>,
        &'static str,
        &'static str,
        &'static [u8],
    );
    let cases: Vec<Case> = vec![
        (
            "akamai",
            vec!["_abck", "bm_sz", "ak_bmsc", "bm_sv"],
            "403 Forbidden",
            "Server: AkamaiGHost\r\n",
            b"<html><title>Access Denied</title>Reference #18.akamai</html>",
        ),
        (
            "datadome",
            vec!["datadome"],
            "403 Forbidden",
            "X-DataDome: protected\r\n",
            b"<html><body>DataDome blocked</body></html>",
        ),
        (
            "perimeterx",
            vec!["_px3", "_pxvid", "_pxhd"],
            "429 Too Many Requests",
            "X-PX-Blocked: 1\r\n",
            b"<html><div id=\"px-captcha\"></div></html>",
        ),
        (
            "aws_waf",
            vec!["aws-waf-token"],
            "202 Accepted",
            "x-amzn-waf-action: challenge\r\n",
            b"<html><script src=\"https://token.awswaf.com/challenge.js\"></script></html>",
        ),
        (
            "incapsula",
            vec!["reese84", "incap_ses_100_200", "visid_incap_200"],
            "200 OK",
            "",
            b"<html><body>Request unsuccessful. Incapsula incident ID: 9999</body></html>",
        ),
    ];

    for (label, cookie_names, refusal_status, refusal_headers, refusal_body) in cases {
        let site = MultiWafSite::new(
            cookie_names.clone(),
            refusal_status,
            refusal_headers,
            refusal_body,
        );
        let plain_calls = Arc::new(AtomicUsize::new(0));
        let cf_calls = Arc::new(AtomicUsize::new(0));
        let fetcher = Fetcher::new(
            HttpClient::new(HttpOptions::default()).unwrap(),
            FetchOptions::default(),
        )
        .with_browser(Arc::new(MultiWafBrowser {
            plain_calls: Arc::clone(&plain_calls),
            cloudflare_calls: Arc::clone(&cf_calls),
            version: Arc::clone(&site.version),
            cookie_names,
        }));

        // 1. Initial browser solve collects the vendor's clearance bundle.
        let first = fetcher
            .fetch(HttpRequest::get(site.url.clone()), FetchTier::Browser)
            .await
            .unwrap_or_else(|e| panic!("{label}: initial browser solve failed: {e}"));
        assert_eq!(first.tier, FetchTier::Browser, "{label}");
        assert!(
            first.clearance.is_none(),
            "{label}: clearance stays internal"
        );
        assert_eq!(plain_calls.load(Ordering::SeqCst), 1, "{label}");
        assert_eq!(cf_calls.load(Ordering::SeqCst), 0, "{label}");

        // 2. Subsequent Auto fetches replay over HTTP with aligned UA + Sec-CH-UA.
        for _ in 0..2 {
            let replayed = fetcher
                .fetch(HttpRequest::get(site.url.clone()), FetchTier::Auto)
                .await
                .unwrap_or_else(|e| panic!("{label}: HTTP replay failed: {e}"));
            assert_eq!(replayed.tier, FetchTier::Http, "{label}");
            assert_eq!(replayed.status, 200, "{label}");
        }
        assert_eq!(
            plain_calls.load(Ordering::SeqCst),
            1,
            "{label}: no browser call while clearance holds"
        );

        // 3. Site rotates token -> HTTP replay is refused (403/429/202/200 WAF block),
        //    clearance is immediately evicted, browser re-solves (NOT fetch_cloudflare),
        //    and subsequent Auto fetch resumes fast HTTP replay with the new token.
        site.version.store(2, Ordering::SeqCst);
        let refreshed = fetcher
            .fetch(HttpRequest::get(site.url.clone()), FetchTier::Auto)
            .await
            .unwrap_or_else(|e| panic!("{label}: re-solve after refusal failed: {e}"));
        assert_eq!(refreshed.tier, FetchTier::Browser, "{label}");
        assert_eq!(plain_calls.load(Ordering::SeqCst), 2, "{label}");
        assert_eq!(
            cf_calls.load(Ordering::SeqCst),
            0,
            "{label}: non-Cloudflare refusal must not route to fetch_cloudflare"
        );

        let replayed_v2 = fetcher
            .fetch(HttpRequest::get(site.url.clone()), FetchTier::Auto)
            .await
            .unwrap_or_else(|e| panic!("{label}: HTTP replay after refresh failed: {e}"));
        assert_eq!(replayed_v2.tier, FetchTier::Http, "{label}");
        assert_eq!(replayed_v2.status, 200, "{label}");
        assert_eq!(plain_calls.load(Ordering::SeqCst), 2, "{label}");
        assert!(site.requests.load(Ordering::SeqCst) >= 4, "{label}");
    }
}
