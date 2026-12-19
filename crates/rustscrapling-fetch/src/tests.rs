use super::*;
use rustscrapling_http::HttpOptions;

struct Mock {
    calls: Arc<Mutex<Vec<bool>>>,
}
impl BrowserBackend for Mock {
    fn fetch<'a>(&'a self, url: &'a str, headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.calls.lock().await.push(headed);
            Ok(FetchResponse::new(
                200,
                url,
                vec![],
                b"actual content".to_vec(),
                FetchTier::Browser,
            ))
        })
    }
}

/// A browser that always answers with one prepared outcome.
struct Scripted {
    outcome: Result<(u16, Vec<u8>), FetchError>,
    calls: Arc<Mutex<usize>>,
}
impl Scripted {
    fn new(outcome: Result<(u16, Vec<u8>), FetchError>) -> Arc<Self> {
        Arc::new(Self {
            outcome,
            calls: Arc::new(Mutex::new(0)),
        })
    }
}
impl BrowserBackend for Scripted {
    fn fetch<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            *self.calls.lock().await += 1;
            let (status, body) = self.outcome.clone()?;
            Ok(
                FetchResponse::new(status, url, vec![], body, FetchTier::Browser)
                    .with_protocol("CDP"),
            )
        })
    }
}
fn article() -> Vec<u8> {
    let prose = "This article explains how a crawler resolves links. ".repeat(20);
    format!("<html><body><article><p>{prose}</p></article></body></html>").into_bytes()
}
fn challenge() -> Vec<u8> {
    b"<html><head><title>Just a moment...</title></head><body>\
      <script>window._cf_chl_opt={};</script></body></html>"
        .to_vec()
}
fn shell() -> Vec<u8> {
    b"<html><body><div id=app></div><script src=/app.js></script></body></html>".to_vec()
}
fn failure(kind: FetchErrorKind) -> FetchError {
    FetchError::new(kind, format!("{kind:?}").to_lowercase(), String::new())
}
#[test]
fn a_javascript_shell_is_not_usable_content() {
    let response = FetchResponse::new(
        200,
        "https://quotes.toscrape.com/js/",
        vec![],
        shell(),
        FetchTier::Http,
    );
    assert_eq!(
        content_defect(
            response.status,
            &response.headers,
            &response.body,
            response.tier,
            &response.final_url
        )
        .map(|error| error.kind),
        Some(FetchErrorKind::NeedsRendering)
    );
}

#[test]
fn a_real_article_is_usable_content() {
    let response = FetchResponse::new(
        200,
        "https://example.com/article",
        vec![],
        article(),
        FetchTier::Http,
    );
    assert!(response.success());
}

