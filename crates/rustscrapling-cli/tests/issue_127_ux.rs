//! Deterministic localhost CLI tests for Issue #127:
//! 1. `--max-chars` trims body down to 0 chars and reports exact minimum
//!    required chars when even the minimal JSON envelope does not fit.
//! 2. `auto` failure JSON includes `attempts: [{tier, ms, kind}]` and `final_url`.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;

use serde_json::Value;

fn spawn_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        for _ in 0..16 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req.split_whitespace().nth(1).unwrap_or("/");
            let resp = match path {
                "/article" => {
                    let body = format!(
                        "<html><head><title>Example Domain</title></head><body><article><h1>Example Domain</h1><p>{}</p></article></body></html>",
                        "This domain is for use in illustrative examples in documents. ".repeat(10)
                    );
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                }
                "/empty" => {
                    let body = "<html><head><title>Empty</title></head><body></body></html>";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                }
                _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_owned(),
            };
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    format!("http://{addr}")
}

fn run_cli(args: &[&str]) -> std::process::Output {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    Command::new(bin)
        .args(args)
        .env(
            "RUSTSCRAPLING_DAEMON_STATE",
            "/nonexistent/issue127/daemon.json",
        )
        .env_remove("RUSTSCRAPLING_CHROME_PATH")
        .env_remove("RUSTSCRAPLING_OBSCURA_PATH")
        .output()
        .expect("run rustscrapling")
}

#[test]
fn max_chars_compacts_json_envelope_and_reports_minimum_when_too_small() {
    let base = spawn_server();

    // 300 chars fits after compacting bulky metadata/headers and trimming content.
    let ok = run_cli(&[
        "auto",
        "--tier",
        "http",
        &format!("{base}/article"),
        "--direct",
        "--max-chars",
        "300",
    ]);
    assert!(
        ok.status.success(),
        "expected --max-chars 300 to succeed, stderr={}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let stdout = String::from_utf8_lossy(&ok.stdout);
    assert!(
        stdout.chars().count() <= 300,
        "output exceeded 300 chars: {}",
        stdout.chars().count()
    );
    let doc: Value = serde_json::from_str(&stdout).expect("valid JSON");
    assert_eq!(doc["truncated"], true);

    // 40 chars is smaller than even the minimal 0-char-body envelope: must report minimum chars.
    let too_small = run_cli(&[
        "auto",
        "--tier",
        "http",
        &format!("{base}/article"),
        "--direct",
        "--max-chars",
        "40",
    ]);
    assert!(!too_small.status.success());
    let err: Value = serde_json::from_slice(&too_small.stderr).expect("error JSON");
    assert_eq!(err["error"]["kind"], "invalid_request");
    let msg = err["error"]["message"].as_str().unwrap_or_default();
    assert!(
        msg.contains("minimum required:"),
        "error must report minimum required chars: {msg}"
    );
}

#[test]
fn auto_failure_json_includes_attempts_and_final_url() {
    let base = spawn_server();
    let out = run_cli(&["auto", &format!("{base}/empty"), "--direct"]);
    assert!(!out.status.success(), "empty page must fail");
    let err: Value = serde_json::from_slice(&out.stderr).expect("error JSON");
    assert_eq!(err["error"]["kind"], "empty", "{err}");
    assert_eq!(err["error"]["final_url"], format!("{base}/empty"), "{err}");
    let attempts = err["error"]["attempts"]
        .as_array()
        .expect("attempts array must be present on auto failure");
    assert!(!attempts.is_empty(), "attempts must not be empty: {err}");
    assert_eq!(attempts[0]["tier"], "http");
    assert!(attempts[0]["ms"].is_u64());
    assert_eq!(attempts[0]["kind"], "empty");
}
