//! Integration tests & `--release` micro-benchmarks for TLS ↔ Chrome
//! Fingerprint Coherence and `SessionHandoffJar` (L4-04).

use std::collections::BTreeMap;
use std::hint::black_box;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustscrapling_http::fetcher::{FetcherConfig, FetcherSession, RequestArgs};
use rustscrapling_http::{
    check_header_coherence_zero_alloc, decode_body_cow, decode_body_owned,
    validate_header_coherence, BrowserFamily, CoherenceMismatch, CoherentFingerprintProfile,
    HandoffCookie, HttpClient, HttpOptions, HttpRequest, SessionHandoffJar,
    CHROME_NAVIGATION_HEADER_ORDER,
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

    // Benchmark 3: 10,000 cached CoherentFingerprintProfile derivations (Arc + clone).
    let start_profile = Instant::now();
    let mut maj_sum = 0u64;
    for _ in 0..N {
        let p = CoherentFingerprintProfile::from_impersonate(black_box("chrome")).unwrap();
        maj_sum += u64::from(p.major_version.unwrap_or(0));
    }
    let profile_elapsed = start_profile.elapsed();
    assert_eq!(maj_sum, (N as u64) * 149);

    let start_profile_arc = Instant::now();
    let mut maj_arc_sum = 0u64;
    for _ in 0..N {
        let p = CoherentFingerprintProfile::from_impersonate_arc(black_box("chrome")).unwrap();
        maj_arc_sum += u64::from(p.major_version.unwrap_or(0));
    }
    let profile_arc_elapsed = start_profile_arc.elapsed();
    assert_eq!(maj_arc_sum, (N as u64) * 149);

    // Benchmark 4: 10,000 zero-alloc Chrome navigation header assemblies.
    let start_nav = Instant::now();
    let mut nav_count = 0usize;
    let mut nav_bytes = 0usize;
    for _ in 0..N {
        black_box(&profile).apply_navigation_headers(|k, v| {
            let (bk, bv) = black_box((k, v));
            nav_count += 1;
            nav_bytes += bk.len() + bv.len();
        });
    }
    let nav_elapsed = start_nav.elapsed();
    assert_eq!(nav_count, N * CHROME_NAVIGATION_HEADER_ORDER.len());
    assert!(black_box(nav_bytes) > 0);

    let handoff_ns = handoff_elapsed.as_nanos() as f64 / N as f64;
    let check_ns = check_elapsed.as_nanos() as f64 / N as f64;
    let profile_ns = profile_elapsed.as_nanos() as f64 / N as f64;
    let profile_arc_ns = profile_arc_elapsed.as_nanos() as f64 / N as f64;
    let nav_ns = nav_elapsed.as_nanos() as f64 / N as f64;

    eprintln!(
        "\n[L5-04 micro-benchmarks (N={N})]\n\
         | Benchmark | Total (ms) | ns/op | Throughput (ops/s) |\n\
         |---|---:|---:|---:|\n\
         | SessionHandoffJar lookup+format | {:.3} | {:.1} | {:.0} |\n\
         | CoherentFingerprintProfile::check_request_zero_alloc | {:.3} | {:.1} | {:.0} |\n\
         | CoherentFingerprintProfile::from_impersonate (cached) | {:.3} | {:.1} | {:.0} |\n\
         | CoherentFingerprintProfile::from_impersonate_arc (cached) | {:.3} | {:.1} | {:.0} |\n\
         | CoherentFingerprintProfile::apply_navigation_headers (12 hdrs) | {:.3} | {:.1} | {:.0} |",
        handoff_elapsed.as_secs_f64() * 1e3,
        handoff_ns,
        N as f64 / handoff_elapsed.as_secs_f64(),
        check_elapsed.as_secs_f64() * 1e3,
        check_ns,
        N as f64 / check_elapsed.as_secs_f64(),
        profile_elapsed.as_secs_f64() * 1e3,
        profile_ns,
        N as f64 / profile_elapsed.as_secs_f64(),
        profile_arc_elapsed.as_secs_f64() * 1e3,
        profile_arc_ns,
        N as f64 / profile_arc_elapsed.as_secs_f64(),
        nav_elapsed.as_secs_f64() * 1e3,
        nav_ns,
        N as f64 / nav_elapsed.as_secs_f64(),
    );
}

