use super::*;

#[cfg(test)]
mod cdp_endpoint_tests {
    use super::check_cdp_endpoint;

    #[test]
    fn only_loopback_or_allowlisted_websocket_endpoints() {
        for ok in [
            "ws://127.0.0.1:9222/devtools/browser/x",
            "ws://localhost:9222/devtools/browser/x",
            "ws://[::1]:9222/devtools/browser/x",
            "wss://127.0.0.2:1/devtools/browser/x",
        ] {
            assert!(check_cdp_endpoint(ok, None).is_ok(), "{ok}");
        }
        for bad in [
            "ws://10.0.0.5:9222/devtools/browser/x",
            "ws://browser.example:9222/devtools/browser/x",
            "http://127.0.0.1:9222/json/version",
            "ws://user:pass@127.0.0.1:9222/devtools/browser/x",
            "ws://127.0.0.1:9222/devtools/browser/x\n",
            "file:///tmp/socket",
            "not a url",
        ] {
            assert!(check_cdp_endpoint(bad, None).is_err(), "{bad}");
        }
        let allow = Some("browser.example, 10.0.0.5");
        assert!(check_cdp_endpoint("wss://Browser.Example/devtools/browser/x", allow).is_ok());
        assert!(check_cdp_endpoint("ws://10.0.0.5:9222/devtools/browser/x", allow).is_ok());
        assert!(check_cdp_endpoint("ws://10.0.0.6:9222/devtools/browser/x", allow).is_err());
        assert!(check_cdp_endpoint("ws://evil.browser.example/x", allow).is_err());
    }
}

