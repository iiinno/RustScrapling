use super::*;

#[test]
fn json_is_never_sliced_mid_record() {
    let mut doc = json!({"schema_version":1,"content":{"text":"漢字とemoji🦀","markdown":"あいう", "html":"<p>こんにちは</p>"},"truncated":false});
    let originals = vec![
        "漢字とemoji🦀".into(),
        "あいう".into(),
        "<p>こんにちは</p>".into(),
    ];
    shrink_contents(&mut doc, &originals, 2);
    let s = format_document(&doc, OutputFormat::Json).unwrap();
    assert!(serde_json::from_str::<Value>(&s).is_ok());
    assert_eq!(doc["content"]["text"], "漢字");
    assert_eq!(doc["truncated"], true);
}

#[test]
fn timeout_error_json_includes_deadline_name() {
    let nav_err = FetchError::new(
        FetchErrorKind::Timeout,
        "CDP navigation timed out: Page.navigate",
        "Increase --timeout",
    )
    .with_deadline(rustscrapling_fetch::DEADLINE_NAVIGATION.to_owned());
    let nav_json: Value = serde_json::from_str(&fetch_error(nav_err)).unwrap();
    assert_eq!(nav_json["error"]["kind"], "stage_timeout");
    assert_eq!(nav_json["error"]["deadline"], "navigation");

    let http_err = FetchError::new(
        FetchErrorKind::Timeout,
        "HTTP tier timed out",
        "Increase --timeout",
    )
    .with_deadline(rustscrapling_fetch::DEADLINE_TIER_HTTP.to_owned());
    let http_json: Value = serde_json::from_str(&fetch_error(http_err)).unwrap();
    assert_eq!(http_json["error"]["deadline"], "tier_http");

    let non_timeout = FetchError::new(
        FetchErrorKind::Transport,
        "connection refused",
        "check host",
    );
    let non_timeout_json: Value = serde_json::from_str(&fetch_error(non_timeout)).unwrap();
    assert!(non_timeout_json["error"].get("deadline").is_none());

    let overall_json: Value = serde_json::from_str(&failure(
        FetchErrorKind::Timeout.as_str(),
        "overall expired",
        "Increase --timeout",
        None,
        None,
        &[],
        Some(rustscrapling_fetch::DEADLINE_OVERALL),
    ))
    .unwrap();
    assert_eq!(overall_json["error"]["deadline"], "overall");
}

#[test]
fn transport_options_scales_read_timeout_with_flag() {
    let args = RequestOptions {
        format: OutputFormat::Json,
        out: None,
        max_chars: None,
        query: None,
        impersonate: None,
        proxy: None,
        retries: 2,
        timeout: 120,
        http3: false,
        no_redirects: false,
        direct: true,
        ca_bundle: None,
        data: None,
        chrome_path: None,
        chrome_no_sandbox: false,
        timezone: None,
        locale: None,
        accept_language: None,
        geoip_db: None,
        persona: None,
        llms_txt: false,
        archive_fallback: false,
        warmup: false,
        mirror: false,
        no_mirror: false,
        mirror_config: None,
        vault_profile: None,
        vault_path: None,
        no_distill: false,
        distill_dir: None,
        no_adapter: false,
        adapter_dir: None,
        use_brain: false,
        brain_dir: None,
        brain_ttl: None,
        obscura_path: None,
        cdp_url: None,
        init_script: None,
        network_idle: false,
        wait: None,
        wait_selector: None,
        unfold: false,
        limitbreak: crate::limitbreak::LimitBreakArgs {
            limitbreak: false,
            profile: None,
        },
        output_controls: crate::output_controls::OutputControlArgs::default(),
    };
    let opts = transport_options(&args);
    assert_eq!(opts.timeout, Duration::from_secs(120));
    assert_eq!(opts.read_timeout, Duration::from_secs(120));
}

