//! Plan 7.1 / G-11 / D-023: hostile responses stay inside the configured
//! memory and time budgets and end in typed errors.
//!
//! Every server here is a raw TCP listener on loopback, so the bytes on the
//! wire (huge header blocks, endless redirects, compression bombs, broken
//! chunk framing, stalled bodies) are exactly what the test describes and no
//! external network is involved.

use rustscrapling_http::{ErrorKind, HttpClient, HttpError, HttpOptions};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Accept any number of connections, read the request head, then hand the
/// socket to `handler`, which writes whatever the test needs.
async fn raw_server<F, Fut>(handler: F) -> String
where
    F: Fn(TcpStream) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                let mut buffer = [0u8; 8192];
                if socket.read(&mut buffer).await.is_err() {
                    return;
                }
                (*handler)(socket).await;
            });
        }
    });
    format!("http://{address}")
}

fn options() -> HttpOptions {
    HttpOptions {
        direct: true,
        impersonate: None,
        retries: 0,
        ..HttpOptions::default()
    }
}

fn is_typed_failure(error: &HttpError) -> bool {
    matches!(
        error.kind,
        ErrorKind::Transport | ErrorKind::InvalidRequest | ErrorKind::Timeout
    )
}

/// A response that decodes to 8 MiB of zeros, far past the 64 KiB limit.
fn payload(encoding: &str, body: &[u8]) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 200 OK\r\nContent-Encoding: {encoding}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}

const GZIP_BOMB: &[u8] = include_bytes!("data/gzip_bomb.bin");
const BROTLI_BOMB: &[u8] = include_bytes!("data/brotli_bomb.bin");
const ZSTD_BOMB: &[u8] = include_bytes!("data/zstd_bomb.bin");

const BOMBS: [(&str, &[u8]); 3] = [
    ("gzip", GZIP_BOMB),
    ("br", BROTLI_BOMB),
    ("zstd", ZSTD_BOMB),
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_response_headers_are_typed_errors() {
    // 4 MiB in a single header field, with no end of headers in sight.
    let base = raw_server(|mut socket| async move {
        let _ = socket.write_all(b"HTTP/1.1 200 OK\r\n").await;
        let _ = socket.write_all(b"X-Huge: ").await;
        let chunk = vec![b'a'; 32 * 1024];
        for _ in 0..128 {
            if socket.write_all(&chunk).await.is_err() {
                return;
            }
        }
        let _ = socket.write_all(b"\r\nContent-Length: 0\r\n\r\n").await;
    })
    .await;
    let client = HttpClient::new(HttpOptions {
        timeout: Duration::from_secs(10),
        ..options()
    })
    .unwrap();
    let started = Instant::now();
    let error = client.get(base).await.expect_err("4 MiB of headers");
    assert!(is_typed_failure(&error), "{error}");
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");
}

#[tokio::test]
async fn redirect_chain_length_is_capped_with_a_typed_error() {
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    let base = raw_server(move |mut socket| {
        let counter = Arc::clone(&counter);
        async move {
            counter.fetch_add(1, Ordering::SeqCst);
            let redirect = b"HTTP/1.1 302 Found\r\nLocation: /next\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = socket.write_all(redirect).await;
        }
    })
    .await;
    // `safe` redirects walk the chain themselves so every hop can be checked;
    // the allowlist makes the loopback target acceptable and lets the hop cap
    // be the error under test.
    let client = HttpClient::new(HttpOptions {
        follow_redirects: true,
        safe_redirects: true,
        max_redirects: Some(3),
        block_internal_destinations: true,
        allowed_internal_hosts: vec!["127.0.0.1".into()],
        ..options()
    })
    .unwrap();
    let started = Instant::now();
    let error = client
        .get(format!("{base}/start"))
        .await
        .expect_err("the chain never ends");
    let message = error.to_string();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(message.contains("maximum of 3 redirects"), "{message}");
    assert_eq!(hits.load(Ordering::SeqCst), 4);
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");

    // The transport's own redirect policy has the same bound when the client
    // does not walk the chain itself.
    let client = HttpClient::new(HttpOptions {
        follow_redirects: true,
        max_redirects: Some(2),
        ..options()
    })
    .unwrap();
    let error = client
        .get(format!("{base}/start"))
        .await
        .expect_err("the transport caps the chain too");
    assert!(is_typed_failure(&error), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compression_bombs_are_stopped_by_the_body_limit() {
    for (encoding, body) in BOMBS {
        let response = payload(encoding, body);
        let base = raw_server(move |mut socket| {
            let response = response.clone();
            async move {
                let _ = socket.write_all(&response).await;
            }
        })
        .await;
        let client = HttpClient::new(HttpOptions {
            max_body_bytes: 64 * 1024,
            timeout: Duration::from_secs(20),
            ..options()
        })
        .unwrap();
        let started = Instant::now();
        let error = client
            .get(base)
            .await
            .expect_err("8 MiB decoded exceeds the limit");
        let kind = error.kind;
        assert_eq!(kind, ErrorKind::BodyTooLarge, "{encoding}");
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_secs(20), "{elapsed:?}");
    }
}

#[tokio::test]
async fn malformed_chunked_bodies_are_typed_errors() {
    let base = raw_server(|mut socket| async move {
        let head = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nnot-a-size\r\n";
        let _ = socket.write_all(head).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    })
    .await;
    let client = HttpClient::new(HttpOptions {
        timeout: Duration::from_secs(5),
        ..options()
    })
    .unwrap();
    let error = client.get(base).await.expect_err("invalid chunk size");
    assert!(is_typed_failure(&error), "{error}");

    // A chunk that promises more bytes than it delivers, then closes.
    let base = raw_server(|mut socket| async move {
        let head = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n10\r\nshort";
        let _ = socket.write_all(head).await;
        let _ = socket.shutdown().await;
    })
    .await;
    let error = client.get(base).await.expect_err("truncated chunk");
    assert!(is_typed_failure(&error), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stalled_and_trickling_servers_time_out_within_the_budget() {
    // slowloris: the connection is accepted and then nothing is sent.
    let stalled = raw_server(|mut socket| async move {
        tokio::time::sleep(Duration::from_secs(10)).await;
        let _ = socket.write_all(b"HTTP/1.1 200 OK\r\n").await;
    })
    .await;
    let client = HttpClient::new(HttpOptions {
        timeout: Duration::from_millis(250),
        connect_timeout: Duration::from_millis(250),
        read_timeout: Duration::from_millis(250),
        ..options()
    })
    .unwrap();
    let started = Instant::now();
    let error = client.get(stalled).await.expect_err("no response arrives");
    let kind = error.kind;
    assert_eq!(kind, ErrorKind::Timeout, "{error}");
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");

    // One body byte every 100 ms for a promised 100 bytes.
    let trickling = raw_server(|mut socket| async move {
        let _ = socket.write_all(b"HTTP/1.1 200 OK\r\n").await;
        let _ = socket.write_all(b"Content-Length: 100\r\n\r\n").await;
        for _ in 0..100 {
            if socket.write_all(b"x").await.is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    let started = Instant::now();
    let error = client.get(trickling).await.expect_err("body never ends");
    let kind = error.kind;
    assert_eq!(kind, ErrorKind::Timeout, "{error}");
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
}
