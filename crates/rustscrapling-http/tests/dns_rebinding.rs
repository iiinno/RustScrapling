//! Plan 7.1 / G-11 / D-014 / D-023: the addresses that pass the destination
//! check are the addresses the connection dials.
//!
//! The check and the connection used to resolve a name separately, so a name
//! whose answer changes between those two lookups (DNS rebinding) could be
//! checked as a public address and dialled as a loopback one. These tests drive
//! that exact sequence with [`DestinationResolver`] instead of a DNS server:
//! the first answer is the one the check sees, every later answer is the one a
//! re-resolution would have used. The two servers listen on `127.0.0.1` and
//! `127.0.0.2`, which share the port number but are separate loopback
//! addresses, so the port cannot mask which address was dialled. (Linux treats
//! all of `127.0.0.0/8` as local, which is the platform this suite runs on.)

use rustscrapling_http::{
    DestinationResolver, ErrorKind, HttpClient, HttpOptions, ProxyRotator, Resolving,
};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const HOST: &str = "rebind.test";
const SECOND_HOST: &str = "second.test";

/// A DNS server that rebinds: query *n* gets answer *n*, and every query after
/// the list ends gets the last answer.
struct RebindingDns {
    answers: Mutex<Vec<Vec<SocketAddr>>>,
    queries: AtomicUsize,
}

impl RebindingDns {
    fn new(answers: Vec<Vec<SocketAddr>>) -> Arc<Self> {
        assert!(!answers.is_empty());
        Arc::new(Self {
            answers: Mutex::new(answers),
            queries: AtomicUsize::new(0),
        })
    }

    fn queries(&self) -> usize {
        self.queries.load(Ordering::SeqCst)
    }
}

impl DestinationResolver for RebindingDns {
    fn resolve(&self, _host: &str, _port: u16) -> Resolving {
        let query = self.queries.fetch_add(1, Ordering::SeqCst);
        let answers = self.answers.lock().unwrap();
        let answer = answers
            .get(query)
            .or_else(|| answers.last())
            .cloned()
            .unwrap_or_default();
        Box::pin(async move { Ok(answer) })
    }
}

fn socket(address: &str, port: u16) -> Vec<SocketAddr> {
    let ip: std::net::IpAddr = address.parse().unwrap();
    vec![SocketAddr::new(ip, port)]
}

/// Accept every connection, count it and answer `body`.
async fn serve(listener: TcpListener, body: &'static str) -> Arc<AtomicUsize> {
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buffer = [0u8; 4096];
                if socket.read(&mut buffer).await.is_err() {
                    return;
                }
                let mut response = String::from("HTTP/1.1 200 OK\r\n");
                response.push_str(&format!("Content-Length: {}\r\n", body.len()));
                response.push_str("Connection: close\r\n\r\n");
                response.push_str(body);
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    hits
}

/// Two loopback servers that own the same port number on different addresses.
async fn same_port_servers() -> (TcpListener, TcpListener, u16) {
    for _ in 0..64 {
        let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = first.local_addr().unwrap().port();
        if let Ok(second) = TcpListener::bind(("127.0.0.2", port)).await {
            return (first, second, port);
        }
    }
    panic!("no port is free on both 127.0.0.1 and 127.0.0.2");
}

fn options(dns: Arc<RebindingDns>, allowed: &[&str]) -> HttpOptions {
    HttpOptions {
        direct: true,
        impersonate: None,
        retries: 0,
        follow_redirects: false,
        block_internal_destinations: true,
        allowed_internal_hosts: allowed.iter().map(|host| (*host).to_owned()).collect(),
        destination_resolver: Some(dns),
        ..HttpOptions::default()
    }
}

