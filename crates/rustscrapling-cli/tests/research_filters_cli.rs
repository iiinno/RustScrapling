//! Integration tests for `rscr research` multilingual parallel search and
//! precision condition filters (#304):
//! - `--langs` parallel cross-lingual queries, deduplication, balanced budgeting, `[lang: ...]` tags
//! - `--since` / `--after` / `--before` query `time_range` + post-fetch `published_at` / `Last-Modified` filtering
//! - `--site` / `--exclude-site` / `--filetype` query operators + post-fetch enforcement

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::{Arc, Mutex};

use serde_json::Value;

fn cli(args: &[&str]) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rustscrapling"));
    let isolated_state = std::env::temp_dir().join(format!(
        "rustscrapling-research-filters-no-daemon-{}.json",
        std::process::id()
    ));
    cmd.args(args)
        .env("RUSTSCRAPLING_DAEMON_STATE_FILE", isolated_state)
        .env_remove("RUSTXNG_ENDPOINT")
        .env_remove("RUSTSCRAPLING_SEARCH_PROVIDER_URL")
        .env_remove("RUSTSCRAPLING_SEARCH_PROVIDER_CMD")
        .env_remove("RUSTSCRAPLING_BUILTIN_SEARCH_DDG_URL")
        .env_remove("RUSTSCRAPLING_BUILTIN_SEARCH_MOJEEK_URL")
        .env_remove("RUSTSCRAPLING_BUILTIN_SEARCH_BING_URL");
    cmd.output().expect("run rustscrapling")
}

/// Build a minimal valid single-page PDF containing `text` so `extract_pdf_page` succeeds.
fn minimal_pdf(text: &str) -> Vec<u8> {
    let stream_body = format!("BT /F1 12 Tf 72 720 Td ({text}) Tj ET");
    let obj1 = "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n";
    let obj2 = "2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n";
    let obj3 = "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>\nendobj\n";
    let obj4 = format!(
        "4 0 obj\n<< /Length {} >>\nstream\n{}\nendstream\nendobj\n",
        stream_body.len(),
        stream_body
    );
    let obj5 = "5 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n";

    let mut pdf = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.4\n");
    let mut offsets = Vec::new();
    for obj in [obj1, obj2, obj3, obj4.as_str(), obj5] {
        offsets.push(pdf.len());
        pdf.extend_from_slice(obj.as_bytes());
    }
    let xref_offset = pdf.len();
    pdf.extend_from_slice(b"xref\n0 6\n0000000000 65535 f \n");
    for off in offsets {
        pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!("trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n").as_bytes(),
    );
    pdf
}

struct MockServer {
    base_url: String,
    search_requests: Arc<Mutex<Vec<String>>>,
}

