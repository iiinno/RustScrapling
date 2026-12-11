//! Integration tests for `rscr research --expand` and `rscr verify` (#294)
//! against local mock HTTP search + article servers (zero external network).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use url::Url;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rustscrapling-verify-cli-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn isolated_cmd(args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rustscrapling"));
    let isolated_state = std::env::temp_dir().join(format!(
        "rustscrapling-verify-no-daemon-{}.json",
        std::process::id()
    ));
    cmd.args(args)
        .env_remove("RUSTXNG_ENDPOINT")
        .env_remove("RUSTSCRAPLING_SEARCH_PROVIDER_URL")
        .env_remove("RUSTSCRAPLING_SEARCH_PROVIDER_CMD")
        .env_remove("RUSTSCRAPLING_BUILTIN_SEARCH_DDG_URL")
        .env_remove("RUSTSCRAPLING_BUILTIN_SEARCH_MOJEEK_URL")
        .env_remove("RUSTSCRAPLING_BUILTIN_SEARCH_BING_URL")
        .env("RUSTSCRAPLING_DAEMON_STATE_FILE", isolated_state);
    cmd
}

fn extract_query_param(request_target: &str) -> String {
    let full = format!("http://localhost{request_target}");
    Url::parse(&full)
        .ok()
        .and_then(|u| {
            u.query_pairs()
                .find(|(k, _)| k == "q")
                .map(|(_, v)| v.into_owned())
        })
        .unwrap_or_default()
}

