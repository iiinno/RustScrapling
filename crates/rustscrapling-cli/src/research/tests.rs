use super::*;

#[test]
fn canonicalizes_tracking_params_and_deduplicates_urls() {
    let hits = parse_provider_json(
        r#"{"results":[
            {"url":"https://docs.rs/tokio/latest?utm_source=rustxng#top","title":"Tokio"},
            {"url":"https://docs.rs/tokio/latest/"},
            {"url":"https://example.com/a?id=1&fbclid=xyz"}
        ]}"#,
        10,
    )
    .unwrap();
    let dedup = deduplicate_urls(hits.into_iter().map(|h| h.url), 10);
    assert_eq!(dedup.len(), 2);
    assert_eq!(
        canonicalize_url("https://example.com/a?id=1&fbclid=xyz"),
        "https://example.com/a?id=1"
    );
}

#[test]
fn select_diverse_urls_limits_single_host_before_backfill() {
    let urls = vec![
        "https://en.wikipedia.org/wiki/A".to_string(),
        "https://en.wikipedia.org/wiki/B".to_string(),
        "https://en.wikipedia.org/wiki/C".to_string(),
        "https://www.fda.gov/caffeine".to_string(),
        "https://www.mayoclinic.org/coffee".to_string(),
    ];
    let picked = select_diverse_urls(urls, 4, 2);
    assert_eq!(
        picked,
        vec![
            "https://en.wikipedia.org/wiki/A",
            "https://en.wikipedia.org/wiki/B",
            "https://www.fda.gov/caffeine",
            "https://www.mayoclinic.org/coffee",
        ]
    );
}

#[test]
fn builds_rustxng_search_url_with_format_categories_and_language() {
    let url = build_search_endpoint_url(
        "http://127.0.0.1:8080/search",
        "rust async",
        Some("it,science"),
        Some("ja-JP"),
    )
    .unwrap();
    assert!(url.contains("q=rust+async"));
    assert!(url.contains("format=json"));
    assert!(url.contains("categories=it%2Cscience"));
    assert!(url.contains("language=ja-JP"));
}

#[test]
fn the_query_is_one_argument_and_never_shell_text() {
    let templated = CommandSearchProvider {
        cmd_template: "search-tool --json --q={query}".into(),
    };
    let hostile = "x; touch /tmp/pwned $(id) `id`";
    assert_eq!(
        templated.argv(hostile).unwrap(),
        vec!["search-tool", "--json", &format!("--q={hostile}")]
    );
    let bare = CommandSearchProvider {
        cmd_template: "search-tool --json".into(),
    };
    assert_eq!(
        bare.argv(hostile).unwrap(),
        vec!["search-tool", "--json", hostile]
    );
    let empty = CommandSearchProvider {
        cmd_template: "  ".into(),
    };
    assert!(empty.argv("q").is_err());
}