#[test]
fn a_json_body_is_never_judged_by_length() {
    assert_eq!(visible_text_len(br#"{"total":0,"quotes":[]}"#), None);
}

#[test]
fn block_detector_does_not_confuse_articles_with_challenges() {
    assert!(is_challenge(b"<title>Just a moment</title> Cloudflare"));
    assert!(!is_challenge(b"<article>How CAPTCHA works</article>"));
    // Bot Fight Mode's script and a Turnstile form live on normal pages.
    assert!(!is_challenge(
        b"<html><body><article>Research news</article>\
          <script src=\"/cdn-cgi/challenge-platform/scripts/jsd/main.js\"></script>\
          <script src=\"https://challenges.cloudflare.com/turnstile/v0/api.js\"></script>\
          </body></html>"
    ));
    assert!(is_challenge(
        b"<html><head><title>Just a moment...</title></head><body>\
          <script>window._cf_chl_opt={};</script></body></html>"
    ));
}
#[tokio::test]
async fn a_missing_browser_is_typed_and_names_the_installer() {
    let client = HttpClient::new(HttpOptions {
        direct: true,
        ..Default::default()
    })
    .unwrap();
    let fetcher = Fetcher::new(client, FetchOptions::default());
    let error = fetcher
        .fetch(
            HttpRequest::get("https://example.com/p"),
            FetchTier::Browser,
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind, FetchErrorKind::BrowserUnavailable);
    assert!(
        error.hint.contains("rustscrapling install obscura"),
        "{}",
        error.hint
    );
}

#[tokio::test]
async fn explicit_browser_and_learned_auto() {
    let client = HttpClient::new(HttpOptions {
        direct: true,
        ..Default::default()
    })
    .unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let fetcher = Fetcher::new(client, FetchOptions::default()).with_browser(Arc::new(Mock {
        calls: calls.clone(),
    }));
    let req = HttpRequest::get("https://example.com/p");
    assert!(fetcher
        .fetch(req.clone(), FetchTier::Browser)
        .await
        .unwrap()
        .success());
    assert_eq!(fetcher.learned_tier("https://example.com").await, None);
    fetcher
        .remember("https://example.com", FetchTier::Browser)
        .await;
    assert_eq!(
        fetcher.fetch(req, FetchTier::Auto).await.unwrap().tier,
        FetchTier::Browser
    );
    assert_eq!(&*calls.lock().await, &[false, false]);
    let err = fetcher
        .fetch(
            HttpRequest::new("POST", "https://example.com"),
            FetchTier::Browser,
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, FetchErrorKind::InvalidRequest);
}
#[tokio::test]
async fn learned_tiers_survive_a_restart_through_the_database() {
    let db = std::env::temp_dir().join(format!(
        "rustscrapling-learning-restart-{}.db",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&db);
    let client = || {
        HttpClient::new(HttpOptions {
            direct: true,
            ..Default::default()
        })
        .unwrap()
    };
    let first = Fetcher::new(client(), FetchOptions::default())
        .with_learning_db(&db)
        .unwrap();
    first
        .record_outcome("https://js.example/a", FetchTier::Http, false, 40)
        .await;
    first
        .record_outcome("https://js.example/b", FetchTier::Browser, true, 900)
        .await;
    drop(first);

    let second = Fetcher::new(client(), FetchOptions::default())
        .with_learning_db(&db)
        .unwrap();
    assert_eq!(
        second.learned_tier("https://js.example/c").await,
        Some(FetchTier::Browser)
    );
    let _ = std::fs::remove_file(&db);
}
#[tokio::test]
async fn an_unopenable_learning_database_is_an_error() {
    let client = HttpClient::new(HttpOptions {
        direct: true,
        ..Default::default()
    })
    .unwrap();
    let dir =
        std::env::temp_dir().join(format!("rustscrapling-learning-dir-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // A directory is not a database file.
    assert!(Fetcher::new(client, FetchOptions::default())
        .with_learning_db(&dir)
        .is_err());
    let _ = std::fs::remove_dir_all(&dir);
}
#[tokio::test]
async fn expired_learning_is_ignored() {
    let client = HttpClient::new(HttpOptions {
        direct: true,
        ..Default::default()
    })
    .unwrap();
    let fetcher = Fetcher::new(
        client,
        FetchOptions {
            learning_ttl: Duration::ZERO,
            ..Default::default()
        },
    );
    fetcher
        .remember("http://example.com", FetchTier::Headed)
        .await;
    assert_eq!(fetcher.learned_tier("http://EXAMPLE.COM").await, None);
}

#[tokio::test]
async fn a_host_learned_on_the_headed_tier_is_still_fetched_there() {
    let client = HttpClient::new(HttpOptions {
        direct: true,
        ..Default::default()
    })
    .unwrap();
    let chrome = Scripted::new(Ok((200, article())));
    let fetcher = Fetcher::new(client, FetchOptions::default()).with_browser(chrome.clone());
    fetcher
        .remember("https://example.com/", FetchTier::Headed)
        .await;
    let page = fetcher
        .fetch(
            HttpRequest::get("https://example.com/page"),
            FetchTier::Auto,
        )
        .await
        .unwrap();
    assert_eq!(page.tier, FetchTier::Headed);
    assert_eq!(*chrome.calls.lock().await, 1);
}

#[tokio::test]
async fn a_challenged_primary_page_is_refetched_on_the_fallback() {
    let obscura = Scripted::new(Ok((403, challenge())));
    let chrome = Scripted::new(Ok((200, article())));
    let ladder = BrowserLadder::with_fallback(obscura.clone(), "obscura", chrome.clone(), "chrome");
    let page = ladder
        .fetch("https://example.com/protected", false)
        .await
        .unwrap();
    assert!(page.success());
    assert_eq!(*obscura.calls.lock().await, 1);
    assert_eq!(*chrome.calls.lock().await, 1);
    let note = fallback_note(&page).expect("the switch must be recorded");
    assert_eq!(note.browser, "chrome");
    assert_eq!(note.reason, FallbackReason::Blocked);
    assert_eq!(note.primary_status, Some(403));
    assert_eq!(
        page.protocol.as_deref(),
        Some("CDP; fallback=chrome; reason=blocked; status=403")
    );
}

/// A scripted page whose script added nothing the reader can use.
fn thin_render() -> Vec<u8> {
    let script = "render();".repeat(40);
    format!("<html><body><main><p>Sign in to continue reading this page today. Members can read every story in full here.</p></main><script>{script}</script></body></html>").into_bytes()
}

#[tokio::test]
async fn a_light_primary_hands_its_gaps_to_the_secondary_and_the_host_stays_there() {
    for (gap, reason) in [
        (Ok((200, thin_render())), FallbackReason::ThinContent),
        (
            Ok((403, b"<html><body>Forbidden</body></html>".to_vec())),
            FallbackReason::Blocked,
        ),
        (Err(failure(FetchErrorKind::Browser)), FallbackReason::Error),
        (
            Err(failure(FetchErrorKind::Timeout)),
            FallbackReason::Timeout,
        ),
    ] {
        let light = Scripted::new(gap);
        let chrome = Scripted::new(Ok((200, article())));
        let ladder = BrowserLadder::with_light_primary(
            light.clone(),
            "lightpanda",
            chrome.clone(),
            "chrome",
        );
        for path in ["first", "second"] {
            let page = ladder
                .fetch(&format!("https://example.com/{path}"), false)
                .await
                .unwrap();
            assert_eq!(page.body, article());
            assert_eq!(fallback_note(&page).map(|note| note.reason), Some(reason));
        }
        assert_eq!(*light.calls.lock().await, 1, "{reason:?}");
        assert_eq!(*chrome.calls.lock().await, 2, "{reason:?}");
    }
}

#[tokio::test]
async fn a_light_primary_keeps_pages_the_secondary_cannot_improve() {
    // A readable page never reaches the secondary, and neither does a short
    // page without scripts or a missing one.
    for (status, body) in [
        (200, article()),
        (
            200,
            b"<html><body><h1>Example</h1><p>A short page.</p></body></html>".to_vec(),
        ),
        (
            404,
            b"<html><body><h1>Not Found</h1></body></html>".to_vec(),
        ),
    ] {
        let light = Scripted::new(Ok((status, body.clone())));
        let chrome = Scripted::new(Ok((200, article())));
        let ladder =
            BrowserLadder::with_light_primary(light, "lightpanda", chrome.clone(), "chrome");
        let page = ladder.fetch("https://example.com/", false).await.unwrap();
        assert_eq!((page.status, page.body), (status, body));
        assert_eq!(*chrome.calls.lock().await, 0);
    }
    // A page that Chrome shows no more of does not send the host to Chrome.
    for no_better in [thin_render(), b"<html><body></body></html>".to_vec()] {
        let light = Scripted::new(Ok((200, thin_render())));
        let chrome = Scripted::new(Ok((200, no_better)));
        let ladder = BrowserLadder::with_light_primary(
            light.clone(),
            "lightpanda",
            chrome.clone(),
            "chrome",
        );
        // Chrome is asked once per address; an app may route by the fragment.
        for (url, chrome_calls) in [
            ("https://example.com/", 1),
            ("https://example.com/", 1),
            ("https://example.com/#/other", 2),
            ("https://example.com/other", 3),
            ("https://example.com/other?page=2", 4),
        ] {
            let page = ladder.fetch(url, false).await.unwrap();
            assert_eq!(page.body, thin_render());
            assert_eq!(fallback_note(&page), None);
            assert_eq!(*chrome.calls.lock().await, chrome_calls, "{url}");
        }
        assert_eq!(*light.calls.lock().await, 5);
    }
    // A policy refusal is final: no engine may retry it.
    let light = Scripted::new(Err(failure(FetchErrorKind::InvalidRequest)));
    let chrome = Scripted::new(Ok((200, article())));
    let ladder = BrowserLadder::with_light_primary(light, "lightpanda", chrome.clone(), "chrome");
    let error = ladder
        .fetch("https://example.com/", false)
        .await
        .unwrap_err();
    assert_eq!(error.kind, FetchErrorKind::InvalidRequest);
    assert_eq!(*chrome.calls.lock().await, 0);
}

#[tokio::test]
async fn a_light_primary_asks_again_when_the_secondary_gave_no_verdict() {
    let refusal = b"<html><body>Forbidden</body></html>".to_vec();
    for no_verdict in [
        Err(failure(FetchErrorKind::Timeout)),
        Err(failure(FetchErrorKind::Transport)),
        Err(failure(FetchErrorKind::BrowserUnavailable)),
        Ok((503, refusal.clone())),
        Ok((403, refusal.clone())),
        Ok((429, refusal)),
        Ok((200, challenge())),
    ] {
        let light = Scripted::new(Ok((200, thin_render())));
        let chrome = Scripted::new(no_verdict.clone());
        let ladder =
            BrowserLadder::with_light_primary(light, "lightpanda", chrome.clone(), "chrome");
        for _ in 0..2 {
            let page = ladder.fetch("https://example.com/", false).await.unwrap();
            assert_eq!(page.body, thin_render());
        }
        assert_eq!(*chrome.calls.lock().await, 2, "{no_verdict:?}");
    }
}

#[tokio::test]
async fn a_light_primary_never_changes_the_answer_by_skipping_the_secondary() {
    let empty = b"<html><body></body></html>".to_vec();
    let loading = |text: &str| {
        format!(
            "<html><body><div id=app>{text}</div><script>{}</script></body></html>",
            "render();".repeat(40)
        )
        .into_bytes()
    };
    let kind = |page: &FetchResponse| {
        content_defect(
            page.status,
            &page.headers,
            &page.body,
            page.tier,
            &page.final_url,
        )
        .map(|error| error.kind)
    };
    for (light, chrome, defect, chrome_calls) in [
        // Both fail the content check the same way: Chrome is not asked again.
        (
            loading("Loading..."),
            loading("Loading, please wait..."),
            Some(FetchErrorKind::ThinContent),
            1,
        ),
        // Chrome's page is short but usable, or fails in another way: skipping
        // it would change what the caller gets.
        (empty.clone(), thin_render(), None, 2),
        (
            empty,
            loading("Loading..."),
            Some(FetchErrorKind::ThinContent),
            2,
        ),
    ] {
        let light = Scripted::new(Ok((200, light)));
        let chrome = Scripted::new(Ok((200, chrome)));
        let ladder =
            BrowserLadder::with_light_primary(light, "lightpanda", chrome.clone(), "chrome");
        for _ in 0..2 {
            let page = ladder.fetch("https://example.com/", false).await.unwrap();
            assert_eq!(kind(&page), defect);
        }
        assert_eq!(*chrome.calls.lock().await, chrome_calls, "{defect:?}");
    }
}

#[tokio::test]
async fn a_short_page_behind_a_cleared_challenge_replaces_the_interstitial() {
    // Obscura's interstitial has more visible text than the short page
    // Chrome reaches behind it; the 403 must not win (D-045).
    let interstitial = format!(
        "<html><head><title>Just a moment...</title></head><body><p>{}</p>\
<script>window._cf_chl_opt={{}};</script></body></html>",
        "Verifying you are human. This may take a few seconds. ".repeat(3)
    )
    .into_bytes();
    let cleared = b"<html><body><h1>You bypassed the challenge</h1></body></html>".to_vec();
    let obscura = Scripted::new(Ok((403, interstitial)));
    let chrome = Scripted::new(Ok((200, cleared.clone())));
    let ladder = BrowserLadder::with_fallback(obscura.clone(), "obscura", chrome.clone(), "chrome");
    let page = ladder
        .fetch("https://example.com/protected", false)
        .await
        .unwrap();
    assert_eq!(page.status, 200);
    assert_eq!(page.body, cleared);
    assert_eq!(*chrome.calls.lock().await, 1);
}

#[tokio::test]
async fn an_empty_javascript_shell_escalates_to_fallback_while_short_text_stays_on_primary() {
    // An empty shell fails post-render validation (`Empty`) and escalates to Chrome.
    let primary = Scripted::new(Ok((200, shell())));
    let fallback = Scripted::new(Ok((200, article())));
    let ladder = BrowserLadder::with_fallback(primary, "obscura", fallback.clone(), "chrome");
    let page = ladder
        .fetch("https://example.com/app", false)
        .await
        .unwrap();
    let note = fallback_note(&page).expect("empty browser DOM must escalate to fallback");
    assert_eq!(note.browser, "chrome");
    assert_eq!(note.reason, FallbackReason::ThinContent);
    assert_eq!(*fallback.calls.lock().await, 1);

    // A genuine tagline-only page stays on primary.
    let tagline =
        b"<html><body><h1>Acme</h1><p>Build fast, ship faster.</p></body></html>".to_vec();
    let primary = Scripted::new(Ok((200, tagline)));
    let fallback = Scripted::new(Ok((200, article())));
    let ladder = BrowserLadder::with_fallback(primary, "obscura", fallback.clone(), "chrome");
    let page = ladder
        .fetch("https://example.com/tagline", false)
        .await
        .unwrap();
    assert!(fallback_note(&page).is_none());
    assert_eq!(*fallback.calls.lock().await, 0);
}

#[tokio::test]
async fn a_bare_refusal_is_not_sent_to_chrome() {
    let primary = Scripted::new(Ok((403, b"<html><body><p>no</p></body></html>".to_vec())));
    let fallback = Scripted::new(Ok((200, article())));
    let ladder = BrowserLadder::with_fallback(primary, "obscura", fallback.clone(), "chrome");
    let page = ladder.fetch("https://example.com/r", false).await.unwrap();
    assert_eq!(page.status, 403);
    assert_eq!(*fallback.calls.lock().await, 0);
}

#[tokio::test]
async fn a_cloudflare_host_goes_straight_to_chrome_after_its_first_challenge() {
    let obscura = Scripted::new(Ok((403, challenge())));
    let chrome = Scripted::new(Ok((200, article())));
    let ladder = BrowserLadder::with_fallback(obscura.clone(), "obscura", chrome.clone(), "chrome");
    ladder.fetch("https://cf.example/a", false).await.unwrap();
    let page = ladder.fetch("https://CF.example/b", false).await.unwrap();
    assert!(page.success());
    assert_eq!(
        *obscura.calls.lock().await,
        1,
        "the second page skips Obscura"
    );
    assert_eq!(*chrome.calls.lock().await, 2);
    assert_eq!(
        page.protocol.as_deref(),
        Some("CDP; fallback=chrome; reason=blocked")
    );
    // Another host is not affected.
    ladder.fetch("https://plain.example/", false).await.unwrap();
    assert_eq!(*obscura.calls.lock().await, 2);
}

#[tokio::test]
async fn a_cloudflare_hint_skips_the_primary() {
    let obscura = Scripted::new(Ok((200, article())));
    let chrome = Scripted::new(Ok((200, article())));
    let ladder = BrowserLadder::with_fallback(obscura.clone(), "obscura", chrome.clone(), "chrome");
    ladder
        .fetch_cloudflare("https://cf.example/", false)
        .await
        .unwrap();
    ladder
        .fetch("https://cf.example/next", false)
        .await
        .unwrap();
    assert_eq!(*obscura.calls.lock().await, 0);
    assert_eq!(*chrome.calls.lock().await, 2);
}

#[tokio::test]
async fn without_a_startable_chrome_the_hint_falls_back_to_the_primary() {
    let obscura = Scripted::new(Ok((200, article())));
    let chrome = Scripted::new(Err(failure(FetchErrorKind::BrowserUnavailable)));
    let ladder = BrowserLadder::with_fallback(obscura.clone(), "obscura", chrome.clone(), "chrome");
    let page = ladder
        .fetch_cloudflare("https://cf.example/", false)
        .await
        .unwrap();
    assert!(page.success());
    assert!(fallback_note(&page).is_none());
    assert_eq!(*obscura.calls.lock().await, 1);
}

#[tokio::test]
async fn headed_unavailable_chrome_error_is_not_masked_by_primary_failure() {
    let obscura = Scripted::new(Err(FetchError::new(
        FetchErrorKind::Transport,
        "Obscura has no headed mode",
        "use Chrome",
    )));
    let chrome = Scripted::new(Err(FetchError::new(
        FetchErrorKind::BrowserUnavailable,
        "Could not initialize CDP browser: Missing X server or $DISPLAY",
        "set DISPLAY",
    )));
    let ladder = BrowserLadder::with_fallback(obscura.clone(), "obscura", chrome.clone(), "chrome");
    let err = ladder
        .fetch_cloudflare("https://cf.example/", true)
        .await
        .unwrap_err();
    assert_eq!(err.kind, FetchErrorKind::BrowserUnavailable);
    assert!(
        err.message.contains("Missing X server or $DISPLAY"),
        "lost chrome root cause: {}",
        err.message
    );
    assert!(
        err.message.contains("Obscura has no headed mode"),
        "expected primary context: {}",
        err.message
    );
}

/// One local HTTP answer: a Cloudflare challenge flagged by its header.
async fn serve_cloudflare_challenge() -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut buffer = [0u8; 4096];
            let _ = stream.read(&mut buffer).await;
            let body = "<html><body>one moment</body></html>";
            let response = format!(
                "HTTP/1.1 403 Forbidden\r\ncf-mitigated: challenge\r\n\
                 content-type: text/html\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });
    format!("http://{address}/")
}

/// Records which entry point the fetcher used.
struct Routes {
    plain: Arc<Mutex<usize>>,
    cloudflare: Arc<Mutex<usize>>,
}
impl BrowserBackend for Routes {
    fn fetch<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            *self.plain.lock().await += 1;
            Err(FetchError::new(
                FetchErrorKind::Timeout,
                format!("{url} timed out"),
                String::new(),
            ))
        })
    }
    fn fetch_cloudflare<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            *self.cloudflare.lock().await += 1;
            Ok(
                FetchResponse::new(200, url, vec![], article(), FetchTier::Browser)
                    .with_protocol("CDP"),
            )
        })
    }
}

