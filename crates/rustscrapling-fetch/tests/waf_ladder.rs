use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use rustscrapling_fetch::waf::{WafAwareLadder, WafVendor};
use rustscrapling_fetch::{
    BrowserBackend, BrowserFuture, FetchError, FetchErrorKind, FetchResponse, FetchTier,
};

type MockOutcome = Result<(u16, Vec<(String, String)>, Vec<u8>), FetchError>;

struct CountingEngine {
    calls: Arc<AtomicUsize>,
    response: MockOutcome,
}

impl CountingEngine {
    fn ok(status: u16, headers: Vec<(String, String)>, body: Vec<u8>) -> Arc<Self> {
        Arc::new(Self {
            calls: Arc::new(AtomicUsize::new(0)),
            response: Ok((status, headers, body)),
        })
    }

    fn unavailable() -> Arc<Self> {
        Arc::new(Self {
            calls: Arc::new(AtomicUsize::new(0)),
            response: Err(FetchError {
                kind: FetchErrorKind::BrowserUnavailable,
                message: "engine not installed".into(),
                hint: String::new(),
                status: None,
            }),
        })
    }
}

impl BrowserBackend for CountingEngine {
    fn fetch<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
        let calls = Arc::clone(&self.calls);
        let response = self.response.clone();
        let url = url.to_owned();
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            let (status, headers, body) = response?;
            Ok(FetchResponse {
                status,
                final_url: url,
                headers,
                body,
                tier: FetchTier::Browser,
                protocol: Some("CDP".into()),
            })
        })
    }
}

fn article_body() -> Vec<u8> {
    let prose = "RustScrapling multi-engine WAF routing verified article body. ".repeat(10);
    format!("<html><body><article><p>{prose}</p></article></body></html>").into_bytes()
}

#[tokio::test]
async fn datadome_routes_to_firefox_stealth_and_remembers_host() {
    let obscura = CountingEngine::ok(
        403,
        vec![("x-datadome".into(), "protected".into())],
        b"<html>geo.captcha-delivery.com</html>".to_vec(),
    );
    let chrome = CountingEngine::ok(200, vec![], article_body());
    let camoufox = CountingEngine::ok(200, vec![], article_body());

    let ladder = WafAwareLadder::new(
        obscura.clone(),
        "obscura",
        chrome.clone(),
        "chrome",
        Some((camoufox.clone(), "camoufox")),
    );

    // 1st request: Obscura sees DataDome -> escalates to Camoufox (FirefoxStealth).
    let r1 = ladder
        .fetch("https://shop.example.com/item/1", false)
        .await
        .expect("1st request cleared by camoufox");
    assert!(r1.success());
    assert_eq!(obscura.calls.load(Ordering::SeqCst), 1);
    assert_eq!(chrome.calls.load(Ordering::SeqCst), 0);
    assert_eq!(camoufox.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        ladder.known_waf("https://shop.example.com/item/2"),
        Some(WafVendor::DataDome)
    );
    assert!(r1
        .protocol
        .as_deref()
        .is_some_and(|p| p.contains("fallback=camoufox") && p.contains("waf=datadome")));

    // 2nd request to same host skips Obscura completely and goes straight to Camoufox.
    let r2 = ladder
        .fetch("https://shop.example.com/item/2", false)
        .await
        .expect("2nd request routed directly to camoufox");
    assert!(r2.success());
    assert_eq!(obscura.calls.load(Ordering::SeqCst), 1);
    assert_eq!(camoufox.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn akamai_falls_back_to_chrome_when_firefox_stealth_unavailable() {
    let obscura = CountingEngine::ok(
        403,
        vec![("set-cookie".into(), "_abck=token123; Path=/".into())],
        b"<html><title>Access Denied</title>Reference #18.abc edgesuite.net</html>".to_vec(),
    );
    let chrome = CountingEngine::ok(200, vec![], article_body());
    let camoufox = CountingEngine::unavailable();

    let ladder = WafAwareLadder::new(
        obscura.clone(),
        "obscura",
        chrome.clone(),
        "chrome",
        Some((camoufox.clone(), "camoufox")),
    );

    let r = ladder
        .fetch("https://retail.example.com/p/42", false)
        .await
        .expect("falls back to chrome when camoufox unavailable");
    assert!(r.success());
    assert_eq!(camoufox.calls.load(Ordering::SeqCst), 1);
    assert_eq!(chrome.calls.load(Ordering::SeqCst), 1);
    assert!(r
        .protocol
        .as_deref()
        .is_some_and(|p| p.contains("fallback=chrome") && p.contains("waf=akamai")));
}

#[tokio::test]
async fn cloudflare_routes_directly_to_chrome_without_touching_firefox() {
    let obscura = CountingEngine::ok(
        403,
        vec![("cf-mitigated".into(), "challenge".into())],
        b"<html><title>Just a moment...</title></html>".to_vec(),
    );
    let chrome = CountingEngine::ok(200, vec![], article_body());
    let camoufox = CountingEngine::ok(200, vec![], article_body());

    let ladder = WafAwareLadder::new(
        obscura.clone(),
        "obscura",
        chrome.clone(),
        "chrome",
        Some((camoufox.clone(), "camoufox")),
    );

    let r = ladder
        .fetch("https://cf.example.com/docs", false)
        .await
        .expect("cloudflare routed to chrome");
    assert!(r.success());
    assert_eq!(chrome.calls.load(Ordering::SeqCst), 1);
    assert_eq!(camoufox.calls.load(Ordering::SeqCst), 0);
    assert!(r
        .protocol
        .as_deref()
        .is_some_and(|p| p.contains("fallback=chrome") && p.contains("waf=cloudflare")));
}
