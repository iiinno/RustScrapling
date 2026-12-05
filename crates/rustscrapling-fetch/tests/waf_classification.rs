#![allow(clippy::result_large_err)]

use rustscrapling_fetch::{
    BrowserBackend, BrowserFuture, BrowserLadder, FetchError, FetchErrorKind, FetchOptions,
    FetchResponse, FetchTier, Fetcher, WafVendor,
};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

type ResponseFactory =
    Arc<dyn Fn(&str, WafVendor) -> Result<FetchResponse, FetchError> + Send + Sync>;

struct RecordingBrowser {
    plain_calls: Arc<AtomicUsize>,
    waf_calls: Arc<Mutex<Vec<(WafVendor, bool)>>>,
    response_factory: ResponseFactory,
}

impl RecordingBrowser {
    fn clearing() -> Arc<Self> {
        Arc::new(Self {
            plain_calls: Arc::new(AtomicUsize::new(0)),
            waf_calls: Arc::new(Mutex::new(Vec::new())),
            response_factory: Arc::new(|url, vendor| {
                Ok(FetchResponse {
                    status: 200,
                    final_url: url.to_owned(),
                    headers: vec![("content-type".into(), "text/html".into())],
                    body: format!(
                        "<html><body><main>Cleared {} page. {}</main></body></html>",
                        vendor,
                        "Real article content after Chrome WAF strategy. ".repeat(10)
                    )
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
            }),
        })
    }

    fn still_blocked(status: u16, headers: Vec<(String, String)>, body: Vec<u8>) -> Arc<Self> {
        Arc::new(Self {
            plain_calls: Arc::new(AtomicUsize::new(0)),
            waf_calls: Arc::new(Mutex::new(Vec::new())),
            response_factory: Arc::new(move |url, _vendor| {
                Ok(FetchResponse {
                    status,
                    final_url: url.to_owned(),
                    headers: headers.clone(),
                    body: body.clone(),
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
            }),
        })
    }
}

impl BrowserBackend for RecordingBrowser {
    fn fetch<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.plain_calls.fetch_add(1, Ordering::SeqCst);
            Ok(FetchResponse {
                status: 200,
                final_url: url.to_owned(),
                headers: vec![("content-type".into(), "text/html".into())],
                body: format!(
                    "<html><body><main>{}</main></body></html>",
                    "Plain browser content. ".repeat(15)
                )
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

    fn fetch_waf<'a>(&'a self, url: &'a str, headed: bool, vendor: WafVendor) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.waf_calls.lock().unwrap().push((vendor, headed));
            (self.response_factory)(url, vendor)
        })
    }
}

async fn spawn_http_response(status_line: &str, headers: &[(&str, &str)], body: &str) -> String {
    let mut raw = format!("HTTP/1.1 {status_line}\r\n");
    for (k, v) in headers {
        raw.push_str(&format!("{k}: {v}\r\n"));
    }
    raw.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    ));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf).await;
            let _ = stream.write_all(raw.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });
    format!("http://{addr}/")
}

type WafCase<'a> = (WafVendor, &'a str, &'a [(&'a str, &'a str)], &'a str);

fn all_six_waf_cases() -> Vec<WafCase<'static>> {
    vec![
        (
            WafVendor::Cloudflare,
            "403 Forbidden",
            &[
                ("Content-Type", "text/html"),
                ("cf-mitigated", "challenge"),
                ("Server", "cloudflare"),
            ],
            "<html><head><title>Just a moment...</title></head><body>Cloudflare</body></html>",
        ),
        (
            WafVendor::DataDome,
            "403 Forbidden",
            &[("Content-Type", "text/html"), ("X-DataDome", "protected")],
            "<html><script src='https://geo.captcha-delivery.com/c.js'></script></html>",
        ),
        (
            WafVendor::Akamai,
            "403 Forbidden",
            &[
                ("Content-Type", "text/html"),
                ("Server", "AkamaiGHost"),
                ("Set-Cookie", "_abck=test; Path=/"),
            ],
            "<html><title>Access Denied</title>Reference #18.abc.edgesuite.net</html>",
        ),
        (
            WafVendor::PerimeterX,
            "403 Forbidden",
            &[("Content-Type", "text/html")],
            "<html><div id=\"px-captcha\"></div><script src='https://captcha.px-cdn.net/a.js'></script></html>",
        ),
        (
            WafVendor::AwsWaf,
            "202 Accepted",
            &[
                ("Content-Type", "text/html"),
                ("x-amzn-waf-action", "challenge"),
            ],
            "<html><script src='https://token.awswaf.com/challenge.js'></script></html>",
        ),
        (
            WafVendor::Incapsula,
            "200 OK",
            &[("Content-Type", "text/html")],
            "<html><body>Request unsuccessful. Incapsula incident ID: 42</body></html>",
        ),
    ]
}

