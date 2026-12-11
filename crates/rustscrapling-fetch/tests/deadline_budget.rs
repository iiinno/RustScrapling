//! Fast deterministic unit & localhost tests for Issue #147:
//! - Unified overall deadline propagation into browser navigation (no 30s cap)
//! - Bounded HTTP tier share in `auto` mode with escalation to browser
//! - Expired deadline name (`"navigation"` | `"tier_http"` | `"overall"`) on timeout errors

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustscrapling_fetch::{
    auto_http_tier_budget, BrowserBackend, BrowserFuture, FetchError, FetchErrorKind, FetchOptions,
    FetchResponse, FetchTier, Fetcher, AUTO_HTTP_TIER_CAP, DEADLINE_NAVIGATION, DEADLINE_OVERALL,
    DEADLINE_TIER_HTTP,
};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use tokio::net::TcpListener;

fn article_html() -> Vec<u8> {
    let body = "Unified deadline budget keeps slow pages working without premature 30s cutoffs. "
        .repeat(12);
    format!("<html><body><article><p>{body}</p></article></body></html>").into_bytes()
}

/// Starts a localhost TCP server that accepts connections and never sends a
/// response (simulating a hung HTTP server).
async fn spawn_hung_http_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });
    format!("http://{addr}/hung")
}

struct RecordingBrowser {
    observed_timeouts: Arc<Mutex<Vec<Duration>>>,
    delay: Duration,
    result: Result<Vec<u8>, FetchError>,
}

impl RecordingBrowser {
    fn ok(delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            observed_timeouts: Arc::new(Mutex::new(Vec::new())),
            delay,
            result: Ok(article_html()),
        })
    }

    fn err(delay: Duration, error: FetchError) -> Arc<Self> {
        Arc::new(Self {
            observed_timeouts: Arc::new(Mutex::new(Vec::new())),
            delay,
            result: Err(error),
        })
    }

    fn timeouts(&self) -> Vec<Duration> {
        self.observed_timeouts.lock().unwrap().clone()
    }
}

impl BrowserBackend for RecordingBrowser {
    fn fetch<'a>(&'a self, _url: &'a str, _headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            panic!("Fetcher must call fetch_with_timeout to propagate unified deadline");
        })
    }

    fn fetch_with_timeout<'a>(
        &'a self,
        url: &'a str,
        headed: bool,
        timeout: Duration,
    ) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.observed_timeouts.lock().unwrap().push(timeout);
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            match &self.result {
                Ok(body) => Ok(FetchResponse::new(
                    200,
                    url.to_owned(),
                    vec![("content-type".into(), "text/html; charset=utf-8".into())],
                    body.clone(),
                    if headed {
                        FetchTier::Headed
                    } else {
                        FetchTier::Browser
                    },
                )
                .with_protocol("CDP")),
                Err(err) => Err(err.clone()),
            }
        })
    }
}

#[test]
fn auto_http_tier_budget_bounds_share_when_browser_available() {
    assert_eq!(
        auto_http_tier_budget(Duration::from_secs(30), true),
        Duration::from_secs(10)
    );
    assert_eq!(
        auto_http_tier_budget(Duration::from_secs(120), true),
        AUTO_HTTP_TIER_CAP
    );
    assert_eq!(
        auto_http_tier_budget(Duration::from_secs(120), false),
        Duration::from_secs(120)
    );
    assert_eq!(
        auto_http_tier_budget(Duration::from_millis(900), true),
        Duration::from_millis(300)
    );
}

