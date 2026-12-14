//! Integration tests & `--release` micro-benchmarks for TLS ↔ Chrome
//! Fingerprint Coherence and `SessionHandoffJar` (L4-04).

use std::collections::BTreeMap;
use std::hint::black_box;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustscrapling_http::fetcher::{FetcherConfig, FetcherSession, RequestArgs};
use rustscrapling_http::{
    check_header_coherence_zero_alloc, validate_header_coherence, BrowserFamily, CoherenceMismatch,
    CoherentFingerprintProfile, HandoffCookie, HttpClient, HttpOptions, HttpRequest,
    SessionHandoffJar,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use url::Url;

async fn recording_server(requests: Arc<Mutex<Vec<String>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let requests = requests.clone();
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let read = match socket.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(read) => read,
                    };
                    buffer.extend_from_slice(&chunk[..read]);
                    if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                requests
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buffer).into_owned());
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
                let _ = socket.shutdown().await;
            });
        }
    });
    format!("http://{address}")
}

fn parse_raw_headers(request: &str) -> BTreeMap<String, String> {
    request
        .lines()
        .skip(1)
        .take_while(|line| !line.is_empty())
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        })
        .collect()
}

#[test]
fn coherent_profile_deterministic_derivation_and_overrides() {
    let chrome = CoherentFingerprintProfile::from_impersonate("chrome").unwrap();
    let chrome_alias = CoherentFingerprintProfile::from_impersonate("chrome_149").unwrap();
    assert_eq!(chrome, chrome_alias);
    assert_eq!(chrome.family, BrowserFamily::Chrome);
    assert_eq!(chrome.major_version, Some(149));
    assert!(chrome.sec_ch_ua.is_some());
    assert!(chrome.sec_ch_ua_platform.is_some());
    assert!(chrome.sec_ch_ua_mobile.is_some());

    let ja_android = chrome
        .clone()
        .with_locale("ja-JP")
        .with_platform("Android", true);
    assert_eq!(ja_android.platform.platform, "Android");
    assert!(ja_android.platform.mobile);
    assert_eq!(ja_android.platform.architecture, "arm");
    assert_eq!(ja_android.platform.locale, "ja-JP");
    assert_eq!(
        ja_android.sec_ch_ua_platform.as_deref(),
        Some("\"Android\"")
    );
    assert_eq!(ja_android.sec_ch_ua_mobile.as_deref(), Some("?1"));
    assert!(ja_android.accept_language.starts_with("ja-JP"));
    assert!(ja_android
        .check_headers_zero_alloc(ja_android.to_header_pairs().iter().copied())
        .is_ok());

    let firefox = CoherentFingerprintProfile::from_impersonate("firefox").unwrap();
    assert_eq!(firefox.family, BrowserFamily::Firefox);
    assert!(firefox.sec_ch_ua.is_none());
    assert!(firefox.sec_ch_ua_platform.is_none());
    assert!(firefox.sec_ch_ua_mobile.is_none());
    assert!(firefox
        .check_headers_zero_alloc(firefox.to_header_pairs().iter().copied())
        .is_ok());
}

