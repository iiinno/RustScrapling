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

#[test]
#[ignore]
fn research_perf_bench() {
    use crate::research_filters::{
        append_time_range_param, parse_metadata_timestamp, select_multilang_urls,
        ResearchFilterArgs, ResolvedResearchFilters,
    };
    use std::hint::black_box;
    use std::time::Instant;

    // ------------------------------------------------------------------
    // (a) URL canonicalization + dedup + domain-cap filtering (5,000 URLs)
    // ------------------------------------------------------------------
    let mut raw_urls_5k: Vec<String> = Vec::with_capacity(5_000);
    for i in 0..5_000usize {
        let domain_idx = i % 150;
        let page_idx = if i % 4 == 0 { i / 4 } else { i };
        let url = match i % 5 {
            0 => format!(
                "https://Docs.Example{domain_idx}.ORG/guide/item-{page_idx}/?utm_source=rustxng&utm_medium=web&page=2#section-{i}"
            ),
            1 => format!(
                "https://news{domain_idx}.example.com/2026/06/article-{page_idx}?id={page_idx}&fbclid=abc123xyz&ref=main"
            ),
            2 => format!(
                "https://api.service{domain_idx}.io:443/v2/records/{page_idx}/?gclid=gg999"
            ),
            3 => format!(
                "https://blog{domain_idx}.example.net/posts/{page_idx}/"
            ),
            _ => format!(
                "https://repo{domain_idx}.github.io/docs/spec-{page_idx}.pdf?lang=en&utm_campaign=search#top"
            ),
        };
        raw_urls_5k.push(url);
    }

    let filter_args = ResearchFilterArgs {
        site: vec![
            "example0.org".into(),
            "example.com".into(),
            "example.net".into(),
            "github.io".into(),
            "service1.io".into(),
        ],
        exclude_site: vec!["news1.example.com".into(), "blog2.example.net".into()],
        filetype: Some("pdf".into()),
        since: Some("30d".into()),
        before: Some("2026-06-30".into()),
        ..ResearchFilterArgs::default()
    };
    let filters = ResolvedResearchFilters::resolve_at(&filter_args, 1_781_000_000).unwrap();

    // Warmup
    let _ = black_box(select_diverse_urls(raw_urls_5k.clone(), 500, 2));

    let iters_a = 10;
    let t0 = Instant::now();
    for _ in 0..iters_a {
        let mut count = 0usize;
        for u in &raw_urls_5k {
            count += canonicalize_url(black_box(u)).len();
        }
        black_box(count);
    }
    let canon_us = t0.elapsed().as_secs_f64() * 1e6 / iters_a as f64;

    let t0 = Instant::now();
    for _ in 0..iters_a {
        let out = select_diverse_urls(black_box(raw_urls_5k.clone()), 500, 2);
        black_box(out);
    }
    let diverse_us = t0.elapsed().as_secs_f64() * 1e6 / iters_a as f64;

    let buckets_5k = vec![
        ("en".to_string(), raw_urls_5k[0..1700].to_vec()),
        ("ja".to_string(), raw_urls_5k[1700..3400].to_vec()),
        ("zh".to_string(), raw_urls_5k[3400..5000].to_vec()),
    ];
    let t0 = Instant::now();
    for _ in 0..iters_a {
        let out = select_multilang_urls(black_box(buckets_5k.clone()), 500, 2);
        black_box(out);
    }
    let multilang_us = t0.elapsed().as_secs_f64() * 1e6 / iters_a as f64;

    let t0 = Instant::now();
    for _ in 0..iters_a {
        let mut ok_count = 0usize;
        for u in &raw_urls_5k {
            if filters.check_site(black_box(u)).is_ok() {
                ok_count += 1;
            }
            if filters
                .check_filetype(black_box(u), Some("text/html; charset=utf-8"), false)
                .is_ok()
            {
                ok_count += 1;
            }
        }
        black_box(ok_count);
    }
    let site_ft_us = t0.elapsed().as_secs_f64() * 1e6 / iters_a as f64;

    // ------------------------------------------------------------------
    // (b) Ranking, recency/date scoring & snippet/block scanning (2,000 items)
    // ------------------------------------------------------------------
    let mut fetched_2k: Vec<Fetched> = Vec::with_capacity(200);
    for i in 0..200usize {
        let mut primary_links = Vec::with_capacity(10);
        for j in 0..10usize {
            let idx = i * 10 + j;
            primary_links.push(PrimaryLinkCandidate {
                url: format!(
                    "https://primary{}.example.org/paper-{idx}?utm_source=ref#sec",
                    idx % 80
                ),
                anchor_text: format!("Paper {idx}"),
                tier: rustscrapling_extract::SourceTier::Academic,
                signals: vec!["citation".to_string()],
                score: ((idx * 37) % 100) as u32 + 1,
            });
        }
        fetched_2k.push(Fetched {
            order: i,
            lang: None,
            digest: format!("d{i}"),
            doc: ProvenanceDocument {
                source_url: format!("https://secondary{i}.example.com/article"),
                fetched_at_unix_ms: 1_780_000_000_000,
                status: 200,
                title: Some(format!("Article {i}")),
                document_hash: format!("h{i}"),
                source_tier: None,
                source_signals: Vec::new(),
                cited_by: None,
                blocks: Vec::new(),
            },
            signal: SourceSignal {
                tier: rustscrapling_extract::SourceTier::Secondary,
                signals: Vec::new(),
            },
            primary_links,
            timings: FetchOneTimings::default(),
        });
    }
    let fetched_url_set: HashSet<String> = (0..50)
        .map(|i| format!("https://primary{i}.example.org/paper-{i}"))
        .collect();
    let host_counts: HashMap<String, usize> = HashMap::new();

    let iters_b = 20;
    let t0 = Instant::now();
    for _ in 0..iters_b {
        let hops = select_primary_hop_urls(
            black_box(&fetched_2k),
            black_box(&fetched_url_set),
            black_box(&host_counts),
            50,
            2,
        );
        black_box(hops);
    }
    let hop_rank_us = t0.elapsed().as_secs_f64() * 1e6 / iters_b as f64;

    let dates_2k: Vec<String> = (0..2_000usize)
        .map(|i| match i % 4 {
            0 => format!("2026-06-{:02}T12:30:45+09:00", (i % 28) + 1),
            1 => format!("Wed, {:02} Jun 2026 08:45:00 GMT", (i % 28) + 1),
            2 => format!("2026-05-{:02}", (i % 28) + 1),
            _ => format!("Sun Jun {:2} 08:49:37 2026", (i % 28) + 1),
        })
        .collect();
    let t0 = Instant::now();
    for _ in 0..iters_b {
        let mut ok = 0usize;
        for d in &dates_2k {
            if parse_metadata_timestamp(black_box(d)).is_some() {
                ok += 1;
            }
        }
        black_box(ok);
    }
    let date_parse_us = t0.elapsed().as_secs_f64() * 1e6 / iters_b as f64;

    let snippets_2k: Vec<String> = (0..2_000usize)
        .map(|i| {
            format!(
                "  Rust   async\truntime   benchmark  result #{i}\n   with   multiple   spaces  and   clean HTML body text <div><span>payload {i}</span></div>  "
            )
        })
        .collect();
    let t0 = Instant::now();
    for _ in 0..iters_b {
        let mut total = 0usize;
        for s in &snippets_2k {
            total += normalize_ws(black_box(s)).len();
            if detect_block_reason(200, black_box(s)).is_some() {
                total += 1;
            }
        }
        black_box(total);
    }
    let snippet_block_us = t0.elapsed().as_secs_f64() * 1e6 / iters_b as f64;

    // ------------------------------------------------------------------
    // (c) Provider JSON / HTML parsing + redirect unwrapping + query norm
    // ------------------------------------------------------------------
    let mut searx_json =
        String::from(r#"{"query":"rust async","number_of_results":100,"results":["#);
    for i in 0..100usize {
        if i > 0 {
            searx_json.push(',');
        }
        searx_json.push_str(&format!(
            r#"{{"url":"https://docs.example{}.org/rust/page-{i}?utm_source=searx","title":"Rust Async Guide {i}","content":"Detailed guide to Tokio and async Rust runtime internals number {i}.","engines":["google","duckduckgo","brave"],"positions":[1,2,3],"score":12.5,"category":"general","template":"default.html","publishedDate":"2026-06-10T00:00:00Z","parsed_url":["https","docs.example{}.org","/rust/page-{i}","","",""]}}"#,
            i % 20,
            i % 20
        ));
    }
    searx_json.push_str("]}");

    let iters_c = 100;
    let t0 = Instant::now();
    for _ in 0..iters_c {
        let hits = parse_provider_json(black_box(&searx_json), 20).unwrap();
        black_box(hits);
    }
    let json_parse_us = t0.elapsed().as_secs_f64() * 1e6 / iters_c as f64;

    let mut ddg_html = String::from("<html><body><div class=\"results\">");
    for i in 0..30usize {
        if i % 6 == 0 {
            ddg_html.push_str("<div class=\"result result--ad\"><a class=\"result__a\" href=\"https://duckduckgo.com/y.js?ad=1\">Ad</a><a class=\"result__snippet\">Sponsored</a></div>");
        }
        ddg_html.push_str(&format!(
            "<div class=\"result\"><h2 class=\"result__title\"><a class=\"result__a\" href=\"//duckduckgo.com/l/?uddg=https%3A%2F%2Fdocs.rs%2Ftokio%2Flatest%2Fitem-{i}%3Futm_source%3Dddg&amp;rut=abc\">Tokio   Doc   {i}</a></h2><a class=\"result__snippet\">Async   runtime   snippet   for   item   {i}.</a></div>"
        ));
    }
    ddg_html.push_str("</div></body></html>");

    let mut bing_html = String::from("<html><body><ol id=\"b_results\">");
    for i in 0..30usize {
        // Base64url of "https://example.org/bing-hit"
        bing_html.push_str(&format!(
            "<li class=\"b_algo\"><h2><a href=\"https://www.bing.com/ck/a?u=a1aHR0cHM6Ly9leGFtcGxlLm9yZy9iaW5nLWhpdA&amp;ntb=1&amp;id={i}\">Bing   Hit   {i}</a></h2><div class=\"b_caption\"><p>Structured   concurrency   result   {i}.</p></div></li>"
        ));
    }
    bing_html.push_str("</ol></body></html>");

    let iters_html = 50;
    let t0 = Instant::now();
    for _ in 0..iters_html {
        let h1 =
            parse_builtin_search_html(BuiltinSearchEngine::Ddg, black_box(&ddg_html), 20).unwrap();
        let h2 = parse_builtin_search_html(BuiltinSearchEngine::Bing, black_box(&bing_html), 20)
            .unwrap();
        black_box((h1, h2));
    }
    let html_parse_us = t0.elapsed().as_secs_f64() * 1e6 / iters_html as f64;

    let hrefs_2k: Vec<String> = (0..2_000usize)
        .map(|i| match i % 3 {
            0 => format!("//duckduckgo.com/l/?uddg=https%3A%2F%2Fdocs.rs%2Fcrate%2F{i}&rut=xyz"),
            1 => "https://www.bing.com/ck/a?u=a1aHR0cHM6Ly9leGFtcGxlLm9yZy9iaW5nLWhpdA&ntb=1"
                .to_string(),
            _ => format!("https://rust-lang.org/learn/item-{i}"),
        })
        .collect();
    let t0 = Instant::now();
    for _ in 0..iters_b {
        let mut n = 0usize;
        for (i, href) in hrefs_2k.iter().enumerate() {
            let eng = match i % 3 {
                0 => BuiltinSearchEngine::Ddg,
                1 => BuiltinSearchEngine::Bing,
                _ => BuiltinSearchEngine::Mojeek,
            };
            if unwrap_search_redirect_url(eng, black_box(href)).is_some() {
                n += 1;
            }
        }
        let q = filters.build_provider_query(black_box("rust async runtime performance"));
        let u = build_search_endpoint_url(
            "http://127.0.0.1:19104/search",
            &q,
            Some("general,it"),
            Some("en-US"),
        )
        .unwrap();
        let u2 = append_time_range_param(&u, filters.time_range).unwrap();
        black_box((n, u2));
    }
    let unwrap_qnorm_us = t0.elapsed().as_secs_f64() * 1e6 / iters_b as f64;

    println!("=== RESEARCH PERF BENCH (release) ===");
    println!(
        "(a1) canonicalize_url x5000:           {canon_us:>10.1} us ({:.3} us/op)",
        canon_us / 5000.0
    );
    println!(
        "(a2) select_diverse_urls x5000:        {diverse_us:>10.1} us ({:.3} us/op)",
        diverse_us / 5000.0
    );
    println!(
        "(a3) select_multilang_urls x5000:      {multilang_us:>10.1} us ({:.3} us/op)",
        multilang_us / 5000.0
    );
    println!(
        "(a4) check_site+check_filetype x5000:  {site_ft_us:>10.1} us ({:.3} us/op)",
        site_ft_us / 5000.0
    );
    println!(
        "(b1) select_primary_hop_urls x2000:    {hop_rank_us:>10.1} us ({:.3} us/op)",
        hop_rank_us / 2000.0
    );
    println!(
        "(b2) parse_metadata_timestamp x2000:   {date_parse_us:>10.1} us ({:.3} us/op)",
        date_parse_us / 2000.0
    );
    println!(
        "(b3) normalize_ws+detect_block x2000:  {snippet_block_us:>10.1} us ({:.3} us/op)",
        snippet_block_us / 2000.0
    );
    println!(
        "(c1) parse_provider_json 100-hit:      {json_parse_us:>10.1} us ({:.3} us/op)",
        json_parse_us
    );
    println!(
        "(c2) parse_builtin_search_html DDG+B:  {html_parse_us:>10.1} us ({:.3} us/op)",
        html_parse_us
    );
    println!(
        "(c3) unwrap_redirect+query_norm x2000: {unwrap_qnorm_us:>10.1} us ({:.3} us/op)",
        unwrap_qnorm_us / 2000.0
    );
}

#[test]
fn parses_arxiv_atom_xml_and_normalizes_https() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
    <feed xmlns="http://www.w3.org/2005/Atom">
      <entry>
        <id>http://arxiv.org/abs/2501.12345v1</id>
        <title>Progressive Context Compression &amp; Swarm Retrieval</title>
        <summary>  We propose a 3-layer progressive context compression architecture for AI agents.  </summary>
      </entry>
      <entry>
        <id>https://arxiv.org/abs/2501.67890v2</id>
        <title>BM25 + SimHash Evidence Cards</title>
        <summary>Zero-hallucination verbatim evidence extraction.</summary>
      </entry>
    </feed>"#;
    let hits = parse_arxiv_atom_xml(xml, 10).unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].url, "https://arxiv.org/abs/2501.12345v1");
    assert_eq!(
        hits[0].title,
        "Progressive Context Compression & Swarm Retrieval"
    );
    assert!(hits[0].snippet.contains("3-layer progressive"));
}

