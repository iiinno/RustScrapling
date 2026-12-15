//! Deterministic mock-server tests for Rung -1:
//! - `Accept: text/markdown, text/html;q=0.9, */*;q=0.8` negotiation
//! - `Content-Type: text/markdown` / `text/x-markdown` pass-through (bypassing HTML parsing)
//! - Common output pipeline (`--outline`, `--section`, `--query`, `--max-chars`, `--fields`)
//! - `/llms.txt` and `/llms-full.txt` discovery via `--llms-txt` (plus HTML fallback rejection)
//! - `native_markdown: true` and `native_markdown_source` JSON metadata
//! - Unchanged `text/html` fallback behavior for non-supporting servers

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::Value;

#[derive(Clone, Debug)]
struct RecordedRequest {
    path: String,
    accept: Option<String>,
}

struct MockResponse {
    status_line: &'static str,
    content_type: &'static str,
    body: String,
}

fn spawn_mock_server<F>(
    expected_requests: usize,
    handler: F,
) -> (String, Arc<Mutex<Vec<RecordedRequest>>>)
where
    F: Fn(&str, Option<&str>) -> MockResponse + Send + Sync + 'static,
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
            let first_line = raw.lines().next().unwrap_or_default();
            let path = first_line
                .split_whitespace()
                .nth(1)
                .unwrap_or("/")
                .to_owned();
            let accept = raw
                .lines()
                .find(|line| line.to_ascii_lowercase().starts_with("accept:"))
                .and_then(|line| line.split_once(':'))
                .map(|(_, val)| val.trim().to_owned());
            recorded_clone.lock().unwrap().push(RecordedRequest {
                path: path.clone(),
                accept: accept.clone(),
            });
            let resp = handler(&path, accept.as_deref());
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

const SAMPLE_NATIVE_MD: &str = "\
# RustScrapling Rung -1 Guide

Native markdown served directly from the origin without HTML conversion.

## Quick Start

Install the CLI and pass `--md` to negotiate native Markdown.

```html
<!doctype html>
<html><body>This HTML snippet inside Markdown must stay verbatim.</body></html>
```

## Token Budget

Use `--max-chars`, `--outline`, `--section`, and `--query` to stay within context budgets.
";

#[test]
fn accept_negotiation_and_native_markdown_json_metadata() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let (base, recorded) = spawn_mock_server(2, |_path, accept| {
        if accept.is_some_and(|a| a.contains("text/markdown")) {
            MockResponse {
                status_line: "200 OK",
                content_type: "text/markdown; charset=utf-8",
                body: SAMPLE_NATIVE_MD.to_owned(),
            }
        } else {
            MockResponse {
                status_line: "200 OK",
                content_type: "text/html; charset=utf-8",
                body: "<!doctype html><html><body><h1>HTML Fallback</h1><p>Should not be hit when negotiating markdown.</p></body></html>".to_owned(),
            }
        }
    });

    // 1. `auto <url>` (default JSON) negotiates Accept: text/markdown and records metadata
    let out = Command::new(bin)
        .args(["auto", &format!("{base}/docs"), "--direct"])
        .output()
        .expect("run auto json");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(doc["native_markdown"], true);
    assert_eq!(doc["native_markdown_source"], "content_negotiation");
    assert_eq!(doc["metadata"]["native_markdown"], true);
    assert_eq!(
        doc["metadata"]["native_markdown_source"],
        "content_negotiation"
    );
    assert_eq!(doc["metadata"]["title"], "RustScrapling Rung -1 Guide");
    assert!(doc["content"]["markdown"]
        .as_str()
        .unwrap_or("")
        .contains("This HTML snippet inside Markdown must stay verbatim."));
    assert_eq!(doc["content"]["html"], "");
    let headings = doc["headings"].as_array().expect("headings array");
    assert!(headings.iter().any(|h| h == "Quick Start"));
    assert!(headings.iter().any(|h| h == "Token Budget"));

    // 2. `get <url> --md` negotiates Accept: text/markdown and streams native Markdown directly
    let out_md = Command::new(bin)
        .args([
            "auto",
            "--tier",
            "http",
            &format!("{base}/docs"),
            "--md",
            "--direct",
        ])
        .output()
        .expect("run get --md");
    assert!(
        out_md.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_md.stderr)
    );
    let stdout_md = String::from_utf8_lossy(&out_md.stdout);
    assert!(stdout_md.contains("# RustScrapling Rung -1 Guide"));
    assert!(stdout_md.contains("This HTML snippet inside Markdown must stay verbatim."));

    let reqs = recorded.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    for req in reqs.iter() {
        let accept = req.accept.as_deref().unwrap_or("");
        assert!(
            accept.contains("text/markdown"),
            "expected text/markdown in Accept header, got: {accept:?}"
        );
        assert!(
            accept.contains("text/html;q=0.9"),
            "expected text/html;q=0.9 in Accept header, got: {accept:?}"
        );
    }
}

