//! Real Chrome for Testing CDP persistent-profile and authenticated HTTP/CLI E2E
//! test (Issue #122 M1/M2, D-063).
//!
//! Ignored by default so mocked CI runs stay browser-free. Run manually with:
//! ```console
//! RUSTSCRAPLING_CHROME_PATH=/path/to/chrome \
//!   cargo test -p rustscrapling-cli --test auth_cdp_chrome_e2e -- --ignored --nocapture
//! ```

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustscrapling_browser::{
    auth_chrome_launch_args, chrome_no_sandbox_from_env, BrowserClient, BrowserGetOptions,
    LaunchOptions,
};
use rustscrapling_fetch::auth::AuthStore;
use serde_json::Value;

const SECRET_COOKIE_VALUE: &str = "SECRET_CFT_998877";

fn cli_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rustscrapling"))
}

struct TempAuthDir(PathBuf);

impl TempAuthDir {
    fn create() -> Self {
        let base = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|h| PathBuf::from(h).join(".cache"))
            .unwrap_or_else(std::env::temp_dir);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = base.join(format!("rs-test-auth-{}-{stamp}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp auth root");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempAuthDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn read_http_request(stream: &mut TcpStream) -> (String, Vec<String>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut buf = [0u8; 8192];
    let mut raw = Vec::new();
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if raw.windows(4).any(|w| w == b"\r\n\r\n") || raw.len() >= 32 * 1024 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&raw);
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or_default().to_owned();
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .to_owned();
    let headers = lines
        .take_while(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    (path, headers)
}

fn send_http(stream: &mut TcpStream, status: &str, extra_headers: &[&str], body: &str) {
    let mut head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for hdr in extra_headers {
        head.push_str(hdr);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

fn spawn_granted_server(stop: Arc<AtomicBool>, saw_valid_cookie: Arc<AtomicBool>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
    listener.set_nonblocking(true).expect("set nonblocking");
    let addr = listener.local_addr().expect("local addr");
    thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let (path, headers) = read_http_request(&mut stream);
                    let cookie_header = headers
                        .iter()
                        .find(|h| h.to_ascii_lowercase().starts_with("cookie:"))
                        .cloned()
                        .unwrap_or_default();

                    if path == "/set-cookie" {
                        let set_cookie = format!(
                            "Set-Cookie: session={SECRET_COOKIE_VALUE}; Path=/; Max-Age=3600"
                        );
                        let body = "<!doctype html><html><body><h1>Signed In</h1><p>Persistent session cookie issued for localhost integration test verification.</p></body></html>";
                        send_http(&mut stream, "200 OK", &[&set_cookie], body);
                    } else if path == "/protected" {
                        if cookie_header.contains(&format!("session={SECRET_COOKIE_VALUE}")) {
                            saw_valid_cookie.store(true, Ordering::SeqCst);
                            let body = "<!doctype html><html><head><title>Members Dashboard</title></head><body><main><h1>AUTHENTICATED_MEMBER_AREA</h1><p>Welcome back to the protected research archive. This paragraph intentionally contains rich article prose so extraction and login-wall checks unambiguously recognize a valid authenticated document delivered over the fast HTTP tier without exposing any raw cookie token in the page output.</p></main></body></html>";
                            send_http(&mut stream, "200 OK", &[], body);
                        } else {
                            let body = "<!doctype html><html><body><form action=\"/login\"><input type=\"password\" name=\"pw\"></form></body></html>";
                            send_http(&mut stream, "401 Unauthorized", &[], body);
                        }
                    } else {
                        send_http(
                            &mut stream,
                            "200 OK",
                            &[],
                            "<!doctype html><html><body><p>OK</p></body></html>",
                        );
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    addr
}

fn spawn_ungranted_server(stop: Arc<AtomicBool>, saw_any_cookie: Arc<AtomicBool>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.2:0").expect("bind 127.0.0.2:0");
    listener.set_nonblocking(true).expect("set nonblocking");
    let addr = listener.local_addr().expect("local addr");
    thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let (_path, headers) = read_http_request(&mut stream);
                    let has_cookie = headers
                        .iter()
                        .any(|h| h.to_ascii_lowercase().starts_with("cookie:"));
                    if has_cookie {
                        saw_any_cookie.store(true, Ordering::SeqCst);
                    }
                    let body = "<!doctype html><html><head><title>Public Page</title></head><body><main><h1>PUBLIC_UNGRANTED_HOST</h1><p>This ungranted localhost address serves public research notes and must never receive cookies from another granted domain or trigger the dedicated auth browser profile.</p></main></body></html>";
                    send_http(&mut stream, "200 OK", &[], body);
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    addr
}

#[test]
#[ignore = "requires real Chrome for Testing binary via RUSTSCRAPLING_CHROME_PATH"]
fn real_cft_persistent_profile_cookies_http_injection_and_redaction() {
    let chrome_path = PathBuf::from(
        std::env::var("RUSTSCRAPLING_CHROME_PATH")
            .expect("RUSTSCRAPLING_CHROME_PATH must be set to a Chrome for Testing binary"),
    );
    assert!(
        chrome_path.is_file(),
        "Chrome binary not found: {}",
        chrome_path.display()
    );

    let temp_auth = TempAuthDir::create();
    let store = AuthStore::open(temp_auth.path());
    let profile_dir = store
        .ensure_profile_dir("default")
        .expect("ensure 0700 profile dir");

    let stop = Arc::new(AtomicBool::new(false));
    let saw_valid_cookie = Arc::new(AtomicBool::new(false));
    let saw_ungranted_cookie = Arc::new(AtomicBool::new(false));
    let granted_addr = spawn_granted_server(Arc::clone(&stop), Arc::clone(&saw_valid_cookie));
    let ungranted_addr =
        spawn_ungranted_server(Arc::clone(&stop), Arc::clone(&saw_ungranted_cookie));

    let no_sandbox = chrome_no_sandbox_from_env();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    // 1. Seed a real persistent cookie using headless Chrome for Testing with
    //    `user_data_dir: Some(profile_dir)` (`allow_plain_store: true` for headless CI).
    rt.block_on(async {
        let mut launch = LaunchOptions::new(&chrome_path);
        launch.headless = true;
        launch.user_data_dir = Some(profile_dir.clone());
        launch.allow_plain_store = true;
        launch.no_sandbox = no_sandbox;
        launch.extra_args = auth_chrome_launch_args(Some("basic"), true);

        let client = BrowserClient::launch(launch)
            .await
            .expect("launch Chrome for cookie seeding");
        let resp = client
            .get(
                &format!("http://{granted_addr}/set-cookie"),
                BrowserGetOptions {
                    navigation_timeout: Duration::from_secs(15),
                    capture_network: false,
                    capture_network_bodies: false,
                    ..BrowserGetOptions::default()
                },
            )
            .await
            .expect("navigate to /set-cookie");
        assert!(resp.body.contains("Signed In"));

        let live_cookies = client
            .get_cookies()
            .await
            .expect("Storage.getCookies after /set-cookie");
        let seeded = live_cookies
            .iter()
            .find(|c| c.name == "session")
            .expect("seeded session cookie present in live browser");
        assert_eq!(seeded.value, SECRET_COOKIE_VALUE);
        let debug_str = format!("{seeded:?}");
        assert!(
            !debug_str.contains(SECRET_COOKIE_VALUE),
            "CdpCookie Debug leaked secret: {debug_str}"
        );

        client
            .shutdown()
            .await
            .expect("graceful shutdown flushing cookies");
    });

    // Verify persistent profile directory survives shutdown & drop!
    assert!(
        profile_dir.is_dir(),
        "persistent profile dir was deleted on shutdown/drop: {}",
        profile_dir.display()
    );
    assert!(
        profile_dir.join("Default").is_dir(),
        "expected Chrome Default subdirectory inside persistent profile"
    );

    // 2. Re-launch Chrome on the same persistent profile and verify Storage.getCookies
    //    reads back the persisted cookie across runs, and Drop keeps the profile intact.
    rt.block_on(async {
        let mut launch = LaunchOptions::new(&chrome_path);
        launch.headless = true;
        launch.user_data_dir = Some(profile_dir.clone());
        launch.allow_plain_store = true;
        launch.no_sandbox = no_sandbox;
        launch.extra_args = auth_chrome_launch_args(Some("basic"), true);

        let client = BrowserClient::launch(launch)
            .await
            .expect("relaunch Chrome on persistent profile");
        let persisted = client
            .get_cookies()
            .await
            .expect("Storage.getCookies after relaunch");
        assert!(
            persisted
                .iter()
                .any(|c| c.name == "session" && c.value == SECRET_COOKIE_VALUE),
            "persisted session cookie missing after relaunch: {persisted:?}"
        );
        client.shutdown().await.expect("shutdown second launch");
    });
    assert!(
        profile_dir.is_dir(),
        "persistent profile dir must survive repeated launches"
    );

    // 3. Grant `127.0.0.1` via CLI `auth add 127.0.0.1`, then run `rustscrapling auto`
    //    against the protected endpoint and verify HTTP-tier cookie injection + zero leaks.
    let add_out = Command::new(cli_bin())
        .env("RUSTSCRAPLING_AUTH_DIR", temp_auth.path())
        .env_remove("RUSTSCRAPLING_PUBLIC_ONLY")
        .args(["auth", "add", "127.0.0.1"])
        .output()
        .expect("run rustscrapling auth add 127.0.0.1");
    assert!(
        add_out.status.success(),
        "auth add failed: {}",
        String::from_utf8_lossy(&add_out.stderr)
    );

    let protected_url = format!("http://{granted_addr}/protected");
    let fetch_out = Command::new(cli_bin())
        .env("RUSTSCRAPLING_AUTH_DIR", temp_auth.path())
        .env("RUSTSCRAPLING_CHROME_PATH", &chrome_path)
        .env("RUSTSCRAPLING_AUTH_ALLOW_PLAIN_STORE", "1")
        .env_remove("RUSTSCRAPLING_PUBLIC_ONLY")
        .args(["auto", &protected_url, "--direct", "--timeout", "30"])
        .output()
        .expect("run rustscrapling auto on protected endpoint");
    let stdout = String::from_utf8_lossy(&fetch_out.stdout);
    let stderr = String::from_utf8_lossy(&fetch_out.stderr);
    assert!(
        fetch_out.status.success(),
        "authenticated auto failed (status {:?})\nstdout: {stdout}\nstderr: {stderr}",
        fetch_out.status.code()
    );
    assert!(
        saw_valid_cookie.load(Ordering::SeqCst),
        "server did not receive the real session cookie over HTTP"
    );

    let doc: Value = serde_json::from_str(&stdout).expect("parse JSON response");
    assert_eq!(doc["status"], 200);
    assert_eq!(doc["tier"], "http");
    assert_eq!(doc["auth"]["session"], "default");
    assert_eq!(doc["auth"]["domain"], "127.0.0.1");
    assert!(
        doc["auth"]["cookies_sent"].as_u64().unwrap_or(0) >= 1,
        "expected cookies_sent >= 1, got: {}",
        doc["auth"]
    );
    assert!(
        stdout.contains("AUTHENTICATED_MEMBER_AREA"),
        "missing authenticated body text"
    );

    // Cookie value must NEVER leak into stdout, stderr, or grants.json!
    assert!(
        !stdout.contains(SECRET_COOKIE_VALUE),
        "secret cookie value leaked into stdout!"
    );
    assert!(
        !stderr.contains(SECRET_COOKIE_VALUE),
        "secret cookie value leaked into stderr!"
    );
    let grants_text = std::fs::read_to_string(store.grants_path()).expect("read grants.json");
    assert!(
        !grants_text.contains(SECRET_COOKIE_VALUE),
        "secret cookie value leaked into grants.json!"
    );
    assert!(
        profile_dir.is_dir(),
        "persistent profile dir must remain intact after CLI authenticated fetch"
    );

    // 4. Ungranted localhost address (`127.0.0.2`) must receive ZERO cookies!
    let ungranted_url = format!("http://{ungranted_addr}/check");
    let ungranted_out = Command::new(cli_bin())
        .env("RUSTSCRAPLING_AUTH_DIR", temp_auth.path())
        .env("RUSTSCRAPLING_CHROME_PATH", &chrome_path)
        .env("RUSTSCRAPLING_AUTH_ALLOW_PLAIN_STORE", "1")
        .env_remove("RUSTSCRAPLING_PUBLIC_ONLY")
        .args(["auto", &ungranted_url, "--direct", "--timeout", "15"])
        .output()
        .expect("run rustscrapling auto on ungranted endpoint");
    let u_stdout = String::from_utf8_lossy(&ungranted_out.stdout);
    let u_stderr = String::from_utf8_lossy(&ungranted_out.stderr);
    assert!(
        ungranted_out.status.success(),
        "ungranted auto failed\nstdout: {u_stdout}\nstderr: {u_stderr}"
    );
    assert!(
        !saw_ungranted_cookie.load(Ordering::SeqCst),
        "ungranted host 127.0.0.2 unexpectedly received a Cookie header!"
    );
    let u_doc: Value = serde_json::from_str(&u_stdout).expect("parse ungranted JSON");
    assert!(
        u_doc.get("auth").is_none(),
        "ungranted host response must not include auth metadata: {}",
        u_doc["auth"]
    );
    assert!(!u_stdout.contains(SECRET_COOKIE_VALUE));
    assert!(!u_stderr.contains(SECRET_COOKIE_VALUE));

    stop.store(true, Ordering::Relaxed);
    drop(temp_auth);
}
