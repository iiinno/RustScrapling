//! Upstream `init_script` as a CLI option: `--init-script PATH`.
//!
//! Upstream has no CLI flag for it (it is a `StealthySession` keyword), so the
//! option keeps the Python name. The path is validated while the run is being
//! set up, before any browser starts, and the script reaches every page the
//! browser tier opens as `Page.addScriptToEvaluateOnNewDocument`.

use serde_json::Value;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;

fn cli() -> &'static str {
    env!("CARGO_BIN_EXE_rustscrapling")
}

/// The typed envelope the CLI prints on stderr when a command fails.
fn envelope(stderr: &[u8]) -> Value {
    serde_json::from_slice(stderr).unwrap_or_else(|error| {
        panic!(
            "stderr is not the typed envelope ({error}): {}",
            String::from_utf8_lossy(stderr)
        )
    })
}

fn temp_script(name: &str, source: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "rs-cli-init-script-{}-{name}.js",
        std::process::id()
    ));
    std::fs::write(&path, source).unwrap();
    path
}

/// `PlaywrightConfig.__post_init__` refuses a path that does not exist.
#[test]
fn a_missing_init_script_is_an_argument_error() {
    let output = Command::new(cli())
        .args([
            "auto",
            "--tier",
            "browser",
            "http://127.0.0.1:9/",
            "--init-script",
            "/nonexistent/rustscrapling-init.js",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = envelope(&output.stderr);
    assert_eq!(error["error"]["kind"], "invalid_arguments", "{error}");
    let message = error["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("Init script path not found: /nonexistent/rustscrapling-init.js"),
        "{error}"
    );
}

/// Upstream also requires an absolute path, which this run checks before the
/// browser tier is started. Cargo starts the test in the package directory, so
/// its own manifest is an existing relative path.
#[test]
fn a_relative_init_script_is_refused_before_any_browser() {
    let output = Command::new(cli())
        .args([
            "auto",
            "--tier",
            "browser",
            "http://127.0.0.1:9/",
            "--init-script",
            "Cargo.toml",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = envelope(&output.stderr);
    assert_eq!(error["error"]["kind"], "invalid_arguments", "{error}");
    let message = error["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("Init script is not an absolute path: Cargo.toml"),
        "{error}"
    );
}

/// An HTTP-only command never opens a page, so the option is refused instead of
/// being accepted and dropped.
#[test]
fn an_http_only_command_refuses_the_script() {
    let path = temp_script("http-only", "window.__probe = 1;\n");
    let output = Command::new(cli())
        .args([
            "auto",
            "--tier",
            "http",
            "http://127.0.0.1:9/",
            "--init-script",
            path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    std::fs::remove_file(&path).ok();
    assert!(!output.status.success());
    let error = envelope(&output.stderr);
    assert_eq!(error["error"]["kind"], "invalid_arguments", "{error}");
    let message = error["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("--init-script needs a browser tier"),
        "{error}"
    );
}

/// A script that passes upstream's validation reaches the browser launch: the
/// run stops on the missing executable, not on the option.
#[test]
fn a_valid_init_script_reaches_the_browser_launch() {
    let path = temp_script("valid", "window.__probe = 1;\n");
    let output = Command::new(cli())
        .args([
            "auto",
            "--tier",
            "browser",
            "http://127.0.0.1:9/",
            "--init-script",
            path.to_str().unwrap(),
            "--chrome-path",
            "/nonexistent/rustscrapling-chrome",
        ])
        .output()
        .unwrap();
    std::fs::remove_file(&path).ok();
    assert!(!output.status.success());
    let error = envelope(&output.stderr);
    assert_eq!(error["error"]["kind"], "unavailable", "{error}");
    let message = error["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("Chrome executable not found"), "{error}");
}

/// The option is discoverable on the browser commands it applies to.
#[test]
fn the_help_lists_the_option() {
    let command = "auto";
    let output = Command::new(cli())
        .args([command, "--help"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{command}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("--init-script"), "{command}: {stdout}");
}

/// A page that writes the observed order into its own DOM, so the CLI's
/// extracted text carries the proof: the session's script ran first.
const PAGE: &str = "<!doctype html><html><body><main><h1 id=probe></h1><script>\
window.__order = (window.__order || '') + 'page;';\
document.getElementById('probe').textContent = window.__order;</script></main></body></html>";

fn serve() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buffer = [0u8; 4096];
            let read = stream.read(&mut buffer).unwrap_or(0);
            let request = String::from_utf8_lossy(&buffer[..read]);
            let body = if request.starts_with("GET /favicon") {
                ""
            } else {
                PAGE
            };
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    port
}

/// Real Chrome (opt-in): the script the CLI was given runs before the page's
/// own script, which is what upstream's `add_init_script` guarantees.
#[test]
#[ignore = "requires Chrome; set RUSTSCRAPLING_CHROME_FOR_TESTING"]
fn fetch_runs_the_init_script_before_the_page_scripts() {
    let chrome = std::env::var("RUSTSCRAPLING_CHROME_FOR_TESTING")
        .expect("set RUSTSCRAPLING_CHROME_FOR_TESTING");
    let script = temp_script(
        "order",
        "window.__order = (window.__order || '') + 'init;';\n",
    );
    let port = serve();
    let output = Command::new(cli())
        .args([
            "auto",
            "--tier",
            "browser",
            &format!("http://127.0.0.1:{port}/probe"),
            "--format",
            "json",
            // Keep this off the daemon path, which owns its own browser.
            "--retries",
            "1",
            "--chrome-path",
            &chrome,
            "--init-script",
            script.to_str().unwrap(),
        ])
        .env("NO_PROXY", "127.0.0.1")
        .output()
        .unwrap();
    std::fs::remove_file(&script).ok();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["status"], 200, "{receipt}");
    let text = receipt["content"]["text"].as_str().unwrap_or_default();
    assert!(text.contains("init;page;"), "{receipt}");
}

/// `extract fetch` is the upstream-compatible CLI entry (`scrapling extract
/// fetch`). Its `--init-script` is validated before the session's server starts,
/// so a bad path is an argument error even with no browser installed.
#[test]
fn extract_fetch_rejects_a_missing_init_script() {
    let output = Command::new(cli())
        .args([
            "extract",
            "fetch",
            "http://127.0.0.1:9/",
            "/tmp/rustscrapling-init-unused.txt",
            "--init-script",
            "/nonexistent/rustscrapling-init.js",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = envelope(&output.stderr);
    assert_eq!(error["error"]["kind"], "invalid_arguments", "{error}");
    let message = error["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("Init script path not found: /nonexistent/rustscrapling-init.js"),
        "{error}"
    );
}

/// Real Chrome (opt-in): `extract fetch` applies the script to the session's
/// page before the page's own scripts.
#[test]
#[ignore = "requires Chrome; set RUSTSCRAPLING_CHROME_FOR_TESTING"]
fn extract_fetch_runs_the_init_script_before_the_page_scripts() {
    let chrome = std::env::var("RUSTSCRAPLING_CHROME_FOR_TESTING")
        .expect("set RUSTSCRAPLING_CHROME_FOR_TESTING");
    let script = temp_script(
        "extract-order",
        "window.__order = (window.__order || '') + 'init;';\n",
    );
    let port = serve();
    let dir = std::env::temp_dir().join(format!("rs-extract-init-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("probe.txt");
    let output = Command::new(cli())
        .args([
            "extract",
            "fetch",
            &format!("http://127.0.0.1:{port}/probe"),
            out.to_str().unwrap(),
            "--executable-path",
            &chrome,
            "--init-script",
            script.to_str().unwrap(),
        ])
        .env("NO_PROXY", "127.0.0.1")
        .output()
        .unwrap();
    std::fs::remove_file(&script).ok();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = std::fs::read_to_string(&out).unwrap();
    std::fs::remove_dir_all(&dir).ok();
    assert!(text.contains("init;page;"), "{text}");
}