#[test]
fn parses_openalex_and_crossref_works_json() {
    let openalex = r#"{
      "results": [
        {
          "id": "https://openalex.org/W123",
          "doi": "https://doi.org/10.1000/test1",
          "title": "Large-Scale Research OS",
          "publication_year": 2026,
          "open_access": { "oa_url": "https://arxiv.org/pdf/2601.00001.pdf" },
          "abstract_inverted_index": { "Multi-engine": [0], "swarm": [1], "retrieval": [2] }
        }
      ]
    }"#;
    let oa_hits = parse_openalex_works_json(openalex, 5).unwrap();
    assert_eq!(oa_hits.len(), 1);
    assert_eq!(oa_hits[0].url, "https://arxiv.org/pdf/2601.00001.pdf");
    assert_eq!(oa_hits[0].snippet, "Multi-engine swarm retrieval");

    let crossref = r#"{
      "message": {
        "items": [
          {
            "DOI": "10.1145/1234567",
            "title": ["Zero-Copy Web Extraction"],
            "abstract": "<jats:p>Fast deterministic extraction in Rust.</jats:p>",
            "container-title": ["SIGIR"]
          }
        ]
      }
    }"#;
    let cr_hits = parse_crossref_works_json(crossref, 5).unwrap();
    assert_eq!(cr_hits.len(), 1);
    assert_eq!(cr_hits[0].url, "https://doi.org/10.1145/1234567");
    assert_eq!(cr_hits[0].title, "Zero-Copy Web Extraction");
    assert_eq!(cr_hits[0].snippet, "Fast deterministic extraction in Rust.");
}