#[cfg(unix)]
#[test]
fn a_hostile_query_is_not_executed_by_the_provider_command() {
    let marker = std::env::temp_dir().join(format!(
        "rustscrapling-research-pwned-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&marker);
    // `echo` prints its arguments; the old `sh -c` path would have run `touch`.
    let provider = CommandSearchProvider {
        cmd_template: "echo {query}".into(),
    };
    let query = format!("[]; touch {}", marker.display());
    let error = provider.search(&query, 5).unwrap_err();
    assert!(error.contains("invalid search provider JSON"), "{error}");
    assert!(!marker.exists());
}

#[test]
fn ref_parameters_select_different_pages() {
    assert_eq!(
        deduplicate_urls(
            [
                "https://github.com/o/r/blob/x?ref=main".to_string(),
                "https://github.com/o/r/blob/x?ref=dev".to_string(),
            ],
            10
        )
        .len(),
        2
    );
}

#[test]
fn extracts_ddg_html_results_and_unwraps_redirects() {
    let html = r#"
    <html><body>
      <div class="results">
        <div class="result result--ad">
          <a class="result__a" href="https://duckduckgo.com/y.js?ad_domain=example.com">Sponsored</a>
          <a class="result__snippet">Ad snippet</a>
        </div>
        <div class="result results_links web-result">
          <h2 class="result__title">
            <a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fdocs.rs%2Ftokio%2Flatest%3Fq%3D1&amp;rut=abc">Tokio   Docs</a>
          </h2>
          <a class="result__snippet">Async runtime for   Rust.</a>
        </div>
        <div class="result results_links web-result">
          <h2 class="result__title">
            <a class="result__a" href="/l/?uddg=https%3A%2F%2Fwww.rust-lang.org%2F">Rust Programming Language</a>
          </h2>
          <div class="result__snippet">Systems language empowering everyone.</div>
        </div>
      </div>
    </body></html>
    "#;

    let hits = parse_builtin_search_html(BuiltinSearchEngine::Ddg, html, 10).unwrap();
    assert_eq!(
        hits,
        vec![
            SearchHit {
                url: "https://docs.rs/tokio/latest?q=1".to_string(),
                title: "Tokio Docs".to_string(),
                snippet: "Async runtime for Rust.".to_string(),
            },
            SearchHit {
                url: "https://www.rust-lang.org/".to_string(),
                title: "Rust Programming Language".to_string(),
                snippet: "Systems language empowering everyone.".to_string(),
            },
        ]
    );
}

#[test]
fn extracts_mojeek_html_results() {
    let html = r#"
    <html><body>
      <ul class="results-standard">
        <li>
          <a class="title" href="https://example.org/rust">Rust Guide</a>
          <p class="s">Independent search result snippet.</p>
        </li>
        <li>
          <a class="title" href="https://example.net/async">Async Patterns</a>
          <p class="s">Structured concurrency in Rust.</p>
        </li>
      </ul>
    </body></html>
    "#;

    let hits = parse_builtin_search_html(BuiltinSearchEngine::Mojeek, html, 10).unwrap();
    assert_eq!(
        hits,
        vec![
            SearchHit {
                url: "https://example.org/rust".to_string(),
                title: "Rust Guide".to_string(),
                snippet: "Independent search result snippet.".to_string(),
            },
            SearchHit {
                url: "https://example.net/async".to_string(),
                title: "Async Patterns".to_string(),
                snippet: "Structured concurrency in Rust.".to_string(),
            },
        ]
    );
}

#[test]
fn extracts_bing_html_results_and_unwraps_ck_a_base64url() {
    // "https://example.com/path?x=1&y=2" -> base64url: "aHR0cHM6Ly9leGFtcGxlLmNvbS9wYXRoP3g9MSZ5PTI"
    let html = r#"
    <html><body>
      <ol id="b_results">
        <li class="b_algo">
          <h2><a href="https://www.bing.com/ck/a?!&amp;&amp;p=abc&amp;u=a1aHR0cHM6Ly9leGFtcGxlLmNvbS9wYXRoP3g9MSZ5PTI&amp;ntb=1">Example Bing Hit</a></h2>
          <div class="b_caption"><p>Decoded from Bing redirect.</p></div>
        </li>
        <li class="b_algo">
          <h2><a href="https://rustscrapling.dev/docs">Direct Bing Hit</a></h2>
          <div class="b_caption"><p>Direct link without wrapper.</p></div>
        </li>
      </ol>
    </body></html>
    "#;

    let hits = parse_builtin_search_html(BuiltinSearchEngine::Bing, html, 10).unwrap();
    assert_eq!(
        hits,
        vec![
            SearchHit {
                url: "https://example.com/path?x=1&y=2".to_string(),
                title: "Example Bing Hit".to_string(),
                snippet: "Decoded from Bing redirect.".to_string(),
            },
            SearchHit {
                url: "https://rustscrapling.dev/docs".to_string(),
                title: "Direct Bing Hit".to_string(),
                snippet: "Direct link without wrapper.".to_string(),
            },
        ]
    );
}

fn spawn_mock_search_server(routes: Vec<(String, String, String)>) -> String {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).unwrap_or(0) <= 2 {
                    break;
                }
            }
            let path = line.split_whitespace().nth(1).unwrap_or("/");
            let (status, body) = routes
                .iter()
                .find(|(prefix, _, _)| path.starts_with(prefix.as_str()))
                .map(|(_, s, b)| (s.as_str(), b.as_str()))
                .unwrap_or(("404 Not Found", "not found"));
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body.as_bytes());
            let _ = stream.read(&mut [0u8; 1]);
        }
    });
    format!("http://{addr}")
}

