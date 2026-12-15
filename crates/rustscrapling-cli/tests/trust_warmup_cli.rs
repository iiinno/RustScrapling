//! Deterministic local mock-server tests for `--warmup` (Issue #308: Trust warm-up):
//! - Default OFF: normal deep-page fetch performs zero proactive warm-up hops and omits `warmup` JSON
//! - Multi-hop session warm-up (`auto --warmup` and `get --warmup`) chains cookies + Referer across hops
//!   to unlock a target page that fails without multi-hop warm-up
//! - Hop cap enforcement: strictly capped at 3 warm-up hops even when deeper links exist
//! - Dangerous link exclusion: never visits logout/login/delete/edit/checkout/admin/query-mutating/
//!   data-method="post"/download/cross-origin/binary links
//! - SSRF guard + failure stage reporting when `RUSTSCRAPLING_PUBLIC_ONLY=1` blocks hop 1

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::Value;

#[derive(Debug, Clone)]
struct RecordedReq {
    method: String,
    path: String,
    headers: HashMap<String, String>,
}

struct MockResp {
    status_line: &'static str,
    headers: Vec<(&'static str, String)>,
    body: String,
}

fn spawn_mock_server<F>(
    expected_max_requests: usize,
    handler: F,
) -> (String, Arc<Mutex<Vec<RecordedReq>>>)
where
    F: Fn(&RecordedReq) -> MockResp + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind localhost");
    let addr = listener.local_addr().unwrap();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_bg = Arc::clone(&recorded);
    let handler = Arc::new(handler);

    thread::spawn(move || {
        for _ in 0..expected_max_requests {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            if n == 0 {
                continue;
            }
            let raw = String::from_utf8_lossy(&buf[..n]);
            let mut lines = raw.lines();
            let req_line = lines.next().unwrap_or_default();
            let mut parts = req_line.split_whitespace();
            let method = parts.next().unwrap_or("GET").to_owned();
            let path = parts.next().unwrap_or("/").to_owned();
            let mut headers = HashMap::new();
            for line in lines {
                if line.is_empty() {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
                }
            }
            let req = RecordedReq {
                method,
                path,
                headers,
            };
            recorded_bg.lock().unwrap().push(req.clone());
            let resp = handler(&req);
            let mut wire = format!("HTTP/1.1 {}\r\n", resp.status_line);
            for (k, v) in resp.headers {
                wire.push_str(&format!("{k}: {v}\r\n"));
            }
            wire.push_str(&format!(
                "Content-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp.body.len(),
                resp.body
            ));
            let _ = stream.write_all(wire.as_bytes());
        }
    });

    (format!("http://{addr}"), recorded)
}

fn rich_article(title: &str) -> String {
    let para = format!(
        "{title}: This gated research article requires a multi-hop warmed session with chained cookies and referers. "
    )
    .repeat(10);
    format!(
        "<!doctype html><html><head><title>{title}</title></head><body><main><article><h1>{title}</h1><p>{para}</p></article></main></body></html>"
    )
}