#[test]
fn parses_wikipedia_opensearch_rest_and_hn_algolia_json() {
    let wiki_os = r#"["Rust", ["Rust (programming language)"], ["Systems language"], ["https://en.wikipedia.org/wiki/Rust_(programming_language)"]]"#;
    let w_hits = parse_wikipedia_search_json(wiki_os, 5).unwrap();
    assert_eq!(w_hits.len(), 1);
    assert_eq!(
        w_hits[0].url,
        "https://en.wikipedia.org/wiki/Rust_(programming_language)"
    );

    let wiki_rest =
        r#"{"pages":[{"key":"Okapi_BM25","title":"Okapi BM25","description":"Ranking function"}]}"#;
    let r_hits = parse_wikipedia_search_json(wiki_rest, 5).unwrap();
    assert_eq!(r_hits.len(), 1);
    assert_eq!(r_hits[0].url, "https://en.wikipedia.org/wiki/Okapi_BM25");

    let hn = r#"{
      "hits": [
        {
          "title": "Show HN: RustScrapling 3-Layer Compression",
          "url": "https://github.com/iiinno/RustScrapling",
          "objectID": "99999",
          "points": 342,
          "num_comments": 88
        },
        {
          "title": "Ask HN: Best local search engines?",
          "url": null,
          "objectID": "88888",
          "points": 120,
          "num_comments": 55
        }
      ]
    }"#;
    let hn_hits = parse_hn_algolia_json(hn, 5).unwrap();
    assert_eq!(hn_hits.len(), 2);
    assert_eq!(hn_hits[0].url, "https://github.com/iiinno/RustScrapling");
    assert!(hn_hits[0].snippet.contains("342 points"));
    assert_eq!(hn_hits[1].url, "https://news.ycombinator.com/item?id=88888");
}

#[test]
fn build_swarm_leg_url_routes_wikipedia_by_language() {
    let ja_url = build_swarm_leg_url(
        BuiltinSearchEngine::Wikipedia,
        BuiltinSearchEngine::Wikipedia.default_endpoint(),
        "量子計算",
        Some("ja-JP,ja;q=0.9"),
        5,
    )
    .unwrap();
    assert!(ja_url.starts_with("https://ja.wikipedia.org/w/api.php?"));
    assert!(ja_url.contains("action=opensearch"));
}

#[test]
fn authority_diverse_ranking_boosts_primary_sources_and_penalizes_seo_duplicates() {
    let inputs = vec![
        AuthorityUrlInput {
            url: "https://www.geeksforgeeks.org/top-10-rust-async-tips/".into(),
            title: "Top 10 Rust Async Tips You Need to Know".into(),
            snippet: "SEO listicle".into(),
            original_rank: 0,
        },
        AuthorityUrlInput {
            url: "https://blog-a.example/rust-async-runtime-benchmark-comparison".into(),
            title: "Rust Async Runtime Benchmark Comparison Complete Guide".into(),
            snippet: "Blog A".into(),
            original_rank: 1,
        },
        AuthorityUrlInput {
            url: "https://blog-b.example/rust-async-runtime-benchmark-comparison".into(),
            title: "Rust Async Runtime Benchmark Comparison Complete Guide".into(),
            snippet: "Syndicated clone of Blog A".into(),
            original_rank: 2,
        },
        AuthorityUrlInput {
            url: "https://arxiv.org/abs/2501.00042".into(),
            title: "Work-Stealing Async Schedulers in Systems Languages".into(),
            snippet: "Primary academic paper".into(),
            original_rank: 3,
        },
        AuthorityUrlInput {
            url: "https://docs.rs/tokio/latest/tokio/".into(),
            title: "Tokio Official Documentation".into(),
            snippet: "Official docs".into(),
            original_rank: 4,
        },
        AuthorityUrlInput {
            url: "https://github.com/tokio-rs/tokio".into(),
            title: "tokio-rs/tokio".into(),
            snippet: "Source repository".into(),
            original_rank: 5,
        },
    ];

    let cfg = AuthorityRankConfig {
        limit: 4,
        max_per_host: 1,
        ..AuthorityRankConfig::default()
    };
    let ranked = select_authority_diverse_urls(inputs, &cfg);
    assert_eq!(ranked.len(), 4);

    // Top 3 must be the 3 primary tiers (Academic, OfficialDocs, CodeRepo) in diverse domains!
    let top3_urls: Vec<&str> = ranked[..3].iter().map(|r| r.url.as_str()).collect();
    assert!(top3_urls.contains(&"https://arxiv.org/abs/2501.00042"));
    assert!(top3_urls.contains(&"https://docs.rs/tokio/latest/tokio/"));
    assert!(top3_urls.contains(&"https://github.com/tokio-rs/tokio"));

    // SEO listicle farm & duplicate clone must be excluded from top 4.
    assert!(!ranked.iter().any(|r| r.url.contains("geeksforgeeks.org")));
    assert!(!ranked.iter().any(|r| r.url.contains("blog-b.example")));
}

