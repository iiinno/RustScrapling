//! Ports of the upstream `Response.follow` expectations
//! (`tests/spiders/test_request.py::TestResponseFollow` and the referer flow
//! asserted by `tests/spiders/test_templates.py`) against
//! `rustscrapling_fetch::response::Response::follow`.
//!
//! The upstream tests attach a spider `Request` to `response.request`; here the
//! same context is a [`RequestContext`], and the spiders crate turns the
//! resulting [`FollowRequest`] into its own `SpiderRequest`. The last test
//! sends the followed request to a loopback server, so the referer flow is
//! observed on the wire instead of only in the fields.

use rustscrapling_fetch::response::{
    FollowOptions, FollowRequest, RequestContext, Response, ResponseError, ResponseInit,
};
use rustscrapling_http::fetcher::ParserConfig;
use rustscrapling_http::{Fetcher as HttpFetcher, RequestArgs};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const PAGE: &str = "<html><body><a href='/page/2/'>next</a></body></html>";
const FOLLOWED: &str = "<html><body>followed</body></html>";

fn response(url: &str) -> Response {
    Response::new(ResponseInit::new(url, b"<html></html>", 200, "OK")).unwrap()
}

fn context(url: &str) -> RequestContext {
    RequestContext {
        url: url.to_owned(),
        ..RequestContext::default()
    }
}

/// The followed session arguments as JSON, so a case can be compared with one
/// literal the way the upstream tests compare `_session_kwargs`.
fn kwargs(follow: &FollowRequest) -> Value {
    serde_json::to_value(&follow.session_kwargs).unwrap()
}