#[test]
fn native_markdown_works_with_outline_section_query_max_chars_and_fields() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let (base, _recorded) = spawn_mock_server(5, |_path, _accept| MockResponse {
        status_line: "200 OK",
        content_type: "text/x-markdown; charset=utf-8",
        body: SAMPLE_NATIVE_MD.to_owned(),
    });
    let url = format!("{base}/guide");

    // 1. --outline (JSON) preserves native_markdown metadata and parses sections
    let outline_out = Command::new(bin)
        .args(["auto", &url, "--outline", "--direct"])
        .output()
        .expect("run --outline");
    assert!(
        outline_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&outline_out.stderr)
    );
    let outline_doc: Value = serde_json::from_slice(&outline_out.stdout).expect("outline json");
    assert_eq!(outline_doc["native_markdown"], true);
    assert_eq!(outline_doc["native_markdown_source"], "content_negotiation");
    assert_eq!(outline_doc["title"], "RustScrapling Rung -1 Guide");
    assert_eq!(outline_doc["section_count"], 3);

    // 2. --section with --md extracts only the matching section
    let section_out = Command::new(bin)
        .args([
            "auto",
            &url,
            "--section",
            "Token Budget",
            "--md",
            "--direct",
        ])
        .output()
        .expect("run --section");
    assert!(
        section_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&section_out.stderr)
    );
    let section_md = String::from_utf8_lossy(&section_out.stdout);
    assert!(section_md.contains("## Token Budget"), "got: {section_md}");
    assert!(section_md.contains("--max-chars"), "got: {section_md}");
    assert!(!section_md.contains("Install the CLI"), "got: {section_md}");

    // 3. --query filters matching passages
    let query_out = Command::new(bin)
        .args([
            "auto",
            &url,
            "--query",
            "context budgets",
            "--md",
            "--direct",
        ])
        .output()
        .expect("run --query");
    assert!(
        query_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&query_out.stderr)
    );
    let query_md = String::from_utf8_lossy(&query_out.stdout);
    assert!(query_md.contains("context budgets"), "got: {query_md}");

    // 4. --max-chars bounds native Markdown output
    let bounded_out = Command::new(bin)
        .args([
            "auto",
            "--tier",
            "http",
            &url,
            "--md",
            "--max-chars",
            "40",
            "--direct",
        ])
        .output()
        .expect("run --max-chars");
    assert!(
        bounded_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&bounded_out.stderr)
    );
    let bounded = String::from_utf8_lossy(&bounded_out.stdout);
    assert!(
        bounded.chars().count() <= 40,
        "expected <= 40 chars, got {}: {bounded:?}",
        bounded.chars().count()
    );

    // 5. --fields allows native_markdown and native_markdown_source
    let fields_out = Command::new(bin)
        .args([
            "auto",
            &url,
            "--fields",
            "url,native_markdown,native_markdown_source,markdown",
            "--direct",
        ])
        .output()
        .expect("run --fields");
    assert!(
        fields_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&fields_out.stderr)
    );
    let fields_doc: Value = serde_json::from_slice(&fields_out.stdout).expect("fields json");
    assert_eq!(fields_doc["native_markdown"], true);
    assert_eq!(fields_doc["native_markdown_source"], "content_negotiation");
    assert!(fields_doc["markdown"]
        .as_str()
        .unwrap_or("")
        .contains("RustScrapling Rung -1 Guide"));
}