#[test]
fn fingerprint_cli_overrides_disable_daemon_and_take_precedence() {
    use clap::Parser;

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        opts: RequestOptions,
    }

    let parsed = Wrapper::parse_from([
        "test",
        "--proxy",
        "http://78.46.0.1:8080",
        "--timezone",
        "Asia/Tokyo",
        "--locale",
        "ja-JP",
    ]);
    assert!(!daemon_compatible(&parsed.opts));
    let fp = resolve_fingerprint(&parsed.opts);
    assert_eq!(fp.timezone, "Asia/Tokyo");
    assert_eq!(fp.locale, "ja-JP");
    assert_eq!(fp.accept_language, "ja-JP,ja;q=0.9,en-US;q=0.8,en;q=0.7");
    assert_eq!(fp.egress_country.as_deref(), Some("DE"));

    let tz_only = Wrapper::parse_from(["test", "--timezone", "UTC"]);
    assert!(!daemon_compatible(&tz_only.opts));
}

#[test]
fn browser_lane_fingerprint_omits_unrequested_os_default_overrides() {
    use clap::Parser;

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        opts: RequestOptions,
    }

    let plain = Wrapper::parse_from(["test"]);
    let plain_fp = resolve_fingerprint(&plain.opts);
    assert!(browser_lane_fingerprint(&plain.opts, &plain_fp).is_none());

    let direct = Wrapper::parse_from(["test", "--direct"]);
    let direct_fp = resolve_fingerprint(&direct.opts);
    assert!(browser_lane_fingerprint(&direct.opts, &direct_fp).is_none());

    for argv in [
        &["test", "--proxy", "http://78.46.0.1:8080"][..],
        &["test", "--timezone", "Asia/Tokyo"][..],
        &["test", "--locale", "ja-JP"][..],
        &["test", "--accept-language", "ja-JP,ja;q=0.9"][..],
        &["test", "--geoip-db", "/tmp/geoip.csv"][..],
    ] {
        let parsed = Wrapper::parse_from(argv);
        let fp = resolve_fingerprint(&parsed.opts);
        assert!(
            browser_lane_fingerprint(&parsed.opts, &fp).is_some(),
            "expected override for {argv:?}"
        );
    }
}

#[test]
fn paragraphs_are_trimmed_to_the_same_budget_as_content() {
    let paragraphs: Vec<Value> = (0..1000)
        .map(|i| json!({"text": format!("line {i}"), "score": 0.0}))
        .collect();
    let mut doc = json!({"schema_version":1,"paragraphs":paragraphs,"content":{"text":"a","markdown":"a","html":"a"},"truncated":false});
    let originals = vec!["a".into(), "a".into(), "a".into()];
    shrink_contents(&mut doc, &originals, 200);
    let kept = doc["paragraphs"].as_array().unwrap();
    assert!(!kept.is_empty() && kept.len() < 1000, "kept {}", kept.len());
    assert_eq!(kept[0]["text"], "line 0");
    let serialized: usize = kept.iter().map(|p| p.to_string().chars().count() + 1).sum();
    assert!(serialized <= 200, "{serialized}");
    assert_eq!(doc["truncated"], true);
}

#[test]
fn headings_are_trimmed_to_the_same_budget_as_content() {
    // Regression for #222: news/portal pages with dozens of long headlines must
    // not let `headings` starve `content` under `--max-chars`.
    let headings: Vec<Value> = (0..100)
        .map(|i| {
            json!(format!(
                "Headline number {i}: breaking systems engineering story"
            ))
        })
        .collect();
    let mut doc = json!({
        "schema_version": 1,
        "headings": headings,
        "paragraphs": [],
        "content": {"text": "body text", "markdown": "body text", "html": "<p>body text</p>"},
        "truncated": false
    });
    let originals = vec![
        "body text".into(),
        "body text".into(),
        "<p>body text</p>".into(),
    ];
    shrink_contents(&mut doc, &originals, 250);
    let kept = doc["headings"].as_array().unwrap();
    assert!(!kept.is_empty() && kept.len() < 100, "kept {}", kept.len());
    assert!(kept[0].as_str().unwrap().starts_with("Headline number 0"));
    let serialized: usize = kept.iter().map(|h| h.to_string().chars().count() + 1).sum();
    assert!(serialized <= 250, "{serialized}");
    assert_eq!(doc["truncated"], true);
}

#[test]
fn md_pdf_errors_use_typed_kinds_matching_get() {
    // Regression for #223: `md` must map `PdfError` variants to the same typed
    // CLI error kinds as `get` instead of collapsing them to `unsupported_content`.
    let cases = [
        (PdfError::Encrypted, "pdf_encrypted"),
        (PdfError::ImageOnly { page_count: 3 }, "pdf_image_only"),
        (
            PdfError::TooLarge {
                size: 40_000_000,
                max_bytes: 33_554_432,
            },
            "output_too_large",
        ),
        (PdfError::Invalid("truncated".into()), "unsupported_content"),
    ];
    for (err, expected_kind) in cases {
        let json: Value = serde_json::from_str(&pdf_cli_error(err)).unwrap();
        assert_eq!(json["error"]["kind"], expected_kind);
    }
}