#[test]
fn trust_warmup_multi_hop_unlocks_gated_target_and_enforces_3_hop_cap() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");

    let (base, recorded) = spawn_mock_server(12, |req| match req.path.as_str() {
        "/" => MockResp {
            status_line: "200 OK",
            headers: vec![("Set-Cookie", "sid=hop1; Path=/".into())],
            body: r#"<!doctype html><html><body>
                <a href="/categories">Categories</a>
            </body></html>"#
                .to_owned(),
        },
        "/categories" => MockResp {
            status_line: "200 OK",
            headers: vec![("Set-Cookie", "cat=hop2; Path=/".into())],
            body: r#"<!doctype html><html><body>
                <a href="/categories/tech">Tech</a>
            </body></html>"#
                .to_owned(),
        },
        "/categories/tech" => MockResp {
            status_line: "200 OK",
            headers: vec![("Set-Cookie", "trust=hop3; Path=/".into())],
            // 4th and 5th hops MUST NOT be visited (max 3 hops).
            body: r#"<!doctype html><html><body>
                <a href="/categories/tech/rust">Rust</a>
            </body></html>"#
                .to_owned(),
        },
        "/categories/tech/rust" => MockResp {
            status_line: "200 OK",
            headers: vec![("Set-Cookie", "overflow=bad; Path=/".into())],
            body: "<html><body>Should never be visited</body></html>".to_owned(),
        },
        "/articles/deep" => {
            let cookie = req.headers.get("cookie").map(String::as_str).unwrap_or("");
            let referer = req.headers.get("referer").map(String::as_str).unwrap_or("");
            if cookie.contains("sid=hop1")
                && cookie.contains("cat=hop2")
                && cookie.contains("trust=hop3")
                && referer.ends_with("/categories/tech")
            {
                MockResp {
                    status_line: "200 OK",
                    headers: vec![],
                    body: rich_article("Warmed Deep Article"),
                }
            } else {
                MockResp {
                    status_line: "403 Forbidden",
                    headers: vec![],
                    body:
                        "<html><body>Access Denied: missing multi-hop trust session</body></html>"
                            .to_owned(),
                }
            }
        }
        _ => MockResp {
            status_line: "404 Not Found",
            headers: vec![],
            body: "not found".to_owned(),
        },
    });

    let target = format!("{base}/articles/deep");

    // 1. Without `--warmup`, direct `get` fails because single-hop reactive warmup cannot collect hop2+hop3.
    let without = Command::new(bin)
        .args([
            "auto",
            "--tier",
            "http",
            &target,
            "--direct",
            "--retries",
            "0",
        ])
        .output()
        .expect("run get without warmup");
    assert!(
        !without.status.success(),
        "expected 403 without --warmup, got stdout={}",
        String::from_utf8_lossy(&without.stdout)
    );

    // Clear log before testing `--warmup`.
    recorded.lock().unwrap().clear();

    // 2. With `--warmup`, `auto --warmup` walks 3 hops, propagates cookies & Referer, and succeeds.
    let with_auto = Command::new(bin)
        .args(["auto", &target, "--warmup", "--direct", "--retries", "0"])
        .output()
        .expect("run auto --warmup");
    assert!(
        with_auto.status.success(),
        "auto --warmup failed: stderr={}",
        String::from_utf8_lossy(&with_auto.stderr)
    );

    let doc: Value = serde_json::from_slice(&with_auto.stdout).expect("valid JSON output");
    assert_eq!(doc["status"], 200);
    assert_eq!(doc["warmup"]["performed"], true);
    assert_eq!(doc["warmup"]["max_hops"], 3);
    assert_eq!(doc["warmup"]["cookies_collected"], 3);
    assert_eq!(doc["warmup"]["hops"].as_array().unwrap().len(), 3);
    assert_eq!(
        doc["warmup"]["path"],
        serde_json::json!([
            format!("{base}/"),
            format!("{base}/categories"),
            format!("{base}/categories/tech"),
        ])
    );

    let log = recorded.lock().unwrap();
    let paths: Vec<&str> = log.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(
        paths,
        vec!["/", "/categories", "/categories/tech", "/articles/deep"],
        "must stop at 3 warmup hops and never visit /categories/tech/rust"
    );
    // Every warmup hop must be read-only GET.
    assert!(log.iter().all(|r| r.method == "GET"));
    // Verify Referer chain.
    assert!(!log[0].headers.contains_key("referer"));
    assert_eq!(
        log[1].headers.get("referer").map(String::as_str),
        Some(format!("{base}/").as_str())
    );
    assert_eq!(
        log[2].headers.get("referer").map(String::as_str),
        Some(format!("{base}/categories").as_str())
    );
    assert_eq!(
        log[3].headers.get("referer").map(String::as_str),
        Some(format!("{base}/categories/tech").as_str())
    );
    // Verify cookie propagation at hop 2, hop 3, and target.
    assert!(log[1]
        .headers
        .get("cookie")
        .is_some_and(|c| c.contains("sid=hop1")));
    assert!(log[2]
        .headers
        .get("cookie")
        .is_some_and(|c| c.contains("sid=hop1") && c.contains("cat=hop2")));
    assert!(log[3]
        .headers
        .get("cookie")
        .is_some_and(|c| c.contains("sid=hop1")
            && c.contains("cat=hop2")
            && c.contains("trust=hop3")));
}

