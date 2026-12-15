//! Deterministic local-mock-server integration tests for Issue #302:
//! - Per-host AIMD backoff on HTTP 429 / 503 with `Retry-After` (delta-seconds & HTTP-date)
//!   and recovery across consecutive healthy responses in `--stdin` batch mode.
//! - Resumable batch `--checkpoint <PATH>` with atomic persistence and zero-duplicate resume
//!   after partial failure or mid-run process termination.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rustscrapling"))
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rustscrapling-aimd-checkpoint-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

fn sample_article(title: &str) -> String {
    let body = format!(
        "{title} provides deterministic local HTTP content for testing AIMD politeness, Retry-After backoff, and resumable batch checkpoints. "
    )
    .repeat(4);
    format!(
        "<!doctype html><html><head><title>{title}</title></head><body><main><article><h1>{title}</h1><p>{body}</p></article></main></body></html>"
    )
}

fn parse_request_path(buf: &[u8]) -> String {
    let text = String::from_utf8_lossy(buf);
    text.lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/")
        .to_owned()
}

fn format_imf_fixdate(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs();
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;

    // Howard Hinnant's civil-from-days algorithm
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    let month_name = match m {
        1 => "Jan",
        2 => "Feb",
        3 => "Mar",
        4 => "Apr",
        5 => "May",
        6 => "Jun",
        7 => "Jul",
        8 => "Aug",
        9 => "Sep",
        10 => "Oct",
        11 => "Nov",
        _ => "Dec",
    };
    let weekday = match (days + 4).rem_euclid(7) {
        0 => "Sun",
        1 => "Mon",
        2 => "Tue",
        3 => "Wed",
        4 => "Thu",
        5 => "Fri",
        _ => "Sat",
    };
    format!("{weekday}, {d:02} {month_name} {year:04} {hour:02}:{min:02}:{sec:02} GMT")
}

