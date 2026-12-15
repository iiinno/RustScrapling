//! `rustscrapling research` and `replay` against a localhost server: the page
//! is decoded with its declared charset, archived as valid WARC, replayed to
//! the same blocks, and a URL that yields nothing is reported, not dropped.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;

const SENTENCE: &str = "日本語のテストです。この段落は文字化けせずに引用されなければなりません。";

fn shift_jis(text: &str) -> Vec<u8> {
    // The test crate has no encoder dependency; build the page from known
    // Shift_JIS bytes by asking Python, which every CI runner here has.
    let out = Command::new("python3")
        .args([
            "-c",
            "import sys; sys.stdout.buffer.write(sys.argv[1].encode('shift_jis'))",
            text,
        ])
        .output()
        .expect("python3");
    assert!(out.status.success());
    out.stdout
}

/// Serve `/sjis` as a Shift_JIS article and every other path as 404.
fn serve() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let mut page =
        b"<html><head><meta charset=\"Shift_JIS\"><title>t</title></head><body><article><p>"
            .to_vec();
    page.extend(shift_jis(SENTENCE));
    page.extend_from_slice(b"</p></article></body></html>");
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
            let (status, body): (&str, &[u8]) = if line.starts_with("GET /sjis ") {
                ("200 OK", &page)
            } else {
                ("404 Not Found", b"missing")
            };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body);
            let _ = stream.read(&mut [0u8; 1]);
        }
    });
    format!("http://{addr}")
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rustscrapling-research-cli-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn cli_with_env(args: &[&str], envs: &[(&str, &str)]) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rustscrapling"));
    cmd.args(args)
        .env_remove("RUSTXNG_ENDPOINT")
        .env_remove("RUSTSCRAPLING_SEARCH_PROVIDER_URL")
        .env_remove("RUSTSCRAPLING_SEARCH_PROVIDER_CMD")
        .env_remove("RUSTSCRAPLING_BUILTIN_SEARCH_DDG_URL")
        .env_remove("RUSTSCRAPLING_BUILTIN_SEARCH_MOJEEK_URL")
        .env_remove("RUSTSCRAPLING_BUILTIN_SEARCH_BING_URL");
    if !envs
        .iter()
        .any(|(k, _)| *k == "RUSTSCRAPLING_DAEMON_STATE_FILE")
    {
        let isolated_state = std::env::temp_dir().join(format!(
            "rustscrapling-research-no-daemon-{}.json",
            std::process::id()
        ));
        cmd.env("RUSTSCRAPLING_DAEMON_STATE_FILE", isolated_state);
    }
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().unwrap()
}

fn cli(args: &[&str]) -> std::process::Output {
    cli_with_env(args, &[])
}

#[test]
fn research_decodes_archives_and_replays_the_same_blocks() {
    let base = serve();
    let dir = scratch("roundtrip");
    let warc = dir.join("out.warc.gz");
    let page = format!("{base}/sjis");
    let missing = format!("{base}/missing");
    let out = cli(&[
        "research",
        "テスト",
        "--url",
        &page,
        "--url",
        &missing,
        "--tier",
        "http",
        "--direct",
        "--format",
        "jsonl",
        "--warc",
        warc.to_str().unwrap(),
    ]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(stdout.contains(SENTENCE), "{stdout}");

    // The 404 is reported on stderr with a typed kind.
    let skipped: Vec<serde_json::Value> = stderr
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .filter(|v: &serde_json::Value| v["event"] == "research_skipped")
        .collect();
    assert_eq!(skipped.len(), 1, "{stderr}");
    assert_eq!(skipped[0]["url"], missing.as_str());
    assert_eq!(skipped[0]["error_kind"], "http_status");

    // Both responses are archived; replay yields the same blocks.
    let replay = cli(&[
        "crawl",
        "replay",
        warc.to_str().unwrap(),
        "--query",
        "テスト",
        "--format",
        "jsonl",
    ]);
    assert!(
        replay.status.success(),
        "{}",
        String::from_utf8_lossy(&replay.stderr)
    );
    let replayed = String::from_utf8_lossy(&replay.stdout);
    let texts = |raw: &str| -> Vec<String> {
        raw.lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| {
                v["source_url"]
                    .as_str()
                    .is_some_and(|u| u.ends_with("/sjis"))
            })
            .filter_map(|v| {
                let text = v["text"].as_str()?;
                if text.starts_with("References: ") {
                    None
                } else {
                    Some(text.to_string())
                }
            })
            .collect()
    };
    assert_eq!(texts(&replayed), texts(&stdout));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn research_with_nothing_citable_fails_and_says_why() {
    let base = serve();
    let out = cli(&[
        "research",
        "q",
        "--url",
        &format!("{base}/missing"),
        "--tier",
        "http",
        "--direct",
    ]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("research_skipped"), "{stderr}");
    assert!(stderr.contains("no page yielded citable text"), "{stderr}");
}

fn serve_search_and_article() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let article = b"<html><head><title>Local Article</title></head><body><article><p>Built-in keyless search retrieved this citable paragraph cleanly.</p></article></body></html>".to_vec();
    let mojeek_html = format!(
        r#"<html><body><ul class="results-standard"><li><a class="title" href="{base}/article">Local Article</a><p class="s">Keyless snippet.</p></li></ul></body></html>"#
    )
    .into_bytes();
    let provider_json =
        format!(r#"{{"results":[{{"url":"{base}/article","title":"From Provider"}}]}}"#)
            .into_bytes();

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
            let (status, content_type, body): (&str, &str, &[u8]) = if path.starts_with("/ddg") {
                (
                    "403 Forbidden",
                    "text/html",
                    b"<html><body>Access Denied</body></html>",
                )
            } else if path.starts_with("/mojeek") {
                ("200 OK", "text/html; charset=utf-8", &mojeek_html)
            } else if path.starts_with("/bing-empty") {
                (
                    "200 OK",
                    "text/html",
                    b"<html><body><ol id=\"b_results\"></ol></body></html>",
                )
            } else if path.starts_with("/provider") {
                ("200 OK", "application/json", &provider_json)
            } else if path.starts_with("/article") {
                ("200 OK", "text/html; charset=utf-8", &article)
            } else {
                ("404 Not Found", "text/html", b"missing")
            };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body);
            let _ = stream.read(&mut [0u8; 1]);
        }
    });
    base
}

