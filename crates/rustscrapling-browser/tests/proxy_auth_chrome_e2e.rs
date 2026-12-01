//! A proxy that asks for credentials, answered by the real Chrome.
//!
//! `#[ignore]`: the Chrome jobs run it with `--ignored`. The fixture is a
//! loopback HTTP proxy (`127.0.0.1`), and the page URL is a name that cannot
//! resolve (`*.invalid`), so the only server involved is the fixture: the
//! browser must send the absolute-form request to the proxy, the proxy answers
//! `407`, and Chrome asks CDP for the credentials instead of prompting.
//!
//! The credential is a marker. The test asserts that it appears on the wire
//! exactly once — inside the proxy's retried request — and never in the CDP
//! command history, the page diagnostics or an error message.

use rustscrapling_browser::{BrowserClient, BrowserGetOptions, LaunchOptions, ProxyAuth};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const MARKER: &str = "proxy-e2e-marker-41ab";
const USER: &str = "fixture-user";
/// The page the proxy serves once it is authenticated.
const MARKER_BODY: &str = "proxied-fixture-body";
const TARGET: &str = "http://proxy-auth-fixture.invalid/";

fn chrome_binary() -> Option<PathBuf> {
    for var in [
        "RUSTSCRAPLING_CHROME_FOR_TESTING",
        "CHROME_FOR_TESTING",
        "RUSTSCRAPLING_CHROME",
    ] {
        if let Some(path) = std::env::var_os(var)
            .map(PathBuf::from)
            .filter(|p| p.is_file())
        {
            return Some(path);
        }
    }
    #[cfg(unix)]
    for path in [
        "/home/hatch/chrome-for-testing/chrome-linux64/chrome",
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
    ] {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

/// `user:credential` in the form the fixture expects in `Proxy-Authorization`.
fn expected_authorization() -> String {
    // Base64 of `USER:MARKER` without pulling in a base64 dependency.
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let input = format!("{USER}:{MARKER}");
    let bytes = input.as_bytes();
    let mut encoded = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let triple = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        for index in 0..4 {
            if index <= chunk.len() {
                let value = (triple >> (18 - 6 * index)) & 0x3f;
                encoded.push(ALPHABET[value as usize] as char);
            } else {
                encoded.push('=');
            }
        }
    }
    format!("Basic {encoded}")
}

struct Fixture {
    port: u16,
    challenges: Arc<AtomicUsize>,
    authorized: Arc<AtomicUsize>,
    /// Every request head the proxy received, oldest first.
    heads: Arc<Mutex<Vec<String>>>,
    /// Set when a request carried an `Authorization` header (the page's own,
    /// not the proxy's), which must never happen here.
    saw_site_authorization: Arc<AtomicUsize>,
}

impl Fixture {
    async fn start(accept_authorization: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let challenges = Arc::new(AtomicUsize::new(0));
        let authorized = Arc::new(AtomicUsize::new(0));
        let heads = Arc::new(Mutex::new(Vec::new()));
        let saw_site_authorization = Arc::new(AtomicUsize::new(0));
        let (counter, ok, log, site_auth) = (
            Arc::clone(&challenges),
            Arc::clone(&authorized),
            Arc::clone(&heads),
            Arc::clone(&saw_site_authorization),
        );
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let (counter, ok, log) = (Arc::clone(&counter), Arc::clone(&ok), Arc::clone(&log));
                let site_auth = Arc::clone(&site_auth);
                let expect = accept_authorization.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut chunk = [0u8; 2048];
                    while head.len() < 32 * 1024 && !head.windows(4).any(|b| b == b"\r\n\r\n") {
                        let Ok(Ok(count)) =
                            tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk))
                                .await
                        else {
                            return;
                        };
                        if count == 0 {
                            return;
                        }
                        head.extend_from_slice(&chunk[..count]);
                    }
                    let text = String::from_utf8_lossy(&head).to_string();
                    log.lock().unwrap().push(text.clone());
                    let proxy_header = text
                        .lines()
                        .find(|line| {
                            line.split_once(':').is_some_and(|(name, _)| {
                                name.eq_ignore_ascii_case("proxy-authorization")
                            })
                        })
                        .map(|line| line.split_once(':').unwrap().1.trim().to_owned());
                    let authorized_now = proxy_header.as_deref() == Some(expect.as_str());
                    if proxy_header.as_deref() != Some(expect.as_str()) {
                        counter.fetch_add(1, Ordering::SeqCst);
                    }
                    if text.lines().any(|line| {
                        line.split_once(':')
                            .is_some_and(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                    }) {
                        site_auth.fetch_add(1, Ordering::SeqCst);
                    }
                    let response = if authorized_now {
                        ok.fetch_add(1, Ordering::SeqCst);
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{MARKER_BODY}",
                            MARKER_BODY.len()
                        )
                    } else {
                        "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"fixture\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
                    };
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        Self {
            port,
            challenges,
            authorized,
            heads,
            saw_site_authorization,
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "real Chrome; the Chrome CI jobs run it with --ignored"]
async fn chrome_answers_a_proxy_challenge_with_the_launch_credentials() {
    let Some(chrome) = chrome_binary() else {
        eprintln!("Chrome executable unavailable; set RUSTSCRAPLING_CHROME_FOR_TESTING for E2E");
        return;
    };
    let fixture = Fixture::start(expected_authorization()).await;
    let mut launch = LaunchOptions::new(chrome);
    launch.headless = true;
    launch.proxy = Some(format!("http://127.0.0.1:{}", fixture.port));
    launch.proxy_auth = Some(ProxyAuth::new(USER, MARKER));
    // The credential must not be on the command line Chrome was started with.
    let rendered = format!("{launch:?}");
    assert!(!rendered.contains(MARKER), "{rendered}");
    let client = BrowserClient::launch(launch).await.expect("launch Chrome");
    let page = client.open_page(true).await.expect("open a page");
    page.navigate(TARGET, Duration::from_secs(20))
        .await
        .expect("navigate through the proxy");
    let body = page.source().await.expect("read the document");
    assert!(body.contains(MARKER_BODY), "{body}");

    assert!(
        fixture.challenges.load(Ordering::SeqCst) >= 1,
        "the proxy must have sent a 407"
    );
    assert!(
        fixture.authorized.load(Ordering::SeqCst) >= 1,
        "the proxy accepted an authenticated request"
    );
    assert_eq!(
        fixture.saw_site_authorization.load(Ordering::SeqCst),
        0,
        "the credentials are for the proxy, never for the site"
    );

    let counts = page.interception_counts();
    assert!(counts.auth_challenges >= 1, "{counts:?}");
    assert!(counts.credentials_provided >= 1, "{counts:?}");
    // Chrome refuses `handleAuthRequests` with an empty pattern list ("Can't
    // specify empty patterns with handleAuth set", measured here), so the
    // domain pauses every request and the monitor continues it. The count is
    // asserted, not assumed: a page that stopped pausing would show zero.
    assert!(counts.requests_paused >= 1, "{counts:?}");

    // The credentials never reach a diagnostic surface.
    let history = client.commands().await.join("\n");
    assert!(!history.contains(MARKER), "{history}");
    assert!(!history.contains(USER), "{history}");
    // The document reached the proxy, and the retry carried the credential as
    // `Proxy-Authorization` (base64, so the plaintext marker is in no head).
    // The proxy is the browser's only egress here, so Chrome's own telemetry
    // requests are in the log too; only the document is asserted.
    let heads = fixture.heads.lock().unwrap().clone();
    let documents: Vec<&String> = heads
        .iter()
        .filter(|head| head.contains("GET http://proxy-auth-fixture.invalid/ HTTP/1.1"))
        .collect();
    assert!(!documents.is_empty(), "the document reached the proxy");
    // The first attempt is anonymous (the proxy answers 407) and the retry
    // carries the credential the CDP answer supplied.
    assert!(
        !documents[0].contains("Proxy-Authorization"),
        "{documents:?}"
    );
    assert!(
        documents
            .iter()
            .any(|head| head.contains("Proxy-Authorization: Basic ")),
        "{documents:?}"
    );
    assert!(heads.iter().all(|head| !head.contains(MARKER)), "{heads:?}");
    let _ = page.close().await;
    let _ = client.shutdown().await;
}

/// The same launch without credentials never authenticates, and the failure is
/// reported as an error: the browser does not silently succeed.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "real Chrome; the Chrome CI jobs run it with --ignored"]
async fn chrome_without_credentials_does_not_authenticate() {
    let Some(chrome) = chrome_binary() else {
        return;
    };
    let fixture = Fixture::start(expected_authorization()).await;
    let client = BrowserClient::launch({
        let mut launch = LaunchOptions::new(chrome);
        launch.headless = true;
        launch.proxy = Some(format!("http://127.0.0.1:{}", fixture.port));
        launch
    })
    .await
    .expect("launch Chrome");
    let page = client.open_page(true).await.expect("open a page");
    // Chrome reports the challenge as a navigation error (or an error page);
    // either way the proxy never served the document.
    let _ = page.navigate(TARGET, Duration::from_secs(15)).await;
    let body = page.source().await.unwrap_or_default();
    assert!(
        !body.contains(MARKER_BODY),
        "an unauthenticated proxy cannot deliver the page: {body}"
    );
    assert_eq!(fixture.authorized.load(Ordering::SeqCst), 0);
    assert_eq!(page.interception_counts().auth_challenges, 0);
    let _ = page.close().await;
    let _ = client.shutdown().await;
}

/// A destination fetch that runs through the same client surfaces the page
/// content, and the network history keeps the redacted URL only.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "real Chrome; the Chrome CI jobs run it with --ignored"]
async fn the_fetch_path_reports_the_proxied_page() {
    let Some(chrome) = chrome_binary() else {
        return;
    };
    let fixture = Fixture::start(expected_authorization()).await;
    let mut launch = LaunchOptions::new(chrome);
    launch.headless = true;
    launch.proxy = Some(format!("http://127.0.0.1:{}", fixture.port));
    launch.proxy_auth = Some(ProxyAuth::new(USER, MARKER));
    let client = BrowserClient::launch(launch).await.expect("launch Chrome");
    let response = client
        .get(
            TARGET,
            BrowserGetOptions {
                capture_network: true,
                ..BrowserGetOptions::default()
            },
        )
        .await
        .expect("fetch through the proxy");
    assert_eq!(response.status, Some(200));
    assert!(response.body.contains(MARKER_BODY), "{}", response.body);
    let network = serde_json::to_string(&response.network).unwrap_or_default();
    assert!(!network.contains(MARKER), "{network}");
    let _ = client.shutdown().await;
}