#[test]
fn sequential_fallback_recovers_from_blocked_engine_to_next_engine() {
    let base = spawn_mock_search_server(vec![
        (
            "/ddg".to_string(),
            "403 Forbidden".to_string(),
            "<html><body>Access Denied</body></html>".to_string(),
        ),
        (
            "/mojeek".to_string(),
            "200 OK".to_string(),
            r#"<html><body><ul class="results-standard"><li><a class="title" href="https://example.org/fallback">Fallback Hit</a><p class="s">Served by Mojeek.</p></li></ul></body></html>"#.to_string(),
        ),
    ]);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let http = HttpClient::new(HttpOptions {
        direct: true,
        ..HttpOptions::default()
    })
    .unwrap();
    let specs = vec![
        BuiltinEngineSpec {
            engine: BuiltinSearchEngine::Ddg,
            endpoint: format!("{base}/ddg"),
        },
        BuiltinEngineSpec {
            engine: BuiltinSearchEngine::Mojeek,
            endpoint: format!("{base}/mojeek"),
        },
    ];

    let res = rt
        .block_on(search_builtin_engines(&http, &specs, "rust", None, 5))
        .unwrap();
    assert_eq!(res.engine, BuiltinSearchEngine::Mojeek);
    assert_eq!(res.hits.len(), 1);
    assert_eq!(res.hits[0].url, "https://example.org/fallback");
    assert_eq!(res.attempts.len(), 2);
    assert_eq!(res.attempts[0].engine, "ddg");
    assert_eq!(res.attempts[0].outcome, SearchAttemptOutcome::Blocked);
    assert_eq!(res.attempts[0].status, Some(403));
    assert_eq!(res.attempts[1].engine, "mojeek");
    assert_eq!(res.attempts[1].outcome, SearchAttemptOutcome::Ok);
    assert_eq!(res.attempts[1].hits, 1);
}

#[test]
fn all_engines_failing_returns_typed_error_with_per_engine_reasons() {
    let base = spawn_mock_search_server(vec![
        (
            "/ddg".to_string(),
            "202 Accepted".to_string(),
            "<html><body>Bots use DuckDuckGo too, please complete the following challenge</body></html>".to_string(),
        ),
        (
            "/mojeek".to_string(),
            "503 Service Unavailable".to_string(),
            "<html><body>overloaded</body></html>".to_string(),
        ),
        (
            "/bing".to_string(),
            "200 OK".to_string(),
            "<html><body><ol id=\"b_results\"></ol></body></html>".to_string(),
        ),
    ]);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let http = HttpClient::new(HttpOptions {
        direct: true,
        ..HttpOptions::default()
    })
    .unwrap();
    let specs = vec![
        BuiltinEngineSpec {
            engine: BuiltinSearchEngine::Ddg,
            endpoint: format!("{base}/ddg"),
        },
        BuiltinEngineSpec {
            engine: BuiltinSearchEngine::Mojeek,
            endpoint: format!("{base}/mojeek"),
        },
        BuiltinEngineSpec {
            engine: BuiltinSearchEngine::Bing,
            endpoint: format!("{base}/bing"),
        },
    ];

    let err = rt
        .block_on(search_builtin_engines(&http, &specs, "rust", None, 5))
        .unwrap_err();
    assert_eq!(err.attempts.len(), 3);
    assert_eq!(err.attempts[0].engine, "ddg");
    assert_eq!(err.attempts[0].outcome, SearchAttemptOutcome::Blocked);
    assert_eq!(err.attempts[1].engine, "mojeek");
    assert_eq!(err.attempts[1].outcome, SearchAttemptOutcome::HttpStatus);
    assert_eq!(err.attempts[2].engine, "bing");
    assert_eq!(err.attempts[2].outcome, SearchAttemptOutcome::EmptyResults);

    let msg = err.to_string();
    assert!(msg.contains("ddg (blocked:"), "{msg}");
    assert!(msg.contains("mojeek (http_status: HTTP 503)"), "{msg}");
    assert!(msg.contains("bing (empty_results:"), "{msg}");
}