#[test]
fn swarm_streaming_early_return_cancels_slow_straggler_leg() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        let fast_arxiv = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fast_arxiv_addr = fast_arxiv.local_addr().unwrap();
        let fast_hn = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fast_hn_addr = fast_hn.local_addr().unwrap();
        let slow_wiki = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let slow_wiki_addr = slow_wiki.local_addr().unwrap();

        tokio::spawn(async move {
            if let Ok((mut sock, _)) = fast_arxiv.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let body = r#"<feed><entry><id>https://arxiv.org/abs/2501.11111</id><title>Paper 1</title><summary>Abstract 1</summary></entry><entry><id>https://arxiv.org/abs/2501.22222</id><title>Paper 2</title><summary>Abstract 2</summary></entry></feed>"#;
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/atom+xml\r\nContent-Length: {}\r\n\r\n{}", body.len(), body);
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = fast_hn.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"hits":[{"title":"Repo 1","url":"https://github.com/org/repo1","objectID":"1","points":100,"num_comments":20},{"title":"Docs 1","url":"https://docs.rs/crate1","objectID":"2","points":80,"num_comments":10}]}"#;
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body);
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = slow_wiki.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]").await;
            }
        });

        let http = HttpClient::new(HttpOptions {
            direct: true,
            block_internal_destinations: false,
            timeout: std::time::Duration::from_secs(5),
            ..HttpOptions::default()
        })
        .unwrap();

        let specs = vec![
            BuiltinEngineSpec {
                engine: BuiltinSearchEngine::Arxiv,
                endpoint: format!("http://{fast_arxiv_addr}/query"),
            },
            BuiltinEngineSpec {
                engine: BuiltinSearchEngine::HackerNews,
                endpoint: format!("http://{fast_hn_addr}/search"),
            },
            BuiltinEngineSpec {
                engine: BuiltinSearchEngine::Wikipedia,
                endpoint: format!("http://{slow_wiki_addr}/api.php"),
            },
        ];

        let policy = SwarmPolicy {
            per_leg_timeout: std::time::Duration::from_secs(3),
            min_unique_hits: 3,
            min_primary_hits: 2,
            quorum_grace: std::time::Duration::from_millis(50),
            overall_timeout: std::time::Duration::from_secs(4),
        };

        let mut streamed_legs = Vec::new();
        let started = std::time::Instant::now();
        let res = search_swarm_engines_streaming(
            &http,
            &specs,
            "rust compression",
            None,
            6,
            policy,
            |update| streamed_legs.push((update.engine, update.hits.len())),
        )
        .await
        .unwrap();
        let elapsed_ms = started.elapsed().as_millis();

        assert!(
            elapsed_ms < 1500,
            "swarm should early-return well before 5s straggler, took {elapsed_ms}ms"
        );
        assert!(streamed_legs.len() >= 2);
        assert!(res.hits.len() >= 3);
        assert!(res
            .attempts
            .iter()
            .any(|a| a.engine == "wikipedia" && a.outcome == SearchAttemptOutcome::CancelledQuorum));
    });
}

#[test]
fn benchmark_swarm_authority_ranking_500_candidates() {
    let mut candidates = Vec::with_capacity(500);
    let domains = [
        ("arxiv.org", "abs/2501."),
        ("docs.rs", "crate-"),
        ("github.com", "org/repo-"),
        ("www.reuters.com", "tech/article-"),
        ("news.ycombinator.com", "item?id="),
        ("www.geeksforgeeks.org", "top-10-guide-"),
        ("blog.example.org", "post-"),
    ];
    for i in 0..500usize {
        let (dom, prefix) = domains[i % domains.len()];
        let title = if dom == "www.geeksforgeeks.org" {
            format!("Top 10 Rust Async Guide #{i}")
        } else if i % 15 == 0 {
            "Syndicated Rust Async Runtime Benchmark Comparison Guide".to_string()
        } else {
            format!("Primary Research Paper & Specification #{i} on Progressive Compression")
        };
        candidates.push(AuthorityUrlInput {
            url: format!("https://{dom}/{prefix}{i}"),
            title,
            snippet: format!("Snippet for candidate {i}"),
            original_rank: i,
        });
    }

    let cfg = AuthorityRankConfig {
        limit: 20,
        max_per_host: 2,
        ..AuthorityRankConfig::default()
    };

    let t0 = std::time::Instant::now();
    let iters = 50usize;
    let mut last_selected = Vec::new();
    for _ in 0..iters {
        last_selected = select_authority_diverse_urls(candidates.clone(), &cfg);
    }
    let avg_us = t0.elapsed().as_secs_f64() * 1e6 / iters as f64;

    assert_eq!(last_selected.len(), 20);
    let unique_hosts: HashSet<&str> = last_selected.iter().map(|s| s.host.as_str()).collect();
    assert!(unique_hosts.len() >= 5);
    eprintln!(
        "BENCH_SWARM_AUTHORITY_500: selected={} unique_hosts={} avg_us={:.1}",
        last_selected.len(),
        unique_hosts.len(),
        avg_us
    );
}