#[test]
fn auto_cli_http_tier_budget_adapts_for_unproxied_and_proxied_egress() {
    // Unproxied default 30s -> 15s HTTP (up from 10s), 15s left for browser.
    assert_eq!(
        auto_cli_http_tier_budget(Duration::from_secs(30), false),
        Duration::from_secs(15)
    );
    // Proxied default 30s -> 18s HTTP, 12s left for browser.
    assert_eq!(
        auto_cli_http_tier_budget(Duration::from_secs(30), true),
        Duration::from_secs(18)
    );
    // High timeouts remain capped so browser fallback retains headroom.
    assert_eq!(
        auto_cli_http_tier_budget(Duration::from_secs(120), false),
        Duration::from_secs(15)
    );
    assert_eq!(
        auto_cli_http_tier_budget(Duration::from_secs(120), true),
        Duration::from_secs(20)
    );
    // Short timeouts scale proportionally and stay bounded.
    assert_eq!(
        auto_cli_http_tier_budget(Duration::from_secs(3), false),
        Duration::from_millis(1500)
    );
}

#[test]
fn timeout_error_hint_is_proxy_aware_and_preserves_timeout_guidance() {
    let err = FetchError::new(
        FetchErrorKind::Timeout,
        "HTTP tier timed out after 18000ms",
        "increase --timeout",
    )
    .with_deadline(rustscrapling_fetch::DEADLINE_TIER_HTTP);

    let proxied: Value =
        serde_json::from_str(&fetch_error_with_proxy_context(err.clone(), true)).unwrap();
    let proxied_hint = proxied["error"]["hint"].as_str().unwrap();
    assert!(
        proxied_hint.contains("Increase --timeout"),
        "{proxied_hint}"
    );
    assert!(proxied_hint.contains("proxy"), "{proxied_hint}");
    assert!(proxied_hint.contains("--direct"), "{proxied_hint}");

    let direct: Value = serde_json::from_str(&fetch_error_with_proxy_context(err, false)).unwrap();
    assert_eq!(direct["error"]["hint"], "increase --timeout");
}

#[test]
fn auto_escalation_accepts_clean_http_responses_without_browser() {
    let html_headers = vec![(
        "content-type".to_string(),
        "text/html; charset=utf-8".to_string(),
    )];

    // 1. Rich HTML article (>1200 visible chars): fast-path accept without DOM extraction.
    let long_prose =
        "RustScrapling delivers deterministic high-speed content extraction. ".repeat(30);
    let rich_html = format!(
        "<!doctype html><html><head><title>Article</title></head><body><main><h1>Report</h1><p>{long_prose}</p><script src=\"/analytics.js\"></script></main></body></html>"
    );
    assert_eq!(
        classify_auto_http_response(
            200,
            &html_headers,
            rich_html.as_bytes(),
            "https://example.com/article"
        ),
        AutoHttpEscalation::StayHttp
    );

    // 2. Clean normal HTML with prose above threshold (even with a script tag).
    let medium_html = "<!doctype html><html><body><article><h1>Guide</h1><p>This guide explains how RustScrapling fetches static documentation pages over HTTP without needing a browser launch, keeping warm latency well below one second across standard web pages, API documentation, and technical articles.</p></article><script src=\"/app.js\"></script></body></html>";
    assert_eq!(
        classify_auto_http_response(
            200,
            &html_headers,
            medium_html.as_bytes(),
            "https://example.com/guide"
        ),
        AutoHttpEscalation::StayHttp
    );

    // 3. Short static HTML without executable scripts stays on HTTP.
    let short_static = "<!doctype html><html><body><p>Hello static world.</p></body></html>";
    assert_eq!(
        classify_auto_http_response(
            200,
            &html_headers,
            short_static.as_bytes(),
            "https://example.com/hi"
        ),
        AutoHttpEscalation::StayHttp
    );

    // 4. Non-HTML JSON / Markdown responses always stay on HTTP.
    let json_headers = vec![("content-type".to_string(), "application/json".to_string())];
    assert_eq!(
        classify_auto_http_response(
            200,
            &json_headers,
            br#"{"ok":true}"#,
            "https://api.example.com/v1"
        ),
        AutoHttpEscalation::StayHttp
    );

    // 5. Definitive non-block 404 returns immediately on HTTP.
    assert_eq!(
        classify_auto_http_response(
            404,
            &html_headers,
            b"<html><body><h1>Not Found</h1></body></html>",
            "https://example.com/missing"
        ),
        AutoHttpEscalation::StayHttp
    );
}

