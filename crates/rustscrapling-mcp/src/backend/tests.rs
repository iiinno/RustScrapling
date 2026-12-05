use super::*;

#[cfg(test)]
mod network_tests {
    use super::*;

    fn document(url: &str, status: u16) -> NetworkRecord {
        let mut record = NetworkRecord::from_url(url);
        record.status = Some(status);
        record.resource_type = Some("Document".into());
        record
    }

    #[test]
    fn the_status_is_the_newest_document_for_the_final_url() {
        // `take_network` order after a Cloudflare challenge cleared and the
        // page reloaded itself: newest document first, the 403 interstitial
        // last.
        let url = "https://www.example.test/protected";
        let network = vec![
            document(url, 200),
            document("https://challenges.example.test/widget", 200),
            document(url, 403),
            record(1, None),
        ];
        assert_eq!(document_status(&network, url), Some(200));
    }

    #[test]
    fn without_a_url_match_the_status_is_the_page_navigation() {
        let network = vec![
            document("https://frame.example.test/", 204),
            document("https://www.example.test/?q=1", 403),
            record(1, None),
        ];
        assert_eq!(
            document_status(&network, "https://www.example.test/"),
            Some(403)
        );
        assert_eq!(document_status(&[record(1, None)], "https://x.test/"), None);
    }

    fn record(index: usize, body: Option<String>) -> NetworkRecord {
        let mut record = NetworkRecord::from_url(format!("https://example.test/api/{index}"));
        record.method = Some("GET".into());
        record.status = Some(200);
        record.resource_type = Some("XHR".into());
        record.request_id = Some(format!("cdp-{index}"));
        record.mime_type = Some("application/json".into());
        record.body = body;
        record
    }

    #[test]
    fn request_ids_never_shift_and_eviction_count_is_exact() {
        let mut history = NetworkHistory::default();
        // Upstream keeps 1000 records (`_network.py`), so overflow starts at 1001.
        for index in 0..MAX_NETWORK_RECORDS + 12 {
            history.append([record(index, None)]).unwrap();
        }
        assert_eq!(history.entries.len(), MAX_NETWORK_RECORDS);
        assert_eq!(history.dropped_count, 12);
        assert_eq!(history.entries.front().unwrap().id, 13);
        assert_eq!(
            history.entries.back().unwrap().id,
            (MAX_NETWORK_RECORDS + 12) as u64
        );
        assert!(history.get(1).is_none());
        assert_eq!(
            history.get(13).unwrap().request_id.as_deref(),
            Some("cdp-12")
        );
        history
            .append([record(MAX_NETWORK_RECORDS + 12, None)])
            .unwrap();
        assert_eq!(history.entries.front().unwrap().id, 14);
        assert_eq!(
            history.entries.back().unwrap().id,
            (MAX_NETWORK_RECORDS + 13) as u64
        );
        assert_eq!(history.dropped_count, 13);
    }

    #[test]
    fn total_body_limit_is_enforced_without_reassigning_ids() {
        let mut history = NetworkHistory::default();
        // A body at the per-record limit is kept; the 20 MiB total is upstream's
        // `MAX_TOTAL_BODY_BYTES`, so 22 MiB of bodies evicts the oldest two.
        let body = "x".repeat(MAX_NETWORK_BODY_BYTES);
        for index in 0..22 {
            history.append([record(index, Some(body.clone()))]).unwrap();
        }
        assert_eq!(history.body_bytes, MAX_NETWORK_TOTAL_BODY_BYTES);
        assert_eq!(history.entries.len(), 20);
        assert_eq!(history.dropped_count, 2);
        assert_eq!(history.entries.front().unwrap().id, 3);
        history
            .append([record(22, Some("x".repeat(MAX_NETWORK_BODY_BYTES + 1)))])
            .unwrap();
        assert_eq!(history.entries.len(), 21);
        assert_eq!(history.body_bytes, MAX_NETWORK_TOTAL_BODY_BYTES);
        assert!(history.get(23).unwrap().body.is_none());
    }

