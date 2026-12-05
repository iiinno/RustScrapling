use rustscrapling_fetch::{
    BrowserBackend, BrowserFuture, FetchErrorKind, FetchOptions, FetchResponse, FetchTier, Fetcher,
    WafVendor,
};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct CountingBrowser {
    plain_calls: Arc<AtomicUsize>,
    cloudflare_calls: Arc<AtomicUsize>,
}

impl CountingBrowser {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            plain_calls: Arc::new(AtomicUsize::new(0)),
            cloudflare_calls: Arc::new(AtomicUsize::new(0)),
        })
    }
}

impl BrowserBackend for CountingBrowser {
    fn fetch<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.plain_calls.fetch_add(1, Ordering::SeqCst);
            Ok(FetchResponse {
                status: 200,
                final_url: url.to_owned(),
                headers: vec![("content-type".into(), "text/html".into())],
                body: format!(
                    "<html><body><main>{}</main></body></html>",
                    "Browser cleared page content. ".repeat(15)
                )
                .into_bytes(),
                tier: FetchTier::Browser,
                protocol: Some("CDP".into()),
                clearance: None,
                attempts: rustscrapling_fetch::AttemptMetadata::default(),
            })
        })
    }

    fn fetch_cloudflare<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.cloudflare_calls.fetch_add(1, Ordering::SeqCst);
            Ok(FetchResponse {
                status: 200,
                final_url: url.to_owned(),
                headers: vec![("content-type".into(), "text/html".into())],
                body: format!(
                    "<html><body><main>{}</main></body></html>",
                    "Cloudflare cleared page content. ".repeat(15)
                )
                .into_bytes(),
                tier: FetchTier::Browser,
                protocol: Some("CDP".into()),
                clearance: None,
                attempts: rustscrapling_fetch::AttemptMetadata::default(),
            })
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

#[tokio::test]
async fn non_cloudflare_wafs_return_typed_blocked_without_routing_to_browser() {
    type Case<'a> = (WafVendor, &'a str, &'a [(&'a str, &'a str)], &'a str);
    let cases: &[Case<'_>] = &[
        (
            WafVendor::DataDome,
            "403 Forbidden",
            &[("Content-Type", "text/html"), ("X-DataDome", "protected")],
            "<html>blocked</html>",
        ),
        (
            WafVendor::Akamai,
            "403 Forbidden",
            &[
                ("Content-Type", "text/html"),
                ("Server", "AkamaiGHost"),
                ("Set-Cookie", "_abck=test; Path=/"),
            ],
            "<html>Access Denied</html>",
        ),
        (
            WafVendor::PerimeterX,
            "403 Forbidden",
            &[("Content-Type", "text/html")],
            "<html><div id=\"px-captcha\"></div></html>",
        ),
        (
            WafVendor::AwsWaf,
            "202 Accepted",
            &[
                ("Content-Type", "text/html"),
                ("x-amzn-waf-action", "challenge"),
            ],
            "<html>challenge</html>",
        ),
        (
            WafVendor::Incapsula,
            "200 OK",
            &[("Content-Type", "text/html")],
            "<html><body>Request unsuccessful. Incapsula incident ID: 42</body></html>",
        ),
    ];

    for (expected_vendor, status_line, headers, body) in cases {
        let url = spawn_http_response(status_line, headers, body).await;
        let browser = CountingBrowser::new();
        let fetcher = Fetcher::new(
            HttpClient::new(HttpOptions::default()).unwrap(),
            FetchOptions::default(),
        )
        .with_browser(browser.clone());

        let err = fetcher
            .fetch(HttpRequest::get(&url), FetchTier::Auto)
            .await
            .expect_err("non-Cloudflare WAF must return typed Blocked error");
        assert_eq!(err.kind, FetchErrorKind::Blocked);
        assert_eq!(err.waf_vendor, Some(*expected_vendor));
        assert_eq!(
            browser.plain_calls.load(Ordering::SeqCst),
            0,
            "non-Cloudflare WAF {expected_vendor} must not invoke primary browser"
        );
        assert_eq!(
            browser.cloudflare_calls.load(Ordering::SeqCst),
            0,
            "non-Cloudflare WAF {expected_vendor} must not invoke Chrome/Cloudflare browser"
        );
    }
}

#[tokio::test]
async fn cloudflare_challenge_still_escalates_to_cloudflare_browser_path() {
    let body = "<html><head><title>Just a moment...</title></head><body>Cloudflare</body></html>";
    let url = spawn_http_response(
        "403 Forbidden",
        &[
            ("Content-Type", "text/html"),
            ("cf-mitigated", "challenge"),
            ("Server", "cloudflare"),
        ],
        body,
    )
    .await;
    let browser = CountingBrowser::new();
    let fetcher = Fetcher::new(
        HttpClient::new(HttpOptions::default()).unwrap(),
        FetchOptions::default(),
    )
    .with_browser(browser.clone());

    let resp = fetcher
        .fetch(HttpRequest::get(&url), FetchTier::Auto)
        .await
        .expect("Cloudflare challenge should escalate to browser");
    assert_eq!(resp.status, 200);
    assert_eq!(resp.tier, FetchTier::Browser);
    assert_eq!(browser.cloudflare_calls.load(Ordering::SeqCst), 1);
    assert_eq!(browser.plain_calls.load(Ordering::SeqCst), 0);
}
