//! `RUSTSCRAPLING_PUBLIC_ONLY` (issue #44, D-042): with the switch on, the CLI
//! refuses loopback and private destinations on the HTTP tier and on the
//! browser tier, and never hands a request to a daemon that runs without it.
//! Without the switch the same loopback page is fetched as before.
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Output};

use serde_json::Value;

fn page() -> String {
    let prose = "A loopback service that a public fetch must never reach. ".repeat(10);
    format!("<!doctype html><html><head><title>Internal</title></head><body><p>{prose}</p></body></html>")
}

fn serve() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut buffer = [0u8; 4096];
            let _ = stream.read(&mut buffer);
            let body = page();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    port
}

/// Run the CLI with a private daemon state path, so no running daemon is used.
fn run(args: &[&str], public_only: Option<&str>, extra: &[(&str, &str)]) -> Output {
    let state = std::env::temp_dir().join(format!(
        "rustscrapling-public-only-{}-{}.json",
        std::process::id(),
        args.join("-").len()
    ));
    let mut command = Command::new(env!("CARGO_BIN_EXE_rustscrapling"));
    command
        .args(args)
        .env("RUSTSCRAPLING_DAEMON_STATE_FILE", &state)
        .env_remove("RUSTSCRAPLING_PUBLIC_ONLY");
    if let Some(value) = public_only {
        command.env("RUSTSCRAPLING_PUBLIC_ONLY", value);
    }
    for (name, value) in extra {
        command.env(name, value);
    }
    command.output().expect("run the CLI")
}

fn error_of(output: &Output) -> Value {
    // An explicit `--obscura-path` prints a deprecation notice before the error.
    let stderr = String::from_utf8_lossy(&output.stderr);
    serde_json::from_str(stderr.lines().last().unwrap_or_default())
        .or_else(|_| serde_json::from_slice(&output.stdout))
        .unwrap_or_else(|_| {
            panic!(
                "no JSON error: stdout {} stderr {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        })
}

#[test]
fn the_http_tier_refuses_a_loopback_destination() {
    let url = format!("http://127.0.0.1:{}/", serve());
    let allowed = run(
        &["auto", "--tier", "http", &url, "--format", "json"],
        None,
        &[],
    );
    assert!(
        allowed.status.success(),
        "{}",
        String::from_utf8_lossy(&allowed.stderr)
    );

    let refused = run(
        &["auto", "--tier", "http", &url, "--format", "json"],
        Some("1"),
        &[],
    );
    assert!(!refused.status.success());
    let error = error_of(&refused);
    let message = error["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("internal") || message.contains("private") || message.contains("loopback"),
        "{error}"
    );
    assert!(
        !String::from_utf8_lossy(&refused.stdout).contains("loopback service"),
        "the page must not be returned"
    );
}

#[test]
fn an_explicit_off_value_keeps_the_old_behaviour() {
    let url = format!("http://127.0.0.1:{}/", serve());
    let output = run(
        &["auto", "--tier", "http", &url, "--format", "json"],
        Some("0"),
        &[],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The browser tier: Obscura is launched behind the D-027 guard, which refuses
/// the loopback page. Skipped where no Obscura is installed.
#[test]
fn the_browser_tier_refuses_a_loopback_destination() {
    let Some(obscura) = std::env::var_os("RUSTSCRAPLING_OBSCURA_PATH")
        .filter(|path| std::path::Path::new(path).is_file())
    else {
        eprintln!("Obscura not available; browser public-only test skipped");
        return;
    };
    let obscura = obscura.to_string_lossy().into_owned();
    let url = format!("http://127.0.0.1:{}/", serve());
    let allowed = run(
        &[
            "auto",
            "--tier",
            "browser",
            &url,
            "--format",
            "json",
            "--obscura-path",
            &obscura,
        ],
        None,
        &[],
    );
    assert!(
        allowed.status.success(),
        "{}",
        String::from_utf8_lossy(&allowed.stderr)
    );

    let refused = run(
        &[
            "auto",
            "--tier",
            "browser",
            &url,
            "--format",
            "json",
            "--obscura-path",
            &obscura,
        ],
        Some("1"),
        &[],
    );
    assert!(!refused.status.success());
    let error = error_of(&refused);
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("RUSTSCRAPLING_PUBLIC_ONLY"),
        "{error}"
    );
}

#[test]
fn an_attached_browser_is_refused() {
    let url = format!("http://127.0.0.1:{}/", serve());
    let output = run(
        &[
            "auto",
            "--tier",
            "browser",
            &url,
            "--format",
            "json",
            "--cdp-url",
            "ws://127.0.0.1:9/devtools/browser/x",
        ],
        Some("1"),
        &[],
    );
    assert!(!output.status.success());
    let error = error_of(&output);
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("attached browser"),
        "{error}"
    );
}

/// A daemon started without the switch would fetch the loopback page; a CLI
/// with the switch must not hand it the request. A daemon started with the
/// switch reports it in `status` and refuses the page itself.
#[test]
fn a_daemon_without_the_switch_is_never_used() {
    let url = format!("http://127.0.0.1:{}/", serve());
    let root = std::env::temp_dir().join(format!(
        "rustscrapling-public-only-daemon-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir(&root).unwrap();
    let state = root.join("private").join("daemon.json");
    let state_env = state.to_string_lossy().into_owned();
    let with_state = [("RUSTSCRAPLING_DAEMON_STATE_FILE", state_env.as_str())];
    let daemon = |args: &[&str], switch: Option<&str>| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rustscrapling"));
        command
            .arg("daemon")
            .args(args)
            .env("RUSTSCRAPLING_DAEMON_STATE_FILE", &state)
            .env_remove("RUSTSCRAPLING_PUBLIC_ONLY");
        if let Some(value) = switch {
            command.env("RUSTSCRAPLING_PUBLIC_ONLY", value);
        }
        command.output().expect("run the daemon command")
    };

    let started = daemon(&["start", "--direct"], None);
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    let open = run_with_state(&url, None, &with_state);
    assert!(
        open.status.success(),
        "{}",
        String::from_utf8_lossy(&open.stderr)
    );
    let guarded = run_with_state(&url, Some("1"), &with_state);
    assert!(
        !guarded.status.success(),
        "an unguarded daemon must not serve a public-only client: {}",
        String::from_utf8_lossy(&guarded.stdout)
    );
    let _ = daemon(&["stop"], None);

    let started = daemon(&["start", "--direct"], Some("1"));
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    let status: Value =
        serde_json::from_slice(&daemon(&["status"], Some("1")).stdout).expect("status JSON");
    assert_eq!(status["daemon"]["status"]["public_only"], true, "{status}");
    let refused = run_with_state(&url, Some("1"), &with_state);
    assert!(!refused.status.success());
    let _ = daemon(&["stop"], Some("1"));
    let _ = std::fs::remove_dir_all(&root);
}

fn run_with_state(url: &str, switch: Option<&str>, extra: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rustscrapling"));
    command
        .args(["auto", url, "--format", "json"])
        .env_remove("RUSTSCRAPLING_PUBLIC_ONLY");
    if let Some(value) = switch {
        command.env("RUSTSCRAPLING_PUBLIC_ONLY", value);
    }
    for (name, value) in extra {
        command.env(name, value);
    }
    command.output().expect("run the CLI")
}