#[test]
fn auto_escalation_triggers_browser_for_bot_walls_js_shells_and_empty_bodies() {
    let html_headers = vec![(
        "content-type".to_string(),
        "text/html; charset=utf-8".to_string(),
    )];

    // 1. 403 Cloudflare bot-wall must escalate.
    let cf_block = "<!doctype html><html><head><title>Just a moment...</title></head><body><div id=\"cf-chl-widget\">Checking your browser before accessing the site.</div></body></html>";
    assert_eq!(
        classify_auto_http_response(
            403,
            &html_headers,
            cf_block.as_bytes(),
            "https://protected.example/"
        ),
        AutoHttpEscalation::EscalateBrowser(FetchErrorKind::Blocked.as_str())
    );

    // 2. 429 anti-bot challenge and 200 Cloudflare interstitial must escalate.
    let cf_429_headers = vec![
        (
            "content-type".to_string(),
            "text/html; charset=utf-8".to_string(),
        ),
        ("cf-mitigated".to_string(), "challenge".to_string()),
    ];
    assert_eq!(
        classify_auto_http_response(
            429,
            &cf_429_headers,
            b"<html><head><title>Just a moment...</title></head><body><div id=\"cf-chl-widget\">Checking your browser</div></body></html>",
            "https://protected.example/"
        ),
        AutoHttpEscalation::EscalateBrowser(FetchErrorKind::Blocked.as_str())
    );
    assert!(matches!(
        classify_auto_http_response(
            200,
            &html_headers,
            b"<html><head><title>Just a moment...</title></head><body><div id=\"cf-chl-widget\">Enable JavaScript and cookies to continue</div><script src=\"/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1\"></script></body></html>",
            "https://protected.example/"
        ),
        AutoHttpEscalation::EscalateBrowser(_)
    ));

    // 3. 200 empty body must escalate.
    assert_eq!(
        classify_auto_http_response(200, &html_headers, b"", "https://empty.example/"),
        AutoHttpEscalation::EscalateBrowser(FetchErrorKind::Empty.as_str())
    );

    // 4. 200 SPA JS-shell (empty root or thin chrome + executable script) must escalate.
    let js_shell = "<!doctype html><html><head><title>App</title></head><body><div id=\"root\"></div><script type=\"module\" src=\"/assets/index.js\"></script></body></html>";
    assert_eq!(
        classify_auto_http_response(
            200,
            &html_headers,
            js_shell.as_bytes(),
            "https://spa.example/"
        ),
        AutoHttpEscalation::EscalateBrowser(FetchErrorKind::NeedsRendering.as_str())
    );
    let thin_chrome_shell = "<!doctype html><html><head><title>App</title></head><body><nav>Home Docs Pricing</nav><main><p>Loading...</p></main><script src=\"/app.js\"></script></body></html>";
    assert_eq!(
        classify_auto_http_response(
            200,
            &html_headers,
            thin_chrome_shell.as_bytes(),
            "https://spa.example/dashboard"
        ),
        AutoHttpEscalation::EscalateBrowser("js_shell")
    );

    // 5. 200 meta-refresh client redirect must not be prematurely accepted as final HTML.
    let meta_refresh = "<!doctype html><html><head><meta http-equiv=\"refresh\" content=\"0;url=https://example.com/real\"></head><body>Redirecting...</body></html>";
    assert_eq!(
        classify_auto_http_response(
            200,
            &html_headers,
            meta_refresh.as_bytes(),
            "https://example.com/go"
        ),
        AutoHttpEscalation::EscalateBrowser("client_redirect")
    );
}