#[test]
fn zero_alloc_validation_catches_tls_ua_and_client_hint_mismatches() {
    let chrome = CoherentFingerprintProfile::from_impersonate("chrome")
        .unwrap()
        .with_platform("Windows", false)
        .with_locale("en-US");

    // 1. TLS family mismatch: Chrome TLS profile with Firefox User-Agent.
    let firefox_ua = [
        (
            "User-Agent",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:151.0) Gecko/20100101 Firefox/151.0",
        ),
        ("Accept-Language", "en-US,en;q=0.9"),
    ];
    assert_eq!(
        chrome.check_headers_zero_alloc(firefox_ua),
        Err(CoherenceMismatch::TlsFamilyMismatch)
    );

    // 2. TLS version mismatch: Chrome 149 TLS with Chrome 131 UA.
    let stale_ua = [
        (
            "User-Agent",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        ),
        (
            "Sec-CH-UA",
            "\"Chromium\";v=\"131\", \"Not:A-Brand\";v=\"24\", \"Google Chrome\";v=\"131\"",
        ),
        ("Sec-CH-UA-Platform", "\"Windows\""),
        ("Sec-CH-UA-Mobile", "?0"),
        ("Accept-Language", "en-US,en;q=0.9"),
    ];
    assert_eq!(
        chrome.check_headers_zero_alloc(stale_ua),
        Err(CoherenceMismatch::TlsVersionMismatch)
    );

    // 3. TLS platform mismatch: Windows profile with macOS UA.
    let mac_ua = [
        (
            "User-Agent",
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36",
        ),
        (
            "Sec-CH-UA",
            "\"Chromium\";v=\"149\", \"Not:A-Brand\";v=\"24\", \"Google Chrome\";v=\"149\"",
        ),
        ("Sec-CH-UA-Platform", "\"macOS\""),
        ("Sec-CH-UA-Mobile", "?0"),
        ("Accept-Language", "en-US,en;q=0.9"),
    ];
    assert_eq!(
        chrome.check_headers_zero_alloc(mac_ua),
        Err(CoherenceMismatch::TlsPlatformMismatch)
    );

    // 4. Non-Chromium TLS profile leaking Sec-CH-UA.
    let safari = CoherentFingerprintProfile::from_impersonate("safari").unwrap();
    let leaked_hint = [
        ("User-Agent", safari.user_agent.as_str()),
        ("Sec-CH-UA", "\"Chromium\";v=\"149\""),
    ];
    assert_eq!(
        safari.check_headers_zero_alloc(leaked_hint),
        Err(CoherenceMismatch::SecChUaOnNonChromium)
    );

    // 5. Standalone zero-alloc header check catches mobile & locale drift.
    let mobile_drift = [
        (
            "User-Agent",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36",
        ),
        ("Sec-CH-UA-Mobile", "?1"),
        ("Accept-Language", "en-US,en;q=0.9"),
    ];
    assert_eq!(
        check_header_coherence_zero_alloc(mobile_drift, Some("en-US"), Some(false)),
        Err(CoherenceMismatch::SecChUaMobileUaMismatch)
    );
}

#[test]
fn handoff_jar_enforces_domain_path_secure_httponly_and_expiry() {
    let jar = SessionHandoffJar::default();
    let profile = CoherentFingerprintProfile::chrome_default().with_locale("en-US");
    let t0 = Instant::now();
    let now_unix: u64 = 1_750_000_000;

    let cookies = vec![
        HandoffCookie::new("cf_clearance", "cf_tok_123", ".example.com")
            .with_path("/")
            .with_secure(true)
            .with_http_only(true)
            .with_expires_unix_secs(now_unix + 3600),
        HandoffCookie::new("host_only", "h_only", "example.com")
            .with_subdomains(false)
            .with_path("/app")
            .with_secure(false)
            .with_expires_unix_secs(now_unix + 3600),
        HandoffCookie::new("deep_tok", "deep_val", "example.com")
            .with_subdomains(false)
            .with_path("/app/v2")
            .with_secure(true)
            .with_expires_unix_secs(now_unix + 3600),
        HandoffCookie::new("expired_tok", "old", "example.com")
            .with_path("/")
            .with_expires_unix_secs(now_unix - 1),
    ];

    jar.store_session_at(
        "https://example.com/app",
        profile.clone(),
        cookies,
        Some(Duration::from_secs(600)),
        t0,
    )
    .unwrap();

    // Deep HTTPS path gets longest-path-first ordering and skips expired cookie.
    let mut out = String::with_capacity(256);
    let url_deep = Url::parse("https://example.com/app/v2/items").unwrap();
    let n = jar.format_cookie_header_into(&url_deep, t0, now_unix, &mut out);
    assert_eq!(n, 3);
    assert_eq!(
        out,
        "deep_tok=deep_val; host_only=h_only; cf_clearance=cf_tok_123"
    );

    // Path boundary check: `/application` must NOT match cookie path `/app`.
    let url_sibling = Url::parse("https://example.com/application").unwrap();
    let n = jar.format_cookie_header_into(&url_sibling, t0, now_unix, &mut out);
    assert_eq!(n, 1);
    assert_eq!(out, "cf_clearance=cf_tok_123");

    // Subdomain check: `api.example.com` receives `.example.com` cookie, NOT host-only cookie.
    let url_sub = Url::parse("https://api.example.com/app/v2").unwrap();
    assert!(jar.has_active_session_at(&url_sub, t0));
    let n = jar.format_cookie_header_into(&url_sub, t0, now_unix, &mut out);
    assert_eq!(n, 1);
    assert_eq!(out, "cf_clearance=cf_tok_123");

    // Lookalike suffix `evil-example.com` must NEVER match.
    let url_evil = Url::parse("https://evil-example.com/app").unwrap();
    assert!(!jar.has_active_session_at(&url_evil, t0));
    assert_eq!(
        jar.format_cookie_header_into(&url_evil, t0, now_unix, &mut out),
        0
    );

    // Secure flag check on explicit HTTP origin: secure cookie must NOT be emitted over http://.
    jar.store_session_at(
        "http://plain.example.test/",
        profile,
        vec![
            HandoffCookie::new("sec_only", "secret", "plain.example.test").with_secure(true),
            HandoffCookie::new("plain_ok", "visible", "plain.example.test").with_secure(false),
        ],
        Some(Duration::from_secs(600)),
        t0,
    )
    .unwrap();
    let url_http = Url::parse("http://plain.example.test/page2").unwrap();
    let n = jar.format_cookie_header_into(&url_http, t0, now_unix, &mut out);
    assert_eq!(n, 1);
    assert_eq!(out, "plain_ok=visible");

    // Origin TTL expiry check.
    let after_ttl = t0 + Duration::from_secs(601);
    assert!(!jar.has_active_session_at(&url_deep, after_ttl));
    assert_eq!(
        jar.format_cookie_header_into(&url_deep, after_ttl, now_unix + 601, &mut out),
        0
    );
    assert_eq!(jar.purge_expired_at(after_ttl, now_unix + 601), 2);
    assert!(jar.is_empty());
}