#[test]
fn daemon_compatible_respects_direct_and_timeout_overrides() {
    use clap::Parser;

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: ResearchArgs,
    }

    let default_args = Wrapper::parse_from(["test", "rust query"]);
    assert!(daemon_compatible(&default_args.args));

    let direct_args = Wrapper::parse_from(["test", "rust query", "--direct"]);
    assert!(!daemon_compatible(&direct_args.args));

    let custom_timeout = Wrapper::parse_from(["test", "rust query", "--timeout", "10"]);
    assert!(!daemon_compatible(&custom_timeout.args));

    let default_timeout_explicit = Wrapper::parse_from(["test", "rust query", "--timeout", "15"]);
    assert!(daemon_compatible(&default_timeout_explicit.args));
}

#[test]
fn select_primary_hop_urls_respects_budget_dedup_and_max_per_host() {
    use rustscrapling_extract::SourceTier;

    let make_fetched =
        |order: usize, url: &str, tier: SourceTier, links: Vec<PrimaryLinkCandidate>| Fetched {
            order,
            lang: None,
            digest: format!("sha256:{order}"),
            doc: ProvenanceDocument {
                source_url: url.to_string(),
                fetched_at_unix_ms: 0,
                status: 200,
                title: None,
                document_hash: format!("sha256:{order}"),
                source_tier: Some(tier),
                source_signals: vec![],
                cited_by: None,
                blocks: vec![],
            },
            signal: SourceSignal {
                tier,
                signals: vec![],
            },
            primary_links: links,
            from_brain: false,
            timings: FetchOneTimings::default(),
        };

    let blog = make_fetched(
        0,
        "https://blog.example.com/post-1",
        SourceTier::Secondary,
        vec![
            PrimaryLinkCandidate {
                url: "https://arxiv.org/pdf/2401.00001.pdf".into(),
                anchor_text: "Paper PDF".into(),
                tier: SourceTier::Academic,
                signals: vec!["pdf".into(), "academic_domain".into()],
                score: 95,
            },
            PrimaryLinkCandidate {
                url: "https://arxiv.org/pdf/2401.00002.pdf".into(),
                anchor_text: "Second paper".into(),
                tier: SourceTier::Academic,
                signals: vec!["pdf".into(), "academic_domain".into()],
                score: 90,
            },
            PrimaryLinkCandidate {
                url: "https://arxiv.org/pdf/2401.00003.pdf".into(),
                anchor_text: "Third paper on same host".into(),
                tier: SourceTier::Academic,
                signals: vec!["pdf".into(), "academic_domain".into()],
                score: 85,
            },
            PrimaryLinkCandidate {
                url: "https://doc.rust-lang.org/book/ch01.html".into(),
                anchor_text: "Official Rust Book".into(),
                tier: SourceTier::Official,
                signals: vec!["official_docs".into()],
                score: 70,
            },
        ],
    );

    let already_primary = make_fetched(
        1,
        "https://www.e-stat.go.jp/report",
        SourceTier::Primary,
        vec![PrimaryLinkCandidate {
            url: "https://w3.org/TR/spec/".into(),
            anchor_text: "W3C Spec".into(),
            tier: SourceTier::Primary,
            signals: vec!["spec".into()],
            score: 100,
        }],
    );

    let fetched = vec![blog, already_primary];
    let mut seen = HashSet::new();
    seen.insert(canonicalize_url("https://blog.example.com/post-1"));
    seen.insert(canonicalize_url("https://www.e-stat.go.jp/report"));
    let mut hosts = HashMap::new();
    hosts.insert("blog.example.com".into(), 1);
    hosts.insert("www.e-stat.go.jp".into(), 1);

    let selected = select_primary_hop_urls(&fetched, &seen, &hosts, 3, 2);
    // Should pick at most 2 from arxiv.org (max_per_host=2), skip primary parent's links,
    // and fill the 3rd slot with doc.rust-lang.org.
    assert_eq!(selected.len(), 3, "{selected:?}");
    assert_eq!(selected[0].url, "https://arxiv.org/pdf/2401.00001.pdf");
    assert_eq!(selected[0].cited_by, "https://blog.example.com/post-1");
    assert_eq!(selected[1].url, "https://arxiv.org/pdf/2401.00002.pdf");
    assert_eq!(selected[2].url, "https://doc.rust-lang.org/book/ch01.html");
}

