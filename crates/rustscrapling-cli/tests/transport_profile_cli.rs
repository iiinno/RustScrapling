//! Integration tests for Transport-Layer Alignment & Local Observer CLI (#312).

use std::process::Command;

use rustscrapling_fetch::{
    BrowserFamily, Http2Setting, TransportProfile, H2_SETTING_INITIAL_WINDOW_SIZE,
};
use serde_json::Value;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_rustscrapling")
}

#[test]
fn persona_check_observe_transport_passes_for_builtin_presets() {
    for preset in [
        "chrome_win_en",
        "firefox_linux_en",
        "safari_mac_en",
        "edge_win_en",
    ] {
        let out = Command::new(bin())
            .args([
                "doctor",
                "persona",
                "check",
                preset,
                "--observe-transport",
                "--strict",
            ])
            .output()
            .expect("run persona check --observe-transport");
        assert!(
            out.status.success(),
            "preset={preset} failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let doc: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
        assert_eq!(doc["ok"], true, "preset={preset} doc={doc}");
        assert_eq!(
            doc["transport_audit"]["ok"], true,
            "preset={preset} doc={doc}"
        );
        assert!(
            doc["observed_transport"]["tls"]["cipher_suites"]
                .as_array()
                .is_some_and(|a| !a.is_empty()),
            "expected observed TLS cipher suites for {preset}"
        );
        assert!(
            doc["observed_transport"]["tls"]["alpn_protocols"]
                .as_array()
                .is_some_and(|a| a.iter().any(|v| v == "h2")),
            "expected observed ALPN containing h2 for {preset}"
        );
        assert_eq!(
            doc["observed_transport"]["http2"]["preface_valid"], true,
            "expected valid HTTP/2 preface for {preset}"
        );
        assert!(
            doc["observed_transport"]["http2"]["settings"]
                .as_array()
                .is_some_and(|a| !a.is_empty()),
            "expected observed HTTP/2 SETTINGS for {preset}"
        );
    }
}

#[test]
fn persona_check_observe_transport_detects_mismatched_impersonate_and_fails_strict() {
    let out = Command::new(bin())
        .args([
            "doctor",
            "persona",
            "check",
            "chrome_win_en",
            "--impersonate",
            "firefox_151",
            "--observe-transport",
        ])
        .output()
        .expect("run mismatched persona check --observe-transport");
    assert!(out.status.success());
    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(doc["ok"], false);
    assert_eq!(doc["transport_audit"]["ok"], false);
    let issues = doc["transport_audit"]["issues"]
        .as_array()
        .expect("transport_audit.issues");
    assert!(
        issues
            .iter()
            .any(|i| i["code"] == "tls_cipher_order_mismatch"),
        "expected tls_cipher_order_mismatch, got: {issues:?}"
    );
    assert!(
        issues.iter().any(|i| i["code"] == "h2_settings_mismatch"),
        "expected h2_settings_mismatch, got: {issues:?}"
    );

    let strict_out = Command::new(bin())
        .args([
            "doctor",
            "persona",
            "check",
            "chrome_win_en",
            "--impersonate",
            "firefox_151",
            "--observe-transport",
            "--strict",
        ])
        .output()
        .expect("run mismatched persona check --strict");
    assert!(!strict_out.status.success());
}

#[test]
fn persona_check_with_custom_mismatched_profile_fails_strict() {
    let dir = std::env::temp_dir().join(format!(
        "rscr_transport_cli_mismatch_{}",
        std::process::id()
    ));
    let profile_path = dir.join("bad_profile.json");
    let mut bad = TransportProfile::for_browser_family(BrowserFamily::Chrome);
    bad.tls.alpn_protocols = vec!["http/1.1".into()];
    bad.http2.settings = vec![Http2Setting::new(H2_SETTING_INITIAL_WINDOW_SIZE, 9999)];
    bad.http2.pseudo_header_order = vec![
        ":path".into(),
        ":scheme".into(),
        ":authority".into(),
        ":method".into(),
    ];
    bad.save_to_file(&profile_path).expect("save bad profile");

    let out = Command::new(bin())
        .args([
            "doctor",
            "persona",
            "check",
            "chrome_win_en",
            "--observe-transport",
            "--profile",
            profile_path.to_str().unwrap(),
            "--strict",
        ])
        .output()
        .expect("run persona check with bad profile");
    assert!(!out.status.success());
    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(doc["transport_audit"]["ok"], false);
    let issues = doc["transport_audit"]["issues"].as_array().expect("issues");
    assert!(issues.iter().any(|i| i["code"] == "alpn_order_mismatch"));
    assert!(issues.iter().any(|i| i["code"] == "h2_settings_mismatch"));
    assert!(issues
        .iter()
        .any(|i| i["code"] == "h2_pseudo_header_order_mismatch"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn persona_capture_transport_roundtrips_json_and_toml_and_rechecks_cleanly() {
    let dir =
        std::env::temp_dir().join(format!("rscr_transport_cli_capture_{}", std::process::id()));
    let json_path = dir.join("captured_chrome.json");
    let toml_path = dir.join("captured_firefox.toml");

    // 1. Capture Chrome profile to JSON and re-verify against it with --profile --strict
    let cap_json = Command::new(bin())
        .args([
            "doctor",
            "persona",
            "capture-transport",
            "chrome_mac_ja",
            "--out",
            json_path.to_str().unwrap(),
        ])
        .output()
        .expect("capture-transport json");
    assert!(
        cap_json.status.success(),
        "capture-transport failed: {}",
        String::from_utf8_lossy(&cap_json.stderr)
    );
    let cap_doc: Value = serde_json::from_slice(&cap_json.stdout).expect("valid JSON");
    assert_eq!(cap_doc["ok"], true);
    assert!(json_path.exists());

    let verify_json = Command::new(bin())
        .args([
            "doctor",
            "persona",
            "check",
            "chrome_mac_ja",
            "--observe-transport",
            "--profile",
            json_path.to_str().unwrap(),
            "--strict",
        ])
        .output()
        .expect("verify captured json profile");
    assert!(
        verify_json.status.success(),
        "verify captured json failed: stdout={} stderr={}",
        String::from_utf8_lossy(&verify_json.stdout),
        String::from_utf8_lossy(&verify_json.stderr)
    );
    let verify_doc: Value = serde_json::from_slice(&verify_json.stdout).expect("valid JSON");
    assert_eq!(verify_doc["ok"], true);
    assert_eq!(verify_doc["transport_audit"]["ok"], true);
    assert_eq!(verify_doc["transport_audit"]["aligned"], true);

    // 2. Capture Firefox profile to TOML and verify reload + recheck
    let cap_toml = Command::new(bin())
        .args([
            "doctor",
            "persona",
            "capture-transport",
            "firefox_linux_en",
            "--out",
            toml_path.to_str().unwrap(),
        ])
        .output()
        .expect("capture-transport toml");
    assert!(cap_toml.status.success());
    assert!(toml_path.exists());

    let verify_toml = Command::new(bin())
        .args([
            "doctor",
            "persona",
            "check",
            "firefox_linux_en",
            "--observe-transport",
            "--profile",
            toml_path.to_str().unwrap(),
            "--strict",
        ])
        .output()
        .expect("verify captured toml profile");
    assert!(
        verify_toml.status.success(),
        "verify captured toml failed: stdout={} stderr={}",
        String::from_utf8_lossy(&verify_toml.stdout),
        String::from_utf8_lossy(&verify_toml.stderr)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn persona_check_without_observe_transport_remains_opt_in() {
    let out = Command::new(bin())
        .args(["doctor", "persona", "check", "chrome_win_en"])
        .output()
        .expect("run plain persona check");
    assert!(out.status.success());
    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(doc["ok"], true);
    assert!(doc.get("observed_transport").is_none());
    assert!(doc.get("transport_audit").is_none());
}
