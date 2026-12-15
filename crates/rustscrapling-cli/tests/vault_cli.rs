//! `rustscrapling vault`: secrets travel through standard input or files,
//! never through argv, and land encrypted in an owner-only file.
//! Issue #293 adds domain-scoped Read-Only Auth Vault profiles, zero-exposure
//! redaction, physical Read-Only method/domain guards, and session-expiry detection.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use serde_json::Value;

const SECRET: &str = "sk-live-cli-secret-4242";
const COOKIE_SECRET: &str = "session_tok=vault-cookie-987654";
const BEARER_SECRET: &str = "eyJhbGciOiJIUzI1NiJ9.vault-bearer-555555";
const HEADER_SECRET: &str = "hdr-api-key-secret-314159";

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rustscrapling-vault-cli-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn vault(args: &[&str], stdin: &str, passphrase: Option<&str>) -> Output {
    vault_with_env(args, stdin, passphrase, None)
}

fn vault_with_env(
    args: &[&str],
    stdin: &str,
    passphrase: Option<&str>,
    vault_path_env: Option<&str>,
) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rustscrapling"));
    cmd.args(["auth", "vault"])
        .args(args)
        .env_remove("RUSTSCRAPLING_VAULT_PASSPHRASE")
        .env_remove("RUSTSCRAPLING_VAULT_PATH")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(passphrase) = passphrase {
        cmd.env("RUSTSCRAPLING_VAULT_PASSPHRASE", passphrase);
    }
    if let Some(path) = vault_path_env {
        cmd.env("RUSTSCRAPLING_VAULT_PATH", path);
    }
    let mut child = cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn run_cli(args: &[&str], passphrase: Option<&str>, vault_path_env: Option<&str>) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rustscrapling"));
    cmd.args(args)
        .env_remove("RUSTSCRAPLING_VAULT_PASSPHRASE")
        .env_remove("RUSTSCRAPLING_VAULT_PATH")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(passphrase) = passphrase {
        cmd.env("RUSTSCRAPLING_VAULT_PASSPHRASE", passphrase);
    }
    if let Some(path) = vault_path_env {
        cmd.env("RUSTSCRAPLING_VAULT_PATH", path);
    }
    cmd.output().unwrap()
}

fn spawn_single_http_server<F>(handler: F) -> (String, Arc<AtomicUsize>, thread::JoinHandle<()>)
where
    F: Fn(&str) -> String + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);
    let handle = thread::spawn(move || {
        let _ = listener.set_nonblocking(false);
        if let Ok((mut stream, _)) = listener.accept() {
            hits_clone.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let resp = handler(&req);
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });
    (format!("http://127.0.0.1:{}", addr.port()), hits, handle)
}