#[test]
fn citations_preserve_inline_links_and_canonical_ids_in_jsonl_and_md() {
    use rustscrapling_dom::html5_backend::{parse_html as parse_html5, Html5Options};
    use rustscrapling_extract::{
        extract_primary_links_from_dom, extract_with_provenance, sha256_digest, ProvenanceMeta,
    };

    let url = "https://arxiv.org/abs/2401.12345v2";
    let html = r#"<!doctype html>
<html>
<head>
  <title>Sub-Second Web Research Pipelines</title>
  <meta name="citation_doi" content="10.1145/3600000.3600001">
</head>
<body>
  <article>
    <h1>Sub-Second Web Research Pipelines</h1>
    <p>Modern retrieval systems follow the <a href="https://www.rfc-editor.org/rfc/rfc9114">HTTP/3 specification</a> and build on <a href="https://github.com/iiinno/RustScrapling">RustScrapling core</a> for fast HTML extraction without browser overhead.</p>
    <p>Benchmark comparisons against <a href="https://docs.rs/tokio/latest/tokio/">Tokio async runtime</a> confirm bounded tail latency under concurrent Swarm fan-out.</p>
  </article>
</body>
</html>"#;

    let meta = ProvenanceMeta {
        source_url: url.to_string(),
        fetched_at_unix_ms: 1_700_000_000_000,
        status: 200,
    };
    let mut doc = extract_with_provenance(html, &meta, Some("research pipelines")).unwrap();
    let dom = parse_html5(html, &Html5Options::default()).unwrap();
    let (_, primary_links) = extract_primary_links_from_dom(&dom, &doc.source_url);
    let inline_links = super::citations::extract_inline_links_from_dom(&dom, &doc.source_url);
    let canonical_ids = super::citations::extract_canonical_identifiers(&doc.source_url, html);

    assert!(canonical_ids.iter().any(|id| id == "arXiv:2401.12345"));
    assert!(canonical_ids
        .iter()
        .any(|id| id == "10.1145/3600000.3600001"));
    assert!(inline_links.len() >= 3);

    let attached = super::citations::enrich_provenance_citations(
        &mut doc,
        &inline_links,
        &primary_links,
        &canonical_ids,
    );
    assert!(
        attached >= 4,
        "expected >= 4 citations attached, got {attached}"
    );

    // Verify JSONL contains inline Markdown links, canonical IDs, and valid SHA-256 hashes.
    let jsonl = doc.to_jsonl().unwrap();
    assert!(jsonl.contains("[HTTP/3 specification](https://www.rfc-editor.org/rfc/rfc9114)"));
    assert!(jsonl.contains("[RustScrapling core](https://github.com/iiinno/RustScrapling)"));
    assert!(jsonl.contains("arXiv:2401.12345"));
    assert!(jsonl.contains("10.1145/3600000.3600001"));
    assert!(jsonl.contains("References: "));

    for block in &doc.blocks {
        assert_eq!(
            block.content_hash,
            sha256_digest(block.text.as_bytes()),
            "content_hash must stay cryptographically consistent after citation enrichment"
        );
    }

    // Verify citation density >= 3.0 per 1K chars of concatenated block text.
    let total_chars: usize = doc.blocks.iter().map(|b| b.text.chars().count()).sum();
    let url_count = doc
        .blocks
        .iter()
        .map(|b| b.text.matches("https://").count())
        .sum::<usize>();
    let density = (url_count as f64) * 1000.0 / (total_chars.max(1) as f64);
    assert!(
        density >= 3.0,
        "expected citation density >= 3.0 / 1K chars, got {density:.2}"
    );

    // Verify compact Markdown keeps References even under tight character capping.
    let mut compact_md = doc.to_compact_markdown_capped(140);
    super::citations::ensure_markdown_references(&mut compact_md, &doc);
    assert!(compact_md.contains("References: "));
    assert!(compact_md.contains("https://arxiv.org/abs/2401.12345v2"));
}

#[test]
fn authority_ranking_boosts_four_unique_primary_domains() {
    let mut inputs = Vec::new();
    for i in 0..6 {
        inputs.push(AuthorityUrlInput {
            url: format!("https://arxiv.org/abs/2501.0000{i}"),
            title: format!("ArXiv Paper #{i} on Neural Retrieval"),
            snippet: "Primary preprint".to_string(),
            original_rank: i,
        });
    }
    for i in 0..4 {
        inputs.push(AuthorityUrlInput {
            url: format!("https://docs.rs/crate-{i}/latest/crate_{i}/"),
            title: format!("Rust Crate Docs #{i}"),
            snippet: "Official documentation".to_string(),
            original_rank: 6 + i,
        });
    }
    inputs.push(AuthorityUrlInput {
        url: "https://github.com/rust-lang/rust/releases/tag/1.85.0".to_string(),
        title: "Rust 1.85.0 Release Notes".to_string(),
        snippet: "Official release".to_string(),
        original_rank: 10,
    });
    inputs.push(AuthorityUrlInput {
        url: "https://www.rfc-editor.org/rfc/rfc9114".to_string(),
        title: "RFC 9114: HTTP/3".to_string(),
        snippet: "IETF standard specification".to_string(),
        original_rank: 11,
    });
    inputs.push(AuthorityUrlInput {
        url: "https://www.w3.org/TR/html52/".to_string(),
        title: "HTML 5.2 W3C Recommendation".to_string(),
        snippet: "W3C specification".to_string(),
        original_rank: 12,
    });

    let cfg = AuthorityRankConfig {
        limit: 6,
        max_per_host: 2,
        ..AuthorityRankConfig::default()
    };
    let selected = select_authority_diverse_urls(inputs, &cfg);
    assert_eq!(selected.len(), 6);
    let unique_primary_hosts: HashSet<&str> = selected
        .iter()
        .filter(|s| s.tier.is_primary())
        .map(|s| s.host.as_str())
        .collect();
    assert!(
        unique_primary_hosts.len() >= 4,
        "expected >= 4 unique primary domains in top 6, got {:?}",
        unique_primary_hosts
    );
}

#[test]
fn fetch_quorum_and_tail_grace_helpers_are_bounded() {
    assert_eq!(super::runner::compute_fetch_quorum_target(1), 1);
    assert_eq!(super::runner::compute_fetch_quorum_target(2), 2);
    assert_eq!(super::runner::compute_fetch_quorum_target(4), 3);
    assert_eq!(super::runner::compute_fetch_quorum_target(8), 6);
    assert_eq!(
        super::runner::compute_tail_grace_duration(std::time::Duration::from_secs(15)),
        std::time::Duration::from_millis(1200)
    );
    assert_eq!(
        super::runner::compute_tail_grace_duration(std::time::Duration::from_millis(400)),
        std::time::Duration::from_millis(250)
    );
}

