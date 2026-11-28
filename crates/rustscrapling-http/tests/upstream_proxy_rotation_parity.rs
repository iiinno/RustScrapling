//! Ports of the pinned upstream `tests/fetchers/test_proxy_rotation.py`
//! assertions for the two module helpers (`is_proxy_error` and
//! `cyclic_rotation`), plus localhost proxy-role servers that check the helpers
//! against real requests and real proxy failures.

use rustscrapling_http::{
    cyclic_rotation, is_proxy_error, ErrorKind, HttpClient, HttpOptions, Protocol,
    PROXY_ERROR_INDICATORS,
};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn server<F>(respond: F) -> String
where
    F: Fn(&[u8]) -> Vec<u8> + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let respond = Arc::new(respond);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let respond = respond.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut chunk = [0u8; 4096];
                while let Ok(read) = socket.read(&mut chunk).await {
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let _ = socket.write_all(&respond(&request)).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    format!("http://{address}")
}

fn reply(status: &str, body: &[u8]) -> Vec<u8> {
    let mut bytes = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

fn proxy_options(proxy: &str) -> HttpOptions {
    HttpOptions {
        impersonate: None,
        proxy: Some(proxy.to_owned()),
        retries: 0,
        protocol: Protocol::Auto,
        ..HttpOptions::default()
    }
}

/// Proxy servers receive the absolute form of the target URL.
fn absolute_form(request: &[u8]) -> bool {
    String::from_utf8_lossy(request).starts_with("GET http://example.invalid/proxy")
}

// tests/fetchers/test_proxy_rotation.py::TestCyclicRotationStrategy
#[test]
fn cyclic_rotation_cycles_through_proxies() {
    let proxies = [
        "http://p1:8080".to_string(),
        "http://p2:8080".to_string(),
        "http://p3:8080".to_string(),
    ];
    assert_eq!(
        cyclic_rotation(&proxies, 0).unwrap(),
        (proxies[0].clone(), 1)
    );
    assert_eq!(
        cyclic_rotation(&proxies, 1).unwrap(),
        (proxies[1].clone(), 2)
    );
    // Wraps around after the last proxy.
    assert_eq!(
        cyclic_rotation(&proxies, 2).unwrap(),
        (proxies[2].clone(), 0)
    );
}

#[test]
fn cyclic_rotation_wraps_index() {
    let proxies = ["http://p1:8080".to_string(), "http://p2:8080".to_string()];
    // 5 % 2 = 1, so the second proxy and the index after it.
    assert_eq!(
        cyclic_rotation(&proxies, 5).unwrap(),
        (proxies[1].clone(), 0)
    );
    // Upstream divides by the length; the Rust helper returns a typed error.
    let empty: Vec<String> = Vec::new();
    assert_eq!(
        cyclic_rotation(&empty, 0).unwrap_err().kind,
        ErrorKind::InvalidRequest
    );
}

#[test]
fn proxy_errors_are_detected() {
    for message in [
        "net::err_proxy_connection_failed",
        "NET::ERR_PROXY_AUTH_FAILED",
        "net::err_tunnel_connection_failed",
        "Connection refused by proxy",
        "Connection reset by peer",
        "Connection timed out while connecting to proxy",
        "Failed to connect to proxy server",
        "Could not resolve proxy host",
    ] {
        assert!(is_proxy_error(message), "{message}");
    }
    // Every indicator the port exposes matches its own message.
    for indicator in PROXY_ERROR_INDICATORS {
        assert!(is_proxy_error(indicator), "{indicator}");
    }
}

#[test]
fn non_proxy_errors_are_not_detected() {
    for message in [
        "Page not found",
        "404 Not Found",
        "Internal server error",
        "DNS resolution failed",
        "SSL certificate error",
        "Timeout waiting for response",
        "Invalid JSON response",
        "",
    ] {
        assert!(!is_proxy_error(message), "{message}");
    }
}

#[test]
fn detection_is_case_insensitive_and_accepts_any_error_type() {
    assert!(is_proxy_error("NET::ERR_PROXY"));
    assert!(is_proxy_error("Net::Err_Proxy"));
    assert!(is_proxy_error("CONNECTION REFUSED"));

    // A custom error type only has to render a message.
    struct CustomError(&'static str);
    impl std::fmt::Display for CustomError {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str(self.0)
        }
    }
    assert!(is_proxy_error(CustomError("net::err_proxy_failed")));
    assert!(!is_proxy_error(CustomError("normal error")));
}

#[tokio::test]
async fn rotation_selects_each_local_proxy() {
    let captured = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let first = captured.clone();
    let proxy_a = server(move |request| {
        first.lock().unwrap().push(request.to_vec());
        reply("200 OK", b"a")
    })
    .await;
    let second = captured.clone();
    let proxy_b = server(move |request| {
        second.lock().unwrap().push(request.to_vec());
        reply("200 OK", b"b")
    })
    .await;

    let proxies = vec![proxy_a, proxy_b];
    let mut index = 0;
    let mut bodies = Vec::new();
    for _ in 0..3 {
        let (proxy, next) = cyclic_rotation(&proxies, index).unwrap();
        index = next;
        let client = HttpClient::new(proxy_options(&proxy)).unwrap();
        let response = client.get("http://example.invalid/proxy").await.unwrap();
        bodies.push(response.body);
    }
    // The third request wraps back to the first proxy.
    assert_eq!(bodies, [b"a".to_vec(), b"b".to_vec(), b"a".to_vec()]);

    let captured = captured.lock().unwrap();
    assert_eq!(captured.len(), 3);
    assert!(absolute_form(&captured[0]));
    assert!(absolute_form(&captured[1]));
}

#[tokio::test]
async fn a_refused_proxy_is_classified_as_a_proxy_error() {
    // Reserve a free port, then close it so the proxy connection is refused.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);

    let proxy = format!("http://{address}");
    let client = HttpClient::new(proxy_options(&proxy)).unwrap();
    let error = client
        .get("http://example.invalid/proxy")
        .await
        .expect_err("a closed proxy port must fail");
    // The transport message is redacted, so the client reports upstream's
    // verdict from the typed kind rather than from the message text.
    assert_eq!(error.kind, ErrorKind::Proxy);
    assert!(error.is_proxy_error(), "{error}");
    assert!(!is_proxy_error(&error), "{error}");
    // Neither the proxy host nor its credentials may leak into the message.
    assert!(!error.to_string().contains("127.0.0.1"), "{error}");
}

#[tokio::test]
async fn an_http_failure_through_a_proxy_is_not_a_proxy_error() {
    let proxy = server(|_: &[u8]| reply("500 Internal Server Error", b"boom")).await;
    let client = HttpClient::new(proxy_options(&proxy)).unwrap();
    let response = client.get("http://example.invalid/proxy").await.unwrap();
    let error = response.require_success().expect_err("500 is an error");
    assert_eq!(error.kind, ErrorKind::HttpStatus);
    assert!(!is_proxy_error(&error), "{error}");
}
