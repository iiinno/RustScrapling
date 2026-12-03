//! 実 Chrome で、別サイトの iframe(out-of-process iframe)がページと同じ
//! User-Agent を名乗ることを確かめる E2E(D-040)。
//!
//! `Emulation.setUserAgentOverride` は送ったセッションにしか効かない。
//! Cloudflare の Turnstile は別プロセスの iframe なので、ページだけを上書きすると
//! iframe には `HeadlessChrome/` が残り、managed challenge は押下を何度でも拒んだ。
//! この試験は、iframe の `navigator.userAgent` と UA-CH がページと一致し、
//! 高エントロピー値(`fullVersionList`)が空でないことを読み戻す。
//!
//! 外部ネットワークへは出ない(127.0.0.1 と localhost のみ)。`--ignored` で実行する。

use std::path::PathBuf;
use std::time::Duration;

use rustscrapling_browser::{BrowserClient, LaunchOptions, PageSettings};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn chrome_binary() -> PathBuf {
    let path = PathBuf::from(
        std::env::var_os("RUSTSCRAPLING_CHROME_FOR_TESTING")
            .expect("set RUSTSCRAPLING_CHROME_FOR_TESTING to a real Chrome executable"),
    );
    assert!(path.is_file(), "{} is not a file", path.display());
    path
}

/// ページ(127.0.0.1)は別サイト(localhost)の iframe を埋め込み、iframe は
/// 自分の値を `postMessage` で親へ返す。サイトが違うので iframe は別プロセスになる。
async fn serve() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buffer = [0u8; 2048];
                while request.len() < 8192 && !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let Ok(Ok(count)) =
                        tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buffer))
                            .await
                    else {
                        return;
                    };
                    if count == 0 {
                        return;
                    }
                    request.extend_from_slice(&buffer[..count]);
                }
                let head = String::from_utf8_lossy(&request).into_owned();
                let body = if head.starts_with("GET /child") {
                    "<script>(async () => { const d = navigator.userAgentData; \
                     const high = await d.getHighEntropyValues(['fullVersionList']); \
                     parent.postMessage({ua: navigator.userAgent, \
                     brands: d.brands.map((b) => b.brand + '/' + b.version), \
                     full: high.fullVersionList.map((b) => b.brand + '/' + b.version)}, '*'); \
                     })();</script>"
                        .to_owned()
                } else {
                    format!(
                        "<html><body><pre id=\"out\">pending</pre>\
                         <script>addEventListener('message', (e) => {{ \
                         document.getElementById('out').textContent = JSON.stringify(e.data); }});\
                         </script><iframe src=\"http://localhost:{port}/child\"></iframe>\
                         </body></html>"
                    )
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.flush().await;
                let _ = stream.shutdown().await;
            });
        }
    });
    port
}

const PAGE_PROBE: &str = r#"(async () => {
  const d = navigator.userAgentData;
  const high = await d.getHighEntropyValues(['fullVersionList']);
  return {
    ua: navigator.userAgent,
    brands: d.brands.map((b) => b.brand + '/' + b.version),
    full: high.fullVersionList.map((b) => b.brand + '/' + b.version),
  };
})()"#;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a dedicated real Chrome binary"]
async fn an_out_of_process_iframe_claims_the_page_user_agent() {
    let chrome = chrome_binary();
    let port = serve().await;
    let mut launch = LaunchOptions::new(chrome.clone());
    launch.headless = true;
    launch.extra_args = rustscrapling_browser::upstream_launch_args(true);
    launch.extra_args.push("--no-proxy-server".into());
    if std::env::var_os("RUSTSCRAPLING_CHROME_TEST_NO_SANDBOX").is_some() {
        launch.extra_args.push("--no-sandbox".into());
    }
    let browser = BrowserClient::launch(launch)
        .await
        .unwrap_or_else(|error| panic!("launch {}: {error}", chrome.display()));
    let page = browser.open_page(false).await.expect("open page");
    // The product's headless default: no caller User-Agent, so the build's
    // own agent is renamed from `HeadlessChrome/`.
    page.apply_settings(&PageSettings {
        headless: true,
        ..PageSettings::default()
    })
    .await
    .expect("apply settings");
    page.navigate(
        &format!("http://127.0.0.1:{port}/"),
        Duration::from_secs(20),
    )
    .await
    .expect("navigate");

    let mut child = Value::Null;
    for _ in 0..50 {
        let text = page
            .evaluate("document.getElementById('out').textContent")
            .await
            .expect("read the iframe report");
        if let Some(text) = text.as_str().filter(|text| *text != "pending") {
            child = serde_json::from_str(text).expect("iframe report is JSON");
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(!child.is_null(), "the iframe never reported");
    let main = page.evaluate(PAGE_PROBE).await.expect("page probe");

    let main_agent = main["ua"].as_str().expect("page agent");
    assert!(!main_agent.contains("Headless"), "{main_agent}");
    assert_eq!(child["ua"], main["ua"], "iframe {child} vs page {main}");
    assert_eq!(child["brands"], main["brands"]);
    assert_eq!(child["full"], main["full"]);
    assert!(
        main["full"].as_array().is_some_and(|full| !full.is_empty()),
        "fullVersionList must not be emptied: {main}"
    );
    browser.shutdown().await.expect("shutdown");
}
