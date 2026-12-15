//! Integration, replay, security, and micro-benchmark suite for Track L4-10:
//! Zero-Browser Auto-API Learning (CDP Network-to-HTTP Playbook Synthesizer).

use rustscrapling_fetch::limitbreak::PlaybookIndex;
use rustscrapling_fetch::playbook::{
    match_playbook_url_fast, rank_api_candidates, resolve_playbook_request_body,
    resolve_playbook_url, sanitize_playbook_headers, synthesize_http_playbook, AlternateFormat,
    ApiEndpointCandidate, LearnedHttpPlaybook, LearnedPlaybookIndex,
};
use std::collections::BTreeMap;
use std::hint::black_box;
use std::time::Instant;

fn make_noisy_browser_trace(noise_count: usize, page_id: &str) -> Vec<ApiEndpointCandidate> {
    let mut candidates = Vec::with_capacity(noise_count + 4);

    let noise_templates: &[(&str, &str, u16, &str, usize, f64)] = &[
        (
            "https://www.google-analytics.com/g/collect?v=2&tid=G-XYZ",
            "GET",
            200,
            "application/json",
            48,
            0.12,
        ),
        (
            "https://stats.doubleclick.net/r/collect?id=99",
            "GET",
            200,
            "application/json",
            64,
            0.10,
        ),
        (
            "https://example.com/telemetry/events?batch=1",
            "GET",
            200,
            "application/json",
            120,
            0.15,
        ),
        (
            "https://example.com/assets/hero.webp",
            "GET",
            200,
            "image/webp",
            92_000,
            0.0,
        ),
        (
            "https://example.com/static/app.bundle.js",
            "GET",
            200,
            "application/javascript",
            180_000,
            0.0,
        ),
        (
            "https://example.com/api/v1/auth/session",
            "GET",
            200,
            "application/json",
            110,
            0.25,
        ),
        (
            "https://example.com/api/v1/posts/missing",
            "GET",
            404,
            "application/json",
            220,
            0.40,
        ),
        (
            "https://example.com/api/v1/posts/error",
            "GET",
            500,
            "application/json",
            240,
            0.45,
        ),
        (
            "https://example.com/api/v1/metrics/ping",
            "GET",
            200,
            "application/json",
            28,
            0.05,
        ),
        (
            "https://example.com/api/v1/write-comment",
            "POST",
            200,
            "application/json",
            180,
            0.55,
        ),
    ];

    for i in 0..noise_count {
        let (base_url, method, status, ct, body_size, richness) =
            noise_templates[i % noise_templates.len()];
        let sep = if base_url.contains('?') { '&' } else { '?' };
        candidates.push(ApiEndpointCandidate {
            url: format!("{base_url}{sep}seq={i}"),
            method: method.to_owned(),
            status,
            content_type: ct.to_owned(),
            safe_headers: BTreeMap::new(),
            request_body: None,
            body_size,
            json_richness_score: richness,
            field_count: 2,
            text_bytes: 16,
            sample_body: None,
        });
    }

    // Add a low-richness config stub on the same host
    candidates.push(ApiEndpointCandidate::from_json_sample(
        "https://example.com/api/v1/config",
        r#"{"feature_flags":{"darkMode":true,"beta":false},"version":"1.2.3","ping":"ok"}"#,
    ));

    // Add a GraphQL mutation (must be rejected)
    candidates.push(ApiEndpointCandidate {
        url: "https://example.com/graphql".to_owned(),
        method: "POST".to_owned(),
        status: 200,
        content_type: "application/json".to_owned(),
        safe_headers: BTreeMap::new(),
        request_body: Some(r#"{"query":"mutation TrackView { trackView(id: 12345) }"}"#.into()),
        body_size: 4096,
        json_richness_score: 0.99,
        field_count: 20,
        text_bytes: 3000,
        sample_body: None,
    });

    // Add the genuine content API endpoint
    let mut rich_headers = BTreeMap::new();
    rich_headers.insert("Accept".into(), "application/json".into());
    rich_headers.insert("Accept-Language".into(), "en-US,en;q=0.9".into());
    rich_headers.insert("Authorization".into(), "Bearer leaked-secret-token".into());
    rich_headers.insert("Cookie".into(), "session_id=topsecret".into());
    rich_headers.insert("X-Api-Key".into(), "sk-live-999999".into());
    rich_headers.insert("X-Csrf-Token".into(), "csrf-token-value".into());
    rich_headers.insert(
        "Referer".into(),
        format!("https://example.com/posts/{page_id}?token=secret123"),
    );

    let rich_body = format!(
        r#"{{
            "id": "{page_id}",
            "title": "Zero-Browser Auto-API Learning in RustScrapling",
            "author": "Ferris the Crab",
            "published_at": "2026-12-15T00:00:00Z",
            "summary": "Passively observes browser XHR and Fetch JSON payloads and synthesizes direct Tier 1 HTTP playbooks.",
            "body": "Modern SPAs render HTML from clean JSON APIs. By observing the first browser visit passively, we can rank structured endpoints by text richness and URL alignment, parameterize dynamic path segments, strip all credentials, and replay subsequent pages directly over HTTP in roughly 50 milliseconds.",
            "tags": ["rust", "scraping", "http", "cdp"],
            "comments": [
                {{"author": "alice", "text": "Direct HTTP replay saves massive CPU and memory on repeated crawls."}},
                {{"author": "bob", "text": "Strict credential header stripping makes the learned playbooks safe to persist."}}
            ]
        }}"#
    );

    let mut winner = ApiEndpointCandidate::from_json_sample(
        format!("https://example.com/api/v1/posts/{page_id}"),
        rich_body,
    );
    winner.safe_headers = rich_headers;
    candidates.push(winner);

    candidates
}

