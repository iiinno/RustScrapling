//! Integration tests for the Persona consistency engine CLI (#310).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::Value;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_rustscrapling")
}

type CapturedHeaders = Arc<Mutex<Vec<(String, String)>>>;

/// Spawn a one-shot local HTTP server that captures incoming request headers
/// and returns a valid HTML article page.
fn spawn_header_echo_server() -> (String, CapturedHeaders) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let captured: CapturedHeaders = Arc::new(Mutex::new(Vec::new()));
    let captured_bg = Arc::clone(&captured);

    thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            let raw = String::from_utf8_lossy(&buf[..n]);
            let mut headers = Vec::new();
            for line in raw.lines().skip(1) {
                if line.trim().is_empty() {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
                }
            }
            *captured_bg.lock().unwrap() = headers;

            let body = "<html><head><title>Persona Echo</title></head><body><main><article><h1>Persona Echo Page</h1><p>This is a deterministic local observation page with enough prose to pass content validation cleanly.</p></article></main></body></html>";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    (format!("http://{addr}/page"), captured)
}

#[test]
fn persona_list_and_show_report_consistent_builtin_presets() {
    let list_out = Command::new(bin())
        .args(["doctor", "persona", "list"])
        .output()
        .expect("run persona list");
    assert!(
        list_out.status.success(),
        "persona list failed: {}",
        String::from_utf8_lossy(&list_out.stderr)
    );
    let list_doc: Value = serde_json::from_slice(&list_out.stdout).expect("valid JSON");
    assert_eq!(list_doc["schema_version"], 1);
    let presets = list_doc["presets"].as_array().expect("presets array");
    assert!(presets.len() >= 5);
    for preset in presets {
        assert_eq!(preset["consistent"], true, "preset={preset}");
        assert_eq!(preset["error_count"], 0);
        assert_eq!(preset["warning_count"], 0);
    }

    let show_out = Command::new(bin())
        .args(["doctor", "persona", "show", "chrome_mac_ja"])
        .output()
        .expect("run persona show");
    assert!(show_out.status.success());
    let show_doc: Value = serde_json::from_slice(&show_out.stdout).expect("valid JSON");
    assert_eq!(show_doc["persona"]["id"], "chrome_mac_ja");
    assert_eq!(show_doc["persona"]["timezone"], "Asia/Tokyo");
    assert_eq!(show_doc["persona"]["locale"], "ja-JP");
    assert_eq!(show_doc["audit"]["consistent"], true);
}