#[tokio::test]
async fn auto_sends_an_http_cloudflare_challenge_to_the_cloudflare_engine() {
    let url = serve_cloudflare_challenge().await;
    let client = HttpClient::new(HttpOptions {
        direct: true,
        ..Default::default()
    })
    .unwrap();
    let routes = Arc::new(Routes {
        plain: Arc::new(Mutex::new(0)),
        cloudflare: Arc::new(Mutex::new(0)),
    });
    let fetcher = Fetcher::new(client, FetchOptions::default()).with_browser(routes.clone());
    let page = fetcher
        .fetch(HttpRequest::get(&url), FetchTier::Auto)
        .await
        .unwrap();
    assert!(page.success());
    assert_eq!(*routes.cloudflare.lock().await, 1);
    assert_eq!(*routes.plain.lock().await, 0);
}

#[test]
fn the_cloudflare_header_alone_marks_a_challenge() {
    let header = vec![("CF-Mitigated".to_owned(), "challenge".to_owned())];
    assert!(cloudflare_challenge(&header, b"<html></html>"));
    assert!(!cloudflare_challenge(&[], b"<html><body>403</body></html>"));
    assert!(cloudflare_challenge(&[], &challenge()));
}

#[tokio::test]
async fn a_usable_primary_page_never_touches_the_fallback() {
    let primary = Scripted::new(Ok((200, article())));
    let fallback = Scripted::new(Ok((200, article())));
    let ladder =
        BrowserLadder::with_fallback(primary.clone(), "obscura", fallback.clone(), "chrome");
    let page = ladder.fetch("https://example.com/a", false).await.unwrap();
    assert!(page.success());
    assert_eq!(*fallback.calls.lock().await, 0);
    assert!(fallback_note(&page).is_none());
    assert_eq!(page.protocol.as_deref(), Some("CDP"));
}