#[test]
fn synthesizes_playbook_from_500_noisy_browser_requests_and_replays() {
    let page_url = "https://example.com/posts/12345";
    let candidates = make_noisy_browser_trace(500, "12345");
    assert_eq!(candidates.len(), 503);

    let playbook = synthesize_http_playbook(page_url, &candidates)
        .expect("must synthesize playbook from noisy trace");

    assert_eq!(playbook.domain_pattern, "example.com");
    assert_eq!(playbook.page_path_pattern, "/posts/{1}");
    assert_eq!(
        playbook.api_url_template,
        "https://example.com/api/v1/posts/{1}"
    );
    assert_eq!(playbook.method, "GET");
    assert_eq!(playbook.format, AlternateFormat::Json);
    assert_eq!(playbook.param_count, 1);
    assert!(
        playbook.confidence > 0.70,
        "expected high confidence, got {}",
        playbook.confidence
    );

    // Replay across brand-new pages on Tier 1 HTTP without a browser
    assert_eq!(
        resolve_playbook_url(&playbook, "https://example.com/posts/98765").as_deref(),
        Some("https://example.com/api/v1/posts/98765")
    );
    assert_eq!(
        resolve_playbook_url(&playbook, "https://www.example.com/posts/rust-2026").as_deref(),
        Some("https://example.com/api/v1/posts/rust-2026")
    );

    // Non-matching paths, foreign domains, and traversal attempts must be rejected
    assert_eq!(
        resolve_playbook_url(&playbook, "https://evil.com/posts/98765"),
        None
    );
    assert_eq!(
        resolve_playbook_url(&playbook, "https://example.com/about"),
        None
    );
    assert_eq!(
        resolve_playbook_url(&playbook, "https://example.com/posts/123/extra"),
        None
    );
    assert_eq!(
        resolve_playbook_url(&playbook, "https://example.com/posts/..%2Fsecret"),
        None
    );
}

