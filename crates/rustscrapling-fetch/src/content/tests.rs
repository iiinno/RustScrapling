use super::*;

fn response(body: Vec<u8>, content_type: &str) -> HttpResponse {
    HttpResponse {
        status: 200,
        final_url: "https://example.test/article".into(),
        headers: vec![("Content-Type".into(), content_type.into())],
        body,
        http_version: "HTTP/1.1".into(),
        attempts: 1,
        http3_attempted: false,
        ip_family: None,
        ip_family_failed_over: false,
    }
}

#[test]
fn content_language_header_reaches_the_metadata() {
    let mut page = response(
        b"<html><body><p>Inhalt des Artikels</p></body></html>".to_vec(),
        "text/html; charset=utf-8",
    );
    page.headers
        .push(("Content-Language".into(), "de_de, en".into()));
    let parsed = ContentInput::from(&page).extract(None).unwrap();
    assert_eq!(
        parsed.extracted.unwrap().metadata.language.as_deref(),
        Some("de-DE")
    );
}

#[test]
fn utf8_bom_precedes_http_declaration() {
    let body = response(
        "\u{feff}研究🦀".as_bytes().to_vec(),
        "text/plain; charset=shift_jis",
    );
    assert_eq!(ContentInput::from(&body).decode_source().unwrap(), "研究🦀");
}

#[test]
fn commented_meta_is_not_a_charset_declaration() {
    let body = response(
        "<html><head><!-- <meta charset='shift_jis'> --></head><body><p>研究🦀</p></body></html>"
            .as_bytes()
            .to_vec(),
        "text/html",
    );
    let parsed = ContentInput::from(&body).extract(None).unwrap();
    assert_eq!(parsed.extracted.unwrap().markdown.trim(), "研究🦀");
}

#[test]
fn unsupported_html_charset_is_explicit_failure() {
    let body = response(
        b"<html><head><meta charset='x-unknown'></head><body>content</body></html>".to_vec(),
        "text/html",
    );
    let error = ContentInput::from(&body).decode_source().unwrap_err();
    assert_eq!(error.kind, FetchErrorKind::DecodeFailed);
    assert_eq!(error.status, Some(200));
}

#[test]
fn non_document_body_keeps_a_lenient_decode() {
    let body = response(
        b"%PDF-1.4\n%\x93\x8c\x8b\n1 0 obj\n".to_vec(),
        "application/pdf",
    );
    let input = ContentInput::from(&body);
    assert!(input.defect().is_none());
    assert!(input.decode_source().unwrap().starts_with("%PDF-1.4"));
}

#[test]
fn declared_windows_1252_is_used_for_a_non_document_body() {
    let body = response(
        b"name,city\nJos\xe9,M\xfcnchen\n".to_vec(),
        "text/csv; charset=windows-1252",
    );
    assert_eq!(
        ContentInput::from(&body).decode_source().unwrap(),
        "name,city\nJos\u{e9},M\u{fc}nchen\n"
    );
}

#[test]
fn json_ld_alone_is_empty_not_a_renderable_shell() {
    let body = response(b"<html><head><script type='application/ld+json'>{\"name\":\"metadata\"}</script></head><body></body></html>".to_vec(), "text/html");
    let result = ContentInput::from(&body).extract(None);
    assert_eq!(result.unwrap_err().kind, FetchErrorKind::Empty);
}

#[test]
fn title_only_page_is_empty() {
    let body = response(
        b"<!doctype html><html><head><title>Only metadata</title></head><body></body></html>"
            .to_vec(),
        "text/html",
    );
    assert_eq!(
        ContentInput::from(&body).defect().map(|error| error.kind),
        Some(FetchErrorKind::Empty)
    );
}

#[test]
fn omitted_head_close_still_counts_body_text() {
    let body = response(
        b"<html><head><title>Title</title><body><p>content</p></body></html>".to_vec(),
        "text/html",
    );
    assert!(ContentInput::from(&body).defect().is_none());
}