#[test]
fn llms_txt_discovery_and_llms_full_txt_fallback() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");

    // Case A: /llms.txt exists -> short-circuits before fetching /docs/page
    let (base_a, rec_a) = spawn_mock_server(1, |path, _accept| match path {
        "/llms.txt" => MockResponse {
            status_line: "200 OK",
            content_type: "text/plain; charset=utf-8",
            body: "# Example Docs\n\n> Concise LLM index.\n\n## Links\n- [API](/api.md)\n"
                .to_owned(),
        },
        _ => MockResponse {
            status_line: "500 Internal Server Error",
            content_type: "text/plain",
            body: "should not be requested".to_owned(),
        },
    });
    let out_a = Command::new(bin)
        .args([
            "auto",
            &format!("{base_a}/docs/page"),
            "--llms-txt",
            "--direct",
        ])
        .output()
        .expect("run --llms-txt case A");
    assert!(
        out_a.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_a.stderr)
    );
    let doc_a: Value = serde_json::from_slice(&out_a.stdout).expect("json A");
    assert_eq!(doc_a["native_markdown"], true);
    assert_eq!(doc_a["native_markdown_source"], "llms_txt");
    assert_eq!(doc_a["metadata"]["native_markdown"], true);
    assert_eq!(doc_a["metadata"]["native_markdown_source"], "llms_txt");
    assert!(doc_a["url"].as_str().unwrap_or("").ends_with("/llms.txt"));
    assert!(doc_a["content"]["markdown"]
        .as_str()
        .unwrap_or("")
        .contains("Concise LLM index."));
    assert_eq!(rec_a.lock().unwrap().len(), 1);
    assert_eq!(rec_a.lock().unwrap()[0].path, "/llms.txt");

    // Case B: /llms.txt returns 404, /llms-full.txt returns 200 -> falls back to /llms-full.txt
    let (base_b, rec_b) = spawn_mock_server(2, |path, _accept| match path {
        "/llms.txt" => MockResponse {
            status_line: "404 Not Found",
            content_type: "text/plain",
            body: "Not Found".to_owned(),
        },
        "/llms-full.txt" => MockResponse {
            status_line: "200 OK",
            content_type: "text/markdown; charset=utf-8",
            body: "# Full Corpus\n\n## Details\nComplete markdown documentation.\n".to_owned(),
        },
        _ => MockResponse {
            status_line: "500 Internal Server Error",
            content_type: "text/plain",
            body: "unexpected".to_owned(),
        },
    });
    let out_b = Command::new(bin)
        .args([
            "auto",
            "--tier",
            "http",
            &format!("{base_b}/guide"),
            "--llms-txt",
            "--direct",
        ])
        .output()
        .expect("run --llms-txt case B");
    assert!(
        out_b.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_b.stderr)
    );
    let doc_b: Value = serde_json::from_slice(&out_b.stdout).expect("json B");
    assert_eq!(doc_b["native_markdown"], true);
    assert_eq!(doc_b["native_markdown_source"], "llms_full_txt");
    assert!(doc_b["content"]["markdown"]
        .as_str()
        .unwrap_or("")
        .contains("Complete markdown documentation."));
    let paths_b: Vec<String> = rec_b
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.path.clone())
        .collect();
    assert_eq!(paths_b, vec!["/llms.txt", "/llms-full.txt"]);

    // Case C: /llms.txt returns HTML SPA fallback (200 text/html) & /llms-full.txt 404 ->
    // rejects SPA fallback and falls back cleanly to the requested HTML page.
    let html_body = "<!doctype html><html><head><title>Real HTML</title></head><body><main><article><h1>Real HTML</h1><p>This is the real target page content after llms.txt fallback with enough prose to pass extraction.</p></article></main></body></html>";
    let (base_c, rec_c) = spawn_mock_server(3, move |path, _accept| match path {
        "/llms.txt" => MockResponse {
            status_line: "200 OK",
            content_type: "text/html; charset=utf-8",
            body: "<!doctype html><html><body>SPA Shell</body></html>".to_owned(),
        },
        "/llms-full.txt" => MockResponse {
            status_line: "404 Not Found",
            content_type: "text/plain",
            body: "Not Found".to_owned(),
        },
        "/real-page" => MockResponse {
            status_line: "200 OK",
            content_type: "text/html; charset=utf-8",
            body: html_body.to_owned(),
        },
        _ => MockResponse {
            status_line: "404 Not Found",
            content_type: "text/plain",
            body: "Not Found".to_owned(),
        },
    });
    let out_c = Command::new(bin)
        .args([
            "auto",
            &format!("{base_c}/real-page"),
            "--llms-txt",
            "--direct",
        ])
        .output()
        .expect("run --llms-txt case C");
    assert!(
        out_c.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_c.stderr)
    );
    let doc_c: Value = serde_json::from_slice(&out_c.stdout).expect("json C");
    assert!(
        doc_c.get("native_markdown").is_none(),
        "HTML fallback must not set native_markdown: {doc_c}"
    );
    assert!(doc_c["content"]["markdown"]
        .as_str()
        .unwrap_or("")
        .contains("real target page content"));
    let paths_c: Vec<String> = rec_c
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.path.clone())
        .collect();
    assert_eq!(paths_c, vec!["/llms.txt", "/llms-full.txt", "/real-page"]);
}

