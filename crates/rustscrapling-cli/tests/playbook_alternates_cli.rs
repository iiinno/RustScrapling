use serde_json::Value;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;

fn spawn_amp_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            // Chrome keeps a spare connection open without sending a request,
            // so each connection needs its own thread.
            std::thread::spawn(move || {
                let mut stream = stream;
                let mut buf = [0u8; 4096];
                let Ok(n) = stream.read(&mut buf) else {
                    return;
                };
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (status, reason, body) = match path {
                "/article" => (
                    403,
                    "Forbidden",
                    r#"<!doctype html><html><head><link rel="amphtml" href="/amp/article"></head><body><h1>Access Denied</h1></body></html>"#.to_owned(),
                ),
                "/amp/article" => (
                    200,
                    "OK",
                    format!(
                        "<!doctype html><html><head><title>CLI AMP Article</title></head><body><article><h1>CLI AMP Article</h1><p>{}</p></article></body></html>",
                        "Full article body delivered via first-party AMP endpoint. ".repeat(10)
                    ),
                ),
                _ => (404, "Not Found", "not found".to_owned()),
            };
                let resp = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
                let _ = stream.write_all(resp.as_bytes());
            });
        }
    });
    format!("http://127.0.0.1:{}", addr.port())
}

#[test]
fn cli_json_output_includes_source_metadata_for_alternate_endpoint() {
    let base = spawn_amp_server();
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let state = std::env::temp_dir().join(format!(
        "rustscrapling_alt_cli_daemon_{}.json",
        std::process::id()
    ));
    let out = Command::new(bin)
        .args([
            "auto",
            "--tier",
            "browser",
            &format!("{base}/article"),
            "--format",
            "json",
            "--direct",
        ])
        .env("RUSTSCRAPLING_DAEMON_STATE_FILE", &state)
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .output()
        .expect("run rustscrapling fetch");
    assert!(
        out.status.success(),
        "cli failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid JSON output");
    assert_eq!(doc["source"]["via"], "alternate");
    assert_eq!(doc["source"]["alternate_id"], "amphtml");
    assert_eq!(doc["source"]["url"], format!("{base}/amp/article"));
    assert!(doc["content"]["text"]
        .as_str()
        .unwrap_or_default()
        .contains("Full article body delivered via first-party AMP endpoint"));
}
