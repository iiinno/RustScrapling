//! Fast localhost CLI tests for Issue #145 post-render content guards:
//! zero-width-only -> `empty`, TypeError screen -> `render_failed` with snippet,
//! tagline-only -> success with `warnings: ["thin_content"]`, normal article -> unaffected.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;

use serde_json::Value;

fn serve_fixtures() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut buffer = [0u8; 4096];
            let received = stream.read(&mut buffer).unwrap_or(0);
            let request = String::from_utf8_lossy(&buffer[..received]);
            let body = if request.starts_with("GET /zero-width ") {
                "<!doctype html><html><head><title>Blank</title></head><body>\
                 <div id=\"root\">\u{200b}\u{200c}\u{200d}\u{feff}\u{2060}\u{180e}</div></body></html>"
                    .to_owned()
            } else if request.starts_with("GET /type-error ") {
                "<!doctype html><html><body><h1>Unhandled Runtime Error</h1>\
                 <pre>TypeError: Cannot read properties of undefined (reading 'title')</pre>\
                 </body></html>"
                    .to_owned()
            } else if request.starts_with("GET /tagline ") {
                "<!doctype html><html><body><h1>Acme</h1><p>Build fast, ship faster.</p></body></html>"
                    .to_owned()
            } else if request.starts_with("GET /article ") {
                let prose =
                    "RustScrapling extracts structured article content reliably across pages. "
                        .repeat(6);
                format!(
                    "<!doctype html><html><body><main><article><h1>Guide</h1><p>{prose}</p>\
                     </article></main></body></html>"
                )
            } else {
                String::new()
            };
            let status = if body.is_empty() {
                "404 Not Found"
            } else {
                "200 OK"
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    port
}

fn run_cli_get(url: &str) -> (bool, Value) {
    let output = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
        .args([
            "auto",
            "--tier",
            "http",
            url,
            "--format",
            "json",
            "--retries",
            "1",
        ])
        .output()
        .expect("run rustscrapling CLI");
    let raw = if output.status.success() {
        &output.stdout
    } else if !output.stderr.is_empty() {
        &output.stderr
    } else {
        &output.stdout
    };
    let value: Value = serde_json::from_slice(raw).unwrap_or_else(|err| {
        panic!(
            "expected JSON output (parse error: {err})\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (output.status.success(), value)
}

#[test]
fn cli_post_render_guards_classify_zero_width_error_tagline_and_article() {
    let port = serve_fixtures();

    // 1. Zero-width-only page -> fails with `empty`
    let (ok, json) = run_cli_get(&format!("http://127.0.0.1:{port}/zero-width"));
    assert!(!ok, "zero-width-only page must fail: {json}");
    assert_eq!(json["error"]["kind"], "empty", "{json}");

    // 2. Client-side error screen with TypeError -> fails with `render_failed` + snippet
    let (ok, json) = run_cli_get(&format!("http://127.0.0.1:{port}/type-error"));
    assert!(!ok, "TypeError screen must fail: {json}");
    assert_eq!(json["error"]["kind"], "render_failed", "{json}");
    let msg = json["error"]["message"].as_str().unwrap_or_default();
    assert!(
        msg.contains("TypeError: Cannot read properties of undefined"),
        "error message must include exception text: {json}"
    );

    // 3. Tagline-only page -> succeeds with `warnings: ["thin_content"]`
    let (ok, json) = run_cli_get(&format!("http://127.0.0.1:{port}/tagline"));
    assert!(ok, "tagline-only page must succeed: {json}");
    assert_eq!(
        json["warnings"],
        serde_json::json!(["thin_content"]),
        "{json}"
    );

    // 4. Normal article -> succeeds with no warnings
    let (ok, json) = run_cli_get(&format!("http://127.0.0.1:{port}/article"));
    assert!(ok, "normal article must succeed: {json}");
    assert!(
        json.get("warnings").is_none(),
        "normal article must be unaffected: {json}"
    );
}