    #[test]
    fn snapshot_search_keeps_context_and_ancestors_like_upstream() {
        let snapshot = "- generic [ref=e1]:\n  - list [ref=e2]:\n    - listitem [ref=e3]: a\n    - listitem [ref=e4]: b\n    - listitem [ref=e5]: c\n    - listitem [ref=e6]: d\n    - listitem [ref=e7]: e\n    - listitem [ref=e8]: f\n    - listitem [ref=e9]: Target\n    - listitem [ref=e10]: h\n  - button \"Go\" [ref=e11]\n  - text: tail1\n  - text: tail2\n  - text: tail3\n  - text: tail4";
        let pattern = regex::Regex::new("Target").unwrap();
        assert_eq!(
            super::search_snapshot(snapshot, &pattern),
            "- generic [ref=e1]:\n  - list [ref=e2]:\n...\n    - listitem [ref=e6]: d\n    - listitem [ref=e7]: e\n    - listitem [ref=e8]: f\n    - listitem [ref=e9]: Target\n    - listitem [ref=e10]: h\n  - button \"Go\" [ref=e11]\n  - text: tail1\n..."
        );
        assert_eq!(
            super::search_snapshot(snapshot, &regex::Regex::new(r"e1\]").unwrap()),
            "- generic [ref=e1]:\n  - list [ref=e2]:\n    - listitem [ref=e3]: a\n    - listitem [ref=e4]: b\n..."
        );
        assert_eq!(
            super::search_snapshot(snapshot, &regex::Regex::new("nope").unwrap()),
            ""
        );
        assert_eq!(super::search_snapshot("", &pattern), "");
    }

    #[test]
    fn numeric_network_arguments_require_exact_bounded_integers() {
        let good = json!({"after_id":140,"limit":200,"request_id":MAX_SAFE_NETWORK_ID});
        let args = good.as_object().unwrap();
        assert_eq!(
            network_integer(args, "after_id", Some(0), 0, MAX_SAFE_NETWORK_ID).unwrap(),
            140
        );
        assert_eq!(
            network_integer(args, "limit", Some(50), 1, 200).unwrap(),
            200
        );
        assert_eq!(
            network_integer(args, "request_id", None, 1, MAX_SAFE_NETWORK_ID).unwrap(),
            MAX_SAFE_NETWORK_ID
        );
        for invalid in [
            json!(-1),
            json!(1.5),
            json!(null),
            json!("NaN"),
            json!(9007199254740992_u64),
            json!(1e100),
            json!(f64::NAN),
            json!(f64::INFINITY),
            json!(true),
        ] {
            let args = json!({"after_id":invalid});
            assert!(network_integer(
                args.as_object().unwrap(),
                "after_id",
                Some(0),
                0,
                MAX_SAFE_NETWORK_ID
            )
            .is_err());
        }
        for invalid in [json!(0), json!(-1), json!(201), json!(2.5), json!(u64::MAX)] {
            let args = json!({"limit":invalid});
            assert!(network_integer(args.as_object().unwrap(), "limit", Some(50), 1, 200).is_err());
        }
        assert!(network_integer(&Map::new(), "request_id", None, 1, MAX_SAFE_NETWORK_ID).is_err());
    }
}

/// D-035: the proxy reaches the launch as two separate values — a
/// credential-free `--proxy-server` and an in-memory `ProxyAuth` — and never
/// through the session settings a caller can read back.
#[cfg(test)]
mod proxy_launch_tests {
    use super::*;

    const MARKER: &str = "launch-marker-3d7a";

