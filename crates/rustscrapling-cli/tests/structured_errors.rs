//! End-to-end regression tests for structured CLI recovery metadata
//! (`retryable`, `suggested_action`, `suggested_command`), secret sanitization,
//! and the uniform exit code contract (#245).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};
use std::time::Duration;

use serde_json::Value;

const CLOUDFLARE_CHALLENGE: &str =
    "<!doctype html><html><head><title>Just a moment...</title></head>\
<body><p>Verifying you are human</p>\
<script>window._cf_chl_opt={};window.__cf={cType:'managed'};</script></body></html>";

const LOGIN_FORM_HTML: &str = "<!doctype html><html><head><title>Sign in</title></head>\
<body><main><h1>Sign in to continue</h1>\
<form action=\"/login\" method=\"post\">\
<input type=\"email\" name=\"email\" required>\
<input type=\"password\" name=\"password\" required>\
<button type=\"submit\">Sign in</button>\
</form></main></body></html>";

const SPA_SHELL_HTML: &str = "<!doctype html><html><head><title>App</title></head>\
<body><div id=\"root\"></div><script src=\"/static/bundle.js\"></script></body></html>";

const EMPTY_HTML: &str =
    "<!doctype html><html><head><title>Blank</title></head><body></body></html>";

fn start_fixture_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind localhost");
    let addr = listener.local_addr().expect("local addr");
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || handle_client(stream));
        }
    });
    format!("http://{addr}")
}