fn spawn_filter_fixture_server() -> MockServer {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind localhost");
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let base_clone = base_url.clone();
    let search_requests = Arc::new(Mutex::new(Vec::new()));
    let req_log = Arc::clone(&search_requests);

    let pdf_bytes = minimal_pdf("RustScrapling precision PDF specification report for 2026.");

    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                continue;
            }
            loop {
                let mut hdr = String::new();
                if reader.read_line(&mut hdr).unwrap_or(0) <= 2 {
                    break;
                }
            }
            let target = request_line
                .split_whitespace()
                .nth(1)
                .unwrap_or("/")
                .to_string();

            let (status, content_type, extra_headers, body): (&str, &str, &str, Vec<u8>) = if target
                .starts_with("/search?")
            {
                req_log.lock().unwrap().push(target.clone());
                let results = if target.contains("language=ja") {
                    serde_json::json!({
                        "results": [
                            { "url": format!("{base_clone}/ja-unique"), "title": "JA Unique", "content": "Japanese primary guide" },
                            { "url": format!("{base_clone}/shared?utm_source=ja"), "title": "Shared Article", "content": "Shared cross-lingual" }
                        ]
                    })
                } else if target.contains("language=en") {
                    serde_json::json!({
                        "results": [
                            { "url": format!("{base_clone}/en-unique"), "title": "EN Unique", "content": "English primary guide" },
                            { "url": format!("{base_clone}/shared"), "title": "Shared Article", "content": "Shared cross-lingual" }
                        ]
                    })
                } else if target.contains("filetype%3Apdf") || target.contains("filetype:pdf") {
                    serde_json::json!({
                        "results": [
                            { "url": format!("{base_clone}/report.pdf"), "title": "PDF Spec", "content": "PDF report" },
                            { "url": format!("{base_clone}/en-unique"), "title": "HTML Intruder", "content": "Not a PDF" }
                        ]
                    })
                } else if target.contains("site%3A") || target.contains("site:") {
                    serde_json::json!({
                        "results": [
                            { "url": format!("{base_clone}/fresh-2026"), "title": "Allowed Local", "content": "Fresh 2026" },
                            { "url": "https://blocked.example.com/spam", "title": "Excluded Host", "content": "Should be filtered" }
                        ]
                    })
                } else {
                    serde_json::json!({
                        "results": [
                            { "url": format!("{base_clone}/fresh-2026"), "title": "Fresh 2026", "content": "2026 release" },
                            { "url": format!("{base_clone}/stale-meta-2023"), "title": "Stale 2023", "content": "Old meta" },
                            { "url": format!("{base_clone}/stale-header-2024"), "title": "Stale Header", "content": "Old last-modified" }
                        ]
                    })
                };
                (
                    "200 OK",
                    "application/json",
                    "",
                    results.to_string().into_bytes(),
                )
            } else if target == "/ja-unique" {
                let html = "<!doctype html><html lang=\"ja\"><head><title>日本語一次資料</title>\
                        <meta property=\"article:published_time\" content=\"2026-06-10T09:00:00+09:00\"></head>\
                        <body><article><p>日本語の一次資料です。RustScraplingの多言語並列リサーチ機能は言語ごとに重複を統合して出力します。</p></article></body></html>";
                (
                    "200 OK",
                    "text/html; charset=utf-8",
                    "",
                    html.as_bytes().to_vec(),
                )
            } else if target == "/en-unique" {
                let html = "<!doctype html><html lang=\"en\"><head><title>English Primary Guide</title>\
                        <meta property=\"article:published_time\" content=\"2026-06-11T12:00:00Z\"></head>\
                        <body><article><p>English primary specification discussing RustScrapling cross-lingual search and balanced token budgeting across languages.</p></article></body></html>";
                (
                    "200 OK",
                    "text/html; charset=utf-8",
                    "",
                    html.as_bytes().to_vec(),
                )
            } else if target.starts_with("/shared") {
                let html = "<!doctype html><html><head><title>Shared Spec</title></head>\
                        <body><article><p>Shared multilingual specification document that should appear exactly once after deduplication.</p></article></body></html>";
                (
                    "200 OK",
                    "text/html; charset=utf-8",
                    "",
                    html.as_bytes().to_vec(),
                )
            } else if target == "/fresh-2026" {
                let html = "<!doctype html><html><head><title>Fresh 2026 Release</title>\
                        <script type=\"application/ld+json\">{\"@context\":\"https://schema.org\",\"@type\":\"Article\",\"datePublished\":\"2026-06-10\"}</script></head>\
                        <body><article><p>Fresh 2026 article with structured JSON-LD publication date inside the requested window.</p></article></body></html>";
                (
                    "200 OK",
                    "text/html; charset=utf-8",
                    "",
                    html.as_bytes().to_vec(),
                )
            } else if target == "/stale-meta-2023" {
                let html = "<!doctype html><html><head><title>Stale 2023 Article</title>\
                        <meta property=\"article:published_time\" content=\"2023-01-15T00:00:00Z\"></head>\
                        <body><article><p>Outdated 2023 article that slipped past search engine time filters and must be dropped post-fetch.</p></article></body></html>";
                (
                    "200 OK",
                    "text/html; charset=utf-8",
                    "",
                    html.as_bytes().to_vec(),
                )
            } else if target == "/stale-header-2024" {
                let html = "<!doctype html><html><head><title>Stale Header 2024</title></head>\
                        <body><article><p>Article without HTML date tags whose HTTP Last-Modified header is from 2024 and must be filtered out.</p></article></body></html>";
                (
                    "200 OK",
                    "text/html; charset=utf-8",
                    "Last-Modified: Mon, 01 Jan 2024 00:00:00 GMT\r\n",
                    html.as_bytes().to_vec(),
                )
            } else if target == "/report.pdf" {
                (
                    "200 OK",
                    "application/pdf",
                    "Last-Modified: Wed, 10 Jun 2026 08:00:00 GMT\r\n",
                    pdf_bytes.clone(),
                )
            } else {
                ("404 Not Found", "text/plain", "", b"not found".to_vec())
            };

            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
            let _ = stream.read(&mut [0u8; 1]);
        }
    });

    MockServer {
        base_url,
        search_requests,
    }
}