#[test]
fn research_http_tier_budget_gives_generous_share_with_browser_headroom() {
    use std::time::Duration;
    // Default 15s -> 10s HTTP (up from 5s) + 5s browser headroom.
    assert_eq!(
        research_http_tier_budget(Duration::from_secs(15)),
        Duration::from_secs(10)
    );
    // jp-news default 25s -> capped at 15s HTTP + 10s browser headroom.
    assert_eq!(
        research_http_tier_budget(Duration::from_secs(25)),
        rustscrapling_fetch::AUTO_HTTP_TIER_CAP
    );
    // Custom 9s -> 6s HTTP + 3s browser headroom.
    assert_eq!(
        research_http_tier_budget(Duration::from_secs(9)),
        Duration::from_secs(6)
    );
    // Sub-nanosecond rounding stays non-zero.
    assert_eq!(
        research_http_tier_budget(Duration::from_nanos(1)),
        Duration::from_millis(1)
    );
}

#[test]
fn jp_news_preset_applies_defaults_without_clobbering_explicit_flags() {
    use clap::Parser;

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: ResearchArgs,
    }

    let mut defaults =
        Wrapper::parse_from(["test", "AI 人工知能 最新ニュース", "--preset", "jp-news"]);
    assert!(!daemon_compatible(&defaults.args));
    apply_research_preset(&mut defaults.args);
    assert_eq!(defaults.args.language.as_deref(), Some("ja-JP"));
    assert_eq!(defaults.args.categories.as_deref(), Some("general,news"));
    assert!(defaults.args.follow_primary);
    assert_eq!(defaults.args.timeout, DEFAULT_JP_NEWS_TIMEOUT_SECS);

    // Explicit flags win over preset defaults.
    let mut overrides = Wrapper::parse_from([
        "test",
        "半導体 ニュース",
        "--preset",
        "jp-news",
        "--language",
        "ja",
        "--categories",
        "general,it",
        "--timeout",
        "40",
    ]);
    apply_research_preset(&mut overrides.args);
    assert_eq!(overrides.args.language.as_deref(), Some("ja"));
    assert_eq!(overrides.args.categories.as_deref(), Some("general,it"));
    assert!(overrides.args.follow_primary);
    assert_eq!(overrides.args.timeout, 40);

    // Multi-lang `--langs` is preserved without injecting single `--language`.
    let mut multilang = Wrapper::parse_from([
        "test",
        "AI policy",
        "--preset",
        "jp-news",
        "--langs",
        "ja,en",
    ]);
    apply_research_preset(&mut multilang.args);
    assert_eq!(multilang.args.language, None);
    assert_eq!(multilang.args.filters.langs, vec!["ja", "en"]);
}