#[test]
fn auto_fast_path_eligibility_respects_tier_and_browser_flags() {
    use clap::Parser;

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        opts: RequestOptions,
    }

    let plain = Wrapper::parse_from(["test"]).opts;
    assert!(auto_http_fast_path_eligible(
        FetchTier::Auto,
        &plain,
        false,
        false,
        false,
        false,
        false,
        None,
        "https://example.com/"
    ));
    assert!(!auto_http_fast_path_eligible(
        FetchTier::Browser,
        &plain,
        false,
        false,
        false,
        false,
        false,
        None,
        "https://example.com/"
    ));
    assert!(!auto_http_fast_path_eligible(
        FetchTier::Http,
        &plain,
        false,
        false,
        false,
        false,
        false,
        None,
        "https://example.com/"
    ));

    for argv in [
        &["test", "--unfold"][..],
        &["test", "--network-idle"][..],
        &["test", "--wait", "500"][..],
        &["test", "--wait-selector", "main"][..],
        &["test", "--cdp-url", "http://127.0.0.1:9222"][..],
        &["test", "--warmup"][..],
        &["test", "--archive-fallback"][..],
    ] {
        let parsed = Wrapper::parse_from(argv).opts;
        assert!(
            !auto_http_fast_path_eligible(
                FetchTier::Auto,
                &parsed,
                false,
                false,
                false,
                false,
                false,
                None,
                "https://example.com/"
            ),
            "expected fast path disabled for {argv:?}"
        );
    }
}

#[test]
fn auto_genuine_404_remains_terminal_on_http_tier() {
    let html_headers = vec![(
        "content-type".to_string(),
        "text/html; charset=utf-8".to_string(),
    )];

    // 1. Plain 404 page with no bot-wall markers stays terminal on HTTP.
    assert_eq!(
        classify_auto_http_response(
            404,
            &html_headers,
            b"<!doctype html><html><head><title>404 Not Found</title></head><body><h1>Page Not Found</h1><p>The requested page does not exist.</p></body></html>",
            "https://example.com/missing-page"
        ),
        AutoHttpEscalation::StayHttp
    );

    // 2. Genuine 404 behind Cloudflare CDN (cf-ray alone, normal 404 body) stays on HTTP.
    let cf_plain_404 = vec![
        (
            "content-type".to_string(),
            "text/html; charset=utf-8".to_string(),
        ),
        ("cf-ray".to_string(), "8e1234567890abcd-NRT".to_string()),
        ("server".to_string(), "cloudflare".to_string()),
    ];
    assert_eq!(
        classify_auto_http_response(
            404,
            &cf_plain_404,
            b"<!doctype html><html><body><h1>404 Not Found</h1><p>No such article.</p></body></html>",
            "https://blog.example.com/no-such-post"
        ),
        AutoHttpEscalation::StayHttp
    );

    // 3. Genuine 404 behind Vercel CDN (x-vercel-id alone, normal Next.js 404 body) stays on HTTP.
    let vercel_plain_404 = vec![
        (
            "content-type".to_string(),
            "text/html; charset=utf-8".to_string(),
        ),
        ("x-vercel-id".to_string(), "hnd1::abcde-12345".to_string()),
        ("server".to_string(), "Vercel".to_string()),
    ];
    assert_eq!(
        classify_auto_http_response(
            404,
            &vercel_plain_404,
            b"<!doctype html><html><head><title>404: This page could not be found</title></head><body><h1>404</h1><p>This page could not be found.</p><script src=\"/_next/static/app.js\"></script></body></html>",
            "https://react.dev/does-not-exist"
        ),
        AutoHttpEscalation::StayHttp
    );

    // 4. Empty 404 on a non-root missing subpath behind a CDN stays on HTTP.
    assert_eq!(
        classify_auto_http_response(
            404,
            &vercel_plain_404,
            b"",
            "https://react.dev/missing-asset.json"
        ),
        AutoHttpEscalation::StayHttp
    );
}