#[test]
fn benchmark_swarm_diversity_and_citation_formatting_500() {
    use rustscrapling_dom::html5_backend::{parse_html as parse_html5, Html5Options};
    use rustscrapling_extract::{
        extract_primary_links_from_dom, extract_with_provenance, ProvenanceMeta,
    };

    let html = r#"<!doctype html><html><head><title>QUIC & HTTP/3 Spec</title>
<meta name="citation_doi" content="10.17487/RFC9114"></head><body><article>
<p>The <a href="https://www.rfc-editor.org/rfc/rfc9000">QUIC transport protocol</a> underpins
<a href="https://www.rfc-editor.org/rfc/rfc9114">HTTP/3 framing</a> and is implemented in
<a href="https://github.com/quinn-rs/quinn">quinn-rs</a> with benchmarks on
<a href="https://docs.rs/quinn/latest/quinn/">docs.rs</a>.</p>
</article></body></html>"#;

    let meta = ProvenanceMeta {
        source_url: "https://arxiv.org/abs/2501.09999".to_string(),
        fetched_at_unix_ms: 1_700_000_000_000,
        status: 200,
    };
    let base_doc = extract_with_provenance(html, &meta, Some("http3 quic")).unwrap();
    let dom = parse_html5(html, &Html5Options::default()).unwrap();
    let (_, primary_links) = extract_primary_links_from_dom(&dom, &base_doc.source_url);
    let inline_links = super::citations::extract_inline_links_from_dom(&dom, &base_doc.source_url);
    let canonical_ids = super::citations::extract_canonical_identifiers(&base_doc.source_url, html);

    let t0 = std::time::Instant::now();
    let iters = 500usize;
    let mut last_jsonl = String::new();
    for _ in 0..iters {
        let mut doc = base_doc.clone();
        let _ = super::citations::enrich_provenance_citations(
            &mut doc,
            &inline_links,
            &primary_links,
            &canonical_ids,
        );
        last_jsonl = doc.to_jsonl().unwrap();
    }
    let avg_us = t0.elapsed().as_secs_f64() * 1e6 / iters as f64;
    assert!(last_jsonl.contains("References: "));
    eprintln!(
        "BENCH_CITATION_ENRICH_JSONL_500: iters={} avg_us={:.1} jsonl_bytes={}",
        iters,
        avg_us,
        last_jsonl.len()
    );
}

#[test]
fn mirror_and_canonical_work_dedup_prefers_canonical_sources() {
    assert_eq!(
        extract_canonical_work_key("https://arxiv.org/abs/2401.12345v2", "arxiv.org").as_deref(),
        Some("arxiv:2401.12345")
    );
    assert_eq!(
        extract_canonical_work_key(
            "https://ar5iv.labs.arxiv.org/html/2401.12345",
            "ar5iv.labs.arxiv.org"
        )
        .as_deref(),
        Some("arxiv:2401.12345")
    );
    assert_eq!(
        extract_canonical_work_key(
            "https://arxiv-vanity.com/papers/2401.12345",
            "arxiv-vanity.com"
        )
        .as_deref(),
        Some("arxiv:2401.12345")
    );
    assert_eq!(
        extract_canonical_work_key(
            "https://datatracker.ietf.org/doc/html/rfc9114",
            "datatracker.ietf.org"
        )
        .as_deref(),
        Some("rfc:9114")
    );
    assert_eq!(
        extract_canonical_work_key(
            "https://www.rfc-editor.org/rfc/rfc9114.txt",
            "rfc-editor.org"
        )
        .as_deref(),
        Some("rfc:9114")
    );
    assert_eq!(
        extract_canonical_work_key("https://doi.org/10.1145/3292500.3330701", "doi.org").as_deref(),
        Some("doi:10.1145/3292500.3330701")
    );

    let inputs = vec![
        AuthorityUrlInput {
            url: "https://arxiv-vanity.com/papers/2401.12345".to_string(),
            title: "Sub-Second Web Research Pipelines".to_string(),
            snippet: "Mirror rendering of arXiv paper".to_string(),
            original_rank: 0,
        },
        AuthorityUrlInput {
            url: "https://ar5iv.labs.arxiv.org/html/2401.12345".to_string(),
            title: "Sub-Second Web Research Pipelines".to_string(),
            snippet: "HTML mirror of arXiv paper".to_string(),
            original_rank: 1,
        },
        AuthorityUrlInput {
            url: "https://arxiv.org/abs/2401.12345v2".to_string(),
            title: "Sub-Second Web Research Pipelines".to_string(),
            snippet: "Canonical arXiv abstract".to_string(),
            original_rank: 5,
        },
        AuthorityUrlInput {
            url: "https://gitmemory.com/iiinno/RustScrapling".to_string(),
            title: "RustScrapling High-Speed Extraction".to_string(),
            snippet: "Scraper mirror of GitHub repo".to_string(),
            original_rank: 2,
        },
        AuthorityUrlInput {
            url: "https://github.com/iiinno/RustScrapling".to_string(),
            title: "RustScrapling High-Speed Extraction".to_string(),
            snippet: "Canonical GitHub repository".to_string(),
            original_rank: 6,
        },
        AuthorityUrlInput {
            url: "https://copyprogramming.com/howto/tokio-async-runtime-guide".to_string(),
            title: "Tokio Async Runtime Guide".to_string(),
            snippet: "Q&A scraper clone".to_string(),
            original_rank: 3,
        },
        AuthorityUrlInput {
            url: "https://docs.rs/tokio/latest/tokio/".to_string(),
            title: "Tokio Async Runtime Official Docs".to_string(),
            snippet: "Official Rust crate documentation".to_string(),
            original_rank: 7,
        },
        AuthorityUrlInput {
            url: "https://datatracker.ietf.org/doc/html/rfc9114".to_string(),
            title: "RFC 9114 HTTP/3".to_string(),
            snippet: "IETF specification".to_string(),
            original_rank: 4,
        },
        AuthorityUrlInput {
            url: "https://www.rfc-editor.org/rfc/rfc9114.txt".to_string(),
            title: "RFC 9114 HTTP/3".to_string(),
            snippet: "RFC Editor mirror".to_string(),
            original_rank: 8,
        },
    ];

    let cfg = AuthorityRankConfig {
        limit: 4,
        max_per_host: 2,
        ..AuthorityRankConfig::default()
    };
    let selected = select_authority_diverse_urls(inputs, &cfg);
    assert_eq!(selected.len(), 4);
    let urls: Vec<&str> = selected.iter().map(|s| s.url.as_str()).collect();
    assert!(
        urls.contains(&"https://arxiv.org/abs/2401.12345v2"),
        "canonical arXiv must beat mirrors: {urls:?}"
    );
    assert!(
        !urls
            .iter()
            .any(|u| u.contains("arxiv-vanity.com") || u.contains("ar5iv.labs.arxiv.org")),
        "arXiv mirrors must be deduplicated: {urls:?}"
    );
    assert!(
        urls.contains(&"https://github.com/iiinno/RustScrapling"),
        "canonical GitHub repo must beat gitmemory mirror: {urls:?}"
    );
    assert!(
        urls.contains(&"https://docs.rs/tokio/latest/tokio/"),
        "official docs.rs must beat copyprogramming clone: {urls:?}"
    );
    let rfc_count = urls.iter().filter(|u| u.contains("rfc9114")).count();
    assert_eq!(
        rfc_count, 1,
        "RFC variants must deduplicate to 1 canonical entry: {urls:?}"
    );
}