#[test]
fn batch_aimd_respects_429_retry_after_and_recovers_on_consecutive_successes() {
    let dir = scratch("aimd-429");
    let daemon_state = dir.join("no-daemon.state");
    let auth_dir = dir.join("auth");

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let addr = listener.local_addr().unwrap();
    let total_hits = Arc::new(AtomicUsize::new(0));
    let p1_hits = Arc::new(AtomicUsize::new(0));
    let total_hits_bg = Arc::clone(&total_hits);
    let p1_hits_bg = Arc::clone(&p1_hits);

    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).unwrap_or(0);
            let path = parse_request_path(&buf[..n]);
            total_hits_bg.fetch_add(1, Ordering::SeqCst);

            let resp = if path == "/p1" && p1_hits_bg.fetch_add(1, Ordering::SeqCst) == 0 {
                let body = "rate limited";
                format!(
                    "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            } else {
                let body = sample_article(&format!("Page {path}"));
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            };
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let base = format!("http://{addr}");
    let stdin_payload = format!("{base}/p1\n{base}/p2\n{base}/p3\n{base}/p4\n");

    let started = Instant::now();
    let mut child = Command::new(bin())
        .env("NO_PROXY", "127.0.0.1")
        .env("RUSTSCRAPLING_DAEMON_STATE", &daemon_state)
        .env("RUSTSCRAPLING_AUTH_DIR", &auth_dir)
        .env_remove("RUSTSCRAPLING_PUBLIC_ONLY")
        .args([
            "auto",
            "--tier",
            "http",
            "--stdin",
            "--direct",
            "--timeout",
            "10",
            "--concurrency",
            "1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn batch get");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin_payload.as_bytes())
        .expect("write stdin");
    let output = child.wait_with_output().expect("wait batch get");
    let elapsed = started.elapsed();

    assert!(
        output.status.success(),
        "batch get should succeed after 429 Retry-After backoff; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        elapsed >= Duration::from_millis(900),
        "expected Retry-After: 1 wait (>=900ms), elapsed={elapsed:?}"
    );
    assert_eq!(
        total_hits.load(Ordering::SeqCst),
        5,
        "expected 1 rate-limited attempt + 4 successful fetches"
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid NDJSON line"))
        .collect();
    assert_eq!(lines.len(), 4);
    assert!(lines.iter().all(|v| v["ok"] == true));
    let p1 = lines
        .iter()
        .find(|v| v["url"].as_str().is_some_and(|u| u.ends_with("/p1")))
        .expect("p1 record");
    assert!(
        p1["result"]["rate_limit_waits"].as_u64().unwrap_or(0) >= 1,
        "p1 should report rate_limit_waits >= 1: {p1}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn batch_aimd_honors_503_http_date_retry_after() {
    let dir = scratch("aimd-503-date");
    let daemon_state = dir.join("no-daemon.state");
    let auth_dir = dir.join("auth");

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);

    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let attempt = hits_bg.fetch_add(1, Ordering::SeqCst);

            let resp = if attempt == 0 {
                let target_date = format_imf_fixdate(SystemTime::now() + Duration::from_secs(2));
                let body = "service temporarily unavailable";
                format!(
                    "HTTP/1.1 503 Service Unavailable\r\nRetry-After: {target_date}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            } else {
                let body = sample_article("Recovered After 503");
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            };
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let base = format!("http://{addr}");
    let stdin_payload = format!("{base}/svc\n");
    let started = Instant::now();
    let mut child = Command::new(bin())
        .env("NO_PROXY", "127.0.0.1")
        .env("RUSTSCRAPLING_DAEMON_STATE", &daemon_state)
        .env("RUSTSCRAPLING_AUTH_DIR", &auth_dir)
        .env_remove("RUSTSCRAPLING_PUBLIC_ONLY")
        .args([
            "auto",
            "--stdin",
            "--direct",
            "--timeout",
            "10",
            "--concurrency",
            "1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn batch auto");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin_payload.as_bytes())
        .expect("write stdin");
    let output = child.wait_with_output().expect("wait batch auto");
    let elapsed = started.elapsed();

    assert!(
        output.status.success(),
        "batch auto should recover from 503 HTTP-date Retry-After; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        elapsed >= Duration::from_millis(800),
        "expected HTTP-date Retry-After wait (>=800ms), elapsed={elapsed:?}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn batch_checkpoint_skips_completed_urls_with_zero_duplicates_after_partial_failure() {
    let dir = scratch("checkpoint-partial");
    let daemon_state = dir.join("no-daemon.state");
    let auth_dir = dir.join("auth");
    let checkpoint = dir.join("batch.checkpoint.json");

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let addr = listener.local_addr().unwrap();
    let fail_cd = Arc::new(AtomicBool::new(true));
    let fail_cd_bg = Arc::clone(&fail_cd);
    let path_hits: Arc<Mutex<HashMap<String, usize>>> = Arc::new(Mutex::new(HashMap::new()));
    let path_hits_bg = Arc::clone(&path_hits);

    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).unwrap_or(0);
            let path = parse_request_path(&buf[..n]);
            *path_hits_bg
                .lock()
                .unwrap()
                .entry(path.clone())
                .or_insert(0) += 1;

            let should_fail = fail_cd_bg.load(Ordering::SeqCst) && (path == "/c" || path == "/d");
            let resp = if should_fail {
                let body = "temporary backend error";
                format!(
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            } else {
                let body = sample_article(&format!("Doc {path}"));
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            };
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let base = format!("http://{addr}");
    let urls = format!("{base}/a\n{base}/b\n{base}/c\n{base}/d\n");

    // Run 1: /a and /b succeed; /c and /d fail (500).
    let run_once = |stdin_body: &str| {
        let mut child = Command::new(bin())
            .env("NO_PROXY", "127.0.0.1")
            .env("RUSTSCRAPLING_DAEMON_STATE", &daemon_state)
            .env("RUSTSCRAPLING_AUTH_DIR", &auth_dir)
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
                "--concurrency",
                "2",
                "--checkpoint",
                checkpoint.to_str().unwrap(),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn batch run");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin_body.as_bytes())
            .expect("write stdin");
        child.wait_with_output().expect("wait batch run")
    };

    let out1 = run_once(&urls);
    assert!(
        !out1.status.success(),
        "run 1 should fail partially while /c and /d return 500"
    );
    let cp_raw = std::fs::read_to_string(&checkpoint).expect("checkpoint file created");
    let cp_json: Value = serde_json::from_str(&cp_raw).expect("valid checkpoint JSON");
    assert_eq!(cp_json["completed"].as_array().unwrap().len(), 2);

    // Run 2: /c and /d now succeed; /a and /b must be skipped with zero duplicate requests.
    fail_cd.store(false, Ordering::SeqCst);
    let out2 = run_once(&urls);
    assert!(
        out2.status.success(),
        "run 2 should succeed on resume; stderr={}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let lines2: Vec<Value> = String::from_utf8_lossy(&out2.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid NDJSON"))
        .collect();
    assert_eq!(
        lines2.len(),
        2,
        "resume should emit only the 2 remaining URLs"
    );
    assert!(lines2.iter().all(|v| v["ok"] == true));

    {
        let hits = path_hits.lock().unwrap();
        assert_eq!(hits.get("/a").copied(), Some(1), "/a must not be refetched");
        assert_eq!(hits.get("/b").copied(), Some(1), "/b must not be refetched");
        assert_eq!(hits.get("/c").copied(), Some(2), "/c failed once then ok");
        assert_eq!(hits.get("/d").copied(), Some(2), "/d failed once then ok");
    }

    // Run 3: all 4 URLs already completed -> zero HTTP requests.
    let out3 = run_once(&urls);
    assert!(out3.status.success(), "run 3 should be a clean no-op");
    assert!(String::from_utf8_lossy(&out3.stdout).trim().is_empty());
    {
        let hits = path_hits.lock().unwrap();
        assert_eq!(hits.get("/a").copied(), Some(1));
        assert_eq!(hits.get("/b").copied(), Some(1));
        assert_eq!(hits.get("/c").copied(), Some(2));
        assert_eq!(hits.get("/d").copied(), Some(2));
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn batch_checkpoint_resumes_cleanly_with_zero_duplicates_after_mid_run_kill() {
    let dir = scratch("checkpoint-kill");
    let daemon_state = dir.join("no-daemon.state");
    let auth_dir = dir.join("auth");
    let checkpoint = dir.join("kill.checkpoint.json");

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let addr = listener.local_addr().unwrap();
    let stall_p3 = Arc::new(AtomicBool::new(true));
    let stall_p3_bg = Arc::clone(&stall_p3);
    let path_hits: Arc<Mutex<HashMap<String, usize>>> = Arc::new(Mutex::new(HashMap::new()));
    let path_hits_bg = Arc::clone(&path_hits);

    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let stall_flag = Arc::clone(&stall_p3_bg);
            let hits_map = Arc::clone(&path_hits_bg);
            std::thread::spawn(move || {
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                let path = parse_request_path(&buf[..n]);
                *hits_map.lock().unwrap().entry(path.clone()).or_insert(0) += 1;

                if path == "/p3" && stall_flag.load(Ordering::SeqCst) {
                    // Hold open while the test kills the CLI process mid-batch.
                    std::thread::sleep(Duration::from_secs(5));
                    return;
                }
                let body = sample_article(&format!("Item {path}"));
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            });
        }
    });

    let base = format!("http://{addr}");
    let urls = format!("{base}/p1\n{base}/p2\n{base}/p3\n{base}/p4\n");

    // Run 1: kill process as soon as /p1 and /p2 are atomically persisted in the checkpoint.
    let mut child = Command::new(bin())
        .env("NO_PROXY", "127.0.0.1")
        .env("RUSTSCRAPLING_DAEMON_STATE", &daemon_state)
        .env("RUSTSCRAPLING_AUTH_DIR", &auth_dir)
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
            "10",
            "--concurrency",
            "1",
            "--checkpoint",
            checkpoint.to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn batch run 1");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(urls.as_bytes())
        .expect("write stdin");

    let wait_deadline = Instant::now() + Duration::from_secs(5);
    let mut recorded_two = false;
    while Instant::now() < wait_deadline {
        if let Ok(raw) = std::fs::read_to_string(&checkpoint) {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                if val["completed"]
                    .as_array()
                    .is_some_and(|arr| arr.len() >= 2)
                {
                    recorded_two = true;
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        recorded_two,
        "checkpoint should atomically record /p1 and /p2 before process kill"
    );

    // Run 2: resume without stalling /p3; /p1 and /p2 must not be refetched.
    stall_p3.store(false, Ordering::SeqCst);
    let mut child2 = Command::new(bin())
        .env("NO_PROXY", "127.0.0.1")
        .env("RUSTSCRAPLING_DAEMON_STATE", &daemon_state)
        .env("RUSTSCRAPLING_AUTH_DIR", &auth_dir)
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
            "--concurrency",
            "2",
            "--checkpoint",
            checkpoint.to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn batch run 2");
    child2
        .stdin
        .take()
        .unwrap()
        .write_all(urls.as_bytes())
        .expect("write stdin");
    let out2 = child2.wait_with_output().expect("wait batch run 2");
    assert!(
        out2.status.success(),
        "resume after kill should succeed; stderr={}",
        String::from_utf8_lossy(&out2.stderr)
    );

    let lines2: Vec<Value> = String::from_utf8_lossy(&out2.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid NDJSON"))
        .collect();
    assert_eq!(lines2.len(), 2, "only /p3 and /p4 should be emitted");
    assert!(lines2.iter().all(|v| v["ok"] == true));

    let hits = path_hits.lock().unwrap();
    assert_eq!(
        hits.get("/p1").copied(),
        Some(1),
        "/p1 must have zero duplicate fetches after kill+resume"
    );
    assert_eq!(
        hits.get("/p2").copied(),
        Some(1),
        "/p2 must have zero duplicate fetches after kill+resume"
    );
    assert_eq!(hits.get("/p4").copied(), Some(1));

    let _ = std::fs::remove_dir_all(&dir);
}