#[tokio::test]
async fn checked_addresses_are_the_dialled_addresses() {
    let (first, second, port) = same_port_servers().await;
    let first_hits = serve(first, "checked destination").await;
    let second_hits = serve(second, "rebound destination").await;
    // The check sees 127.0.0.1; anything that re-resolves would get 127.0.0.2.
    let dns = RebindingDns::new(vec![socket("127.0.0.1", port), socket("127.0.0.2", port)]);
    let settings = options(Arc::clone(&dns), &[HOST]);
    let client = HttpClient::new(settings).unwrap();
    let response = client
        .get(format!("http://{HOST}:{port}/ok"))
        .await
        .expect("the checked address is allowed");
    assert_eq!(response.body, b"checked destination");
    assert_eq!(dns.queries(), 1, "the connection must not resolve again");
    assert_eq!(first_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        second_hits.load(Ordering::SeqCst),
        0,
        "the rebound address must never be contacted"
    );
    assert_eq!(
        client.pinned_addresses(HOST),
        Some(vec!["127.0.0.1".parse().unwrap()])
    );
}

#[tokio::test]
async fn a_public_answer_is_pinned_and_never_replaced_by_the_rebound_one() {
    // The literal DNS-rebinding sequence: 93.184.216.34 (a public address)
    // first, then loopback. No request is sent, so no packet leaves the
    // machine: the pin the connection would use is asserted directly.
    let dns = RebindingDns::new(vec![socket("93.184.216.34", 443), socket("127.0.0.1", 443)]);
    let settings = options(Arc::clone(&dns), &[]);
    let client = HttpClient::new(settings).unwrap();
    client
        .check_destination(&format!("http://{HOST}/private"))
        .await
        .expect("a public answer passes the check");
    assert_eq!(
        client.pinned_addresses(HOST),
        Some(vec!["93.184.216.34".parse().unwrap()])
    );
    // The second answer a re-resolution would have returned is loopback; the
    // pinned address stays the checked one, so it can never be dialled.
    let rebound = dns.resolve(HOST, 80).await.unwrap();
    assert_eq!(rebound.len(), 1);
    assert!(rebound[0].ip().is_loopback());
    assert_ne!(
        client.pinned_addresses(HOST),
        Some(vec!["127.0.0.1".parse().unwrap()])
    );
    assert_eq!(dns.queries(), 2);
}