#[test]
fn persona_check_observe_verifies_wire_headers_for_chrome_and_firefox() {
    for (preset, expect_ch) in [("chrome_mac_ja", true), ("firefox_linux_en", false)] {
        let out = Command::new(bin())
            .args([
                "doctor",
                "persona",
                "check",
                preset,
                "--observe",
                "--strict",
            ])
            .output()
            .expect("run persona check --observe");
        assert!(
            out.status.success(),
            "persona check {preset} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let doc: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
        assert_eq!(doc["ok"], true);
        assert_eq!(doc["consistent"], true);
        assert_eq!(doc["definition_audit"]["ok"], true);
        assert_eq!(doc["observed_audit"]["ok"], true);
        assert_eq!(doc["observed_audit"]["consistent"], true);

        let observed = doc["observed_headers"]
            .as_array()
            .expect("observed_headers array");
        let has_ch = observed
            .iter()
            .any(|pair| pair[0].as_str() == Some("sec-ch-ua-platform"));
        assert_eq!(
            has_ch, expect_ch,
            "preset={preset} observed_headers={observed:?}"
        );
    }
}

#[test]
fn persona_check_detects_cross_layer_contradictions_and_strict_fails() {
    let out = Command::new(bin())
        .args([
            "doctor",
            "persona",
            "check",
            "chrome_mac_ja",
            "--impersonate",
            "firefox_151",
            "--locale",
            "en-US",
        ])
        .output()
        .expect("run persona check contradictory");
    assert!(out.status.success());
    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(doc["ok"], false);
    assert_eq!(doc["consistent"], false);
    let issues = doc["definition_audit"]["issues"]
        .as_array()
        .expect("issues array");
    assert!(issues.iter().any(|i| i["code"] == "tls_browser_mismatch"));
    assert!(issues
        .iter()
        .any(|i| i["code"] == "timezone_locale_mismatch"));

    let strict_out = Command::new(bin())
        .args([
            "doctor",
            "persona",
            "check",
            "chrome_mac_ja",
            "--impersonate",
            "firefox_151",
            "--strict",
        ])
        .output()
        .expect("run persona check --strict");
    assert!(!strict_out.status.success());
}

#[test]
fn get_with_persona_applies_headers_and_opt_in_default_is_unaffected() {
    // 1. With --persona chrome_mac_ja
    let (url, captured) = spawn_header_echo_server();
    let out = Command::new(bin())
        .args([
            "auto",
            "--tier",
            "http",
            &url,
            "--persona",
            "chrome_mac_ja",
            "--direct",
        ])
        .output()
        .expect("run get --persona");
    assert!(
        out.status.success(),
        "get --persona failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(doc["persona"]["id"], "chrome_mac_ja");
    assert_eq!(doc["persona"]["consistent"], true);
    assert_eq!(doc["fingerprint"]["timezone"], "Asia/Tokyo");
    assert_eq!(doc["fingerprint"]["locale"], "ja-JP");

    let headers = captured.lock().unwrap();
    let find = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    };
    assert!(find("user-agent")
        .unwrap_or("")
        .contains("Macintosh; Intel Mac OS X"));
    assert_eq!(
        find("accept-language"),
        Some("ja-JP,ja;q=0.9,en-US;q=0.8,en;q=0.7")
    );
    assert_eq!(find("sec-ch-ua-platform"), Some("\"macOS\""));

    // 2. Contradictory override emits pre-fetch warning on stderr and in JSON warnings
    let (url2, _) = spawn_header_echo_server();
    let warn_out = Command::new(bin())
        .args([
            "auto",
            "--tier",
            "http",
            &url2,
            "--persona",
            "chrome_mac_ja",
            "--impersonate",
            "firefox_151",
            "--direct",
        ])
        .output()
        .expect("run get contradictory persona");
    assert!(warn_out.status.success());
    let stderr = String::from_utf8_lossy(&warn_out.stderr);
    assert!(
        stderr.contains("WARNING: persona") && stderr.contains("tls_browser_mismatch"),
        "expected pre-fetch warning on stderr, got: {stderr}"
    );
    let warn_doc: Value = serde_json::from_slice(&warn_out.stdout).expect("valid JSON");
    assert_eq!(warn_doc["persona"]["consistent"], false);
    assert!(warn_doc["warnings"]
        .as_array()
        .expect("warnings")
        .iter()
        .any(|w| w.as_str().unwrap_or("").contains("tls_browser_mismatch")));

    // 3. Without --persona (opt-in check): "persona" key is absent
    let (url3, _) = spawn_header_echo_server();
    let plain_out = Command::new(bin())
        .args(["auto", "--tier", "http", &url3, "--direct"])
        .output()
        .expect("run plain get");
    assert!(plain_out.status.success());
    let plain_doc: Value = serde_json::from_slice(&plain_out.stdout).expect("valid JSON");
    assert!(plain_doc.get("persona").is_none());

    // 4. Unknown persona returns structured invalid_arguments error
    let bad_out = Command::new(bin())
        .args([
            "auto",
            "--tier",
            "http",
            "http://127.0.0.1:9/x",
            "--persona",
            "no_such_persona",
        ])
        .output()
        .expect("run get bad persona");
    assert!(!bad_out.status.success());
    let err_doc: Value = serde_json::from_slice(&bad_out.stderr).expect("valid JSON error");
    assert_eq!(err_doc["error"]["kind"], "invalid_arguments");
}
