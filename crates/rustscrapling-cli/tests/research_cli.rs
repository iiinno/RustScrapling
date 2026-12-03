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

fn cli(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
        .args(args)
        .env_remove("RUSTXNG_ENDPOINT")
        .env_remove("RUSTSCRAPLING_SEARCH_PROVIDER_URL")
        .env_remove("RUSTSCRAPLING_SEARCH_PROVIDER_CMD")
        .output()
        .unwrap()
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