#[test]
fn a_secret_from_stdin_is_stored_encrypted_and_listed_by_name_only() {
    let dir = scratch("stdin");
    let path = dir.join("vault.json");
    let path = path.to_str().unwrap();
    let set = vault(
        &[
            "set",
            "--vault",
            path,
            "--scope",
            "api.example",
            "--key-id",
            "token",
        ],
        &format!("{SECRET}\n"),
        Some("cli-passphrase"),
    );
    assert!(
        set.status.success(),
        "{}",
        String::from_utf8_lossy(&set.stderr)
    );
    assert!(!String::from_utf8_lossy(&set.stdout).contains(SECRET));
    assert!(!std::fs::read_to_string(path).unwrap().contains(SECRET));

    let list = vault(&["list", "--vault", path], "", None);
    assert!(list.status.success());
    let listed = String::from_utf8_lossy(&list.stdout);
    assert!(
        listed.contains("api.example") && listed.contains("token"),
        "{listed}"
    );
    assert!(!listed.contains(SECRET));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn secrets_on_the_command_line_are_not_accepted() {
    let dir = scratch("argv");
    let path = dir.join("vault.json");
    let path = path.to_str().unwrap();
    for flag in ["--value", "--passphrase"] {
        let out = vault(
            &[
                "set", "--vault", path, "--scope", "s", "--key-id", "k", flag, SECRET,
            ],
            "",
            Some("cli-passphrase"),
        );
        assert!(!out.status.success(), "{flag} was accepted");
    }
    let missing = vault(
        &["set", "--vault", path, "--scope", "s", "--key-id", "k"],
        SECRET,
        None,
    );
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("RUSTSCRAPLING_VAULT_PASSPHRASE"));
    assert!(!std::path::Path::new(path).exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn vault_add_status_list_remove_lifecycle_and_0600_permissions() {
    let dir = scratch("lifecycle");
    let path = dir.join("auth-vault.json");
    let path_str = path.to_str().unwrap();

    let add = vault_with_env(
        &[
            "add",
            "--profile",
            "docs-ro",
            "--domain",
            "docs.example.com",
            "--kind",
            "bearer",
        ],
        &format!("{BEARER_SECRET}\n"),
        Some("vault-pass-293"),
        Some(path_str),
    );
    assert!(
        add.status.success(),
        "vault add failed: {}",
        String::from_utf8_lossy(&add.stderr)
    );
    let add_out = String::from_utf8_lossy(&add.stdout);
    assert!(!add_out.contains(BEARER_SECRET));
    let add_json: Value = serde_json::from_str(&add_out).unwrap();
    assert_eq!(add_json["status"], "stored");
    assert_eq!(add_json["profile"], "docs-ro");
    assert_eq!(add_json["domain"], "docs.example.com");
    assert_eq!(add_json["read_only"], true);
    assert_eq!(add_json["owner_only"], true);

    let disk = std::fs::read_to_string(&path).unwrap();
    assert!(!disk.contains(BEARER_SECRET));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "vault file must be 0600, got {mode:04o}");
    }

    // Status without passphrase reports locked metadata only.
    let status_locked = vault_with_env(&["status"], "", None, Some(path_str));
    assert!(status_locked.status.success());
    let locked_out = String::from_utf8_lossy(&status_locked.stdout);
    assert!(!locked_out.contains(BEARER_SECRET));
    let locked_json: Value = serde_json::from_str(&locked_out).unwrap();
    assert_eq!(locked_json["exists"], true);
    assert_eq!(locked_json["owner_only"], true);
    assert_eq!(locked_json["read_only_default"], true);
    assert_eq!(locked_json["profile_count"], 1);
    assert_eq!(locked_json["profiles"][0]["status"], "locked");

    // Status with passphrase reports active status without exposing secret.
    let status_active = vault_with_env(
        &["status", "--profile", "docs-ro"],
        "",
        Some("vault-pass-293"),
        Some(path_str),
    );
    assert!(status_active.status.success());
    let active_out = String::from_utf8_lossy(&status_active.stdout);
    assert!(!active_out.contains(BEARER_SECRET));
    let active_json: Value = serde_json::from_str(&active_out).unwrap();
    assert_eq!(active_json["profiles"][0]["status"], "active");
    assert_eq!(active_json["profiles"][0]["kind"], "bearer");

    // Remove profile and verify it is gone.
    let rm = vault_with_env(
        &["remove", "--profile", "docs-ro"],
        "",
        None,
        Some(path_str),
    );
    assert!(rm.status.success());
    let rm_json: Value = serde_json::from_slice(&rm.stdout).unwrap();
    assert_eq!(rm_json["removed"], true);

    let list_after = vault_with_env(&["list"], "", None, Some(path_str));
    assert!(list_after.status.success());
    let list_json: Value = serde_json::from_slice(&list_after.stdout).unwrap();
    assert_eq!(list_json["profiles"].as_array().unwrap().len(), 0);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn vault_authenticated_get_injects_headers_and_redacts_echoed_secrets() {
    let dir = scratch("get-redact");
    let path = dir.join("auth-vault.json");
    let path_str = path.to_str().unwrap();

    let bundle = serde_json::json!({
        "cookie": COOKIE_SECRET,
        "bearer": BEARER_SECRET,
        "headers": [["X-Vault-Key", HEADER_SECRET]]
    })
    .to_string();
    let add = vault_with_env(
        &[
            "add",
            "--profile",
            "local-ro",
            "--domain",
            "127.0.0.1",
            "--kind",
            "bundle",
        ],
        &bundle,
        Some("pass-echo"),
        Some(path_str),
    );
    assert!(
        add.status.success(),
        "{}",
        String::from_utf8_lossy(&add.stderr)
    );

    let (base_url, hits, handle) = spawn_single_http_server(|req| {
        let lower = req.to_ascii_lowercase();
        let has_cookie = req.contains(COOKIE_SECRET) && lower.contains("cookie:");
        let has_bearer = req.contains(BEARER_SECRET) && lower.contains("authorization: bearer");
        let has_custom = req.contains(HEADER_SECRET) && lower.contains("x-vault-key:");
        if has_cookie && has_bearer && has_custom {
            let body = format!(
                "<html><head><title>Private Docs</title></head><body>\
                 <h1>Confidential Research</h1>\
                 <p>Authorized article body.</p>\
                 <p>Echo: {COOKIE_SECRET} | {BEARER_SECRET} | {HEADER_SECRET}</p>\
                 </body></html>"
            );
            format!(
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: text/html; charset=utf-8\r\n\
                 Set-Cookie: rotated_sid=super-secret-rotated-999\r\n\
                 X-Echo-Token: {BEARER_SECRET}\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            )
        } else {
            let body = "missing expected vault headers";
            format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        }
    });

    let target = format!("{base_url}/private");
    let out = run_cli(
        &[
            "auto",
            "--tier",
            "http",
            &target,
            "--vault-profile",
            "local-ro",
            "--direct",
        ],
        Some("pass-echo"),
        Some(path_str),
    );
    let _ = handle.join();

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}\nstdout: {stdout}");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Zero secret exposure across stdout and stderr, even when server echoed them.
    for secret in [
        COOKIE_SECRET,
        "vault-cookie-987654",
        BEARER_SECRET,
        HEADER_SECRET,
        "super-secret-rotated-999",
    ] {
        assert!(!stdout.contains(secret), "stdout leaked {secret}: {stdout}");
        assert!(!stderr.contains(secret), "stderr leaked {secret}: {stderr}");
    }

    let doc: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(doc["status"], 200);
    assert_eq!(doc["vault_auth"]["profile"], "local-ro");
    assert_eq!(doc["vault_auth"]["domain"], "127.0.0.1");
    assert_eq!(doc["vault_auth"]["read_only"], true);
    assert!(doc["content"]["text"]
        .as_str()
        .unwrap()
        .contains("Authorized article body."));
    assert!(doc["content"]["text"]
        .as_str()
        .unwrap()
        .contains("[REDACTED]"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn read_only_guard_blocks_mutating_methods_and_foreign_domains_physically() {
    let dir = scratch("readonly-guard");
    let path = dir.join("auth-vault.json");
    let path_str = path.to_str().unwrap();

    let add = vault_with_env(
        &[
            "add",
            "--profile",
            "local-ro",
            "--domain",
            "127.0.0.1",
            "--kind",
            "bearer",
        ],
        BEARER_SECRET,
        Some("pass-guard"),
        Some(path_str),
    );
    assert!(add.status.success());

    // Bind a local listener that should NEVER receive any connection from blocked calls.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let target = format!("http://127.0.0.1:{}/mutate", addr.port());

    for method in ["POST", "PUT", "DELETE"] {
        let out = run_cli(
            &[
                "auto",
                "--method",
                method,
                &target,
                "--vault-profile",
                "local-ro",
                "--direct",
            ],
            Some("pass-guard"),
            Some(path_str),
        );
        assert_eq!(
            out.status.code(),
            Some(4),
            "{method} must exit with code 4 (blocked_by_policy): {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("\"blocked_by_policy\""), "{stderr}");
        assert!(!stderr.contains(BEARER_SECRET), "{stderr}");
        assert!(
            listener.accept().is_err(),
            "{method} reached the network despite Read-Only guard"
        );
    }

    // Body on GET with --vault-profile is also blocked.
    let data_out = run_cli(
        &[
            "auto",
            "--tier",
            "http",
            &target,
            "--data",
            "{\"action\":\"delete\"}",
            "--vault-profile",
            "local-ro",
            "--direct",
        ],
        Some("pass-guard"),
        Some(path_str),
    );
    assert_eq!(data_out.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&data_out.stderr).contains("\"blocked_by_policy\""));

    // Cross-domain target is refused before sending credentials.
    let foreign = run_cli(
        &[
            "auto",
            "--tier",
            "http",
            "https://attacker.invalid/steal",
            "--vault-profile",
            "local-ro",
            "--direct",
        ],
        Some("pass-guard"),
        Some(path_str),
    );
    assert_eq!(foreign.status.code(), Some(4));
    let foreign_err = String::from_utf8_lossy(&foreign.stderr);
    assert!(
        foreign_err.contains("\"blocked_by_policy\""),
        "{foreign_err}"
    );
    assert!(foreign_err.contains("attacker.invalid"), "{foreign_err}");
    assert!(!foreign_err.contains(BEARER_SECRET), "{foreign_err}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn expired_session_and_401_trigger_auth_required_without_leaking_secrets() {
    let dir = scratch("expiry");
    let path = dir.join("auth-vault.json");
    let path_str = path.to_str().unwrap();

    // 1. Pre-expired profile is caught locally before hitting the network.
    let add_expired = vault_with_env(
        &[
            "add",
            "--profile",
            "expired-ro",
            "--domain",
            "127.0.0.1",
            "--kind",
            "bearer",
            "--expires-at",
            "1",
        ],
        BEARER_SECRET,
        Some("pass-exp"),
        Some(path_str),
    );
    assert!(add_expired.status.success());

    let out_expired = run_cli(
        &[
            "auto",
            "--tier",
            "http",
            "http://127.0.0.1:9/private",
            "--vault-profile",
            "expired-ro",
            "--direct",
        ],
        Some("pass-exp"),
        Some(path_str),
    );
    assert_eq!(out_expired.status.code(), Some(5));
    let exp_err = String::from_utf8_lossy(&out_expired.stderr);
    assert!(exp_err.contains("\"auth_required\""), "{exp_err}");
    assert!(exp_err.contains("expired"), "{exp_err}");
    assert!(!exp_err.contains(BEARER_SECRET), "{exp_err}");

    // 2. Upstream 401 with echoed secret returns auth_required (exit 5) with zero leakage.
    let add_live = vault_with_env(
        &[
            "add",
            "--profile",
            "live-ro",
            "--domain",
            "127.0.0.1",
            "--kind",
            "bearer",
        ],
        BEARER_SECRET,
        Some("pass-exp"),
        Some(path_str),
    );
    assert!(add_live.status.success());

    let (base_url, hits, handle) = spawn_single_http_server(|_req| {
        let body = format!("Unauthorized token: {BEARER_SECRET}");
        format!(
            "HTTP/1.1 401 Unauthorized\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    });
    let target = format!("{base_url}/private");
    let out_401 = run_cli(
        &[
            "auto",
            "--tier",
            "http",
            &target,
            "--vault-profile",
            "live-ro",
            "--direct",
        ],
        Some("pass-exp"),
        Some(path_str),
    );
    let _ = handle.join();

    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(out_401.status.code(), Some(5));
    let err_401 = String::from_utf8_lossy(&out_401.stderr);
    assert!(err_401.contains("\"auth_required\""), "{err_401}");
    assert!(!err_401.contains(BEARER_SECRET), "{err_401}");

    let _ = std::fs::remove_dir_all(&dir);
}
