//! Deterministic regression tests for Issue #247:
//! - Multi-URL batch acquisition (`--stdin` / positional URLs, dedup, bounded concurrency, NDJSON)
//! - `--explain` dry-run execution plan JSON (strictly zero network I/O)
//! - Non-interactive fail-fast (`--no-input` / non-TTY `auth login`, preserving `--dry-run`)

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

use serde_json::Value;

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rustscrapling"))
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rustscrapling-batch-explain-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

fn spawn_counting_server(status_line: &'static str, body: String) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind localhost");
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            hits_bg.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let resp = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    (format!("http://{addr}"), hits)
}

fn closed_loopback_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    port
}

fn sample_article(title: &str) -> String {
    let body = format!(
        "{title} discusses deterministic local HTTP testing, NDJSON streaming output, and clean article extraction for automated research workflows. "
    )
    .repeat(5);
    format!(
        "<!doctype html><html><head><title>{title}</title></head><body><main><article><h1>{title}</h1><p>{body}</p></article></main></body></html>"
    )
}

#[test]
fn batch_stdin_streams_two_ndjson_lines_with_dedup_and_partial_failure() {
    let dir = scratch("stdin-partial");
    let daemon_state = dir.join("no-daemon.state");
    let auth_dir = dir.join("auth");
    let (ok_base, ok_hits) = spawn_counting_server("200 OK", sample_article("Batch Success"));
    let dead_port = closed_loopback_port();

    let stdin_payload = format!(
        "\n\
         # comment line should be ignored\n\
         {ok_base}/article\n\
         {ok_base}/article#section-1\n\
            # indented comment\n\
         {}#section-2\n\
         http://127.0.0.1:{dead_port}/unreachable\n\
         http://127.0.0.1:{dead_port}/unreachable#dup\n\
         \n",
        ok_base.replacen("http://", "HTTP://", 1) + "/article",
    );

    for (subcmd, tier_args) in [
        ("auto --tier http", &["auto", "--tier", "http"][..]),
        ("auto", &["auto"][..]),
    ] {
        ok_hits.store(0, Ordering::SeqCst);
        let mut child = Command::new(bin())
            .env("NO_PROXY", "127.0.0.1")
            .env("RUSTSCRAPLING_DAEMON_STATE", &daemon_state)
            .env("RUSTSCRAPLING_AUTH_DIR", &auth_dir)
            .env_remove("RUSTSCRAPLING_PUBLIC_ONLY")
            .args(tier_args)
            .args([
                "--stdin",
                "--direct",
                "--retries",
                "0",
                "--timeout",
                "5",
                "--concurrency",
                "2",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn batch command");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin_payload.as_bytes())
            .expect("write stdin");
        let output = child.wait_with_output().expect("wait batch command");

        assert_eq!(
            output.status.code(),
            Some(1),
            "{subcmd}: expected exit 1 for partial failure, stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );

        let stdout = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<&str> = stdout.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(
            lines.len(),
            2,
            "{subcmd}: expected exactly 2 deduplicated NDJSON lines, got:\n{stdout}"
        );

        let records: Vec<Value> = lines
            .iter()
            .map(|l| {
                serde_json::from_str(l).unwrap_or_else(|e| panic!("invalid JSON line: {e}: {l}"))
            })
            .collect();
        for rec in &records {
            assert_eq!(rec["schema_version"], 1);
            assert!(rec["url"].is_string());
        }

        let ok_rec = records
            .iter()
            .find(|r| r["ok"] == true)
            .unwrap_or_else(|| panic!("{subcmd}: missing ok=true record in {records:?}"));
        assert_eq!(ok_rec["url"], format!("{ok_base}/article"));
        assert_eq!(ok_rec["result"]["status"], 200);
        assert!(ok_rec["result"]["content"]["markdown"]
            .as_str()
            .unwrap_or("")
            .contains("Batch Success"));

        let err_rec = records
            .iter()
            .find(|r| r["ok"] == false)
            .unwrap_or_else(|| panic!("{subcmd}: missing ok=false record in {records:?}"));
        assert_eq!(
            err_rec["url"],
            format!("http://127.0.0.1:{dead_port}/unreachable")
        );
        assert!(err_rec["error"]["kind"]
            .as_str()
            .is_some_and(|s| !s.is_empty()));
        assert!(err_rec["error"]["message"].is_string());
        assert!(err_rec["error"]["hint"].is_string());

        assert_eq!(
            ok_hits.load(Ordering::SeqCst),
            1,
            "{subcmd}: duplicate URLs must be deduplicated before HTTP requests"
        );

        let stderr_json: Value = serde_json::from_slice(&output.stderr).unwrap_or_else(|e| {
            panic!(
                "{subcmd}: stderr must be typed JSON summary ({e}): {}",
                String::from_utf8_lossy(&output.stderr)
            )
        });
        assert_eq!(stderr_json["schema_version"], 1);
        assert_eq!(stderr_json["error"]["kind"], "partial_failure");
        assert_eq!(stderr_json["error"]["total"], 2);
        assert_eq!(stderr_json["error"]["succeeded"], 1);
        assert_eq!(stderr_json["error"]["failed"], 1);
        assert_eq!(stderr_json["error"]["deduplicated"], 3);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn batch_multi_positional_urls_and_out_file_succeed_with_exit_zero() {
    let dir = scratch("multi-ok");
    let daemon_state = dir.join("no-daemon.state");
    let out_file = dir.join("batch.ndjson");
    let (base1, hits1) = spawn_counting_server("200 OK", sample_article("Alpha Page"));
    let (base2, hits2) = spawn_counting_server("200 OK", sample_article("Beta Page"));

    let u1 = format!("{base1}/one");
    let u1_dup = format!("{base1}/one#anchor");
    let u2 = format!("{base2}/two");

    let out = Command::new(bin())
        .env("NO_PROXY", "127.0.0.1")
        .env("RUSTSCRAPLING_DAEMON_STATE", &daemon_state)
        .env_remove("RUSTSCRAPLING_PUBLIC_ONLY")
        .args([
            "auto",
            &u1,
            &u2,
            &u1_dup,
            "--direct",
            "--concurrency",
            "2",
            "--domain-delay-ms",
            "5",
            "--out",
            out_file.to_str().unwrap(),
        ])
        .output()
        .expect("run multi positional batch");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let receipt: Value = serde_json::from_slice(&out.stdout).expect("valid receipt JSON");
    assert_eq!(receipt["schema_version"], 1);
    assert_eq!(receipt["format"], "ndjson");
    assert_eq!(receipt["total"], 2);
    assert_eq!(receipt["succeeded"], 2);
    assert_eq!(receipt["failed"], 0);
    assert_eq!(receipt["deduplicated"], 1);

    let saved = std::fs::read_to_string(&out_file).expect("read saved ndjson");
    let lines: Vec<Value> = saved
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid saved NDJSON line"))
        .collect();
    assert_eq!(lines.len(), 2);
    assert!(lines.iter().all(|r| r["ok"] == true));
    assert_eq!(hits1.load(Ordering::SeqCst), 1);
    assert_eq!(hits2.load(Ordering::SeqCst), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn batch_all_failed_and_invalid_arguments_return_typed_errors() {
    let dir = scratch("all-fail");
    let daemon_state = dir.join("no-daemon.state");
    let (err_base, _) = spawn_counting_server(
        "500 Internal Server Error",
        "<html><body>boom</body></html>".into(),
    );

    let mut child = Command::new(bin())
        .env("NO_PROXY", "127.0.0.1")
        .env("RUSTSCRAPLING_DAEMON_STATE", &daemon_state)
        .env_remove("RUSTSCRAPLING_PUBLIC_ONLY")
        .args([
            "auto",
            "--tier",
            "http",
            "--stdin",
            "--direct",
            "--retries",
            "0",
            "--timeout",
            "5",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn all-fail batch");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{err_base}/500\nnot-a-valid-url\n").as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let lines: Vec<Value> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid NDJSON error line"))
        .collect();
    assert_eq!(lines.len(), 2);
    assert!(lines.iter().all(|r| r["ok"] == false));
    let stderr_json: Value = serde_json::from_slice(&output.stderr).expect("typed stderr summary");
    assert_eq!(stderr_json["error"]["kind"], "batch_failed");
    assert_eq!(stderr_json["error"]["succeeded"], 0);
    assert_eq!(stderr_json["error"]["failed"], 2);

    // Invalid concurrency bounds (0 and 17)
    for bad in ["0", "17"] {
        let mut c = Command::new(bin())
            .args(["auto", "--tier", "http", "--stdin", "--concurrency", bad])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin
            .take()
            .unwrap()
            .write_all(b"http://127.0.0.1:9/a\n")
            .unwrap();
        let o = c.wait_with_output().unwrap();
        assert!(!o.status.success());
        let ej: Value = serde_json::from_slice(&o.stderr).unwrap();
        assert_eq!(ej["error"]["kind"], "invalid_arguments");
    }

    // Empty / comment-only stdin
    let mut c = Command::new(bin())
        .args(["auto", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin
        .take()
        .unwrap()
        .write_all(b"\n# only comments\n   \n")
        .unwrap();
    let o = c.wait_with_output().unwrap();
    assert!(!o.status.success());
    let ej: Value = serde_json::from_slice(&o.stderr).unwrap();
    assert_eq!(ej["error"]["kind"], "invalid_arguments");

    // Missing URL without --stdin still fails with clap usage error (exit 2)
    let missing = Command::new(bin())
        .args(["auto", "--tier", "http"])
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(2));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn explain_never_touches_network_and_reports_plan_without_secrets() {
    let dir = scratch("explain");
    let daemon_state = dir.join("no-daemon.state");
    let auth_dir = dir.join("auth");

    // Listener whose connection counter MUST remain strictly 0.
    let (probe_base, probe_hits) = spawn_counting_server(
        "200 OK",
        "<html><body>should never connect</body></html>".into(),
    );
    let probe_url = format!("{probe_base}/check#frag");

    for (cmd, tier_args, expected_req, expected_eff, expected_stealth) in [
        ("auto", &["auto"][..], "auto", "http", false),
        (
            "get",
            &["auto", "--tier", "http"][..],
            "http",
            "http",
            false,
        ),
        (
            "fetch",
            &["auto", "--tier", "browser"][..],
            "browser",
            "browser",
            false,
        ),
        (
            "stealth",
            &["auto", "--tier", "stealth"][..],
            "browser",
            "browser",
            true,
        ),
    ] {
        let out = Command::new(bin())
            .env("RUSTSCRAPLING_DAEMON_STATE", &daemon_state)
            .env("RUSTSCRAPLING_AUTH_DIR", &auth_dir)
            .env_remove("RUSTSCRAPLING_PUBLIC_ONLY")
            .args(tier_args)
            .args([
                &probe_url,
                "--explain",
                "--direct",
                "--timeout",
                "12",
                "--retries",
                "1",
            ])
            .output()
            .expect("run --explain");
        assert!(
            out.status.success(),
            "{cmd} --explain failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let plan: Value = serde_json::from_slice(&out.stdout).expect("valid explain JSON");
        assert_eq!(plan["schema_version"], 1);
        assert_eq!(plan["mode"], "explain");
        assert_eq!(plan["dry_run"], true);
        assert_eq!(plan["network_performed"], false);
        assert_eq!(plan["command"], cmd);
        assert_eq!(plan["canonical_url"], format!("{probe_base}/check"));
        assert_eq!(plan["tier"]["requested"], expected_req);
        assert_eq!(plan["tier"]["effective"], expected_eff);
        assert_eq!(plan["tier"]["stealth"], expected_stealth);
        assert_eq!(plan["daemon"]["compatible"], false);
        assert_eq!(plan["proxy"]["direct"], true);
        assert_eq!(plan["proxy"]["mode"], "direct");
        assert_eq!(plan["robots"]["obey_robots"], true);
        assert_eq!(plan["timeout_s"], 12);
        assert_eq!(plan["retries"], 1);
        assert_eq!(plan["public_only"], false);
        assert_eq!(plan["auth"]["granted"], false);
    }

    // Grant docs.rs locally and verify playbook match + auth grant metadata + secret redaction.
    let add = Command::new(bin())
        .env("RUSTSCRAPLING_AUTH_DIR", &auth_dir)
        .args([
            "auth",
            "add",
            "docs.rs",
            "--via",
            "github",
            "--account",
            "private-email@example.test",
        ])
        .output()
        .expect("auth add docs.rs");
    assert!(add.status.success());

    let out = Command::new(bin())
        .env("RUSTSCRAPLING_DAEMON_STATE", &daemon_state)
        .env("RUSTSCRAPLING_AUTH_DIR", &auth_dir)
        .env("RUSTSCRAPLING_PUBLIC_ONLY", "1")
        .args([
            "auto",
            "https://docs.rs/serde/latest/serde/#top",
            "--explain",
            "--proxy",
            "http://proxyuser:topsecretpw@proxy.invalid:8080",
            "--limitbreak",
            "--profile",
            "speed",
        ])
        .output()
        .expect("run explain with playbook/auth/proxy/public_only");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout_str = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout_str.contains("topsecretpw"),
        "proxy password leaked!"
    );
    assert!(!stdout_str.contains("proxyuser"), "proxy username leaked!");
    assert!(!stdout_str.contains("cookie_value"), "cookie value leaked!");
    assert!(
        !stdout_str.contains("private-email@example.test"),
        "account email should not be exposed in explain output"
    );

    let plan: Value = serde_json::from_str(&stdout_str).expect("valid explain JSON");
    assert_eq!(plan["playbook"]["matched"], true);
    assert!(plan["playbook"]["id"]
        .as_str()
        .is_some_and(|s| !s.is_empty()));
    assert_eq!(plan["auth"]["granted"], true);
    assert_eq!(plan["auth"]["domain"], "docs.rs");
    assert_eq!(plan["auth"]["session"], "default");
    assert_eq!(plan["auth"]["provider"], "github");
    assert_eq!(plan["proxy"]["explicit_proxy"], true);
    assert!(plan["proxy"]["explicit_proxy_redacted"]
        .as_str()
        .unwrap_or("")
        .contains("redacted@proxy.invalid:8080"));
    assert_eq!(plan["public_only"], true);
    assert_eq!(plan["robots"]["obey_robots"], false);
    assert_eq!(plan["robots"]["policy"], "ignore");
    assert!(plan["warnings"].as_array().unwrap().iter().any(|w| w
        .as_str()
        .unwrap_or("")
        .contains("RUSTSCRAPLING_PUBLIC_ONLY")));

    // Batch `--stdin --explain` also produces NDJSON without any connection.
    let mut batch_child = Command::new(bin())
        .env("RUSTSCRAPLING_DAEMON_STATE", &daemon_state)
        .env("RUSTSCRAPLING_AUTH_DIR", &auth_dir)
        .args(["auto", "--stdin", "--explain"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn stdin explain");
    batch_child
        .stdin
        .take()
        .unwrap()
        .write_all(
            format!("{probe_url}\n{probe_base}/check#dup\nhttps://docs.rs/tokio\n").as_bytes(),
        )
        .unwrap();
    let batch_out = batch_child.wait_with_output().unwrap();
    assert!(batch_out.status.success());
    let batch_lines: Vec<Value> = String::from_utf8_lossy(&batch_out.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid explain NDJSON"))
        .collect();
    assert_eq!(batch_lines.len(), 2);
    assert!(batch_lines
        .iter()
        .all(|r| r["ok"] == true && r["result"]["network_performed"] == false));

    assert_eq!(
        probe_hits.load(Ordering::SeqCst),
        0,
        "--explain must perform strictly zero network connections"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn non_interactive_auth_login_fails_fast_without_spawning_browser_and_preserves_dry_run() {
    let dir = scratch("non-interactive");
    let auth_dir = dir.join("auth");
    let marker = dir.join("browser-was-spawned");

    // Fake Chrome script that would create `marker` and hang if spawned.
    let fake_chrome = dir.join("fake-chrome.sh");
    std::fs::write(
        &fake_chrome,
        format!("#!/bin/sh\ntouch '{}'\nsleep 30\n", marker.display()),
    )
    .expect("write fake chrome");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_chrome, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    // 1. Implicit non-TTY stdin (Stdio::null) without --no-input
    let t0 = Instant::now();
    let out_notty = Command::new(bin())
        .env("RUSTSCRAPLING_AUTH_DIR", &auth_dir)
        .args([
            "auth",
            "login",
            "google",
            "--executable-path",
            fake_chrome.to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .output()
        .expect("run non-tty auth login");
    assert!(
        t0.elapsed().as_secs() < 5,
        "auth login hung in non-TTY environment"
    );
    assert!(!out_notty.status.success());
    assert!(!marker.exists(), "browser must never spawn in non-TTY mode");
    let err_notty: Value =
        serde_json::from_slice(&out_notty.stderr).expect("typed JSON error on stderr");
    assert_eq!(err_notty["schema_version"], 1);
    assert_eq!(err_notty["error"]["kind"], "auth_required");
    assert_eq!(err_notty["error"]["reason"], "non_interactive");
    assert_eq!(err_notty["error"]["stdin_is_tty"], false);
    assert_eq!(err_notty["error"]["no_input"], false);
    assert!(err_notty["error"]["suggested_command"]
        .as_str()
        .unwrap_or("")
        .contains("auth login google"));

    // 2. Explicit --no-input (both before and after subcommand)
    for args in [
        vec!["--no-input", "auth", "login", "github", "--session", "work"],
        vec!["auth", "login", "github", "--session", "work", "--no-input"],
    ] {
        let out = Command::new(bin())
            .env("RUSTSCRAPLING_AUTH_DIR", &auth_dir)
            .args(&args)
            .stdin(Stdio::null())
            .output()
            .expect("run --no-input auth login");
        assert!(!out.status.success());
        let ej: Value = serde_json::from_slice(&out.stderr).expect("typed JSON error");
        assert_eq!(ej["error"]["kind"], "auth_required");
        assert_eq!(ej["error"]["no_input"], true);
        assert!(ej["error"]["suggested_command"]
            .as_str()
            .unwrap_or("")
            .contains("auth login github --session work"));
    }

    // 3. URL credentials / query tokens never leak into hint or suggested_command
    let secret_out = Command::new(bin())
        .env("RUSTSCRAPLING_AUTH_DIR", &auth_dir)
        .args([
            "auth",
            "login",
            "https://alice:verysecret@idp.example.test/sso?token=tok123",
            "--no-input",
        ])
        .stdin(Stdio::null())
        .output()
        .expect("run secret url auth login");
    assert!(!secret_out.status.success());
    let stderr_text = String::from_utf8_lossy(&secret_out.stderr);
    assert!(!stderr_text.contains("verysecret"));
    assert!(!stderr_text.contains("tok123"));

    // 4. `--dry-run` MUST still succeed in non-TTY / --no-input!
    let dry = Command::new(bin())
        .env("RUSTSCRAPLING_AUTH_DIR", &auth_dir)
        .args(["auth", "login", "google", "--dry-run", "--no-input"])
        .stdin(Stdio::null())
        .output()
        .expect("run auth login --dry-run --no-input");
    assert!(
        dry.status.success(),
        "auth login --dry-run must keep working non-interactively: {}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let dry_json: Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(dry_json["dry_run"], true);
    assert_eq!(dry_json["cdp_enabled"], false);
    assert!(!marker.exists());

    let _ = std::fs::remove_dir_all(&dir);
}
