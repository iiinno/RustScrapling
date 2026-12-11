//! Deterministic local mock-server tests for `--archive-fallback` (Issue #300):
//! - Default OFF: never queries the archive endpoint when `--archive-fallback` is omitted
//! - 404 / 410 / connection refused automatic Wayback Machine CDX + snapshot fallback
//! - Provenance metadata in JSON (`archived`, `archive_source`, `archive_timestamp`, `archive_url`)
//! - Provenance header (`[archived: YYYY-MM-DD | wayback]`) in `--md`, `--outline --md`, and `--query --md`
//! - Graceful retention of original error when CDX has no 200 snapshot
//! - `rscr research --archive-fallback` flag wiring

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::Value;

struct MockResponse {
    status_line: &'static str,
    content_type: &'static str,
    body: String,
}

fn spawn_mock_server<F>(expected_requests: usize, handler: F) -> (String, Arc<Mutex<Vec<String>>>)
where
    F: Fn(&str) -> MockResponse + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind localhost");
    let addr = listener.local_addr().unwrap();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_clone = Arc::clone(&recorded);
    let handler = Arc::new(handler);

    thread::spawn(move || {
        for _ in 0..expected_requests {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            let raw = String::from_utf8_lossy(&buf[..n]);
            let path = raw
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/")
                .to_owned();
            recorded_clone.lock().unwrap().push(path.clone());
            let resp = handler(&path);
            let wire = format!(
                "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp.status_line,
                resp.content_type,
                resp.body.len(),
                resp.body
            );
            let _ = stream.write_all(wire.as_bytes());
        }
    });

    (format!("http://{addr}"), recorded)
}

const ARCHIVED_HTML: &str = "\
<!doctype html>
<html>
<head><title>Historical Quantum Study</title></head>
<body>
<main>
<h1>Historical Quantum Study</h1>
<p>This primary-source paper documents early quantum error correction experiments that later went offline when the original research portal shut down.</p>
<h2>Experimental Setup</h2>
<p>Researchers measured coherence lifetimes across superconducting qubits at cryogenic temperatures and recorded reproducible benchmarks.</p>
<h2>Key Findings</h2>
<p>Surface code thresholds remained stable across repeated calibration cycles, confirming practical fault-tolerant scaling.</p>
</main>
</body>
</html>";

fn spawn_mock_wayback(
    expected_requests: usize,
    snapshot_ts: &'static str,
    original_url: String,
    has_snapshot: bool,
) -> (String, Arc<Mutex<Vec<String>>>) {
    spawn_mock_server(expected_requests, move |path| {
        if path.starts_with("/cdx/search/cdx") {
            let body = if has_snapshot {
                format!(
                    r#"[["timestamp","original","statuscode","mimetype"],["20240101000000","{original_url}","200","text/html"],["{snapshot_ts}","{original_url}","200","text/html"]]"#
                )
            } else {
                r#"[["timestamp","original","statuscode","mimetype"]]"#.to_owned()
            };
            MockResponse {
                status_line: "200 OK",
                content_type: "application/json",
                body,
            }
        } else if path.starts_with(&format!("/web/{snapshot_ts}id_/")) {
            MockResponse {
                status_line: "200 OK",
                content_type: "text/html; charset=utf-8",
                body: ARCHIVED_HTML.to_owned(),
            }
        } else {
            MockResponse {
                status_line: "404 Not Found",
                content_type: "text/plain",
                body: "archive path not found".to_owned(),
            }
        }
    })
}

#[test]
fn default_off_never_queries_archive_on_404() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let (origin, _) = spawn_mock_server(1, |_path| MockResponse {
        status_line: "404 Not Found",
        content_type: "text/html; charset=utf-8",
        body: "<html><body><h1>404 Not Found</h1><p>Missing page</p></body></html>".to_owned(),
    });
    let target = format!("{origin}/dead-article");
    let (wayback, wayback_reqs) = spawn_mock_wayback(1, "20251112103000", target.clone(), true);

    let out = Command::new(bin)
        .args(["auto", &target, "--direct"])
        .env("RUSTSCRAPLING_WAYBACK_BASE_URL", &wayback)
        .output()
        .expect("run auto without --archive-fallback");

    assert!(
        !out.status.success(),
        "404 without --archive-fallback must fail"
    );
    assert!(
        wayback_reqs.lock().unwrap().is_empty(),
        "archive endpoint must NOT be contacted when --archive-fallback is omitted"
    );
}