#[test]
fn short_visible_paragraph_is_usable() {
    let body = response(b"<html><body><p>OK</p></body></html>".to_vec(), "text/html");
    assert!(ContentInput::from(&body).defect().is_none());
}

#[test]
fn meta_refresh_parsing_respects_delay_and_url() {
    assert_eq!(
        parse_meta_refresh("0;url=/real-page").as_deref(),
        Some("/real-page")
    );
    assert_eq!(
        parse_meta_refresh("5; URL='https://example.test/next'").as_deref(),
        Some("https://example.test/next")
    );
    assert_eq!(parse_meta_refresh("6;url=/too-slow"), None);
    assert_eq!(parse_meta_refresh("0"), None);
    assert_eq!(parse_meta_refresh("0;url=#anchor"), None);
}

#[test]
fn noscript_meta_refresh_is_not_followed() {
    let headers = vec![("Content-Type".into(), "text/html; charset=utf-8".into())];
    let body = b"<html><head><noscript><meta http-equiv='refresh' content='0;url=/nojs'></noscript></head><body></body></html>";
    assert_eq!(
        detect_client_redirect(&headers, body, "https://example.test/"),
        None
    );
}

#[test]
fn zero_width_only_browser_dom_fails_as_empty() {
    let html = "<!doctype html><html><head><title>Blank</title></head><body>\
        <div> \t\n\u{200b}\u{200c}\u{200d}\u{feff}\u{2060}\u{180e}\u{3000} </div>\
        <script src=\"/app.js\"></script></body></html>";
    let headers = vec![("Content-Type".into(), "text/html; charset=utf-8".into())];
    let input = ContentInput::new(
        200,
        &headers,
        html.as_bytes(),
        FetchTier::Browser,
        "https://example.test/blank",
    );
    let err = input
        .defect()
        .expect("zero-width-only browser DOM must fail");
    assert_eq!(err.kind, FetchErrorKind::Empty);
    assert_eq!(err.kind.as_str(), "empty");
}

#[test]
fn client_side_error_screen_with_type_error_fails_as_render_failed() {
    let html = "<html><body><h1>Unhandled Runtime Error</h1>\
        <pre>TypeError: Cannot read properties of undefined (reading 'items')</pre>\
        </body></html>";
    let headers = vec![("Content-Type".into(), "text/html; charset=utf-8".into())];
    let input = ContentInput::new(
        200,
        &headers,
        html.as_bytes(),
        FetchTier::Browser,
        "https://example.test/crash",
    );
    let err = input.defect().expect("TypeError screen must fail");
    assert_eq!(err.kind, FetchErrorKind::RenderFailed);
    assert_eq!(err.kind.as_str(), "render_failed");
    assert!(
        err.message
            .contains("TypeError: Cannot read properties of undefined"),
        "unexpected error message: {}",
        err.message
    );
}