fn kwargs_of(pairs: Value) -> BTreeMap<String, Value> {
    pairs
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

#[test]
fn follow_requires_a_request_context() {
    // custom.py:133 `raise TypeError("This response has no request set yet.")`
    let error = response("https://example.com/")
        .follow("/next", FollowOptions::default())
        .unwrap_err();
    match error {
        ResponseError::Follow(message) => {
            assert_eq!(message, "This response has no request set yet.")
        }
        other => panic!("expected a follow error, got {other:?}"),
    }
}

#[test]
fn follow_does_not_inherit_method_or_payload() {
    // test_follow_does_not_inherit_method_or_payload
    let mut parent = context("https://example.com/login");
    parent.session_kwargs = kwargs_of(json!({
        "method": "POST",
        "data": {"username": "admin", "admin_credential": "secret"},
        "json": {"key": "value"},
        "params": {"page": "1"},
        "files": {"file": "content"},
        "multipart": "mime",
        "proxy": "http://proxy:8080",
        "timeout": 30,
    }));

    let followed = response("https://example.com/login")
        .with_request(parent)
        .follow(
            "/page/2/?page=2",
            FollowOptions {
                referer_flow: false,
                ..FollowOptions::default()
            },
        )
        .unwrap();

    assert_eq!(followed.url, "https://example.com/page/2/?page=2");
    assert_eq!(
        kwargs(&followed),
        json!({"proxy": "http://proxy:8080", "timeout": 30})
    );
}

#[test]
fn follow_to_another_host_is_a_plain_get() {
    // test_follow_to_another_host_is_a_plain_get
    let mut parent = context("https://example.com/login");
    parent.session_kwargs = kwargs_of(json!({
        "method": "POST",
        "data": {"username": "admin", "admin_credential": "secret"},
        "params": {"page": "1"},
        "proxy": "http://proxy:8080",
    }));

    let followed = response("https://example.com/login")
        .with_request(parent)
        .follow(
            "https://httpbin.org/anything?page=2",
            FollowOptions::default(),
        )
        .unwrap();

    assert_eq!(followed.url, "https://httpbin.org/anything?page=2");
    assert_eq!(
        kwargs(&followed),
        json!({
            "proxy": "http://proxy:8080",
            "headers": {"referer": "https://example.com/login"},
            "extra_headers": {"referer": "https://example.com/login"},
            "google_search": false,
        })
    );
}

#[test]
fn follow_keeps_explicit_overrides() {
    // test_follow_keeps_explicit_overrides (parametrized upstream)
    for overrides in [
        json!({"method": "POST", "data": {"q": "books"}}),
        json!({"method": "POST", "json": {"q": "books"}}),
        json!({"params": {"q": "books"}}),
        json!({"method": "POST", "files": {"file": "content"}}),
        json!({"method": "POST", "multipart": "mime"}),
    ] {
        let mut parent = context("https://example.com/login");
        parent.session_kwargs.insert("method".into(), json!("POST"));
        parent
            .session_kwargs
            .insert("data".into(), json!({"admin_credential": "secret"}));

        let options = FollowOptions {
            referer_flow: false,
            session_kwargs: kwargs_of(overrides.clone()),
            ..FollowOptions::default()
        };
        let followed = response("https://example.com/login")
            .with_request(parent)
            .follow("/search", options)
            .unwrap();

        assert_eq!(kwargs(&followed), overrides);
    }
}

#[test]
fn follow_drops_inherited_content_length() {
    // test_follow_drops_inherited_content_length
    let mut parent = context("https://example.com/login");
    parent.session_kwargs.insert("method".into(), json!("POST"));
    parent
        .session_kwargs
        .insert("data".into(), json!({"admin_credential": "secret"}));
    parent.session_kwargs.insert(
        "headers".into(),
        json!({"Content-Length": "15", "X-Token": "abc"}),
    );
    parent
        .session_kwargs
        .insert("extra_headers".into(), json!({"content-length": "15"}));
    let original = parent.clone();

    let page = response("https://example.com/login").with_request(parent);
    let followed = page
        .follow(
            "/search",
            FollowOptions {
                referer_flow: false,
                ..FollowOptions::default()
            },
        )
        .unwrap();

    assert_eq!(
        kwargs(&followed),
        json!({"headers": {"X-Token": "abc"}, "extra_headers": {}})
    );
    // The previous request keeps its own arguments; nothing is rewritten in
    // place the way a shared mapping would be.
    assert_eq!(page.request.as_ref(), Some(&original));
}

#[test]
fn follow_keeps_explicit_content_length() {
    // test_follow_keeps_explicit_content_length
    let mut parent = context("https://example.com/login");
    parent
        .session_kwargs
        .insert("headers".into(), json!({"Content-Length": "15"}));

    let followed = response("https://example.com/login")
        .with_request(parent)
        .follow(
            "/search",
            FollowOptions {
                referer_flow: false,
                session_kwargs: kwargs_of(json!({
                    "method": "POST",
                    "data": "q=books",
                    "headers": {"Content-Length": "7"},
                })),
                ..FollowOptions::default()
            },
        )
        .unwrap();

    assert_eq!(
        kwargs(&followed),
        json!({"method": "POST", "data": "q=books", "headers": {"Content-Length": "7"}})
    );
}

#[test]
fn follow_inherits_the_request_identity_and_merges_meta() {
    let parent = RequestContext {
        url: "https://example.com/a".into(),
        sid: "default".into(),
        callback: Some("detail".into()),
        priority: 7,
        meta: BTreeMap::from([("page".to_string(), json!(1))]),
        session_kwargs: BTreeMap::new(),
    };
    let mut init = ResponseInit::new("https://example.com/a", b"<html></html>", 200, "OK");
    // Upstream's engine sets `response.meta = {**request.meta, **response.meta}`
    // before the callback runs, so `follow` merges the response metadata.
    init.meta = BTreeMap::from([
        ("shared".to_string(), json!("response")),
        ("page".to_string(), json!(2)),
    ]);
    let page = Response::new(init).unwrap().with_request(parent);

    let inherited = page
        .follow(
            "b",
            FollowOptions {
                meta: BTreeMap::from([
                    ("shared".to_string(), json!("call")),
                    ("extra".to_string(), json!(true)),
                ]),
                ..FollowOptions::default()
            },
        )
        .unwrap();
    assert_eq!(inherited.url, "https://example.com/b");
    assert_eq!(inherited.sid, "default");
    assert_eq!(inherited.callback.as_deref(), Some("detail"));
    assert_eq!(inherited.priority, 7);
    // `dont_filter` has no inheritance: the new request filters by default.
    assert!(!inherited.dont_filter);
    assert_eq!(
        serde_json::to_value(&inherited.meta).unwrap(),
        json!({"shared": "call", "page": 2, "extra": true})
    );

    // Explicit values win, including a falsy `priority=0` (upstream tests
    // `priority is not None`).
    let overridden = page
        .follow(
            "c",
            FollowOptions {
                sid: "other".into(),
                callback: Some("parse".into()),
                priority: Some(0),
                dont_filter: true,
                ..FollowOptions::default()
            },
        )
        .unwrap();
    assert_eq!(overridden.sid, "other");
    assert_eq!(overridden.callback.as_deref(), Some("parse"));
    assert_eq!(overridden.priority, 0);
    assert!(overridden.dont_filter);
}

#[test]
fn follow_refuses_headers_that_are_not_a_mapping() {
    // A truthy non-mapping is an `AttributeError` upstream (`.items()`), so the
    // port reports the argument instead of dropping it.
    let mut parent = context("https://example.com/");
    parent
        .session_kwargs
        .insert("headers".into(), json!("X-Token: abc"));
    let error = response("https://example.com/")
        .with_request(parent)
        .follow(
            "/next",
            FollowOptions {
                referer_flow: false,
                ..FollowOptions::default()
            },
        )
        .unwrap_err();
    assert!(matches!(error, ResponseError::Follow(_)), "{error:?}");

    // `referer_flow` needs a mapping to write `referer` into: an empty one is
    // filled, a non-mapping is refused (upstream assigns into the value it
    // reads back, so `None`/`""` are `TypeError`s there too).
    let mut empty_headers = context("https://example.com/");
    empty_headers
        .session_kwargs
        .insert("headers".into(), json!({}));
    let followed = response("https://example.com/")
        .with_request(empty_headers)
        .follow("/next", FollowOptions::default())
        .unwrap();
    assert_eq!(
        kwargs(&followed)["headers"],
        json!({"referer": "https://example.com/"})
    );

    let mut null_headers = context("https://example.com/");
    null_headers
        .session_kwargs
        .insert("headers".into(), Value::Null);
    let error = response("https://example.com/")
        .with_request(null_headers)
        .follow("/next", FollowOptions::default())
        .unwrap_err();
    assert!(matches!(error, ResponseError::Follow(_)), "{error:?}");

    let mut string_headers = context("https://example.com/");
    string_headers
        .session_kwargs
        .insert("headers".into(), json!("X-Token: abc"));
    let error = response("https://example.com/")
        .with_request(string_headers)
        .follow("/next", FollowOptions::default())
        .unwrap_err();
    assert!(matches!(error, ResponseError::Follow(_)), "{error:?}");
}

async fn server(seen: Arc<Mutex<Vec<Vec<u8>>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let seen = seen.clone();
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
                let body = if String::from_utf8_lossy(&request).contains("/login") {
                    PAGE
                } else {
                    FOLLOWED
                };
                let mut reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .into_bytes();
                reply.extend_from_slice(body.as_bytes());
                seen.lock().unwrap().push(request);
                let _ = socket.write_all(&reply).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    format!("http://{address}")
}

#[tokio::test]
async fn the_referer_flow_reaches_the_server() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let base = server(Arc::clone(&seen)).await;
    let login = format!("{base}/login");

    // The page that produced the response: a POST carrying its own
    // `Content-Length`, which must not survive into the followed GET.
    let page = HttpFetcher::post(
        &login,
        RequestArgs {
            headers: BTreeMap::from([("X-Token".to_string(), "abc".to_string())]),
            ..RequestArgs::default()
        },
    )
    .await
    .unwrap();
    let mut parent = RequestContext {
        url: login.clone(),
        sid: "default".into(),
        ..RequestContext::default()
    };
    parent.session_kwargs.insert(
        "headers".into(),
        json!({"X-Token": "abc", "Content-Length": "15"}),
    );
    let response = Response::from_http("POST", &page, Vec::new(), &ParserConfig::default())
        .unwrap()
        .with_request(parent);

    let followed = response
        .follow("/detail", FollowOptions::default())
        .unwrap();
    assert_eq!(followed.url, format!("{base}/detail"));
    let headers: BTreeMap<String, String> = followed.session_kwargs["headers"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, value)| (name.clone(), value.as_str().unwrap().to_owned()))
        .collect();
    assert!(!headers
        .keys()
        .any(|name| name.eq_ignore_ascii_case("content-length")));

    HttpFetcher::get(
        &followed.url,
        RequestArgs {
            headers,
            ..RequestArgs::default()
        },
    )
    .await
    .unwrap();

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    let request = String::from_utf8_lossy(&seen[1]).to_ascii_lowercase();
    assert!(request.starts_with("get /detail"), "{request}");
    assert!(
        request.contains(&format!("referer: {}", login.to_ascii_lowercase())),
        "{request}"
    );
    assert!(request.contains("x-token: abc"), "{request}");
    assert!(!request.contains("content-length: 15"), "{request}");
}