#[test]
fn canonical_chrome_navigation_header_order_and_zero_duplicates() {
    let chrome = CoherentFingerprintProfile::chrome_default().with_locale("ja-JP");
    let mut emitted_names = Vec::with_capacity(12);
    chrome.apply_navigation_headers(|name, value| {
        assert!(!value.is_empty(), "empty value for {name}");
        emitted_names.push(name);
    });
    assert_eq!(emitted_names.as_slice(), &CHROME_NAVIGATION_HEADER_ORDER);

    // Firefox and Safari must never emit Sec-CH-UA* client hints.
    for non_chromium in ["firefox", "safari"] {
        let profile = CoherentFingerprintProfile::from_impersonate(non_chromium).unwrap();
        profile.apply_navigation_headers(|name, _| {
            assert!(
                !name.starts_with("sec-ch-ua"),
                "{non_chromium} leaked client hint {name}"
            );
        });
    }

    // `apply_navigation_headers_to_request` deduplicates case-insensitively and preserves explicit Accept.
    let mut req = HttpRequest::get("https://example.com/")
        .header("user-agent", "stale")
        .header("User-Agent", "also-stale")
        .header("Accept", "text/markdown, text/html;q=0.9");
    chrome.apply_navigation_headers_to_request(&mut req);
    let ua_count = req
        .headers
        .keys()
        .filter(|k| k.eq_ignore_ascii_case("user-agent"))
        .count();
    assert_eq!(ua_count, 1);
    assert_eq!(
        req.headers.get("Accept").map(String::as_str),
        Some("text/markdown, text/html;q=0.9")
    );
    assert!(chrome.check_request_zero_alloc(&req).is_ok());
}

#[tokio::test]
async fn wire_request_emits_exact_chrome_navigation_header_order() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let base = recording_server(requests.clone()).await;

    let client = HttpClient::new(HttpOptions {
        direct: true,
        retries: 0,
        timeout: Duration::from_secs(5),
        impersonate: Some("chrome".to_owned()),
        stealthy_headers: true,
        ..HttpOptions::default()
    })
    .unwrap();

    client.get(&base).await.unwrap();
    let raw = requests.lock().unwrap()[0].clone();
    let wire_names: Vec<String> = raw
        .lines()
        .skip(1)
        .take_while(|line| !line.is_empty())
        .filter_map(|line| {
            line.split_once(':')
                .map(|(k, _)| k.trim().to_ascii_lowercase())
        })
        .collect();

    // Verify no duplicate header names on the wire.
    let unique: std::collections::HashSet<&str> = wire_names.iter().map(String::as_str).collect();
    assert_eq!(
        unique.len(),
        wire_names.len(),
        "duplicate wire headers emitted: {wire_names:?}"
    );

    // Every canonical Chrome navigation header present on the wire must appear
    // in exact `CHROME_NAVIGATION_HEADER_ORDER` relative sequence.
    let positions: Vec<usize> = CHROME_NAVIGATION_HEADER_ORDER
        .iter()
        .map(|expected| {
            wire_names
                .iter()
                .position(|actual| actual == expected)
                .unwrap_or_else(|| {
                    panic!("missing Chrome navigation header '{expected}' in {wire_names:?}")
                })
        })
        .collect();
    for pair in positions.windows(2) {
        assert!(
            pair[0] < pair[1],
            "Chrome navigation headers out of order on wire: {wire_names:?}"
        );
    }
}

