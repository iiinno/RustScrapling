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

use rustscrapling_browser::{
    BrowserClient, DestinationResolver, GuardResolving, LaunchOptions, NetGuard, RelayLimits,
};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// net_guard tests observe `/proc/net/tcp` and share the loopback stack, so
/// they are serialized: concurrent guards made the uid lookup racy and the
/// connection accounting noisy on loaded CI runners.
static SERIAL: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

/// A server that counts every accepted connection and answers one body.
struct Server {
    address: SocketAddr,
    hits: Arc<AtomicUsize>,
    last_request_line: Arc<Mutex<String>>,
    last_head: Arc<Mutex<String>>,
}

impl Server {
    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    fn last_request_line(&self) -> String {
        self.last_request_line.lock().unwrap().clone()
    }

    fn last_head(&self) -> String {
        self.last_head.lock().unwrap().clone()
    }
}

async fn serve(ip: &str, body: &'static str) -> Server {
    let ip: IpAddr = ip.parse().unwrap();
    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let last_request_line = Arc::new(Mutex::new(String::new()));
    let last_head = Arc::new(Mutex::new(String::new()));
    let counter = Arc::clone(&hits);
    let recorder = Arc::clone(&last_request_line);
    let head_recorder = Arc::clone(&last_head);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            let recorder = Arc::clone(&recorder);
            let head_recorder = Arc::clone(&head_recorder);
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
                *head_recorder.lock().unwrap() = text.into_owned();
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
        last_head,
    }
}

/// A server that echoes every byte back and never closes first.
async fn echo(ip: &str) -> SocketAddr {
    let ip: IpAddr = ip.parse().unwrap();
    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut chunk = [0u8; 1024];
                while let Ok(Ok(count)) =
                    tokio::time::timeout(Duration::from_secs(30), stream.read(&mut chunk)).await
                {
                    if count == 0 || stream.write_all(&chunk[..count]).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    address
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
    let _serial = SERIAL.acquire().await.unwrap();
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
    let _serial = SERIAL.acquire().await.unwrap();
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
    let _serial = SERIAL.acquire().await.unwrap();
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
    let _serial = SERIAL.acquire().await.unwrap();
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
    let _serial = SERIAL.acquire().await.unwrap();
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
    let _serial = SERIAL.acquire().await.unwrap();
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

/// A resolver that answers every name with the same address, so one test can
/// produce many distinct refused host names without a DNS server.
struct ConstantResolver {
    answer: IpAddr,
}

impl DestinationResolver for ConstantResolver {
    fn resolve(&self, _host: &str, port: u16) -> GuardResolving {
        let answer = self.answer;
        Box::pin(async move { Ok(vec![SocketAddr::new(answer, port)]) })
    }
}

/// A resolver that returns many addresses, like an authority that answers with
/// a long list.
struct ManyAddressesResolver {
    answers: Vec<IpAddr>,
}

impl DestinationResolver for ManyAddressesResolver {
    fn resolve(&self, _host: &str, port: u16) -> GuardResolving {
        let answers: Vec<SocketAddr> = self
            .answers
            .iter()
            .map(|address| SocketAddr::new(*address, port))
            .collect();
        Box::pin(async move { Ok(answers) })
    }
}

/// Standard base64, written independently of the guard's encoder so the test
/// does not prove the encoder against itself.
fn base64(input: &str) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes = input.as_bytes();
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let first = u32::from(chunk[0]);
        let second = u32::from(chunk.get(1).copied().unwrap_or(0));
        let third = u32::from(chunk.get(2).copied().unwrap_or(0));
        let triple = (first << 16) | (second << 8) | third;
        out.push(ALPHABET[(triple >> 18) as usize & 0x3f] as char);
        out.push(ALPHABET[(triple >> 12) as usize & 0x3f] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(triple >> 6) as usize & 0x3f] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[triple as usize & 0x3f] as char
        } else {
            '='
        });
    }
    out
}

/// Read until the peer closes, returning `None` when it stays open for `wait`.
///
/// [`read_to_end`] gives up on its own timeout, which cannot distinguish "the
/// guard closed the tunnel" from "the guard left it open", so the idle-budget
/// test needs this.
async fn closed_within(stream: &mut TcpStream, wait: Duration) -> Option<String> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match tokio::time::timeout(wait, stream.read(&mut chunk)).await {
            Ok(Ok(0)) | Ok(Err(_)) => return Some(String::from_utf8_lossy(&buffer).into_owned()),
            Ok(Ok(count)) => buffer.extend_from_slice(&chunk[..count]),
            Err(_) => return None,
        }
    }
}

