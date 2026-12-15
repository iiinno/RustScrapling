//! Integration tests for `rscr adapter` (HAR-to-API compiler, secret isolation,
//! paginated live execution, schema-drift detection + fallback, and CLI ergonomics) (#309).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use serde_json::{json, Value};

fn temp_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "rscr-adapter-test-{}-{}-{}",
        tag,
        std::process::id(),
        n
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn spawn_mock_api_server() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let authed_hits = Arc::new(AtomicUsize::new(0));
    let authed_hits_bg = Arc::clone(&authed_hits);

    std::thread::spawn(move || {
        // Serve up to 12 requests for this test server.
        for _ in 0..12 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let first_line = req.lines().next().unwrap_or("");
            let path = first_line.split_whitespace().nth(1).unwrap_or("/");

            let has_bearer = req
                .to_ascii_lowercase()
                .contains("authorization: bearer super_secret_bearer_abc");
            let has_cookie = req
                .to_ascii_lowercase()
                .contains("cookie: sid=super_secret_cookie_xyz");
            if has_bearer && has_cookie {
                authed_hits_bg.fetch_add(1, Ordering::Relaxed);
            }

            let (status, content_type, body) = if path.starts_with("/api/posts") {
                if path.contains("cursor=c2") {
                    (
                        "200 OK",
                        "application/json",
                        json!({
                            "items": [
                                {"id": "p3", "title": "Third Post", "body": "Page 2 body", "url": "http://127.0.0.1/p3"}
                            ],
                            "next_cursor": ""
                        })
                        .to_string(),
                    )
                } else {
                    (
                        "200 OK",
                        "application/json",
                        json!({
                            "items": [
                                {"id": "p1", "title": "First Post", "body": "Alpha body", "url": "http://127.0.0.1/p1"},
                                {"id": "p2", "title": "Second Post", "body": "Beta body", "url": "http://127.0.0.1/p2"}
                            ],
                            "next_cursor": "c2"
                        })
                        .to_string(),
                    )
                }
            } else if path.starts_with("/api/drifted") {
                (
                    "200 OK",
                    "application/json",
                    json!({
                        "renamed_payload": [{"headline": 42}]
                    })
                    .to_string(),
                )
            } else if path.starts_with("/html/fallback") {
                (
                    "200 OK",
                    "text/html; charset=utf-8",
                    "<!doctype html><html><head><title>Fallback Page</title></head><body><main><article><h1>Fallback Page</h1><p>Recovered content from HTML fallback tier after adapter schema drift.</p></article></main></body></html>"
                        .to_owned(),
                )
            } else {
                ("404 Not Found", "text/plain", "not found".to_owned())
            };

            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    (format!("http://{addr}"), authed_hits)
}

#[test]
fn adapter_learn_isolates_secrets_paginates_live_api_and_falls_back_on_drift() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let dir = temp_dir("e2e");
    let store_dir = dir.join("adapters");
    let vault_path = dir.join("vault.json");
    let har_path = dir.join("session.har");
    let (base_url, authed_hits) = spawn_mock_api_server();

    let secret_bearer = "SUPER_SECRET_BEARER_ABC";
    let secret_cookie = "sid=SUPER_SECRET_COOKIE_XYZ";
    let secret_api_key = "SUPER_SECRET_API_KEY_777";
    let secret_query = "SUPER_SECRET_QUERY_TOKEN_888";

    let har_doc = json!({
        "log": {
            "version": "1.2",
            "entries": [
                {
                    "request": {
                        "method": "GET",
                        "url": format!("{base_url}/assets/bundle.js"),
                        "headers": []
                    },
                    "response": {
                        "status": 200,
                        "headers": [{"name": "Content-Type", "value": "application/javascript"}],
                        "content": {"mimeType": "application/javascript", "text": "window.app=1;"}
                    }
                },
                {
                    "request": {
                        "method": "GET",
                        "url": "https://www.google-analytics.com/g/collect?v=2",
                        "headers": []
                    },
                    "response": {
                        "status": 200,
                        "headers": [{"name": "Content-Type", "value": "application/json"}],
                        "content": {"mimeType": "application/json", "text": "{\"ok\":true}"}
                    }
                },
                {
                    "request": {
                        "method": "GET",
                        "url": format!("{base_url}/api/posts?limit=2&api_key={secret_query}"),
                        "headers": [
                            {"name": "Accept", "value": "application/json"},
                            {"name": "Authorization", "value": format!("Bearer {secret_bearer}")},
                            {"name": "Cookie", "value": secret_cookie},
                            {"name": "X-Api-Key", "value": secret_api_key}
                        ]
                    },
                    "response": {
                        "status": 200,
                        "headers": [{"name": "Content-Type", "value": "application/json"}],
                        "content": {
                            "mimeType": "application/json",
                            "text": json!({
                                "items": [
                                    {"id": "p1", "title": "First Post", "body": "Alpha body", "url": "http://127.0.0.1/p1"}
                                ],
                                "next_cursor": "c2"
                            }).to_string()
                        }
                    }
                }
            ]
        }
    });
    std::fs::write(&har_path, har_doc.to_string()).expect("write HAR");

    // 1. Learn adapter + store secrets into encrypted Auth Vault.
    let learn = Command::new(bin)
        .env("RUSTSCRAPLING_VAULT_PASSPHRASE", "test-passphrase-309")
        .args([
            "playbook",
            "adapter",
            "learn",
            "--har",
            har_path.to_str().unwrap(),
            "--name",
            "local-posts",
            "--vault-profile",
            "local_ro",
            "--vault",
            vault_path.to_str().unwrap(),
            "--store",
            store_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run adapter learn");
    assert!(
        learn.status.success(),
        "learn failed: stderr={}",
        String::from_utf8_lossy(&learn.stderr)
    );
    let learn_stdout = String::from_utf8_lossy(&learn.stdout);
    let learn_stderr = String::from_utf8_lossy(&learn.stderr);
    let learn_json: Value = serde_json::from_str(&learn_stdout).expect("learn JSON");
    assert_eq!(learn_json["status"], "learned");
    assert_eq!(learn_json["adapter_id"], "local-posts");
    assert_eq!(learn_json["vault_stored"], true);
    assert_eq!(learn_json["har_retained"], false);
    assert_eq!(learn_json["pagination"]["kind"], "cursor");
    assert_eq!(learn_json["stats"]["entries_filtered_noise"], 2);

    // Verify ZERO plaintext secrets in saved adapter file, stdout, or stderr.
    let saved_path = PathBuf::from(learn_json["saved_to"].as_str().unwrap());
    let saved_toml = std::fs::read_to_string(&saved_path).expect("read saved adapter");
    for secret in [secret_bearer, secret_cookie, secret_api_key, secret_query] {
        assert!(
            !saved_toml.contains(secret),
            "saved adapter leaked secret {secret}"
        );
        assert!(
            !learn_stdout.contains(secret),
            "learn stdout leaked secret {secret}"
        );
        assert!(
            !learn_stderr.contains(secret),
            "learn stderr leaked secret {secret}"
        );
    }

    // 2. List & show work.
    let list = Command::new(bin)
        .args([
            "playbook",
            "adapter",
            "list",
            "--store",
            store_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run adapter list");
    assert!(list.status.success());
    let list_json: Value = serde_json::from_slice(&list.stdout).expect("list JSON");
    assert_eq!(list_json["count"], 1);
    assert_eq!(list_json["adapters"][0]["id"], "local-posts");

    let show = Command::new(bin)
        .args([
            "playbook",
            "adapter",
            "show",
            "local-posts",
            "--store",
            store_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run adapter show");
    assert!(show.status.success());
    let show_stdout = String::from_utf8_lossy(&show.stdout);
    assert!(!show_stdout.contains(secret_bearer));
    assert!(!show_stdout.contains(secret_cookie));

    // 3. Health check against live server succeeds.
    let check = Command::new(bin)
        .env("RUSTSCRAPLING_VAULT_PASSPHRASE", "test-passphrase-309")
        .args([
            "playbook",
            "adapter",
            "check",
            "local-posts",
            "--vault",
            vault_path.to_str().unwrap(),
            "--store",
            store_dir.to_str().unwrap(),
            "--direct",
        ])
        .output()
        .expect("run adapter check");
    assert!(
        check.status.success(),
        "check failed: stderr={}",
        String::from_utf8_lossy(&check.stderr)
    );
    let check_json: Value = serde_json::from_slice(&check.stdout).expect("check JSON");
    assert_eq!(check_json["ok"], true);
    assert_eq!(check_json["items_count"], 2);

    // 4. Paginated live run (JSON) fetches 2 pages (3 total items) with vault auth.
    let run_json_out = Command::new(bin)
        .env("RUSTSCRAPLING_VAULT_PASSPHRASE", "test-passphrase-309")
        .args([
            "playbook",
            "adapter",
            "run",
            "local-posts",
            "--max-pages",
            "3",
            "--vault",
            vault_path.to_str().unwrap(),
            "--store",
            store_dir.to_str().unwrap(),
            "--direct",
        ])
        .output()
        .expect("run adapter paginated JSON");
    assert!(
        run_json_out.status.success(),
        "run failed: stderr={}",
        String::from_utf8_lossy(&run_json_out.stderr)
    );
    let run_stdout = String::from_utf8_lossy(&run_json_out.stdout);
    assert!(!run_stdout.contains(secret_bearer));
    assert!(!run_stdout.contains(secret_cookie));
    let run_doc: Value = serde_json::from_str(&run_stdout).expect("run JSON");
    assert_eq!(run_doc["fallback_used"], false);
    assert_eq!(run_doc["pages_fetched"], 2);
    assert_eq!(run_doc["items_count"], 3);
    assert!(
        authed_hits.load(Ordering::Relaxed) >= 3,
        "expected vault auth headers on live requests"
    );

    // 5. Markdown output via `--md` shorthand.
    let run_md = Command::new(bin)
        .env("RUSTSCRAPLING_VAULT_PASSPHRASE", "test-passphrase-309")
        .args([
            "playbook",
            "adapter",
            "run",
            "local-posts",
            "--max-pages",
            "2",
            "--md",
            "--vault",
            vault_path.to_str().unwrap(),
            "--store",
            store_dir.to_str().unwrap(),
            "--direct",
        ])
        .output()
        .expect("run adapter --md");
    assert!(run_md.status.success());
    let md_stdout = String::from_utf8_lossy(&run_md.stdout);
    assert!(md_stdout.contains("First Post"));
    assert!(md_stdout.contains("Third Post"));

    // 6. Schema drift without `--fallback` returns structured `adapter_broken` error (exit 6).
    let drifted_url = format!("{base_url}/api/drifted");
    let drift_fail = Command::new(bin)
        .env("RUSTSCRAPLING_VAULT_PASSPHRASE", "test-passphrase-309")
        .args([
            "playbook",
            "adapter",
            "run",
            &drifted_url,
            "--adapter",
            "local-posts",
            "--vault",
            vault_path.to_str().unwrap(),
            "--store",
            store_dir.to_str().unwrap(),
            "--direct",
        ])
        .output()
        .expect("run drifted without fallback");
    assert_eq!(drift_fail.status.code(), Some(6));
    let err_doc: Value = serde_json::from_slice(&drift_fail.stderr).expect("error JSON");
    assert_eq!(err_doc["error"]["kind"], "adapter_broken");
    assert_eq!(
        err_doc["error"]["adapter_broken"]["fallback_recommended"],
        true
    );

    // 7. Schema drift WITH `--fallback-url` reports drift diagnostics and recovers fallback HTML.
    let fb_url = format!("{base_url}/html/fallback");
    let drift_fb = Command::new(bin)
        .env("RUSTSCRAPLING_VAULT_PASSPHRASE", "test-passphrase-309")
        .args([
            "playbook",
            "adapter",
            "run",
            &drifted_url,
            "--adapter",
            "local-posts",
            "--fallback-url",
            &fb_url,
            "--vault",
            vault_path.to_str().unwrap(),
            "--store",
            store_dir.to_str().unwrap(),
            "--direct",
        ])
        .output()
        .expect("run drifted with fallback");
    assert!(
        drift_fb.status.success(),
        "fallback failed: stderr={}",
        String::from_utf8_lossy(&drift_fb.stderr)
    );
    let fb_doc: Value = serde_json::from_slice(&drift_fb.stdout).expect("fallback JSON");
    assert_eq!(fb_doc["fallback_used"], true);
    assert_eq!(fb_doc["fallback_status"], 200);
    assert!(fb_doc["adapter_broken"]["drifts"]
        .as_array()
        .is_some_and(|a| !a.is_empty()));
    assert!(fb_doc["markdown"]
        .as_str()
        .unwrap_or("")
        .contains("Recovered content from HTML fallback tier"));

    // 8. Remove adapter.
    let rm = Command::new(bin)
        .args([
            "playbook",
            "adapter",
            "remove",
            "local-posts",
            "--store",
            store_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run adapter remove");
    assert!(rm.status.success());
    assert!(!saved_path.exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn adapter_help_json_and_compact_skills_budget_pass() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");

    let sub = Command::new(bin)
        .args(["playbook", "adapter", "--help-json"])
        .output()
        .expect("run adapter --help-json");
    assert!(sub.status.success());
    let doc: Value = serde_json::from_slice(&sub.stdout).expect("adapter help JSON");
    assert_eq!(doc["command"]["name"], "adapter");
    assert_eq!(doc["command"]["group"], "ai_and_integration");
    let subs: Vec<&str> = doc["command"]["subcommands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for expected in ["learn", "list", "show", "check", "run", "remove"] {
        assert!(subs.contains(&expected), "missing subcommand {expected}");
    }

    let compact = Command::new(bin)
        .args(["skills", "get", "--compact"])
        .output()
        .expect("run skills get --compact");
    assert!(compact.status.success());
    assert!(
        compact.stdout.len() < 1024,
        "skills get --compact exceeded 1024 bytes: {}",
        compact.stdout.len()
    );
}

#[test]
fn auto_prioritizes_learned_adapter_respects_no_adapter_and_falls_back_on_drift() {
    use std::sync::atomic::AtomicBool;

    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let dir = temp_dir("auto-integration");
    let store_dir = dir.join("adapters");
    let har_path = dir.join("feed.har");

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let break_api = Arc::new(AtomicBool::new(false));
    let break_api_bg = Arc::clone(&break_api);

    std::thread::spawn(move || {
        for _ in 0..10 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");
            let (status, ct, body) = if path.starts_with("/api/feed") {
                if break_api_bg.load(Ordering::Relaxed) {
                    (
                        "200 OK",
                        "application/json",
                        json!({"unexpected_key": [{"bad": 99}]}).to_string(),
                    )
                } else {
                    (
                        "200 OK",
                        "application/json",
                        json!({
                            "items": [
                                {
                                    "id": "a1",
                                    "title": "Internal API Headline",
                                    "body": "Rich structured data from internal JSON API."
                                }
                            ]
                        })
                        .to_string(),
                    )
                }
            } else {
                (
                    "200 OK",
                    "text/html; charset=utf-8",
                    "<!doctype html><html><head><title>Feed Page</title></head><body><main><article><h1>Thin HTML Shell</h1><p>Fallback HTML content recovered after adapter drift.</p></article></main></body></html>".to_owned(),
                )
            };
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let base_url = format!("http://{addr}");
    let har_doc = json!({
        "log": {
            "version": "1.2",
            "entries": [{
                "request": {
                    "method": "GET",
                    "url": format!("{base_url}/api/feed"),
                    "headers": [{"name": "Accept", "value": "application/json"}]
                },
                "response": {
                    "status": 200,
                    "headers": [{"name": "Content-Type", "value": "application/json"}],
                    "content": {
                        "mimeType": "application/json",
                        "text": json!({
                            "items": [
                                {
                                    "id": "a1",
                                    "title": "Internal API Headline",
                                    "body": "Rich structured data from internal JSON API."
                                }
                            ]
                        }).to_string()
                    }
                }
            }]
        }
    });
    std::fs::write(&har_path, har_doc.to_string()).expect("write HAR");

    let learn = Command::new(bin)
        .args([
            "playbook",
            "adapter",
            "learn",
            "--har",
            har_path.to_str().unwrap(),
            "--name",
            "auto-feed",
            "--store",
            store_dir.to_str().unwrap(),
        ])
        .output()
        .expect("learn adapter");
    assert!(
        learn.status.success(),
        "learn failed: {}",
        String::from_utf8_lossy(&learn.stderr)
    );

    let page_url = format!("{base_url}/feed");

    // 1. `rscr auto` prioritizes the learned HAR adapter over the thin HTML page.
    let auto_adapter = Command::new(bin)
        .args([
            "auto",
            &page_url,
            "--adapter-dir",
            store_dir.to_str().unwrap(),
            "--direct",
            "--md",
        ])
        .output()
        .expect("rscr auto with adapter");
    assert!(
        auto_adapter.status.success(),
        "auto failed: {}",
        String::from_utf8_lossy(&auto_adapter.stderr)
    );
    let out1 = String::from_utf8_lossy(&auto_adapter.stdout);
    assert!(
        out1.contains("Internal API Headline"),
        "expected adapter output, got: {out1}"
    );
    assert!(!out1.contains("Thin HTML Shell"));

    // 2. `--no-adapter` bypasses the adapter and fetches the page directly.
    let auto_bypass = Command::new(bin)
        .args([
            "auto",
            &page_url,
            "--adapter-dir",
            store_dir.to_str().unwrap(),
            "--no-adapter",
            "--direct",
            "--md",
        ])
        .output()
        .expect("rscr auto --no-adapter");
    assert!(auto_bypass.status.success());
    let out2 = String::from_utf8_lossy(&auto_bypass.stdout);
    assert!(
        out2.contains("Thin HTML Shell"),
        "expected HTML shell when --no-adapter is set, got: {out2}"
    );

    // 3. When the API schema drifts, `rscr auto` detects drift and falls back automatically.
    break_api.store(true, Ordering::Relaxed);
    let auto_fallback = Command::new(bin)
        .args([
            "auto",
            &page_url,
            "--adapter-dir",
            store_dir.to_str().unwrap(),
            "--direct",
            "--md",
        ])
        .output()
        .expect("rscr auto drift fallback");
    assert!(
        auto_fallback.status.success(),
        "auto fallback failed: {}",
        String::from_utf8_lossy(&auto_fallback.stderr)
    );
    let out3 = String::from_utf8_lossy(&auto_fallback.stdout);
    assert!(
        out3.contains("Thin HTML Shell"),
        "expected automatic fallback to HTML layer on drift, got: {out3}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