#[test]
fn research_multilang_parallel_dedup_and_lang_tags() {
    let srv = spawn_filter_fixture_server();
    let provider = format!("{}/search", srv.base_url);

    // Markdown output with --langs ja,en and tight --max-chars budget
    let out = cli(&[
        "research",
        "rustscrapling",
        "--provider-url",
        &provider,
        "--langs",
        "ja,en",
        "--max-urls",
        "4",
        "--max-chars",
        "700",
        "--tier",
        "http",
        "--direct",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("[lang: ja]"), "stdout={stdout}");
    assert!(stdout.contains("[lang: en]"), "stdout={stdout}");
    assert!(stdout.contains("日本語の一次資料"), "stdout={stdout}");
    assert!(
        stdout.contains("English primary specification"),
        "stdout={stdout}"
    );
    // Shared URL must be deduplicated across ja and en
    assert_eq!(
        stdout.matches("# Shared Spec").count(),
        1,
        "shared URL should be emitted once: stdout={stdout}"
    );

    let reqs = srv.search_requests.lock().unwrap().clone();
    assert!(
        reqs.iter().any(|r| r.contains("language=ja")),
        "expected ja search request: {reqs:?}"
    );
    assert!(
        reqs.iter().any(|r| r.contains("language=en")),
        "expected en search request: {reqs:?}"
    );

    // JSONL output includes `"lang"` field
    let out_jsonl = cli(&[
        "research",
        "rustscrapling",
        "--provider-url",
        &provider,
        "--langs",
        "ja,en",
        "--format",
        "jsonl",
        "--tier",
        "http",
        "--direct",
    ]);
    assert!(
        out_jsonl.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_jsonl.stderr)
    );
    let lines: Vec<Value> = String::from_utf8_lossy(&out_jsonl.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid jsonl"))
        .collect();
    assert!(lines.iter().any(|v| v["lang"] == "ja"), "{lines:?}");
    assert!(lines.iter().any(|v| v["lang"] == "en"), "{lines:?}");
}

#[test]
fn research_date_filters_post_filter_meta_and_last_modified() {
    let srv = spawn_filter_fixture_server();
    let provider = format!("{}/search", srv.base_url);

    let out = cli(&[
        "research",
        "release notes",
        "--provider-url",
        &provider,
        "--after",
        "2026-01-01",
        "--before",
        "2026-12-31",
        "--tier",
        "http",
        "--direct",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert!(stdout.contains("Fresh 2026 Release"), "stdout={stdout}");
    assert!(!stdout.contains("Stale 2023 Article"), "stdout={stdout}");
    assert!(!stdout.contains("Stale Header 2024"), "stdout={stdout}");

    let skipped_dates: Vec<Value> = stderr
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["event"] == "research_skipped" && v["error_kind"] == "filtered_date")
        .collect();
    assert_eq!(
        skipped_dates.len(),
        2,
        "expected 2 stale pages filtered by date, stderr={stderr}"
    );

    // Verify --since passes time_range to provider_url
    srv.search_requests.lock().unwrap().clear();
    let out_since = cli(&[
        "research",
        "release notes",
        "--provider-url",
        &provider,
        "--since",
        "7d",
        "--tier",
        "http",
        "--direct",
    ]);
    let _ = out_since;
    let reqs = srv.search_requests.lock().unwrap().clone();
    assert!(
        reqs.iter().any(|r| r.contains("time_range=week")),
        "expected time_range=week in provider request: {reqs:?}"
    );
}

#[test]
fn research_site_exclude_site_and_filetype_filters() {
    let srv = spawn_filter_fixture_server();
    let provider = format!("{}/search", srv.base_url);

    // 1. --site + --exclude-site sends operators and filters out disallowed host
    let out_site = cli(&[
        "research",
        "spec",
        "--provider-url",
        &provider,
        "--site",
        "127.0.0.1",
        "--exclude-site",
        "blocked.example.com",
        "--tier",
        "http",
        "--direct",
    ]);
    assert!(
        out_site.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_site.stderr)
    );
    let stdout_site = String::from_utf8_lossy(&out_site.stdout);
    let stderr_site = String::from_utf8_lossy(&out_site.stderr);
    assert!(
        stdout_site.contains("Fresh 2026 Release"),
        "stdout={stdout_site}"
    );
    assert!(
        stderr_site.contains("\"error_kind\":\"filtered_site\""),
        "expected filtered_site skip for excluded host: {stderr_site}"
    );

    let reqs = srv.search_requests.lock().unwrap().clone();
    assert!(
        reqs.iter()
            .any(|r| r.contains("site%3A127.0.0.1") && r.contains("-site%3Ablocked.example.com")),
        "expected site and -site operators in provider query: {reqs:?}"
    );

    // 2. --filetype pdf sends filetype:pdf and post-filters out HTML intruder
    srv.search_requests.lock().unwrap().clear();
    let out_pdf = cli(&[
        "research",
        "spec",
        "--provider-url",
        &provider,
        "--filetype",
        "pdf",
        "--tier",
        "http",
        "--direct",
    ]);
    assert!(
        out_pdf.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_pdf.stderr)
    );
    let stdout_pdf = String::from_utf8_lossy(&out_pdf.stdout);
    let stderr_pdf = String::from_utf8_lossy(&out_pdf.stderr);
    assert!(
        stdout_pdf.contains("RustScrapling precision PDF specification"),
        "stdout={stdout_pdf}"
    );
    assert!(
        !stdout_pdf.contains("English Primary Guide"),
        "HTML page should have been filtered out: stdout={stdout_pdf}"
    );
    assert!(
        stderr_pdf.contains("\"error_kind\":\"filtered_filetype\""),
        "expected filtered_filetype skip: {stderr_pdf}"
    );
}

#[test]
fn research_invalid_date_range_fails_fast() {
    let out = cli(&[
        "research",
        "rust",
        "--after",
        "2026-12-31",
        "--before",
        "2026-01-01",
    ]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("invalid date range"), "stderr={stderr}");
}
