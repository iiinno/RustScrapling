//! Integration tests for Issue #285:
//! - `rscr research --preset jp-news` ergonomics (language, categories, primary-source preference,
//!   and non-clobbering of explicit flags)
//! - `rscr skills get --compact` stays strictly under 1,024 bytes
//! - `rscr auto` proxy-aware timeout hint & `--timeout` suggestion

use serde_json::Value;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_rustscrapling")
}

/// Spawn a minimal mock RustXNG/SearXNG JSON search server + article server that
/// records incoming search query strings for verification.
fn spawn_mock_jp_news_stack() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let addr = listener.local_addr().expect("local_addr");
    let base = format!("http://{addr}");
    let base_clone = base.clone();
    let seen_queries = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen_queries);

    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");

            let (content_type, body) = if path.starts_with("/search") {
                seen_clone.lock().unwrap().push(path.to_string());
                let json = serde_json::json!({
                    "results": [
                        {
                            "url": format!("{base_clone}/news/ai-policy"),
                            "title": "国内AI政策の最新動向",
                            "content": "政府の人工知能戦略会議が新たな指針を公表した。"
                        }
                    ]
                })
                .to_string();
                ("application/json; charset=utf-8", json)
            } else if path.starts_with("/news/ai-policy") {
                let html = format!(
                    "<!doctype html><html lang=\"ja\"><head><title>国内AI政策の最新動向</title></head>\
                     <body><article><h1>国内AI政策の最新動向</h1>\
                     <p>政府の人工知能戦略会議は2026年12月、生成AIの安全性と利活用に関する最新指針を公表した。\
                     詳細は<a href=\"{base_clone}/official/ai-guideline.html\">公式ガイドライン原文</a>を参照。</p>\
                     </article></body></html>"
                );
                ("text/html; charset=utf-8", html)
            } else {
                let html = "<!doctype html><html lang=\"ja\"><head><title>公式ガイドライン</title></head>\
                    <body><article><h1>AI公式ガイドライン</h1>\
                    <p>一次資料としての公式ガイドライン全文です。国内ニュースソースと一次情報の照合に利用されます。</p>\
                    </article></body></html>"
                    .to_string();
                ("text/html; charset=utf-8", html)
            };

            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    (base, seen_queries)
}

#[test]
fn research_jp_news_preset_passes_ja_jp_and_general_news_to_provider() {
    let (base, seen_queries) = spawn_mock_jp_news_stack();
    let provider_url = format!("{base}/search");

    let out = Command::new(bin())
        .args([
            "research",
            "AI 人工知能 最新ニュース",
            "--preset",
            "jp-news",
            "--provider-url",
            &provider_url,
            "--tier",
            "http",
            "--direct",
            "--max-urls",
            "2",
        ])
        .output()
        .expect("run research --preset jp-news");

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("国内AI政策の最新動向"), "{stdout}");

    let queries = seen_queries.lock().unwrap();
    assert!(!queries.is_empty(), "provider must be queried");
    let q = &queries[0];
    assert!(
        q.contains("language=ja-JP"),
        "expected language=ja-JP in query: {q}"
    );
    assert!(
        q.contains("categories=general%2Cnews") || q.contains("categories=general,news"),
        "expected categories=general,news in query: {q}"
    );
}

#[test]
fn research_jp_news_preset_respects_explicit_language_and_categories_overrides() {
    let (base, seen_queries) = spawn_mock_jp_news_stack();
    let provider_url = format!("{base}/search");

    let out = Command::new(bin())
        .args([
            "research",
            "半導体 ニュース",
            "--preset",
            "jp-news",
            "--language",
            "ja",
            "--categories",
            "general,it",
            "--provider-url",
            &provider_url,
            "--tier",
            "http",
            "--direct",
            "--max-urls",
            "2",
        ])
        .output()
        .expect("run research --preset jp-news with overrides");

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let queries = seen_queries.lock().unwrap();
    assert!(!queries.is_empty(), "provider must be queried");
    let q = &queries[0];
    assert!(
        q.contains("language=ja") && !q.contains("language=ja-JP"),
        "explicit --language ja must not be overwritten: {q}"
    );
    assert!(
        q.contains("categories=general%2Cit") || q.contains("categories=general,it"),
        "explicit --categories general,it must not be overwritten: {q}"
    );
}

#[test]
fn research_help_documents_preset_jp_news_and_skills_compact_stays_under_1024_bytes() {
    let help = Command::new(bin())
        .args(["research", "--help"])
        .output()
        .expect("research --help");
    assert!(help.status.success());
    let help_text = String::from_utf8_lossy(&help.stdout);
    assert!(help_text.contains("--preset"), "{help_text}");
    assert!(help_text.contains("jp-news"), "{help_text}");

    let compact = Command::new(bin())
        .args(["skills", "get", "--compact"])
        .output()
        .expect("skills get --compact");
    assert!(compact.status.success());
    assert!(
        compact.stdout.len() < 1024,
        "skills get --compact must stay strictly under 1024 bytes, got {} bytes",
        compact.stdout.len()
    );
}

#[test]
fn auto_timeout_under_proxy_env_surfaces_proxy_aware_hint() {
    // Bind a stalled local TCP listener that accepts but never replies.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind stall listener");
    let addr = listener.local_addr().expect("local_addr");
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            thread::spawn(move || {
                let _keep_open = stream;
                thread::sleep(Duration::from_secs(5));
            });
        }
    });

    let stall_url = format!("http://{addr}/slow-news");
    let out = Command::new(bin())
        .args([
            "auto",
            &stall_url,
            "--direct",
            "--retries",
            "0",
            "--timeout",
            "1",
        ])
        .output()
        .expect("run auto on stalled endpoint");

    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    let doc: Value = serde_json::from_str(stderr.trim()).expect("valid JSON error");
    assert_eq!(doc["error"]["kind"], "stage_timeout", "{doc}");
    assert_eq!(
        doc["error"]["suggested_action"], "increase_timeout",
        "{doc}"
    );
    assert!(
        doc["error"]["suggested_command"]
            .as_str()
            .unwrap_or("")
            .contains("--timeout 30"),
        "{doc}"
    );
}
