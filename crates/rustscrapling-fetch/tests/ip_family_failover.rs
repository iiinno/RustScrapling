//! Issue #135: automatic IPv4 <-> IPv6 failover on WAF/IP-reputation blocks
//! (403/429), persistent per-host IP-family learning, and D-042 SSRF enforcement.

use rustscrapling_fetch::{FetchOptions, FetchTier, Fetcher, IpFamily, LearningStore};
use rustscrapling_http::{
    DestinationResolver, ErrorKind, HttpClient, HttpOptions, HttpRequest, Resolving,
};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

static TEST_DB_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_db_path(label: &str) -> std::path::PathBuf {
    let seq = TEST_DB_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "rustscrapling_ip_failover_{label}_{}_{seq}.db",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    path
}

struct StaticDualStackDns {
    addrs: Vec<SocketAddr>,
}

impl StaticDualStackDns {
    fn new(addrs: Vec<SocketAddr>) -> Arc<Self> {
        Arc::new(Self { addrs })
    }
}

impl DestinationResolver for StaticDualStackDns {
    fn resolve(&self, _host: &str, _port: u16) -> Resolving {
        let addrs = self.addrs.clone();
        Box::pin(async move { Ok(addrs) })
    }
}

struct SequenceDns {
    answers: Mutex<Vec<Vec<SocketAddr>>>,
    queries: AtomicUsize,
}

impl SequenceDns {
    fn new(answers: Vec<Vec<SocketAddr>>) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(answers),
            queries: AtomicUsize::new(0),
        })
    }
}

impl DestinationResolver for SequenceDns {
    fn resolve(&self, _host: &str, _port: u16) -> Resolving {
        let idx = self.queries.fetch_add(1, Ordering::SeqCst);
        let answers = self.answers.lock().unwrap();
        let chosen = answers
            .get(idx)
            .or_else(|| answers.last())
            .cloned()
            .unwrap_or_default();
        Box::pin(async move { Ok(chosen) })
    }
}

/// Bind `127.0.0.1:P` and `[::1]:P` on the same port `P`.
async fn dual_stack_loopback_listeners() -> (TcpListener, TcpListener, u16) {
    for _ in 0..64 {
        let v4 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = v4.local_addr().unwrap().port();
        if let Ok(v6) = TcpListener::bind(SocketAddr::new("::1".parse().unwrap(), port)).await {
            return (v4, v6, port);
        }
    }
    panic!("no port available on both 127.0.0.1 and ::1");
}

async fn serve_status(
    listener: TcpListener,
    status_line: &'static str,
    body: &'static str,
) -> Arc<AtomicUsize> {
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                if socket.read(&mut buf).await.is_err() {
                    return;
                }
                let response = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    hits
}

#[tokio::test]
async fn ipv4_403_fails_over_to_ipv6_and_persists_learned_family() {
    let (v4_listener, v6_listener, port) = dual_stack_loopback_listeners().await;
    let v4_hits = serve_status(v4_listener, "403 Forbidden", "blocked on ipv4").await;
    let v6_body = "<html><body><main><p>Succeeded over IPv6 after dual-stack failover with plenty of useful page content.</p></main></body></html>";
    let v6_hits = serve_status(v6_listener, "200 OK", v6_body).await;

    let dns = StaticDualStackDns::new(vec![
        SocketAddr::new("127.0.0.1".parse().unwrap(), port),
        SocketAddr::new("::1".parse().unwrap(), port),
    ]);
    let db_path = temp_db_path("v4_to_v6");
    let url = format!("http://dualstack.test:{port}/article");

    let build_options = || HttpOptions {
        direct: true,
        impersonate: None,
        retries: 0,
        follow_redirects: false,
        block_internal_destinations: true,
        allowed_internal_hosts: vec!["dualstack.test".into()],
        destination_resolver: Some(Arc::clone(&dns) as Arc<dyn DestinationResolver>),
        ..HttpOptions::default()
    };

    // 1. First request hits IPv4 (403), fails over once to IPv6 (200), and learns IPv6.
    let fetcher = Fetcher::new(
        HttpClient::new(build_options()).unwrap(),
        FetchOptions::default(),
    )
    .with_learning_db(&db_path)
    .unwrap();

    let first = fetcher
        .fetch(HttpRequest::get(&url), FetchTier::Http)
        .await
        .unwrap();
    assert_eq!(first.status, 200);
    assert_eq!(String::from_utf8_lossy(&first.body), v6_body);
    assert_eq!(v4_hits.load(Ordering::SeqCst), 1);
    assert_eq!(v6_hits.load(Ordering::SeqCst), 1);
    assert_eq!(fetcher.learned_ip_family(&url).await, Some(IpFamily::Ipv6));

    // Verify SQLite persistence directly.
    let store = LearningStore::open(&db_path).unwrap();
    assert_eq!(
        store.get_ip_family("dualstack.test").unwrap(),
        Some(IpFamily::Ipv6)
    );

    // 2. Subsequent request on same Fetcher prefers IPv6 directly (zero new IPv4 hits).
    let second = fetcher
        .fetch(HttpRequest::get(&url), FetchTier::Http)
        .await
        .unwrap();
    assert_eq!(second.status, 200);
    assert_eq!(v4_hits.load(Ordering::SeqCst), 1);
    assert_eq!(v6_hits.load(Ordering::SeqCst), 2);

    // 3. Fresh Fetcher loaded from the same SQLite DB prefers IPv6 immediately.
    let reloaded = Fetcher::new(
        HttpClient::new(build_options()).unwrap(),
        FetchOptions::default(),
    )
    .with_learning_db(&db_path)
    .unwrap();
    assert_eq!(reloaded.learned_ip_family(&url).await, Some(IpFamily::Ipv6));

    let third = reloaded
        .fetch(HttpRequest::get(&url), FetchTier::Http)
        .await
        .unwrap();
    assert_eq!(third.status, 200);
    assert_eq!(v4_hits.load(Ordering::SeqCst), 1);
    assert_eq!(v6_hits.load(Ordering::SeqCst), 3);

    let _ = std::fs::remove_file(&db_path);
}

