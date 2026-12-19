//! Opt-in real Chrome test that a fetched page stops running once its fetch is
//! over, and that leaving it does not leak into the next fetch (D-066).
//! Run with RUSTSCRAPLING_CHROME_FOR_TESTING=/path/to/chrome and --ignored.
use rustscrapling_browser::{BrowserClient, BrowserError, BrowserGetOptions, LaunchOptions};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const TICKING: &str = "<html><body><p>Ticking page</p>\
     <script>setInterval(()=>fetch('/tick'),30);</script>";

/// `/ticking` calls `/tick` for as long as its scripts run. `/stuck` does the
/// same but never finishes its document, so its navigation times out.
async fn serve(ticks: Arc<AtomicUsize>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let ticks = Arc::clone(&ticks);
            tokio::spawn(async move {
                let mut buffer = [0u8; 4096];
                let read = socket.read(&mut buffer).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                let path = request.split_whitespace().nth(1).unwrap_or("/");
                let (status, body) = match path {
                    "/ticking" | "/stuck" => ("200 OK", TICKING.to_owned()),
                    "/second" => (
                        "404 Not Found",
                        format!("<p>{}</p>", "Second page. ".repeat(40)),
                    ),
                    "/tick" => {
                        ticks.fetch_add(1, Ordering::SeqCst);
                        ("200 OK", String::new())
                    }
                    _ => ("200 OK", String::new()),
                };
                let length = body.len() + if path == "/stuck" { 1 } else { 0 };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/html\r\n\
                     Content-Length: {length}\r\nConnection: close\r\n\r\n{body}"
                );
                let _ = socket.write_all(response.as_bytes()).await;
                if path == "/stuck" {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                }
            });
        }
    });
    base
}

async fn chrome() -> BrowserClient {
    let chrome = PathBuf::from(
        std::env::var_os("RUSTSCRAPLING_CHROME_FOR_TESTING")
            .expect("set RUSTSCRAPLING_CHROME_FOR_TESTING to an existing Chrome binary"),
    );
    let mut options = LaunchOptions::new(chrome);
    options.extra_args.push("--no-proxy-server".into());
    options.extra_args.push("--password-store=basic".into());
    if std::env::var_os("RUSTSCRAPLING_CHROME_TEST_NO_SANDBOX").is_some() {
        options.extra_args.push("--no-sandbox".into());
    }
    BrowserClient::launch(options).await.unwrap()
}

/// The page ran, and stops within a second of its fetch ending.
async fn assert_page_stopped(ticks: &AtomicUsize) {
    assert!(ticks.load(Ordering::SeqCst) > 0, "the page never ran");
    tokio::time::sleep(Duration::from_secs(1)).await;
    let settled = ticks.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        ticks.load(Ordering::SeqCst),
        settled,
        "the fetched page still sends requests"
    );
}

/// The tab still serves a fetch, and only that fetch is in its result.
async fn assert_second_fetch_is_clean(browser: &BrowserClient, base: &str) {
    let url = format!("{base}/second");
    let second = browser
        .get(&url, BrowserGetOptions::default())
        .await
        .unwrap();
    assert_eq!(second.status, Some(404));
    assert_eq!(second.final_url, url);
    assert!(second.body.contains("Second page."), "{}", second.body);
    let foreign: Vec<_> = second
        .network
        .iter()
        .filter(|entry| entry.url != url && !entry.url.ends_with("/favicon.ico"))
        .map(|entry| entry.url.as_str())
        .collect();
    assert!(foreign.is_empty(), "{foreign:?}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires an explicitly configured Chrome for Testing binary"]
async fn a_fetched_page_stops_running_and_the_next_fetch_is_clean() {
    let ticks = Arc::new(AtomicUsize::new(0));
    let base = serve(Arc::clone(&ticks)).await;
    let browser = chrome().await;
    let url = format!("{base}/ticking");

    let first = browser
        .get(&url, BrowserGetOptions::default())
        .await
        .unwrap();
    assert_eq!(first.final_url, url);
    assert!(first.body.contains("Ticking page"));
    assert_page_stopped(&ticks).await;

    // Back to back: the second fetch starts while the tab is being parked.
    for _ in 0..5 {
        browser
            .get(&url, BrowserGetOptions::default())
            .await
            .unwrap();
        assert_second_fetch_is_clean(&browser, &base).await;
    }
    browser.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires an explicitly configured Chrome for Testing binary"]
async fn a_failed_fetch_stops_its_page_but_keeps_the_observed_document() {
    let ticks = Arc::new(AtomicUsize::new(0));
    let base = serve(Arc::clone(&ticks)).await;
    let browser = chrome().await;
    let url = format!("{base}/stuck");
    let options = BrowserGetOptions {
        navigation_timeout: Duration::from_secs(1),
        ..BrowserGetOptions::default()
    };

    let error = browser.get(&url, options).await.unwrap_err();
    assert!(matches!(error, BrowserError::Timeout(_)), "{error:?}");
    let observed = browser.last_observed_document(&url).await.unwrap();
    assert_eq!(observed.url, url);
    assert_eq!(observed.status, Some(200));
    assert!(observed.body.unwrap().contains("Ticking page"));
    assert_page_stopped(&ticks).await;
    assert_second_fetch_is_clean(&browser, &base).await;
    browser.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires an explicitly configured Chrome for Testing binary"]
async fn a_cancelled_fetch_stops_its_page() {
    let ticks = Arc::new(AtomicUsize::new(0));
    let base = serve(Arc::clone(&ticks)).await;
    let browser = chrome().await;
    let url = format!("{base}/stuck");

    let fetch = browser.get(&url, BrowserGetOptions::default());
    assert!(tokio::time::timeout(Duration::from_secs(3), fetch)
        .await
        .is_err());
    assert_page_stopped(&ticks).await;
    assert_second_fetch_is_clean(&browser, &base).await;
    browser.shutdown().await.unwrap();
}
