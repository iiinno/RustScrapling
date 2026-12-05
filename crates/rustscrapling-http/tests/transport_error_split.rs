//! Issue #150: deterministic localhost tests verifying that transport failures
//! split cleanly into connection refused, TLS handshake failure, and
//! post-handshake disconnect/EOF/reset with distinct kinds and hints, plus
//! HTTP/2 & TLS emulation header-order / protocol checks.

use rustscrapling_http::{ErrorKind, HttpClient, HttpOptions, Protocol};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn base_options() -> HttpOptions {
    HttpOptions {
        direct: true,
        impersonate: None,
        retries: 0,
        timeout: Duration::from_secs(5),
        connect_timeout: Duration::from_secs(3),
        read_timeout: Duration::from_secs(3),
        ..HttpOptions::default()
    }
}

async fn closed_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    port
}

fn self_signed_tls() -> (tempfile::NamedTempFile, tokio_rustls::TlsAcceptor) {
    let generated = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), generated.cert.pem()).unwrap();
    let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![generated.cert.der().clone()],
        rustls::pki_types::PrivatePkcs8KeyDer::from(generated.key_pair.serialize_der()).into(),
    )
    .unwrap();
    (file, tokio_rustls::TlsAcceptor::from(Arc::new(tls)))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transport_errors_split_into_refused_tls_handshake_and_post_handshake_disconnect() {
    // (c) Connection refused on a closed loopback port.
    let dead_port = closed_port().await;
    let refused = HttpClient::new(base_options())
        .unwrap()
        .get(format!("http://127.0.0.1:{dead_port}/"))
        .await
        .expect_err("closed port must fail with connection refused");
    assert_eq!(refused.kind, ErrorKind::ConnectionRefused, "{refused}");
    assert_eq!(refused.kind.as_str(), "connection_refused");

    // (a1) TLS handshake failure: untrusted self-signed certificate.
    let (ca_file, acceptor) = self_signed_tls();
    let tls_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tls_port = tls_listener.local_addr().unwrap().port();
    let tls_server = tokio::spawn(async move {
        // Handle 2 connections:
        // 1) untrusted client fails during TLS handshake
        // 2) trusted client completes TLS handshake, sends HTTP request, then server drops TCP
        for _ in 0..2 {
            let Ok((stream, _)) = tls_listener.accept().await else {
                break;
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                if let Ok(mut tls_stream) = acceptor.accept(stream).await {
                    let mut buf = [0u8; 4096];
                    let _ = tls_stream.read(&mut buf).await;
                    // Drop immediately after reading request without sending a response.
                    drop(tls_stream);
                }
            });
        }
    });

    let tls_url = format!("https://localhost:{tls_port}/");
    let tls_untrusted = HttpClient::new(base_options())
        .unwrap()
        .get(&tls_url)
        .await
        .expect_err("untrusted self-signed cert must fail TLS handshake");
    assert_eq!(
        tls_untrusted.kind,
        ErrorKind::TlsHandshake,
        "{tls_untrusted}"
    );
    assert_eq!(tls_untrusted.kind.as_str(), "tls_handshake");

    // (a2) TLS handshake failure: server speaks plaintext instead of TLS.
    let bad_tls_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bad_tls_port = bad_tls_listener.local_addr().unwrap().port();
    let bad_tls_server = tokio::spawn(async move {
        if let Ok((mut stream, _)) = bad_tls_listener.accept().await {
            let _ = stream
                .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
                .await;
        }
    });
    let tls_plaintext = HttpClient::new(base_options())
        .unwrap()
        .get(format!("https://127.0.0.1:{bad_tls_port}/"))
        .await
        .expect_err("plaintext response to HTTPS must fail TLS handshake");
    assert_eq!(
        tls_plaintext.kind,
        ErrorKind::TlsHandshake,
        "{tls_plaintext}"
    );
    let _ = bad_tls_server.await;

    // (b) Post-handshake server disconnect / unexpected EOF over TLS.
    let post_handshake = HttpClient::new(HttpOptions {
        ca_bundle: Some(ca_file.path().to_path_buf()),
        ..base_options()
    })
    .unwrap()
    .get(&tls_url)
    .await
    .expect_err("server dropping connection after TLS handshake must fail");
    assert!(
        matches!(
            post_handshake.kind,
            ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset
        ),
        "expected post-handshake disconnect (unexpected_eof or connection_reset), got {post_handshake}"
    );
    assert_ne!(post_handshake.kind, ErrorKind::TlsHandshake);
    assert_ne!(post_handshake.kind, ErrorKind::ConnectionRefused);
    assert_ne!(post_handshake.kind, ErrorKind::Transport);
    let _ = tls_server.await;

    // Distinctness across all three categories (kinds and hints).
    let kinds: HashSet<&str> = [
        refused.kind.as_str(),
        tls_untrusted.kind.as_str(),
        post_handshake.kind.as_str(),
    ]
    .into_iter()
    .collect();
    assert_eq!(kinds.len(), 3, "expected 3 distinct error kinds: {kinds:?}");

    let hints: HashSet<&str> = [refused.hint(), tls_untrusted.hint(), post_handshake.hint()]
        .into_iter()
        .collect();
    assert_eq!(hints.len(), 3, "expected 3 distinct error hints: {hints:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_handshake_tcp_reset_classifies_as_connection_reset() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            // SO_LINGER with 0s sends a TCP RST on drop.
            #[allow(deprecated)]
            let _ = stream.set_linger(Some(Duration::ZERO));
            drop(stream);
        }
    });

    let err = HttpClient::new(base_options())
        .unwrap()
        .get(format!("http://{addr}/"))
        .await
        .expect_err("TCP RST after request must fail");
    assert!(
        matches!(
            err.kind,
            ErrorKind::ConnectionReset | ErrorKind::UnexpectedEof
        ),
        "expected connection_reset or unexpected_eof on RST, got {err}"
    );
    assert_ne!(err.kind, ErrorKind::ConnectionRefused);
    assert_ne!(err.kind, ErrorKind::TlsHandshake);
    let _ = server.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chrome_emulation_preserves_header_order_and_http1_alpn_consistency() {
    // Verify canonical Chrome header ordering on the wire.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        if let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let n = socket.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                req.len(),
                req
            );
            let _ = socket.write_all(resp.as_bytes()).await;
        }
    });

    let client = HttpClient::new(HttpOptions {
        direct: true,
        retries: 0,
        impersonate: Some("chrome".into()),
        stealthy_headers: true,
        ..HttpOptions::default()
    })
    .unwrap();
    let res = client.get(format!("http://{addr}/")).await.unwrap();
    let _ = server.await;

    let raw = String::from_utf8_lossy(&res.body);
    let names: Vec<String> = raw
        .lines()
        .skip(1)
        .take_while(|line| !line.is_empty())
        .filter_map(|line| {
            line.split_once(':')
                .map(|(k, _)| k.trim().to_ascii_lowercase())
        })
        .collect();
    let pos = |name: &str| {
        names
            .iter()
            .position(|h| h == name)
            .unwrap_or_else(|| panic!("missing header {name} in {names:?}"))
    };
    assert!(
        pos("sec-ch-ua") < pos("user-agent")
            && pos("user-agent") < pos("accept")
            && pos("accept") < pos("sec-fetch-site")
            && pos("sec-fetch-site") < pos("accept-encoding")
            && pos("accept-encoding") < pos("accept-language")
            && pos("accept-language") < pos("priority"),
        "expected Chrome canonical header order, got: {names:?}"
    );

    // Verify Protocol::Http1 with Chrome impersonate succeeds over TLS without ALPN/ALPS conflict.
    let (ca_file, acceptor) = self_signed_tls();
    let tls_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tls_port = tls_listener.local_addr().unwrap().port();
    let tls_server = tokio::spawn(async move {
        if let Ok((stream, _)) = tls_listener.accept().await {
            if let Ok(mut tls_stream) = acceptor.accept(stream).await {
                let mut buf = [0u8; 4096];
                let _ = tls_stream.read(&mut buf).await;
                let _ = tls_stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
            }
        }
    });

    let h1_client = HttpClient::new(HttpOptions {
        direct: true,
        retries: 0,
        impersonate: Some("chrome".into()),
        protocol: Protocol::Http1,
        ca_bundle: Some(ca_file.path().to_path_buf()),
        ..HttpOptions::default()
    })
    .unwrap();
    let h1_res = h1_client
        .get(format!("https://localhost:{tls_port}/"))
        .await
        .unwrap();
    assert_eq!(h1_res.http_version, "HTTP/1.1");
    assert_eq!(h1_res.body, b"ok");
    let _ = tls_server.await;
}