#[test]
fn archive_fallback_recovers_404_in_json_md_outline_and_query() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let (origin, _) = spawn_mock_server(4, |_path| MockResponse {
        status_line: "404 Not Found",
        content_type: "text/html; charset=utf-8",
        body: "<html><body><h1>404 Not Found</h1></body></html>".to_owned(),
    });
    let target = format!("{origin}/papers/quantum");
    let (wayback, wayback_reqs) = spawn_mock_wayback(8, "20251112103000", target.clone(), true);
    let expected_archive_url = format!("{wayback}/web/20251112103000id_/{target}");

    // 1. JSON output carries provenance fields
    let out_json = Command::new(bin)
        .args(["auto", &target, "--archive-fallback", "--direct"])
        .env("RUSTSCRAPLING_WAYBACK_BASE_URL", &wayback)
        .output()
        .expect("run auto json");
    assert!(
        out_json.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_json.stderr)
    );
    let doc: Value = serde_json::from_slice(&out_json.stdout).expect("valid JSON");
    assert_eq!(doc["status"], 200);
    assert_eq!(doc["url"], target);
    assert_eq!(doc["archived"], true);
    assert_eq!(doc["archive_source"], "wayback");
    assert_eq!(doc["archive_date"], "2025-11-12");
    assert_eq!(doc["archive_timestamp"], "2025-11-12T10:30:00Z");
    assert_eq!(doc["archive_url"], expected_archive_url);
    assert_eq!(doc["metadata"]["archived"], true);
    assert_eq!(doc["metadata"]["archive_source"], "wayback");
    assert_eq!(doc["metadata"]["archive_url"], expected_archive_url);
    assert!(doc["content"]["markdown"]
        .as_str()
        .unwrap_or("")
        .contains("Historical Quantum Study"));

    // 2. Markdown output starts with provenance header badge + URL
    let out_md = Command::new(bin)
        .args(["auto", &target, "--archive-fallback", "--md", "--direct"])
        .env("RUSTSCRAPLING_WAYBACK_BASE_URL", &wayback)
        .output()
        .expect("run auto --md");
    assert!(
        out_md.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_md.stderr)
    );
    let md_stdout = String::from_utf8_lossy(&out_md.stdout);
    assert!(
        md_stdout.starts_with("[archived: 2025-11-12 | wayback]"),
        "expected provenance header at top of markdown output, got: {md_stdout}"
    );
    assert!(md_stdout.contains(&expected_archive_url));
    assert!(md_stdout.contains("Historical Quantum Study"));

    // 3. Outline pipeline works on archived content and keeps header badge
    let out_outline = Command::new(bin)
        .args([
            "auto",
            &target,
            "--archive-fallback",
            "--outline",
            "--md",
            "--direct",
        ])
        .env("RUSTSCRAPLING_WAYBACK_BASE_URL", &wayback)
        .output()
        .expect("run auto --outline --md");
    assert!(
        out_outline.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_outline.stderr)
    );
    let outline_stdout = String::from_utf8_lossy(&out_outline.stdout);
    assert!(outline_stdout.starts_with("[archived: 2025-11-12 | wayback]"));
    assert!(outline_stdout.contains("Experimental Setup"));
    assert!(outline_stdout.contains("Key Findings"));

    // 4. Query pipeline works on archived content and keeps header badge
    let out_query = Command::new(bin)
        .args([
            "auto",
            &target,
            "--archive-fallback",
            "--query",
            "surface code",
            "--md",
            "--direct",
        ])
        .env("RUSTSCRAPLING_WAYBACK_BASE_URL", &wayback)
        .output()
        .expect("run auto --query --md");
    assert!(
        out_query.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_query.stderr)
    );
    let query_stdout = String::from_utf8_lossy(&out_query.stdout);
    assert!(query_stdout.starts_with("[archived: 2025-11-12 | wayback]"));
    assert!(query_stdout.contains("Surface code thresholds"));

    assert_eq!(wayback_reqs.lock().unwrap().len(), 8);
}

