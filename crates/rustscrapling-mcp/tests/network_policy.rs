//! Plan 7.1 / G-11: a network-exposed MCP server (NetworkPolicy with
//! block_private) must not let remote clients read the local network.
use rustscrapling_mcp::{CallLimits, NetworkPolicy, RuntimeBackend, RustScraplingMcp};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const PROXY_USER: &str = "proxy-user";
const PROXY_CREDENTIAL: &str = "proxy-credential-7c1e";

fn server(allowed: &[&str]) -> RustScraplingMcp {
    RustScraplingMcp::with_backend(Arc::new(RuntimeBackend::with_policy(NetworkPolicy {
        block_private: true,
        allowed_internal_hosts: allowed.iter().map(|h| (*h).to_owned()).collect(),
    })))
}

async fn call(server: &RustScraplingMcp, tool: &str, args: Value) -> (bool, String) {
    let result = server
        .execute_tool(tool, args.as_object().unwrap().clone())
        .await
        .unwrap();
    let text = serde_json::to_value(&result.content[0]).unwrap()["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    (result.is_error == Some(true), text)
}

/// `/ok` answers 200; `/redirect` redirects to localhost (another internal name).
async fn serve() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buffer = vec![0u8; 4096];
                let n = stream.read(&mut buffer).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..n]).to_string();
                let response = if request.starts_with("GET /redirect") {
                    format!("HTTP/1.1 302 Found\r\nLocation: http://localhost:{port}/ok\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                } else {
                    let body = "<html><body><p>internal secret</p></body></html>";
                    format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                };
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    port
}

#[tokio::test(flavor = "multi_thread")]
async fn exposed_servers_refuse_internal_destinations() {
    let port = serve().await;
    let blocked = server(&[]);
    for url in [
        format!("http://127.0.0.1:{port}/ok"),
        format!("http://localhost:{port}/ok"),
        format!("http://[::1]:{port}/ok"),
        "http://169.254.169.254/latest/meta-data/".to_owned(),
        "http://10.0.0.1/".to_owned(),
    ] {
        let (error, text) = call(&blocked, "make_request", json!({"url": url, "retries": 1})).await;
        assert!(error, "{url}: {text}");
        assert!(text.contains("blocked_by_policy"), "{url}: {text}");
        assert!(!text.contains("internal secret"));
        let (error, text) = call(&blocked, "browser_fetch_once", json!({"url": url})).await;
        assert!(error && text.contains("blocked_by_policy"), "{url}: {text}");
    }
    // Per-call browser launch overrides are refused.
    for args in [
        json!({"session_id": "x", "cdp_url": "ws://127.0.0.1:9222/devtools/browser/x"}),
        json!({"session_id": "x", "executable_path": "/bin/sh"}),
    ] {
        let (error, text) = call(&blocked, "browser_open", args).await;
        assert!(error && text.contains("blocked_by_policy"), "{text}");
    }

    // An explicitly allowed internal host works, but its redirect to another
    // internal name is still refused (redirects are forced to "safe").
    let allowed = server(&["127.0.0.1"]);
    let (error, text) = call(
        &allowed,
        "make_request",
        json!({"url": format!("http://127.0.0.1:{port}/ok"), "retries": 1}),
    )
    .await;
    assert!(!error, "{text}");
    let (error, text) = call(
        &allowed,
        "make_request",
        json!({"url": format!("http://127.0.0.1:{port}/redirect"), "follow_redirects": true, "retries": 1}),
    )
    .await;
    assert!(error, "{text}");
    assert!(!text.contains("internal secret"));

    // The default policy (stdio / loopback HTTP) still allows local targets.
    let (error, text) = call(
        &RustScraplingMcp::default(),
        "make_request",
        json!({"url": format!("http://127.0.0.1:{port}/ok"), "retries": 1}),
    )
    .await;
    assert!(!error, "{text}");
}