#[tokio::test]
async fn navigation_timeout_scales_with_overall_timeout_above_30s() {
    let client = HttpClient::new(HttpOptions {
        direct: true,
        timeout: Duration::from_secs(120),
        read_timeout: Duration::from_secs(120),
        ..HttpOptions::default()
    })
    .unwrap();
    let browser = RecordingBrowser::ok(Duration::ZERO);
    let fetcher = Fetcher::new(
        client,
        FetchOptions {
            timeout: Some(Duration::from_secs(120)),
            ..FetchOptions::default()
        },
    )
    .with_browser(browser.clone());

    let response = fetcher
        .fetch(
            HttpRequest::get("http://127.0.0.1:9/slow"),
            FetchTier::Browser,
        )
        .await
        .expect("browser fetch should succeed");
    assert!(response.success());

    let recorded = browser.timeouts();
    assert_eq!(recorded.len(), 1);
    assert!(
        recorded[0] > Duration::from_secs(115),
        "browser navigation timeout must scale with --timeout 120, got {:?}",
        recorded[0]
    );
}

#[tokio::test]
async fn hung_http_server_times_out_within_http_tier_share_and_escalates_to_browser() {
    let url = spawn_hung_http_server().await;
    // Give HTTP client a long socket timeout (30s) so only the unified
    // auto_http_tier_budget (900ms / 3 = 300ms) cuts off the hung HTTP server.
    let client = HttpClient::new(HttpOptions {
        direct: true,
        retries: 0,
        timeout: Duration::from_secs(30),
        read_timeout: Duration::from_secs(30),
        ..HttpOptions::default()
    })
    .unwrap();
    let browser = RecordingBrowser::ok(Duration::from_millis(20));
    let fetcher = Fetcher::new(
        client,
        FetchOptions {
            timeout: Some(Duration::from_millis(900)),
            ..FetchOptions::default()
        },
    )
    .with_browser(browser.clone());

    let started = Instant::now();
    let response = fetcher
        .fetch(HttpRequest::get(&url), FetchTier::Auto)
        .await
        .expect("auto mode must escalate to browser after HTTP tier timeout");
    let elapsed = started.elapsed();

    assert_eq!(response.tier, FetchTier::Browser);
    assert!(response.success());
    assert!(
        elapsed < Duration::from_millis(850),
        "HTTP tier must time out within its ~300ms share, took {elapsed:?}"
    );

    // HTTP timeout must be recorded in `tier_attempts` before browser succeeded.
    assert_eq!(
        response.tier_attempts.len(),
        2,
        "{:?}",
        response.tier_attempts
    );
    assert_eq!(response.tier_attempts[0].tier, FetchTier::Http);
    assert_eq!(
        response.tier_attempts[0].outcome,
        FetchErrorKind::Timeout.as_str()
    );
    assert_eq!(
        response.tier_attempts[0].deadline.as_deref(),
        Some(DEADLINE_TIER_HTTP)
    );
    assert_eq!(response.tier_attempts[1].tier, FetchTier::Browser);
    assert_eq!(response.tier_attempts[1].outcome, "ok");

    // Browser must receive the remaining share of the 900ms overall budget.
    let recorded = browser.timeouts();
    assert_eq!(recorded.len(), 1);
    assert!(
        recorded[0] >= Duration::from_millis(200) && recorded[0] <= Duration::from_millis(750),
        "unexpected remaining browser budget: {:?}",
        recorded[0]
    );
}