#[test]
fn research_builtin_search_falls_back_and_records_summary_metadata() {
    let base = serve_search_and_article();
    let ddg = format!("{base}/ddg");
    let mojeek = format!("{base}/mojeek");
    let bing = format!("{base}/bing-empty");

    let out = cli_with_env(
        &[
            "research",
            "keyless search",
            "--search-engine",
            "auto",
            "--tier",
            "http",
            "--direct",
            "--format",
            "jsonl",
        ],
        &[
            ("RUSTSCRAPLING_BUILTIN_SEARCH_DDG_URL", &ddg),
            ("RUSTSCRAPLING_BUILTIN_SEARCH_MOJEEK_URL", &mojeek),
            ("RUSTSCRAPLING_BUILTIN_SEARCH_BING_URL", &bing),
        ],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stdout.contains("Built-in keyless search retrieved this citable paragraph cleanly."),
        "{stdout}"
    );

    let summary = stderr
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|v| v["event"] == "research_summary")
        .expect("research_summary event on stderr");
    assert_eq!(summary["search"]["engine"], "mojeek");
    let attempts = summary["search"]["attempts"].as_array().unwrap();
    assert!(
        attempts.len() >= 2,
        "expected ddg + mojeek attempts, got {attempts:?}"
    );
    assert!(
        attempts
            .iter()
            .any(|a| a["engine"] == "ddg" && a["outcome"] == "blocked"),
        "expected ddg blocked attempt, got {attempts:?}"
    );
    assert!(
        attempts
            .iter()
            .any(|a| a["engine"] == "mojeek" && a["outcome"] == "ok"),
        "expected mojeek ok attempt, got {attempts:?}"
    );
}

#[test]
fn research_builtin_search_all_fail_returns_error_with_reasons() {
    let base = serve_search_and_article();
    let ddg = format!("{base}/ddg");
    let mojeek = format!("{base}/missing");
    let bing = format!("{base}/bing-empty");

    let out = cli_with_env(
        &["research", "keyless search", "--tier", "http", "--direct"],
        &[
            ("RUSTSCRAPLING_BUILTIN_SEARCH_DDG_URL", &ddg),
            ("RUSTSCRAPLING_BUILTIN_SEARCH_MOJEEK_URL", &mojeek),
            ("RUSTSCRAPLING_BUILTIN_SEARCH_BING_URL", &bing),
        ],
    );
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("all built-in search engines failed"),
        "{stderr}"
    );
    assert!(stderr.contains("ddg (blocked:"), "{stderr}");
    assert!(
        stderr.contains("mojeek (http_status: HTTP 404)"),
        "{stderr}"
    );
    assert!(stderr.contains("bing (empty_results:"), "{stderr}");
}