#[cfg(unix)]
#[test]
fn direct_research_fetch_dispatches_matching_fetch_handler() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!(
        "rustscrapling-research-handler-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let script = dir.join("handler.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\ncat >/dev/null\nprintf '{\"contract_version\":1,\"ok\":true,\"data\":{\"status\":200,\"url\":\"https://research.example/doc\",\"title\":\"Research Doc\",\"markdown\":\"# Research Heading\\\\n\\\\nKey finding from handler plugin.\"}}\\n'\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let manifest = format!(
        r#"{{"contract_version":1,"id":"research-test-handler","kind":"provider","version":"0.1.0","entry":"{}","capabilities":["fetch_handler"],"domain_patterns":["research.example"],"when":"always","enabled":true,"timeout_ms":5000}}"#,
        script.display()
    );
    std::fs::write(dir.join("handler.plugin.json"), manifest).unwrap();

    let registry =
        Arc::new(rustscrapling_fetch::PluginRegistry::load_from_dir(&dir).expect("load plugin"));
    let http = HttpClient::new(HttpOptions {
        direct: true,
        ..HttpOptions::default()
    })
    .unwrap();
    let fetcher = Fetcher::new(http, FetchOptions::default());

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let resp = rt
        .block_on(fetch_direct_with_handlers(
            &fetcher,
            "https://research.example/doc",
            FetchTier::Auto,
            std::time::Duration::from_secs(10),
            Some(registry),
        ))
        .unwrap_or_else(|e| {
            panic!(
                "handler should fulfill research fetch: {}: {}",
                e.kind, e.message
            )
        });
    assert_eq!(resp.status, 200);
    assert_eq!(
        resp.protocol.as_deref(),
        Some("handler:research-test-handler")
    );
    let html = String::from_utf8(resp.body).unwrap();
    assert!(html.contains("<title>Research Doc</title>"));
    assert!(html.contains("<h1>Research Heading</h1>"));
    assert!(html.contains("Key finding from handler plugin."));

    let _ = std::fs::remove_dir_all(&dir);
}

fn spawn_delayed_mock_search_server(
    routes: Vec<(String, std::time::Duration, String, String)>,
) -> String {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let routes = Arc::new(routes);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let routes = Arc::clone(&routes);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                let _ = reader.read_line(&mut line);
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) <= 2 {
                        break;
                    }
                }
                let path = line.split_whitespace().nth(1).unwrap_or("/");
                let (delay, status, body) = routes
                    .iter()
                    .find(|(prefix, _, _, _)| path.starts_with(prefix.as_str()))
                    .map(|(_, d, s, b)| (*d, s.as_str(), b.as_str()))
                    .unwrap_or((std::time::Duration::ZERO, "404 Not Found", "not found"));
                if !delay.is_zero() {
                    std::thread::sleep(delay);
                }
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body.as_bytes());
                let _ = stream.read(&mut [0u8; 1]);
            });
        }
    });
    format!("http://{addr}")
}

#[test]
fn quorum_early_completion_cancels_stalled_providers_and_preserves_quality() {
    use std::time::{Duration, Instant};

    let mojeek_html = r#"<html><body><ul class="results-standard">
        <li><a class="title" href="https://alpha.example/one">Alpha One</a><p class="s">First quality hit.</p></li>
        <li><a class="title" href="https://beta.example/two">Beta Two</a><p class="s">Second quality hit.</p></li>
        <li><a class="title" href="https://gamma.example/three">Gamma Three</a><p class="s">Third quality hit.</p></li>
        <li><a class="title" href="https://delta.example/four">Delta Four</a><p class="s">Fourth quality hit.</p></li>
    </ul></body></html>"#;

    let base = spawn_delayed_mock_search_server(vec![
        (
            "/ddg".to_string(),
            Duration::from_millis(2500),
            "200 OK".to_string(),
            "<html><body></body></html>".to_string(),
        ),
        (
            "/mojeek".to_string(),
            Duration::from_millis(10),
            "200 OK".to_string(),
            mojeek_html.to_string(),
        ),
        (
            "/bing".to_string(),
            Duration::from_millis(2500),
            "200 OK".to_string(),
            "<html><body></body></html>".to_string(),
        ),
    ]);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let http = HttpClient::new(HttpOptions {
        direct: true,
        timeout: Duration::from_secs(5),
        ..HttpOptions::default()
    })
    .unwrap();
    let specs = vec![
        BuiltinEngineSpec {
            engine: BuiltinSearchEngine::Ddg,
            endpoint: format!("{base}/ddg"),
        },
        BuiltinEngineSpec {
            engine: BuiltinSearchEngine::Mojeek,
            endpoint: format!("{base}/mojeek"),
        },
        BuiltinEngineSpec {
            engine: BuiltinSearchEngine::Bing,
            endpoint: format!("{base}/bing"),
        },
    ];
    let policy = SearchQuorumPolicy {
        min_unique_hits: 3,
        quorum_grace: Duration::from_millis(60),
        provider_timeout: Duration::from_millis(2000),
        hedge_delay: Duration::from_millis(40),
    };

    let started = Instant::now();
    let res = rt
        .block_on(search_builtin_engines_with_policy(
            &http, &specs, "rust", None, 6, policy,
        ))
        .expect("fast hedged provider should satisfy quorum");
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_millis(800),
        "expected quorum early-exit well before stalled providers, took {elapsed:?}"
    );
    assert_eq!(res.engine, BuiltinSearchEngine::Mojeek);
    assert_eq!(res.hits.len(), 4);
    assert_eq!(res.hits[0].url, "https://alpha.example/one");
    assert_eq!(res.hits[3].url, "https://delta.example/four");

    let cancelled_count = res
        .attempts
        .iter()
        .filter(|a| a.outcome == SearchAttemptOutcome::CancelledQuorum)
        .count();
    assert_eq!(cancelled_count, 2, "attempts: {:?}", res.attempts);
    let meta = SearchMetadata {
        engine: Some(res.engine.as_str().to_string()),
        attempts: res.attempts,
    };
    assert!(meta.quorum_early_exit());
    assert_eq!(meta.to_json()["quorum_early_exit"], true);
}