#[test]
fn auto_soft_404_with_bot_wall_markers_escalates_to_browser() {
    let html_headers = vec![(
        "content-type".to_string(),
        "text/html; charset=utf-8".to_string(),
    )];

    // 1. 404 with x-vercel-mitigated header (react.dev / Vercel WAF soft-404).
    let vercel_mitigated = vec![
        (
            "content-type".to_string(),
            "text/html; charset=utf-8".to_string(),
        ),
        ("x-vercel-mitigated".to_string(), "challenge".to_string()),
    ];
    assert_eq!(
        classify_auto_http_response(
            404,
            &vercel_mitigated,
            b"<html><body>Not Found</body></html>",
            "https://react.dev/"
        ),
        AutoHttpEscalation::EscalateBrowser("soft_404_bot_wall")
    );

    // 2. 404 with cf-mitigated header.
    let cf_mitigated = vec![
        (
            "content-type".to_string(),
            "text/html; charset=utf-8".to_string(),
        ),
        ("cf-mitigated".to_string(), "challenge".to_string()),
    ];
    assert_eq!(
        classify_auto_http_response(
            404,
            &cf_mitigated,
            b"<html><body>Blocked</body></html>",
            "https://protected.example/"
        ),
        AutoHttpEscalation::EscalateBrowser("soft_404_bot_wall")
    );

    // 3. 404 with cf-ray + challenge/JS-check body.
    let cf_ray_headers = vec![
        (
            "content-type".to_string(),
            "text/html; charset=utf-8".to_string(),
        ),
        ("cf-ray".to_string(), "8e9876543210fedc-NRT".to_string()),
    ];
    assert_eq!(
        classify_auto_http_response(
            404,
            &cf_ray_headers,
            b"<!doctype html><html><head><title>Just a moment...</title></head><body><p>Checking your browser before accessing.</p></body></html>",
            "https://protected.example/docs"
        ),
        AutoHttpEscalation::EscalateBrowser("soft_404_bot_wall")
    );

    // 4. 404 with DataDome header.
    let dd_headers = vec![
        (
            "content-type".to_string(),
            "text/html; charset=utf-8".to_string(),
        ),
        ("x-datadome".to_string(), "protected".to_string()),
    ];
    assert_eq!(
        classify_auto_http_response(
            404,
            &dd_headers,
            b"<html><body>Not Found</body></html>",
            "https://shop.example/product"
        ),
        AutoHttpEscalation::EscalateBrowser("soft_404_bot_wall")
    );

    // 5. 404 with PerimeterX header (x-px-*).
    let px_headers = vec![
        (
            "content-type".to_string(),
            "text/html; charset=utf-8".to_string(),
        ),
        ("x-px-block".to_string(), "1".to_string()),
    ];
    assert_eq!(
        classify_auto_http_response(
            404,
            &px_headers,
            b"<html><body>Not Found</body></html>",
            "https://retail.example/item"
        ),
        AutoHttpEscalation::EscalateBrowser("soft_404_bot_wall")
    );

    // 6. 404 with standalone JS interstitial / bot verification body (no WAF headers).
    assert_eq!(
        classify_auto_http_response(
            404,
            &html_headers,
            b"<!doctype html><html><head><title>Vercel Security Checkpoint</title></head><body><p>We're verifying your browser...</p></body></html>",
            "https://react.dev/"
        ),
        AutoHttpEscalation::EscalateBrowser("soft_404_bot_wall")
    );

    // 7. Root-path CDN soft-404 with empty body or JS-only interstitial (no "404"/"not found").
    let vercel_root = vec![
        (
            "content-type".to_string(),
            "text/html; charset=utf-8".to_string(),
        ),
        ("x-vercel-id".to_string(), "hnd1::abcde-12345".to_string()),
    ];
    assert_eq!(
        classify_auto_http_response(404, &vercel_root, b"", "https://react.dev/"),
        AutoHttpEscalation::EscalateBrowser("soft_404_bot_wall")
    );
    assert_eq!(
        classify_auto_http_response(
            404,
            &vercel_root,
            b"<!doctype html><html><body><script>window.__challenge=1;</script></body></html>",
            "https://react.dev/"
        ),
        AutoHttpEscalation::EscalateBrowser("soft_404_bot_wall")
    );
}

