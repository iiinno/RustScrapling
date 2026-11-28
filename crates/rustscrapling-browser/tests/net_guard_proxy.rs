//! D-027: the browser egress guard is a loopback proxy that resolves each
//! destination once, refuses internal answers, and dials only the addresses it
//! checked.
//!
//! These tests drive the proxy with plain TCP clients, so they run without a
//! browser in every CI job. The browser-level proof (Chrome and Obscura send
//! their subresources through this proxy) is in `net_guard_browser_e2e.rs`.
//! `127.0.0.1` and `127.0.0.2` are separate loopback addresses sharing a port
//! number, so the port cannot mask which address was dialled (Linux treats all
//! of `127.0.0.0/8` as local, which is where these suites run).

use rustscrapling_browser::{DestinationResolver, GuardResolving, NetGuard};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// A server that counts every accepted connection and answers one body.
struct Server {
    address: SocketAddr,
    hits: Arc<AtomicUsize>,
    last_request_line: Arc<Mutex<String>>,
}

impl Server {
    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    fn last_request_line(&self) -> String {
        self.last_request_line.lock().unwrap().clone()
    }
}

async fn serve(ip: &str, body: &'static str) -> Server {
    let ip: IpAddr = ip.parse().unwrap();
    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let last_request_line = Arc::new(Mutex::new(String::new()));
    let counter = Arc::clone(&hits);
    let recorder = Arc::clone(&last_request_line);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            let recorder = Arc::clone(&recorder);
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut chunk = [0u8; 1024];
                while request.len() < 8192 && !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk))
                        .await
                    {
                        Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return,
                        Ok(Ok(count)) => request.extend_from_slice(&chunk[..count]),
                    }
                }
                let text = String::from_utf8_lossy(&request);
                *recorder.lock().unwrap() = text.lines().next().unwrap_or_default().to_owned();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    Server {
        address,
        hits,
        last_request_line,
    }
}

/// A resolver whose answers change on every query (DNS rebinding).
#[derive(Clone)]
struct RebindingResolver {
    answers: Arc<Mutex<Vec<IpAddr>>>,
    queries: Arc<AtomicUsize>,
}

impl RebindingResolver {
    fn new(answers: Vec<IpAddr>) -> Self {
        assert!(!answers.is_empty());
        Self {
            answers: Arc::new(Mutex::new(answers)),
            queries: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn queries(&self) -> usize {
        self.queries.load(Ordering::SeqCst)
    }
}

impl DestinationResolver for RebindingResolver {
    fn resolve(&self, _host: &str, port: u16) -> GuardResolving {
        let query = self.queries.fetch_add(1, Ordering::SeqCst);
        let answers = self.answers.lock().unwrap();
        let answer = answers
            .get(query)
            .or_else(|| answers.last())
            .copied()
            .expect("answers are never empty");
        Box::pin(async move { Ok(vec![SocketAddr::new(answer, port)]) })
    }
}

fn loopback_policy() -> Arc<dyn rustscrapling_browser::AddressPolicy> {
    Arc::new(|address: IpAddr| address.is_loopback())
}

async fn read_head(stream: &mut TcpStream) -> String {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 512];
    while buffer.len() < 16384 && !buffer.windows(4).any(|w| w == b"\r\n\r\n") {
        match tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(count)) => buffer.extend_from_slice(&chunk[..count]),
        }
    }
    String::from_utf8_lossy(&buffer).into_owned()
}

async fn read_to_end(stream: &mut TcpStream) -> String {
    let mut buffer = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut buffer)).await;
    String::from_utf8_lossy(&buffer).into_owned()
}