#[test]
fn adaptive_leg_budget_and_swarm_timeouts_prevent_sibling_starvation() {
    use std::time::Duration;

    // 1. Multi-wave fetch budgeting prevents a single leg from monopolizing the full timeout.
    let mut budgeter = super::runner::AdaptiveLegBudget::new(Duration::from_secs(12), 2);
    let wave_budget = budgeter.budget_for_leg("fast.example", 6, Duration::ZERO);
    assert!(
        wave_budget <= Duration::from_secs(4),
        "3 waves over 12s budget should cap each leg to <= 4s, got {wave_budget:?}"
    );

    // 2. Slow/timed-out host receives a halved budget on follow-up legs.
    budgeter.record_completion("fast1.example", 300, false);
    budgeter.record_completion("fast2.example", 350, false);
    budgeter.record_completion("stalling.example", 0, true);
    let healthy_followup = budgeter.budget_for_leg("other.example", 2, Duration::from_secs(1));
    let slow_followup = budgeter.budget_for_leg("stalling.example", 2, Duration::from_secs(1));
    assert!(
        slow_followup <= healthy_followup,
        "timed-out host must get tighter budget ({slow_followup:?} vs {healthy_followup:?})"
    );

    // 3. Swarm per-leg adaptive timeouts stay strictly below overall budget when >= 2 legs run.
    let overall = Duration::from_millis(3500);
    let base = Duration::from_millis(3000);
    let hn_leg = adaptive_swarm_leg_timeout(BuiltinSearchEngine::HackerNews, base, overall, 8);
    let arxiv_leg = adaptive_swarm_leg_timeout(BuiltinSearchEngine::Arxiv, base, overall, 8);
    assert!(hn_leg < overall);
    assert!(arxiv_leg < overall);
    assert!(hn_leg <= arxiv_leg);

    // 4. Expanded multi-angle budgets prioritize Primary/Definition over Counter.
    let primary_t = super::query_expand::adaptive_angle_timeout(
        Duration::from_secs(5),
        5,
        super::query_expand::QueryAngle::Primary,
    );
    let counter_t = super::query_expand::adaptive_angle_timeout(
        Duration::from_secs(5),
        5,
        super::query_expand::QueryAngle::Counter,
    );
    assert!(primary_t > counter_t);
    assert!(primary_t <= Duration::from_secs(5));
}

#[test]
fn near_duplicate_body_token_jaccard_detects_mirror_reprints() {
    let canonical = "RustScrapling implements adaptive TLS fingerprinting, HTTP/3 QUIC transport, \
        compact Markdown extraction, deterministic citation provenance, and bounded tail-latency \
        quorum fan-out across academic and official documentation sources.";
    let mirror =
        "Navigation Menu Home About. RustScrapling implements adaptive TLS fingerprinting, \
        HTTP/3 QUIC transport, compact Markdown extraction, deterministic citation provenance, and \
        bounded tail-latency quorum fan-out across academic and official documentation sources.";
    let distinct = "Quantum error correction using surface codes requires physical qubit error \
        rates below threshold to achieve logical fault tolerance in superconducting arrays.";

    let h_canon = text_token_hashes(canonical, 256);
    let h_mirror = text_token_hashes(mirror, 256);
    let h_distinct = text_token_hashes(distinct, 256);

    assert!(
        token_hash_jaccard(&h_canon, &h_mirror) >= 0.85,
        "mirror reprint should exceed 0.85 Jaccard"
    );
    assert!(
        token_hash_jaccard(&h_canon, &h_distinct) < 0.20,
        "distinct article should have low Jaccard"
    );
}

#[test]
fn query_classifier_distinguishes_short_identifier_vs_long_nl_and_cjk() {
    use super::fusion::{classify_query, QueryKind};

    let short_id = classify_query("RFC9114 E0382");
    assert_eq!(short_id.kind, QueryKind::ShortIdentifier);
    assert!(
        short_id.alpha >= 0.65 && short_id.alpha <= 0.75,
        "short identifier query alpha should be ~0.70, got {}",
        short_id.alpha
    );
    assert!(short_id.identifier_ratio >= 0.9);
    assert!(!short_id.is_cjk);

    let long_nl = classify_query(
        "how do modern browsers mitigate fingerprinting across different network stacks over time",
    );
    assert_eq!(long_nl.kind, QueryKind::LongNaturalLanguage);
    assert!(
        long_nl.alpha >= 0.30 && long_nl.alpha <= 0.40,
        "long NL query alpha should be ~0.35, got {}",
        long_nl.alpha
    );
    assert!(short_id.alpha > long_nl.alpha + 0.25);

    let cjk = classify_query("量子コンピュータ 誤り訂正");
    assert!(cjk.is_cjk);
    assert!(cjk.cjk_ratio > 0.8);
}

#[test]
fn tmm_fusion_avoids_weakest_link_regression() {
    use super::fusion::{select_query_adaptive_mmr_urls, FusionMmrConfig};

    // Regression test for the "Weakest Link" pitfall of empirical min-max normalization:
    // For a long natural-language query where almost no candidate matches many literal terms,
    // empirical min-max would stretch a weak single-word lexical hit at rank #8 to lex=1.0
    // and let it overtake a high-ranked authoritative answer at rank #0.
    // With TMM (Theoretical Min-Max) + low alpha (~0.35), rank #0 stays ahead!
    let query =
        "how does distributed consensus handle network partitions during leader election failover";
    let candidates = vec![
        AuthorityUrlInput {
            url: "https://raft.github.io/raft.pdf".into(),
            title: "In Search of an Understandable Consensus Algorithm".into(),
            snippet:
                "Formal specification of Raft replication safety and availability under splits."
                    .into(),
            original_rank: 0,
        },
        AuthorityUrlInput {
            url: "https://random-blog.example.com/post-99".into(),
            title: "My thoughts on failover".into(),
            snippet: "Brief anecdote mentioning failover once without technical depth.".into(),
            original_rank: 8,
        },
    ];
    let cfg = FusionMmrConfig {
        limit: 2,
        max_per_host: 2,
        authority_weight: 0.0, // isolate pure TMM convex fusion
        ..FusionMmrConfig::default()
    };
    let selected = select_query_adaptive_mmr_urls(query, candidates, &cfg);
    assert_eq!(selected.len(), 2);
    assert_eq!(
        selected[0].url, "https://raft.github.io/raft.pdf",
        "TMM fusion must not let weak single-term lexical noise hijack rank #0"
    );

    // Conversely, for a short identifier query (`alpha ~ 0.70`), an exact identifier match
    // at rank #3 SHOULD beat an unrelated result at rank #0.
    let id_query = "RFC9114 QPACK";
    let id_candidates = vec![
        AuthorityUrlInput {
            url: "https://news.example.com/web-trends".into(),
            title: "General Web Performance Trends".into(),
            snippet: "Overview of modern web latency and caching.".into(),
            original_rank: 0,
        },
        AuthorityUrlInput {
            url: "https://datatracker.ietf.org/doc/html/rfc9114".into(),
            title: "RFC9114 HTTP/3 and QPACK Header Compression".into(),
            snippet: "Normative RFC9114 specification covering QPACK dynamic tables.".into(),
            original_rank: 3,
        },
    ];
    let id_selected = select_query_adaptive_mmr_urls(id_query, id_candidates, &cfg);
    assert_eq!(
        id_selected[0].url, "https://datatracker.ietf.org/doc/html/rfc9114",
        "short identifier query should promote exact BM25F match via higher alpha"
    );
}

