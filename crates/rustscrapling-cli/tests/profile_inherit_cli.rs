//! Integration tests for selective real browser profile inheritance (#311):
//! `rscr vault inherit import | list | remove`.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use serde_json::Value;

const NORMAL_COOKIE_VAL: &str = "pref-secret-normal-448822";
const SUBDOMAIN_COOKIE_VAL: &str = "docs-secret-sub-771199";
const FOREIGN_COOKIE_VAL: &str = "foreign-secret-skip-331155";
const STRIPE_COOKIE_VAL: &str = "stripe-secret-pay-990011";
const ID_TOKEN_VAL: &str = "eyJhbGciOiJSUzI1NiJ9.sensitive-id-token-662244";
const REFRESH_TOKEN_VAL: &str = "rt-live-sensitive-refresh-884466";

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rustscrapling-profile-inherit-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_inherit(args: &[&str], stdin: Option<&str>, passphrase: Option<&str>) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rustscrapling"));
    cmd.args(["auth", "vault", "inherit"])
        .args(args)
        .env_remove("RUSTSCRAPLING_VAULT_PASSPHRASE")
        .env_remove("RUSTSCRAPLING_VAULT_PATH")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(pass) = passphrase {
        cmd.env("RUSTSCRAPLING_VAULT_PASSPHRASE", pass);
    }
    if let Some(input) = stdin {
        cmd.stdin(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    } else {
        cmd.stdin(Stdio::null());
        cmd.output().unwrap()
    }
}

fn sample_profile_json() -> String {
    serde_json::json!({
        "browser": "Chrome",
        "cookies": [
            {
                "domain": ".example.com",
                "name": "theme",
                "value": NORMAL_COOKIE_VAL,
                "path": "/",
                "secure": true,
                "httpOnly": false,
                "expirationDate": 1900000000
            },
            {
                "domain": "docs.example.com",
                "name": "sidebar_state",
                "value": SUBDOMAIN_COOKIE_VAL,
                "path": "/docs",
                "secure": true,
                "httpOnly": true
            },
            {
                "domain": "other-site.org",
                "name": "visitor_id",
                "value": FOREIGN_COOKIE_VAL,
                "path": "/"
            },
            {
                "domain": "checkout.stripe.com",
                "name": "cid",
                "value": STRIPE_COOKIE_VAL,
                "path": "/"
            },
            {
                "domain": "docs.example.com",
                "name": "id_token",
                "value": ID_TOKEN_VAL,
                "path": "/"
            },
            {
                "domain": "example.com",
                "name": "refresh_token",
                "value": REFRESH_TOKEN_VAL,
                "path": "/"
            }
        ]
    })
    .to_string()
}

fn assert_no_secret_leakage(text: &str) {
    for secret in [
        NORMAL_COOKIE_VAL,
        SUBDOMAIN_COOKIE_VAL,
        FOREIGN_COOKIE_VAL,
        STRIPE_COOKIE_VAL,
        ID_TOKEN_VAL,
        REFRESH_TOKEN_VAL,
    ] {
        assert!(
            !text.contains(secret),
            "plaintext secret `{secret}` leaked in output/file: {text}"
        );
    }
}

