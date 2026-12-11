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
            .map(|v| v["text"].as_str().unwrap().to_string())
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
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0]["engine"], "ddg");
    assert_eq!(attempts[0]["outcome"], "blocked");
    assert_eq!(attempts[1]["engine"], "mojeek");
    assert_eq!(attempts[1]["outcome"], "ok");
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
