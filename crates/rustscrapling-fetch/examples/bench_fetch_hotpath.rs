//! Deterministic hot-path microbenchmark for `rustscrapling-fetch`.
//!
//! Measures latency (µs/op) and throughput (MB/s) for:
//! - `classify_waf_detailed` on clean 400KB HTML articles & WAF interstitials
//! - `challenge_detected` / `cloudflare_challenge` (`is_challenge` + `is_interstitial`)
//! - `content_defect` & `ContentInput::warnings` on 400KB HTML pages
//! - `ladder_page_improves` on 400KB HTML pages
//! - `distill_from_exchanges` on realistic multi-exchange JSON captures
//!
//! Run with:
//! `./scripts/cargo-safe run --release -p rustscrapling-fetch --example bench_fetch_hotpath`

use rustscrapling_fetch::distill::{distill_from_exchanges, CapturedExchange, DistillOptions};
use rustscrapling_fetch::{
    challenge_detected, classify_waf_detailed, cloudflare_challenge, content_defect,
    ladder_page_improves, ContentInput, FetchTier,
};
use std::collections::BTreeMap;
use std::hint::black_box;
use std::time::Instant;

fn build_clean_article_html(target_bytes: usize) -> Vec<u8> {
    let mut html = String::with_capacity(target_bytes + 4096);
    html.push_str(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <title>Systems Performance Engineering in Rust — Deep Dive</title>\
         <style>body{font-family:system-ui,sans-serif;line-height:1.6;margin:0;padding:0;}\n",
    );
    // Realistic ~48KB inline CSS + script bundle in <head>
    for i in 0..400 {
        html.push_str(&format!(
            ".cls-{i}{{display:flex;padding:{p}px;margin:0 auto;color:#222;background:#fff;}}\n",
            p = i % 24
        ));
    }
    html.push_str("</style><script>window.__BOOTSTRAP__={");
    for i in 0..600 {
        html.push_str(&format!("\"k{i}\":\"val_{i}_payload_data\","));
    }
    html.push_str(
        "\"ok\":true};</script></head><body><header><nav><a href=\"/\">Home</a>\
        <a href=\"/docs\">Docs</a><a href=\"/blog\">Blog</a></nav></header><main><article>\
        <h1>Zero-Allocation Scanning in High-Throughput Rust Fetchers</h1>",
    );
    let paragraph = "<p>Modern web pages routinely ship hundreds of kilobytes of inline CSS, \
        hydration JSON, and script tags before the main article prose begins. Scanning these \
        payloads without allocating lowercased copies keeps tail latency predictable and avoids \
        allocator pressure under high concurrency.</p>\n";
    while html.len() < target_bytes {
        html.push_str(paragraph);
    }
    html.push_str(
        "</article></main><footer><p>Copyright 2026 Example Corp.</p></footer></body></html>",
    );
    html.into_bytes()
}

fn build_waf_interstitial_html(target_bytes: usize) -> Vec<u8> {
    let mut html = String::with_capacity(target_bytes + 4096);
    html.push_str(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\">\
         <title>Just a moment...</title><style>",
    );
    for i in 0..300 {
        html.push_str(&format!(".cf-spinner-{i}{{opacity:0.{};}}\n", i % 10));
    }
    html.push_str(
        "</style><script>var _cf_chl_opt={cvId:'3',cZone:'example.com',ctype: 'managed'};",
    );
    // Realistic ~320KB obfuscated JS challenge payload
    let chunk = "function _0x4a2f(a,b){return (a^b)+0x1f3a;}\n";
    while html.len() < target_bytes {
        html.push_str(chunk);
    }
    html.push_str(
        "</script></head><body><div id=\"cf-wrapper\">\
         <h1>Checking if the site connection is secure</h1>\
         <p>Verify you are human by completing the action below. Cloudflare Ray ID: 8abc1234.</p>\
         <div class=\"cf-turnstile\"></div></div></body></html>",
    );
    html.into_bytes()
}