    #[test]
    fn a_validated_proxy_becomes_a_server_and_an_in_memory_credential() {
        let args = json!({
            "proxy": {
                "server": "socks5://proxy.example.com:1080",
                "username": "fixture-user",
                "password": MARKER,
            }
        })
        .as_object()
        .unwrap()
        .clone();
        let proxy = browser_proxy(&args).unwrap().expect("a proxy");
        let mut launch = LaunchOptions::new("/chrome");
        apply_proxy(&mut launch, Some(&proxy));
        assert_eq!(
            launch.proxy.as_deref(),
            Some("socks5://proxy.example.com:1080")
        );
        // The command line carries no credential.
        assert!(!launch.proxy.as_deref().unwrap().contains('@'));
        assert!(!launch.proxy.as_deref().unwrap().contains(MARKER));
        let auth = launch.proxy_auth.as_ref().expect("credentials");
        assert_eq!(auth.username(), "fixture-user");
        assert_eq!(auth.password(), MARKER);
        // `Debug` on the launch options is what a caller logs.
        let rendered = format!("{launch:?}");
        assert!(!rendered.contains(MARKER), "{rendered}");
        assert!(!rendered.contains("fixture-user"), "{rendered}");
    }

    #[test]
    fn a_proxy_without_credentials_leaves_the_auth_hook_off() {
        let args = json!({"proxy": "http://proxy.example.com:8080"})
            .as_object()
            .unwrap()
            .clone();
        let proxy = browser_proxy(&args).unwrap().expect("a proxy");
        let mut launch = LaunchOptions::new("/chrome");
        apply_proxy(&mut launch, Some(&proxy));
        assert_eq!(
            launch.proxy.as_deref(),
            Some("http://proxy.example.com:8080")
        );
        assert!(launch.proxy_auth.is_none());
    }

    /// `list_sessions` reports `Session.settings`; a credential must not be
    /// reachable from it.
    #[test]
    fn session_settings_never_carry_the_proxy() {
        let args = json!({
            "session_id": "s",
            "headless": true,
            "locale": "de-DE",
            "proxy": {
                "server": "http://proxy.example.com:8080",
                "username": "fixture-user",
                "password": MARKER,
            }
        })
        .as_object()
        .unwrap()
        .clone();
        let settings = browser_session_settings(&args).unwrap();
        let rendered = settings.to_string();
        assert!(!rendered.contains(MARKER), "{rendered}");
        assert!(!rendered.contains("fixture-user"), "{rendered}");
        assert!(settings.get("proxy").is_none(), "{rendered}");
    }

    /// A refused proxy names the reason and never echoes the value.
    #[test]
    fn a_refused_proxy_is_paraphrased() {
        let args = json!({"proxy": {"server": 9, "password": MARKER}})
            .as_object()
            .unwrap()
            .clone();
        let error = browser_proxy(&args).expect_err("server must be a string");
        assert_eq!(error.kind, "invalid_arguments");
        assert!(!error.message.contains(MARKER), "{error:?}");
        let args = json!({"proxy": "invalid-proxy-format"})
            .as_object()
            .unwrap()
            .clone();
        let error = browser_proxy(&args).expect_err("urlparse cannot read it");
        assert_eq!(error.kind, "invalid_arguments");
        assert!(error.message.contains("Invalid proxy string"), "{error:?}");
    }
}

#[cfg(test)]
mod destination_policy_tests {
    use super::{
        browser_session_settings, challenge_reason, ladder_page_reason, resolve_browser_plan,
        BrowserSource, CallLimits, FallbackReason, Fetched, InternalAddressPolicy, NetworkPolicy,
        RuntimeBackend,
    };
    use rustscrapling_browser::AddressPolicy;
    use rustscrapling_http::HttpOptions;
    use serde_json::json;
    use std::net::{IpAddr, Ipv4Addr};
    use std::path::PathBuf;
    use std::time::Duration;

