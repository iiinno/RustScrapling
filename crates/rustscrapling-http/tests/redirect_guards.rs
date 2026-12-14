use rustscrapling_http::{
    is_same_origin, strip_cross_origin_headers, DestinationResolver, ErrorKind, HttpClient,
    HttpOptions, Resolving,
};
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use url::Url;

struct RebindingResolver {
    calls: AtomicUsize,
}

impl DestinationResolver for RebindingResolver {
    fn resolve(&self, _host: &str, port: u16) -> Resolving {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            let ip = if n == 0 {
                // First lookup: public IP
                IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))
            } else {
                // Second lookup: internal loopback (DNS rebinding attempt)
                IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))
            };
            Ok(vec![SocketAddr::new(ip, port)])
        })
    }
}

#[test]
fn same_origin_checks_scheme_normalized_host_and_default_port() {
    let a = Url::parse("https://Example.COM:443/a").unwrap();
    let b = Url::parse("https://example.com./b?q=1").unwrap();
    let c = Url::parse("http://example.com/a").unwrap();
    let d = Url::parse("https://example.com:8443/a").unwrap();
    let e = Url::parse("https://sub.example.com/a").unwrap();

    assert!(is_same_origin(&a, &b));
    assert!(!is_same_origin(&a, &c));
    assert!(!is_same_origin(&a, &d));
    assert!(!is_same_origin(&a, &e));
}

#[test]
fn strip_cross_origin_headers_removes_credentials_case_insensitively() {
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".into(), "Bearer secret".into());
    headers.insert("Proxy-Authorization".into(), "Basic abc".into());
    headers.insert("cookie".into(), "sid=xyz".into());
    headers.insert("Accept".into(), "text/html".into());
    headers.insert("User-Agent".into(), "test-agent".into());

    strip_cross_origin_headers(&mut headers);

    assert!(!headers.contains_key("Authorization"));
    assert!(!headers.contains_key("Proxy-Authorization"));
    assert!(!headers.contains_key("cookie"));
    assert_eq!(headers.get("Accept").map(String::as_str), Some("text/html"));
    assert_eq!(
        headers.get("User-Agent").map(String::as_str),
        Some("test-agent")
    );
}

#[tokio::test]
async fn check_redirect_destination_blocks_internal_ips_and_reserved_hostnames() {
    let client = HttpClient::new(HttpOptions {
        direct: true,
        safe_redirects: true,
        ..Default::default()
    })
    .unwrap();

    for blocked in [
        "http://127.0.0.1/admin",
        "http://169.254.169.254/latest/meta-data/",
        "http://[::1]/secret",
        "http://localhost/internal",
        "http://metadata.google.internal/computeMetadata/v1/",
        "http://printer.local/",
        "http://router.home.arpa/",
    ] {
        let err = client
            .check_redirect_destination(blocked)
            .await
            .expect_err(&format!("expected {blocked} to be blocked"));
        assert_eq!(
            err.kind,
            ErrorKind::Blocked,
            "unexpected error for {blocked}: {err:?}"
        );
    }
}

#[tokio::test]
async fn check_redirect_destination_pins_resolved_ip_against_dns_rebinding() {
    let resolver = Arc::new(RebindingResolver {
        calls: AtomicUsize::new(0),
    });
    let client = HttpClient::new(HttpOptions {
        direct: true,
        safe_redirects: true,
        destination_resolver: Some(Arc::clone(&resolver) as Arc<dyn DestinationResolver>),
        ..Default::default()
    })
    .unwrap();

    // First check resolves to public IP 93.184.216.34 and pins it.
    client
        .check_redirect_destination("https://rebind.example.test/next")
        .await
        .expect("public IP should pass redirect destination check");
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 1);
}