#[test]
fn research_provider_url_takes_priority_over_builtin_search() {
    let base = serve_search_and_article();
    let provider = format!("{base}/provider");
    // Point all built-in engines to failing endpoints to prove they are not used.
    let ddg = format!("{base}/ddg");
    let mojeek = format!("{base}/missing");
    let bing = format!("{base}/bing-empty");

    let out = cli_with_env(
        &[
            "research",
            "provider priority",
            "--provider-url",
            &provider,
            "--tier",
            "http",
            "--direct",
            "--format",
            "jsonl",
        ],
        &[
            ("RUSTSCRAPLING_BUILTIN_SEARCH_DDG_URL", &ddg),
            ("RUSTSCRAPLING_BUILTIN_SEARCH_MOJEEK_URL", &mojeek),
            ("RUSTSCRAPLING_BUILTIN_SEARCH_BING_URL", &bing),
        ],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stdout.contains("Built-in keyless search retrieved this citable paragraph cleanly."),
        "{stdout}"
    );
    let summary = stderr
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|v| v["event"] == "research_summary")
        .expect("research_summary event on stderr");
    assert_eq!(summary["search"]["engine"], "provider_url");
    assert_eq!(summary["search"]["attempts"].as_array().unwrap().len(), 1);
}

#[test]
fn research_provider_connection_refused_returns_transient_transport_error() {
    // Bind and immediately drop a loopback listener so the port refuses connections.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local_addr");
    drop(listener);
    let dead_endpoint = format!("http://{addr}");

    let out = cli_with_env(
        &[
            "research",
            "caffeine half-life sleep",
            "--tier",
            "http",
            "--direct",
            "--timeout",
            "5",
        ],
        &[("RUSTXNG_ENDPOINT", &dead_endpoint)],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(3),
        "expected transient exit code 3, got {:?}; stderr={stderr}",
        out.status.code()
    );
    let err: serde_json::Value = serde_json::from_str(stderr.trim())
        .unwrap_or_else(|e| panic!("stderr should be valid JSON ({e}): {stderr}"));
    assert_eq!(err["schema_version"], 1);
    assert_eq!(err["error"]["kind"], "transport");
    assert_eq!(err["error"]["retryable"], true);
    assert_eq!(err["error"]["suggested_action"], "retry");
    assert_ne!(
        err["error"]["suggested_command"],
        serde_json::json!("rustscrapling research --help")
    );
    let msg = err["error"]["message"].as_str().unwrap_or_default();
    assert!(msg.contains("querying search provider URL"), "{msg}");
}

#[test]
fn research_provider_503_returns_transient_transport_error() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind 503 server");
    let addr = listener.local_addr().expect("local_addr");
    std::thread::spawn(move || {
        for _ in 0..8 {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let resp = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 11\r\nConnection: close\r\n\r\nunavailable";
                let _ = stream.write_all(resp.as_bytes());
            } else {
                break;
            }
        }
    });
    let endpoint = format!("http://{addr}");

    let out = cli_with_env(
        &[
            "research",
            "provider 503 test",
            "--provider-url",
            &endpoint,
            "--tier",
            "http",
            "--direct",
        ],
        &[],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(3),
        "expected transient exit code 3 for 503, got {:?}; stderr={stderr}",
        out.status.code()
    );
    let err: serde_json::Value = serde_json::from_str(stderr.trim())
        .unwrap_or_else(|e| panic!("stderr should be valid JSON ({e}): {stderr}"));
    assert_eq!(err["error"]["kind"], "transport");
    assert_eq!(err["error"]["retryable"], true);
    assert_eq!(err["error"]["status"], 503);
}