#[test]
fn trivial_js_redirect_handles_urls_and_rejects_complex_scripts() {
    assert_eq!(
        parse_trivial_js_redirect(r#"window.location = "https://example.test/real";"#).as_deref(),
        Some("https://example.test/real")
    );
    assert_eq!(
        parse_trivial_js_redirect("// jump\nlocation.replace('/next\\/page');").as_deref(),
        Some("/next/page")
    );
    assert_eq!(
        parse_trivial_js_redirect(r#"(function(){ location.href = "/iife"; })();"#).as_deref(),
        Some("/iife")
    );
    assert_eq!(
        parse_trivial_js_redirect(r#"if (navigator.webdriver) { location.href = "/bot"; }"#),
        None
    );
}

#[test]
fn cjk_scoring_weights_japanese_and_keeps_latin_threshold() {
    let jp = "本日のシステムメンテナンスは午前3時から午前5時まで実施されます。作業中は一部サービスをご利用いただけません。ご不便をおかけします。";
    assert!(effective_text_score(jp) >= useful_text_threshold(jp));
    assert_eq!(useful_text_threshold(jp), MIN_USEFUL_TEXT_CJK);

    let en_short = "This short English stub has fewer than two hundred characters.";
    assert_eq!(useful_text_threshold(en_short), MIN_USEFUL_TEXT_LATIN);
    assert!(effective_text_score(en_short) < useful_text_threshold(en_short));
}

#[test]
fn amazon_captcha_interstitials_are_blocked() {
    for html in [
        "<!doctype html><html><head><title>Amazon.com</title></head><body><h4>Enter the characters you see below</h4><p>Sorry, we just need to make sure you&#39;re not a robot.</p><form><label>Type the characters you see in this image:</label><input name='field-keywords'></form></body></html>",
        "<!doctype html><html><head><title>Amazon.co.jp</title></head><body><h4>下に表示されている文字を入力してください</h4><p>申し訳ありませんが、ロボットではないことを確認する必要があります。</p></body></html>",
        "<!doctype html><html><body><p>Click the button below to continue shopping</p></body></html>",
    ] {
        let body = response(html.as_bytes().to_vec(), "text/html; charset=utf-8");
        assert_eq!(
            ContentInput::from(&body).defect().map(|error| error.kind),
            Some(FetchErrorKind::Blocked),
            "expected blocked for: {html}"
        );
    }
}

#[test]
fn long_article_mentioning_captcha_phrase_is_not_blocked() {
    let filler = "This article analyzes e-commerce anti-bot measures in detail. ".repeat(50);
    let html = format!(
        "<!doctype html><html><body><article><p>Sites often show \"Enter the characters you see below\" on bot checks.</p><p>{filler}</p></article></body></html>"
    );
    let body = response(html.into_bytes(), "text/html; charset=utf-8");
    assert!(ContentInput::from(&body).defect().is_none());
}

#[test]
fn bodyless_success_statuses_are_not_rejected_as_empty() {
    for status in [204u16, 205, 304] {
        let mut resp = response(Vec::new(), "");
        resp.status = status;
        let input = ContentInput::from(&resp);
        assert!(
            input.defect().is_none(),
            "status {status} should not be flagged as a defect"
        );
        let decoded = input.extract(None).expect("extract should succeed");
        assert!(decoded.source.is_empty());
        assert!(decoded.extracted.is_none());
    }
}

#[test]
fn bodyless_methods_and_non_html_mutations_allow_empty_body() {
    for method in ["DELETE", "HEAD", "OPTIONS"] {
        let resp = response(Vec::new(), "text/html; charset=utf-8");
        let input = ContentInput::from(&resp).with_method(method);
        assert!(
            input.defect().is_none(),
            "{method} with empty body should not be rejected"
        );
        assert!(input.extract(None).is_ok());
    }
    for method in ["POST", "PUT", "PATCH"] {
        let resp = response(Vec::new(), "application/json");
        let input = ContentInput::from(&resp).with_method(method);
        assert!(
            input.defect().is_none(),
            "{method} non-HTML empty body should not be rejected"
        );
        assert!(input.extract(None).is_ok());
    }
}

#[test]
fn get_empty_and_delete_bot_check_still_fail() {
    let empty_get = response(Vec::new(), "text/html; charset=utf-8");
    assert_eq!(
        ContentInput::from(&empty_get)
            .with_method("GET")
            .defect()
            .map(|e| e.kind),
        Some(FetchErrorKind::Empty)
    );
    let captcha_delete = response(
        b"<html><body><h4>Enter the characters you see below</h4></body></html>".to_vec(),
        "text/html; charset=utf-8",
    );
    assert_eq!(
        ContentInput::from(&captcha_delete)
            .with_method("DELETE")
            .defect()
            .map(|e| e.kind),
        Some(FetchErrorKind::Blocked)
    );
}

#[test]
fn app_error_screens_are_detected_as_render_failed() {
    let headers = vec![("Content-Type".into(), "text/html; charset=utf-8".into())];
    for (body, expected_snippet) in [
        (
            "<html><body><p>ReferenceError: hydrateRoot is not defined</p></body></html>",
            "ReferenceError",
        ),
        (
            "<html><body><h2>Something went wrong</h2><p>Please try again.</p></body></html>",
            "Something went wrong",
        ),
        (
            "<html><body><h2>Application error: a client-side exception has occurred</h2></body></html>",
            "Application error",
        ),
        (
            "<html><body><h1>Unhandled Runtime Error</h1></body></html>",
            "Unhandled Runtime Error",
        ),
    ] {
        let input = ContentInput::new(
            200,
            &headers,
            body.as_bytes(),
            FetchTier::Browser,
            "https://example.test/err",
        );
        let err = input
            .defect()
            .unwrap_or_else(|| panic!("expected RenderFailed for {body}"));
        assert_eq!(err.kind, FetchErrorKind::RenderFailed);
        assert!(
            err.message.contains(expected_snippet),
            "expected {:?} in {:?}",
            expected_snippet,
            err.message
        );
    }
}

#[test]
fn long_article_mentioning_type_error_is_not_flagged_as_render_failed() {
    let prose = "In JavaScript, a TypeError occurs when an operation cannot be performed \
        because a value is not of the expected type. Developers also handle ReferenceError \
        and Something went wrong banners inside React error boundaries. "
        .repeat(12);
    let html =
        format!("<html><body><article><h1>JS Errors</h1><p>{prose}</p></article></body></html>");
    let headers = vec![("Content-Type".into(), "text/html; charset=utf-8".into())];
    let input = ContentInput::new(
        200,
        &headers,
        html.as_bytes(),
        FetchTier::Browser,
        "https://example.test/js-guide",
    );
    assert!(input.defect().is_none());
    assert!(input.warnings().is_empty());
}

#[test]
fn tagline_only_page_succeeds_with_thin_content_warning() {
    let body = response(
        b"<html><body><h1>Acme Corp</h1><p>Build fast, ship faster.</p></body></html>".to_vec(),
        "text/html; charset=utf-8",
    );
    let input = ContentInput::from(&body);
    assert!(input.defect().is_none());
    assert_eq!(input.warnings(), vec!["thin_content"]);
    let decoded = input.extract(None).unwrap();
    assert_eq!(decoded.warnings, vec!["thin_content"]);
}

#[test]
fn normal_article_has_no_warnings() {
    let prose = "RustScrapling parses and extracts structured web content cleanly. ".repeat(4);
    let html = format!("<html><body><article><h1>Guide</h1><p>{prose}</p></article></body></html>");
    let body = response(html.into_bytes(), "text/html; charset=utf-8");
    let input = ContentInput::from(&body);
    assert!(input.defect().is_none());
    assert!(input.warnings().is_empty());
    let decoded = input.extract(None).unwrap();
    assert!(decoded.warnings.is_empty());
}

#[test]
fn sanitize_error_body_excerpt_strips_script_style_and_comments() {
    let html = br#"<!doctype html><html><head>
        <title>404 Not Found</title>
        <style>.hero { color: red; }</style>
        <script type="text/javascript">WebFont.load({ google: { families: ["IBM Plex Sans"] } });</script>
        <!-- internal comment should be stripped -->
        <noscript>Enable JS</noscript>
        <svg viewBox="0 0 10 10"><path d="M0 0h10v10H0z"/></svg>
    </head><body><h1>Page Not Found</h1><p>Moved to https://example.org/new-doc</p></body></html>"#;
    let excerpt = sanitize_error_body_excerpt(html, 500).expect("expected excerpt");
    assert!(excerpt.contains("404 Not Found"), "{excerpt}");
    assert!(excerpt.contains("Page Not Found"), "{excerpt}");
    assert!(excerpt.contains("https://example.org/new-doc"), "{excerpt}");
    assert!(!excerpt.contains("WebFont.load"), "{excerpt}");
    assert!(!excerpt.contains("color: red"), "{excerpt}");
    assert!(!excerpt.contains("internal comment"), "{excerpt}");
    assert!(!excerpt.contains("Enable JS"), "{excerpt}");
}
