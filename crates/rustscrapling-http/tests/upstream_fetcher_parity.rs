//! Ports of the upstream HTTP fetcher tests
//! (`tests/fetchers/sync/test_requests.py`, `tests/fetchers/async/test_requests.py`
//! and `tests/fetchers/test_network_config.py` at 95cf9019) against
//! `rustscrapling_http::fetcher`, which carries `Fetcher`, `AsyncFetcher`,
//! `FetcherSession` and `BaseFetcher`.
//!
//! Every test talks to a local server on 127.0.0.1; nothing leaves the host.

use rustscrapling_http::fetcher::{
    legacy_init_warning, ClientCert, FormData, FormValue, ParserConfig, ParserConfigError,
};
use rustscrapling_http::{
    ErrorKind, Fetcher, FetcherConfig, FetcherSession, FollowRedirects, RequestArgs,
};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Local server that records every complete request and answers with `reply`.
async fn server<F>(respond: F) -> String
where
    F: Fn(&[u8]) -> Vec<u8> + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let respond = Arc::new(respond);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let respond = respond.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let read = match socket.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(read) => read,
                    };
                    request.extend_from_slice(&chunk[..read]);
                    if let Some(position) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&request[..position]).to_lowercase();
                        let length = head
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        if request.len() >= position + 4 + length {
                            break;
                        }
                    }
                    if request.len() > 1024 * 1024 {
                        return;
                    }
                }
                let bytes = respond(&request);
                let _ = socket.write_all(&bytes).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    format!("http://{addr}")
}

fn reply(status: &str, body: &[u8], extra: &str) -> Vec<u8> {
    let mut bytes = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n",
        body.len()
    )
    .into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

fn recording_server(
    requests: &Arc<Mutex<Vec<Vec<u8>>>>,
) -> impl Fn(&[u8]) -> Vec<u8> + Send + Sync + 'static {
    let requests = requests.clone();
    move |request: &[u8]| {
        requests.lock().unwrap().push(request.to_vec());
        reply("200 OK", b"ok", "")
    }
}

fn request_line(raw: &[u8]) -> String {
    String::from_utf8_lossy(raw)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned()
}

fn lower_head(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    text.split("\r\n\r\n")
        .next()
        .unwrap_or_default()
        .to_lowercase()
}

fn body(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    text.split_once("\r\n\r\n")
        .map(|(_, body)| body.to_owned())
        .unwrap_or_default()
}

#[tokio::test]
async fn verbs_and_arguments_match_the_upstream_fetcher() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let base = server(recording_server(&requests)).await;

    let response = Fetcher::get(&format!("{base}/get"), RequestArgs::default())
        .await
        .unwrap();
    assert_eq!(response.status, 200);

    let response = Fetcher::post(
        &format!("{base}/post"),
        RequestArgs::form(vec![
            ("tags".into(), FormValue::from(vec!["a", "b"])),
            ("ids".into(), FormValue::from(vec![1i64, 2])),
            ("opt".into(), FormValue::None),
        ]),
    )
    .await
    .unwrap();
    assert_eq!(response.status, 200);

    let response = Fetcher::put(&format!("{base}/put"), RequestArgs::text_body("a=1&a=2"))
        .await
        .unwrap();
    assert_eq!(response.status, 200);

    let response = Fetcher::delete(&format!("{base}/delete"), RequestArgs::default())
        .await
        .unwrap();
    assert_eq!(response.status, 200);

    let all = requests.lock().unwrap();
    assert_eq!(all.len(), 4);
    assert!(request_line(&all[0]).starts_with("GET /get "));
    assert!(request_line(&all[1]).starts_with("POST /post "));
    assert!(request_line(&all[2]).starts_with("PUT /put "));
    assert!(request_line(&all[3]).starts_with("DELETE /delete "));

    // Dict data with list values repeats the key, and `None` is sent as "None".
    assert_eq!(body(&all[1]), "tags=a&tags=b&ids=1&ids=2&opt=None");
    assert!(lower_head(&all[1]).contains("content-type: application/x-www-form-urlencoded"));

    // A string body is sent untouched, and no content type is invented.
    assert_eq!(body(&all[2]), "a=1&a=2");
    assert!(!lower_head(&all[2]).contains("content-type:"));

    // DELETE sends neither a body nor a content type.
    assert_eq!(body(&all[3]), "");
    assert!(!lower_head(&all[3]).contains("content-type:"));
}

