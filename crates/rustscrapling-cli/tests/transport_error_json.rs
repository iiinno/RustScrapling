//! Issue #150: verify CLI error JSON exposes distinct transport error kinds and hints.

use serde_json::Value;
use std::net::TcpListener;
use std::process::Command;

fn run_cli_error(args: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
        .args(args)
        .output()
        .expect("run rustscrapling CLI");
    assert!(
        !output.status.success(),
        "expected CLI failure, got stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    serde_json::from_str::<Value>(stderr.trim())
        .unwrap_or_else(|e| panic!("expected JSON error on stderr, got {stderr:?}: {e}"))
}

#[test]
fn cli_error_json_distinguishes_refused_tls_handshake_and_eof() {
    // 1. Connection refused
    let dead_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_port = dead_listener.local_addr().unwrap().port();
    drop(dead_listener);

    let refused = run_cli_error(&[
        "auto",
        "--tier",
        "http",
        "--direct",
        "--retries",
        "0",
        "--timeout",
        "5",
        &format!("http://127.0.0.1:{dead_port}/"),
    ]);
    assert_eq!(refused["error"]["kind"], "connection_refused", "{refused}");
    let refused_hint = refused["error"]["hint"].as_str().unwrap_or("");
    assert!(!refused_hint.is_empty(), "{refused}");

    // 2. TLS handshake failure (server speaks plaintext to https://)
    let bad_tls = TcpListener::bind("127.0.0.1:0").unwrap();
    let bad_tls_port = bad_tls.local_addr().unwrap().port();
    let tls_handle = std::thread::spawn(move || {
        use std::io::Write;
        if let Ok((mut stream, _)) = bad_tls.accept() {
            let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n");
        }
    });
    let tls_err = run_cli_error(&[
        "auto",
        "--tier",
        "http",
        "--direct",
        "--retries",
        "0",
        "--timeout",
        "5",
        &format!("https://127.0.0.1:{bad_tls_port}/"),
    ]);
    let _ = tls_handle.join();
    assert_eq!(tls_err["error"]["kind"], "tls_handshake", "{tls_err}");
    let tls_hint = tls_err["error"]["hint"].as_str().unwrap_or("");
    assert!(!tls_hint.is_empty(), "{tls_err}");

    // 3. Post-handshake / mid-response unexpected EOF (server closes after reading request)
    let eof_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let eof_port = eof_listener.local_addr().unwrap().port();
    let eof_handle = std::thread::spawn(move || {
        use std::io::Read;
        if let Ok((mut stream, _)) = eof_listener.accept() {
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            drop(stream);
        }
    });
    let eof_err = run_cli_error(&[
        "auto",
        "--tier",
        "http",
        "--direct",
        "--retries",
        "0",
        "--timeout",
        "5",
        &format!("http://127.0.0.1:{eof_port}/"),
    ]);
    let _ = eof_handle.join();
    let eof_kind = eof_err["error"]["kind"].as_str().unwrap_or("");
    assert!(
        eof_kind == "unexpected_eof" || eof_kind == "connection_reset",
        "expected unexpected_eof or connection_reset, got {eof_err}"
    );
    let eof_hint = eof_err["error"]["hint"].as_str().unwrap_or("");
    assert!(!eof_hint.is_empty(), "{eof_err}");

    assert_ne!(refused_hint, tls_hint);
    assert_ne!(tls_hint, eof_hint);
    assert_ne!(refused_hint, eof_hint);
}