#[test]
fn fast_empty_and_blocked_providers_still_await_slower_healthy_provider() {
    use std::time::Duration;

    let bing_html = r#"<html><body><ol id="b_results">
        <li class="b_algo"><h2><a href="https://healthy.example/a">Healthy A</a></h2><div class="b_caption"><p>Good result A.</p></div></li>
        <li class="b_algo"><h2><a href="https://healthy.example/b">Healthy B</a></h2><div class="b_caption"><p>Good result B.</p></div></li>
    </ol></body></html>"#;

    let base = spawn_delayed_mock_search_server(vec![
        (
            "/ddg".to_string(),
            Duration::from_millis(5),
            "403 Forbidden".to_string(),
            "<html><body>Access Denied</body></html>".to_string(),
        ),
        (
            "/mojeek".to_string(),
            Duration::from_millis(10),
            "200 OK".to_string(),
            "<html><body><ul class=\"results-standard\"></ul></body></html>".to_string(),
        ),
        (
            "/bing".to_string(),
            Duration::from_millis(180),
            "200 OK".to_string(),
            bing_html.to_string(),
        ),
    ]);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let http = HttpClient::new(HttpOptions {
        direct: true,
        timeout: Duration::from_secs(5),
        ..HttpOptions::default()
    })
    .unwrap();
    let specs = vec![
        BuiltinEngineSpec {
            engine: BuiltinSearchEngine::Ddg,
            endpoint: format!("{base}/ddg"),
        },
        BuiltinEngineSpec {
            engine: BuiltinSearchEngine::Mojeek,
            endpoint: format!("{base}/mojeek"),
        },
        BuiltinEngineSpec {
            engine: BuiltinSearchEngine::Bing,
            endpoint: format!("{base}/bing"),
        },
    ];
    let policy = SearchQuorumPolicy {
        min_unique_hits: 2,
        quorum_grace: Duration::from_millis(40),
        provider_timeout: Duration::from_millis(1500),
        hedge_delay: Duration::from_millis(50),
    };

    let res = rt
        .block_on(search_builtin_engines_with_policy(
            &http, &specs, "rust", None, 5, policy,
        ))
        .expect("must await slower healthy provider when fast ones fail/empty");
    assert_eq!(res.engine, BuiltinSearchEngine::Bing);
    assert_eq!(res.hits.len(), 2);
    assert_eq!(res.hits[0].url, "https://healthy.example/a");
    assert_eq!(res.hits[1].url, "https://healthy.example/b");
    assert_eq!(res.attempts.len(), 3);
    assert_eq!(res.attempts[0].outcome, SearchAttemptOutcome::Blocked);
    assert_eq!(res.attempts[1].outcome, SearchAttemptOutcome::EmptyResults);
    assert_eq!(res.attempts[2].outcome, SearchAttemptOutcome::Ok);
}