#[tokio::test]
async fn a_primary_timeout_stays_the_answer() {
    let primary = Scripted::new(Err(failure(FetchErrorKind::Timeout)));
    let fallback = Scripted::new(Ok((200, article())));
    let ladder = BrowserLadder::with_fallback(primary, "obscura", fallback.clone(), "chrome");
    let error = ladder
        .fetch("https://example.com/slow", false)
        .await
        .unwrap_err();
    assert_eq!(error.kind, FetchErrorKind::Timeout);
    assert_eq!(*fallback.calls.lock().await, 0);
}

#[tokio::test]
async fn an_unstartable_primary_is_refetched_and_recorded() {
    let primary = Scripted::new(Err(failure(FetchErrorKind::BrowserUnavailable)));
    let fallback = Scripted::new(Ok((200, article())));
    let ladder = BrowserLadder::with_fallback(primary, "obscura", fallback, "chrome");
    let page = ladder.fetch("https://example.com/", false).await.unwrap();
    assert!(page
        .protocol
        .unwrap()
        .contains("fallback=chrome; reason=unavailable"));
}

#[tokio::test]
async fn a_challenged_fallback_page_is_not_a_success() {
    let primary = Scripted::new(Err(failure(FetchErrorKind::BrowserUnavailable)));
    let fallback = Scripted::new(Ok((403, challenge())));
    let ladder = BrowserLadder::with_fallback(primary, "obscura", fallback, "chrome");
    let page = ladder.fetch("https://example.com/x", false).await.unwrap();
    assert!(!page.success(), "a refusal must never look like a success");
    assert!(fallback_note(&page).is_some());
}