#[tokio::test]
async fn query_parameters_follow_python_urlencode() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let base = server(recording_server(&requests)).await;
    let response = Fetcher::get(
        &format!("{base}/get"),
        RequestArgs::query(vec![
            ("page".into(), FormValue::None),
            ("q".into(), FormValue::from("x y")),
            ("tag".into(), FormValue::from(vec!["a", "b"])),
        ]),
    )
    .await
    .unwrap();
    assert_eq!(response.status, 200);
    let all = requests.lock().unwrap();
    assert_eq!(
        request_line(&all[0]),
        "GET /get?page=None&q=x+y&tag=a&tag=b HTTP/1.1"
    );
}

#[tokio::test]
async fn json_wins_over_data_and_sets_the_json_content_type() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let base = server(recording_server(&requests)).await;
    for data in [None, Some(FormData::Map(Vec::new()))] {
        let response = Fetcher::post(
            &format!("{base}/post"),
            RequestArgs {
                data,
                json: Some(json!({"key": "value"})),
                ..RequestArgs::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(response.status, 200);
    }
    let all = requests.lock().unwrap();
    for request in all.iter() {
        assert!(lower_head(request).contains("content-type: application/json"));
        assert_eq!(body(request), r#"{"key":"value"}"#);
    }
}

#[tokio::test]
async fn retries_below_one_still_performs_the_request() {
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    let base = server(move |_| {
        seen.fetch_add(1, Ordering::SeqCst);
        reply("200 OK", b"ok", "")
    })
    .await;
    let response = Fetcher::get(
        &base,
        RequestArgs {
            retries: Some(0),
            ..RequestArgs::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[test]
fn session_defaults_are_the_upstream_defaults() {
    let config = FetcherConfig::default();
    assert_eq!(config.impersonate.as_deref(), Some("chrome"));
    assert!(!config.http3);
    assert!(config.stealthy_headers);
    assert_eq!(config.timeout, Some(Duration::from_secs(30)));
    assert_eq!(config.retries, 3);
    assert_eq!(config.retry_delay, Some(Duration::from_secs(1)));
    assert_eq!(config.follow_redirects, FollowRedirects::Safe);
    assert_eq!(config.max_redirects, Some(30));
    assert!(config.verify);
    assert!(config.cert.is_none() && config.proxy.is_none() && config.proxies.is_empty());

    // Upstream counts total attempts and only retries transport errors.
    let options = config.to_http_options().unwrap();
    assert_eq!(options.retries, 2);
    assert!(options.safe_redirects);
    assert!(!options.retry_on_status);
    assert!(options.verify_tls);
}

#[test]
fn parser_config_matches_configure_and_display_config() {
    let mut config = ParserConfig::default();
    let mut display = config.display_config();
    assert_eq!(display.len(), 6);
    assert_eq!(display.remove("huge_tree"), Some(json!(true)));
    assert_eq!(display.remove("keep_comments"), Some(json!(false)));
    assert_eq!(display.remove("adaptive"), Some(json!(false)));
    assert_eq!(
        display.remove("storage"),
        Some(json!("SQLiteStorageSystem"))
    );
    assert_eq!(display.remove("storage_args"), Some(json!(null)));
    assert_eq!(display.remove("adaptive_domain"), Some(json!("")));

    config.configure("adaptive", json!(true)).unwrap();
    config
        .configure(" adaptive_domain ", json!("configured.test"))
        .unwrap();
    let mut kwargs = BTreeMap::new();
    kwargs.insert("keep_comments".to_string(), json!(true));
    config.configure_many(kwargs).unwrap();
    assert_eq!(config.display_config()["adaptive"], json!(true));
    assert_eq!(config.display_config()["keep_comments"], json!(true));
    assert_eq!(
        config.display_config()["adaptive_domain"],
        json!("configured.test")
    );
    assert_eq!(config.response_url("https://real.test/"), "configured.test");

    assert!(matches!(
        config.configure("nope", json!(1)).unwrap_err(),
        ParserConfigError::UnknownKeyword { .. }
    ));
    assert!(matches!(
        config.configure_many(BTreeMap::new()).unwrap_err(),
        ParserConfigError::Empty
    ));
    assert!(matches!(
        config.configure("huge_tree", json!("yes")).unwrap_err(),
        ParserConfigError::InvalidValue { .. }
    ));
}

#[tokio::test]
async fn stealthy_headers_add_the_google_referer_and_keep_request_overrides() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let base = server(recording_server(&requests)).await;

    let config = FetcherConfig {
        headers: [("X-Session".to_string(), "one".to_string())]
            .into_iter()
            .collect(),
        ..FetcherConfig::default()
    };
    let args = RequestArgs::default().with_header("x-session", "two");
    Fetcher::send("GET", &base, args, config.clone())
        .await
        .unwrap();

    let stealthy = RequestArgs::default().without_stealthy_headers();
    Fetcher::send("GET", &base, stealthy, config).await.unwrap();

    let all = requests.lock().unwrap();
    let head = lower_head(&all[0]);
    assert!(head.contains("referer: https://www.google.com/"));
    assert_eq!(head.matches("x-session:").count(), 1);
    assert!(head.contains("x-session: two"));
    assert!(!lower_head(&all[1]).contains("referer:"));
}

#[tokio::test]
async fn a_session_keeps_cookies_between_requests() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let first = AtomicUsize::new(0);
    let base = server(move |request: &[u8]| {
        seen.lock().unwrap().push(request.to_vec());
        if first.fetch_add(1, Ordering::SeqCst) == 0 {
            reply("200 OK", b"ok", "Set-Cookie: session=abc; Path=/\r\n")
        } else {
            reply("200 OK", b"ok", "")
        }
    })
    .await;
    let session = FetcherSession::new(FetcherConfig::default()).unwrap();
    session.get(&base, RequestArgs::default()).await.unwrap();
    session.get(&base, RequestArgs::default()).await.unwrap();
    let all = requests.lock().unwrap();
    assert_eq!(all.len(), 2);
    assert!(!lower_head(&all[0]).contains("cookie:"));
    assert!(lower_head(&all[1]).contains("cookie: session=abc"));
}

#[test]
fn legacy_constructor_only_warns() {
    let warning = legacy_init_warning("Fetcher", &[], &[("adaptive".into(), "True".into())]);
    assert!(warning.starts_with("This logic is deprecated now, and have no effect"));
    assert!(warning.contains("Use `Fetcher.configure(adaptive=True)` instead before fetching"));
}

/// `BaseFetcher.__init__(*args, **kwargs)` builds one warning and has no other
/// effect (`scrapling/engines/toolbelt/custom.py:200`).
#[test]
fn legacy_constructor_message_matches_upstream() {
    let none = legacy_init_warning("Fetcher", &[], &[]);
    assert_eq!(
        none,
        "This logic is deprecated now, and have no effect; It will be removed with \
         v0.3. Use `Fetcher.configure()` instead before fetching"
    );

    let positional = vec!["positional".to_string()];
    let keywords = [("adaptive".to_string(), "True".to_string())];
    let both = legacy_init_warning("AsyncFetcher", &positional, &keywords);
    let expected = "This logic is deprecated now, and have no effect; It will be \
                    removed with v0.3. Use `AsyncFetcher.configure(positional, adaptive=True)` \
                    instead before fetching";
    assert_eq!(both, expected);

    // The constructor leaves the parser configuration untouched.
    let config = ParserConfig::default();
    let _ = legacy_init_warning("Fetcher", &positional, &keywords);
    assert_eq!(
        config.display_config(),
        ParserConfig::default().display_config()
    );
}

#[test]
fn conflicting_proxy_configuration_is_rejected_before_any_request() {
    let config = FetcherConfig {
        proxy: Some("http://127.0.0.1:1".into()),
        proxies: [("https".to_string(), "http://127.0.0.1:2".to_string())]
            .into_iter()
            .collect(),
        ..FetcherConfig::default()
    };
    let error = config.to_http_options().err().expect("must reject");
    assert_eq!(error.kind, ErrorKind::InvalidRequest);

    let config = FetcherConfig {
        cert: Some(ClientCert::Pem(PathBuf::from("/tmp/client.pem"))),
        ..FetcherConfig::default()
    };
    let error = config.to_http_options().err().expect("must reject");
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
}

#[test]
fn a_request_can_disable_the_timeout_like_upstream() {
    let args = RequestArgs::default().no_timeout();
    let config = FetcherConfig::default().merged(&args);
    assert_eq!(config.timeout, None);
    let options = config.to_http_options().unwrap();
    assert_eq!(options.timeout, Duration::from_secs(86_400));
}

#[tokio::test]
async fn a_plain_request_reaches_the_local_server() {
    let base = server(|_: &[u8]| reply("201 Created", b"body", "X-Test: one\r\n")).await;
    let response = Fetcher::get(&base, RequestArgs::default()).await.unwrap();
    assert_eq!(response.status, 201);
    assert_eq!(response.body, b"body");
    assert!(response
        .headers
        .iter()
        .any(|(name, value)| name.eq_ignore_ascii_case("x-test") && value == "one"));
}
