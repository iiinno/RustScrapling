//! One-shot commands drive Chrome directly. An Obscura that is merely present
//! is not used without `RUSTSCRAPLING_ALLOW_OBSCURA_FALLBACK=1` (#454), so it
//! must neither fail the fetch nor show up as an engine switch in the
//! receipt's `protocol` field.
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;

use serde_json::Value;

/// A document with more visible text than the ladder's 200-character floor, so
/// the fallback page is adopted rather than rejected as thin.
fn article() -> String {
    let prose = "The ladder keeps the page arriving when Obscura cannot serve it. ".repeat(10);
    format!(
        "<!doctype html><html><head><title>Ladder fixture</title></head>\
         <body><main><article><h1>Ladder fixture</h1><p>{prose}</p></article></main></body></html>"
    )
}

/// A loopback server for the fixture. Every request but the article is a 404,
/// so Chrome's own `/favicon.ico` request cannot fail the run.
fn serve() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut buffer = [0u8; 4096];
            let received = stream.read(&mut buffer).unwrap_or(0);
            let request = String::from_utf8_lossy(&buffer[..received]);
            let body = if request.starts_with("GET /article ") {
                article()
            } else {
                String::new()
            };
            let status = if body.is_empty() {
                "404 Not Found"
            } else {
                "200 OK"
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    port
}

/// The same discovery order the CLI uses, so the test runs wherever a real
/// Chrome is installed and skips elsewhere.
fn chrome() -> Option<PathBuf> {
    for var in [
        "RUSTSCRAPLING_CHROME_PATH",
        "SCRAPLING_EXECUTABLE_PATH",
        "RUSTSCRAPLING_CHROME_FOR_TESTING",
    ] {
        if let Some(path) = std::env::var_os(var)
            .map(PathBuf::from)
            .filter(|path| path.is_file())
        {
            return Some(path);
        }
    }
    if let Some(installed) = rustscrapling_browser::installed::installed_chrome() {
        return Some(installed);
    }
    [
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
        "/opt/google/chrome/chrome",
    ]
    .iter()
    .map(PathBuf::from)
    .find(|path| path.is_file())
}

#[test]
fn an_installed_obscura_is_not_used_without_the_opt_in() {
    let Some(chrome) = chrome() else {
        eprintln!("Chrome not available; ladder fallback E2E skipped");
        return;
    };
    let port = serve();
    let root = std::env::temp_dir().join(format!("rs-ladder-{}", std::process::id()));
    std::fs::create_dir_all(&root).expect("create the fixture directory");
    // A regular file that is not executable: using it would fail at once.
    let stub = root.join("obscura-stub");
    std::fs::write(&stub, b"this is not an executable").expect("write the stub");
    let url = format!("http://127.0.0.1:{port}/article");
    let output = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
        .args([
            "auto",
            "--tier",
            "browser",
            &url,
            "--format",
            "json",
            // Keep this off the daemon path, which owns its own browser.
            "--retries",
            "1",
        ])
        .env("RUSTSCRAPLING_OBSCURA_PATH", &stub)
        .env("RUSTSCRAPLING_CHROME_PATH", &chrome)
        .env_remove("RUSTSCRAPLING_ALLOW_OBSCURA_FALLBACK")
        .output()
        .expect("run the CLI");
    let _ = std::fs::remove_dir_all(&root);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let receipt: Value = serde_json::from_slice(&output.stdout).expect("a JSON receipt");
    assert_eq!(receipt["protocol"], "CDP", "{receipt}");
    assert_eq!(receipt["status"], 200, "{receipt}");
    let text = receipt["content"]["text"].as_str().unwrap_or_default();
    assert!(text.contains("Ladder fixture"), "{receipt}");
}

#[test]
fn a_pinned_engine_is_never_switched() {
    let Some(chrome) = chrome() else {
        eprintln!("Chrome not available; pinned engine E2E skipped");
        return;
    };
    let port = serve();
    let url = format!("http://127.0.0.1:{port}/article");
    let executable = chrome.display().to_string();
    let output = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
        .args([
            "auto",
            "--tier",
            "browser",
            &url,
            "--format",
            "json",
            "--chrome-path",
            &executable,
            "--retries",
            "1",
        ])
        .output()
        .expect("run the CLI");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let receipt: Value = serde_json::from_slice(&output.stdout).expect("a JSON receipt");
    assert_eq!(receipt["status"], 200, "{receipt}");
    assert_eq!(
        receipt["protocol"], "CDP",
        "an explicit engine must not report a switch: {receipt}"
    );
}