#[tokio::test]
async fn when_every_engine_fails_the_typed_error_names_both() {
    let primary = Scripted::new(Err(failure(FetchErrorKind::BrowserUnavailable)));
    let fallback = Scripted::new(Err(failure(FetchErrorKind::Browser)));
    let ladder = BrowserLadder::with_fallback(primary, "obscura", fallback, "chrome");
    let error = ladder
        .fetch("https://example.com/y", false)
        .await
        .unwrap_err();
    assert_eq!(error.kind, FetchErrorKind::Browser);
    assert!(
        error.message.contains("chrome after obscura unavailable"),
        "{}",
        error.message
    );
}

#[test]
fn a_fallback_note_round_trips_through_the_protocol_field() {
    let note = FallbackNote {
        browser: "chrome".into(),
        reason: FallbackReason::ThinContent,
        primary_status: Some(200),
    };
    let rendered = note.to_protocol(Some("CDP"));
    assert_eq!(FallbackNote::from_protocol(&rendered), Some(note.clone()));
    assert!(FallbackNote::from_protocol("CDP (h2)").is_none());
    assert_eq!(FallbackReason::Blocked.label(), "blocked");
}

/// The MCP executor owns its browser and applies the same policy through
/// these two functions; they must agree with the ladder's own decisions.
#[test]
fn session_owners_share_the_ladder_policy() {
    // A bare refusal is not Cloudflare: it stays on the primary (D-041).
    assert_eq!(
        ladder_page_reason(403, b"<html><body><p>refused</p></body></html>"),
        None
    );
    assert_eq!(
        ladder_page_reason(200, &challenge()),
        Some(FallbackReason::Blocked)
    );
    assert_eq!(ladder_page_reason(200, &shell()), None);
    assert_eq!(ladder_page_reason(200, &article()), None);
    // JSON is never judged by length, so it never escalates on thinness.
    assert_eq!(ladder_page_reason(200, br#"{"total":0}"#), None);
    let prose = article();
    let interstitial = challenge();
    assert!(ladder_page_improves(
        (200, prose.as_slice()),
        (403, interstitial.as_slice())
    ));
    assert!(!ladder_page_improves(
        (403, interstitial.as_slice()),
        (200, prose.as_slice())
    ));
    // A short page behind a cleared challenge still replaces the
    // interstitial, which has more visible text (D-045).
    let cleared = b"<html><head><title>Cloudflare Challenge</title></head><body>\
<h1>You bypassed the Cloudflare challenge! :D</h1></body></html>";
    let wordy_interstitial = format!(
        "<html><head><title>Just a moment...</title></head><body><p>{}</p>\
<p>Performance and security by Cloudflare</p></body></html>",
        "Verifying you are human. This may take a few seconds. ".repeat(3)
    );
    assert!(
        visible_text_len(wordy_interstitial.as_bytes()) > visible_text_len(cleared),
        "the fixture must reproduce the shorter cleared page"
    );
    assert!(ladder_page_improves(
        (200, cleared),
        (403, wordy_interstitial.as_bytes())
    ));
    // Two refusals: the second engine's is not preferred for being one.
    assert!(!ladder_page_improves(
        (403, b"<html><body>denied</body></html>"),
        (403, wordy_interstitial.as_bytes())
    ));
}

#[tokio::test]
async fn cloudflare_blocked_primary_error_falls_back_via_fetch_cloudflare() {
    let primary = Scripted::new(Err(FetchError::new(
        FetchErrorKind::Blocked,
        "WAF block (cloudflare) detected on mid-response CDP drop",
        String::new(),
    )
    .with_status(403)
    .with_waf_vendor(WafVendor::Cloudflare)));
    let chrome = Arc::new(Routes {
        plain: Arc::new(Mutex::new(0)),
        cloudflare: Arc::new(Mutex::new(0)),
    });
    let ladder = BrowserLadder::with_fallback(primary.clone(), "obscura", chrome.clone(), "chrome");
    let page = ladder
        .fetch("https://stackoverflow.com/questions/1", false)
        .await
        .expect("Cloudflare drop on Obscura must fall back to Chrome");
    assert!(page.success());
    assert_eq!(*primary.calls.lock().await, 1);
    assert_eq!(
        *chrome.cloudflare.lock().await,
        1,
        "fallback must invoke fetch_cloudflare so Chrome's solver runs"
    );
    assert_eq!(*chrome.plain.lock().await, 0);
    assert_eq!(
        page.protocol.as_deref(),
        Some("CDP; fallback=chrome; reason=blocked; status=403")
    );
}

#[tokio::test]
async fn non_bypassable_waf_error_does_not_fall_back_to_chrome() {
    let primary = Scripted::new(Err(FetchError::new(
        FetchErrorKind::Blocked,
        "WAF block (google) detected on mid-response CDP drop",
        String::new(),
    )
    .with_status(429)
    .with_waf_vendor(WafVendor::Google)));
    let chrome = Arc::new(Routes {
        plain: Arc::new(Mutex::new(0)),
        cloudflare: Arc::new(Mutex::new(0)),
    });
    let ladder = BrowserLadder::with_fallback(primary.clone(), "obscura", chrome.clone(), "chrome");
    let error = ladder
        .fetch("https://example.com/protected", false)
        .await
        .expect_err("non-bypassable WAF must not fall back to Chrome");
    assert_eq!(error.kind, FetchErrorKind::Blocked);
    assert_eq!(error.waf_vendor, Some(WafVendor::Google));
    assert_eq!(*chrome.plain.lock().await, 0);
    assert_eq!(*chrome.cloudflare.lock().await, 0);
}

#[tokio::test]
async fn browser_ladder_escalates_on_zero_width_empty_page() {
    let zw =
        "<html><body><div>\u{200b}\u{200c}\u{200d}\u{feff}\u{2060}\u{180e}</div></body></html>"
            .as_bytes()
            .to_vec();
    let primary = Scripted::new(Ok((200, zw)));
    let fallback = Scripted::new(Ok((200, article())));
    let ladder =
        BrowserLadder::with_fallback(primary.clone(), "obscura", fallback.clone(), "chrome");
    let page = ladder.fetch("https://example.com/zw", false).await.unwrap();
    assert!(page.success());
    let note = fallback_note(&page).expect("zero-width page must escalate to chrome");
    assert_eq!(note.browser, "chrome");
    assert_eq!(note.reason, FallbackReason::ThinContent);
    assert_eq!(*fallback.calls.lock().await, 1);
}

#[tokio::test]
async fn browser_ladder_escalates_on_render_failed_page_and_error() {
    let err_page = b"<html><body><h1>Application error</h1>\
        <p>TypeError: Cannot read properties of null (reading 'root')</p></body></html>"
        .to_vec();
    let primary = Scripted::new(Ok((200, err_page)));
    let fallback = Scripted::new(Ok((200, article())));
    let ladder =
        BrowserLadder::with_fallback(primary.clone(), "obscura", fallback.clone(), "chrome");
    let page = ladder
        .fetch("https://example.com/err", false)
        .await
        .unwrap();
    assert!(page.success());
    let note = fallback_note(&page).expect("error screen must escalate to chrome");
    assert_eq!(note.browser, "chrome");
    assert_eq!(note.reason, FallbackReason::Error);
    assert_eq!(*fallback.calls.lock().await, 1);

    // Also escalate when primary returns `Err(FetchErrorKind::RenderFailed)` directly.
    let primary_err = Scripted::new(Err(failure(FetchErrorKind::RenderFailed)));
    let fallback_ok = Scripted::new(Ok((200, article())));
    let ladder =
        BrowserLadder::with_fallback(primary_err, "obscura", fallback_ok.clone(), "chrome");
    let page = ladder
        .fetch("https://example.com/exc", false)
        .await
        .unwrap();
    assert!(page.success());
    let note = fallback_note(&page).expect("RenderFailed error must escalate to chrome");
    assert_eq!(note.browser, "chrome");
    assert_eq!(note.reason, FallbackReason::Error);
    assert_eq!(*fallback_ok.calls.lock().await, 1);
}

#[tokio::test]
async fn fetcher_attaches_thin_content_warning_only_for_thin_pages() {
    let tagline =
        b"<html><body><h1>Acme</h1><p>Build fast, ship faster.</p></body></html>".to_vec();
    let browser_thin = Scripted::new(Ok((200, tagline)));
    let client = HttpClient::new(HttpOptions {
        direct: true,
        ..Default::default()
    })
    .unwrap();
    let fetcher = Fetcher::new(client.clone(), FetchOptions::default()).with_browser(browser_thin);
    let resp = fetcher
        .fetch(
            HttpRequest::get("https://example.com/tagline"),
            FetchTier::Browser,
        )
        .await
        .unwrap();
    assert_eq!(resp.warnings, vec!["thin_content"]);

    let browser_article = Scripted::new(Ok((200, article())));
    let fetcher = Fetcher::new(client, FetchOptions::default()).with_browser(browser_article);
    let resp = fetcher
        .fetch(
            HttpRequest::get("https://example.com/article"),
            FetchTier::Browser,
        )
        .await
        .unwrap();
    assert!(resp.warnings.is_empty());
}