#[test]
fn trust_warmup_excludes_dangerous_auth_logout_mutating_and_external_links() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");

    let (base, recorded) = spawn_mock_server(10, |req| match req.path.as_str() {
        "/" => MockResp {
            status_line: "200 OK",
            headers: vec![("Set-Cookie", "s1=ok; Path=/".into())],
            body: r#"<!doctype html><html><body>
                <a href="https://external.example.org/out">External</a>
                <a href="/logout">Logout</a>
                <a href="/sign-out">Sign Out</a>
                <a href="/login">Login</a>
                <a href="/items/delete">Delete</a>
                <a href="/checkout">Checkout</a>
                <a href="/admin">Admin</a>
                <a href="/browse?action=delete">Query Delete</a>
                <a href="/mutate" data-method="post">Post Link</a>
                <a href="/manual.pdf" download>PDF</a>
                <a href="/section/news">Safe News Section</a>
            </body></html>"#
                .to_owned(),
        },
        "/section/news" => MockResp {
            status_line: "200 OK",
            headers: vec![("Set-Cookie", "s2=ok; Path=/".into())],
            // Only dangerous links here -> warm-up must stop cleanly after 2 hops.
            body: r#"<!doctype html><html><body>
                <a href="/account/settings">Settings</a>
                <a href="/oauth/callback">OAuth</a>
                <a href="javascript:void(0)">JS</a>
            </body></html>"#
                .to_owned(),
        },
        "/articles/safe" => {
            let cookie = req.headers.get("cookie").map(String::as_str).unwrap_or("");
            if cookie.contains("s1=ok") && cookie.contains("s2=ok") {
                MockResp {
                    status_line: "200 OK",
                    headers: vec![],
                    body: rich_article("Safe Warmup Target"),
                }
            } else {
                MockResp {
                    status_line: "403 Forbidden",
                    headers: vec![],
                    body: "<html><body>Forbidden</body></html>".to_owned(),
                }
            }
        }
        other => panic!("dangerous or unexpected URL was requested: {other}"),
    });

    let target = format!("{base}/articles/safe");
    let out = Command::new(bin)
        .args([
            "auto",
            "--tier",
            "http",
            &target,
            "--warmup",
            "--direct",
            "--retries",
            "0",
        ])
        .output()
        .expect("run get --warmup");
    assert!(
        out.status.success(),
        "get --warmup failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(doc["status"], 200);
    assert_eq!(doc["warmup"]["performed"], true);
    assert_eq!(doc["warmup"]["hops"].as_array().unwrap().len(), 2);
    assert_eq!(doc["warmup"]["cookies_collected"], 2);

    let paths: Vec<String> = recorded
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.path.clone())
        .collect();
    assert_eq!(paths, vec!["/", "/section/news", "/articles/safe"]);
}

#[test]
fn trust_warmup_default_off_and_ssrf_guard_blocks_loopback_under_public_only() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");

    let (base, recorded) = spawn_mock_server(4, |_req| MockResp {
        status_line: "200 OK",
        headers: vec![],
        body: rich_article("Normal Page"),
    });

    let target = format!("{base}/articles/normal");

    // 1. Default OFF: no warmup hops, no `warmup` key in JSON.
    let normal = Command::new(bin)
        .args([
            "auto",
            "--tier",
            "http",
            &target,
            "--direct",
            "--retries",
            "0",
        ])
        .output()
        .expect("run get without warmup");
    assert!(
        normal.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&normal.stderr)
    );
    let doc: Value = serde_json::from_slice(&normal.stdout).expect("valid JSON");
    assert!(
        doc.get("warmup").is_none(),
        "warmup must be omitted when off"
    );
    assert_eq!(recorded.lock().unwrap().len(), 1);

    // 2. SSRF guard under RUSTSCRAPLING_PUBLIC_ONLY=1 blocks hop 1 before hitting the server.
    recorded.lock().unwrap().clear();
    let blocked = Command::new(bin)
        .env("RUSTSCRAPLING_PUBLIC_ONLY", "1")
        .args([
            "auto",
            "--tier",
            "http",
            &target,
            "--warmup",
            "--direct",
            "--retries",
            "0",
        ])
        .output()
        .expect("run get --warmup under public_only");
    assert!(!blocked.status.success());
    let err_json: Value =
        serde_json::from_slice(&blocked.stderr).expect("structured error JSON on stderr");
    let msg = err_json["error"]["message"].as_str().unwrap_or("");
    assert!(
        msg.contains("hop 1") && msg.contains("ssrf_guard"),
        "expected hop 1 ssrf_guard error, got: {err_json}"
    );
    assert_eq!(
        recorded.lock().unwrap().len(),
        0,
        "SSRF guard must prevent any request from reaching localhost"
    );
}