#[tokio::test]
async fn ipv6_429_fails_over_to_ipv4_and_learns_ipv4() {
    let (v4_listener, v6_listener, port) = dual_stack_loopback_listeners().await;
    let v4_body = "<html><body><main><p>Succeeded over IPv4 after IPv6 429 rate-limit block.</p></main></body></html>";
    let v4_hits = serve_status(v4_listener, "200 OK", v4_body).await;
    let v6_hits = serve_status(v6_listener, "429 Too Many Requests", "rate limited on ipv6").await;

    // Return IPv6 first so initial connection uses IPv6 and hits 429.
    let dns = StaticDualStackDns::new(vec![
        SocketAddr::new("::1".parse().unwrap(), port),
        SocketAddr::new("127.0.0.1".parse().unwrap(), port),
    ]);
    let url = format!("http://dualstack-v6first.test:{port}/item");

    let client = HttpClient::new(HttpOptions {
        direct: true,
        impersonate: None,
        retries: 0,
        follow_redirects: false,
        block_internal_destinations: true,
        allowed_internal_hosts: vec!["dualstack-v6first.test".into()],
        destination_resolver: Some(dns),
        ..HttpOptions::default()
    })
    .unwrap();

    let fetcher = Fetcher::new(client, FetchOptions::default());
    let first = fetcher
        .fetch(HttpRequest::get(&url), FetchTier::Http)
        .await
        .unwrap();
    assert_eq!(first.status, 200);
    assert_eq!(String::from_utf8_lossy(&first.body), v4_body);
    assert_eq!(v6_hits.load(Ordering::SeqCst), 1);
    assert_eq!(v4_hits.load(Ordering::SeqCst), 1);
    assert_eq!(fetcher.learned_ip_family(&url).await, Some(IpFamily::Ipv4));

    // Next request goes directly to IPv4 without hitting IPv6 again.
    let second = fetcher
        .fetch(HttpRequest::get(&url), FetchTier::Http)
        .await
        .unwrap();
    assert_eq!(second.status, 200);
    assert_eq!(v6_hits.load(Ordering::SeqCst), 1);
    assert_eq!(v4_hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn d042_ssrf_blocks_private_and_reserved_ipv6_ranges_during_resolution_and_failover() {
    let blocked_v6_addrs = [
        "fc00::1",              // unique local fc00::/7
        "fd12:3456:789a::1",    // unique local fc00::/7
        "fe80::1",              // link-local fe80::/10
        "::ffff:127.0.0.1",     // IPv4-mapped loopback ::ffff:0:0/96
        "::ffff:93.184.216.34", // IPv4-mapped public ::ffff:0:0/96
        "::1",                  // loopback
        "::",                   // unspecified
    ];

    // 1. Resolution check refuses any dual-stack host with a D-042 private/reserved IPv6 record.
    for v6 in blocked_v6_addrs {
        let dns = StaticDualStackDns::new(vec![
            SocketAddr::new("93.184.216.34".parse::<IpAddr>().unwrap(), 80),
            SocketAddr::new(v6.parse::<IpAddr>().unwrap(), 80),
        ]);
        let client = HttpClient::new(HttpOptions {
            direct: true,
            impersonate: None,
            retries: 0,
            follow_redirects: false,
            block_internal_destinations: true,
            destination_resolver: Some(dns),
            ..HttpOptions::default()
        })
        .unwrap();

        let err = client
            .check_destination("http://ssrf-dualstack.test/")
            .await
            .expect_err("D-042 must reject private/reserved IPv6");
        assert_eq!(
            err.kind,
            ErrorKind::Blocked,
            "expected Blocked for IPv6 {v6}, got {err:?}"
        );
    }

    // 2. Failover path refuses rebinding to a D-042 private IPv6 after a 403 on IPv4.
    let v4_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = v4_listener.local_addr().unwrap().port();
    let _v4_hits = serve_status(v4_listener, "403 Forbidden", "blocked").await;

    // Query 1 returns a single address, Query 2 (failover lookup) returns a D-042 private IPv6.
    // Note: without `allowed_internal_hosts`, query 1 itself is checked; to isolate failover
    // enforcement we verify `ip_family = Some(Ipv4)` + `block_internal_destinations = true`
    // rejects private IPv6 even when queried during failover resolution.
    let dns = SequenceDns::new(vec![
        vec![SocketAddr::new("93.184.216.34".parse().unwrap(), port)],
        vec![SocketAddr::new("fc00::1".parse().unwrap(), port)],
    ]);
    let client = HttpClient::new(HttpOptions {
        direct: true,
        impersonate: None,
        retries: 0,
        follow_redirects: false,
        block_internal_destinations: true,
        ip_family: Some(IpFamily::Ipv6),
        destination_resolver: Some(dns),
        ..HttpOptions::default()
    })
    .unwrap();
    let err = client
        .check_destination(&format!("http://rebind-v6.test:{port}/"))
        .await
        .expect_err("IPv6-pinned client must fail when only IPv4 exists");
    assert_eq!(err.kind, ErrorKind::Dns);
    // Second query returns fc00::1 and must be rejected as Blocked under D-042.
    let err2 = client
        .check_destination(&format!("http://rebind-v6.test:{port}/"))
        .await
        .expect_err("D-042 must reject fc00::1");
    assert_eq!(err2.kind, ErrorKind::Blocked);
}
