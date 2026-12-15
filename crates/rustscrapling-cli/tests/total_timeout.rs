//! `--timeout` bounds the whole command, browser tier included.
use serde_json::Value;
use std::io::Read;
use std::net::TcpListener;
use std::process::Command;
use std::time::{Duration, Instant};

/// Accepts connections and never answers, like a site that stalls behind a
/// challenge. Without the overall deadline the browser tier waits for its own
/// 30 s navigation clock instead of the requested budget.
#[test]
fn a_stalled_browser_fetch_stops_at_the_requested_timeout() {
    let Some(obscura) = std::env::var_os("RUSTSCRAPLING_OBSCURA_PATH") else {
        eprintln!("skipped: RUSTSCRAPLING_OBSCURA_PATH is not set");
        return;
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
            let _ = stream.read(&mut [0u8; 1024]);
            held.push(stream);
        }
    });
    let started = Instant::now();
    let output = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
        .args([
            "auto",
            "--tier",
            "browser",
            &format!("http://{address}/stall"),
            "--direct",
            "--timeout",
            "3",
        ])
        .env("RUSTSCRAPLING_OBSCURA_PATH", obscura)
        .output()
        .unwrap();
    let elapsed = started.elapsed();
    assert!(!output.status.success(), "a stalled page is not a success");
    let error: Value = serde_json::from_slice(&output.stderr).expect("typed JSON error");
    assert_eq!(error["error"]["kind"], "stage_timeout", "{error}");
    // Browser start-up and shutdown sit on either side of the budget.
    assert!(
        elapsed < Duration::from_secs(12),
        "took {elapsed:?} for --timeout 3"
    );
}
