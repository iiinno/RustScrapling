//! Integration tests for the opt-in Mobile App Client Layer (`rscr app`, Issue #313):
//! - HAR learning + secret isolation (vault sealing, zero plaintext in adapter TOML or stdout)
//! - Live local HTTP mock `rscr app fetch` (`--json` and `--md`) + `last_success_at` persistence
//! - Structured `cert_pinned` error for certificate-pinned mobile app captures
//! - HTTP 426 Upgrade Required and schema-drift detection + structured Web fallback

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

fn temp_test_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir =
        std::env::temp_dir().join(format!("rscr-app-cli-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn build_sample_har(endpoint_url: &str) -> String {
    json!({
        "log": {
            "version": "1.2",
            "entries": [
                {
                    "request": {
                        "method": "GET",
                        "url": format!("{endpoint_url}?limit=5&api_key=RAW_QUERY_SECRET_888"),
                        "headers": [
                            {"name": "User-Agent", "value": "DailyReader/3.8.0 (iPhone; iOS 18.2) CFNetwork/1568"},
                            {"name": "X-App-Version", "value": "3.8.0"},
                            {"name": "X-Client-Id", "value": "com.example.dailyreader"},
                            {"name": "Accept-Language", "value": "en-US"},
                            {"name": "Authorization", "value": "Bearer SUPER_SECRET_BEARER_TOKEN_12345"},
                            {"name": "Cookie", "value": "sid=SUPER_SECRET_COOKIE_67890"},
                            {"name": "X-Auth-Token", "value": "SUPER_SECRET_XAUTH_99999"}
                        ]
                    },
                    "response": {
                        "status": 200,
                        "statusText": "OK",
                        "content": {
                            "mimeType": "application/json",
                            "text": json!({
                                "data": {
                                    "items": [
                                        {
                                            "title": "App Exclusive Article",
                                            "body": "Full article text only exposed on the mobile app API.",
                                            "author": "Staff Reporter",
                                            "published_at": "2026-12-10T12:00:00Z",
                                            "url": "https://example.com/articles/42"
                                        }
                                    ]
                                }
                            }).to_string()
                        }
                    }
                }
            ]
        }
    })
    .to_string()
}

fn spawn_mock_server(
    responses: Vec<(u16, &'static str, String)>,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind localhost");
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen);

    std::thread::spawn(move || {
        for (status, content_type, body) in responses {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req_text = String::from_utf8_lossy(&buf[..n]).into_owned();
                seen_clone.lock().unwrap().push(req_text);
                let reason = match status {
                    200 => "OK",
                    426 => "Upgrade Required",
                    410 => "Gone",
                    401 => "Unauthorized",
                    _ => "Error",
                };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        }
    });

    (format!("http://{addr}"), seen)
}

#[test]
fn har_learn_isolates_secrets_and_live_fetch_updates_last_success_at() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let dir = temp_test_dir("learn-fetch");
    let store_dir = dir.join("store");
    let vault_path = dir.join("vault.json");
    let har_path = dir.join("capture.har");

    let live_payload = json!({
        "data": {
            "items": [
                {
                    "title": "Live Mobile Feed Item",
                    "body": "Collected via mobile app API format.",
                    "author": "App Team",
                    "published_at": "2026-12-11T10:00:00Z"
                }
            ]
        }
    })
    .to_string();

    let (base_url, seen_requests) = spawn_mock_server(vec![
        (200, "application/json", live_payload.clone()),
        (200, "application/json", live_payload),
    ]);
    let endpoint_url = format!("{base_url}/v2/articles");
    std::fs::write(&har_path, build_sample_har(&endpoint_url)).unwrap();

    // 1. Learn adapter from HAR and seal extracted secrets into encrypted vault.
    let learn = Command::new(bin)
        .env(
            "RUSTSCRAPLING_VAULT_PASSPHRASE",
            "test-passphrase-issue-313",
        )
        .args([
            "app",
            "learn",
            "--har",
            har_path.to_str().unwrap(),
            "--name",
            "dailyreader",
            "--platform",
            "ios",
            "--vault",
            vault_path.to_str().unwrap(),
            "--store",
            store_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run app learn");
    assert!(
        learn.status.success(),
        "app learn failed: {}",
        String::from_utf8_lossy(&learn.stderr)
    );
    let learn_stdout = String::from_utf8_lossy(&learn.stdout);
    let learn_doc: Value = serde_json::from_str(&learn_stdout).expect("valid learn JSON");
    assert_eq!(learn_doc["schema_version"], 1);
    assert_eq!(learn_doc["name"], "dailyreader");
    assert_eq!(learn_doc["identity"]["platform"], "ios");
    assert_eq!(learn_doc["secrets_sealed_in_vault"], 4);

    // Ensure ZERO plaintext secrets exist in stdout or saved TOML file.
    let saved_toml = std::fs::read_to_string(store_dir.join("dailyreader.toml"))
        .expect("saved adapter TOML exists");
    for secret in [
        "SUPER_SECRET_BEARER_TOKEN_12345",
        "SUPER_SECRET_COOKIE_67890",
        "SUPER_SECRET_XAUTH_99999",
        "RAW_QUERY_SECRET_888",
    ] {
        assert!(
            !learn_stdout.contains(secret),
            "secret '{secret}' leaked in app learn stdout"
        );
        assert!(
            !saved_toml.contains(secret),
            "secret '{secret}' leaked in saved adapter TOML"
        );
    }

    // 2. Live fetch in JSON mode -> verifies app headers + vault auth + last_success_at persisted.
    let fetch_json = Command::new(bin)
        .env(
            "RUSTSCRAPLING_VAULT_PASSPHRASE",
            "test-passphrase-issue-313",
        )
        .args([
            "app",
            "fetch",
            "dailyreader",
            "--store",
            store_dir.to_str().unwrap(),
            "--vault",
            vault_path.to_str().unwrap(),
            "--json",
            "--direct",
        ])
        .output()
        .expect("run app fetch --json");
    assert!(
        fetch_json.status.success(),
        "app fetch --json failed: {}",
        String::from_utf8_lossy(&fetch_json.stderr)
    );
    let fetch_stdout = String::from_utf8_lossy(&fetch_json.stdout);
    let fetch_doc: Value = serde_json::from_str(&fetch_stdout).expect("valid fetch JSON");
    assert_eq!(fetch_doc["tier"], "app_client");
    assert_eq!(fetch_doc["status"], 200);
    assert_eq!(fetch_doc["vault_secrets_applied"], 4);
    assert!(fetch_doc["adapter_health"]["last_success_at"]
        .as_u64()
        .is_some());
    assert_eq!(fetch_doc["adapter_health"]["status"], "healthy");
    assert!(fetch_doc["markdown"]
        .as_str()
        .unwrap()
        .contains("Live Mobile Feed Item"));
    assert!(
        !fetch_stdout.contains("SUPER_SECRET_BEARER_TOKEN_12345"),
        "vault secret leaked into fetch stdout"
    );

    // 3. Live fetch in Markdown mode (`--md`).
    let fetch_md = Command::new(bin)
        .env(
            "RUSTSCRAPLING_VAULT_PASSPHRASE",
            "test-passphrase-issue-313",
        )
        .args([
            "app",
            "fetch",
            "dailyreader",
            "--store",
            store_dir.to_str().unwrap(),
            "--vault",
            vault_path.to_str().unwrap(),
            "--md",
            "--direct",
        ])
        .output()
        .expect("run app fetch --md");
    assert!(fetch_md.status.success());
    let md_out = String::from_utf8_lossy(&fetch_md.stdout);
    assert!(md_out.contains("# Live Mobile Feed Item"), "md={md_out}");
    assert!(md_out.contains("Collected via mobile app API format."));

    // Confirm the mock server received the mobile app headers and decrypted vault token.
    let recorded = seen_requests.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    assert!(
        recorded[0].contains("X-App-Version: 3.8.0")
            || recorded[0].contains("x-app-version: 3.8.0")
    );
    assert!(recorded[0].contains("SUPER_SECRET_BEARER_TOKEN_12345"));

    // 4. `rscr app list`, `rscr app check`, and `rscr app remove`.
    let list = Command::new(bin)
        .args(["app", "list", "--store", store_dir.to_str().unwrap()])
        .output()
        .expect("run app list");
    assert!(list.status.success());
    let list_doc: Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(list_doc["count"], 1);
    assert!(list_doc["adapters"][0]["last_success_at"]
        .as_u64()
        .is_some());

    let check = Command::new(bin)
        .args(["app", "check", "--store", store_dir.to_str().unwrap()])
        .output()
        .expect("run app check");
    assert!(check.status.success());
    let check_doc: Value = serde_json::from_slice(&check.stdout).unwrap();
    assert_eq!(check_doc["all_healthy"], true);
    assert_eq!(check_doc["results"][0]["secret_isolation_ok"], true);

    let remove = Command::new(bin)
        .args([
            "app",
            "remove",
            "dailyreader",
            "--store",
            store_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run app remove");
    assert!(remove.status.success());
    let remove_doc: Value = serde_json::from_slice(&remove.stdout).unwrap();
    assert_eq!(remove_doc["removed"], true);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cert_pinned_har_returns_structured_cert_pinned_error() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let dir = temp_test_dir("cert-pinned");
    let store_dir = dir.join("store");
    let har_path = dir.join("pinned.har");

    let pinned_har = json!({
        "log": {
            "version": "1.2",
            "entries": [
                {
                    "_error": "NSURLERRORDOMAIN -1202: certificate pinning validation failed",
                    "request": {
                        "method": "GET",
                        "url": "https://strict-app.example.com/v1/feed",
                        "headers": []
                    },
                    "response": {
                        "status": 0,
                        "statusText": "SSL handshake failed",
                        "content": { "size": 0, "mimeType": "" }
                    }
                }
            ]
        }
    })
    .to_string();
    std::fs::write(&har_path, pinned_har).unwrap();

    let out = Command::new(bin)
        .args([
            "app",
            "learn",
            "--har",
            har_path.to_str().unwrap(),
            "--name",
            "strict_app",
            "--store",
            store_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run app learn on pinned HAR");
    assert!(!out.status.success(), "pinned HAR should exit non-zero");

    let err_doc: Value =
        serde_json::from_slice(&out.stderr).expect("structured JSON error on stderr");
    assert_eq!(err_doc["schema_version"], 1);
    assert_eq!(err_doc["error"]["kind"], "cert_pinned");
    assert_eq!(err_doc["error"]["host"], "strict-app.example.com");
    assert!(err_doc["error"]["hint"]
        .as_str()
        .unwrap_or("")
        .contains("certificate pinning"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn http_426_and_schema_drift_trigger_structured_fallback_and_web_recovery() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let dir = temp_test_dir("fallback");
    let store_dir = dir.join("store");
    let har_path = dir.join("capture.har");

    let fallback_html = "<!doctype html><html><body><article><h1>Web Tier Fallback</h1><p>Recovered cleanly from the web tier.</p></article></body></html>".to_owned();
    let drifted_json = json!({"v99_schema": {"completely_different": true}}).to_string();

    let (base_url, _) = spawn_mock_server(vec![
        // 1. App endpoint returns 426 Upgrade Required (no --fallback-url -> structured error)
        (
            426,
            "application/json",
            r#"{"error":"upgrade required"}"#.to_owned(),
        ),
        // 2. App endpoint returns 426 Upgrade Required (with --fallback-url -> hits #3)
        (
            426,
            "application/json",
            r#"{"error":"upgrade required"}"#.to_owned(),
        ),
        // 3. Fallback web HTML page
        (200, "text/html; charset=utf-8", fallback_html.clone()),
        // 4. App endpoint returns 200 with drifted schema (with --fallback-url -> hits #5)
        (200, "application/json", drifted_json),
        // 5. Fallback web HTML page
        (200, "text/html; charset=utf-8", fallback_html),
    ]);
    let endpoint_url = format!("{base_url}/v2/articles");
    let fallback_url = format!("{base_url}/web/articles");
    std::fs::write(&har_path, build_sample_har(&endpoint_url)).unwrap();

    let learn = Command::new(bin)
        .args([
            "app",
            "learn",
            "--har",
            har_path.to_str().unwrap(),
            "--name",
            "drift_app",
            "--store",
            store_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run app learn");
    assert!(learn.status.success());

    // 1. 426 without --fallback-url emits structured upgrade_required fallback signal on stderr.
    let err_426 = Command::new(bin)
        .args([
            "app",
            "fetch",
            "drift_app",
            "--store",
            store_dir.to_str().unwrap(),
            "--direct",
        ])
        .output()
        .expect("run app fetch 426");
    assert!(!err_426.status.success());
    let err_doc: Value = serde_json::from_slice(&err_426.stderr).expect("valid error JSON");
    assert_eq!(err_doc["error"]["kind"], "app_upgrade_required");
    assert_eq!(err_doc["error"]["fallback_signal"]["should_fallback"], true);
    assert_eq!(
        err_doc["error"]["fallback_signal"]["reason"],
        "upgrade_required"
    );
    assert_eq!(err_doc["error"]["adapter_health"]["status"], "broken");

    // 2. 426 WITH --fallback-url transparently falls back to Web tier.
    let recovered_426 = Command::new(bin)
        .args([
            "app",
            "fetch",
            "drift_app",
            "--store",
            store_dir.to_str().unwrap(),
            "--fallback-url",
            &fallback_url,
            "--direct",
        ])
        .output()
        .expect("run app fetch 426 with fallback");
    assert!(
        recovered_426.status.success(),
        "426 fallback failed: {}",
        String::from_utf8_lossy(&recovered_426.stderr)
    );
    let rec_doc: Value = serde_json::from_slice(&recovered_426.stdout).unwrap();
    assert_eq!(rec_doc["tier"], "web_fallback");
    assert_eq!(rec_doc["fallback_triggered"], true);
    assert_eq!(rec_doc["fallback_signal"]["reason"], "upgrade_required");
    assert!(rec_doc["markdown"]
        .as_str()
        .unwrap()
        .contains("Web Tier Fallback"));

    // 3. Schema drift WITH --fallback-url detects schema_drift and recovers via Web tier.
    let recovered_drift = Command::new(bin)
        .args([
            "app",
            "fetch",
            "drift_app",
            "--store",
            store_dir.to_str().unwrap(),
            "--fallback-url",
            &fallback_url,
            "--direct",
        ])
        .output()
        .expect("run app fetch schema drift with fallback");
    assert!(
        recovered_drift.status.success(),
        "schema drift fallback failed: {}",
        String::from_utf8_lossy(&recovered_drift.stderr)
    );
    let drift_doc: Value = serde_json::from_slice(&recovered_drift.stdout).unwrap();
    assert_eq!(drift_doc["tier"], "web_fallback");
    assert_eq!(drift_doc["fallback_triggered"], true);
    assert_eq!(drift_doc["fallback_signal"]["reason"], "schema_drift");
    assert_eq!(drift_doc["adapter_health"]["status"], "broken");
    assert!(drift_doc["markdown"]
        .as_str()
        .unwrap()
        .contains("Recovered cleanly from the web tier."));

    let _ = std::fs::remove_dir_all(&dir);
}