/// Test-only limits, so the timeout paths run in seconds.
fn short_limits(idle: Duration) -> RelayLimits {
    RelayLimits {
        idle,
        lifetime: Duration::from_secs(30),
        dial: Duration::from_secs(5),
    }
}

// ---------------------------------------------------------------------------
// D-027 review, medium: the guard has to bound its own resource use.
// ---------------------------------------------------------------------------

/// A page can fire connections in a loop. Past the ceiling the guard refuses
/// the connection instead of spawning another relay task and upstream socket,
/// and it recovers once the client side releases them.
#[tokio::test(flavor = "multi_thread")]
async fn connections_beyond_the_ceiling_are_refused_and_released() {
    let _serial = SERIAL.acquire().await.unwrap();
    // A CI runner can transiently leave this scenario stuck before the guard
    // even registers the held connections (observed once with active=0 for
    // 60s on a run with no Rust diff from green). Retry the whole scenario on
    // a fresh guard and port so the verdict reflects the guard, not a freak
    // runtime state; three consecutive real failures still fail the test.
    for attempt in 1..=3u8 {
        match ceiling_scenario().await {
            Ok(()) => return,
            Err(reason) if attempt < 3 => {
                eprintln!("ceiling attempt {attempt} failed ({reason}); retrying on a fresh guard")
            }
            Err(reason) => panic!("ceiling scenario failed on every attempt: {reason}"),
        }
    }
}