#[test]
fn research_public_only_allows_local_provider_but_blocks_internal_result_urls() {
    let base = serve_search_and_article();
    let provider = format!("{base}/provider");

    let out = cli_with_env(
        &[
            "research",
            "public only provider exemption",
            "--tier",
            "http",
            "--format",
            "jsonl",
        ],
        &[
            ("RUSTXNG_ENDPOINT", &provider),
            ("RUSTSCRAPLING_PUBLIC_ONLY", "1"),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    // The local provider query itself must succeed, while the loopback result URL
    // returned by the provider must still be blocked by RUSTSCRAPLING_PUBLIC_ONLY.
    let events: Vec<serde_json::Value> = stderr
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .collect();
    let summary = events
        .iter()
        .find(|v| v["event"] == "research_summary")
        .unwrap_or_else(|| panic!("expected research_summary event on stderr: {stderr}"));
    assert_eq!(summary["search"]["engine"], "provider_url");
    assert_eq!(summary["urls_total"], 1);
    assert_eq!(summary["urls_emitted"], 0);
    assert_eq!(summary["urls_skipped"], 1);

    let skipped = events
        .iter()
        .find(|v| v["event"] == "research_skipped")
        .unwrap_or_else(|| panic!("expected research_skipped event on stderr: {stderr}"));
    assert!(
        matches!(
            skipped["error_kind"].as_str(),
            Some("blocked" | "blocked_by_policy" | "source_refused")
        ),
        "expected blocked-class error_kind, got {skipped}"
    );
    assert!(
        skipped["url"]
            .as_str()
            .unwrap_or_default()
            .starts_with(&base),
        "{skipped}"
    );

    // Since every result URL was blocked by policy, the final error must be a
    // blocked-class error (exit code 4), never invalid_arguments (exit code 2).
    assert_eq!(
        out.status.code(),
        Some(4),
        "expected exit code 4 (blocked_by_policy), got {:?}; stderr={stderr}",
        out.status.code()
    );
    let final_err = events
        .iter()
        .find(|v| v.get("error").is_some())
        .unwrap_or_else(|| panic!("expected final error JSON on stderr: {stderr}"));
    assert_eq!(final_err["error"]["kind"], "blocked_by_policy");
}

#[test]
fn research_skips_truncated_login_wall_and_exits_5_when_all_walled() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind login wall server");
    let addr = listener.local_addr().expect("local_addr");
    let base = format!("http://{addr}");
    std::thread::spawn(move || {
        for _ in 0..8 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");
            let body = if path.starts_with("/walled") {
                "<html><body><article><h1>RustXNG cuts query time 10x</h1>\
                 <p>A brief teaser summary of the project.</p>\
                 <p>Sign in or create a free account to keep reading.</p>\
                 <p>By continuing, you agree to our Terms and Privacy Policy.</p>\
                 <p>Every news story is free with an account. It takes a minute and needs no card.</p>\
                 <p>Already have an account?</p>\
                 <p>Create a free account to read every news story in full.</p>\
                 </article></body></html>"
            } else {
                "<html><body><article><h1>Full RustXNG Benchmark</h1>\
                 <p>RustXNG is an open-source Rust rewrite of SearXNG that executes metasearch queries with low memory overhead and fast response times.</p>\
                 </article></body></html>"
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    // 1. Only a login-walled URL -> research_skipped (login_wall) + exit code 5.
    let walled_url = format!("{base}/walled");
    let out_walled = cli_with_env(
        &[
            "research",
            "RustXNG rewrite",
            "--url",
            &walled_url,
            "--tier",
            "http",
            "--direct",
            "--format",
            "jsonl",
        ],
        &[],
    );
    let stderr_w = String::from_utf8_lossy(&out_walled.stderr);
    assert_eq!(
        out_walled.status.code(),
        Some(5),
        "expected auth exit code 5 when every page is login-walled, got {:?}; stderr={stderr_w}",
        out_walled.status.code()
    );
    let events_w: Vec<serde_json::Value> = stderr_w
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .collect();
    let skipped = events_w
        .iter()
        .find(|v| v["event"] == "research_skipped")
        .unwrap_or_else(|| panic!("expected research_skipped on stderr: {stderr_w}"));
    assert_eq!(skipped["error_kind"], "login_wall");
    let err_w = events_w
        .iter()
        .find(|v| v.get("error").is_some())
        .unwrap_or_else(|| panic!("expected error JSON on stderr: {stderr_w}"));
    assert_eq!(err_w["error"]["kind"], "login_wall");

    // 2. Mixed walled + open article -> open article succeeds, walled one is skipped.
    let open_url = format!("{base}/open");
    let out_mixed = cli_with_env(
        &[
            "research",
            "RustXNG rewrite",
            "--url",
            &walled_url,
            "--url",
            &open_url,
            "--tier",
            "http",
            "--direct",
            "--format",
            "jsonl",
        ],
        &[],
    );
    let stdout_m = String::from_utf8_lossy(&out_mixed.stdout);
    let stderr_m = String::from_utf8_lossy(&out_mixed.stderr);
    assert!(out_mixed.status.success(), "{stderr_m}");
    assert!(
        stdout_m.contains("open-source Rust rewrite of SearXNG"),
        "{stdout_m}"
    );
    assert!(
        !stdout_m.contains("create a free account to keep reading"),
        "walled teaser must not leak into emitted output: {stdout_m}"
    );
    assert!(
        stderr_m.contains("\"error_kind\":\"login_wall\""),
        "expected login_wall skip on stderr: {stderr_m}"
    );
}

struct DaemonFixture {
    addr: String,
    total: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    conditional: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl DaemonFixture {
    fn new() -> Self {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind daemon fixture");
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let total = Arc::new(AtomicUsize::new(0));
        let conditional = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (t, c, s) = (
            Arc::clone(&total),
            Arc::clone(&conditional),
            Arc::clone(&stop),
        );
        let thread = std::thread::spawn(move || {
            while !s.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let (t, c) = (Arc::clone(&t), Arc::clone(&c));
                        std::thread::spawn(move || {
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                            let mut received = Vec::new();
                            let mut buf = [0u8; 2048];
                            while received.len() < 8192
                                && !received.windows(4).any(|w| w == b"\r\n\r\n")
                            {
                                let Ok(n) = stream.read(&mut buf) else {
                                    return;
                                };
                                if n == 0 {
                                    return;
                                }
                                received.extend_from_slice(&buf[..n]);
                            }
                            let req = String::from_utf8_lossy(&received);
                            if !req.starts_with("GET ") {
                                return;
                            }
                            let path = req
                                .lines()
                                .next()
                                .and_then(|l| l.split_whitespace().nth(1))
                                .unwrap_or("/");
                            t.fetch_add(1, Ordering::SeqCst);
                            let is_conditional = req.lines().any(|line| {
                                line.to_ascii_lowercase().starts_with("if-none-match:")
                                    && line.contains("\"r-v1\"")
                            });
                            let (status, body) = if is_conditional {
                                c.fetch_add(1, Ordering::SeqCst);
                                ("304 Not Modified", "")
                            } else if path.starts_with("/article-2") {
                                (
                                    "200 OK",
                                    "<html><head><title>Daemon Article Two</title></head><body><article><p>Second daemon-routed research article with distinct citable text.</p></article></body></html>",
                                )
                            } else {
                                (
                                    "200 OK",
                                    "<html><head><title>Daemon Article One</title></head><body><article><p>First daemon-routed research article proving shared daemon cache and learning.</p></article></body></html>",
                                )
                            };
                            let reply = format!(
                                "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nETag: \"r-v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(reply.as_bytes());
                        });
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            total,
            conditional,
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for DaemonFixture {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn daemon_cli(
    args: &[&str],
    state: &std::path::Path,
    extra_envs: &[(&str, &str)],
) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rustscrapling"));
    cmd.args(args)
        .env("RUSTSCRAPLING_DAEMON_STATE_FILE", state)
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .env_remove("ALL_PROXY")
        .env_remove("http_proxy")
        .env_remove("https_proxy")
        .env_remove("all_proxy")
        .env_remove("RUSTXNG_ENDPOINT")
        .env_remove("RUSTSCRAPLING_SEARCH_PROVIDER_URL")
        .env_remove("RUSTSCRAPLING_SEARCH_PROVIDER_CMD")
        .env_remove("RUSTSCRAPLING_BUILTIN_SEARCH_DDG_URL")
        .env_remove("RUSTSCRAPLING_BUILTIN_SEARCH_MOJEEK_URL")
        .env_remove("RUSTSCRAPLING_BUILTIN_SEARCH_BING_URL");
    for (k, v) in extra_envs {
        cmd.env(k, v);
    }
    cmd.output().expect("spawn rustscrapling CLI")
}

struct DaemonGuard(PathBuf);
impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = daemon_cli(&["daemon", "stop"], &self.0, &[]);
    }
}

fn wait_for_daemon_stop(state: &std::path::Path) {
    for _ in 0..100 {
        if !state.exists() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    panic!("daemon did not remove state file on stop");
}

#[test]
fn research_routes_through_running_daemon_and_falls_back_when_stopped() {
    use std::sync::atomic::Ordering;

    let fixture = DaemonFixture::new();
    let dir = scratch("daemon-reuse");
    let state = dir.join("private").join("daemon.json");

    let started = daemon_cli(&["daemon", "start", "--direct"], &state, &[]);
    let _guard = DaemonGuard(state.clone());
    assert!(
        started.status.success(),
        "daemon start failed: {}",
        String::from_utf8_lossy(&started.stderr)
    );

    let url1 = format!("http://{}/article-1", fixture.addr);
    let url2 = format!("http://{}/article-2", fixture.addr);

    // 1. Default `research` (no --direct, default --timeout 15) must route through daemon.
    let first = daemon_cli(
        &[
            "research",
            "daemon reuse",
            "--url",
            &url1,
            "--url",
            &url2,
            "--tier",
            "auto",
            "--format",
            "jsonl",
        ],
        &state,
        &[],
    );
    let stdout1 = String::from_utf8_lossy(&first.stdout);
    let stderr1 = String::from_utf8_lossy(&first.stderr);
    assert!(first.status.success(), "{stderr1}");
    assert!(
        stdout1.contains("First daemon-routed research article"),
        "{stdout1}"
    );
    assert!(
        stdout1.contains("Second daemon-routed research article"),
        "{stdout1}"
    );

    let status1: serde_json::Value =
        serde_json::from_slice(&daemon_cli(&["daemon", "status"], &state, &[]).stdout)
            .expect("daemon status json");
    assert_eq!(status1["daemon"]["running"], true);
    let reqs_after_first = status1["daemon"]["status"]["requests"].as_u64().unwrap();
    assert!(
        reqs_after_first >= 2,
        "expected daemon requests >= 2 after research of 2 URLs, got {status1}"
    );
    assert!(
        status1["daemon"]["status"]["learned_sites"]
            .as_u64()
            .unwrap()
            >= 1,
        "expected daemon to record learned route from research, got {status1}"
    );

    // 2. Repeating research on url1 reuses the daemon's cache/conditional revalidation.
    let second = daemon_cli(
        &[
            "research",
            "daemon reuse",
            "--url",
            &url1,
            "--tier",
            "auto",
            "--format",
            "jsonl",
        ],
        &state,
        &[],
    );
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    let status2: serde_json::Value =
        serde_json::from_slice(&daemon_cli(&["daemon", "status"], &state, &[]).stdout)
            .expect("daemon status json");
    let reqs_after_second = status2["daemon"]["status"]["requests"].as_u64().unwrap();
    assert!(
        reqs_after_second > reqs_after_first,
        "expected daemon requests to increase on second research call"
    );
    assert!(
        fixture.conditional.load(Ordering::SeqCst) >= 1,
        "expected conditional revalidation (304) through daemon cache"
    );

    // 3. Explicit --direct or non-default --timeout must bypass the daemon.
    let direct_out = daemon_cli(
        &[
            "research",
            "daemon bypass",
            "--url",
            &url1,
            "--tier",
            "http",
            "--direct",
            "--format",
            "jsonl",
        ],
        &state,
        &[],
    );
    assert!(
        direct_out.status.success(),
        "{}",
        String::from_utf8_lossy(&direct_out.stderr)
    );
    let timeout_out = daemon_cli(
        &[
            "research",
            "daemon bypass",
            "--url",
            &url1,
            "--tier",
            "http",
            "--timeout",
            "10",
            "--format",
            "jsonl",
        ],
        &state,
        &[],
    );
    assert!(
        timeout_out.status.success(),
        "{}",
        String::from_utf8_lossy(&timeout_out.stderr)
    );
    let status3: serde_json::Value =
        serde_json::from_slice(&daemon_cli(&["daemon", "status"], &state, &[]).stdout)
            .expect("daemon status json");
    assert_eq!(
        status3["daemon"]["status"]["requests"].as_u64().unwrap(),
        reqs_after_second,
        "incompatible --direct / --timeout overrides must not hit daemon"
    );

    // 4. Stop the daemon and verify research falls back cleanly to direct fetch.
    let stopped = daemon_cli(&["daemon", "stop"], &state, &[]);
    assert!(stopped.status.success());
    wait_for_daemon_stop(&state);

    let total_before_fallback = fixture.total.load(Ordering::SeqCst);
    let fallback = daemon_cli(
        &[
            "research",
            "daemon fallback",
            "--url",
            &url1,
            "--tier",
            "http",
            "--format",
            "jsonl",
        ],
        &state,
        &[],
    );
    let fallback_stdout = String::from_utf8_lossy(&fallback.stdout);
    let fallback_stderr = String::from_utf8_lossy(&fallback.stderr);
    assert!(fallback.status.success(), "{fallback_stderr}");
    assert!(
        fallback_stdout.contains("First daemon-routed research article"),
        "{fallback_stdout}"
    );
    assert!(
        fixture.total.load(Ordering::SeqCst) > total_before_fallback,
        "expected direct fetch fallback to reach origin after daemon stopped"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn research_public_only_bypasses_non_public_only_daemon_and_blocks_loopback() {
    let fixture = DaemonFixture::new();
    let dir = scratch("daemon-public-only");
    let state = dir.join("private").join("daemon.json");

    // Start daemon WITHOUT RUSTSCRAPLING_PUBLIC_ONLY.
    let started = daemon_cli(&["daemon", "start", "--direct"], &state, &[]);
    let _guard = DaemonGuard(state.clone());
    assert!(
        started.status.success(),
        "daemon start failed: {}",
        String::from_utf8_lossy(&started.stderr)
    );

    let url = format!("http://{}/article-1", fixture.addr);
    let out = daemon_cli(
        &[
            "research",
            "public only check",
            "--url",
            &url,
            "--tier",
            "http",
            "--format",
            "jsonl",
        ],
        &state,
        &[("RUSTSCRAPLING_PUBLIC_ONLY", "1")],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(4),
        "expected exit code 4 (blocked_by_policy), got {:?}; stderr={stderr}",
        out.status.code()
    );
    assert!(stderr.contains("\"blocked_by_policy\""), "{stderr}");

    let status: serde_json::Value =
        serde_json::from_slice(&daemon_cli(&["daemon", "status"], &state, &[]).stdout)
            .expect("daemon status json");
    assert_eq!(
        status["daemon"]["status"]["requests"].as_u64().unwrap(),
        0,
        "RUSTSCRAPLING_PUBLIC_ONLY research must not route through non-public-only daemon"
    );

    let _ = daemon_cli(&["daemon", "stop"], &state, &[]);
    wait_for_daemon_stop(&state);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Spawn a local HTTP server hosting a secondary blog article that links to an
/// official spec doc (1-hop), which in turn links to a release page (2-hop),
/// plus an extra primary link to test `--max-urls` and `max_per_host`.
fn serve_primary_hop_fixture() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind primary hop fixture");
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let base_for_thread = base.clone();
    let hop2_hits = Arc::new(AtomicUsize::new(0));
    let hop2_for_thread = Arc::clone(&hop2_hits);

    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");
            let (status, body) = if path.starts_with("/blog/overview") {
                (
                    "200 OK",
                    format!(
                        "<html><head><title>Rust Async Overview Blog</title>\
                        <meta name=\"author\" content=\"Alice Writer\">\
                        <meta property=\"article:published_time\" content=\"2026-10-01\"></head>\
                        <body><article>\
                        <p>This secondary blog summarizes the new async specification and points to primary references.</p>\
                        <p>Read the <a href=\"{base_for_thread}/docs/official-spec\">official specification docs</a> \
                        and the <a href=\"{base_for_thread}/releases/v2.0\">official release notes</a> for details.</p>\
                        </article></body></html>"
                    ),
                )
            } else if path.starts_with("/docs/official-spec") {
                (
                    "200 OK",
                    format!(
                        "<html><head><title>Official Async Specification Docs</title></head>\
                        <body><article>\
                        <p>Normative primary specification detailing async cancellation semantics and memory guarantees.</p>\
                        <p>See also <a href=\"{base_for_thread}/releases/v99-two-hop\">two-hop release page</a>.</p>\
                        </article></body></html>"
                    ),
                )
            } else if path.starts_with("/releases/v99-two-hop") {
                hop2_for_thread.fetch_add(1, Ordering::SeqCst);
                (
                    "200 OK",
                    "<html><head><title>Two Hop Release</title></head><body><article>\
                    <p>This two-hop release must not be fetched during 1-hop follow-primary.</p>\
                    </article></body></html>"
                        .to_string(),
                )
            } else if path.starts_with("/releases/v2.0") {
                (
                    "200 OK",
                    "<html><head><title>Release v2.0 Notes</title></head><body><article>\
                    <p>Official v2.0 release notes introducing deterministic provenance and zero-copy parsing.</p>\
                    </article></body></html>"
                        .to_string(),
                )
            } else {
                (
                    "404 Not Found",
                    "<html><body>not found</body></html>".to_string(),
                )
            };
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    (base, hop2_hits)
}

#[test]
fn research_emits_source_tier_and_signals_in_md_and_jsonl() {
    let (base, _) = serve_primary_hop_fixture();
    let doc_url = format!("{base}/docs/official-spec");
    let blog_url = format!("{base}/blog/overview");

    let md_out = cli(&[
        "research",
        "specification",
        "--url",
        &doc_url,
        "--url",
        &blog_url,
        "--tier",
        "http",
        "--direct",
        "--md",
    ]);
    let md_stdout = String::from_utf8_lossy(&md_out.stdout);
    let md_stderr = String::from_utf8_lossy(&md_out.stderr);
    assert!(md_out.status.success(), "{md_stderr}");
    assert!(
        md_stdout.contains("[tier: official | official_docs"),
        "expected official tier header in --md output:\n{md_stdout}"
    );
    assert!(
        md_stdout.contains("[tier: secondary | "),
        "expected secondary tier header in --md output:\n{md_stdout}"
    );

    let jsonl_out = cli(&[
        "research",
        "specification",
        "--url",
        &doc_url,
        "--url",
        &blog_url,
        "--tier",
        "http",
        "--direct",
        "--format",
        "jsonl",
    ]);
    let jsonl_stdout = String::from_utf8_lossy(&jsonl_out.stdout);
    let jsonl_stderr = String::from_utf8_lossy(&jsonl_out.stderr);
    assert!(jsonl_out.status.success(), "{jsonl_stderr}");
    let rows: Vec<serde_json::Value> = jsonl_stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("valid jsonl row"))
        .collect();
    assert!(!rows.is_empty());
    let official_row = rows
        .iter()
        .find(|r| r["source_url"].as_str() == Some(doc_url.as_str()))
        .expect("official doc row");
    assert_eq!(official_row["source_tier"], "official");
    assert!(
        official_row["source_signals"]
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v == "official_docs")),
        "{official_row}"
    );
    let secondary_row = rows
        .iter()
        .find(|r| r["source_url"].as_str() == Some(blog_url.as_str()))
        .expect("secondary blog row");
    assert_eq!(secondary_row["source_tier"], "secondary");
}

#[test]
fn research_follow_primary_hops_one_level_prioritizes_primary_and_records_cited_by() {
    use std::sync::atomic::Ordering;

    let (base, hop2_hits) = serve_primary_hop_fixture();
    let blog_url = format!("{base}/blog/overview");
    let release_url = format!("{base}/releases/v2.0");

    // With --follow-primary from a single secondary blog on 127.0.0.1:
    // - host_counts starts at 1 for 127.0.0.1, so max_per_host=2 allows 1 primary hop.
    // - The highest-scoring primary link (/releases/v2.0, Primary) is followed in 1 hop.
    // - Primary source is emitted BEFORE the secondary blog with cited_by recorded.
    // - 2-hop links are never fetched.
    let md_out = cli(&[
        "research",
        "specification",
        "--url",
        &blog_url,
        "--follow-primary",
        "--max-urls",
        "4",
        "--tier",
        "http",
        "--direct",
        "--md",
    ]);
    let md_stdout = String::from_utf8_lossy(&md_out.stdout);
    let md_stderr = String::from_utf8_lossy(&md_out.stderr);
    assert!(md_out.status.success(), "{md_stderr}");

    let primary_pos = md_stdout
        .find(&format!("Source: {release_url}"))
        .unwrap_or_else(|| panic!("expected 1-hop primary source in --md:\n{md_stdout}"));
    let blog_pos = md_stdout
        .find(&format!("Source: {blog_url}"))
        .unwrap_or_else(|| panic!("expected secondary blog in --md:\n{md_stdout}"));
    assert!(
        primary_pos < blog_pos,
        "primary source must be prioritized before secondary blog:\n{md_stdout}"
    );
    assert!(
        md_stdout.contains(&format!("(cited_by: {blog_url})")),
        "expected cited_by metadata in --md header:\n{md_stdout}"
    );
    assert_eq!(
        hop2_hits.load(Ordering::SeqCst),
        0,
        "follow-primary must stop at 1 hop"
    );

    let summary: serde_json::Value = md_stderr
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|v| v["event"] == "research_summary")
        .expect("research_summary event");
    assert_eq!(summary["primary_hops_followed"], 1, "{summary}");
    assert!(summary["urls_total"].as_u64().unwrap() <= 2, "{summary}");

    // Verify JSONL output carries cited_by and source_tier on the 1-hop primary source.
    let jsonl_out = cli(&[
        "research",
        "specification",
        "--url",
        &blog_url,
        "--follow-primary",
        "--max-urls",
        "4",
        "--tier",
        "http",
        "--direct",
        "--format",
        "jsonl",
    ]);
    let jsonl_stdout = String::from_utf8_lossy(&jsonl_out.stdout);
    assert!(jsonl_out.status.success());
    let rows: Vec<serde_json::Value> = jsonl_stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("valid jsonl row"))
        .collect();
    let hopped = rows
        .iter()
        .find(|r| r["source_url"].as_str() == Some(release_url.as_str()))
        .expect("1-hop primary row in jsonl");
    assert_eq!(hopped["source_tier"], "primary");
    assert_eq!(hopped["cited_by"], blog_url.as_str());
}

#[test]
fn research_follow_primary_respects_max_urls_and_token_budget() {
    let (base, _) = serve_primary_hop_fixture();
    let blog_url = format!("{base}/blog/overview");

    // --max-urls 1 leaves 0 budget for 1-hop, so only the seed URL is fetched.
    let out = cli(&[
        "research",
        "specification",
        "--url",
        &blog_url,
        "--follow-primary",
        "--max-urls",
        "1",
        "--max-chars",
        "260",
        "--tier",
        "http",
        "--direct",
        "--md",
    ]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let summary: serde_json::Value = stderr
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|v| v["event"] == "research_summary")
        .expect("research_summary event");
    assert_eq!(summary["urls_total"], 1, "{summary}");
    assert_eq!(summary["primary_hops_followed"], 0, "{summary}");
    assert!(
        stdout.contains("[... truncated; drill down:"),
        "output should show truncation marker under --max-chars:\n{stdout}"
    );
    assert!(
        stdout.chars().count() <= 600,
        "output should stay bounded by --max-chars (including header, drill-down & References footer):\n{stdout}"
    );
}