/// Spawn a mock RustXNG-compatible search + article server that records every
/// `/search?q=...` query and serves distinct pages per angle / verification bucket.
fn spawn_mock_verify_server() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let recorded_queries: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let queries_ref = Arc::clone(&recorded_queries);
    let base_clone = base.clone();

    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                continue;
            }
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).unwrap_or(0) <= 2 {
                    break;
                }
            }
            let target = request_line
                .split_whitespace()
                .nth(1)
                .unwrap_or("/")
                .to_string();

            let (status, content_type, body) = if target.starts_with("/search") {
                let q = extract_query_param(&target);
                queries_ref.lock().unwrap().push(q.clone());

                let results = if q.contains("criticism")
                    || q.contains("debunked")
                    || q.contains("反論")
                    || q.contains("批判")
                {
                    serde_json::json!({
                        "results": [
                            {
                                "url": format!("{base_clone}/refute"),
                                "title": "Criticism and Limitations Analysis",
                                "content": "Counterexample and limitations of the claim."
                            },
                            {
                                "url": format!("{base_clone}/shared?utm_source=counter"),
                                "title": "Shared Overview Page",
                                "content": "Shared reference across multiple queries."
                            }
                        ]
                    })
                } else if q.contains("official")
                    || q.contains("paper")
                    || q.contains("公式")
                    || q.contains("論文")
                {
                    serde_json::json!({
                        "results": [
                            {
                                "url": format!("{base_clone}/primary"),
                                "title": "Official Specification and 2026 Study",
                                "content": "Primary source benchmark updated 2026."
                            }
                        ]
                    })
                } else if q.contains("timeline") || q.contains("最新") {
                    serde_json::json!({
                        "results": [
                            {
                                "url": format!("{base_clone}/timeline"),
                                "title": "2026 Timeline and Recent Developments",
                                "content": "Recent milestones through 2026."
                            }
                        ]
                    })
                } else if q.contains("comparison") || q.contains("比較") {
                    serde_json::json!({
                        "results": [
                            {
                                "url": format!("{base_clone}/comparison"),
                                "title": "Comparison and Alternatives",
                                "content": "Trade-offs compared to alternatives."
                            }
                        ]
                    })
                } else {
                    serde_json::json!({
                        "results": [
                            {
                                "url": format!("{base_clone}/support"),
                                "title": "Independent Study Confirms Claim",
                                "content": "Supporting evidence confirms the core claim."
                            },
                            {
                                "url": format!("{base_clone}/shared?utm_source=def"),
                                "title": "Shared Overview Page",
                                "content": "Shared reference across multiple queries."
                            }
                        ]
                    })
                };
                ("200 OK", "application/json", results.to_string())
            } else if target.starts_with("/support") {
                (
                    "200 OK",
                    "text/html; charset=utf-8",
                    r#"<html><head><title>Independent Study Confirms Claim</title></head>
                    <body><article><h1>Independent Study Confirms Claim</h1>
                    <p>Published in 2025, this peer-reviewed evaluation confirms the hypothesis and demonstrates consistent gains across workloads. Evidence shows strong reproducibility.</p>
                    <p>根拠と実証データが確認され、主張を裏付ける結果が判明しています。</p>
                    </article></body></html>"#
                        .to_string(),
                )
            } else if target.starts_with("/refute") {
                (
                    "200 OK",
                    "text/html; charset=utf-8",
                    r#"<html><head><title>Criticism and Limitations Analysis</title></head>
                    <body><article><h1>Criticism and Limitations Analysis</h1>
                    <p>Multiple researchers raised criticism and documented a counterexample in 2026. Several earlier claims were disputed or retracted due to methodological limitations.</p>
                    <p>この主張には批判や反論があり、条件次第では誤りや限界が指摘されています。</p>
                    </article></body></html>"#
                        .to_string(),
                )
            } else if target.starts_with("/primary") {
                (
                    "200 OK",
                    "text/html; charset=utf-8",
                    r#"<html><head><title>Official Specification 2026</title>
                    <meta name="citation_doi" content="10.1000/test-2026">
                    </head>
                    <body><article><h1>Official Specification 2026</h1>
                    <p>Updated 2026 official specification and primary benchmark dataset released by the standards working group.</p>
                    <p>2026年改訂の公式発表および一次データ統計レポートです。</p>
                    </article></body></html>"#
                        .to_string(),
                )
            } else if target.starts_with("/shared") {
                (
                    "200 OK",
                    "text/html; charset=utf-8",
                    r#"<html><head><title>Shared Overview Page</title></head>
                    <body><article><h1>Shared Overview Page</h1>
                    <p>UNIQUE_SHARED_SENTINEL_MARKER overview definition covering fundamentals and architecture.</p>
                    </article></body></html>"#
                        .to_string(),
                )
            } else if target.starts_with("/timeline") {
                (
                    "200 OK",
                    "text/html; charset=utf-8",
                    r#"<html><head><title>2026 Timeline</title></head>
                    <body><article><h1>2026 Timeline</h1>
                    <p>TIMELINE_SENTINEL_MARKER tracks major milestones from 2024 through 2026.</p>
                    </article></body></html>"#
                        .to_string(),
                )
            } else if target.starts_with("/comparison") {
                (
                    "200 OK",
                    "text/html; charset=utf-8",
                    r#"<html><head><title>Comparison Guide</title></head>
                    <body><article><h1>Comparison Guide</h1>
                    <p>COMPARISON_SENTINEL_MARKER contrasts performance, ergonomics, and alternatives.</p>
                    </article></body></html>"#
                        .to_string(),
                )
            } else {
                ("404 Not Found", "text/plain", "not found".to_string())
            };

            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body.as_bytes());
            let _ = stream.read(&mut [0u8; 1]);
        }
    });

    (base, recorded_queries)
}