    /// D-027: the browser guard judges a destination with the HTTP layer's own
    /// predicate, so the two paths cannot drift apart.
    ///
    /// `InternalAddressPolicy::is_internal` delegates to
    /// `rustscrapling_http::is_internal_address`, so comparing the two calls is
    /// *by design* not an independent oracle (the review of D-027 called it
    /// tautological). What this test checks independently is the expected
    /// verdict for each range, spelled out below; the exhaustive range coverage
    /// belongs to the HTTP layer's own suite —
    /// `crates/rustscrapling-http/tests/internal_addresses.rs`
    /// (`ipv4_internal_ranges_are_refused`, `ipv6_internal_ranges_are_refused`)
    /// — which both callers inherit through that one function. If the shared
    /// predicate changes, this table fails even though both calls agree.
    #[test]
    fn the_browser_guard_classifies_with_the_http_rule() {
        let policy = InternalAddressPolicy;
        let cases: [(IpAddr, bool); 22] = [
            // Internal: loopback, RFC1918, link-local metadata, CGNAT,
            // documentation, benchmarking, reserved, broadcast, multicast,
            // unspecified.
            (IpAddr::V4(Ipv4Addr::LOCALHOST), true),
            (IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), true),
            (IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1)), true),
            (IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)), true),
            (IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)), true),
            (IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), true),
            (IpAddr::V4(Ipv4Addr::new(198, 18, 0, 1)), true),
            (IpAddr::V4(Ipv4Addr::new(240, 0, 0, 1)), true),
            (IpAddr::V4(Ipv4Addr::new(255, 255, 255, 255)), true),
            (IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1)), true),
            (IpAddr::V4(Ipv4Addr::UNSPECIFIED), true),
            // Internal IPv6: loopback, link-local, unique-local, deprecated
            // site-local, documentation, and the ranges that embed an IPv4
            // destination (mapped, NAT64, 6to4).
            (IpAddr::V6(std::net::Ipv6Addr::LOCALHOST), true),
            ("fe80::1".parse().unwrap(), true),
            ("fc00::1".parse().unwrap(), true),
            ("fec0::1".parse().unwrap(), true),
            ("2001:db8::1".parse().unwrap(), true),
            ("::ffff:127.0.0.1".parse().unwrap(), true),
            ("64:ff9b::7f00:1".parse().unwrap(), true),
            ("2002:7f00:1::".parse().unwrap(), true),
            // Public: the same decision has to leave ordinary destinations
            // alone, or every guarded fetch would fail.
            (IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)), false),
            (
                IpAddr::V6("2606:2800:220:1:248:1893:25c8:1946".parse().unwrap()),
                false,
            ),
            (IpAddr::V6("2001:4860:4860::8888".parse().unwrap()), false),
        ];
        for (address, internal) in cases {
            assert_eq!(policy.is_internal(address), internal, "{address}");
            assert_eq!(
                rustscrapling_http::is_internal_address(address),
                internal,
                "{address} (HTTP layer)"
            );
        }
    }

    /// D-027: a refused destination becomes a policy refusal that names the
    /// host only — no URL, path, query or credential is echoed.
    #[test]
    fn refused_browser_destinations_are_a_policy_error() {
        assert!(RuntimeBackend::guard_error(Vec::new()).is_none());
        let error = RuntimeBackend::guard_error(vec!["127.0.0.2".to_owned()])
            .expect("a refused destination is an error");
        assert_eq!(error.kind, "blocked_by_policy");
        let message = error.message;
        assert!(message.contains("127.0.0.2"), "{message}");
        assert!(!message.contains("http://"), "{message}");

        let both = RuntimeBackend::guard_error(vec![
            "127.0.0.2".to_owned(),
            "metadata.internal".to_owned(),
        ])
        .expect("refused destinations are an error");
        assert!(both.message.contains("127.0.0.2, metadata.internal"));
    }

    /// D-027: an exposed server refuses an attached browser (`cdp_url`),
    /// because the guard has to be applied at launch to be the only egress.
    #[tokio::test]
    async fn exposed_servers_refuse_an_unattachable_browser_endpoint() {
        let exposed = RuntimeBackend::with_policy(NetworkPolicy {
            block_private: true,
            allowed_internal_hosts: Vec::new(),
        });
        let args = json!({"cdp_url": "ws://127.0.0.1:9222/devtools/browser/abc"});
        let plan = exposed.browser_plan(args.as_object().unwrap()).unwrap();
        let error = exposed
            .launch_browser(args.as_object().unwrap(), &plan.primary, None)
            .await
            .err()
            .expect("cdp_url is not guardable");
        assert_eq!(error.kind, "blocked_by_policy");
        assert!(error.message.contains("cdp_url"), "{error:?}");
    }

    /// The default engine order: an explicit choice is used alone, and the
    /// default is Obscura with Chrome behind it (G-04's default lane).
    #[test]
    fn the_browser_plan_follows_the_pinned_or_default_lane() {
        let chrome = PathBuf::from("/chrome");
        let obscura = PathBuf::from("/obscura");
        for pinned in [
            BrowserSource::Endpoint("ws://127.0.0.1:9222/devtools/browser/x".into()),
            BrowserSource::Chrome(chrome.clone()),
        ] {
            let plan = resolve_browser_plan(
                Some(pinned),
                false,
                Some(obscura.clone()),
                Some(chrome.clone()),
            )
            .expect("a pinned engine is a plan");
            assert!(plan.fallback.is_none());
        }
        let plan = resolve_browser_plan(None, false, Some(obscura.clone()), Some(chrome.clone()))
            .expect("both engines are installed");
        assert_eq!(plan.primary, BrowserSource::Obscura(obscura.clone()));
        assert_eq!(plan.fallback, Some(BrowserSource::Chrome(chrome.clone())));
        assert_eq!(plan.fallback_label(), "chrome");
        assert_eq!(plan.primary.label(), "obscura");
        // Obscura is always headless, so a visible window starts Chrome.
        let headed = resolve_browser_plan(None, true, Some(obscura.clone()), Some(chrome.clone()))
            .expect("Chrome can be visible");
        assert_eq!(headed.primary, BrowserSource::Chrome(chrome.clone()));
        assert!(headed.fallback.is_none());
        // A Chromium launch switch is a Chrome capability too: DoH starts
        // Chrome directly instead of launching an engine that cannot honour it.
        let doh = resolve_browser_plan(None, true, Some(obscura), Some(chrome.clone()))
            .expect("Chrome can route DNS through DoH");
        assert_eq!(doh.primary, BrowserSource::Chrome(chrome));
        assert!(doh.fallback.is_none());
        let missing = resolve_browser_plan(None, false, None, None);
        assert_eq!(
            missing.err().map(|error| error.kind).as_deref(),
            Some("browser_unavailable")
        );
    }

    /// A Cloudflare challenge is exactly what the ladder retries on the
    /// fallback engine; a thin page or a usable article is never retried.
    #[test]
    fn a_session_capture_uses_the_ladder_retry_policy() {
        let capture = |body: &str, status: Option<u16>| Fetched {
            body: body.to_owned(),
            final_url: "http://127.0.0.1:9/page".into(),
            status,
            network: Vec::new(),
        };
        let challenge = capture(
            "<html><head><title>Just a moment...</title></head>\
             <body><script>window._cf_chl_opt={};</script></body></html>",
            Some(403),
        );
        assert_eq!(
            challenge_reason(&challenge),
            Some(FallbackReason::Blocked),
            "the MCP challenge check and the ladder must agree"
        );
        assert_eq!(
            ladder_page_reason(challenge.status.unwrap_or(0), challenge.body.as_bytes()),
            Some(FallbackReason::Blocked)
        );
        let shell = capture(
            "<html><body><div id=app></div><script src=/app.js></script></body></html>",
            Some(200),
        );
        assert_eq!(challenge_reason(&shell), None);
        // A thin page stays on the primary: Chrome is for Cloudflare (D-041).
        assert_eq!(
            ladder_page_reason(shell.status.unwrap_or(0), shell.body.as_bytes()),
            None
        );
        let prose = "This article explains how a crawler resolves links. ".repeat(20);
        let article = capture(
            &format!("<html><body><article>{prose}</article></body></html>"),
            Some(200),
        );
        assert_eq!(challenge_reason(&article), None);
        assert_eq!(
            ladder_page_reason(article.status.unwrap_or(0), article.body.as_bytes()),
            None
        );
    }

    /// The policy has to reach the HTTP client, which is what enforces it at
    /// connect time and pins the checked addresses (D-014, D-023).
    #[test]
    fn the_destination_policy_reaches_the_http_client() {
        let mut options = HttpOptions::default();
        RuntimeBackend::new().guard_options(&mut options);
        assert!(!options.block_internal_destinations);
        assert!(options.allowed_internal_hosts.is_empty());

        let exposed = RuntimeBackend::with_policy(NetworkPolicy {
            block_private: true,
            allowed_internal_hosts: vec!["internal.example".into()],
        });
        let mut options = HttpOptions::default();
        exposed.guard_options(&mut options);
        assert!(options.block_internal_destinations);
        assert_eq!(
            options.allowed_internal_hosts,
            vec!["internal.example".to_owned()]
        );
    }

    /// Upstream `_session_settings`: a CDP session reports no settings, so a
    /// token in the endpoint query is never echoed by `list_sessions`.
    #[test]
    fn cdp_sessions_report_no_settings_and_never_echo_the_endpoint() {
        let cdp = json!({
            "session_id": "s",
            "cdp_url": "ws://127.0.0.1:9222/devtools/browser/abc?token=TOKEN",
            "locale": "de-DE"
        });
        let args = cdp.as_object().unwrap();
        assert_eq!(browser_session_settings(args).unwrap(), json!({}));

        let local = json!({"session_id": "s", "locale": "de-DE", "headless": false});
        let args = local.as_object().unwrap();
        let settings = browser_session_settings(args).unwrap();
        assert_eq!(settings["locale"], json!("de-DE"));
        assert_eq!(settings["headless"], json!(false));
        assert!(settings.get("cdp_url").is_none());
    }

    /// D-034: Obscura takes `obscura serve` options, not Chromium switches, so
    /// the DoH launch flag is refused by name instead of being dropped.
    #[tokio::test]
    async fn obscura_refuses_the_doh_switch_by_name() {
        let backend = RuntimeBackend::new().with_dns_over_https(true);
        let args = json!({}).as_object().unwrap().clone();
        let error = backend
            .launch_obscura(&args, &PathBuf::from("/obscura"), None)
            .await
            .err()
            .expect("Obscura cannot route DNS through DoH");
        assert_eq!(error.kind, "unsupported_option");
        assert!(error.message.contains("--dns-over-https"), "{error:?}");
    }

    /// D-024: an exposed server caps `timeout` (upstream `timeout: null` is
    /// 86,400 s) and the whole call at finite server-side values.
    #[test]
    fn exposed_calls_have_server_side_time_limits() {
        let limits = CallLimits::default();
        assert!(limits.max_timeout <= Duration::from_secs(120), "{limits:?}");
        assert!(
            limits.max_duration <= Duration::from_secs(300),
            "{limits:?}"
        );
        assert!(limits.max_timeout <= limits.max_duration, "{limits:?}");

        let exposed = RuntimeBackend::with_policy(NetworkPolicy {
            block_private: true,
            allowed_internal_hosts: Vec::new(),
        });
        assert_eq!(
            exposed.hop_timeout(86_400.0),
            limits.max_timeout.as_secs_f64()
        );
        assert_eq!(exposed.hop_timeout(5.0), 5.0);
        // The default policy keeps the upstream `null` value.
        assert_eq!(RuntimeBackend::new().hop_timeout(86_400.0), 86_400.0);
    }

    /// D-024: the pre-check compares the allowlist through `normalize_host`, so
    /// a configured trailing dot or IPv6 brackets name the same host as the
    /// URL does.
    #[tokio::test]
    async fn the_allowlist_uses_the_shared_host_normalization() {
        let backend = RuntimeBackend::with_policy(NetworkPolicy {
            block_private: true,
            allowed_internal_hosts: vec!["127.0.0.1.".into(), "[::1]".into()],
        });
        assert!(backend.check_destination("http://127.0.0.1/").await.is_ok());
        assert!(backend.check_destination("http://[::1]/").await.is_ok());
        assert!(backend.check_destination("http://10.0.0.1/").await.is_err());
    }
}