#[test]
fn playbook_strips_all_sensitive_headers_and_redacts_referer_query() {
    let mut raw = BTreeMap::new();
    raw.insert("Accept".into(), "application/json".into());
    raw.insert("Accept-Language".into(), "ja,en-US;q=0.9".into());
    raw.insert("X-Requested-With".into(), "XMLHttpRequest".into());
    raw.insert("Sec-Fetch-Mode".into(), "cors".into());
    raw.insert("Authorization".into(), "Bearer eyJhbGciOiJIUzI1NiJ9".into());
    raw.insert("Proxy-Authorization".into(), "Basic dXNlcjpwYXNz".into());
    raw.insert("Cookie".into(), "sid=deadbeef".into());
    raw.insert("Set-Cookie".into(), "sid=deadbeef; HttpOnly".into());
    raw.insert("X-Api-Key".into(), "key-12345".into());
    raw.insert("X-Csrf-Token".into(), "csrf-abc".into());
    raw.insert("X-Xsrf-Token".into(), "xsrf-def".into());
    raw.insert("X-Auth-Token".into(), "auth-ghi".into());
    raw.insert("X-Session-Id".into(), "sess-jkl".into());
    raw.insert("X-Custom-Secret".into(), "shhh".into());
    raw.insert("X-Signature".into(), "hmac-sha256".into());
    raw.insert("User-Agent".into(), "Bearer sneaky-in-ua".into());
    raw.insert(
        "Referer".into(),
        "https://user:pass@example.com/posts/12345?api_key=leak#frag".into(),
    );

    let clean = sanitize_playbook_headers(&raw);
    assert_eq!(
        clean.get("accept").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(
        clean.get("accept-language").map(String::as_str),
        Some("ja,en-US;q=0.9")
    );
    assert_eq!(
        clean.get("x-requested-with").map(String::as_str),
        Some("XMLHttpRequest")
    );
    assert_eq!(
        clean.get("sec-fetch-mode").map(String::as_str),
        Some("cors")
    );
    assert_eq!(
        clean.get("referer").map(String::as_str),
        Some("https://example.com/posts/12345")
    );
    // Value containing `Bearer ` must also be dropped even on allow-listed header
    assert!(!clean.contains_key("user-agent"));

    for (k, v) in &clean {
        assert!(!k.contains("auth"), "leaked header {k}");
        assert!(!k.contains("cookie"), "leaked header {k}");
        assert!(!k.contains("token"), "leaked header {k}");
        assert!(!k.contains("secret"), "leaked header {k}");
        assert!(!k.contains("key"), "leaked header {k}");
        assert!(!k.contains("csrf"), "leaked header {k}");
        assert!(!k.contains("xsrf"), "leaked header {k}");
        assert!(!k.contains("session"), "leaked header {k}");
        assert!(!k.contains("signature"), "leaked header {k}");
        assert!(!v.contains("leak"), "leaked value {v}");
        assert!(!v.contains("deadbeef"), "leaked value {v}");
    }
}

#[test]
fn playbook_parameterizes_slug_suffix_multi_segments_query_params_and_graphql_post() {
    // 1. Slug + `.json` suffix + static query param
    let slug_cand = ApiEndpointCandidate::from_json_sample(
        "https://api.shop.example.com/v2/catalog/wireless-mouse-99.json?currency=usd",
        r#"{"title":"Wireless Mouse 99","description":"Ultra-lightweight ergonomic wireless mouse with low-latency sensor.","price":79,"reviews":["Great battery life and comfortable grip for long coding sessions."]}"#,
    );
    let slug_pb = synthesize_http_playbook(
        "https://shop.example.com/products/wireless-mouse-99",
        &[slug_cand],
    )
    .expect("slug playbook");
    assert_eq!(slug_pb.page_path_pattern, "/products/{1}");
    assert_eq!(
        slug_pb.api_url_template,
        "https://api.shop.example.com/v2/catalog/{1}.json?currency=usd"
    );
    assert_eq!(
        resolve_playbook_url(
            &slug_pb,
            "https://shop.example.com/products/mech-keyboard-42"
        )
        .as_deref(),
        Some("https://api.shop.example.com/v2/catalog/mech-keyboard-42.json?currency=usd")
    );

    // 2. Multi-segment dynamic URL
    let multi_cand = ApiEndpointCandidate::from_json_sample(
        "https://example.com/api/users/alice-42/posts/9001",
        r#"{"title":"Deep Dive into Tokio","author":"alice-42","content":"Detailed walkthrough of cooperative scheduling, task budgets, and zero-copy I/O."}"#,
    );
    let multi_pb = synthesize_http_playbook(
        "https://example.com/users/alice-42/posts/9001",
        &[multi_cand],
    )
    .expect("multi-segment playbook");
    assert_eq!(multi_pb.page_path_pattern, "/users/{1}/posts/{2}");
    assert_eq!(
        multi_pb.api_url_template,
        "https://example.com/api/users/{1}/posts/{2}"
    );
    assert_eq!(multi_pb.param_count, 2);
    assert_eq!(
        resolve_playbook_url(&multi_pb, "https://example.com/users/bob-7/posts/5555").as_deref(),
        Some("https://example.com/api/users/bob-7/posts/5555")
    );

    // 3. Query parameter extraction (`{query:id}`)
    let query_cand = ApiEndpointCandidate::from_json_sample(
        "https://api.news.example.com/v0/item/424242.json",
        r#"{"id":424242,"title":"Show HN: Zero-Browser Playbooks","text":"Skip Chromium completely after the first visit by learning clean HTTP endpoints."}"#,
    );
    let query_pb =
        synthesize_http_playbook("https://news.example.com/item?id=424242", &[query_cand])
            .expect("query playbook");
    assert_eq!(
        query_pb.api_url_template,
        "https://api.news.example.com/v0/item/{query:id}.json"
    );
    assert_eq!(
        resolve_playbook_url(&query_pb, "https://news.example.com/item?id=777888").as_deref(),
        Some("https://api.news.example.com/v0/item/777888.json")
    );
    assert_eq!(
        resolve_playbook_url(&query_pb, "https://news.example.com/item"),
        None
    );

    // 4. Safe read-only GraphQL POST parameterization + request body replay
    let mut gql_cand = ApiEndpointCandidate::from_json_sample(
        "https://example.com/graphql",
        r#"{"data":{"post":{"id":"12345","title":"GraphQL Replay","body":"Replaying read-only GraphQL queries over Tier 1 HTTP avoids browser startup overhead."}}}"#,
    );
    gql_cand.method = "POST".to_owned();
    gql_cand.request_body = Some(
        r#"{"operationName":"GetPost","query":"query GetPost($id: ID!) { post(id: $id) { title body } }","variables":{"id":"12345"}}"#
            .to_owned(),
    );
    let gql_pb =
        synthesize_http_playbook("https://example.com/posts/12345", &[gql_cand]).expect("gql pb");
    assert_eq!(gql_pb.method, "POST");
    assert_eq!(
        resolve_playbook_url(&gql_pb, "https://example.com/posts/54321").as_deref(),
        Some("https://example.com/graphql")
    );
    let replayed_body = resolve_playbook_request_body(&gql_pb, "https://example.com/posts/54321")
        .expect("replayed graphql body");
    assert!(replayed_body.contains(r#""id":"54321""#));
    assert!(!replayed_body.contains("12345"));
}

#[test]
fn playbook_ranks_rich_content_json_above_sparse_and_unrelated_candidates_and_roundtrips_serde() {
    let page_url = "https://blog.example.org/articles/rust-perf-2026";
    let sparse_config = ApiEndpointCandidate::from_json_sample(
        "https://blog.example.org/api/config",
        r#"{"theme":"light","locale":"en","feature_flags":{"x":1}}"#,
    );
    let unrelated_third_party = ApiEndpointCandidate::from_json_sample(
        "https://widgets.thirdparty.net/v1/weather",
        r#"{"title":"Weather Widget","summary":"Partly cloudy with mild winds throughout the afternoon."}"#,
    );
    let rich_article = ApiEndpointCandidate::from_json_sample(
        "https://blog.example.org/api/v2/articles/rust-perf-2026",
        r#"{"slug":"rust-perf-2026","title":"Optimizing Rust HTTP Pipelines","author":"Masaki","summary":"Practical techniques for sub-50ms HTTP replay.","body":"By eliminating headless Chromium from repeated page fetches and hitting the underlying JSON API directly, latency drops by an order of magnitude while memory usage stays flat.","tags":["rust","performance","http2"]}"#,
    );

    let ranked = rank_api_candidates(
        page_url,
        &[
            sparse_config.clone(),
            unrelated_third_party.clone(),
            rich_article.clone(),
        ],
    );
    assert!(ranked.len() >= 2);
    assert_eq!(ranked[0].index, 2, "rich aligned article must rank #1");
    assert!(ranked[0].score > ranked[1].score);

    let pb = synthesize_http_playbook(
        page_url,
        &[sparse_config, unrelated_third_party, rich_article],
    )
    .expect("synthesized playbook");

    // Verify serde JSON round-trip and PlaybookIndex integration
    let serialized = serde_json::to_string(&pb).expect("serialize LearnedHttpPlaybook");
    let roundtripped: LearnedHttpPlaybook =
        serde_json::from_str(&serialized).expect("deserialize LearnedHttpPlaybook");
    assert_eq!(pb, roundtripped);

    let spec = pb.to_playbook_spec();
    let index = PlaybookIndex::build(vec![spec]).expect("build PlaybookIndex");
    assert!(index
        .match_url("https://blog.example.org/articles/another-post")
        .is_some());
}

#[test]
fn playbook_micro_benchmark_synthesis_and_replay_hot_paths() {
    let page_url = "https://example.com/posts/12345";
    let noisy_500 = make_noisy_browser_trace(500, "12345");

    // Warmup
    let playbook = synthesize_http_playbook(page_url, &noisy_500).expect("warmup synthesis");

    // Benchmark 1: Filter + rank + synthesize over 500 noisy browser requests
    let synth_iters = 200u32;
    let t0 = Instant::now();
    for _ in 0..synth_iters {
        let res = synthesize_http_playbook(black_box(page_url), black_box(&noisy_500));
        black_box(res);
    }
    let synth_elapsed = t0.elapsed();
    let synth_us_per_op = synth_elapsed.as_secs_f64() * 1_000_000.0 / synth_iters as f64;

    // Benchmark 2: Tier 1 HTTP URL replay resolution throughput
    let replay_iters = 10_000u32;
    let target = "https://example.com/posts/99887766";
    let t1 = Instant::now();
    for _ in 0..replay_iters {
        let resolved = resolve_playbook_url(black_box(&playbook), black_box(target));
        black_box(resolved);
    }
    let replay_elapsed = t1.elapsed();
    let replay_ns_per_op = replay_elapsed.as_secs_f64() * 1_000_000_000.0 / replay_iters as f64;

    // Benchmark 3: Header credential stripping throughput
    let mut dirty_headers = BTreeMap::new();
    dirty_headers.insert("Accept".into(), "application/json".into());
    dirty_headers.insert("Accept-Language".into(), "en-US".into());
    dirty_headers.insert("Authorization".into(), "Bearer secret-jwt".into());
    dirty_headers.insert("Cookie".into(), "sid=abc".into());
    dirty_headers.insert("X-Api-Key".into(), "sk-123".into());
    dirty_headers.insert("X-Csrf-Token".into(), "csrf-xyz".into());
    dirty_headers.insert(
        "Referer".into(),
        "https://example.com/posts/12345?token=secret".into(),
    );
    let hdr_iters = 10_000u32;
    let t2 = Instant::now();
    for _ in 0..hdr_iters {
        let clean = sanitize_playbook_headers(black_box(&dirty_headers));
        black_box(clean);
    }
    let hdr_elapsed = t2.elapsed();
    let hdr_ns_per_op = hdr_elapsed.as_secs_f64() * 1_000_000_000.0 / hdr_iters as f64;

    eprintln!(
        "[L4-10 BENCH] synthesize_500_noisy: {synth_us_per_op:.2} us/op ({synth_iters} iters) | \
         resolve_playbook_url: {replay_ns_per_op:.1} ns/op ({replay_iters} iters) | \
         sanitize_playbook_headers: {hdr_ns_per_op:.1} ns/op ({hdr_iters} iters)"
    );

    assert!(playbook.confidence > 0.7);
}

#[test]
fn learned_playbook_index_fast_lookup_and_replay_respects_host_prefix_and_security() {
    let posts_cand = ApiEndpointCandidate::from_json_sample(
        "https://example.com/api/v1/posts/12345",
        r#"{"title":"Rust Playbook Replay","body":"Fast zero-browser HTTP replay for structured JSON endpoints across repeated visits."}"#,
    );
    let posts_pb =
        synthesize_http_playbook("https://example.com/posts/12345", &[posts_cand]).unwrap();

    let prod_cand = ApiEndpointCandidate::from_json_sample(
        "https://api.shop.example.org/v2/items/widget-99.json",
        r#"{"title":"Widget 99","description":"High-throughput precision widget with full technical documentation and specs."}"#,
    );
    let prod_pb = synthesize_http_playbook(
        "https://www.shop.example.org/products/widget-99",
        &[prod_cand],
    )
    .unwrap();

    let index = LearnedPlaybookIndex::build(vec![posts_pb.clone(), prod_pb.clone()]);
    assert_eq!(index.len(), 2);
    assert!(!index.is_empty());

    // Exact, www-normalized, case-insensitive, and subdomain matches
    let (m1, url1) = index
        .resolve_url("https://WWW.EXAMPLE.COM/posts/998877")
        .expect("case-insensitive www match");
    assert_eq!(m1.id, posts_pb.id);
    assert_eq!(url1, "https://example.com/api/v1/posts/998877");

    let (m2, url2) = index
        .resolve_url("https://m.shop.example.org/products/keyboard-42")
        .expect("subdomain match");
    assert_eq!(m2.id, prod_pb.id);
    assert_eq!(
        url2,
        "https://api.shop.example.org/v2/items/keyboard-42.json"
    );

    // Non-matching prefix, wrong segment count, foreign host, and traversal must return None
    assert!(index.resolve_url("https://example.com/about/123").is_none());
    assert!(index
        .resolve_url("https://example.com/posts/123/extra")
        .is_none());
    assert!(index.resolve_url("https://evil.com/posts/123").is_none());
    assert!(index
        .resolve_url("https://example.com/posts/..%2Fsecret")
        .is_none());
}

#[test]
fn playbook_index_50k_lookup_benchmark_rung0() {
    let mut specs = Vec::with_capacity(64);
    let mut learned = Vec::with_capacity(64);
    for i in 0..64usize {
        let host = format!("site{i}.example.org");
        let cand = ApiEndpointCandidate::from_json_sample(
            format!("https://{host}/api/v1/posts/1001"),
            r#"{"title":"Benchmark Post","body":"Substantive benchmark article body for Rung 0 playbook index lookup latency testing."}"#,
        );
        let pb = synthesize_http_playbook(&format!("https://{host}/posts/1001"), &[cand])
            .expect("synthesize bench playbook");
        specs.push(pb.to_playbook_spec());
        learned.push(pb);
    }

    let pb_index = PlaybookIndex::build(specs).expect("build PlaybookIndex");
    let learned_index = LearnedPlaybookIndex::build(learned);

    let urls: Vec<String> = (0..128usize)
        .map(|i| {
            if i % 4 == 0 {
                format!("https://unmatched{i}.invalid/page/{i}")
            } else {
                format!("https://site{}.example.org/posts/{}", i % 64, 5000 + i)
            }
        })
        .collect();

    const LOOKUPS: usize = 50_000;

    // Baseline: PlaybookIndex::match_url (full Url::parse on every call)
    let t0 = Instant::now();
    let mut hits_base = 0usize;
    for i in 0..LOOKUPS {
        if pb_index.match_url(black_box(&urls[i & 127])).is_some() {
            hits_base += 1;
        }
    }
    let base_ns = t0.elapsed().as_secs_f64() * 1e9 / LOOKUPS as f64;

    // Optimized: match_playbook_url_fast (zero-alloc ASCII host slice -> PlaybookIndex::match_host)
    let t1 = Instant::now();
    let mut hits_fast = 0usize;
    for i in 0..LOOKUPS {
        if match_playbook_url_fast(&pb_index, black_box(&urls[i & 127])).is_some() {
            hits_fast += 1;
        }
    }
    let fast_ns = t1.elapsed().as_secs_f64() * 1e9 / LOOKUPS as f64;
    assert_eq!(hits_base, hits_fast);

    // Optimized Rung 0 LearnedPlaybookIndex::match_url + resolve_url (50,000 lookups)
    let t2 = Instant::now();
    let mut hits_learned_match = 0usize;
    for i in 0..LOOKUPS {
        if learned_index.match_url(black_box(&urls[i & 127])).is_some() {
            hits_learned_match += 1;
        }
    }
    let learned_match_ns = t2.elapsed().as_secs_f64() * 1e9 / LOOKUPS as f64;

    let t3 = Instant::now();
    let mut hits_learned_resolve = 0usize;
    for i in 0..LOOKUPS {
        if let Some((_, resolved)) = learned_index.resolve_url(black_box(&urls[i & 127])) {
            black_box(resolved);
            hits_learned_resolve += 1;
        }
    }
    let learned_resolve_ns = t3.elapsed().as_secs_f64() * 1e9 / LOOKUPS as f64;
    assert_eq!(hits_learned_match, hits_base);
    assert_eq!(hits_learned_resolve, hits_base);

    eprintln!(
        "[L5-10 BENCH 50K] PlaybookIndex::match_url(baseline): {base_ns:.1} ns/op | \
         match_playbook_url_fast: {fast_ns:.1} ns/op ({:.2}x) | \
         LearnedPlaybookIndex::match_url: {learned_match_ns:.1} ns/op | \
         LearnedPlaybookIndex::resolve_url: {learned_resolve_ns:.1} ns/op",
        base_ns / fast_ns.max(0.1)
    );
}