#[test]
fn research_expand_runs_five_angles_and_deduplicates_en_and_ja() {
    let (base, recorded) = spawn_mock_verify_server();
    let provider_url = format!("{base}/search");

    // 1. English --expand
    let out_en = isolated_cmd(&[
        "research",
        "WebAssembly WASI",
        "--expand",
        "--provider-url",
        &provider_url,
        "--tier",
        "http",
        "--max-urls",
        "8",
        "--md",
    ])
    .output()
    .expect("run research --expand en");
    assert!(
        out_en.status.success(),
        "research --expand en failed: {}",
        String::from_utf8_lossy(&out_en.stderr)
    );
    let stdout_en = String::from_utf8_lossy(&out_en.stdout);
    let stderr_en = String::from_utf8_lossy(&out_en.stderr);

    // Duplicate URL (?utm_source=def vs ?utm_source=counter) must only be emitted once.
    assert_eq!(
        stdout_en.matches("UNIQUE_SHARED_SENTINEL_MARKER").count(),
        1,
        "shared URL should be deduplicated:\n{stdout_en}"
    );
    assert!(stdout_en.contains("TIMELINE_SENTINEL_MARKER"));
    assert!(stdout_en.contains("COMPARISON_SENTINEL_MARKER"));

    // Verify all 5 English angle queries were issued.
    {
        let qs = recorded.lock().unwrap();
        assert_eq!(qs.len(), 5, "expected 5 expanded queries, got: {qs:?}");
        assert!(qs.iter().any(|q| q.contains("overview")));
        assert!(qs.iter().any(|q| q.contains("timeline")));
        assert!(qs.iter().any(|q| q.contains("comparison")));
        assert!(qs.iter().any(|q| q.contains("official")));
        assert!(qs.iter().any(|q| q.contains("criticism")));
    }

    // Verify research_summary includes expanded_queries.
    let summary_line = stderr_en
        .lines()
        .find(|l| l.contains("\"event\":\"research_summary\""))
        .expect("research_summary event");
    let summary: Value = serde_json::from_str(summary_line).expect("valid summary JSON");
    assert_eq!(summary["expanded_queries"].as_array().unwrap().len(), 5);

    // 2. Japanese --expand
    recorded.lock().unwrap().clear();
    let out_ja = isolated_cmd(&[
        "research",
        "量子コンピュータ",
        "--expand",
        "--provider-url",
        &provider_url,
        "--tier",
        "http",
        "--max-urls",
        "6",
        "--md",
    ])
    .output()
    .expect("run research --expand ja");
    assert!(
        out_ja.status.success(),
        "research --expand ja failed: {}",
        String::from_utf8_lossy(&out_ja.stderr)
    );
    let qs_ja = recorded.lock().unwrap();
    assert_eq!(qs_ja.len(), 5, "expected 5 JP expanded queries: {qs_ja:?}");
    assert!(qs_ja.iter().any(|q| q.contains("とは")));
    assert!(qs_ja.iter().any(|q| q.contains("最新")));
    assert!(qs_ja.iter().any(|q| q.contains("比較")));
    assert!(qs_ja.iter().any(|q| q.contains("公式")));
    assert!(qs_ja.iter().any(|q| q.contains("批判")));
}

#[test]
fn verify_separates_supporting_refuting_and_primary_in_json_and_md() {
    let (base, recorded) = spawn_mock_verify_server();
    let provider_url = format!("{base}/search");

    // 1. JSON output via `--json` shorthand
    let out_json = isolated_cmd(&[
        "verify",
        "Rust async eliminates runtime overhead",
        "--provider-url",
        &provider_url,
        "--tier",
        "http",
        "--json",
    ])
    .output()
    .expect("run verify --json");
    assert!(
        out_json.status.success(),
        "verify --json failed: {}",
        String::from_utf8_lossy(&out_json.stderr)
    );
    let doc: Value = serde_json::from_slice(&out_json.stdout).expect("valid verify JSON");
    assert_eq!(doc["schema_version"], 1);
    let claims = doc["claims"].as_array().expect("claims array");
    assert_eq!(claims.len(), 1);
    let c0 = &claims[0];
    assert_eq!(c0["language"], "en");
    assert_eq!(c0["balance"], "contested");
    assert_eq!(c0["queries"].as_array().unwrap().len(), 3);
    assert!(
        !c0["supporting"].as_array().unwrap().is_empty(),
        "expected supporting sources: {c0}"
    );
    assert!(
        !c0["refuting"].as_array().unwrap().is_empty(),
        "expected refuting sources: {c0}"
    );
    assert!(
        !c0["primary_and_newer"].as_array().unwrap().is_empty(),
        "expected primary/newer sources: {c0}"
    );

    // Check that 3 verification queries were sent.
    assert_eq!(recorded.lock().unwrap().len(), 3);

    // 2. Markdown output via `--md` shorthand
    let out_md = isolated_cmd(&[
        "verify",
        "Rust async eliminates runtime overhead",
        "--provider-url",
        &provider_url,
        "--tier",
        "http",
        "--md",
    ])
    .output()
    .expect("run verify --md");
    assert!(
        out_md.status.success(),
        "verify --md failed: {}",
        String::from_utf8_lossy(&out_md.stderr)
    );
    let md = String::from_utf8_lossy(&out_md.stdout);
    assert!(md.contains("# Claim Verification Report"));
    assert!(md.contains("`contested`"));
    assert!(md.contains("### Supporting Sources"));
    assert!(md.contains("### Refuting Sources & Caveats"));
    assert!(md.contains("### Primary Sources & Newer Data"));
}