async fn ceiling_scenario() -> Result<(), String> {
    let leak = serve("127.0.0.2", "internal-origin").await;
    let guard = NetGuard::new(loopback_policy()).with_allowed_hosts([String::from("127.0.0.1")]);
    let proxy = guard.start().await.unwrap();

    // Hold connections open without a request head: each one occupies a slot.
    let mut held = Vec::new();
    for _ in 0..rustscrapling_browser::MAX_CONCURRENT_CONNECTIONS {
        let stream = TcpStream::connect(("127.0.0.1", proxy.port()))
            .await
            .map_err(|error| format!("holding connect: {error}"))?;
        held.push(stream);
    }

    // The ceiling is only observable once the listener has accepted and
    // registered every held connection, so wait for that instead of racing
    // the accept loop under CI load.
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while proxy.active_connections() < rustscrapling_browser::MAX_CONCURRENT_CONNECTIONS {
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "held connections were not all registered: active={}",
                proxy.active_connections()
            ));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // The refusal only becomes observable once the listener has accepted the
    // held connections, so probe with a complete request and a bounded retry.
    let mut refusal = None;
    for _ in 0..100 {
        let mut probe = TcpStream::connect(("127.0.0.1", proxy.port()))
            .await
            .map_err(|error| format!("probe connect: {error}"))?;
        probe
            .write_all(b"CONNECT 127.0.0.1:9 HTTP/1.1\r\n\r\n")
            .await
            .map_err(|error| format!("probe write: {error}"))?;
        let status = status_of(&read_head(&mut probe).await);
        if status == 503 {
            refusal = Some(status);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    if refusal != Some(503) {
        return Err("a connection past the ceiling was not refused with 503".to_owned());
    }
    if leak.hits() != 0 {
        return Err("a refused connection dialled".to_owned());
    }

    drop(held);
    // Slots are released when the held connections are gone: a normal request
    // is served again (502 here — nothing listens on port 9 — but not 503).
    // The release happens in the relay task, so wait for the ceiling to
    // actually drop before probing.
    let release_deadline = std::time::Instant::now() + Duration::from_secs(60);
    while proxy.active_connections() >= rustscrapling_browser::MAX_CONCURRENT_CONNECTIONS {
        if std::time::Instant::now() >= release_deadline {
            return Err("the ceiling did not drop after the held connections closed".to_owned());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut served = None;
    for _ in 0..100 {
        let mut after = TcpStream::connect(("127.0.0.1", proxy.port()))
            .await
            .map_err(|error| format!("release probe connect: {error}"))?;
        after
            .write_all(b"CONNECT 127.0.0.1:9 HTTP/1.1\r\n\r\n")
            .await
            .map_err(|error| format!("release probe write: {error}"))?;
        let status = status_of(&read_head(&mut after).await);
        if status != 503 {
            served = Some(status);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    if served != Some(502) {
        return Err(format!(
            "the ceiling did not drop back once the connections closed: served={served:?}"
        ));
    }
    Ok(())
}

/// A tunnel that stops moving data is closed by the idle budget, so a page
/// cannot park connections forever by connecting and staying silent.
#[tokio::test(flavor = "multi_thread")]
async fn a_silent_tunnel_is_closed_by_the_idle_budget() {
    let _serial = SERIAL.acquire().await.unwrap();
    let upstream = echo("127.0.0.1").await;
    let guard = NetGuard::new(loopback_policy())
        .with_allowed_hosts([String::from("127.0.0.1")])
        .with_relay_limits(short_limits(Duration::from_millis(300)));
    let proxy = guard.start().await.unwrap();

    let mut stream = TcpStream::connect(("127.0.0.1", proxy.port()))
        .await
        .unwrap();
    stream
        .write_all(format!("CONNECT 127.0.0.1:{} HTTP/1.1\r\n\r\n", upstream.port()).as_bytes())
        .await
        .unwrap();
    assert_eq!(status_of(&read_head(&mut stream).await), 200);
    // The tunnel is established and then stays silent.
    let closed = closed_within(&mut stream, Duration::from_secs(10)).await;
    assert!(
        closed.is_some(),
        "the idle tunnel was never closed; the relay has no idle budget"
    );
    assert_eq!(closed.unwrap(), "", "the silent tunnel carried no bytes");
}

/// The idle budget must not cut a tunnel that is actually moving data.
#[tokio::test(flavor = "multi_thread")]
async fn a_busy_tunnel_survives_the_idle_budget() {
    let _serial = SERIAL.acquire().await.unwrap();
    let upstream = echo("127.0.0.1").await;
    let guard = NetGuard::new(loopback_policy())
        .with_allowed_hosts([String::from("127.0.0.1")])
        .with_relay_limits(short_limits(Duration::from_secs(1)));
    let proxy = guard.start().await.unwrap();

    let mut stream = TcpStream::connect(("127.0.0.1", proxy.port()))
        .await
        .unwrap();
    stream
        .write_all(format!("CONNECT 127.0.0.1:{} HTTP/1.1\r\n\r\n", upstream.port()).as_bytes())
        .await
        .unwrap();
    assert_eq!(status_of(&read_head(&mut stream).await), 200);

    // Four seconds spanning several idle-check ticks, with traffic throughout.
    let mut buffer = [0u8; 1];
    for _ in 0..10 {
        stream.write_all(b"x").await.unwrap();
        let read = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buffer)).await;
        assert_eq!(read.expect("a busy tunnel was closed").unwrap(), 1);
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    stream.write_all(b"still-here").await.unwrap();
    let mut echoed = [0u8; 10];
    tokio::time::timeout(Duration::from_secs(2), stream.read_exact(&mut echoed))
        .await
        .expect("the tunnel closed although it was carrying traffic")
        .unwrap();
    assert_eq!(&echoed, b"still-here");
}

/// A name whose answer list is long must not hold a request open for
/// `answers × CONNECT_TIMEOUT`: the dial has one budget for the whole list.
#[tokio::test(flavor = "multi_thread")]
async fn the_dial_budget_bounds_a_long_answer_list() {
    let _serial = SERIAL.acquire().await.unwrap();
    // TEST-NET-1/2/3 and a few private literals: nothing answers, so every
    // attempt would spend its own 30 second connect timeout without a budget.
    let answers: Vec<IpAddr> = (1..=6u8)
        .flat_map(|index| {
            [
                IpAddr::from([192, 0, 2, index]),
                IpAddr::from([198, 51, 100, index]),
                IpAddr::from([203, 0, 113, index]),
                IpAddr::from([10, 255, 255, index]),
            ]
        })
        .collect();
    let guard = NetGuard::new(loopback_policy())
        .with_resolver(Arc::new(ManyAddressesResolver { answers }))
        .with_allowed_hosts([String::from("slow.test")])
        .with_relay_limits(RelayLimits {
            dial: Duration::from_millis(300),
            ..short_limits(Duration::from_secs(30))
        });
    let proxy = guard.start().await.unwrap();

    let mut stream = TcpStream::connect(("127.0.0.1", proxy.port()))
        .await
        .unwrap();
    stream
        .write_all(b"CONNECT slow.test:80 HTTP/1.1\r\n\r\n")
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let status = tokio::time::timeout(Duration::from_secs(10), read_head(&mut stream))
        .await
        .expect("the dial outlived its budget");
    assert_eq!(status_of(&status), 502);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the dial spent {:?} on one request",
        started.elapsed()
    );
}

// ---------------------------------------------------------------------------
// D-027 review, low: self-dial, refusal reporting, and proxy authentication.
// ---------------------------------------------------------------------------

/// A page that finds the guard's port must not make the guard dial itself,
/// even when the host is allowlisted (a fixture origin is `127.0.0.1:P`).
#[tokio::test(flavor = "multi_thread")]
async fn the_guard_never_dials_its_own_listener() {
    let _serial = SERIAL.acquire().await.unwrap();
    let allowed = serve("127.0.0.1", "allowed-origin").await;
    let guard = NetGuard::new(loopback_policy()).with_allowed_hosts([String::from("127.0.0.1")]);
    let proxy = guard.start().await.unwrap();

    let mut self_dial = TcpStream::connect(("127.0.0.1", proxy.port()))
        .await
        .unwrap();
    self_dial
        .write_all(format!("CONNECT 127.0.0.1:{} HTTP/1.1\r\n\r\n", proxy.port()).as_bytes())
        .await
        .unwrap();
    assert_eq!(status_of(&read_head(&mut self_dial).await), 403);
    assert!(
        proxy.blocked_hosts().is_empty(),
        "the guard's own address is not a refused destination: {:?}",
        proxy.blocked_hosts()
    );

    // The allowlisted origin on another port still works.
    let mut stream = TcpStream::connect(("127.0.0.1", proxy.port()))
        .await
        .unwrap();
    stream
        .write_all(
            format!(
                "GET http://127.0.0.1:{}/still HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
                allowed.address.port()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let response = read_to_end(&mut stream).await;
    assert!(response.contains("allowed-origin"), "{response}");
}

/// A flood of distinct refused names must not leave the caller with an empty
/// record (which would be reported as a successful empty page).
#[tokio::test(flavor = "multi_thread")]
async fn the_newest_refusals_survive_a_flood_of_names() {
    let _serial = SERIAL.acquire().await.unwrap();
    let guard = NetGuard::new(loopback_policy()).with_resolver(Arc::new(ConstantResolver {
        answer: IpAddr::from([127, 0, 0, 2]),
    }));
    let proxy = guard.start().await.unwrap();
    for index in 0..40 {
        let mut stream = TcpStream::connect(("127.0.0.1", proxy.port()))
            .await
            .unwrap();
        stream
            .write_all(format!("CONNECT refused{index}.test:80 HTTP/1.1\r\n\r\n").as_bytes())
            .await
            .unwrap();
        assert_eq!(status_of(&read_head(&mut stream).await), 403);
    }
    let blocked = proxy.take_blocked_hosts();
    assert!(!blocked.is_empty(), "the refusal record went empty");
    assert!(
        blocked.iter().any(|host| host == "refused39.test"),
        "the newest refusal is missing: {blocked:?}"
    );
    assert!(
        blocked.len() <= 32,
        "the record still has to be bounded: {blocked:?}"
    );
}

/// The token a guard generates hides it from other local processes: only the
/// exact `Proxy-Authorization` value is accepted, and neither a missing nor a
/// wrong credential ever reaches a destination.
#[tokio::test(flavor = "multi_thread")]
async fn a_token_guard_requires_its_own_credential() {
    let _serial = SERIAL.acquire().await.unwrap();
    let allowed = serve("127.0.0.1", "allowed-origin").await;
    let leak = serve("127.0.0.2", "internal-origin").await;
    let guard = NetGuard::new(loopback_policy())
        .with_allowed_hosts([String::from("127.0.0.1")])
        .with_proxy_token();
    let proxy = guard.start().await.unwrap();
    assert!(proxy.requires_authorization());
    let endpoint = proxy.endpoint();
    let credentials = endpoint
        .trim_start_matches("http://")
        .split_once('@')
        .expect("the authenticated endpoint carries userinfo")
        .0
        .to_owned();
    let authorization = format!("Proxy-Authorization: Basic {}", base64(&credentials));

    // No credential, and a wrong one, are refused before any check or dial.
    for header in [
        String::new(),
        "Proxy-Authorization: Basic d3Jvbmc6d3Jvbmc=\r\n".to_owned(),
    ] {
        for target in [
            format!(
                "CONNECT 127.0.0.1:{} HTTP/1.1\r\n{header}\r\n",
                allowed.address.port()
            ),
            format!(
                "GET http://127.0.0.2:{}/steal HTTP/1.1\r\nHost: 127.0.0.2\r\n{header}\r\n",
                leak.address.port()
            ),
        ] {
            let target_line = target.lines().next().unwrap_or_default().to_owned();
            let mut stream = TcpStream::connect(("127.0.0.1", proxy.port()))
                .await
                .unwrap();
            stream.write_all(target.as_bytes()).await.unwrap();
            let response = read_head(&mut stream).await;
            assert_eq!(
                status_of(&response),
                407,
                "unauthenticated case {header:?} → {target_line}: {response}"
            );
            assert!(
                response.contains("Proxy-Authenticate: Basic"),
                "a 407 has to challenge ({header:?} → {target_line}): {response}"
            );
        }
    }
    assert_eq!(allowed.hits(), 0, "an unauthenticated request was served");
    assert_eq!(leak.hits(), 0);
    assert!(
        proxy.blocked_hosts().is_empty(),
        "an unauthenticated request is not a destination refusal"
    );

    // The credential from `endpoint()` works for a tunnel and a forwarded
    // request, and is not forwarded upstream.
    let mut tunnel = TcpStream::connect(("127.0.0.1", proxy.port()))
        .await
        .unwrap();
    tunnel
        .write_all(
            format!(
                "CONNECT 127.0.0.1:{} HTTP/1.1\r\n{authorization}\r\n\r\n",
                allowed.address.port()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    assert_eq!(status_of(&read_head(&mut tunnel).await), 200);
    tunnel
        .write_all(b"GET /tunnel HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    assert!(read_to_end(&mut tunnel).await.contains("allowed-origin"));

    let mut forwarded = TcpStream::connect(("127.0.0.1", proxy.port()))
        .await
        .unwrap();
    forwarded
        .write_all(
            format!(
                "GET http://127.0.0.1:{}/auth HTTP/1.1\r\nHost: 127.0.0.1\r\n{authorization}\r\nConnection: close\r\n\r\n",
                allowed.address.port()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    assert!(read_to_end(&mut forwarded).await.contains("allowed-origin"));
    assert!(
        !allowed
            .last_head()
            .to_ascii_lowercase()
            .contains("proxy-authorization"),
        "the proxy credential leaked upstream: {}",
        allowed.last_head()
    );
}

/// Chrome keeps the last occurrence of a switch, so `extra_args` could replace
/// the guard's proxy without an error. A guarded launch refuses those switches.
#[tokio::test(flavor = "multi_thread")]
async fn a_guarded_launch_refuses_switches_that_would_disable_the_guard() {
    // A path that exists but is never executed: the refusal happens before the
    // spawn, so no browser is needed here.
    let executable = std::env::current_exe().unwrap();
    for (extra, expected) in [
        ("--proxy-server=http://127.0.0.1:1", "--proxy-server"),
        ("--proxy-bypass-list=*", "--proxy-bypass-list"),
        ("--no-proxy-server", "--no-proxy-server"),
        ("--enable-quic", "--enable-quic"),
    ] {
        let mut options = LaunchOptions::new(&executable);
        options.extra_args.push(extra.to_owned());
        options.net_guard = Some(NetGuard::new(loopback_policy()));
        let error = match BrowserClient::launch(options).await {
            Ok(_) => panic!("{extra} was accepted although it disables the guard"),
            Err(error) => error,
        };
        let message = error.to_string();
        assert!(
            message.contains(expected) && message.contains("extra_args"),
            "{extra}: {message}"
        );
    }

    // Switches that cannot reach around the proxy keep working: the Chrome E2E
    // launches with `--host-resolver-rules` through `extra_args` and still
    // reaches the guard, so only the egress switches above are refused.
}