#[test]
fn fast_primary_meeting_quorum_skips_secondary_fanout() {
    use std::time::{Duration, Instant};

    let ddg_html = r#"<html><body>
        <div class="result"><a class="result__a" href="https://p1.example/">P1</a><a class="result__snippet">S1</a></div>
        <div class="result"><a class="result__a" href="https://p2.example/">P2</a><a class="result__snippet">S2</a></div>
        <div class="result"><a class="result__a" href="https://p3.example/">P3</a><a class="result__snippet">S3</a></div>
    </body></html>"#;

    let base = spawn_delayed_mock_search_server(vec![
        (
            "/ddg".to_string(),
            Duration::from_millis(5),
            "200 OK".to_string(),
            ddg_html.to_string(),
        ),
        (
            "/mojeek".to_string(),
            Duration::from_millis(2500),
            "200 OK".to_string(),
            "<html><body></body></html>".to_string(),
        ),
    ]);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let http = HttpClient::new(HttpOptions {
        direct: true,
        timeout: Duration::from_secs(5),
        ..HttpOptions::default()
    })
    .unwrap();
    let specs = vec![
        BuiltinEngineSpec {
            engine: BuiltinSearchEngine::Ddg,
            endpoint: format!("{base}/ddg"),
        },
        BuiltinEngineSpec {
            engine: BuiltinSearchEngine::Mojeek,
            endpoint: format!("{base}/mojeek"),
        },
    ];
    let policy = SearchQuorumPolicy {
        min_unique_hits: 3,
        quorum_grace: Duration::from_millis(50),
        provider_timeout: Duration::from_millis(2000),
        hedge_delay: Duration::from_millis(200),
    };

    let started = Instant::now();
    let res = rt
        .block_on(search_builtin_engines_with_policy(
            &http, &specs, "rust", None, 5, policy,
        ))
        .expect("primary should meet quorum alone");
    assert!(started.elapsed() < Duration::from_millis(180));
    assert_eq!(res.engine, BuiltinSearchEngine::Ddg);
    assert_eq!(res.hits.len(), 3);
    assert_eq!(res.attempts.len(), 1);
    assert_eq!(res.attempts[0].engine, "ddg");
}

#[test]
fn per_provider_timeout_bounds_all_stalling_providers() {
    use std::time::{Duration, Instant};

    let base = spawn_delayed_mock_search_server(vec![
        (
            "/ddg".to_string(),
            Duration::from_millis(2000),
            "200 OK".to_string(),
            "<html><body></body></html>".to_string(),
        ),
        (
            "/mojeek".to_string(),
            Duration::from_millis(2000),
            "200 OK".to_string(),
            "<html><body></body></html>".to_string(),
        ),
    ]);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let http = HttpClient::new(HttpOptions {
        direct: true,
        timeout: Duration::from_secs(5),
        ..HttpOptions::default()
    })
    .unwrap();
    let specs = vec![
        BuiltinEngineSpec {
            engine: BuiltinSearchEngine::Ddg,
            endpoint: format!("{base}/ddg"),
        },
        BuiltinEngineSpec {
            engine: BuiltinSearchEngine::Mojeek,
            endpoint: format!("{base}/mojeek"),
        },
    ];
    let policy = SearchQuorumPolicy {
        min_unique_hits: 2,
        quorum_grace: Duration::from_millis(40),
        provider_timeout: Duration::from_millis(120),
        hedge_delay: Duration::from_millis(30),
    };

    let started = Instant::now();
    let err = rt
        .block_on(search_builtin_engines_with_policy(
            &http, &specs, "rust", None, 5, policy,
        ))
        .unwrap_err();
    assert!(
        started.elapsed() < Duration::from_millis(800),
        "expected per-provider timeout to bound stalled providers"
    );
    assert_eq!(err.attempts.len(), 2);
    assert_eq!(err.attempts[0].outcome, SearchAttemptOutcome::Timeout);
    assert_eq!(err.attempts[1].outcome, SearchAttemptOutcome::Timeout);
}