#[test]
#[ignore]
fn network_brain_ledger_bench() {
    use std::time::Instant;

    // --- (a) brain.rs ---
    let (brain_lookups_ms, brain_search_ms, brain_updates_ms, brain_persist_ms) =
        crate::brain::bench_brain_workload();

    // --- (b) ledger.rs ---
    let (ledger_append_ms, ledger_query_ms, ledger_diff_ms) =
        crate::ledger::bench_ledger_workload();

    // --- (c) network/ classification on 300KB HTML bodies ---
    let style_pad = "/* css rule */ .box { margin: 0; padding: 4px; color: #222; }\n".repeat(450);
    let script_pad = "var _chunk = 'abcdefghijklmnopqrstuvwxyz0123456789';\n".repeat(500);
    let article_para = "<p>RustScrapling delivers deterministic high-throughput web acquisition and structured Markdown extraction for local AI agents.</p>\n";

    let mut clean_300kb = String::with_capacity(320_000);
    clean_300kb
        .push_str("<!DOCTYPE html><html lang=\"en\"><head><title>Large Article</title><style>");
    clean_300kb.push_str(&style_pad);
    clean_300kb.push_str("</style><script type=\"application/ld+json\">{\"@type\":\"Article\"}</script></head><body><main>");
    while clean_300kb.len() < 305_000 {
        clean_300kb.push_str(article_para);
    }
    clean_300kb.push_str("</main></body></html>");

    let mut js_shell_300kb = String::with_capacity(320_000);
    js_shell_300kb.push_str("<!DOCTYPE html><html><head><title>SPA App</title><style>");
    js_shell_300kb.push_str(&style_pad);
    js_shell_300kb.push_str("</style></head><body><div id=\"root\">Loading...</div><script>");
    while js_shell_300kb.len() < 305_000 {
        js_shell_300kb.push_str(&script_pad);
    }
    js_shell_300kb.push_str("</script></body></html>");

    let mut genuine_404_300kb = String::with_capacity(320_000);
    genuine_404_300kb.push_str("<!DOCTYPE html><html><head><title>404 Not Found</title><style>");
    genuine_404_300kb.push_str(&style_pad);
    genuine_404_300kb.push_str("</style></head><body><h1>404 Page Not Found</h1><p>The page you requested could not be found.</p>");
    while genuine_404_300kb.len() < 305_000 {
        genuine_404_300kb.push_str("<!-- padding block for realistic 300KB document size -->\n");
    }
    genuine_404_300kb.push_str("</body></html>");

    let mut soft_404_300kb = String::with_capacity(320_000);
    soft_404_300kb.push_str("<!DOCTYPE html><html><head><title>Just a moment...</title></head><body><div id=\"cf-chl-widget\">Checking your browser before accessing...</div>");
    while soft_404_300kb.len() < 305_000 {
        soft_404_300kb.push_str("<!-- padding block for realistic 300KB document size -->\n");
    }
    soft_404_300kb.push_str("</body></html>");

    let html_headers = vec![(
        "Content-Type".to_string(),
        "text/html; charset=utf-8".to_string(),
    )];
    let cf_headers = vec![
        (
            "Content-Type".to_string(),
            "text/html; charset=utf-8".to_string(),
        ),
        ("CF-Ray".to_string(), "8ab123456789-NRT".to_string()),
        ("Server".to_string(), "cloudflare".to_string()),
    ];

    let t_net_clean = Instant::now();
    for _ in 0..500 {
        let res = classify_auto_http_response(
            200,
            &html_headers,
            clean_300kb.as_bytes(),
            "https://example.com/article",
        );
        assert_eq!(res, AutoHttpEscalation::StayHttp);
    }
    let net_clean_ms = t_net_clean.elapsed().as_secs_f64() * 1000.0;

    let t_net_404 = Instant::now();
    for _ in 0..500 {
        let res = classify_auto_http_response(
            404,
            &cf_headers,
            genuine_404_300kb.as_bytes(),
            "https://example.com/missing",
        );
        assert_eq!(res, AutoHttpEscalation::StayHttp);
    }
    let net_404_ms = t_net_404.elapsed().as_secs_f64() * 1000.0;

    let t_net_soft404 = Instant::now();
    for _ in 0..500 {
        assert!(!super::execute::is_soft_404_bot_wall(
            &cf_headers,
            genuine_404_300kb.as_bytes(),
            "https://example.com/missing",
        ));
        assert!(super::execute::is_soft_404_bot_wall(
            &cf_headers,
            soft_404_300kb.as_bytes(),
            "https://example.com/",
        ));
    }
    let net_soft404_ms = t_net_soft404.elapsed().as_secs_f64() * 1000.0;

    let t_net_jsshell = Instant::now();
    for _ in 0..50 {
        let res = classify_auto_http_response(
            200,
            &html_headers,
            js_shell_300kb.as_bytes(),
            "https://spa.example.com/app",
        );
        assert_eq!(res, AutoHttpEscalation::EscalateBrowser("js_shell"));
    }
    let net_jsshell_ms = t_net_jsshell.elapsed().as_secs_f64() * 1000.0;

    println!("=== LB2-06 BENCHMARK ===");
    println!("brain_lookups_10k_ms:   {brain_lookups_ms:.3}");
    println!("brain_search_100_ms:    {brain_search_ms:.3}");
    println!("brain_updates_1k_ms:    {brain_updates_ms:.3}");
    println!("brain_persist_10x_ms:   {brain_persist_ms:.3}");
    println!("ledger_append_500_ms:   {ledger_append_ms:.3}");
    println!("ledger_query_ms:        {ledger_query_ms:.3}");
    println!("ledger_diff_200_ms:     {ledger_diff_ms:.3}");
    println!("net_clean_300kb_500_ms: {net_clean_ms:.3}");
    println!("net_404_300kb_500_ms:   {net_404_ms:.3}");
    println!("net_soft404_500_ms:     {net_soft404_ms:.3}");
    println!("net_jsshell_50_ms:      {net_jsshell_ms:.3}");
}