/// The same exposed policy with shortened server-side call ceilings (D-024).
/// The loopback test server is allowed explicitly so the request reaches the
/// HTTP layer, which is where the ceilings apply.
fn limited(limits: CallLimits) -> RustScraplingMcp {
    RustScraplingMcp::with_backend(Arc::new(
        RuntimeBackend::with_policy(NetworkPolicy {
            block_private: true,
            allowed_internal_hosts: vec!["127.0.0.1".into()],
        })
        .with_call_limits(limits),
    ))
}

/// A minimal HTTP forward proxy: it answers every request itself and counts
/// the connections it received.
async fn proxy_server() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buffer = [0u8; 4096];
                let _ = socket.read(&mut buffer).await;
                let body = "proxied";
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    (format!("http://{address}"), hits)
}

/// Accepts the connection and never answers (slowloris).
async fn stalled_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(10)).await;
                drop(socket);
            });
        }
    });
    format!("http://{address}")
}

/// D-024: a caller-supplied proxy resolves the destination itself, so an
/// exposed server refuses it (before opening any connection) in every form:
/// per-call, session-level and browser launch. The default policy keeps the
/// upstream behaviour and uses the proxy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exposed_servers_refuse_caller_supplied_proxies() {
    let (proxy, hits) = proxy_server().await;
    let blocked = server(&[]);
    let credential_proxy = format!("http://{PROXY_USER}:{PROXY_CREDENTIAL}@10.0.0.1:3128");
    for raw in [credential_proxy, proxy.clone()] {
        let (error, text) = call(
            &blocked,
            "make_request",
            json!({"url": "http://93.184.216.34/", "proxy": raw, "retries": 1, "retry_delay": 0}),
        )
        .await;
        assert!(error, "{text}");
        assert!(text.contains("blocked_by_policy"), "{text}");
        assert!(
            !text.contains(PROXY_USER) && !text.contains(PROXY_CREDENTIAL),
            "the refusal must not echo proxy credentials: {text}"
        );
        assert!(
            !text.contains("10.0.0.1"),
            "the refusal must not echo the proxy host: {text}"
        );
    }
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "the exposed server must never dial the proxy"
    );

    let (error, text) = call(
        &blocked,
        "open_request_session",
        json!({"session_id": "p", "proxy": proxy}),
    )
    .await;
    assert!(error, "{text}");
    assert!(text.contains("blocked_by_policy"), "{text}");

    for proxy_arg in [json!(proxy), json!({"server": proxy})] {
        let (error, text) = call(
            &blocked,
            "browser_open",
            json!({"session_id": "b", "proxy": proxy_arg}),
        )
        .await;
        assert!(error, "{text}");
        assert!(text.contains("blocked_by_policy"), "{text}");
    }
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    // Default policy (stdio / loopback HTTP): the proxy is honoured. The
    // target name does not resolve, so only the proxy can answer.
    let default = RustScraplingMcp::default();
    let (error, text) = call(
        &default,
        "make_request",
        json!({"url": "http://public.example/proxied", "proxy": proxy, "retries": 1, "retry_delay": 0}),
    )
    .await;
    assert!(!error, "{text}");
    assert!(text.contains("proxied"), "{text}");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

/// D-024: `timeout: null` must not mean 86,400 s per hop on an exposed server,
/// and the whole call (retries and redirect hops included) has a ceiling.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exposed_servers_bound_the_hop_and_whole_call_time() {
    let url = stalled_server().await;
    let per_hop = limited(CallLimits {
        max_timeout: Duration::from_millis(250),
        max_duration: Duration::from_secs(30),
    });
    let started = Instant::now();
    let (error, text) = call(
        &per_hop,
        "make_request",
        json!({"url": url, "timeout": null, "retries": 1}),
    )
    .await;
    assert!(error, "{text}");
    assert!(text.contains("timeout"), "{text}");
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");

    let whole = limited(CallLimits {
        max_timeout: Duration::from_secs(30),
        max_duration: Duration::from_millis(250),
    });
    let started = Instant::now();
    let (error, text) = call(
        &whole,
        "make_request",
        json!({"url": url, "timeout": null, "retries": 3}),
    )
    .await;
    assert!(error, "{text}");
    assert!(text.contains("server-side limit"), "{text}");
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
}