fn build_akamai_interstitial_html(target_bytes: usize) -> Vec<u8> {
    let mut html = String::with_capacity(target_bytes + 4096);
    html.push_str(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>Access Denied</title><script>",
    );
    let chunk = "var bm_sensor_data = '0123456789abcdef0123456789abcdef';\n";
    while html.len() < target_bytes {
        html.push_str(chunk);
    }
    html.push_str(
        "</script></head><body><h1>Access Denied</h1>\
         <p>You don't have permission to access \"http://shop.example.com/item/123\" on this server.</p>\
         <p>Reference #18.30153b17.1764945123.1a2b3c4d</p></body></html>",
    );
    html.into_bytes()
}

fn build_distill_fixture() -> (String, String, Vec<CapturedExchange>) {
    let page_url = "https://shop.example.test/products/84729".to_owned();
    let mut rendered_text = String::with_capacity(32_000);
    for i in 0..200 {
        rendered_text.push_str(&format!(
            "Precision Mechanical Keyboard Switch Pack {i} tactile actuation force 55g durable POM stem lubricated factory finish. "
        ));
    }

    let mut exchanges = Vec::with_capacity(20);
    // 10 telemetry / non-candidate exchanges
    for i in 0..10 {
        exchanges.push(CapturedExchange {
            url: format!("https://www.google-analytics.com/g/collect?v=2&tid=G-TEST{i}"),
            method: "POST".into(),
            status: Some(200),
            resource_type: Some("Fetch".into()),
            mime_type: Some("application/json".into()),
            response_body: Some(r#"{"ok":true}"#.into()),
            ..Default::default()
        });
    }
    // 8 unrelated JSON config/sidebar exchanges
    for i in 0..8 {
        let mut body = String::from(r#"{"items":["#);
        for j in 0..40 {
            if j > 0 {
                body.push(',');
            }
            body.push_str(&format!(
                r#"{{"id":{j},"label":"Navigation Category {i}-{j}","slug":"cat-{i}-{j}"}}"#
            ));
        }
        body.push_str("]}");
        exchanges.push(CapturedExchange {
            url: format!("https://shop.example.test/api/v1/nav/menu-{i}?utm_source=web"),
            method: "GET".into(),
            status: Some(200),
            resource_type: Some("XHR".into()),
            mime_type: Some("application/json".into()),
            request_headers: BTreeMap::from([
                ("Accept".into(), "application/json".into()),
                ("X-Requested-With".into(), "XMLHttpRequest".into()),
            ]),
            response_body: Some(body),
            ..Default::default()
        });
    }
    // 2 rich product API exchanges
    let mut product_body = String::from(
        r#"{"product":{"id":84729,"title":"Precision Mechanical Keyboard Switch Pack","reviews":["#,
    );
    for i in 0..120 {
        if i > 0 {
            product_body.push(',');
        }
        product_body.push_str(&format!(
            r#"{{"id":{i},"title":"Precision Mechanical Keyboard Switch Pack {i}","body":"Precision Mechanical Keyboard Switch Pack {i} tactile actuation force 55g durable POM stem lubricated factory finish."}}"#
        ));
    }
    product_body.push_str("]}}");
    exchanges.push(CapturedExchange {
        url: "https://shop.example.test/api/v2/products/84729?lang=en&utm_campaign=spring&api_key=SECRET_KEY_VALUE_123456".into(),
        method: "GET".into(),
        status: Some(200),
        resource_type: Some("Fetch".into()),
        mime_type: Some("application/json; charset=utf-8".into()),
        request_headers: BTreeMap::from([
            ("Accept".into(), "application/json".into()),
            ("Authorization".into(), "Bearer eyJhbGciOiJIUzI1NiJ9.supersecret".into()),
            ("Cookie".into(), "cf_clearance=tok123; session_id=topsecret".into()),
            ("Origin".into(), "https://shop.example.test".into()),
        ]),
        response_body: Some(product_body),
        ..Default::default()
    });
    (page_url, rendered_text, exchanges)
}

fn bench<F: FnMut()>(name: &str, iters: usize, bytes_per_iter: usize, mut f: F) {
    // Warmup
    for _ in 0..3.min(iters) {
        f();
    }
    let start = Instant::now();
    for _ in 0..iters {
        f();
    }
    let elapsed = start.elapsed();
    let us_per_op = elapsed.as_secs_f64() * 1_000_000.0 / iters as f64;
    let total_mb = (bytes_per_iter as f64 * iters as f64) / (1024.0 * 1024.0);
    let mb_per_s = total_mb / elapsed.as_secs_f64();
    println!(
        "{name:<42} | {us_per_op:>9.2} us/op | {mb_per_s:>9.1} MB/s | ({iters} iters, {:.1} KB)",
        bytes_per_iter as f64 / 1024.0
    );
}

fn main() {
    let clean_html = build_clean_article_html(400 * 1024);
    let cf_interstitial = build_waf_interstitial_html(350 * 1024);
    let akamai_interstitial = build_akamai_interstitial_html(350 * 1024);

    let cdn_headers = vec![
        ("server".to_owned(), "cloudflare".to_owned()),
        ("cf-ray".to_owned(), "8abc12345678-NRT".to_owned()),
        (
            "content-type".to_owned(),
            "text/html; charset=utf-8".to_owned(),
        ),
        (
            "set-cookie".to_owned(),
            "__cf_bm=abc123; Path=/; HttpOnly".to_owned(),
        ),
    ];
    let html_headers = vec![(
        "content-type".to_owned(),
        "text/html; charset=utf-8".to_owned(),
    )];

    let (distill_url, distill_dom, distill_exchanges) = build_distill_fixture();
    let distill_bytes: usize = distill_dom.len()
        + distill_exchanges
            .iter()
            .filter_map(|e| e.response_body.as_ref().map(String::len))
            .sum::<usize>();

    println!(
        "{:<42} | {:>15} | {:>14} | Details",
        "Benchmark", "Latency", "Throughput"
    );
    println!("{}", "-".repeat(95));

    bench(
        "classify_waf_detailed (clean 400KB)",
        200,
        clean_html.len(),
        || {
            let res = classify_waf_detailed(200, &cdn_headers, &clean_html);
            assert!(res.is_none());
            black_box(res);
        },
    );

    bench(
        "classify_waf_detailed (CF 350KB 200)",
        200,
        cf_interstitial.len(),
        || {
            let res = classify_waf_detailed(200, &html_headers, &cf_interstitial);
            assert!(res.is_some());
            black_box(res);
        },
    );

    bench(
        "classify_waf_detailed (Akamai 350KB 200)",
        100,
        akamai_interstitial.len(),
        || {
            let res = classify_waf_detailed(200, &html_headers, &akamai_interstitial);
            assert!(res.is_some());
            black_box(res);
        },
    );

    bench(
        "challenge_detected (clean 400KB)",
        200,
        clean_html.len(),
        || {
            let res = challenge_detected(&cdn_headers, &clean_html);
            assert!(!res);
            black_box(res);
        },
    );

    bench(
        "cloudflare_challenge (CF 350KB)",
        200,
        cf_interstitial.len(),
        || {
            let res = cloudflare_challenge(&html_headers, &cf_interstitial);
            assert!(res);
            black_box(res);
        },
    );

    bench("content_defect (clean 400KB)", 30, clean_html.len(), || {
        let res = content_defect(
            200,
            &cdn_headers,
            &clean_html,
            FetchTier::Http,
            "https://example.com/article",
        );
        assert!(res.is_none());
        black_box(res);
    });

    bench(
        "content_defect (CF 350KB 200)",
        100,
        cf_interstitial.len(),
        || {
            let res = content_defect(
                200,
                &html_headers,
                &cf_interstitial,
                FetchTier::Http,
                "https://example.com/article",
            );
            assert!(res.is_some());
            black_box(res);
        },
    );

    bench(
        "ContentInput::warnings (clean 400KB)",
        100,
        clean_html.len(),
        || {
            let input = ContentInput::new(
                200,
                &cdn_headers,
                &clean_html,
                FetchTier::Http,
                "https://example.com/article",
            );
            let res = input.warnings();
            assert!(res.is_empty());
            black_box(res);
        },
    );

    bench(
        "ladder_page_improves (clean vs CF)",
        30,
        clean_html.len() + cf_interstitial.len(),
        || {
            let res = ladder_page_improves((200, &clean_html), (200, &cf_interstitial));
            assert!(res);
            black_box(res);
        },
    );

    bench(
        "distill_from_exchanges (20 exch)",
        100,
        distill_bytes,
        || {
            let res = distill_from_exchanges(
                &distill_url,
                &distill_dom,
                &distill_exchanges,
                &DistillOptions::default(),
            );
            assert!(res.is_ok());
            let _ = black_box(res);
        },
    );
}