#[test]
fn ingest_browser_cookies_normalizes_filters_and_replays() {
    let jar = SessionHandoffJar::default();
    let t0 = Instant::now();
    let now_unix: u64 = 1_750_000_000;

    let accepted = jar
        .ingest_browser_cookies_at(
            "https://www.shop.test/items",
            None,
            vec![
                HandoffCookie::new("cf_clearance", "tok_ok", ".shop.test")
                    .with_secure(true)
                    .with_http_only(true)
                    .with_expires_unix_secs(now_unix + 3600),
                HandoffCookie::new("sid", "s_123", "www.shop.test")
                    .with_path("/items")
                    .with_secure(true),
                // Should be filtered out: empty name, expired, cross-domain.
                HandoffCookie::new("   ", "bad", "www.shop.test"),
                HandoffCookie::new("expired", "old", "www.shop.test")
                    .with_expires_unix_secs(now_unix - 10),
                HandoffCookie::new("evil", "nope", "other.test"),
            ],
            Some(Duration::from_secs(600)),
            t0,
            now_unix,
        )
        .unwrap();
    assert_eq!(accepted, 2);

    let mut req = HttpRequest::get("https://www.shop.test/items/42");
    assert!(jar.apply_to_request_at(&mut req, t0, now_unix).unwrap());
    assert_eq!(
        req.headers.get("Cookie").map(String::as_str),
        Some("sid=s_123; cf_clearance=tok_ok")
    );
    assert!(req.headers.contains_key("User-Agent"));
    assert!(req.headers.contains_key("Sec-CH-UA"));
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xffff_ffff;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

fn gzip_stored(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 64);
    out.extend_from_slice(&[0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0xff]);
    let mut offset = 0;
    while offset < data.len() || offset == 0 {
        let end = (offset + 65535).min(data.len());
        let is_final = end == data.len();
        let len = (end - offset) as u16;
        let nlen = !len;
        out.push(u8::from(is_final));
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&nlen.to_le_bytes());
        out.extend_from_slice(&data[offset..end]);
        offset = end;
        if is_final {
            break;
        }
    }
    out.extend_from_slice(&crc32_ieee(data).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

fn brotli_uncompressed(data: &[u8]) -> Vec<u8> {
    struct BitWriter {
        buf: Vec<u8>,
        acc: u64,
        bits: u32,
    }
    impl BitWriter {
        fn new(cap: usize) -> Self {
            Self {
                buf: Vec::with_capacity(cap),
                acc: 0,
                bits: 0,
            }
        }
        fn push_bits(&mut self, val: u64, count: u32) {
            self.acc |= (val & ((1u64 << count) - 1)) << self.bits;
            self.bits += count;
            while self.bits >= 8 {
                self.buf.push((self.acc & 0xff) as u8);
                self.acc >>= 8;
                self.bits -= 8;
            }
        }
        fn align_byte(&mut self) {
            if self.bits > 0 {
                self.buf.push((self.acc & 0xff) as u8);
                self.acc = 0;
                self.bits = 0;
            }
        }
        fn finish(mut self) -> Vec<u8> {
            self.align_byte();
            self.buf
        }
    }
    let mut bw = BitWriter::new(data.len() + 32);
    bw.push_bits(0, 1);
    let mut offset = 0;
    while offset < data.len() {
        let chunk_len = (data.len() - offset).min(65536);
        bw.push_bits(0, 1);
        bw.push_bits(0, 2);
        bw.push_bits((chunk_len - 1) as u64, 16);
        bw.push_bits(1, 1);
        bw.align_byte();
        bw.buf.extend_from_slice(&data[offset..offset + chunk_len]);
        offset += chunk_len;
    }
    bw.push_bits(1, 1);
    bw.push_bits(1, 1);
    bw.finish()
}

async fn spawn_encoded_server(content_encoding: &'static str, body: Arc<Vec<u8>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Encoding: {content_encoding}\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
            body.len()
        );
        let header_bytes = header.into_bytes();
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let _ = socket.set_nodelay(true);
            let header_bytes = header_bytes.clone();
            let body = Arc::clone(&body);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                loop {
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    if socket.write_all(&header_bytes).await.is_err() {
                        break;
                    }
                    if socket.write_all(&body).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    format!("http://{addr}/page")
}

#[tokio::test]
async fn bench_512kb_decode_utf8_shift_jis_euc_jp_gzip_brotli() {
    const TARGET: usize = 512 * 1024;
    let mut html = String::with_capacity(TARGET + 512);
    html.push_str("<!DOCTYPE html><html><head><title>512KB Bench</title></head><body>\n");
    while html.len() < TARGET {
        html.push_str("<p>RustScrapling L5-04 zero-copy decode benchmark: 日本語テキストとHTMLマークアップの混合ペイロード。</p>\n");
    }
    html.push_str("</body></html>");

    let utf8_bytes = html.as_bytes().to_vec();
    let (sjis_cow, _, _) = encoding_rs::SHIFT_JIS.encode(&html);
    let sjis_bytes = sjis_cow.into_owned();
    let (euc_cow, _, _) = encoding_rs::EUC_JP.encode(&html);
    let euc_bytes = euc_cow.into_owned();

    let utf8_headers = vec![(
        "content-type".to_owned(),
        "text/html; charset=utf-8".to_owned(),
    )];
    let sjis_headers = vec![(
        "content-type".to_owned(),
        "text/html; charset=Shift_JIS".to_owned(),
    )];
    let euc_headers = vec![(
        "content-type".to_owned(),
        "text/html; charset=EUC-JP".to_owned(),
    )];
    let url = "https://example.co.jp/article";

    // 1. 512 KB UTF-8 zero-copy cow decode.
    let iters = 200u32;
    let start_utf8 = Instant::now();
    for _ in 0..iters {
        let (txt, enc) = decode_body_cow(black_box(&utf8_headers), black_box(&utf8_bytes), url);
        assert!(matches!(txt, std::borrow::Cow::Borrowed(_)));
        black_box((txt.len(), enc));
    }
    let utf8_us = start_utf8.elapsed().as_secs_f64() * 1e6 / f64::from(iters);

    // 2. 512 KB Shift_JIS pre-sized decode.
    let start_sjis = Instant::now();
    for _ in 0..50u32 {
        let (txt, enc) = decode_body_cow(black_box(&sjis_headers), black_box(&sjis_bytes), url);
        black_box((txt.len(), enc));
    }
    let sjis_us = start_sjis.elapsed().as_secs_f64() * 1e6 / 50.0;

    // 3. 512 KB EUC-JP pre-sized decode.
    let start_euc = Instant::now();
    for _ in 0..50u32 {
        let (txt, enc) = decode_body_cow(black_box(&euc_headers), black_box(&euc_bytes), url);
        black_box((txt.len(), enc));
    }
    let euc_us = start_euc.elapsed().as_secs_f64() * 1e6 / 50.0;

    // 4. 512 KB gzip & brotli end-to-end transport + pre-sized decode.
    let gzip_url = spawn_encoded_server("gzip", Arc::new(gzip_stored(&utf8_bytes))).await;
    let br_url = spawn_encoded_server("br", Arc::new(brotli_uncompressed(&utf8_bytes))).await;
    let client = HttpClient::new(HttpOptions {
        direct: true,
        impersonate: None,
        retries: 0,
        ip_family_failover: false,
        ..HttpOptions::default()
    })
    .unwrap();

    let mut gzip_us = 0.0;
    let mut br_us = 0.0;
    for (slot, target_url) in [
        (&mut gzip_us, gzip_url.as_str()),
        (&mut br_us, br_url.as_str()),
    ] {
        for _ in 0..3 {
            let resp = client.get(target_url).await.unwrap();
            let (txt, _) = decode_body_owned(&resp.headers, resp.body, &resp.final_url);
            assert_eq!(txt.len(), html.len());
        }
        let n = 40u32;
        let start = Instant::now();
        for _ in 0..n {
            let resp = client.get(target_url).await.unwrap();
            let (txt, enc) = decode_body_owned(&resp.headers, resp.body, &resp.final_url);
            black_box((txt.len(), enc));
        }
        *slot = start.elapsed().as_secs_f64() * 1e6 / f64::from(n);
    }

    eprintln!(
        "\n[L5-04 512 KB decode benchmarks]\n\
         | Benchmark | us/op |\n\
         |---|---:|\n\
         | decode_body_cow UTF-8 (512 KB, zero-copy) | {:.1} |\n\
         | decode_body_cow Shift_JIS (512 KB, pre-sized) | {:.1} |\n\
         | decode_body_cow EUC-JP (512 KB, pre-sized) | {:.1} |\n\
         | http_fetch + decode_body_owned gzip (512 KB) | {:.1} |\n\
         | http_fetch + decode_body_owned brotli (512 KB) | {:.1} |",
        utf8_us, sjis_us, euc_us, gzip_us, br_us
    );
}

#[test]
fn handoff_jar_atomic_persistence_round_trip_permissions_and_ttl_pruning() {
    let dir = tempfile::tempdir().unwrap();
    let jar_path = dir.path().join("subdir").join("session_handoff.json");

    // Missing file returns empty default jar via load_or_default.
    let empty_loaded = SessionHandoffJar::load_or_default(&jar_path).unwrap();
    assert!(empty_loaded.is_empty());

    let jar = SessionHandoffJar::new(32, 16, Duration::from_secs(1800));
    let profile = CoherentFingerprintProfile::chrome_default().with_locale("ja-JP");
    let t0 = Instant::now();
    let now_unix: u64 = 1_750_000_000;

    // Active origin with subdomain + host-only + expired cookie.
    jar.store_session_at(
        "https://app.example.com/dashboard",
        profile.clone(),
        vec![
            HandoffCookie::new("session_token", "tok_live_123", ".example.com")
                .with_path("/")
                .with_secure(true)
                .with_http_only(true)
                .with_expires_unix_secs(now_unix + 3600),
            HandoffCookie::new("app_pref", "dark", "app.example.com")
                .with_path("/dashboard")
                .with_secure(true)
                .with_expires_unix_secs(now_unix + 3600),
            HandoffCookie::new("stale_cookie", "expired", "app.example.com")
                .with_path("/")
                .with_expires_unix_secs(now_unix - 10),
        ],
        Some(Duration::from_secs(900)),
        t0,
    )
    .unwrap();

    // Short-lived origin that will be expired by t0 + 60s.
    jar.store_session_at(
        "https://ephemeral.example.org/",
        profile.clone(),
        vec![HandoffCookie::new("short", "val", "ephemeral.example.org")
            .with_expires_unix_secs(now_unix + 3600)],
        Some(Duration::from_secs(30)),
        t0,
    )
    .unwrap();

    // Save at t0 + 60s: ephemeral origin is pruned, active origins remain (app.example.com + parent example.com).
    let saved = jar
        .save_to_path_at(&jar_path, t0 + Duration::from_secs(60), now_unix + 60)
        .unwrap();
    assert_eq!(saved, 2);

    // Atomic overwrite leaves no temporary sibling files and enforces 0600 on Unix.
    let saved_again = jar
        .save_to_path_at(&jar_path, t0 + Duration::from_secs(60), now_unix + 60)
        .unwrap();
    assert_eq!(saved_again, 2);

    let entries: Vec<_> = std::fs::read_dir(jar_path.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(
        entries,
        vec![std::ffi::OsString::from("session_handoff.json")]
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&jar_path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "persisted jar must have 0600 mode");
    }

    // Load at now_unix + 120: active session + subdomain matching work identically.
    let loaded = SessionHandoffJar::load_from_path_at(&jar_path, t0, now_unix + 120).unwrap();
    assert_eq!(loaded.len(), 2);

    let mut out = String::with_capacity(256);
    let url_app = Url::parse("https://app.example.com/dashboard/settings").unwrap();
    let n = loaded.format_cookie_header_into(&url_app, t0, now_unix + 120, &mut out);
    assert_eq!(n, 2);
    assert_eq!(out, "app_pref=dark; session_token=tok_live_123");

    // Sibling subdomain receives the `.example.com` cookie, not host-only `app_pref`.
    let url_api = Url::parse("https://api.example.com/v1").unwrap();
    let n_api = loaded.format_cookie_header_into(&url_api, t0, now_unix + 120, &mut out);
    assert_eq!(n_api, 1);
    assert_eq!(out, "session_token=tok_live_123");

    // Lookalike domain never matches.
    let url_evil = Url::parse("https://evil-example.com/").unwrap();
    assert_eq!(
        loaded.format_cookie_header_into(&url_evil, t0, now_unix + 120, &mut out),
        0
    );

    // Loading after TTL expiration prunes all expired origins.
    let expired_loaded =
        SessionHandoffJar::load_from_path_at(&jar_path, t0, now_unix + 2000).unwrap();
    assert!(expired_loaded.is_empty());

    // Symlinks must be refused on both save and load (Unix).
    #[cfg(unix)]
    {
        let link_path = dir.path().join("symlink_jar.json");
        std::os::unix::fs::symlink(&jar_path, &link_path).unwrap();
        assert!(SessionHandoffJar::load_from_path(&link_path).is_err());
        assert!(jar.save_to_path(&link_path).is_err());
    }
}

#[test]
fn bench_handoff_jar_persist_load_and_lookup() {
    const N_LOOKUP: usize = 10_000;
    const N_IO: usize = 20;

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
            HandoffCookie::new("session_id", "sess_9876543210", &domain)
                .with_path("/app")
                .with_secure(true)
                .with_http_only(true)
                .with_expires_unix_secs(now_unix + 3600),
            HandoffCookie::new("prefs", "lang=ja&tz=Asia/Tokyo", &domain)
                .with_path("/")
                .with_expires_unix_secs(now_unix + 3600),
        ];
        jar.store_session_at(&origin, profile.clone(), cookies, None, t0)
            .unwrap();
    }

    let dir = tempfile::tempdir().unwrap();
    let jar_path = dir.path().join("bench_handoff.json");

    let start_save = Instant::now();
    for _ in 0..N_IO {
        let count = jar.save_to_path_at(&jar_path, t0, now_unix).unwrap();
        assert_eq!(count, 64);
    }
    let save_elapsed = start_save.elapsed();

    let start_load = Instant::now();
    let mut loaded = SessionHandoffJar::default();
    for _ in 0..N_IO {
        loaded = SessionHandoffJar::load_from_path_at(&jar_path, t0, now_unix).unwrap();
        assert_eq!(loaded.len(), 64);
    }
    let load_elapsed = start_load.elapsed();

    let lookup_urls: Vec<Url> = (0..64)
        .map(|i| Url::parse(&format!("https://site{i}.example.com/app/page2")).unwrap())
        .collect();
    let mut cookie_buf = String::with_capacity(256);
    let mut total_cookies = 0usize;
    let start_lookup = Instant::now();
    for i in 0..N_LOOKUP {
        let u = &lookup_urls[i & 63];
        total_cookies +=
            loaded.format_cookie_header_into(black_box(u), t0, now_unix, &mut cookie_buf);
        black_box(&cookie_buf);
    }
    let lookup_elapsed = start_lookup.elapsed();
    assert_eq!(total_cookies, N_LOOKUP * 2);

    eprintln!(
        "\n[L6-03 SessionHandoffJar persistence & lookup benchmarks]\n\
         | Benchmark | Total (ms) | per-op | Throughput (ops/s) |\n\
         |---|---:|---:|---:|\n\
         | save_to_path (64 origins, atomic 0600, N={N_IO}) | {:.3} | {:.3} ms | {:.0} |\n\
         | load_from_path (64 origins, prune+verify, N={N_IO}) | {:.3} | {:.3} ms | {:.0} |\n\
         | loaded jar lookup+format (host-only fast path, N={N_LOOKUP}) | {:.3} | {:.1} ns | {:.0} |",
        save_elapsed.as_secs_f64() * 1e3,
        save_elapsed.as_secs_f64() * 1e3 / N_IO as f64,
        N_IO as f64 / save_elapsed.as_secs_f64(),
        load_elapsed.as_secs_f64() * 1e3,
        load_elapsed.as_secs_f64() * 1e3 / N_IO as f64,
        N_IO as f64 / load_elapsed.as_secs_f64(),
        lookup_elapsed.as_secs_f64() * 1e3,
        lookup_elapsed.as_nanos() as f64 / N_LOOKUP as f64,
        N_LOOKUP as f64 / lookup_elapsed.as_secs_f64(),
    );
}