fn handle_client(mut stream: std::net::TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut buf = [0u8; 4096];
    let n = stream.read(&mut buf).unwrap_or(0);
    let head = String::from_utf8_lossy(&buf[..n]);
    let raw_target = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/");
    let path = raw_target.split('?').next().unwrap_or(raw_target);

    match path {
        "/eof" => {
            drop(stream);
        }
        "/stall" => {
            std::thread::sleep(Duration::from_secs(4));
        }
        "/rate-limit" => {
            let body = "Too Many Requests";
            let resp = format!(
                "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 45\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
        "/rate-limit-no-header" => {
            let body = "Too Many Requests";
            let resp = format!(
                "HTTP/1.1 429 Too Many Requests\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
        "/cf" => {
            let resp = format!(
                "HTTP/1.1 403 Forbidden\r\nServer: cloudflare\r\nCF-RAY: 1234567890-NRT\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{CLOUDFLARE_CHALLENGE}",
                CLOUDFLARE_CHALLENGE.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
        "/login" => {
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{LOGIN_FORM_HTML}",
                LOGIN_FORM_HTML.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
        "/spa" => {
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{SPA_SHELL_HTML}",
                SPA_SHELL_HTML.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
        "/empty" => {
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{EMPTY_HTML}",
                EMPTY_HTML.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
        "/not-found" => {
            let body = "Not Found";
            let resp = format!(
                "HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
        "/server-error" => {
            let body = "Service Unavailable";
            let resp = format!(
                "HTTP/1.1 503 Service Unavailable\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
        _ => {
            let body = "<html><body><main><h1>OK</h1><p>Content present here for testing.</p></main></body></html>";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    }
}

fn run_bin(bin: &str, args: &[&str]) -> (i32, Value, Output) {
    let output = Command::new(bin)
        .args(args)
        .env("NO_PROXY", "127.0.0.1")
        .env("no_proxy", "127.0.0.1")
        .output()
        .expect("spawn CLI binary");
    let code = output.status.code().unwrap_or(-1);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let doc: Value = serde_json::from_str(stderr.trim()).unwrap_or_else(|e| {
        panic!("expected JSON error on stderr for {args:?} (exit {code}): {e}\nstderr={stderr}")
    });
    assert_eq!(doc["schema_version"], 1, "{args:?}: {doc}");
    assert!(doc["error"]["kind"].is_string(), "{args:?}: {doc}");
    assert!(doc["error"]["message"].is_string(), "{args:?}: {doc}");
    assert!(doc["error"]["hint"].is_string(), "{args:?}: {doc}");
    assert!(doc["error"]["retryable"].is_boolean(), "{args:?}: {doc}");
    assert!(
        doc["error"]["suggested_action"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "{args:?}: {doc}"
    );
    (code, doc, output)
}

fn run_cli(args: &[&str]) -> (i32, Value) {
    let (code, doc, _) = run_bin(env!("CARGO_BIN_EXE_rustscrapling"), args);
    (code, doc)
}

#[test]
fn exit_codes_and_recovery_metadata_match_contract_end_to_end() {
    let base = start_fixture_server();

    // Exit 2: invalid_arguments (--md conflicts with --format)
    let (code, doc) = run_cli(&["auto", "missing.html", "--md", "--format", "json"]);
    assert_eq!(code, 2, "{doc}");
    assert_eq!(doc["error"]["kind"], "invalid_arguments", "{doc}");
    assert_eq!(doc["error"]["retryable"], false, "{doc}");
    assert_eq!(doc["error"]["suggested_action"], "fix_arguments", "{doc}");
    assert_eq!(
        doc["error"]["suggested_command"], "rustscrapling auto --help",
        "{doc}"
    );

    // Exit 2: invalid_request (unsupported scheme rejected at fetch layer)
    let (code, doc) = run_cli(&[
        "auto",
        "--tier",
        "http",
        "ftp://user:secret@example.com/file",
        "--direct",
    ]);
    assert_eq!(code, 2, "{doc}");
    assert_eq!(doc["error"]["kind"], "invalid_request", "{doc}");
    assert_eq!(doc["error"]["retryable"], false, "{doc}");
    assert_eq!(doc["error"]["suggested_action"], "fix_arguments", "{doc}");
    let stderr_str = doc.to_string();
    assert!(!stderr_str.contains("secret"), "secret leaked: {doc}");

    // Exit 3: stage_timeout (preserves `deadline`, bumps timeout in suggested_command)
    let stall_url = format!("{base}/stall");
    let (code, doc) = run_cli(&[
        "auto",
        "--tier",
        "http",
        &stall_url,
        "--direct",
        "--retries",
        "0",
        "--timeout",
        "1",
    ]);
    assert_eq!(code, 3, "{doc}");
    assert_eq!(doc["error"]["kind"], "stage_timeout", "{doc}");
    assert!(doc["error"]["deadline"].is_string(), "{doc}");
    assert_eq!(doc["error"]["retryable"], true, "{doc}");
    assert_eq!(
        doc["error"]["suggested_action"], "increase_timeout",
        "{doc}"
    );
    assert_eq!(
        doc["error"]["suggested_command"],
        format!("rustscrapling auto {stall_url} --timeout 30"),
        "{doc}"
    );

    // Exit 3: rate_limited with Retry-After header (preserves status & retry_after_s)
    let rl_url = format!("{base}/rate-limit");
    let (code, doc) = run_cli(&[
        "auto",
        "--tier",
        "http",
        &rl_url,
        "--direct",
        "--retries",
        "0",
        "--timeout",
        "5",
    ]);
    assert_eq!(code, 3, "{doc}");
    assert_eq!(doc["error"]["kind"], "rate_limited", "{doc}");
    assert_eq!(doc["error"]["status"], 429, "{doc}");
    assert_eq!(doc["error"]["retry_after_s"], 45, "{doc}");
    assert_eq!(doc["error"]["retryable"], true, "{doc}");
    assert_eq!(
        doc["error"]["suggested_action"], "wait_retry_after",
        "{doc}"
    );
    assert_eq!(
        doc["error"]["suggested_command"],
        format!("sleep 45 && rustscrapling auto {rl_url}"),
        "{doc}"
    );

    // Exit 3: rate_limited without Retry-After header falls back to --profile low-load
    let rl_no_hdr = format!("{base}/rate-limit-no-header");
    let (code, doc) = run_cli(&[
        "auto",
        "--tier",
        "http",
        &rl_no_hdr,
        "--direct",
        "--retries",
        "0",
        "--timeout",
        "5",
    ]);
    assert_eq!(code, 3, "{doc}");
    assert_eq!(doc["error"]["kind"], "rate_limited", "{doc}");
    assert_eq!(doc["error"]["retryable"], true, "{doc}");
    assert_eq!(
        doc["error"]["suggested_action"], "wait_retry_after",
        "{doc}"
    );
    assert_eq!(
        doc["error"]["suggested_command"],
        format!("rustscrapling auto {rl_no_hdr} --profile low-load"),
        "{doc}"
    );

    // Exit 3: unexpected_eof / connection_reset
    let eof_url = format!("{base}/eof");
    let (code, doc) = run_cli(&[
        "auto",
        "--tier",
        "http",
        &eof_url,
        "--direct",
        "--retries",
        "0",
        "--timeout",
        "5",
    ]);
    assert_eq!(code, 3, "{doc}");
    let eof_kind = doc["error"]["kind"].as_str().unwrap();
    assert!(
        matches!(eof_kind, "unexpected_eof" | "connection_reset"),
        "{doc}"
    );
    assert_eq!(doc["error"]["retryable"], true, "{doc}");
    assert_eq!(doc["error"]["suggested_action"], "retry", "{doc}");
    assert_eq!(
        doc["error"]["suggested_command"],
        format!("rustscrapling auto {eof_url} --retries 2"),
        "{doc}"
    );

    // Exit 4: source_refused on HTTP-only `get` suggests escalating to `auto`
    let cf_url = format!("{base}/cf");
    let (code, doc) = run_cli(&[
        "auto",
        "--tier",
        "http",
        &cf_url,
        "--direct",
        "--retries",
        "0",
    ]);
    assert_eq!(code, 4, "{doc}");
    assert_eq!(doc["error"]["kind"], "source_refused", "{doc}");
    assert_eq!(doc["error"]["waf_vendor"], "cloudflare", "{doc}");
    assert_eq!(doc["error"]["retryable"], false, "{doc}");
    assert_eq!(
        doc["error"]["suggested_action"], "escalate_browser",
        "{doc}"
    );
    assert_eq!(
        doc["error"]["suggested_command"],
        format!("rustscrapling auto {cf_url}"),
        "{doc}"
    );

    // Exit 4: source_refused on `auto` respects the block and omits suggested_command
    let (code, doc) = run_cli(&[
        "auto",
        &cf_url,
        "--direct",
        "--retries",
        "0",
        "--chrome-path",
        "/nonexistent/rustscrapling-test-chrome",
    ]);
    assert_eq!(code, 4, "{doc}");
    assert_eq!(doc["error"]["kind"], "source_refused", "{doc}");
    assert_eq!(doc["error"]["retryable"], false, "{doc}");
    assert_eq!(doc["error"]["suggested_action"], "respect_block", "{doc}");
    assert!(doc["error"].get("suggested_command").is_none(), "{doc}");

    // Exit 5: login_required suggests `auth add <host>`
    let login_url = format!("{base}/login");
    let (code, doc) = run_cli(&[
        "auto",
        "--tier",
        "http",
        &login_url,
        "--direct",
        "--retries",
        "0",
    ]);
    assert_eq!(code, 5, "{doc}");
    assert_eq!(doc["error"]["kind"], "login_required", "{doc}");
    assert_eq!(doc["error"]["retryable"], false, "{doc}");
    assert_eq!(doc["error"]["suggested_action"], "auth_add", "{doc}");
    assert_eq!(
        doc["error"]["suggested_command"], "rustscrapling auth add 127.0.0.1",
        "{doc}"
    );

    // Exit 6: empty on `get` suggests `fetch`
    let empty_url = format!("{base}/empty");
    let (code, doc) = run_cli(&[
        "auto",
        "--tier",
        "http",
        &empty_url,
        "--direct",
        "--retries",
        "0",
    ]);
    assert_eq!(code, 6, "{doc}");
    assert_eq!(doc["error"]["kind"], "empty", "{doc}");
    assert_eq!(doc["error"]["retryable"], false, "{doc}");
    assert_eq!(
        doc["error"]["suggested_action"], "escalate_browser",
        "{doc}"
    );
    assert_eq!(
        doc["error"]["suggested_command"],
        format!("rustscrapling fetch {empty_url}"),
        "{doc}"
    );

    // Exit 6: needs_rendering (SPA shell) suggests `fetch`
    let spa_url = format!("{base}/spa");
    let (code, doc) = run_cli(&[
        "auto",
        "--tier",
        "http",
        &spa_url,
        "--direct",
        "--retries",
        "0",
    ]);
    assert_eq!(code, 6, "{doc}");
    assert_eq!(doc["error"]["kind"], "needs_rendering", "{doc}");
    assert_eq!(doc["error"]["retryable"], false, "{doc}");
    assert_eq!(
        doc["error"]["suggested_action"], "escalate_browser",
        "{doc}"
    );
    assert_eq!(
        doc["error"]["suggested_command"],
        format!("rustscrapling fetch {spa_url}"),
        "{doc}"
    );

    // Exit 1: connection_refused (non-retryable)
    let dead = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_port = dead.local_addr().unwrap().port();
    drop(dead);
    let (code, doc) = run_cli(&[
        "auto",
        "--tier",
        "http",
        &format!("http://127.0.0.1:{dead_port}/"),
        "--direct",
        "--retries",
        "0",
        "--timeout",
        "5",
    ]);
    assert_eq!(code, 1, "{doc}");
    assert_eq!(doc["error"]["kind"], "connection_refused", "{doc}");
    assert_eq!(doc["error"]["retryable"], false, "{doc}");
    assert_eq!(doc["error"]["suggested_action"], "inspect_input", "{doc}");

    // Exit 1: HTTP 404 (non-retryable) vs HTTP 503 (retryable)
    let not_found_url = format!("{base}/not-found");
    let (code, doc) = run_cli(&[
        "auto",
        "--tier",
        "http",
        &not_found_url,
        "--direct",
        "--retries",
        "0",
    ]);
    assert_eq!(code, 1, "{doc}");
    assert_eq!(doc["error"]["kind"], "source_http", "{doc}");
    assert_eq!(doc["error"]["status"], 404, "{doc}");
    assert_eq!(doc["error"]["retryable"], false, "{doc}");
    assert_eq!(doc["error"]["suggested_action"], "inspect_input", "{doc}");
    assert!(doc["error"].get("suggested_command").is_none(), "{doc}");

    let err503_url = format!("{base}/server-error");
    let (code, doc) = run_cli(&[
        "auto",
        "--tier",
        "http",
        &err503_url,
        "--direct",
        "--retries",
        "0",
    ]);
    assert_eq!(code, 1, "{doc}");
    assert_eq!(doc["error"]["kind"], "source_http", "{doc}");
    assert_eq!(doc["error"]["status"], 503, "{doc}");
    assert_eq!(doc["error"]["retryable"], true, "{doc}");
    assert_eq!(doc["error"]["suggested_action"], "retry", "{doc}");
    assert_eq!(
        doc["error"]["suggested_command"],
        format!("rustscrapling auto {err503_url} --retries 2"),
        "{doc}"
    );

    // Exit 1: local file missing (`io`)
    let (code, doc) = run_cli(&[
        "select",
        "/nonexistent/rustscrapling-missing.html",
        "--css",
        "h1",
    ]);
    assert_eq!(code, 1, "{doc}");
    assert_eq!(doc["error"]["kind"], "io", "{doc}");
    assert_eq!(doc["error"]["retryable"], false, "{doc}");
    assert_eq!(doc["error"]["suggested_action"], "inspect_input", "{doc}");

    // Exit 1: auth_store plain password store rejected without --allow-plain-store
    let auth_dir = std::env::temp_dir().join(format!("rs-err-auth-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&auth_dir);
    let out = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
        .env("RUSTSCRAPLING_AUTH_DIR", &auth_dir)
        .args([
            "auth",
            "login",
            "google",
            "--password-store",
            "basic",
            "--dry-run",
        ])
        .output()
        .expect("run auth login");
    assert_eq!(out.status.code(), Some(1));
    let auth_doc: Value = serde_json::from_slice(&out.stderr).expect("json stderr");
    assert_eq!(auth_doc["error"]["kind"], "auth_store", "{auth_doc}");
    assert_eq!(auth_doc["error"]["retryable"], false, "{auth_doc}");
    let _ = std::fs::remove_dir_all(&auth_dir);
}

#[test]
fn suggested_command_never_leaks_credentials_tokens_or_cookies() {
    let base = start_fixture_server();
    let host_port = base.trim_start_matches("http://");
    // 1. Embedded URL userinfo (`user:pass@`) is rejected upfront as invalid_request (exit 2)
    //    and never leaked into stderr or suggested_command.
    let userinfo_url = format!("http://alice_user:hunter2_secret@{host_port}/empty?token=u_tok");
    let (code, doc) = run_cli(&[
        "auto",
        "--tier",
        "http",
        &userinfo_url,
        "--direct",
        "--retries",
        "0",
    ]);
    assert_eq!(code, 2, "{doc}");
    assert_eq!(doc["error"]["kind"], "invalid_request", "{doc}");
    assert_eq!(doc["error"]["retryable"], false, "{doc}");
    assert_eq!(doc["error"]["suggested_action"], "fix_arguments", "{doc}");
    let userinfo_json = doc.to_string();
    for forbidden in ["alice_user", "hunter2_secret", "u_tok"] {
        assert!(
            !userinfo_json.contains(forbidden),
            "userinfo error leaked {forbidden}: {userinfo_json}"
        );
    }

    // 2. Query-string tokens/cookies/passwords/JWTs and fragments are stripped from
    //    suggested_command while preserving safe query parameters.
    let dirty_url = format!(
        "http://{host_port}/empty?page=2&access_token=tok_secret_1&api_key=ak_secret_2&password=pw_secret_3&cookie=sid_secret_4&session_id=sess_secret_5&sig=sig_secret_6&gh=ghp_1234567890abcdef123456&jwt=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1c2VyIn0.signaturepart&lang=ja#access_token=frag_secret_7"
    );

    let (code, doc) = run_cli(&[
        "auto",
        "--tier",
        "http",
        &dirty_url,
        "--direct",
        "--retries",
        "0",
    ]);
    assert_eq!(code, 6, "{doc}");
    assert_eq!(doc["error"]["kind"], "empty", "{doc}");
    let cmd = doc["error"]["suggested_command"]
        .as_str()
        .expect("expected suggested_command");
    assert_eq!(
        cmd,
        format!("rustscrapling fetch 'http://{host_port}/empty?page=2&lang=ja'"),
        "unexpected suggested_command: {cmd}"
    );
    for forbidden in [
        "alice_user",
        "hunter2_secret",
        "tok_secret_1",
        "ak_secret_2",
        "pw_secret_3",
        "sid_secret_4",
        "sess_secret_5",
        "sig_secret_6",
        "ghp_1234567890abcdef123456",
        "eyJhbGciOiJIUzI1NiJ9",
        "signaturepart",
        "frag_secret_7",
    ] {
        assert!(
            !cmd.contains(forbidden),
            "suggested_command leaked {forbidden}: {cmd}"
        );
    }

    // Mutating POST with --data secret must not emit a retry suggested_command.
    let post_url = format!("{base}/rate-limit");
    let (code, doc) = run_cli(&[
        "auto",
        "--method",
        "POST",
        &post_url,
        "--direct",
        "--retries",
        "0",
        "--data",
        "token=post_body_secret",
    ]);
    assert_eq!(code, 3, "{doc}");
    assert!(doc["error"].get("suggested_command").is_none(), "{doc}");
    assert!(
        !doc.to_string().contains("post_body_secret"),
        "POST body leaked: {doc}"
    );

    // Dead proxy with credentials must never echo proxy userinfo into suggested_command.
    let dead_proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_proxy_port = dead_proxy.local_addr().unwrap().port();
    drop(dead_proxy);
    let target = format!("{base}/empty");
    let proxy_url = format!("http://puser_hidden:ppass_hidden@127.0.0.1:{dead_proxy_port}");
    let out = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
        .args([
            "auto",
            "--tier",
            "http",
            "--proxy",
            &proxy_url,
            "--retries",
            "0",
            "--timeout",
            "3",
            &target,
        ])
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .output()
        .expect("run get via dead proxy");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    let proxy_doc: Value = serde_json::from_str(stderr.trim()).expect("json stderr");
    assert!(
        !stderr.contains("puser_hidden") && !stderr.contains("ppass_hidden"),
        "proxy credentials leaked in stderr: {stderr}"
    );
    if let Some(cmd) = proxy_doc["error"]["suggested_command"].as_str() {
        assert!(
            !cmd.contains(&dead_proxy_port.to_string()),
            "suggested_command must target page URL, not proxy URL: {cmd}"
        );
    }
}

#[test]
fn rscr_alias_preserves_exit_codes_and_structured_error_json() {
    let base = start_fixture_server();
    let cf_url = format!("{base}/cf");
    let empty_url = format!("{base}/empty");

    for (args, expected_code) in [
        (
            vec![
                "auto",
                "--tier",
                "http",
                cf_url.as_str(),
                "--direct",
                "--retries",
                "0",
            ],
            4,
        ),
        (
            vec![
                "auto",
                "--tier",
                "http",
                empty_url.as_str(),
                "--direct",
                "--retries",
                "0",
            ],
            6,
        ),
        (vec!["auto", "missing.html", "--md", "--format", "json"], 2),
    ] {
        let (code_a, doc_a, _) = run_bin(env!("CARGO_BIN_EXE_rustscrapling"), &args);
        let (code_b, doc_b, _) = run_bin(env!("CARGO_BIN_EXE_rscr"), &args);
        assert_eq!(code_a, expected_code, "{args:?}: {doc_a}");
        assert_eq!(code_a, code_b, "exit code mismatch for {args:?}");
        assert_eq!(
            doc_a["error"]["kind"], doc_b["error"]["kind"],
            "kind mismatch for {args:?}"
        );
        assert_eq!(
            doc_a["error"]["retryable"], doc_b["error"]["retryable"],
            "retryable mismatch for {args:?}"
        );
        assert_eq!(
            doc_a["error"]["suggested_action"], doc_b["error"]["suggested_action"],
            "suggested_action mismatch for {args:?}"
        );
        assert_eq!(
            doc_a["error"]["suggested_command"], doc_b["error"]["suggested_command"],
            "suggested_command mismatch for {args:?}"
        );
    }
}

#[test]
fn help_and_help_json_document_exit_code_contract() {
    let bin = Path::new(env!("CARGO_BIN_EXE_rustscrapling"));

    let help = Command::new(bin).arg("--help").output().expect("--help");
    assert!(help.status.success());
    let help_text = String::from_utf8_lossy(&help.stdout);
    assert!(help_text.contains("Exit codes:"), "{help_text}");
    assert!(help_text.contains("2 invalid args"), "{help_text}");
    assert!(help_text.contains("3 transient/retryable"), "{help_text}");
    assert!(help_text.contains("4 blocked/WAF"), "{help_text}");
    assert!(help_text.contains("5 auth"), "{help_text}");
    assert!(help_text.contains("6 empty/render"), "{help_text}");

    let hj = Command::new(bin)
        .arg("--help-json")
        .output()
        .expect("--help-json");
    assert!(hj.status.success());
    let doc: Value = serde_json::from_slice(&hj.stdout).expect("valid help-json");
    let codes = doc["exit_codes"].as_array().expect("exit_codes array");
    assert_eq!(codes.len(), 7);
    for expected in 0..=6u64 {
        assert!(
            codes.iter().any(|c| c["code"] == expected),
            "missing exit code {expected} in {doc}"
        );
    }
    let kinds = doc["error_kinds"].as_array().expect("error_kinds array");
    for (kind, code, retryable) in [
        ("invalid_arguments", 2, false),
        ("stage_timeout", 3, true),
        ("timeout", 3, true),
        ("rate_limited", 3, true),
        ("source_refused", 4, false),
        ("blocked", 4, false),
        ("login_required", 5, false),
        ("auth_required", 5, false),
        ("empty", 6, false),
        ("needs_rendering", 6, false),
        ("render_failed", 6, true),
    ] {
        assert!(
            kinds.iter().any(|e| e["kind"] == kind
                && e["exit_code"] == code
                && e["retryable"] == retryable),
            "missing or mismatched catalog entry for {kind}: {kinds:?}"
        );
    }
}
