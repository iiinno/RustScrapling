//! Deterministic hot-path benchmark for `rustscrapling-browser` stealth,
//! CDP event/cookie processing, and 400KB HTML capture post-processing:
//!   (a) stealth JS payload assembly & fingerprint coherence generation (10,000 calls)
//!   (b) CDP network/event/cookie payload parsing & filtering (10,000 events)
//!   (c) HTML capture post-processing (`detect_block` + `detect_waf_body`) on 400KB pages
//!
//! Run with:
//!   ./scripts/cargo-safe run --release -p rustscrapling-browser --example bench_browser_stealth

use std::collections::BTreeMap;
use std::hint::black_box;
use std::time::Instant;

use rustscrapling_browser::bench_support::{
    build_playwright_bootstrap, build_ua_override_params, is_unused_event_text, parse_cdp_cookie,
    playwright_cookie, NetworkCaptureBench,
};
use rustscrapling_browser::{
    detect_block, detect_waf_body, fingerprint_for, navigator_languages_for_accept_language,
    parse_state, validate_state, CdpEvent, FINGERPRINTS,
};
use serde_json::{json, Value};

fn build_400kb_html() -> String {
    let head = "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">\
        <title>RustScrapling Performance Engineering Guide 2026</title>\
        <style>body{font-family:system-ui;margin:0;padding:24px;}article{max-width:960px;}</style>\
        <script>window.__INITIAL_STATE__ = {\"theme\":\"dark\",\"flags\":{\"v2\":true}};</script>\
        </head><body><main><header><h1>Performance Engineering in Rust</h1></header>";
    let section = "<section class=\"article-block\" data-section=\"perf\">\
        <h2>Zero-Allocation Scanning &amp; CDP Pipeline Tuning</h2>\
        <p>Modern stealth browser automation must keep per-page latency minimal while preserving \
        full fingerprint coherence across User-Agent, Client Hints, Accept-Language, and viewport \
        dimensions. Eliminating redundant string allocations on large 400KB DOM snapshots directly \
        reduces tail latency under concurrent workloads.</p>\
        <ul><li>Metric A: p50 latency under 1.5ms</li><li>Metric B: bounded memory ring</li>\
        <li>Metric C: zero-copy handoff to extraction tier</li></ul></section>\n";
    let mut html = String::with_capacity(410 * 1024);
    html.push_str(head);
    while html.len() < 400 * 1024 {
        html.push_str(section);
    }
    html.push_str("</main></body></html>");
    html
}

fn build_cdp_network_events(count: usize) -> Vec<CdpEvent> {
    let mut events = Vec::with_capacity(count);
    let mut req_idx = 0usize;
    while events.len() < count {
        let id = format!("req-{req_idx}");
        let is_doc = req_idx.is_multiple_of(200);
        let is_api = !is_doc && req_idx.is_multiple_of(5);
        let resource_type = if is_doc {
            "Document"
        } else if is_api {
            "Fetch"
        } else if req_idx.is_multiple_of(3) {
            "Script"
        } else {
            "Image"
        };
        let url = if is_doc {
            format!("https://www.example.com/articles/page-{req_idx}?utm_source=bench#top")
        } else if is_api {
            format!("https://api.example.com/v2/items/{req_idx}?token=secret123")
        } else {
            format!("https://cdn.example.com/assets/chunk-{req_idx}.js?v=42")
        };

        events.push(CdpEvent {
            method: "Network.requestWillBeSent".into(),
            session_id: Some("sess-1".into()),
            params: json!({
                "requestId": id,
                "type": resource_type,
                "request": {
                    "url": url,
                    "method": if is_api { "POST" } else { "GET" },
                    "headers": {
                        "User-Agent": FINGERPRINTS[0].user_agent,
                        "Accept": "application/json, text/html",
                        "Accept-Language": "en-US,en;q=0.9",
                        "Referer": "https://www.example.com/search?q=rust&token=abc",
                        "Sec-CH-UA": FINGERPRINTS[0].sec_chua,
                        "Sec-Fetch-Mode": "cors",
                        "Authorization": "Bearer secret-jwt-token",
                        "X-Custom-Header": "ignored"
                    }
                }
            }),
        });
        if events.len() >= count {
            break;
        }
        events.push(CdpEvent {
            method: "Network.responseReceived".into(),
            session_id: Some("sess-1".into()),
            params: json!({
                "requestId": id,
                "type": resource_type,
                "response": {
                    "url": url,
                    "status": 200,
                    "mimeType": if is_api { "application/json" } else { "text/html" },
                    "headers": {
                        "Content-Type": if is_api { "application/json; charset=utf-8" } else { "text/html; charset=utf-8" },
                        "Content-Length": "4096",
                        "Server": "nginx",
                        "Cache-Control": "public, max-age=3600",
                        "ETag": "\"abc123\"",
                        "X-Request-Id": "req-uuid-12345",
                        "X-Frame-Options": "SAMEORIGIN",
                        "X-Content-Type-Options": "nosniff",
                        "CF-Ray": "8a1b2c3d4e5f-NRT"
                    }
                }
            }),
        });
        if events.len() >= count {
            break;
        }
        events.push(CdpEvent {
            method: "Network.loadingFinished".into(),
            session_id: Some("sess-1".into()),
            params: json!({
                "requestId": id,
                "encodedDataLength": 4096.0
            }),
        });
        req_idx += 1;
    }
    events
}

fn build_cdp_cookies(count: usize) -> Vec<Value> {
    (0..count)
        .map(|i| {
            json!({
                "name": format!("session_cookie_{i}"),
                "value": format!("val_{i}_abcdef0123456789"),
                "domain": ".example.com",
                "path": "/",
                "expires": 1_893_456_000.0,
                "size": 42,
                "httpOnly": true,
                "secure": true,
                "session": false,
                "sameSite": "Lax",
                "priority": "Medium",
                "sameParty": false,
                "sourceScheme": "Secure",
                "sourcePort": 443,
                "partitionKey": {
                    "topLevelSite": "https://example.com",
                    "hasCrossSiteAncestor": false
                }
            })
        })
        .collect()
}

fn main() {
    let html_400kb = build_400kb_html();

    // --- (a1) Stealth JS payload assembly (Playwright bootstrap, 10,000 calls) ---
    let js_iters = 10_000usize;
    let t0 = Instant::now();
    let mut js_len = 0usize;
    for i in 0..js_iters {
        // Common case: fresh page (frame_seq == 0), plus periodic non-zero frame_seq.
        let frame_seq = if i.is_multiple_of(10) {
            (i / 10) as u64
        } else {
            0
        };
        let script = build_playwright_bootstrap(black_box(frame_seq));
        js_len += script.len();
    }
    let a1_elapsed = t0.elapsed();

    // --- (a2) Fingerprint coherence & UA override metadata generation (10,000 calls) ---
    let fp_iters = 10_000usize;
    let unlisted_ua = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/156.0.0.0 Safari/537.36";
    let t0 = Instant::now();
    let mut fp_checksum = 0usize;
    for i in 0..fp_iters {
        let fp = fingerprint_for(i as u64);
        let ua = if i.is_multiple_of(4) {
            unlisted_ua
        } else {
            fp.user_agent
        };
        let own_metadata = i.is_multiple_of(2);
        let params = build_ua_override_params(
            black_box(ua),
            black_box(Some(fp.accept_language)),
            black_box(own_metadata),
        );
        let headers = fp.headers();
        let langs = navigator_languages_for_accept_language(black_box(fp.accept_language));
        fp_checksum += params.as_object().map_or(0, |m| m.len()) + headers.len() + langs.len();
    }
    let a2_elapsed = t0.elapsed();

    // --- (b1) CDP network event parsing & filtering (10,000 events) ---
    let events = build_cdp_network_events(10_000);
    let mut capture = NetworkCaptureBench::default();
    let t0 = Instant::now();
    for event in &events {
        capture.observe(black_box(event));
    }
    let b1_elapsed = t0.elapsed();
    let b1_records = capture.record_count();
    let b1_docs = capture.document_count();

    // --- (b2) Transport unused-event fast filter (10,000 frames incl. 400KB DOM responses) ---
    let noisy_frame =
        r#"{"method":"Network.dataReceived","params":{"requestId":"1","dataLength":4096}}"#;
    let useful_frame =
        r#"{"method":"Network.responseReceived","sessionId":"s1","params":{"requestId":"1"}}"#;
    let large_dom_response = format!(
        r#"{{"id":42,"result":{{"outerHTML":"{}"}}}}"#,
        "x".repeat(400 * 1024)
    );
    let t0 = Instant::now();
    let mut unused_hits = 0usize;
    for i in 0..10_000usize {
        let frame = match i % 10 {
            0 => large_dom_response.as_str(),
            1..=5 => noisy_frame,
            _ => useful_frame,
        };
        if is_unused_event_text(black_box(frame)) {
            unused_hits += 1;
        }
    }
    let b2_elapsed = t0.elapsed();

    // --- (b3) Cookie payload parsing & Playwright state validation (10,000 cookies + 200 state parses) ---
    let raw_cookies = build_cdp_cookies(10_000);
    let t0 = Instant::now();
    let mut cookie_checksum = 0usize;
    for raw in &raw_cookies {
        if let Some(c) = parse_cdp_cookie(black_box(raw)) {
            cookie_checksum += c.name.len();
        }
        let pw = playwright_cookie(black_box(raw));
        cookie_checksum += pw.as_object().map_or(0, |m| m.len());
    }
    let b3_cookie_elapsed = t0.elapsed();

    let state_json = serde_json::to_vec(&json!({
        "cookies": &raw_cookies[..200],
        "origins": [{
            "origin": "https://example.com",
            "localStorage": [
                {"name": "theme", "value": "dark"},
                {"name": "session_meta", "value": "v2"}
            ],
            "indexedDB": [{
                "name": "app_cache",
                "version": 1,
                "stores": [{
                    "name": "kv",
                    "records": [
                        {"key": "k1", "value": {"a": 1, "b": "hello"}},
                        {"key": "k2", "value": {"a": 2, "b": "world"}}
                    ],
                    "indexes": [],
                    "autoIncrement": false
                }]
            }]
        }]
    }))
    .unwrap();
    let t0 = Instant::now();
    let mut state_checksum = 0usize;
    for _ in 0..200usize {
        let st = parse_state(black_box(&state_json)).unwrap();
        validate_state(black_box(&st)).unwrap();
        state_checksum += st.cookies.len();
    }
    let b3_state_elapsed = t0.elapsed();

    // --- (c) 400KB HTML capture post-processing (`detect_block` + `detect_waf_body`, 200 iters) ---
    let mut doc_headers = BTreeMap::new();
    doc_headers.insert(
        "content-type".to_owned(),
        "text/html; charset=utf-8".to_owned(),
    );
    doc_headers.insert("server".to_owned(), "cloudflare".to_owned());
    let html_iters = 200usize;
    let t0 = Instant::now();
    let mut block_hits = 0usize;
    for _ in 0..html_iters {
        if detect_block(black_box(&html_400kb), Some(200), black_box(&doc_headers)).is_some() {
            block_hits += 1;
        }
        if detect_waf_body(black_box(&html_400kb)).is_some() {
            block_hits += 1;
        }
    }
    let c_elapsed = t0.elapsed();

    println!("=== bench_browser_stealth (release) ===");
    println!(
        "(a1) Stealth JS bootstrap assembly ({js_iters} calls):        {:>8.3} ms  (len={js_len})",
        a1_elapsed.as_secs_f64() * 1e3
    );
    println!(
        "(a2) Fingerprint coherence & UA metadata ({fp_iters} calls):  {:>8.3} ms  (chk={fp_checksum})",
        a2_elapsed.as_secs_f64() * 1e3
    );
    println!(
        "(b1) CDP NetworkCapture::observe (10,000 events):             {:>8.3} ms  (records={b1_records}, docs={b1_docs})",
        b1_elapsed.as_secs_f64() * 1e3
    );
    println!(
        "(b2) Transport unused-event filter (10,000 frames w/ 400KB):  {:>8.3} ms  (unused={unused_hits})",
        b2_elapsed.as_secs_f64() * 1e3
    );
    println!(
        "(b3) Cookie parse + Playwright norm (10,000 cookies):         {:>8.3} ms  (chk={cookie_checksum})",
        b3_cookie_elapsed.as_secs_f64() * 1e3
    );
    println!(
        "(b4) Storage state parse + validate (200x, 200 cookies+IDB):  {:>8.3} ms  (chk={state_checksum})",
        b3_state_elapsed.as_secs_f64() * 1e3
    );
    println!(
        "(c)  400KB HTML post-process (detect_block+waf, {html_iters}x):     {:>8.3} ms  ({:.3} us/iter, hits={block_hits}, bytes={})",
        c_elapsed.as_secs_f64() * 1e3,
        c_elapsed.as_secs_f64() * 1e6 / html_iters as f64,
        html_400kb.len()
    );
}