#[test]
fn handoff_jar_enforces_cross_origin_isolation_and_bounds() {
    let jar = SessionHandoffJar::new(2, 2, Duration::from_secs(600));
    let p_a = CoherentFingerprintProfile::chrome_default().with_locale("ja-JP");
    let p_b = CoherentFingerprintProfile::chrome_default().with_locale("en-GB");
    let p_c = CoherentFingerprintProfile::chrome_default().with_locale("de-DE");
    let t0 = Instant::now();
    let now_unix: u64 = 1_750_000_000;

    jar.store_session_at(
        "https://alpha.test/",
        p_a,
        vec![
            HandoffCookie::new("c1", "v1", "alpha.test").with_secure(true),
            HandoffCookie::new("c2", "v2", "alpha.test").with_secure(true),
            HandoffCookie::new("c3", "v3", "alpha.test").with_secure(true),
        ],
        None,
        t0,
    )
    .unwrap();
    // Bounded to max 2 cookies per origin (oldest evicted).
    let mut out = String::new();
    let n = jar.format_cookie_header_into(
        &Url::parse("https://alpha.test/page2").unwrap(),
        t0,
        now_unix,
        &mut out,
    );
    assert_eq!(n, 2);
    assert!(!out.contains("c1=v1"));
    assert!(out.contains("c2=v2"));
    assert!(out.contains("c3=v3"));

    // Cross-origin isolation: different scheme, different port, different host.
    for isolated in [
        "http://alpha.test/page2",
        "https://alpha.test:8443/page2",
        "https://beta.test/page2",
    ] {
        let u = Url::parse(isolated).unwrap();
        assert!(
            !jar.has_active_session_at(&u, t0),
            "origin {isolated} must be isolated from https://alpha.test"
        );
        assert_eq!(jar.format_cookie_header_into(&u, t0, now_unix, &mut out), 0);
    }

    // Bounded to max 2 origins: inserting beta + gamma evicts oldest (alpha).
    jar.store_session_at(
        "https://beta.test/",
        p_b,
        vec![HandoffCookie::new("b", "1", "beta.test")],
        None,
        t0,
    )
    .unwrap();
    jar.store_session_at(
        "https://gamma.test/",
        p_c,
        vec![HandoffCookie::new("g", "1", "gamma.test")],
        None,
        t0,
    )
    .unwrap();
    assert_eq!(jar.len(), 2);
    assert!(!jar.has_active_session_at(&Url::parse("https://alpha.test/").unwrap(), t0));
    assert!(jar.has_active_session_at(&Url::parse("https://beta.test/").unwrap(), t0));
    assert!(jar.has_active_session_at(&Url::parse("https://gamma.test/").unwrap(), t0));
}