#[test]
fn verify_supports_japanese_stdin_claims_and_out_receipt() {
    let (base, _recorded) = spawn_mock_verify_server();
    let provider_url = format!("{base}/search");
    let dir = scratch("stdin-out");
    let out_file = dir.join("verify-report.json");
    let out_file_str = out_file.to_string_lossy().to_string();

    let mut child = isolated_cmd(&[
        "verify",
        "--stdin",
        "--provider-url",
        &provider_url,
        "--tier",
        "http",
        "--json",
        "-o",
        &out_file_str,
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .expect("spawn verify --stdin");

    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(stdin, "# ignored comment").unwrap();
        writeln!(stdin).unwrap();
        writeln!(stdin, "カフェインは睡眠の質を改善する").unwrap();
        writeln!(stdin, "Rustはすべてのメモリバグを防ぐ").unwrap();
    }

    let out = child.wait_with_output().expect("wait verify --stdin");
    assert!(
        out.status.success(),
        "verify --stdin failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let receipt: Value = serde_json::from_slice(&out.stdout).expect("valid receipt JSON");
    assert_eq!(receipt["schema_version"], 1);
    assert_eq!(receipt["format"], "json");
    assert_eq!(receipt["claims_total"], 2);
    assert!(receipt["sources_emitted"].as_u64().unwrap() >= 2);

    let saved: Value =
        serde_json::from_slice(&std::fs::read(&out_file).unwrap()).expect("saved verify JSON");
    let claims = saved["claims"].as_array().unwrap();
    assert_eq!(claims.len(), 2);
    assert_eq!(claims[0]["language"], "ja");
    assert_eq!(claims[1]["language"], "ja");
}

#[test]
fn verify_and_expand_expose_help_json_and_keep_compact_skill_under_1024b() {
    let verify_help = isolated_cmd(&["verify", "--help-json"])
        .output()
        .expect("verify --help-json");
    assert!(verify_help.status.success());
    let vh: Value = serde_json::from_slice(&verify_help.stdout).expect("valid verify help json");
    assert_eq!(vh["schema_version"], 1);
    assert_eq!(vh["command"]["name"], "verify");
    assert_eq!(vh["command"]["group"], "crawl_and_research");

    let research_help = isolated_cmd(&["research", "--help-json"])
        .output()
        .expect("research --help-json");
    assert!(research_help.status.success());
    let rh: Value =
        serde_json::from_slice(&research_help.stdout).expect("valid research help json");
    assert!(rh["command"]["args"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["long"] == "expand"));

    let compact = isolated_cmd(&["skills", "get", "--compact"])
        .output()
        .expect("skills get --compact");
    assert!(compact.status.success());
    assert!(
        compact.stdout.len() < 1024,
        "skills get --compact must stay < 1024 B, got {} B",
        compact.stdout.len()
    );
}