/// State files are credentials: reading and writing them keeps D-035's
/// protections. These two tests live with the crate API because the evidence
/// table pins them here; the format rules themselves are covered by
/// `crate::state::tests`.
#[cfg(test)]
mod state_file_tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rs-state-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn invalid(result: Result<BrowserState, BrowserError>) -> String {
        match result {
            Err(BrowserError::InvalidArgument(message)) => message,
            other => panic!("expected InvalidArgument, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn malicious_state_files_are_refused() {
        let dir = dir("read");
        let valid = dir.join("ok.json");
        std::fs::write(
            &valid,
            r#"{"version":1,"cookies":[{"name":"a","value":"b"}]}"#,
        )
        .unwrap();
        assert_eq!(read_state_file(&valid).await.unwrap().cookies.len(), 1);

        // Oversized (sparse file, no 4 MiB write needed).
        let big = dir.join("big.json");
        std::fs::File::create(&big)
            .unwrap()
            .set_len(MAX_STATE_BYTES as u64 + 1)
            .unwrap();
        assert!(invalid(read_state_file(&big).await).contains("4 MiB"));
        // Deep nesting is a JSON error, not a stack overflow.
        let deep = dir.join("deep.json");
        std::fs::write(
            &deep,
            format!(
                r#"{{"version":1,"cookies":{}{}}}"#,
                "[".repeat(100_000),
                "]".repeat(100_000)
            ),
        )
        .unwrap();
        assert_eq!(
            invalid(read_state_file(&deep).await),
            "invalid browser state JSON"
        );
        // Wrong schema, garbage and an unknown IndexedDB field.
        for (name, body, message) in [
            (
                "schema.json",
                r#"{"version":"x","cookies":{}}"#,
                "invalid browser state JSON",
            ),
            (
                "garbage.json",
                "\u{0}not json",
                "invalid browser state JSON",
            ),
            (
                "idb.json",
                r#"{"version":2,"cookies":[],"indexedDB":[]}"#,
                "invalid browser state JSON",
            ),
        ] {
            let path = dir.join(name);
            std::fs::write(&path, body).unwrap();
            assert_eq!(invalid(read_state_file(&path).await), message, "{name}");
        }
        // Directories and symlinks (even to a valid state) are refused.
        assert!(invalid(read_state_file(&dir).await).contains("regular file"));
        #[cfg(unix)]
        {
            let link = dir.join("link.json");
            std::os::unix::fs::symlink(&valid, &link).unwrap();
            assert!(invalid(read_state_file(&link).await).contains("regular file"));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn state_writes_are_private_and_never_overwrite_or_follow_links() {
        let dir = dir("write");
        let state = BrowserState {
            cookies: vec![json!({"name":"sid","value":"secret"})],
            origins: Vec::new(),
        };
        let path = dir.join("s.json");
        write_state_file(&path, &state).await.unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Existing file: refused, content unchanged.
        assert!(write_state_file(&path, &state).await.is_err());
        assert_eq!(read_state_file(&path).await.unwrap(), state);
        #[cfg(unix)]
        {
            // A dangling symlink pointing outside: refused, target not created.
            let target = dir.join("outside-target");
            let link = dir.join("link.json");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(write_state_file(&link, &state).await.is_err());
            assert!(!target.exists());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod core_tests {
    use super::*;
    use crate::network::{
        record_network, sanitized_request_headers, MAX_DOCUMENT_RECORDS,
        MAX_NETWORK_TOTAL_BODY_BYTES,
    };

    /// G-03's measurement had `window.outerWidth`/`outerHeight` at 1280x960
    /// while `screen` was the upstream 1920x1080. The launch window is the
    /// screen size, and every page resizes it to its own viewport.
    #[test]
    fn the_launch_window_matches_the_upstream_viewport() {
        assert_eq!(
            window_size_switch(),
            format!(
                "--window-size={},{}",
                UPSTREAM_VIEWPORT.0, UPSTREAM_VIEWPORT.1
            )
        );
        assert_eq!(window_size_switch(), "--window-size=1920,1080");
    }

    #[test]
    fn the_navigation_command_budget_follows_the_caller_and_beats_the_old_default() {
        // A synchronous `Page.navigate` (Obscura) must be allowed the whole
        // caller budget; the transport's former fixed 20 s cut it early.
        assert_eq!(
            navigation_command_budget(Duration::from_secs(30)),
            Duration::from_secs(35)
        );
        assert!(navigation_command_budget(Duration::from_secs(30)) > Duration::from_secs(20));
        // A short budget stays short: the caller's deadline, not a floor.
        assert_eq!(
            navigation_command_budget(Duration::from_secs(5)),
            Duration::from_secs(10)
        );
    }

    #[test]
    fn network_history_is_bounded_and_old_ids_are_not_reused() {
        let mut capture = NetworkCapture::default();
        let capacity = capture.max_records;
        assert_eq!(capacity, UPSTREAM_MAX_RECORDED_REQUESTS);
        for number in 0..(capacity + 30) {
            capture.observe(&CdpEvent {
                method: "Network.responseReceived".into(),
                session_id: Some("session-a".into()),
                params: json!({
                    "requestId":format!("id-{number}"),
                    "type":"XHR",
                    "response":{"url":format!("https://example.test/api/{number}"),
                        "status":200,"mimeType":"application/json","headers":{}}
                }),
            });
            capture.observe(&CdpEvent {
                method: "Network.loadingFinished".into(),
                session_id: Some("session-a".into()),
                params: json!({"requestId":format!("id-{number}"),"encodedDataLength":12}),
            });
        }
        assert_eq!(capture.records.len(), capacity);
        assert!(capture.documents.len() <= MAX_DOCUMENT_RECORDS);
        assert_eq!(capture.ready.len(), capacity);
        assert!(!capture.finished.contains("id-0"));
        assert_eq!(
            capture.records.front().unwrap().request_id.as_deref(),
            Some("id-30")
        );
        capture.store_body("id-0", "should never attach to a later request".into());
        assert!(capture.records.iter().all(|record| record.body.is_none()));
    }

    #[test]
    fn a_frame_that_changes_process_is_no_longer_in_flight() {
        let mut capture = NetworkCapture::default();
        let mut observe = |method: &str, params: Value| {
            capture.observe(&CdpEvent {
                method: method.into(),
                session_id: Some("session-a".into()),
                params,
            });
            let mut ids: Vec<_> = capture.in_flight.keys().cloned().collect();
            ids.sort();
            ids
        };
        observe(
            "Network.requestWillBeSent",
            json!({"requestId":"embed","type":"Document","frameId":"child"}),
        );
        observe(
            "Network.requestWillBeSent",
            json!({"requestId":"data","type":"Fetch","frameId":"main"}),
        );
        assert_eq!(
            observe(
                "Page.frameDetached",
                json!({"frameId":"other","reason":"swap"})
            ),
            ["data", "embed"]
        );
        assert_eq!(
            observe(
                "Page.frameDetached",
                json!({"frameId":"child","reason":"swap"})
            ),
            ["data"]
        );
    }

    #[test]
    fn aggregate_body_size_and_single_body_size_remain_bounded() {
        let mut capture = NetworkCapture::default();
        for number in 0..24 {
            let id = format!("id-{number}");
            capture.observe(&CdpEvent {
                method: "Network.responseReceived".into(),
                session_id: Some("session-a".into()),
                params: json!({"requestId":id.clone(),"type":"XHR","response":{
                    "url":"http://example.test/api","status":200,"mimeType":"text/plain"
                }}),
            });
            capture.store_body(&id, "a".repeat(MAX_NETWORK_BODY_BYTES));
        }
        let used: usize = capture
            .records
            .iter()
            .filter_map(|record| record.body.as_ref())
            .map(String::len)
            .sum();
        assert!(used <= MAX_NETWORK_TOTAL_BODY_BYTES);
        assert!(capture.records.iter().any(|record| record.body.is_none()));
        let id = capture.records.front().unwrap().request_id.clone().unwrap();
        capture.store_body(&id, "b".repeat(MAX_NETWORK_BODY_BYTES + 1));
        assert_eq!(
            capture
                .records
                .front()
                .unwrap()
                .body
                .as_ref()
                .unwrap()
                .len(),
            MAX_NETWORK_BODY_BYTES
        );
    }

    #[test]
    fn the_record_cap_follows_max_recorded_requests() {
        // A smaller cap keeps only the newest responses, like upstream's
        // `max_requests`; a zero cap never empties the ring into a loop.
        let mut capture = NetworkCapture {
            max_records: 2,
            ..NetworkCapture::default()
        };
        for number in 0..5 {
            capture.observe(&CdpEvent {
                method: "Network.responseReceived".into(),
                session_id: Some("session-a".into()),
                params: json!({"requestId":format!("id-{number}"),"type":"XHR",
                    "response":{"url":format!("https://example.test/{number}"),"status":200,"headers":{}}}),
            });
        }
        assert_eq!(capture.records.len(), 2);
        assert_eq!(
            capture.records.front().unwrap().request_id.as_deref(),
            Some("id-3")
        );
    }

    #[test]
    fn credential_values_in_json_and_urls_are_redacted() {
        let parsed = sanitized_api_body(
            r#"{"name":"safe","access_token":"abc","nested":{"password":"pass"},"note":"Bearer a-secret"}"#,
            Some("application/json"),
        ).unwrap();
        assert!(parsed.contains("safe"));
        assert!(!parsed.contains("abc"));
        assert!(!parsed.contains("\"pass\""));
        assert!(!parsed.contains("Bearer a-secret"));
        assert_eq!(
            redact_network_url("https://user:pw@example.test/api?q=secret#secret"),
            "https://example.test/api"
        );
        assert!(sanitized_api_body("Bearer secret", Some("text/plain")).is_none());
    }

    #[test]
    fn request_headers_keep_only_non_credential_names() {
        let headers = sanitized_request_headers(Some(&json!({
            "Accept": "application/json",
            "Authorization": "Bearer raw-secret",
            "Cookie": "sid=private-cookie",
            "X-Api-Key": "private-key",
            "Referer": "https://example.test/from?token=raw-secret#fragment",
            "Sec-Fetch-Mode": "cors",
            "User-Agent": "upstream-agent",
            "X-Custom": "value",
        })));
        assert_eq!(
            headers.get("Accept").map(String::as_str),
            Some("application/json")
        );
        assert_eq!(
            headers.get("Sec-Fetch-Mode").map(String::as_str),
            Some("cors")
        );
        assert_eq!(
            headers.get("User-Agent").map(String::as_str),
            Some("upstream-agent")
        );
        // A Referer can carry the same query string the URL redaction strips.
        assert_eq!(
            headers.get("Referer").map(String::as_str),
            Some("https://example.test/from")
        );
        for absent in ["Authorization", "Cookie", "X-Api-Key", "X-Custom"] {
            assert!(
                !headers.contains_key(absent),
                "{absent} must not be recorded"
            );
        }
        let serialized = serde_json::to_string(&headers).unwrap();
        assert!(!serialized.contains("raw-secret"));
        assert!(!serialized.contains("private-cookie"));
        assert!(!serialized.contains("private-key"));
        // A credential-looking value is replaced even under a safe name.
        let redacted = sanitized_request_headers(Some(&json!({"Accept":"Bearer hidden"})));
        assert_eq!(
            redacted.get("Accept").map(String::as_str),
            Some("[REDACTED]")
        );
    }

    #[test]
    fn request_bodies_are_redacted_and_limited_to_text() {
        let json_body = sanitized_request_body(
            r#"{"user":"safe","access_token":"raw-secret","note":"Bearer hidden"}"#,
            Some("application/json; charset=utf-8"),
        )
        .unwrap();
        assert!(json_body.contains("safe"));
        assert!(json_body.contains("[REDACTED]"));
        assert!(!json_body.contains("raw-secret"));
        assert!(!json_body.contains("Bearer hidden"));

        let form = sanitized_request_body(
            "user=safe&password=private&api_key=private-key&confirm=safe",
            Some("application/x-www-form-urlencoded"),
        )
        .unwrap();
        assert!(form.contains("user=safe"));
        assert!(form.contains("password=[REDACTED]"));
        assert!(form.contains("api_key=[REDACTED]"));
        assert!(form.contains("confirm=safe"));
        assert!(!form.contains("private"));

        assert_eq!(
            sanitized_request_body("hello", Some("text/plain")),
            Some("hello".into())
        );
        assert_eq!(
            sanitized_request_body("Bearer secret", Some("text/plain")),
            None
        );
        assert_eq!(
            sanitized_request_body(r#"{"a":1}"#, Some("image/png")),
            None
        );
        assert_eq!(sanitized_request_body(r#"{"a":1}"#, None), None);
        assert_eq!(
            sanitized_request_body(&"a".repeat(MAX_NETWORK_BODY_BYTES + 1), Some("text/plain")),
            None
        );
    }

    #[test]
    fn url_pattern_filtering_uses_the_raw_url_without_exposing_it() {
        let record = record_network(&CdpEvent {
            method: "Network.responseReceived".into(),
            session_id: Some("page-a".into()),
            params: json!({"requestId":"api-1","type":"XHR","response":{
                "url":"http://user:password@example.test/api/list?token=raw-secret#fragment",
                "status":200,"mimeType":"application/json"}}),
        });
        assert_eq!(record.url, "http://example.test/api/list");
        assert_eq!(
            record.filter_url(),
            "http://user:password@example.test/api/list?token=raw-secret#fragment"
        );
        assert!(!serde_json::to_string(&record)
            .unwrap()
            .contains("raw-secret"));
        assert!(!format!("{record:?}").contains("raw-secret"));
        // Anything that is not an absolute http(s) URL filters on the redacted
        // value, so a data: URL can never grow the record.
        let data = record_network(&CdpEvent {
            method: "Network.responseReceived".into(),
            session_id: Some("page-a".into()),
            params: json!({"requestId":"data-1","type":"Image","response":{
                "url":"data:image/png;base64,raw-secret","status":200}}),
        });
        assert_eq!(data.url, "data:[redacted]");
        assert_eq!(data.filter_url(), "data:[redacted]");
    }

    #[test]
    fn request_bodies_stay_inside_the_total_budget() {
        // Upstream `MAX_TOTAL_BODY_BYTES` bounds response bodies; request
        // bodies get their own copy of the same budget, and taking a body out
        // of the request ring must not charge it twice.
        let mut capture = NetworkCapture {
            max_records: 4,
            ..NetworkCapture::default()
        };
        for number in 0..6 {
            let id = format!("post-{number}");
            capture.observe(&CdpEvent {
                method: "Network.requestWillBeSent".into(),
                session_id: Some("page-a".into()),
                params: json!({"requestId":id,"type":"XHR","request":{
                    "method":"POST","url":"http://example.test/api",
                    "headers":{"Content-Type":"text/plain"},"postData":"body"}}),
            });
            capture.observe(&CdpEvent {
                method: "Network.responseReceived".into(),
                session_id: Some("page-a".into()),
                params: json!({"requestId":id,"type":"XHR","response":{
                    "url":"http://example.test/api","status":200,"mimeType":"text/plain"}}),
            });
        }
        // Every request keeps its ring entry; the response ring is capped at 4.
        assert_eq!(capture.requests.len(), 6);
        assert_eq!(capture.request_bytes, 0);
        assert_eq!(capture.recorded_request_body_bytes(), 4 * 4);
        assert!(capture
            .records
            .iter()
            .all(|record| record.request_body.as_deref() == Some("body")));
    }

    #[test]
    fn document_response_survives_subresource_burst() {
        let mut capture = NetworkCapture::default();
        let response = |id: String, kind: &str, url: String| CdpEvent {
            method: "Network.responseReceived".into(),
            session_id: Some("session-a".into()),
            params: json!({"requestId":id,"type":kind,
                "response":{"url":url,"status":200,"headers":{}}}),
        };
        capture.observe(&response(
            "doc".into(),
            "Document",
            "https://example.test/".into(),
        ));
        for number in 0..(capture.max_records * 3) {
            capture.observe(&response(
                format!("img-{number}"),
                "Image",
                format!("https://example.test/{number}.png"),
            ));
        }
        assert!(capture
            .records
            .iter()
            .all(|record| record.resource_type.as_deref() != Some("Document")));
        assert_eq!(capture.documents.len(), 1);
        assert_eq!(capture.documents[0].status, Some(200));
        assert_eq!(capture.documents[0].url, "https://example.test/");
        // A navigation clears both collections, so a stale document response
        // can never supply the next page's status and headers.
        capture.clear();
        assert!(capture.documents.is_empty());
        assert!(capture.records.is_empty());
    }

    #[test]
    fn obscura_ready_file_is_parsed() {
        assert_eq!(
            parse_obscura_ready(
                r#"{"pid":1,"host":"127.0.0.1","port":42619,"websocket_path":"/devtools/browser"}"#
            )
            .as_deref(),
            Some("ws://127.0.0.1:42619/devtools/browser")
        );
        assert_eq!(
            parse_obscura_ready(r#"{"port":42619}"#).as_deref(),
            Some("ws://127.0.0.1:42619/devtools/browser")
        );
        assert!(parse_obscura_ready(r#"{"port":0}"#).is_none());
        assert!(parse_obscura_ready(r#"{"port":42619,"websocket_path":"/json"}"#).is_none());
        assert!(parse_obscura_ready("{\"po").is_none());
    }

    #[test]
    fn lightpanda_port_is_read_from_its_startup_line() {
        let line = "$time=1797650382971 $scope=note $level=note $msg=\"server running\" address=127.0.0.1:39377 max_connections=16120 max_browser_connections=16";
        assert_eq!(
            parse_lightpanda_ready(line).as_deref(),
            Some("ws://127.0.0.1:39377/")
        );
        for other in [
            "$level=info $msg=\"telemetry status\" disabled=true",
            "$msg=\"server running\" address=127.0.0.1:0",
            "$msg=\"server running\"",
        ] {
            assert_eq!(parse_lightpanda_ready(other), None, "{other}");
        }
    }

    #[tokio::test]
    async fn launch_obscura_rejects_a_missing_executable() {
        let missing = std::env::temp_dir().join("rustscrapling-no-such-obscura-binary");
        let error = match BrowserClient::launch_obscura(ObscuraOptions::new(missing)).await {
            Ok(_) => panic!("a missing executable must be refused before spawning"),
            Err(error) => error,
        };
        assert!(
            matches!(error, BrowserError::InvalidArgument(_)),
            "{error:?}"
        );
    }

    /// A binary that exits before the ready file appears must not leave the
    /// private temporary directory (or a child process) behind.
    #[cfg(unix)]
    #[tokio::test]
    async fn launch_obscura_failure_removes_its_temporary_directory() {
        let before = private_temp_dir_names();
        let error = match BrowserClient::launch_obscura(ObscuraOptions::new("/bin/false")).await {
            Ok(_) => panic!("an executable that never binds a port must fail the launch"),
            Err(error) => error,
        };
        assert!(matches!(error, BrowserError::Io(_)), "{error:?}");
        assert_eq!(private_temp_dir_names(), before);
    }

    #[cfg(unix)]
    fn private_temp_dir_names() -> Vec<String> {
        let prefix = format!("rustscrapling-cdp-{}-abandoned", std::process::id());
        let ours = format!("rustscrapling-cdp-{}-", std::process::id());
        let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.starts_with(&ours) && !name.starts_with(&prefix))
            .collect();
        names.sort();
        names
    }

    #[test]
    fn block_markers_are_specific() {
        assert_eq!(
            detect_block(
                "This article explains Cloudflare and its CDN",
                None,
                &BTreeMap::new()
            ),
            None
        );
        assert_eq!(
            detect_block(
                "<title>Just a moment...</title> Cloudflare",
                Some(403),
                &BTreeMap::new()
            ),
            Some(BlockKind::CloudflareChallenge)
        );
        assert_eq!(
            detect_block(
                "<script src='https://hcaptcha.com/1/api.js'></script>\
                 <p>Verify you are human</p>",
                Some(403),
                &BTreeMap::new()
            ),
            Some(BlockKind::Captcha)
        );
    }

    #[test]
    fn a_cloudflare_protected_article_is_not_a_challenge() {
        // Bot Fight Mode injects this exact script into ordinary pages.
        let article = r#"<html><head><title>NIH research news</title>
            <script src="/cdn-cgi/challenge-platform/scripts/jsd/main.js"></script>
            </head><body><main><h1>National Institutes of Health</h1>
            <p>A substantial article body that must be returned as-is.</p>
            </main></body></html>"#;
        assert_eq!(detect_block(article, Some(200), &BTreeMap::new()), None);
        // An embedded Turnstile form widget is a page control, not an
        // interstitial, even though upstream calls this flavour "embedded".
        let form = r#"<html><body><h1>Contact the Census Bureau</h1>
            <p>Office hours, addresses and telephone numbers for the public.</p>
            <form><script src="https://challenges.cloudflare.com/turnstile/v0/api.js">
            </script></form></body></html>"#;
        assert_eq!(detect_block(form, Some(200), &BTreeMap::new()), None);
        let recaptcha_form = r#"<html><body><article><h1>Sign up</h1>
            <p>Create an account to receive the monthly newsletter.</p></article>
            <form><div class="g-recaptcha"></div></form></body></html>"#;
        assert_eq!(
            detect_block(recaptcha_form, Some(200), &BTreeMap::new()),
            None
        );
    }

    #[test]
    fn page_text_wins_over_challenge_markers() {
        // A real article can quote the interstitial's words or carry a
        // challenge script; it is still the page the caller asked for.
        let prose = "Cloudflare injects scripts into ordinary pages. ".repeat(20);
        let body = format!(
            "<html><head><title>Just a moment...</title></head><body>\
             <script src=\"/cdn-cgi/challenge-platform/scripts/jsd/main.js\"></script>\
             <article><p>{prose}</p></article></body></html>"
        );
        assert_eq!(detect_block(&body, Some(403), &BTreeMap::new()), None);
        assert!(
            visible_text_chars(&format!(
                "<style>{}</style><script>{}</script><p>ab cd</p>",
                "x".repeat(1000),
                "y".repeat(1000)
            )) == 4
        );
    }

    #[test]
    fn a_real_interstitial_is_still_blocked() {
        let managed = r#"<html><head><title>Just a moment...</title></head>
            <body><script>window._cf_chl_opt={cvId:'3'};</script>
            <script src="/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1"></script>
            <div id="cf-chl-widget-abc"></div></body></html>"#;
        assert_eq!(
            detect_block(managed, Some(403), &BTreeMap::new()),
            Some(BlockKind::CloudflareChallenge)
        );
        // Interactive/managed pages can answer 200 but carry the cType field
        // upstream reads to pick the solve path.
        assert_eq!(
            detect_block(
                "<script>{cType: 'managed'}</script>",
                Some(200),
                &BTreeMap::new()
            ),
            Some(BlockKind::CloudflareChallenge)
        );
        let body_only = r#"<html><body><div id="cf-chl-widget"></div>
            <script>window._cf_chl_opt={};</script></body></html>"#;
        assert_eq!(
            detect_block(body_only, Some(200), &BTreeMap::new()),
            Some(BlockKind::CloudflareChallenge)
        );
    }
}

#[cfg(test)]
mod solved_page_wait_tests {
    //! The content wait after a solved challenge (real Chrome, `--ignored`;
    //! set RUSTSCRAPLING_CHROME_FOR_TESTING).
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// `/still` is short and never changes. `/slow` asks for `/data` one
    /// second after the load, and `/data` answers after two and a half
    /// seconds: longer than the stillness window, so only the request in
    /// flight keeps the wait going.
    async fn serve() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buffer = [0u8; 4096];
                    let read = socket.read(&mut buffer).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                    let path = request.split_whitespace().nth(1).unwrap_or("/").to_owned();
                    let (kind, body) = match path.as_str() {
                        "/still" => (
                            "text/html",
                            "<html><body><main>You passed the check.</main></body></html>"
                                .to_owned(),
                        ),
                        // `localhost` is another site than the page's
                        // `127.0.0.1`, so the frame gets its own process.
                        "/embed" => (
                            "text/html",
                            "<html><body><main>A short page.</main><script>\
                             const f=document.createElement('iframe');\
                             f.src=`http://localhost:${location.port}/still`;\
                             document.body.append(f);</script></body></html>"
                                .to_owned(),
                        ),
                        "/slow" => (
                            "text/html",
                            "<html><body><main id=root>Loading</main><script>\
                             setTimeout(()=>fetch('/data').then(r=>r.text()).then(t=>{\
                             document.getElementById('root').textContent=t;}),1000);\
                             </script></body></html>"
                                .to_owned(),
                        ),
                        "/data" => {
                            tokio::time::sleep(Duration::from_millis(2500)).await;
                            ("text/plain", "Rendered after the load: ".repeat(10))
                        }
                        _ => ("text/plain", String::new()),
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        base
    }

    async fn chrome_page(url: &str) -> (BrowserClient, BrowserPage) {
        let chrome = PathBuf::from(
            std::env::var_os("RUSTSCRAPLING_CHROME_FOR_TESTING")
                .expect("set RUSTSCRAPLING_CHROME_FOR_TESTING to an existing Chrome binary"),
        );
        let mut options = LaunchOptions::new(chrome);
        options.extra_args.push("--no-proxy-server".into());
        let client = BrowserClient::launch(options).await.unwrap();
        let page = client.open_page(true).await.unwrap();
        page.navigate(url, Duration::from_secs(10)).await.unwrap();
        (client, page)
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires an explicitly configured Chrome for Testing binary"]
    async fn a_still_page_after_a_solve_ends_the_content_wait_early() {
        let base = serve().await;
        let (client, page) = chrome_page(&format!("{base}/still")).await;
        let started = tokio::time::Instant::now();
        wait_after_load(
            &page,
            &PageWait::default(),
            true,
            tokio::time::Instant::now() + Duration::from_secs(30),
        )
        .await
        .unwrap();
        let after_solve = started.elapsed();
        let started = tokio::time::Instant::now();
        wait_after_load(
            &page,
            &PageWait::default(),
            false,
            tokio::time::Instant::now() + Duration::from_secs(30),
        )
        .await
        .unwrap();
        let without_solve = started.elapsed();
        client.shutdown().await.unwrap();
        assert!(
            after_solve < Duration::from_secs(4),
            "a still page waited {after_solve:?} after a solve"
        );
        assert!(
            without_solve >= crate::backend::EMPTY_PAGE_QUIET,
            "without a solve a nearly empty page gets the longer wait, took {without_solve:?}"
        );
    }

    /// The frame's `Network.loadingFinished` goes to its own target's session.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires an explicitly configured Chrome for Testing binary"]
    async fn a_cross_site_iframe_does_not_hold_the_content_wait() {
        let base = serve().await;
        let (client, page) = chrome_page(&format!("{base}/embed")).await;
        let started = tokio::time::Instant::now();
        wait_after_load(
            &page,
            &PageWait::default(),
            false,
            tokio::time::Instant::now() + Duration::from_secs(30),
        )
        .await
        .unwrap();
        let waited = started.elapsed();
        client.shutdown().await.unwrap();
        assert!(
            waited < Duration::from_secs(5),
            "a still page with a cross-site iframe waited {waited:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires an explicitly configured Chrome for Testing binary"]
    async fn a_request_in_flight_after_a_solve_is_still_waited_for() {
        let base = serve().await;
        let (client, page) = chrome_page(&format!("{base}/slow")).await;
        wait_after_load(
            &page,
            &PageWait::default(),
            true,
            tokio::time::Instant::now() + Duration::from_secs(30),
        )
        .await
        .unwrap();
        let body = page.source().await.unwrap();
        client.shutdown().await.unwrap();
        assert!(body.contains("Rendered after the load"), "{body}");
    }
}

#[cfg(all(test, target_os = "linux"))]
mod offscreen_launch_tests {
    use super::*;

    #[test]
    fn a_headed_browser_stays_off_the_desktop_unless_asked_for() {
        let show = |value: &str| offscreen(false, Some(std::ffi::OsStr::new(value)));
        assert!(offscreen(false, None));
        assert!(show("0"));
        assert!(!show("1"));
        assert!(!offscreen(true, None));
    }

    /// The headed browser must not depend on a display, and must not announce
    /// itself as headless.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires an explicitly configured Chrome for Testing binary"]
    async fn a_headed_browser_runs_without_a_window() {
        let chrome = std::env::var_os("RUSTSCRAPLING_CHROME_FOR_TESTING")
            .expect("set RUSTSCRAPLING_CHROME_FOR_TESTING to an existing Chrome binary");
        let mut options = LaunchOptions::new(chrome);
        options.headless = false;
        let client = BrowserClient::launch(options).await.unwrap();
        let pid = client.process_id().unwrap();
        let environment = std::fs::read(format!("/proc/{pid}/environ")).unwrap();
        let command = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap();
        let page = client.open_page(false).await.unwrap();
        let agent = page.evaluate("navigator.userAgent").await.unwrap();
        client.shutdown().await.unwrap();
        // Chrome rewrites its argument list into one space-separated string.
        let has = |text: &[u8], needle: &str| String::from_utf8_lossy(text).contains(needle);
        assert!(!has(&environment, "\0DISPLAY=") && !has(&environment, "WAYLAND_DISPLAY="));
        assert!(has(&command, "--ozone-platform=headless"));
        assert!(!has(&command, "--headless"));
        assert!(!agent.as_str().unwrap().contains("Headless"), "{agent}");
    }
}

#[cfg(test)]
mod sandbox_launch_tests {
    use super::{
        chrome_launch_args, classify_launch_stderr, upstream_launch_args, BrowserError,
        LaunchOptions,
    };
    use std::path::Path;

    #[test]
    fn default_launch_args_never_include_no_sandbox() {
        let mut options = LaunchOptions::new("/usr/bin/chromium");
        options.extra_args = upstream_launch_args(true);
        assert!(!options.no_sandbox);
        let args = chrome_launch_args(&options, Path::new("/tmp/profile"));
        assert!(!args.iter().any(|a| a == "--no-sandbox"));
    }

    #[test]
    fn explicit_no_sandbox_opt_in_adds_flag_once() {
        let mut options = LaunchOptions::new("/usr/bin/chromium");
        options.extra_args = upstream_launch_args(true);
        options.no_sandbox = true;
        let args = chrome_launch_args(&options, Path::new("/tmp/profile"));
        assert_eq!(
            args.iter().filter(|a| a.as_str() == "--no-sandbox").count(),
            1
        );
    }

    #[test]
    fn classify_launch_stderr_maps_sandbox_failures() {
        let root_err = classify_launch_stderr(
            BrowserError::Io("Chrome exited before opening a CDP port".into()),
            "ERROR:zygote_host_impl_linux.cc(100)] Running as root without --no-sandbox is not supported.",
        );
        assert!(matches!(root_err, BrowserError::SandboxUnavailable(_)));
        assert!(root_err
            .to_string()
            .contains("Running as root without --no-sandbox"));

        let no_ns_err = classify_launch_stderr(
            BrowserError::Timeout("Chrome DevToolsActivePort after 30.0 s".into()),
            "FATAL:zygote_host_impl_linux.cc(127)] No usable sandbox!",
        );
        assert!(matches!(no_ns_err, BrowserError::SandboxUnavailable(_)));

        let other_err = classify_launch_stderr(
            BrowserError::Io("Chrome exited before opening a CDP port".into()),
            "libnss3.so: cannot open shared object file",
        );
        assert!(matches!(other_err, BrowserError::Io(_)));
    }
}

#[cfg(test)]
mod persistent_profile_and_cookie_tests {
    use super::{
        auth_chrome_launch_args, chrome_launch_args, parse_cdp_cookie, upstream_launch_args,
        CdpCookie, LaunchOptions,
    };
    use serde_json::json;
    use std::path::{Path, PathBuf};

    #[test]
    fn user_data_dir_is_preserved_and_strips_basic_store_unless_opted_in() {
        let persistent_dir =
            PathBuf::from("/home/user/.local/share/rustscrapling/auth/default/chrome");
        let mut options = LaunchOptions::new("/usr/bin/chromium");
        assert!(options.user_data_dir.is_none());
        assert!(!options.allow_plain_store);

        // Ephemeral profile retains `--password-store=basic`.
        options.extra_args = upstream_launch_args(true);
        let ephemeral_args = chrome_launch_args(&options, Path::new("/tmp/ephemeral"));
        assert!(ephemeral_args.iter().any(|a| a == "--password-store=basic"));
        assert!(ephemeral_args
            .iter()
            .any(|a| a == "--user-data-dir=/tmp/ephemeral"));

        // Persistent profile keeps its own directory and drops `--password-store=basic`,
        // `--use-mock-keychain`, and `--disable-cookie-encryption` by default.
        options.user_data_dir = Some(persistent_dir.clone());
        let persistent_args = chrome_launch_args(&options, Path::new("/tmp/ignored"));
        assert!(persistent_args
            .iter()
            .any(|a| a == &format!("--user-data-dir={}", persistent_dir.display())));
        assert!(!persistent_args
            .iter()
            .any(|a| a == "--password-store=basic"));
        assert!(!persistent_args.iter().any(|a| a == "--use-mock-keychain"));
        assert!(!persistent_args
            .iter()
            .any(|a| a == "--disable-cookie-encryption"));

        // Explicit opt-in permits `--password-store=basic` while still stripping
        // throwaway keychain bypass flags so encryption matches `auth login`.
        options.allow_plain_store = true;
        let opted_in_args = chrome_launch_args(&options, Path::new("/tmp/ignored"));
        assert!(opted_in_args.iter().any(|a| a == "--password-store=basic"));
        assert!(!opted_in_args.iter().any(|a| a == "--use-mock-keychain"));
        assert!(!opted_in_args
            .iter()
            .any(|a| a == "--disable-cookie-encryption"));
    }

    #[test]
    fn auth_chrome_launch_args_respects_password_store_policy() {
        let default_args = auth_chrome_launch_args(None, false);
        assert!(!default_args
            .iter()
            .any(|a| a.starts_with("--password-store=")));
        assert!(!default_args.iter().any(|a| a == "--use-mock-keychain"));
        assert!(!default_args
            .iter()
            .any(|a| a == "--disable-cookie-encryption"));

        let refused_basic = auth_chrome_launch_args(Some("basic"), false);
        assert!(!refused_basic
            .iter()
            .any(|a| a.starts_with("--password-store=")));

        let keyring_args = auth_chrome_launch_args(Some("gnome-libsecret"), false);
        assert!(keyring_args
            .iter()
            .any(|a| a == "--password-store=gnome-libsecret"));

        let allowed_basic = auth_chrome_launch_args(Some("basic"), true);
        assert!(allowed_basic.iter().any(|a| a == "--password-store=basic"));

        let implicit_basic = auth_chrome_launch_args(None, true);
        assert!(implicit_basic.iter().any(|a| a == "--password-store=basic"));
    }

    #[test]
    fn cdp_cookie_debug_redacts_value_and_parses_expiry() {
        let secret = "SUPER_SECRET_COOKIE_VALUE_42";
        let cookie = CdpCookie {
            domain: ".example.com".to_owned(),
            name: "sid".to_owned(),
            value: secret.to_owned(),
            path: "/".to_owned(),
            secure: true,
            expires: Some(1_900_000_000.5),
        };
        let rendered = format!("{cookie:?}");
        assert!(
            !rendered.contains(secret),
            "secret leaked in Debug: {rendered}"
        );
        assert!(rendered.contains("<redacted>"));
        assert!(rendered.contains("sid"));
        assert!(rendered.contains(".example.com"));

        let parsed = parse_cdp_cookie(&json!({
            "domain": "127.0.0.1",
            "name": "session",
            "value": secret,
            "path": "/app",
            "secure": false,
            "session": false,
            "expires": 1_900_000_000.25
        }))
        .expect("parse persistent cookie");
        assert_eq!(parsed.domain, "127.0.0.1");
        assert_eq!(parsed.path, "/app");
        assert_eq!(parsed.expires, Some(1_900_000_000.25));

        let session_cookie = parse_cdp_cookie(&json!({
            "domain": "127.0.0.1",
            "name": "tmp",
            "value": "x",
            "session": true,
            "expires": -1
        }))
        .expect("parse session cookie");
        assert_eq!(session_cookie.path, "/");
        assert_eq!(session_cookie.expires, None);
    }
}
