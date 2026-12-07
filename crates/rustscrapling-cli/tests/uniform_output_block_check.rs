//! Issue #146: bot-check, block, and empty-page detection must run in one
//! shared gate BEFORE output formatting, so exit codes and structured error
//! kinds never diverge across `--format` (`json`, `ndjson`, `md`, `text`,
//! `html`) or across CLI commands (`get`, `auto`, `scrape`, `extract`).

use serde_json::Value;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Output};

const AMAZON_CAPTCHA_EN: &str = r#"<!doctype html>
<html lang="en">
<head><title>Amazon.com</title></head>
<body>
  <h4>Enter the characters you see below</h4>
  <p>Sorry, we just need to make sure you&#39;re not a robot. For best results, please make sure your browser is accepting cookies.</p>
  <form action="/errors/validateCaptcha" method="get">
    <label for="captchacharacters">Type the characters you see in this image:</label>
    <input id="captchacharacters" name="field-keywords" type="text">
    <button type="submit">Continue shopping</button>
  </form>
</body>
</html>"#;

const AMAZON_CAPTCHA_JA: &str = r#"<!doctype html>
<html lang="ja">
<head><meta charset="utf-8"><title>Amazon.co.jp</title></head>
<body>
  <h4>下に表示されている文字を入力してください</h4>
  <p>申し訳ありませんが、ロボットではないことを確認する必要があります。</p>
</body>
</html>"#;

const EMPTY_HTML: &str =
    "<!doctype html><html><head><title>Blank</title></head><body></body></html>";

fn start_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind localhost");
    let addr = listener.local_addr().expect("local addr");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]);
                let path = head
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");
                let response = match path {
                    "/no-content" => {
                        "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_owned()
                    }
                    _ => {
                        let body = match path {
                            "/amazon-en" => AMAZON_CAPTCHA_EN,
                            "/amazon-ja" => AMAZON_CAPTCHA_JA,
                            "/empty" => EMPTY_HTML,
                            _ => "<html><body><main><h1>OK</h1><p>Normal page content.</p></main></body></html>",
                        };
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                };
                let _ = stream.write_all(response.as_bytes());
            });
        }
    });
    format!("http://{addr}")
}

fn run_cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
        .args(args)
        .env("NO_PROXY", "127.0.0.1")
        .env("no_proxy", "127.0.0.1")
        .output()
        .expect("run rustscrapling CLI")
}

fn assert_structured_failure(output: &Output, expected_kind: &str, context: &str) {
    let expected_code = match expected_kind {
        "source_refused" | "blocked" => 4,
        "empty" | "needs_rendering" | "render_failed" | "thin" => 6,
        _ => 1,
    };
    assert_eq!(
        output.status.code(),
        Some(expected_code),
        "{context}: expected exit code {expected_code}, got {:?}, stdout={}, stderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.is_empty(),
        "{context}: expected empty stdout on failure, got {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let err: Value = serde_json::from_slice(&output.stderr).unwrap_or_else(|e| {
        panic!(
            "{context}: stderr must be structured JSON ({e}), got: {}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    assert_eq!(err["schema_version"], 1, "{context}: {err}");
    assert_eq!(err["error"]["kind"], expected_kind, "{context}: {err}");
    assert!(
        err["error"]["hint"]
            .as_str()
            .is_some_and(|h| !h.trim().is_empty()),
        "{context}: expected non-empty error.hint in {err}"
    );
}

#[test]
fn bot_check_and_empty_pages_fail_uniformly_across_all_formats_and_commands() {
    let base = start_server();
    let amazon_en = format!("{base}/amazon-en");
    let amazon_ja = format!("{base}/amazon-ja");
    let empty_url = format!("{base}/empty");

    // 1. `get` across all 5 output formats: identical exit code and error.kind.
    for (url, expected_kind) in [
        (&amazon_en, "source_refused"),
        (&amazon_ja, "source_refused"),
        (&empty_url, "empty"),
    ] {
        for format in ["json", "ndjson", "md", "text", "html"] {
            let output = run_cli(&["get", url, "--direct", "--format", format]);
            assert_structured_failure(
                &output,
                expected_kind,
                &format!("get {url} --format {format}"),
            );
        }
    }

    // 2. `auto` across json/text/md/html (with nonexistent browser so it stays fast/deterministic).
    for format in ["json", "text", "md", "html"] {
        let output = run_cli(&[
            "auto",
            &amazon_en,
            "--direct",
            "--chrome-path",
            "/nonexistent/rustscrapling-test-chrome",
            "--format",
            format,
        ]);
        assert_structured_failure(
            &output,
            "source_refused",
            &format!("auto --format {format}"),
        );
    }

    // 3. `scrape` must also reject Amazon bot-check and empty pages.
    let scrape_blocked = run_cli(&["scrape", &amazon_en, "--direct"]);
    assert_structured_failure(&scrape_blocked, "source_refused", "scrape amazon-en");
    let scrape_empty = run_cli(&["scrape", &empty_url, "--direct"]);
    assert_structured_failure(&scrape_empty, "empty", "scrape empty");

    // 4. `extract get` across .html, .md, .txt must reject without writing any file.
    let dir = std::env::temp_dir().join(format!("rs-issue-146-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    for ext in ["html", "md", "txt"] {
        let out_path = dir.join(format!("amazon.{ext}"));
        let out_str = out_path.to_string_lossy().into_owned();
        let output = run_cli(&["extract", "get", &amazon_en, &out_str]);
        assert_structured_failure(&output, "source_refused", &format!("extract get .{ext}"));
        assert!(
            !out_path.exists(),
            "extract get .{ext} must not write file on blocked page"
        );
    }

    // 5. Body-less success responses (204 No Content, DELETE) must succeed.
    let no_content_url = format!("{base}/no-content");
    for format in ["json", "ndjson", "md", "text", "html"] {
        let output = run_cli(&["delete", &no_content_url, "--direct", "--format", format]);
        assert!(
            output.status.success(),
            "delete 204 --format {format} should succeed, stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let get_204 = run_cli(&["get", &no_content_url, "--direct", "--format", "json"]);
    assert!(
        get_204.status.success(),
        "get 204 should succeed, stderr={}",
        String::from_utf8_lossy(&get_204.stderr)
    );
    let del_out = dir.join("deleted.txt");
    let del_out_str = del_out.to_string_lossy().into_owned();
    let extract_del = run_cli(&["extract", "delete", &no_content_url, &del_out_str]);
    assert!(
        extract_del.status.success(),
        "extract delete 204 should succeed, stderr={}",
        String::from_utf8_lossy(&extract_del.stderr)
    );
    assert_eq!(std::fs::read_to_string(&del_out).unwrap(), "");
    let _ = std::fs::remove_dir_all(&dir);
}