#[tokio::test]
async fn internal_answers_are_refused_before_any_connection() {
    let (first, second, port) = same_port_servers().await;
    let first_hits = serve(first, "internal").await;
    let second_hits = serve(second, "internal").await;
    let dns = RebindingDns::new(vec![socket("127.0.0.1", port)]);
    let settings = options(Arc::clone(&dns), &[]);
    let client = HttpClient::new(settings).unwrap();
    let error = client
        .get(format!("http://{HOST}:{port}/private"))
        .await
        .expect_err("a loopback answer is refused");
    assert_eq!(error.kind, ErrorKind::Blocked);
    assert!(error.to_string().contains("internal"), "{error}");
    assert!(!error.to_string().contains(&port.to_string()), "{error}");
    assert_eq!(client.pinned_addresses(HOST), None);
    assert_eq!(first_hits.load(Ordering::SeqCst), 0);
    assert_eq!(second_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn redirects_to_rebound_names_are_refused_before_connecting() {
    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = target.local_addr().unwrap().port();
    let target_hits = serve(target, "internal page").await;
    let redirector = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redirector_port = redirector.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = redirector.accept().await {
            tokio::spawn(async move {
                let mut buffer = [0u8; 4096];
                if socket.read(&mut buffer).await.is_err() {
                    return;
                }
                let mut response = String::from("HTTP/1.1 302 Found\r\n");
                response.push_str(&format!("Location: http://{HOST}:{port}/secret\r\n"));
                response.push_str("Content-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    // `safe` redirects only check the target hop, so the policy flag stays off
    // and the injected resolver proves which answer the check saw.
    let dns = RebindingDns::new(vec![socket("127.0.0.1", port)]);
    let mut settings = options(dns, &[]);
    settings.follow_redirects = true;
    settings.safe_redirects = true;
    settings.block_internal_destinations = false;
    let client = HttpClient::new(settings).unwrap();
    let started = Instant::now();
    let error = client
        .get(format!("http://127.0.0.1:{redirector_port}/from"))
        .await
        .expect_err("the redirect target is internal");
    assert_eq!(error.kind, ErrorKind::Blocked);
    assert!(error.to_string().contains("redirect"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(target_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn clients_without_the_policy_do_not_pin_or_check() {
    let dns = RebindingDns::new(vec![socket("127.0.0.1", 9)]);
    let resolver: Arc<dyn DestinationResolver> = dns.clone();
    let client = HttpClient::new(HttpOptions {
        direct: true,
        impersonate: None,
        retries: 0,
        follow_redirects: false,
        destination_resolver: Some(resolver),
        ..HttpOptions::default()
    })
    .unwrap();
    // The guard is opt-in: nothing was resolved by the check, and the name is
    // only looked up by the connection itself (the system resolver cannot
    // resolve this name, so the request fails before any socket is opened).
    assert_eq!(client.pinned_addresses(HOST), None);
    let error = client
        .get(format!("http://{HOST}/private"))
        .await
        .expect_err("the system resolver does not know this name");
    let kind = error.kind;
    assert!(matches!(kind, ErrorKind::Dns | ErrorKind::Transport));
    assert_eq!(dns.queries(), 0);
}

#[tokio::test]
async fn each_redirect_hop_is_resolved_exactly_once() {
    let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let first_port = first.local_addr().unwrap().port();
    let second = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let second_port = second.local_addr().unwrap().port();
    let second_hits = serve(second, "second hop").await;
    let location = format!("http://{SECOND_HOST}:{second_port}/ok");
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = first.accept().await {
            let location = location.clone();
            tokio::spawn(async move {
                let mut buffer = [0u8; 4096];
                if socket.read(&mut buffer).await.is_err() {
                    return;
                }
                let response = format!(
                    "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    // Both names pass the check (loopback is allowed explicitly here). One
    // resolution per hop means two queries: the first URL and the redirect
    // target. The walker used to check the target and then `request_hop`
    // resolved it again (D-024).
    let dns = RebindingDns::new(vec![socket("127.0.0.1", 80)]);
    let mut settings = options(Arc::clone(&dns), &[HOST, SECOND_HOST]);
    settings.follow_redirects = true;
    let client = HttpClient::new(settings).unwrap();
    let response = client
        .get(format!("http://{HOST}:{first_port}/from"))
        .await
        .expect("both hops are allowed");
    assert_eq!(response.body, b"second hop");
    assert_eq!(
        dns.queries(),
        2,
        "one resolution per hop: the redirect target is not resolved twice"
    );
    assert_eq!(second_hits.load(Ordering::SeqCst), 1);
}

/// D-024: a proxy would resolve the destination at the proxy, so the checked
/// addresses would not be the dialled ones. The combination is refused; the
/// same proxy stays usable when the policy is off.
#[test]
fn the_policy_refuses_clients_with_a_proxy() {
    let base = HttpOptions {
        impersonate: None,
        direct: false,
        block_internal_destinations: true,
        ..HttpOptions::default()
    };
    let proxy = "http://127.0.0.1:9".to_owned();
    let configurations = [
        HttpOptions {
            proxy: Some(proxy.clone()),
            ..base.clone()
        },
        HttpOptions {
            proxies: [("http".to_owned(), proxy.clone())].into(),
            ..base.clone()
        },
        HttpOptions {
            proxy_rotator: Some(ProxyRotator::new(vec![proxy.clone()]).unwrap()),
            ..base.clone()
        },
    ];
    for settings in configurations {
        let error = HttpClient::new(settings)
            .err()
            .expect("a proxy cannot be combined with the destination policy");
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        assert!(error.message.contains("proxy"), "{error}");
        assert!(
            !error.message.contains("127.0.0.1"),
            "the refusal must not echo the proxy URL: {error}"
        );
    }
    assert!(HttpClient::new(HttpOptions {
        proxy: Some(proxy),
        ..HttpOptions::default()
    })
    .is_ok());
}

/// Issue #153: when a proxy is configured, `follow_redirects="safe"` must not
/// fail on local DNS returning fake/reserved IPs (like `198.18.0.0/15`) for
/// non-literal hostnames, while still rejecting literal internal IPs and
/// keeping strict DNS checking (with IP + range in the error) in direct mode.
#[tokio::test]
async fn safe_redirects_allows_proxied_hostname_and_rejects_direct_internal_with_ip_and_range() {
    // (a) Local HTTP proxy serving a same-host redirect on a public hostname
    // and a redirect to a literal loopback IP.
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = proxy_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = proxy_listener.accept().await {
            tokio::spawn(async move {
                let mut buffer = [0u8; 4096];
                let Ok(n) = socket.read(&mut buffer).await else {
                    return;
                };
                let request = String::from_utf8_lossy(&buffer[..n]);
                let first_line = request.lines().next().unwrap_or("");
                let response = if first_line.contains("/cookies/set") {
                    "HTTP/1.1 302 Found\r\nLocation: /cookies\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else if first_line.contains("/to-literal-loopback") {
                    "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 9\r\nConnection: close\r\n\r\n{\"ok\": 1}"
                };
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    // Local DNS returns a TUN/fake-IP benchmarking address (`198.18.0.1`).
    let fake_ip_dns = RebindingDns::new(vec![socket("198.18.0.1", 80)]);
    let proxied = HttpClient::new(HttpOptions {
        direct: false,
        proxy: Some(format!("http://127.0.0.1:{proxy_port}")),
        impersonate: None,
        retries: 0,
        follow_redirects: true,
        safe_redirects: true,
        block_internal_destinations: false,
        destination_resolver: Some(Arc::clone(&fake_ip_dns) as Arc<dyn DestinationResolver>),
        ..HttpOptions::default()
    })
    .unwrap();

    let response = proxied
        .get("http://httpbin.org/cookies/set?a=1")
        .await
        .expect("proxied same-host redirect on public hostname must succeed");
    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"{\"ok\": 1}");
    assert_eq!(
        fake_ip_dns.queries(),
        0,
        "local DNS must not be consulted for proxied hostname redirects"
    );

    // Literal internal IP redirects are still refused even in proxy mode.
    let literal_err = proxied
        .get("http://httpbin.org/to-literal-loopback")
        .await
        .expect_err("literal loopback redirect must still be refused via proxy");
    assert_eq!(literal_err.kind, ErrorKind::Blocked);
    let literal_msg = literal_err.to_string();
    assert!(literal_msg.contains("127.0.0.1"), "{literal_msg}");
    assert!(literal_msg.contains("127.0.0.0/8"), "{literal_msg}");

    // (b) Direct mode still rejects a hostname resolving to a reserved/internal
    // address, including both the resolved IP and matched range in the error.
    let redirector = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redirector_port = redirector.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = redirector.accept().await {
            tokio::spawn(async move {
                let mut buffer = [0u8; 4096];
                if socket.read(&mut buffer).await.is_err() {
                    return;
                }
                let response = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{HOST}/cookies\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });

    let direct_dns = RebindingDns::new(vec![socket("198.18.0.1", 80)]);
    let direct_client = HttpClient::new(HttpOptions {
        direct: true,
        impersonate: None,
        retries: 0,
        follow_redirects: true,
        safe_redirects: true,
        block_internal_destinations: false,
        destination_resolver: Some(Arc::clone(&direct_dns) as Arc<dyn DestinationResolver>),
        ..HttpOptions::default()
    })
    .unwrap();

    let direct_err = direct_client
        .get(format!(
            "http://127.0.0.1:{redirector_port}/cookies/set?a=1"
        ))
        .await
        .expect_err("direct mode must reject redirect resolving to 198.18.0.1");
    assert_eq!(direct_err.kind, ErrorKind::Blocked);
    let direct_msg = direct_err.to_string();
    assert!(direct_msg.contains("198.18.0.1"), "{direct_msg}");
    assert!(direct_msg.contains("198.18.0.0/15"), "{direct_msg}");
    assert!(direct_msg.contains("benchmarking"), "{direct_msg}");
}

/// PR #158 review: even when a proxy is configured, `safe_redirects` must
/// reject internal-by-name hostnames (`localhost`, `*.localhost`, `*.internal`,
/// `*.local`, `*.home.arpa` — case-insensitive, trailing-dot normalized) before
/// handing the hop to the proxy, while still allowing public same-host redirects.
#[tokio::test]
async fn safe_redirects_via_proxy_rejects_internal_hostnames_and_allows_public_same_host() {
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = proxy_listener.local_addr().unwrap().port();
    let proxy_requests = Arc::new(AtomicUsize::new(0));
    let proxy_requests_bg = Arc::clone(&proxy_requests);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = proxy_listener.accept().await {
            let proxy_requests = Arc::clone(&proxy_requests_bg);
            tokio::spawn(async move {
                let mut buffer = [0u8; 4096];
                let Ok(n) = socket.read(&mut buffer).await else {
                    return;
                };
                proxy_requests.fetch_add(1, Ordering::SeqCst);
                let request = String::from_utf8_lossy(&buffer[..n]);
                let first_line = request.lines().next().unwrap_or("");
                let response = if first_line.contains("/to-localhost-port") {
                    "HTTP/1.1 302 Found\r\nLocation: http://localhost:8080/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else if first_line.contains("/to-localhost-upper-dot") {
                    "HTTP/1.1 302 Found\r\nLocation: http://LOCALHOST.:8080/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else if first_line.contains("/to-foo-localhost") {
                    "HTTP/1.1 302 Found\r\nLocation: http://foo.localhost/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else if first_line.contains("/to-google-internal") {
                    "HTTP/1.1 302 Found\r\nLocation: http://metadata.google.internal/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else if first_line.contains("/to-printer-local") {
                    "HTTP/1.1 302 Found\r\nLocation: http://printer.local/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else if first_line.contains("/to-router-home-arpa") {
                    "HTTP/1.1 302 Found\r\nLocation: http://router.home.arpa/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else if first_line.contains("/public-redirect") {
                    "HTTP/1.1 302 Found\r\nLocation: http://httpbin.org/public-final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                };
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    let fake_ip_dns = RebindingDns::new(vec![socket("198.18.0.1", 80)]);
    let proxied = HttpClient::new(HttpOptions {
        direct: false,
        proxy: Some(format!("http://127.0.0.1:{proxy_port}")),
        impersonate: None,
        retries: 0,
        follow_redirects: true,
        safe_redirects: true,
        block_internal_destinations: false,
        destination_resolver: Some(Arc::clone(&fake_ip_dns) as Arc<dyn DestinationResolver>),
        ..HttpOptions::default()
    })
    .unwrap();

    let blocked_cases = [
        ("/to-localhost-port", "localhost", "RFC 6761"),
        ("/to-localhost-upper-dot", "localhost", "RFC 6761"),
        ("/to-foo-localhost", "foo.localhost", "RFC 6761"),
        (
            "/to-google-internal",
            "metadata.google.internal",
            "*.internal",
        ),
        ("/to-printer-local", "printer.local", "*.local"),
        ("/to-router-home-arpa", "router.home.arpa", "*.home.arpa"),
    ];

    for (path, expected_host, expected_category) in blocked_cases {
        let before = proxy_requests.load(Ordering::SeqCst);
        let err = proxied
            .get(format!("http://httpbin.org{path}"))
            .await
            .expect_err(&format!("{path} must be refused via proxy"));
        assert_eq!(err.kind, ErrorKind::Blocked, "{path}: {err}");
        let msg = err.to_string();
        assert!(msg.contains(expected_host), "{path}: {msg}");
        assert!(msg.contains(expected_category), "{path}: {msg}");
        assert_eq!(
            proxy_requests.load(Ordering::SeqCst),
            before + 1,
            "{path}: proxy must only receive the initial request, not the blocked redirect hop"
        );
    }

    // Public hostname same-host redirect through the proxy still succeeds.
    let response = proxied
        .get("http://httpbin.org/public-redirect")
        .await
        .expect("proxied public same-host redirect must succeed");
    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"ok");
    assert_eq!(
        fake_ip_dns.queries(),
        0,
        "local DNS must not be consulted for proxied hostname redirects"
    );
}