fn status_of(head: &str) -> u16 {
    head.split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn connect_tunnels_only_to_checked_addresses() {
    let allowed = serve("127.0.0.1", "allowed-origin").await;
    let leak = serve("127.0.0.2", "internal-origin").await;
    let guard = NetGuard::new(loopback_policy()).with_allowed_hosts([String::from("127.0.0.1")]);
    let proxy = guard.start().await.unwrap();

    let mut refused = TcpStream::connect(("127.0.0.1", proxy.port()))
        .await
        .unwrap();
    refused
        .write_all(format!("CONNECT 127.0.0.2:{} HTTP/1.1\r\n\r\n", leak.address.port()).as_bytes())
        .await
        .unwrap();
    assert_eq!(status_of(&read_head(&mut refused).await), 403);

    let mut allowed_stream = TcpStream::connect(("127.0.0.1", proxy.port()))
        .await
        .unwrap();
    allowed_stream
        .write_all(
            format!(
                "CONNECT 127.0.0.1:{} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
                allowed.address.port()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    assert_eq!(status_of(&read_head(&mut allowed_stream).await), 200);
    allowed_stream
        .write_all(b"GET /tunnel HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let body = read_to_end(&mut allowed_stream).await;
    assert!(body.contains("allowed-origin"), "{body}");

    assert_eq!(leak.hits(), 0, "the refused tunnel dialled the address");
    assert_eq!(allowed.hits(), 1);
    assert_eq!(proxy.blocked_hosts(), vec!["127.0.0.2".to_owned()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn absolute_form_requests_are_checked_and_forwarded_in_origin_form() {
    let allowed = serve("127.0.0.1", "allowed-origin").await;
    let leak = serve("127.0.0.2", "internal-origin").await;
    let guard = NetGuard::new(loopback_policy()).with_allowed_hosts([String::from("127.0.0.1")]);
    let proxy = guard.start().await.unwrap();

    let mut stream = TcpStream::connect(("127.0.0.1", proxy.port()))
        .await
        .unwrap();
    stream
        .write_all(
            format!(
                "GET http://127.0.0.1:{}/hello?q=1 HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nProxy-Connection: keep-alive\r\nConnection: close\r\n\r\n",
                allowed.address.port(),
                allowed.address.port()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let response = read_to_end(&mut stream).await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.contains("allowed-origin"), "{response}");
    assert_eq!(allowed.last_request_line(), "GET /hello?q=1 HTTP/1.1");

    let mut refused = TcpStream::connect(("127.0.0.1", proxy.port()))
        .await
        .unwrap();
    refused
        .write_all(
            format!(
                "GET http://127.0.0.2:{}/steal HTTP/1.1\r\nHost: 127.0.0.2\r\n\r\n",
                leak.address.port()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    assert_eq!(status_of(&read_head(&mut refused).await), 403);
    assert_eq!(leak.hits(), 0, "the refused request reached the address");
    assert_eq!(leak.last_request_line(), "");
    assert_eq!(proxy.blocked_hosts(), vec!["127.0.0.2".to_owned()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rebinding_name_is_resolved_once_and_the_checked_answer_is_dialled() {
    let checked = serve("127.0.0.1", "checked-answer").await;
    let leak = serve("127.0.0.2", "rebound-answer").await;
    // First query is the one the policy sees; later queries are the answers a
    // re-resolution would have used (the rebinding window D-023 closes).
    let resolver = RebindingResolver::new(vec![
        IpAddr::from([127, 0, 0, 1]),
        IpAddr::from([127, 0, 0, 2]),
    ]);
    let guard = NetGuard::new(loopback_policy())
        .with_resolver(Arc::new(resolver.clone()))
        .with_allowed_hosts([String::from("rebind.test")]);
    let proxy = guard.start().await.unwrap();

    let mut stream = TcpStream::connect(("127.0.0.1", proxy.port()))
        .await
        .unwrap();
    stream
        .write_all(
            format!(
                "GET http://rebind.test:{}/rebound HTTP/1.1\r\nHost: rebind.test\r\nConnection: close\r\n\r\n",
                checked.address.port()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let response = read_to_end(&mut stream).await;
    assert!(response.contains("checked-answer"), "{response}");
    assert_eq!(leak.hits(), 0, "the rebound answer was dialled");
    assert_eq!(resolver.queries(), 1, "the name is resolved exactly once");
    assert!(
        proxy.blocked_hosts().is_empty(),
        "an allowed host is not reported as refused"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn internal_answers_are_refused_before_any_connection() {
    let leak = serve("127.0.0.2", "internal-origin").await;
    let resolver = RebindingResolver::new(vec![IpAddr::from([127, 0, 0, 2])]);
    let guard = NetGuard::new(loopback_policy()).with_resolver(Arc::new(resolver.clone()));
    let proxy = guard.start().await.unwrap();

    let mut refused = TcpStream::connect(("127.0.0.1", proxy.port()))
        .await
        .unwrap();
    refused
        .write_all(
            format!(
                "CONNECT internal.test:{} HTTP/1.1\r\n\r\n",
                leak.address.port()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    assert_eq!(status_of(&read_head(&mut refused).await), 403);
    assert_eq!(leak.hits(), 0);
    assert_eq!(resolver.queries(), 1);
    assert_eq!(proxy.blocked_hosts(), vec!["internal.test".to_owned()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn malformed_and_unsupported_requests_are_refused_without_dialling() {
    let leak = serve("127.0.0.2", "internal-origin").await;
    let guard = NetGuard::new(loopback_policy());
    let proxy = guard.start().await.unwrap();

    let mut stream = TcpStream::connect(("127.0.0.1", proxy.port()))
        .await
        .unwrap();
    stream
        .write_all(b"NOT-A-REQUEST-LINE\r\n\r\n")
        .await
        .unwrap();
    assert_eq!(status_of(&read_head(&mut stream).await), 400);

    let mut unsupported = TcpStream::connect(("127.0.0.1", proxy.port()))
        .await
        .unwrap();
    unsupported
        .write_all(
            format!(
                "GET ftp://127.0.0.2:{}/file HTTP/1.1\r\nHost: 127.0.0.2\r\n\r\n",
                leak.address.port()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    assert_eq!(status_of(&read_head(&mut unsupported).await), 400);
    assert_eq!(leak.hits(), 0);
    assert!(proxy.blocked_hosts().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_the_handle_stops_the_listener() {
    let guard = NetGuard::new(loopback_policy());
    let proxy = guard.start().await.unwrap();
    let port = proxy.port();
    assert!(TcpStream::connect(("127.0.0.1", port)).await.is_ok());
    drop(proxy);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let refused = TcpStream::connect(("127.0.0.1", port)).await;
    assert!(
        refused.is_err(),
        "the listener must close with the client that owns it"
    );
}