#[test]
fn network_bandit_planning_respects_tier_pins_and_graduation() {
    use crate::brain::domain_ledger::{
        BackendObservation, DomainLedger, FetchBackend, GraduationStage, OutcomeKind,
    };
    use clap::Parser;

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        opts: RequestOptions,
    }

    let plain = Wrapper::parse_from(["test"]);
    let pinned_chrome = Wrapper::parse_from(["test", "--chrome-path", "/usr/bin/chrome"]);
    let pinned_obscura = Wrapper::parse_from(["test", "--obscura-path", "/usr/bin/obscura"]);

    assert_eq!(
        available_backends_for_options(FetchTier::Http, &plain.opts),
        &[FetchBackend::Http]
    );
    assert_eq!(
        available_backends_for_options(FetchTier::Browser, &pinned_chrome.opts),
        &[FetchBackend::NativeChrome]
    );
    assert_eq!(
        available_backends_for_options(FetchTier::Browser, &pinned_obscura.opts),
        &[FetchBackend::Obscura]
    );

    let mut ledger = DomainLedger::default();
    let t0 = 1_700_000_000u64;
    let url = "https://target.example.com/page";

    // Cold start selects Http fast path with zero prior history.
    let cold = plan_backend_selection_with_ledger(&ledger, url, &plain.opts, FetchTier::Auto, t0);
    assert_eq!(cold.primary, FetchBackend::Http);

    // After Obscura baseline + faster NativeChrome successes, Auto promotes NativeChrome.
    for i in 0..4 {
        ledger.record_observation(
            url,
            BackendObservation {
                backend: FetchBackend::Obscura,
                outcome: OutcomeKind::EffectiveSuccess,
                latency_ms: 1_800,
                meaningful_chars: 4_000,
                timestamp_secs: t0 + i,
            },
        );
    }
    for i in 0..4 {
        ledger.record_observation(
            url,
            BackendObservation {
                backend: FetchBackend::NativeChrome,
                outcome: OutcomeKind::EffectiveSuccess,
                latency_ms: 420,
                meaningful_chars: 4_000,
                timestamp_secs: t0 + 10 + i,
            },
        );
    }
    let graduated =
        plan_backend_selection_with_ledger(&ledger, url, &plain.opts, FetchTier::Auto, t0 + 20);
    assert_eq!(graduated.primary, FetchBackend::NativeChrome);
    assert_eq!(
        graduated.graduation.stage,
        GraduationStage::GraduatedNative(FetchBackend::NativeChrome)
    );

    // Consecutive bot-wall regressions immediately demote to Obscura fallback.
    for i in 0..2 {
        ledger.record_observation(
            url,
            BackendObservation {
                backend: FetchBackend::NativeChrome,
                outcome: OutcomeKind::BotWallOrSoft404,
                latency_ms: 350,
                meaningful_chars: 0,
                timestamp_secs: t0 + 30 + i,
            },
        );
    }
    let demoted =
        plan_backend_selection_with_ledger(&ledger, url, &plain.opts, FetchTier::Auto, t0 + 50);
    assert_eq!(demoted.primary, FetchBackend::Obscura);
    assert!(demoted.graduation.demoted_to_obscura);
}
