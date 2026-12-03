//! The browser header set the static client puts on the wire.
//!
//! The G-04 429 diagnosis separated headers from TLS: this client and the
//! pinned upstream send the same navigation headers (upstream additionally
//! sends `cache-control: max-age=0` through curl_cffi), and a curl_cffi
//! request with this exact header set succeeds while the wreq TLS fingerprint
//! does not. This test keeps the header side of that evidence from regressing;
//! the TLS side is a dependency issue and lives in docs/DECISIONS.md.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustscrapling_http::fetcher::{Fetcher, RequestArgs};
use rustscrapling_http::{HttpClient, HttpOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn recording_server(requests: Arc<Mutex<Vec<String>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let requests = requests.clone();
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let read = match socket.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(read) => read,
                    };
                    buffer.extend_from_slice(&chunk[..read]);
                    if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                requests
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buffer).into_owned());
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
                let _ = socket.shutdown().await;
            });
        }
    });
    format!("http://{address}/")
}

fn headers(request: &str) -> BTreeMap<String, String> {
    request
        .lines()
        .skip(1)
        .take_while(|line| !line.is_empty())
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        })
        .collect()
}

#[tokio::test]
async fn the_fetcher_sends_the_upstream_navigation_headers() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let base = recording_server(requests.clone()).await;
    Fetcher::get(&base, RequestArgs::default()).await.unwrap();
    let sent = headers(&requests.lock().unwrap()[0]);

    assert_eq!(sent["accept-language"], "en-US,en;q=0.9");
    assert_eq!(sent["accept-encoding"], "gzip, deflate, br, zstd");
    assert_eq!(sent["sec-ch-ua-mobile"], "?0");
    assert_eq!(sent["sec-fetch-site"], "none");
    assert_eq!(sent["sec-fetch-mode"], "navigate");
    assert_eq!(sent["sec-fetch-user"], "?1");
    assert_eq!(sent["sec-fetch-dest"], "document");
    assert_eq!(sent["upgrade-insecure-requests"], "1");
    assert_eq!(sent["priority"], "u=0, i");
    assert_eq!(sent["referer"], "https://www.google.com/");
    assert!(sent["user-agent"].contains("Chrome/149"));
    assert!(sent["sec-ch-ua"].contains("Google Chrome"));
}

#[tokio::test]
async fn the_direct_client_uses_the_configured_profile_headers() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let base = recording_server(requests.clone()).await;
    let client = HttpClient::new(HttpOptions {
        direct: true,
        retries: 0,
        timeout: Duration::from_secs(5),
        ..HttpOptions::default()
    })
    .unwrap();
    client.get(base).await.unwrap();
    let sent = headers(&requests.lock().unwrap()[0]);
    assert_eq!(sent["accept-language"], "en-US,en;q=0.9");
    // The default profile is upstream's `chrome` alias (#40).
    assert!(sent["user-agent"].contains("Chrome/149"));
    // Only the upstream-compatible `Fetcher` sends upstream's Google referer
    // (D-051).
    assert!(!sent.contains_key("referer"));
    assert!(sent["sec-ch-ua"].contains("Google Chrome"));
}

#[tokio::test]
async fn disabling_stealthy_headers_removes_the_browser_set() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let base = recording_server(requests.clone()).await;
    Fetcher::get(&base, RequestArgs::default().without_stealthy_headers())
        .await
        .unwrap();
    let sent = headers(&requests.lock().unwrap()[0]);
    assert!(!sent.contains_key("accept-language"));
    assert!(!sent.contains_key("sec-ch-ua"));
    assert!(!sent.contains_key("referer"));
}