#[tokio::test]
async fn expired_deadline_name_is_included_in_timeout_errors() {
    // 1. HTTP-only hung server -> deadline == "tier_http"
    let url = spawn_hung_http_server().await;
    let client = HttpClient::new(HttpOptions {
        direct: true,
        retries: 0,
        timeout: Duration::from_secs(30),
        read_timeout: Duration::from_secs(30),
        ..HttpOptions::default()
    })
    .unwrap();
    let http_only = Fetcher::new(
        client.clone(),
        FetchOptions {
            timeout: Some(Duration::from_millis(200)),
            ..FetchOptions::default()
        },
    );
    let err = http_only
        .fetch(HttpRequest::get(&url), FetchTier::Auto)
        .await
        .expect_err("hung HTTP server without browser must time out");
    assert_eq!(err.kind, FetchErrorKind::Timeout);
    assert_eq!(err.deadline.as_deref(), Some(DEADLINE_TIER_HTTP));

    // 2. Slow browser exceeding overall deadline -> deadline == "overall"
    let slow_browser = RecordingBrowser::ok(Duration::from_secs(5));
    let overall_fetcher = Fetcher::new(
        client.clone(),
        FetchOptions {
            timeout: Some(Duration::from_millis(150)),
            ..FetchOptions::default()
        },
    )
    .with_browser(slow_browser);
    let err = overall_fetcher
        .fetch(
            HttpRequest::get("http://127.0.0.1:9/slow"),
            FetchTier::Browser,
        )
        .await
        .expect_err("overrunning browser must hit overall deadline");
    assert_eq!(err.kind, FetchErrorKind::Timeout);
    assert_eq!(err.deadline.as_deref(), Some(DEADLINE_OVERALL));

    // 3. Browser navigation timeout -> deadline == "navigation"
    let nav_browser = RecordingBrowser::err(
        Duration::ZERO,
        FetchError::new(
            FetchErrorKind::Timeout,
            "CDP navigation timed out: Page.navigate",
            "Increase --timeout",
        )
        .with_deadline(DEADLINE_NAVIGATION.to_owned()),
    );
    let nav_fetcher = Fetcher::new(
        client,
        FetchOptions {
            timeout: Some(Duration::from_secs(5)),
            ..FetchOptions::default()
        },
    )
    .with_browser(nav_browser);
    let err = nav_fetcher
        .fetch(
            HttpRequest::get("http://127.0.0.1:9/nav"),
            FetchTier::Browser,
        )
        .await
        .expect_err("navigation timeout must propagate");
    assert_eq!(err.kind, FetchErrorKind::Timeout);
    assert_eq!(err.deadline.as_deref(), Some(DEADLINE_NAVIGATION));
    let serialized = serde_json::to_value(&err).unwrap();
    assert_eq!(serialized["deadline"], "navigation");
}

#[tokio::test]
async fn explicit_http_tier_with_retries_honors_overall_timeout_budget() {
    let url = spawn_hung_http_server().await;
    let client = HttpClient::new(HttpOptions {
        direct: true,
        retries: 2,
        timeout: Duration::from_millis(220),
        connect_timeout: Duration::from_millis(220),
        read_timeout: Duration::from_millis(220),
        ..HttpOptions::default()
    })
    .unwrap();
    let fetcher = Fetcher::new(
        client,
        FetchOptions {
            timeout: Some(Duration::from_millis(220)),
            request_budget: Some(Duration::from_millis(220)),
            ..FetchOptions::default()
        },
    );
    let started = Instant::now();
    let err = fetcher
        .fetch(HttpRequest::get(&url), FetchTier::Http)
        .await
        .expect_err("hung server on explicit HTTP tier must time out");
    let elapsed = started.elapsed();
    assert_eq!(err.kind, FetchErrorKind::Timeout);
    assert!(
        elapsed < Duration::from_millis(500),
        "HTTP tier with retries=2 must not multiply 220ms budget; elapsed={elapsed:?}"
    );
}

#[test]
fn effective_auto_http_tier_budget_honors_custom_override_within_overall() {
    use rustscrapling_fetch::effective_auto_http_tier_budget;

    assert_eq!(
        effective_auto_http_tier_budget(
            Duration::from_secs(15),
            true,
            Some(Duration::from_secs(10))
        ),
        Duration::from_secs(10)
    );
    // Custom override cannot exceed the overall budget.
    assert_eq!(
        effective_auto_http_tier_budget(
            Duration::from_secs(8),
            true,
            Some(Duration::from_secs(20))
        ),
        Duration::from_secs(8)
    );
    // Without browser, overall budget is used directly.
    assert_eq!(
        effective_auto_http_tier_budget(
            Duration::from_secs(15),
            false,
            Some(Duration::from_secs(10))
        ),
        Duration::from_secs(15)
    );
    // None falls back to auto_http_tier_budget.
    assert_eq!(
        effective_auto_http_tier_budget(Duration::from_secs(30), true, None),
        Duration::from_secs(10)
    );
}
