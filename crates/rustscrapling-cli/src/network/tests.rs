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