#[cfg(test)]
mod timestamp_tests {
    use super::time::{civil_from_days, rfc3339_micros};
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn created_at_matches_the_upstream_isoformat_shape() {
        // `datetime.fromtimestamp(0, timezone.utc).isoformat()` is
        // "1970-01-01T00:00:00+00:00"; the MCP entry keeps microseconds, so the
        // fractional part is always present here.
        assert_eq!(
            rfc3339_micros(UNIX_EPOCH),
            "1970-01-01T00:00:00.000000+00:00"
        );
        let leap = UNIX_EPOCH + Duration::new(1_709_164_800, 123_456_000);
        assert_eq!(rfc3339_micros(leap), "2024-02-29T00:00:00.123456+00:00");
        // Last second of a non-leap year, and the first second of the next one.
        assert_eq!(
            rfc3339_micros(UNIX_EPOCH + Duration::new(1_704_067_199, 999_999_000)),
            "2023-12-31T23:59:59.999999+00:00"
        );
        assert_eq!(
            rfc3339_micros(UNIX_EPOCH + Duration::new(1_704_067_200, 0)),
            "2024-01-01T00:00:00.000000+00:00"
        );
    }

    #[test]
    fn civil_dates_cover_century_leap_rules() {
        // 2000-03-01 is cycle day 11017; 2100 is not a leap year.
        assert_eq!(civil_from_days(11_017), (2000, 3, 1));
        assert_eq!(civil_from_days(47_541), (2100, 3, 1));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        assert_eq!(civil_from_days(0), (1970, 1, 1));
    }
}