#[test]
fn mmr_diversity_suppresses_syndicated_mirrors_and_respects_host_cap() {
    use super::fusion::{select_query_adaptive_mmr_urls, FusionMmrConfig};

    let query = "RustScrapling HTTP3 benchmark";
    let candidates = vec![
        AuthorityUrlInput {
            url: "https://docs.example.org/rustscrapling-http3".into(),
            title: "RustScrapling HTTP3 Benchmark Results 2026".into(),
            snippet:
                "RustScrapling achieves 95% yield with adaptive HTTP3 transport and zero bot walls."
                    .into(),
            original_rank: 0,
        },
        // Near-identical syndicated mirror on another domain
        AuthorityUrlInput {
            url: "https://syndicated-1.example.net/reprint-1".into(),
            title: "RustScrapling HTTP3 Benchmark Results 2026".into(),
            snippet:
                "RustScrapling achieves 95% yield with adaptive HTTP3 transport and zero bot walls."
                    .into(),
            original_rank: 1,
        },
        // Another near-identical syndicated mirror
        AuthorityUrlInput {
            url: "https://syndicated-2.example.net/reprint-2".into(),
            title: "RustScrapling HTTP3 Benchmark Results 2026".into(),
            snippet:
                "RustScrapling achieves 95% yield with adaptive HTTP3 transport and zero bot walls."
                    .into(),
            original_rank: 2,
        },
        // Distinct complementary angle (architecture / memory)
        AuthorityUrlInput {
            url: "https://engineering.example.io/arena-dom-memory".into(),
            title: "Zero-Copy Arena DOM and Cold Start Latency Analysis".into(),
            snippet:
                "RustScrapling benchmark analysis of 3.76ms cold start and slab scheduler memory."
                    .into(),
            original_rank: 3,
        },
        // Second URL from docs.example.org (within max_per_host = 1 should be deferred)
        AuthorityUrlInput {
            url: "https://docs.example.org/rustscrapling-cli-guide".into(),
            title: "RustScrapling CLI Reference Manual".into(),
            snippet: "Command line flags for research, spider, and browser fallback.".into(),
            original_rank: 4,
        },
    ];

    let cfg = FusionMmrConfig {
        limit: 2,
        max_per_host: 1,
        mmr_lambda: 0.70,
        ..FusionMmrConfig::default()
    };
    let selected = select_query_adaptive_mmr_urls(query, candidates, &cfg);
    assert_eq!(selected.len(), 2);
    assert_eq!(
        selected[0].url,
        "https://docs.example.org/rustscrapling-http3"
    );
    assert_eq!(
        selected[1].url, "https://engineering.example.io/arena-dom-memory",
        "MMR should prefer distinct complementary evidence over syndicated mirrors"
    );
}

#[test]
fn conflict_detector_flags_en_numeric_percent_currency_and_year_conflicts() {
    use super::conflict::{
        detect_numeric_conflicts, format_conflicts_markdown, ConflictDetectorConfig,
        ConflictSourceInput, FactUnit,
    };

    let sources = vec![
        ConflictSourceInput {
            url: "https://source-a.example.org/report",
            title: Some("AlphaGrid Battery Report"),
            text: "AlphaGrid battery efficiency reached 42% in lab tests. \
                   AlphaGrid commercial deployment began in 2023. \
                   AlphaGrid funding totaled $1.2 billion across three rounds.",
        },
        ConflictSourceInput {
            url: "https://source-b.example.com/analysis",
            title: Some("AlphaGrid Independent Audit"),
            text: "AlphaGrid battery efficiency reached 28% in independent field tests. \
                   AlphaGrid commercial deployment began in 2025. \
                   AlphaGrid funding totaled $1.9 billion according to filings.",
        },
    ];

    let conflicts = detect_numeric_conflicts(&sources, &ConflictDetectorConfig::default());
    assert!(
        conflicts.iter().any(|c| c.unit == FactUnit::Percent),
        "expected percent conflict, got {conflicts:?}"
    );
    assert!(
        conflicts.iter().any(|c| c.unit == FactUnit::Year),
        "expected year conflict, got {conflicts:?}"
    );
    assert!(
        conflicts.iter().any(|c| c.unit == FactUnit::CurrencyUsd),
        "expected USD conflict, got {conflicts:?}"
    );

    let md = format_conflicts_markdown(&conflicts).expect("markdown conflict block");
    assert!(md.contains("[CONFLICT]"));
    assert!(md.contains("source-a.example.org"));
    assert!(md.contains("source-b.example.com"));
}

#[test]
fn conflict_detector_flags_jp_numeric_unit_and_year_conflicts() {
    use super::conflict::{
        detect_numeric_conflicts, ConflictDetectorConfig, ConflictSourceInput, FactUnit,
    };

    let sources = vec![
        ConflictSourceInput {
            url: "https://jp-news-a.example.jp/article1",
            title: Some("新型電池プロジェクト発表"),
            text: "新型電池プロジェクトの総投資額は300億円と発表された。新型電池プロジェクトの量産開始は2026年を予定している。",
        },
        ConflictSourceInput {
            url: "https://jp-news-b.example.jp/article2",
            title: Some("新型電池プロジェクト解説"),
            text: "新型電池プロジェクトの総投資額は480億円にのぼる見込みだ。新型電池プロジェクトの量産開始は2028年に延期された。",
        },
    ];

    let conflicts = detect_numeric_conflicts(&sources, &ConflictDetectorConfig::default());
    assert!(
        conflicts.iter().any(|c| c.unit == FactUnit::CurrencyJpy),
        "expected JPY conflict, got {conflicts:?}"
    );
    assert!(
        conflicts.iter().any(|c| c.unit == FactUnit::Year),
        "expected JP year conflict, got {conflicts:?}"
    );
}

#[test]
fn conflict_detector_ignores_within_tolerance_and_unrelated_anchors() {
    use super::conflict::{detect_numeric_conflicts, ConflictDetectorConfig, ConflictSourceInput};

    let sources = vec![
        ConflictSourceInput {
            url: "https://a.example.com/1",
            title: Some("Project Orion"),
            text: "Project Orion throughput averaged 100 ms under load. Apples cost $3 USD.",
        },
        ConflictSourceInput {
            url: "https://b.example.com/2",
            title: Some("Project Orion"),
            // 104ms vs 100ms is 3.8% (< 10% tolerance); unrelated anchor "Oranges"
            text: "Project Orion throughput averaged 104 ms under load. Oranges cost $9 USD.",
        },
    ];

    let conflicts = detect_numeric_conflicts(&sources, &ConflictDetectorConfig::default());
    assert!(
        conflicts.is_empty(),
        "within-tolerance or unrelated-anchor numbers should not trigger conflicts: {conflicts:?}"
    );
}