#[test]
fn default_deny_without_allow_domain_imports_nothing() {
    let dir = scratch("default-deny");
    let export_path = dir.join("chrome_profile.json");
    let vault_path = dir.join("vault.json");
    std::fs::write(&export_path, sample_profile_json()).unwrap();

    let out = run_inherit(
        &[
            "import",
            "--profile",
            "real-chrome",
            "--from",
            export_path.to_str().unwrap(),
            "--vault",
            vault_path.to_str().unwrap(),
        ],
        None,
        Some("inherit-pass-1"),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}\nstdout: {stdout}");
    assert_no_secret_leakage(&stdout);
    assert_no_secret_leakage(&stderr);

    let doc: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(doc["status"], "default_deny");
    assert_eq!(doc["imported_count"], 0);
    assert_eq!(doc["skipped_domain_count"], 6);
    assert_eq!(doc["items"].as_array().unwrap().len(), 0);
    assert!(
        !vault_path.exists(),
        "default-deny must not create or mutate the vault file"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn domain_allowlist_and_sensitive_exclusion_with_explicit_override() {
    let dir = scratch("allowlist-sensitive");
    let export_path = dir.join("chrome_profile.json");
    let vault_path = dir.join("vault.json");
    std::fs::write(&export_path, sample_profile_json()).unwrap();

    // 1. Default sensitive exclusion: allow example.com and checkout.stripe.com,
    //    but without --include-sensitive, stripe domain + id_token + refresh_token are excluded.
    let out = run_inherit(
        &[
            "import",
            "--profile",
            "research-real",
            "--from",
            export_path.to_str().unwrap(),
            "--allow-domain",
            "example.com,checkout.stripe.com",
            "--persona",
            "chrome_mac_ja",
            "--vault",
            vault_path.to_str().unwrap(),
        ],
        None,
        Some("inherit-pass-2"),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}\nstdout: {stdout}");
    assert_no_secret_leakage(&stdout);
    assert_no_secret_leakage(&stderr);

    let doc: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(doc["status"], "imported");
    assert_eq!(doc["imported_count"], 2);
    assert_eq!(doc["skipped_domain_count"], 1);
    assert_eq!(doc["skipped_sensitive_count"], 3);
    assert_eq!(doc["persona"], "chrome_mac_ja");
    assert_eq!(doc["source_browser"], "chrome");
    assert_eq!(doc["owner_only"], true);

    let disk = std::fs::read_to_string(&vault_path).unwrap();
    assert_no_secret_leakage(&disk);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&vault_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "vault file must be 0600, got {mode:04o}");
    }

    // 2. Explicit --include-sensitive imports the sensitive domain & token cookies too.
    let out_inc = run_inherit(
        &[
            "import",
            "--profile",
            "research-sensitive",
            "--from",
            export_path.to_str().unwrap(),
            "--allow-domain",
            "example.com",
            "--allow-domain",
            "checkout.stripe.com",
            "--include-sensitive",
            "--vault",
            vault_path.to_str().unwrap(),
        ],
        None,
        Some("inherit-pass-2"),
    );
    let inc_stdout = String::from_utf8_lossy(&out_inc.stdout);
    let inc_stderr = String::from_utf8_lossy(&out_inc.stderr);
    assert!(
        out_inc.status.success(),
        "stderr: {inc_stderr}\nstdout: {inc_stdout}"
    );
    assert_no_secret_leakage(&inc_stdout);
    assert_no_secret_leakage(&inc_stderr);

    let inc_doc: Value = serde_json::from_str(&inc_stdout).unwrap();
    assert_eq!(inc_doc["status"], "imported");
    assert_eq!(inc_doc["imported_count"], 5);
    assert_eq!(inc_doc["skipped_domain_count"], 1);
    assert_eq!(inc_doc["skipped_sensitive_count"], 0);

    let disk_after = std::fs::read_to_string(&vault_path).unwrap();
    assert_no_secret_leakage(&disk_after);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn netscape_stdin_import_persona_list_and_individual_remove() {
    let dir = scratch("netscape-list-remove");
    let vault_path = dir.join("vault.json");
    let netscape = format!(
        "# Netscape HTTP Cookie File\n\
         .docs.example.com\tTRUE\t/\tTRUE\t1900000000\ttheme\t{NORMAL_COOKIE_VAL}\n\
         #HttpOnly_docs.example.com\tTRUE\t/\tTRUE\t0\tsidebar\t{SUBDOMAIN_COOKIE_VAL}\n\
         .news.example.org\tTRUE\t/\tFALSE\t0\tlang\t{FOREIGN_COOKIE_VAL}\n"
    );

    // Import from stdin with Persona binding.
    let imp = run_inherit(
        &[
            "import",
            "--profile",
            "browser-real",
            "--allow-domain",
            "docs.example.com,news.example.org",
            "--persona",
            "firefox_linux_en",
            "--vault",
            vault_path.to_str().unwrap(),
        ],
        Some(&netscape),
        Some("inherit-pass-3"),
    );
    let imp_stdout = String::from_utf8_lossy(&imp.stdout);
    let imp_stderr = String::from_utf8_lossy(&imp.stderr);
    assert!(
        imp.status.success(),
        "stderr: {imp_stderr}\nstdout: {imp_stdout}"
    );
    assert_no_secret_leakage(&imp_stdout);
    assert_no_secret_leakage(&imp_stderr);

    // List inventory without passphrase — shows domains, cookie names, persona, timestamps, zero values.
    let list = run_inherit(
        &[
            "list",
            "--profile",
            "browser-real",
            "--vault",
            vault_path.to_str().unwrap(),
        ],
        None,
        None,
    );
    let list_stdout = String::from_utf8_lossy(&list.stdout);
    assert!(
        list.status.success(),
        "{}",
        String::from_utf8_lossy(&list.stderr)
    );
    assert_no_secret_leakage(&list_stdout);

    let list_doc: Value = serde_json::from_str(&list_stdout).unwrap();
    assert_eq!(list_doc["count"], 3);
    let items = list_doc["items"].as_array().unwrap();
    for item in items {
        assert_eq!(item["profile"], "browser-real");
        assert_eq!(item["persona"], "firefox_linux_en");
        assert_eq!(item["source_browser"], "netscape");
        assert!(item["imported_at_unix"].as_u64().unwrap() > 0);
        assert!(item.get("value").is_none());
    }

    // Individual deletion by --cookie.
    let rm_cookie = run_inherit(
        &[
            "remove",
            "--profile",
            "browser-real",
            "--cookie",
            "theme",
            "--vault",
            vault_path.to_str().unwrap(),
        ],
        None,
        None,
    );
    assert!(rm_cookie.status.success());
    let rm_cookie_doc: Value = serde_json::from_slice(&rm_cookie.stdout).unwrap();
    assert_eq!(rm_cookie_doc["removed"], true);
    assert_eq!(rm_cookie_doc["removed_count"], 1);

    // Individual deletion by --domain.
    let rm_domain = run_inherit(
        &[
            "remove",
            "--profile",
            "browser-real",
            "--domain",
            "news.example.org",
            "--vault",
            vault_path.to_str().unwrap(),
        ],
        None,
        None,
    );
    assert!(rm_domain.status.success());
    let rm_domain_doc: Value = serde_json::from_slice(&rm_domain.stdout).unwrap();
    assert_eq!(rm_domain_doc["removed"], true);
    assert_eq!(rm_domain_doc["removed_count"], 1);

    // Only `sidebar` on `docs.example.com` remains.
    let list_after = run_inherit(
        &[
            "list",
            "--profile",
            "browser-real",
            "--vault",
            vault_path.to_str().unwrap(),
        ],
        None,
        None,
    );
    assert!(list_after.status.success());
    let after_doc: Value = serde_json::from_slice(&list_after.stdout).unwrap();
    assert_eq!(after_doc["count"], 1);
    assert_eq!(after_doc["items"][0]["domain"], "docs.example.com");
    assert_eq!(after_doc["items"][0]["cookie_name"], "sidebar");
    assert_eq!(after_doc["items"][0]["persona"], "firefox_linux_en");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rejects_unknown_persona_binding() {
    let dir = scratch("bad-persona");
    let export_path = dir.join("cookies.json");
    let vault_path = dir.join("vault.json");
    std::fs::write(&export_path, sample_profile_json()).unwrap();

    let out = run_inherit(
        &[
            "import",
            "--profile",
            "bad-persona-prof",
            "--from",
            export_path.to_str().unwrap(),
            "--allow-domain",
            "example.com",
            "--persona",
            "nonexistent_persona_xyz",
            "--vault",
            vault_path.to_str().unwrap(),
        ],
        None,
        Some("inherit-pass-4"),
    );
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("nonexistent_persona_xyz"), "{stderr}");
    assert!(!vault_path.exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn inherited_profile_works_with_vault_profile_redacts_secrets_and_propagates_persona() {
    use std::io::Read as _;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let dir = scratch("e2e-fetch");
    let export_path = dir.join("local_profile.json");
    let vault_path = dir.join("vault.json");
    let local_cookie = "local-inherited-secret-559911";

    let export_json = serde_json::json!({
        "browser": "Chrome",
        "cookies": [
            {
                "domain": "127.0.0.1",
                "name": "session_pref",
                "value": local_cookie,
                "path": "/",
                "secure": false,
                "httpOnly": true,
                "expirationDate": 2500000000u64
            },
            {
                "domain": "127.0.0.1",
                "name": "secure_only",
                "value": "https-only-secret-223344",
                "path": "/",
                "secure": true,
                "httpOnly": false
            }
        ]
    });
    std::fs::write(&export_path, export_json.to_string()).unwrap();

    // 1. Import for 127.0.0.1 bound to chrome_mac_ja persona.
    let imp = run_inherit(
        &[
            "import",
            "--profile",
            "local-real",
            "--from",
            export_path.to_str().unwrap(),
            "--allow-domain",
            "127.0.0.1",
            "--persona",
            "chrome_mac_ja",
            "--vault",
            vault_path.to_str().unwrap(),
        ],
        None,
        Some("inherit-e2e-pass"),
    );
    assert!(
        imp.status.success(),
        "import failed: {}",
        String::from_utf8_lossy(&imp.stderr)
    );

    // 2. Start a local HTTP server that records the Cookie header and echoes it in the body.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let seen_req = Arc::new(Mutex::new(String::new()));
    let seen_req_bg = Arc::clone(&seen_req);
    let handle = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req_text = String::from_utf8_lossy(&buf[..n]).to_string();
            *seen_req_bg.lock().unwrap() = req_text.clone();
            let body = format!("<html><body><p>Echo: {req_text}</p></body></html>");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    // 3. Fetch with --vault-profile local-real (opt-in) and verify zero plaintext leakage.
    let url = format!("http://{addr}/");
    let fetch_out = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
        .args([
            "auto",
            "--tier",
            "http",
            &url,
            "--vault-profile",
            "local-real",
            "--vault",
            vault_path.to_str().unwrap(),
            "--json",
        ])
        .env("RUSTSCRAPLING_VAULT_PASSPHRASE", "inherit-e2e-pass")
        .env_remove("RUSTSCRAPLING_VAULT_PATH")
        .output()
        .unwrap();
    let _ = handle.join();

    let stdout = String::from_utf8_lossy(&fetch_out.stdout);
    let stderr = String::from_utf8_lossy(&fetch_out.stderr);
    assert!(
        fetch_out.status.success(),
        "fetch failed:\nstderr: {stderr}\nstdout: {stdout}"
    );

    // Server MUST have received the non-secure inherited cookie, NOT the secure-only cookie over HTTP.
    let captured = seen_req.lock().unwrap().clone();
    assert!(
        captured.contains(&format!("session_pref={local_cookie}")),
        "expected inherited cookie in upstream request, got:\n{captured}"
    );
    assert!(
        !captured.contains("https-only-secret-223344"),
        "secure cookie must not be sent over plain HTTP:\n{captured}"
    );

    // Output JSON and stderr MUST NEVER contain the plaintext cookie value (even though echoed!).
    assert!(
        !stdout.contains(local_cookie),
        "plaintext inherited cookie leaked in stdout: {stdout}"
    );
    assert!(
        !stderr.contains(local_cookie),
        "plaintext inherited cookie leaked in stderr: {stderr}"
    );

    let doc: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(doc["vault_auth"]["profile"], "local-real");
    assert_eq!(doc["vault_auth"]["inherited"], true);
    assert_eq!(doc["vault_auth"]["persona"], "chrome_mac_ja");
    assert_eq!(doc["vault_auth"]["read_only"], true);
    assert_eq!(doc["persona"]["id"], "chrome_mac_ja");

    // 4. Cross-domain request using the inherited profile MUST be blocked by policy.
    let cross_out = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
        .args([
            "auto",
            "--tier",
            "http",
            "https://unrelated.example.com/",
            "--vault-profile",
            "local-real",
            "--vault",
            vault_path.to_str().unwrap(),
            "--json",
        ])
        .env("RUSTSCRAPLING_VAULT_PASSPHRASE", "inherit-e2e-pass")
        .env_remove("RUSTSCRAPLING_VAULT_PATH")
        .output()
        .unwrap();
    assert!(!cross_out.status.success());
    let cross_combined = format!(
        "{}{}",
        String::from_utf8_lossy(&cross_out.stdout),
        String::from_utf8_lossy(&cross_out.stderr)
    );
    assert!(
        cross_combined.contains("blocked_by_policy"),
        "expected blocked_by_policy for cross-domain request, got: {cross_combined}"
    );
    assert!(!cross_combined.contains(local_cookie));

    // 5. Mutating HTTP method (POST) using the inherited profile MUST be blocked by Read-Only guard.
    let post_out = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
        .args([
            "auto",
            "--method",
            "POST",
            &url,
            "--vault-profile",
            "local-real",
            "--vault",
            vault_path.to_str().unwrap(),
            "--json",
        ])
        .env("RUSTSCRAPLING_VAULT_PASSPHRASE", "inherit-e2e-pass")
        .env_remove("RUSTSCRAPLING_VAULT_PATH")
        .output()
        .unwrap();
    assert!(!post_out.status.success());
    let post_combined = format!(
        "{}{}",
        String::from_utf8_lossy(&post_out.stdout),
        String::from_utf8_lossy(&post_out.stderr)
    );
    assert!(
        post_combined.contains("blocked_by_policy"),
        "expected blocked_by_policy for POST request, got: {post_combined}"
    );
    assert!(!post_combined.contains(local_cookie));

    let _ = std::fs::remove_dir_all(&dir);
}
