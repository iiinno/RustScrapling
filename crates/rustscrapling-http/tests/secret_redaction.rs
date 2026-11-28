//! Plan 7.1 / G-11 / D-023: credentials never reach an error message.
//!
//! Every failure below carries a value that must not be echoed: a proxy
//! credential (in the URL and in upstream `proxy_auth=`), an `Authorization`
//! header, a `Cookie` header, and a token-shaped query parameter. The assertions
//! read the whole `HttpError` (message, kind, hint) because that is what
//! callers, logs and MCP clients can see.

use rustscrapling_http::{
    ErrorKind, Fetcher, FetcherConfig, HttpClient, HttpError, HttpOptions, HttpRequest, RequestArgs,
};
use std::time::Duration;
use tokio::net::TcpListener;

const PROXY_USER: &str = "proxy-alice";
const PROXY_CREDENTIAL: &str = "hunter2-proxy-credential";
const AUTH_TOKEN: &str = "bearer-value-9c1d";
const COOKIE_VALUE: &str = "session-value-88b2";
const QUERY_TOKEN: &str = "query-value-58ae";

/// Every value an error message must never contain.
const FORBIDDEN: [&str; 5] = [
    PROXY_USER,
    PROXY_CREDENTIAL,
    AUTH_TOKEN,
    COOKIE_VALUE,
    QUERY_TOKEN,
];

fn assert_redacted(error: &HttpError) {
    let text = format!("{error} {:?} {:?}", error.hint(), error.status);
    for value in FORBIDDEN {
        assert!(!text.contains(value), "leaked {value}: {text}");
    }
}

/// A loopback port with nothing listening on it.
async fn closed_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    port
}

fn options() -> HttpOptions {
    HttpOptions {
        direct: true,
        impersonate: None,
        retries: 0,
        ..HttpOptions::default()
    }
}

#[tokio::test]
async fn proxy_credentials_in_the_proxy_url_are_never_echoed() {
    let port = closed_port().await;
    let proxy = format!("http://{PROXY_USER}:{PROXY_CREDENTIAL}@127.0.0.1:{port}");
    let client = HttpClient::new(HttpOptions {
        direct: false,
        proxy: Some(proxy),
        ..options()
    })
    .unwrap();
    let error = client
        .get("http://example.invalid/private")
        .await
        .expect_err("the proxy is not listening");
    let kind = error.kind;
    assert!(kind == ErrorKind::Proxy || kind == ErrorKind::Transport);
    assert_redacted(&error);
}

#[tokio::test]
async fn upstream_proxy_auth_credentials_are_never_echoed() {
    // `FetcherConfig::proxy_auth` is upstream's `proxy_auth=(user, credential)`:
    // it rewrites the proxy URL to carry userinfo, and that URL must not survive
    // into a diagnostic.
    let port = closed_port().await;
    let config = FetcherConfig {
        proxy: Some(format!("http://127.0.0.1:{port}")),
        proxy_auth: Some((PROXY_USER.to_owned(), PROXY_CREDENTIAL.to_owned())),
        impersonate: None,
        retries: 1,
        retry_delay: Some(Duration::from_millis(1)),
        timeout: Some(Duration::from_millis(500)),
        ..FetcherConfig::default()
    };
    let error = Fetcher::send(
        "GET",
        "http://example.invalid/private",
        RequestArgs::default(),
        config,
    )
    .await
    .expect_err("the proxy is not listening");
    assert_redacted(&error);
}

#[tokio::test]
async fn request_credentials_in_headers_are_never_echoed() {
    let client = HttpClient::new(options()).unwrap();
    let port = closed_port().await;
    let url = format!("http://127.0.0.1:{port}/");

    let value = format!("Bearer {AUTH_TOKEN}\r\nX-Injected: 1");
    let error = client
        .request(HttpRequest::get(&url).header("Authorization", value))
        .await
        .expect_err("a CRLF in a header value is invalid");
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert_redacted(&error);

    let name = format!("{AUTH_TOKEN} bad");
    let error = client
        .request(HttpRequest::get(&url).header(name, "value"))
        .await
        .expect_err("a space in a header name is invalid");
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert_redacted(&error);

    let cookie = format!("sid={COOKIE_VALUE}\u{0}");
    let error = client
        .request(HttpRequest::get(&url).header("Cookie", cookie))
        .await
        .expect_err("a NUL in a header value is invalid");
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert_redacted(&error);
}

#[tokio::test]
async fn url_credentials_and_tokens_are_never_echoed() {
    let client = HttpClient::new(options()).unwrap();
    let port = closed_port().await;

    // userinfo in the request URL
    let url = format!("http://{PROXY_USER}:{PROXY_CREDENTIAL}@127.0.0.1:{port}/private");
    let error = client.get(url).await.expect_err("userinfo is refused");
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert_redacted(&error);

    // token-shaped query on a transport failure
    let url = format!("http://127.0.0.1:{port}/private?access_token={QUERY_TOKEN}");
    let error = client.get(url).await.expect_err("nothing is listening");
    assert_redacted(&error);
    let text = error.to_string();
    assert!(!text.contains(&port.to_string()), "{text}");

    // token-shaped query on a policy refusal
    let client = HttpClient::new(HttpOptions {
        block_internal_destinations: true,
        ..options()
    })
    .unwrap();
    let url = format!("http://127.0.0.1:{port}/private?access_token={QUERY_TOKEN}");
    let error = client.get(url).await.expect_err("loopback is refused");
    assert_eq!(error.kind, ErrorKind::Blocked);
    assert_redacted(&error);
    let text = error.to_string();
    assert!(!text.contains('?'), "{text}");
}