#[tokio::test]
async fn all_six_waf_vendors_escalate_to_chrome_via_fetch_waf() {
    for (expected_vendor, status_line, headers, body) in all_six_waf_cases() {
        let url = spawn_http_response(status_line, headers, body).await;
        let browser = RecordingBrowser::clearing();
        let fetcher = Fetcher::new(
            HttpClient::new(HttpOptions {
                direct: true,
                ..Default::default()
            })
            .unwrap(),
            FetchOptions::default(),
        )
        .with_browser(browser.clone());

        let resp = fetcher
            .fetch(HttpRequest::get(&url), FetchTier::Auto)
            .await
            .unwrap_or_else(|e| panic!("WAF {expected_vendor} should escalate and succeed: {e:?}"));
        assert_eq!(resp.status, 200);
        assert_eq!(resp.tier, FetchTier::Browser);
        assert_eq!(
            browser.plain_calls.load(Ordering::SeqCst),
            0,
            "WAF {expected_vendor} must route via fetch_waf, not plain fetch"
        );
        assert_eq!(
            *browser.waf_calls.lock().unwrap(),
            vec![(expected_vendor, false)],
            "WAF {expected_vendor} must pass its vendor to Chrome strategy"
        );
    }
}

#[tokio::test]
async fn still_blocked_pages_after_chrome_return_typed_blocked_with_waf_vendor() {
    for (expected_vendor, status_line, headers, body) in all_six_waf_cases() {
        let url = spawn_http_response(status_line, headers, body).await;
        // Even if Chrome returns HTTP 200 with the rendered WAF block body,
        // Fetcher must never return a WAF block page as success.
        let browser = RecordingBrowser::still_blocked(
            200,
            vec![("content-type".into(), "text/html".into())],
            body.as_bytes().to_vec(),
        );
        let fetcher = Fetcher::new(
            HttpClient::new(HttpOptions {
                direct: true,
                ..Default::default()
            })
            .unwrap(),
            FetchOptions::default(),
        )
        .with_browser(browser.clone());

        let err = fetcher
            .fetch(HttpRequest::get(&url), FetchTier::Auto)
            .await
            .expect_err("still-blocked page after Chrome must never succeed");
        assert_eq!(
            err.kind,
            FetchErrorKind::Blocked,
            "WAF {expected_vendor} must return Blocked"
        );
        assert_eq!(
            err.waf_vendor,
            Some(expected_vendor),
            "WAF {expected_vendor} must preserve waf_vendor"
        );
        // Both headless Browser and Headed Chrome were tried per vendor strategy.
        assert_eq!(
            *browser.waf_calls.lock().unwrap(),
            vec![(expected_vendor, false), (expected_vendor, true)],
            "WAF {expected_vendor} must try headless then headed before failing"
        );
    }
}

#[tokio::test]
async fn browser_ladder_routes_and_remembers_all_six_waf_vendors_on_chrome() {
    for vendor in WafVendor::ALL {
        let primary = RecordingBrowser::clearing();
        let secondary = RecordingBrowser::clearing();
        let ladder =
            BrowserLadder::with_fallback(primary.clone(), "obscura", secondary.clone(), "chrome");
        let url_a = format!("https://{}.example/a", vendor.as_str().replace('_', "-"));
        let url_b = format!("https://{}.example/b", vendor.as_str().replace('_', "-"));

        let first = ladder.fetch_waf(&url_a, false, vendor).await.unwrap();
        assert_eq!(first.status, 200);
        // Subsequent plain `fetch` on the same host skips primary (Obscura) and
        // goes straight to secondary (Chrome) with the remembered vendor.
        let second = ladder.fetch(&url_b, false).await.unwrap();
        assert_eq!(second.status, 200);

        assert_eq!(primary.plain_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            *secondary.waf_calls.lock().unwrap(),
            vec![(vendor, false), (vendor, false)]
        );
    }
}