#[cfg(test)]
mod sandbox_mcp_tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn browser_error_sandbox_unavailable_maps_to_typed_backend_error() {
        let err = BackendError::from(rustscrapling_browser::BrowserError::SandboxUnavailable(
            "Chrome exited; Running as root without --no-sandbox".into(),
        ));
        assert_eq!(err.kind, "browser_sandbox_unavailable");
        assert!(err.hint.contains("--chrome-no-sandbox"));
        assert!(err.hint.contains("RUSTSCRAPLING_CHROME_NO_SANDBOX=1"));
    }

    #[test]
    fn mcp_launch_options_keep_sandbox_on_by_default_and_warn_on_opt_in() {
        let backend = RuntimeBackend::new();
        let default_args = Map::new();
        let default_launch = backend
            .build_chrome_launch_options(&default_args, Path::new("/chrome"), None)
            .unwrap();
        assert!(!default_launch.no_sandbox);
        let cli_default =
            rustscrapling_browser::chrome_launch_args(&default_launch, Path::new("/tmp/p"));
        assert!(!cli_default.iter().any(|a| a == "--no-sandbox"));

        let mut opt_in_args = Map::new();
        opt_in_args.insert("no_sandbox".into(), json!(true));
        let opt_in_launch = backend
            .build_chrome_launch_options(&opt_in_args, Path::new("/chrome"), None)
            .unwrap();
        assert!(opt_in_launch.no_sandbox);
        let cli_opt_in =
            rustscrapling_browser::chrome_launch_args(&opt_in_launch, Path::new("/tmp/p"));
        assert!(cli_opt_in.iter().any(|a| a == "--no-sandbox"));

        let rendered = render_browser_with_note(
            "<html><body>hello</body></html>",
            "https://example.com/",
            Some(200),
            &opt_in_args,
            None,
            None,
            true,
        )
        .unwrap();
        let structured = rendered.structured_content.unwrap();
        assert_eq!(
            structured["warnings"],
            json!([rustscrapling_browser::CHROME_SANDBOX_DISABLED_WARNING])
        );
    }
}