#[test]
fn set_cookie_parsing_and_store_from_response() {
    let jar = SessionHandoffJar::default();
    let profile = CoherentFingerprintProfile::chrome_default();
    let response_headers = vec![
        (
            "set-cookie".to_owned(),
            "cf_clearance=abc999; Path=/; Domain=.shop.test; Max-Age=1800; Secure; HttpOnly"
                .to_owned(),
        ),
        (
            "set-cookie".to_owned(),
            "cart_id=42; Path=/checkout; Expires=Wed, 21 Oct 2037 07:28:00 GMT".to_owned(),
        ),
        (
            "set-cookie".to_owned(),
            "dead=0; Path=/; Max-Age=0".to_owned(),
        ),
    ];

    let stored = jar
        .store_from_response(
            "https://www.shop.test/checkout",
            profile,
            &response_headers,
            None,
        )
        .unwrap();
    assert_eq!(stored, 3);

    let header = jar
        .format_cookie_header(&Url::parse("https://www.shop.test/checkout/step2").unwrap())
        .unwrap();
    assert_eq!(header, "cart_id=42; cf_clearance=abc999");

    let sub_header = jar
        .format_cookie_header(&Url::parse("https://api.shop.test/v1").unwrap())
        .unwrap();
    assert_eq!(sub_header, "cf_clearance=abc999");
}

#[tokio::test]
async fn http_client_and_fetcher_session_replay_handoff_cookies_and_coherent_headers() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let base = recording_server(requests.clone()).await;
    let base_url = Url::parse(&base).unwrap();
    let host = base_url.host_str().unwrap();

    let jar = SessionHandoffJar::default();
    let profile = CoherentFingerprintProfile::from_impersonate("chrome")
        .unwrap()
        .with_platform("Windows", false)
        .with_locale("ja-JP");

    jar.store_session(
        &base,
        profile.clone(),
        vec![
            HandoffCookie::new("cf_clearance", "browser_earned_token", host)
                .with_path("/")
                .with_http_only(true),
            HandoffCookie::new("sid", "page1_session", host).with_path("/articles"),
        ],
        Some(Duration::from_secs(300)),
    )
    .unwrap();

    // 1. Direct HttpClient replay on page 2.
    let client = HttpClient::new(HttpOptions {
        direct: true,
        retries: 0,
        timeout: Duration::from_secs(5),
        ..HttpOptions::default()
    })
    .unwrap()
    .with_handoff_jar(jar.clone());

    assert_eq!(
        client.coherent_profile().unwrap().impersonate_profile,
        "chrome149"
    );

    let page2_url = format!("{base}/articles/page-2");
    client.get(&page2_url).await.unwrap();

    let sent = parse_raw_headers(&requests.lock().unwrap()[0]);
    assert_eq!(
        sent.get("cookie").map(String::as_str),
        Some("sid=page1_session; cf_clearance=browser_earned_token")
    );
    assert_eq!(
        sent.get("accept-language").map(String::as_str),
        Some(profile.accept_language.as_str())
    );
    assert_eq!(
        sent.get("sec-ch-ua-platform").map(String::as_str),
        Some("\"Windows\"")
    );

    let pairs: Vec<(String, String)> = sent.into_iter().collect();
    let report = validate_header_coherence(&pairs, Some("ja-JP"), Some(false));
    assert!(
        report.ok,
        "handoff wire headers incoherent: {:?}",
        report.issues
    );

    // 2. FetcherSession replay on page 3.
    let cfg = FetcherConfig {
        retries: 1,
        ..FetcherConfig::default()
    };
    assert_eq!(
        cfg.coherent_profile().unwrap().unwrap().impersonate_profile,
        "chrome149"
    );
    let session = FetcherSession::new(cfg).unwrap().with_handoff_jar(jar);
    assert!(session.handoff_jar().is_some());
    assert!(session.coherent_profile().is_some());

    session
        .get(&format!("{base}/articles/page-3"), RequestArgs::default())
        .await
        .unwrap();
    let sent2 = parse_raw_headers(&requests.lock().unwrap()[1]);
    assert_eq!(
        sent2.get("cookie").map(String::as_str),
        Some("sid=page1_session; cf_clearance=browser_earned_token")
    );

    // 3. Different origin (second recording server on another port) receives NO cookies.
    let other_requests = Arc::new(Mutex::new(Vec::new()));
    let other_base = recording_server(other_requests.clone()).await;
    client
        .get(&format!("{other_base}/articles/page-2"))
        .await
        .unwrap();
    let other_sent = parse_raw_headers(&other_requests.lock().unwrap()[0]);
    assert!(
        !other_sent.contains_key("cookie"),
        "cross-origin server must not receive handoff cookies: {other_sent:?}"
    );
}

