//! Opt-in Chrome E2E for upstream `block_ads`: the built-in ~3,500-domain list
//! really is applied by a real browser, and a blocked hostname loses its
//! subresource while the page itself still loads.
//!
//! Run only with RUSTSCRAPLING_CHROME_FOR_TESTING=/path/to/chrome and --ignored.
use rustscrapling_browser::{resolve_blocked_domains, BrowserClient, LaunchOptions};
use std::{path::PathBuf, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

/// 1x1 transparent GIF, so `naturalWidth` proves whether the load happened.
const GIF: &[u8] = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff!\xf9\x04\x01\x00\x00\x00\x00,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02D\x01\x00;";

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a dedicated real Chrome binary"]
async fn real_chrome_applies_the_builtin_ad_list() {
    let chrome = PathBuf::from(
        std::env::var_os("RUSTSCRAPLING_CHROME_FOR_TESTING")
            .expect("set RUSTSCRAPLING_CHROME_FOR_TESTING to a real Chrome executable"),
    );
    assert!(chrome.is_file());
    // Both names must reach the same fixture, so an unblocked load is possible:
    // only the blocklist can keep `localhost` from answering.
    let server = TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = server.local_addr().unwrap().port();
    let server_task = tokio::spawn(async move {
        while let Ok((mut connection, _)) = server.accept().await {
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buffer = [0u8; 2048];
                while request.len() < 8192 && !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let Ok(Ok(count)) =
                        tokio::time::timeout(Duration::from_secs(3), connection.read(&mut buffer))
                            .await
                    else {
                        return;
                    };
                    if count == 0 {
                        return;
                    }
                    request.extend_from_slice(&buffer[..count]);
                }
                let head = String::from_utf8_lossy(&request);
                let (status, content_type, body): (&str, &str, Vec<u8>) = if head
                    .starts_with("GET / ")
                {
                    let page = format!(
                        "<html><body><h1>ad fixture</h1>\
                         <img id=control src=\"http://127.0.0.1:{port}/control.gif\">\
                         <img id=ad src=\"http://localhost:{port}/ad.gif\"></body></html>"
                    );
                    ("200 OK", "text/html; charset=utf-8", page.into_bytes())
                } else if head.starts_with("GET /control.gif ") || head.starts_with("GET /ad.gif ")
                {
                    ("200 OK", "image/gif", GIF.to_vec())
                } else {
                    ("404 Not Found", "text/plain", b"missing".to_vec())
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = connection.write_all(response.as_bytes()).await;
                let _ = connection.write_all(&body).await;
                let _ = connection.flush().await;
                let _ = connection.shutdown().await;
            });
        }
    });

    let mut launch = LaunchOptions::new(chrome);
    // A deterministic loopback E2E must not inherit the desktop proxy policy.
    launch.extra_args.push("--no-proxy-server".into());
    let browser = BrowserClient::launch(launch).await.unwrap();
    let page = browser.open_page(false).await.unwrap();
    // The caller's own list is unioned with the built-in ad domains, exactly as
    // upstream's `PlaywrightConfig.__post_init__` does.
    let blocked = resolve_blocked_domains(Some(&["localhost".to_owned()]), true);
    assert!(blocked.len() > 3000);
    page.set_blocked_domains(&blocked).await.unwrap();
    page.navigate(
        &format!("http://127.0.0.1:{port}/"),
        Duration::from_secs(30),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let widths = page
        .evaluate(
            "[document.getElementById('control').naturalWidth, \
              document.getElementById('ad').naturalWidth]",
        )
        .await
        .unwrap();
    assert_eq!(
        widths,
        serde_json::json!([1, 0]),
        "the control image loads, the blocked hostname does not: {widths}"
    );
    let _ = page.close().await;
    let _ = browser.shutdown().await;
    server_task.abort();
}