#[test]
fn archive_fallback_recovers_410_and_connection_refused() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");

    // 410 Gone
    let (origin_410, _) = spawn_mock_server(1, |_path| MockResponse {
        status_line: "410 Gone",
        content_type: "text/html; charset=utf-8",
        body: "<html><body><h1>410 Gone</h1></body></html>".to_owned(),
    });
    let target_410 = format!("{origin_410}/removed");
    let (wayback_410, _) = spawn_mock_wayback(2, "20251001120000", target_410.clone(), true);

    let out_410 = Command::new(bin)
        .args(["auto", &target_410, "--archive-fallback", "--direct"])
        .env("RUSTSCRAPLING_WAYBACK_BASE_URL", &wayback_410)
        .output()
        .expect("run auto on 410");
    assert!(
        out_410.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_410.stderr)
    );
    let doc_410: Value = serde_json::from_slice(&out_410.stdout).expect("valid JSON");
    assert_eq!(doc_410["archived"], true);
    assert_eq!(doc_410["archive_date"], "2025-10-01");
    assert_eq!(doc_410["archive_source"], "wayback");

    // Connection refused (closed port)
    let closed_listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
    let closed_addr = closed_listener.local_addr().unwrap();
    drop(closed_listener);
    let target_closed = format!("http://{closed_addr}/shutdown-site");
    let (wayback_closed, _) = spawn_mock_wayback(2, "20250915091500", target_closed.clone(), true);

    let out_closed = Command::new(bin)
        .args([
            "auto",
            &target_closed,
            "--archive-fallback",
            "--direct",
            "--retries",
            "0",
        ])
        .env("RUSTSCRAPLING_WAYBACK_BASE_URL", &wayback_closed)
        .output()
        .expect("run auto on connection refused");
    assert!(
        out_closed.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_closed.stderr)
    );
    let doc_closed: Value = serde_json::from_slice(&out_closed.stdout).expect("valid JSON");
    assert_eq!(doc_closed["archived"], true);
    assert_eq!(doc_closed["archive_date"], "2025-09-15");
    assert_eq!(doc_closed["archive_source"], "wayback");
}

#[test]
fn archive_fallback_preserves_original_error_when_no_snapshot_exists() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let (origin, _) = spawn_mock_server(1, |_path| MockResponse {
        status_line: "404 Not Found",
        content_type: "text/html; charset=utf-8",
        body: "<html><body><h1>404 Not Found</h1></body></html>".to_owned(),
    });
    let target = format!("{origin}/never-archived");
    let (wayback, _) = spawn_mock_wayback(1, "20251112103000", target.clone(), false);

    let out = Command::new(bin)
        .args(["auto", &target, "--archive-fallback", "--direct"])
        .env("RUSTSCRAPLING_WAYBACK_BASE_URL", &wayback)
        .output()
        .expect("run auto with empty CDX");
    assert!(!out.status.success());
    let err: Value = serde_json::from_slice(&out.stderr).expect("error JSON on stderr");
    assert_eq!(err["error"]["status"], 404);
}

#[test]
fn research_command_supports_archive_fallback_flag() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let (origin, _) = spawn_mock_server(1, |_path| MockResponse {
        status_line: "404 Not Found",
        content_type: "text/html; charset=utf-8",
        body: "<html><body><h1>404 Not Found</h1></body></html>".to_owned(),
    });
    let target = format!("{origin}/archived-paper");
    let (wayback, _) = spawn_mock_wayback(2, "20251112103000", target.clone(), true);

    let out = Command::new(bin)
        .args([
            "research",
            "quantum error correction",
            "--url",
            &target,
            "--archive-fallback",
            "--direct",
            "--format",
            "md",
        ])
        .env("RUSTSCRAPLING_WAYBACK_BASE_URL", &wayback)
        .output()
        .expect("run research --archive-fallback");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Historical Quantum Study") || stdout.contains("quantum error correction"),
        "expected archived content in research output, got: {stdout}"
    );
}
