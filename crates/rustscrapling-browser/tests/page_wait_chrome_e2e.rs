//! Opt-in real Chrome test of the post-load waits (#38): a page rendered by
//! its own script after the load is read once it rendered, on the same page.
//! Run with RUSTSCRAPLING_CHROME_FOR_TESTING=/path/to/chrome and --ignored.
use rustscrapling_browser::{BrowserClient, BrowserGetOptions, LaunchOptions, PageWait};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// `/app` renders `/data` after the load; `/late` shows `#done` after 1.5 s
/// without any request. Counts navigations of `/app`.
async fn serve(app_hits: Arc<AtomicUsize>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let hits = Arc::clone(&app_hits);
            tokio::spawn(async move {
                let mut buffer = [0u8; 4096];
                let read = socket.read(&mut buffer).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                let path = request.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let (kind, body) = match path.as_str() {
                    "/app" => {
                        hits.fetch_add(1, Ordering::SeqCst);
                        (
                            "text/html",
                            "<html><body><div id=root>Loading</div><script>\
                             fetch('/data').then(r=>r.text()).then(t=>{\
                             document.getElementById('root').textContent=t;});\
                             </script></body></html>"
                                .to_owned(),
                        )
                    }
                    "/navapp" => {
                        hits.fetch_add(1, Ordering::SeqCst);
                        (
                            "text/html",
                            format!(
                                "<html><body><nav>{}</nav><main id=root>Loading</main><script>\
                                 setTimeout(()=>fetch('/data').then(r=>r.text()).then(t=>{{\
                                 document.getElementById('root').textContent=t;}}),1000);\
                                 </script></body></html>",
                                "<a href=/x>Navigation link text</a> ".repeat(12)
                            ),
                        )
                    }
                    "/turnstileapp" => {
                        hits.fetch_add(1, Ordering::SeqCst);
                        // An ordinary page that loads Turnstile in its head
                        // (scrapingcourse.com). The source names the
                        // Turnstile script, so it reads as an embedded
                        // challenge; the path keeps it on this server.
                        (
                            "text/html",
                            "<html><head><script src=\"/challenges.cloudflare.com/turnstile/v0/api.js\" \
                             async defer></script></head><body><main id=root>Loading</main><script>\
                             fetch('/data').then(r=>r.text()).then(t=>{\
                             document.getElementById('root').textContent=t;});\
                             </script></body></html>"
                                .to_owned(),
                        )
                    }
                    "/data" => {
                        tokio::time::sleep(Duration::from_millis(1500)).await;
                        ("text/plain", "Rendered after the load: ".repeat(10))
                    }
                    "/late" => (
                        "text/html",
                        "<html><body><p>Waiting for the late element to be added by the page script, which takes a while.</p><p>This paragraph keeps the page above the thin-page threshold so only wait_selector waits.</p><script>setTimeout(()=>{\
                         const d=document.createElement('div');d.id='done';\
                         d.textContent='Late content';document.body.appendChild(d);},1500);\
                         </script></body></html>"
                            .to_owned(),
                    ),
                    "/delayed10s" => {
                        hits.fetch_add(1, Ordering::SeqCst);
                        (
                            "text/html",
                            format!(
                                "<html><body><header><h1>Quotes to Scrape</h1></header>                                 <main id=root>Loading quotes...</main><script>                                 setTimeout(()=>{{document.getElementById('root').textContent={:?};}},10000);                                 </script></body></html>",
                                "Delayed quote rendered after ten seconds. ".repeat(10)
                            ),
                        )
                    }
                    _ => ("text/plain", String::new()),
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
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

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires an explicitly configured Chrome for Testing binary"]
async fn a_javascript_shell_is_read_after_it_rendered_on_the_same_page() {
    let hits = Arc::new(AtomicUsize::new(0));
    let base = serve(Arc::clone(&hits)).await;
    let browser = chrome().await;
    let response = browser
        .get(&format!("{base}/app"), BrowserGetOptions::default())
        .await
        .unwrap();
    assert!(
        response.body.contains("Rendered after the load"),
        "{}",
        response.body
    );
    assert_eq!(response.status, Some(200));
    // Waited on the page that was navigated, not on a second navigation.
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    browser.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires an explicitly configured Chrome for Testing binary"]
async fn wait_selector_waits_for_an_element_added_without_a_request() {
    let base = serve(Arc::new(AtomicUsize::new(0))).await;
    let browser = chrome().await;
    let options = BrowserGetOptions {
        wait: PageWait {
            wait_selector: Some("#done".into()),
            ..PageWait::default()
        },
        ..BrowserGetOptions::default()
    };
    let response = browser.get(&format!("{base}/late"), options).await.unwrap();
    // The element itself, not the script text that creates it.
    assert!(
        response
            .body
            .contains("<div id=\"done\">Late content</div>"),
        "{}",
        response.body
    );
    browser.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires an explicitly configured Chrome for Testing binary"]
async fn an_empty_main_region_is_waited_for_even_behind_long_navigation() {
    // The navigation alone is over the thin-page threshold; the main region
    // fills two and a half seconds after the load, after the network was
    // already idle for a second.
    let hits = Arc::new(AtomicUsize::new(0));
    let base = serve(Arc::clone(&hits)).await;
    let browser = chrome().await;
    let response = browser
        .get(&format!("{base}/navapp"), BrowserGetOptions::default())
        .await
        .unwrap();
    assert!(
        response.body.contains("Rendered after the load"),
        "{}",
        response.body
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    browser.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires an explicitly configured Chrome for Testing binary"]
async fn a_page_that_only_loads_turnstile_is_still_waited_for() {
    let hits = Arc::new(AtomicUsize::new(0));
    let base = serve(Arc::clone(&hits)).await;
    let browser = chrome().await;
    let response = browser
        .get(
            &format!("{base}/turnstileapp"),
            BrowserGetOptions::default(),
        )
        .await
        .unwrap();
    assert!(
        response.body.contains("Rendered after the load"),
        "{}",
        response.body
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    browser.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires an explicitly configured Chrome for Testing binary"]
async fn a_ten_second_delayed_js_page_is_waited_for_via_timer_activity() {
    let hits = Arc::new(AtomicUsize::new(0));
    let base = serve(Arc::clone(&hits)).await;
    let browser = chrome().await;
    let response = browser
        .get(&format!("{base}/delayed10s"), BrowserGetOptions::default())
        .await
        .unwrap();
    assert!(
        response
            .body
            .contains("Delayed quote rendered after ten seconds."),
        "{}",
        response.body
    );
    assert_eq!(response.status, Some(200));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    browser.shutdown().await.unwrap();
}