#[test]
fn non_supporting_html_server_preserves_existing_behavior_and_html_format_skips_md_accept() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let prose = "RustScrapling extracts clean article prose from traditional HTML servers without regression. "
        .repeat(3);
    let html = format!(
        "<!doctype html><html><head><title>Legacy HTML</title></head><body><main><article><h1>Legacy HTML</h1><p>{prose}</p></article></main></body></html>"
    );
    let (base, recorded) = spawn_mock_server(2, move |_path, _accept| MockResponse {
        status_line: "200 OK",
        content_type: "text/html; charset=utf-8",
        body: html.clone(),
    });

    // 1. Server ignores Accept: text/markdown and returns text/html -> normal HTML extraction
    let out_json = Command::new(bin)
        .args(["auto", &format!("{base}/article"), "--direct"])
        .output()
        .expect("run auto on html server");
    assert!(
        out_json.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_json.stderr)
    );
    let doc: Value = serde_json::from_slice(&out_json.stdout).expect("valid json");
    assert!(doc.get("native_markdown").is_none());
    assert!(doc["metadata"].get("native_markdown").is_none());
    assert_eq!(doc["metadata"]["title"], "Legacy HTML");
    assert!(doc["content"]["markdown"]
        .as_str()
        .unwrap_or("")
        .contains("traditional HTML servers"));

    // 2. Explicit `--format html` does NOT send `Accept: text/markdown`
    let out_html = Command::new(bin)
        .args([
            "auto",
            &format!("{base}/article"),
            "--format",
            "html",
            "--direct",
        ])
        .output()
        .expect("run auto --format html");
    assert!(
        out_html.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_html.stderr)
    );

    let reqs = recorded.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[0]
        .accept
        .as_deref()
        .unwrap_or("")
        .contains("text/markdown"));
    assert!(
        !reqs[1]
            .accept
            .as_deref()
            .unwrap_or("")
            .contains("text/markdown"),
        "--format html should not negotiate text/markdown, got: {:?}",
        reqs[1].accept
    );
}