#[test]
fn bench_10k_handoff_and_coherence_microbenchmarks() {
    const N: usize = 10_000;

    // Setup jar with 64 origins and 4 cookies each.
    let jar = SessionHandoffJar::new(256, 64, Duration::from_secs(1800));
    let profile = CoherentFingerprintProfile::chrome_default()
        .with_platform("macOS", false)
        .with_locale("ja-JP");
    let t0 = Instant::now();
    let now_unix: u64 = 1_750_000_000;

    for i in 0..64usize {
        let domain = format!("site{i}.example.com");
        let origin = format!("https://{domain}/");
        let cookies = vec![
            HandoffCookie::new(
                "cf_clearance",
                "tok_cf_0123456789abcdef",
                format!(".{domain}"),
            )
            .with_path("/")
            .with_secure(true)
            .with_http_only(true)
            .with_expires_unix_secs(now_unix + 3600),
            HandoffCookie::new("session_id", "sess_9876543210", &domain)
                .with_path("/app")
                .with_secure(true)
                .with_expires_unix_secs(now_unix + 3600),
            HandoffCookie::new("prefs", "lang=ja&tz=Asia/Tokyo", &domain)
                .with_path("/")
                .with_expires_unix_secs(now_unix + 3600),
        ];
        jar.store_session_at(&origin, profile.clone(), cookies, None, t0)
            .unwrap();
    }

    let lookup_urls: Vec<Url> = (0..64)
        .map(|i| Url::parse(&format!("https://site{i}.example.com/app/page2")).unwrap())
        .collect();

    // Benchmark 1: 10,000 zero-alloc handoff lookups + Cookie header formatting.
    let mut cookie_buf = String::with_capacity(256);
    let mut total_cookies = 0usize;
    let start_handoff = Instant::now();
    for i in 0..N {
        let u = &lookup_urls[i & 63];
        total_cookies += jar.format_cookie_header_into(black_box(u), t0, now_unix, &mut cookie_buf);
        black_box(&cookie_buf);
    }
    let handoff_elapsed = start_handoff.elapsed();
    assert_eq!(total_cookies, N * 3);

    // Benchmark 2: 10,000 zero-alloc TLS+header coherence validations.
    let mut req = HttpRequest::get("https://site0.example.com/app/page2");
    profile.apply_to_request(&mut req);
    let start_check = Instant::now();
    let mut ok_count = 0usize;
    for _ in 0..N {
        if profile.check_request_zero_alloc(black_box(&req)).is_ok() {
            ok_count += 1;
        }
    }
    let check_elapsed = start_check.elapsed();
    assert_eq!(ok_count, N);

    // Benchmark 3: 10,000 cached CoherentFingerprintProfile derivations.
    let start_profile = Instant::now();
    let mut maj_sum = 0u64;
    for _ in 0..N {
        let p = CoherentFingerprintProfile::from_impersonate(black_box("chrome")).unwrap();
        maj_sum += u64::from(p.major_version.unwrap_or(0));
    }
    let profile_elapsed = start_profile.elapsed();
    assert_eq!(maj_sum, (N as u64) * 149);

    let handoff_ns = handoff_elapsed.as_nanos() as f64 / N as f64;
    let check_ns = check_elapsed.as_nanos() as f64 / N as f64;
    let profile_ns = profile_elapsed.as_nanos() as f64 / N as f64;

    eprintln!(
        "\n[L4-04 micro-benchmarks (N={N})]\n\
         | Benchmark | Total (ms) | ns/op | Throughput (ops/s) |\n\
         |---|---:|---:|---:|\n\
         | SessionHandoffJar lookup+format | {:.3} | {:.1} | {:.0} |\n\
         | CoherentFingerprintProfile::check_request_zero_alloc | {:.3} | {:.1} | {:.0} |\n\
         | CoherentFingerprintProfile::from_impersonate (cached) | {:.3} | {:.1} | {:.0} |",
        handoff_elapsed.as_secs_f64() * 1e3,
        handoff_ns,
        N as f64 / handoff_elapsed.as_secs_f64(),
        check_elapsed.as_secs_f64() * 1e3,
        check_ns,
        N as f64 / check_elapsed.as_secs_f64(),
        profile_elapsed.as_secs_f64() * 1e3,
        profile_ns,
        N as f64 / profile_elapsed.as_secs_f64(),
    );
}
