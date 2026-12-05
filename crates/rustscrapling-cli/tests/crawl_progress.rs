//! Deterministic localhost tests for `crawl` robots.txt Crawl-delay notices,
//! stderr progress reporting, `--quiet` / `-q` suppression, and per-record
//! flushing in `ndjson` and `csv` output modes (Issue #138).

use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rustscrapling"))
}

fn scratch(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "rustscrapling-cli-crawl-progress-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct CrawlDelayFixture {
    addr: String,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl CrawlDelayFixture {
    fn start(robots_body: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            while !stop_flag.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        std::thread::spawn(move || {
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                            let mut buf = Vec::new();
                            let mut chunk = [0u8; 2048];
                            while buf.len() < 16384 && !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                match stream.read(&mut chunk) {
                                    Ok(0) | Err(_) => break,
                                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                                }
                            }
                            let req = String::from_utf8_lossy(&buf);
                            let first = req.lines().next().unwrap_or("");
                            let (content_type, body) = if first.contains("GET /robots.txt ") {
                                ("text/plain", robots_body)
                            } else if first.contains("GET /page-2 ") {
                                (
                                    "text/html; charset=utf-8",
                                    "<html><body><h1>Page Two</h1><p>Second crawled page.</p></body></html>",
                                )
                            } else {
                                (
                                    "text/html; charset=utf-8",
                                    "<html><body><h1>Page One</h1><a href=\"/page-2\">Next</a></body></html>",
                                )
                            };
                            let reply = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(reply.as_bytes());
                            let _ = stream.flush();
                        });
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            stop,
            thread: Some(thread),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    fn origin(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for CrawlDelayFixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

#[test]
fn crawl_delay_emits_notice_progress_and_flushes_ndjson_records() {
    let dir = scratch("ndjson");
    let fixture = CrawlDelayFixture::start("User-agent: *\nCrawl-delay: 0.25\n");
    let spec_path = dir.join("crawl.toml");
    let spec = format!(
        "start_urls = [\"{}\"]\nallowed_domains = [\"127.0.0.1\"]\nmax_pages = 2\nmax_depth = 1\nconcurrency = 1\nobey_robots = true\n",
        fixture.url("/")
    );
    std::fs::write(&spec_path, spec).unwrap();

    let mut child = Command::new(binary())
        .args(["crawl", spec_path.to_str().unwrap(), "--format", "ndjson"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let mut reader = BufReader::new(stdout);

    let mut first_line = String::new();
    let n1 = reader.read_line(&mut first_line).unwrap();
    assert!(n1 > 0, "expected first NDJSON record");
    let first_received = Instant::now();

    let mut second_line = String::new();
    let n2 = reader.read_line(&mut second_line).unwrap();
    assert!(n2 > 0, "expected second NDJSON record");
    let second_received = Instant::now();

    let status = child.wait().unwrap();
    let mut stderr_text = String::new();
    stderr.read_to_string(&mut stderr_text).unwrap();
    assert!(status.success(), "crawl failed: {stderr_text}");

    // The first record must be flushed immediately before the 250ms Crawl-delay
    // elapses for the second page.
    let gap = second_received.duration_since(first_received);
    assert!(
        gap >= Duration::from_millis(120),
        "expected first NDJSON record to flush before delayed second record (gap={gap:?})"
    );

    let rec1: Value = serde_json::from_str(first_line.trim()).unwrap();
    let rec2: Value = serde_json::from_str(second_line.trim()).unwrap();
    assert_eq!(rec1["status"], 200);
    assert_eq!(rec2["status"], 200);

    // Verify initial Crawl-delay notice + ETA on stderr.
    let expected_origin = fixture.origin();
    assert!(
        stderr_text.contains("[crawl] notice:")
            && stderr_text.contains(&expected_origin)
            && stderr_text.contains("Crawl-delay=0.25s")
            && stderr_text.contains("applied delay=0.25s")
            && stderr_text.contains("max_pages=2")
            && stderr_text.contains("eta~0.25s"),
        "missing expected Crawl-delay notice in stderr:\n{stderr_text}"
    );

    // Verify per-page progress updates on stderr.
    assert!(
        stderr_text.contains("[crawl] progress: 1/2 status=200"),
        "missing first progress line in stderr:\n{stderr_text}"
    );
    assert!(
        stderr_text.contains("[crawl] progress: 2/2 status=200"),
        "missing second progress line in stderr:\n{stderr_text}"
    );

    // Final JSON summary line remains intact.
    let last_line = stderr_text.lines().last().unwrap_or_default();
    let summary: Value = serde_json::from_str(last_line).unwrap();
    assert_eq!(summary["schema_version"], 1);
    assert_eq!(summary["summary"]["visited"], 2);
    assert_eq!(summary["summary"]["successful"], 2);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn crawl_quiet_suppresses_notices_and_progress_and_flushes_csv_records() {
    let dir = scratch("csv-quiet");
    let fixture = CrawlDelayFixture::start("User-agent: *\nCrawl-delay: 0.25\n");
    let spec_path = dir.join("crawl.toml");
    let spec = format!(
        "start_urls = [\"{}\"]\nallowed_domains = [\"127.0.0.1\"]\nmax_pages = 2\nmax_depth = 1\nconcurrency = 1\nobey_robots = true\n",
        fixture.url("/")
    );
    std::fs::write(&spec_path, spec).unwrap();

    let mut child = Command::new(binary())
        .args([
            "crawl",
            spec_path.to_str().unwrap(),
            "--format",
            "csv",
            "-q",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let mut reader = BufReader::new(stdout);

    let mut header = String::new();
    assert!(reader.read_line(&mut header).unwrap() > 0);
    assert_eq!(header.trim(), "url,depth,status,error,links,content");

    let mut row1 = String::new();
    assert!(reader.read_line(&mut row1).unwrap() > 0);
    let row1_received = Instant::now();

    let mut row2 = String::new();
    assert!(reader.read_line(&mut row2).unwrap() > 0);
    let row2_received = Instant::now();

    let status = child.wait().unwrap();
    let mut stderr_text = String::new();
    stderr.read_to_string(&mut stderr_text).unwrap();
    assert!(status.success(), "crawl failed: {stderr_text}");

    let gap = row2_received.duration_since(row1_received);
    assert!(
        gap >= Duration::from_millis(120),
        "expected first CSV record to flush before delayed second record (gap={gap:?})"
    );
    assert!(row1.contains("/page-2"), "row1: {row1}");
    assert!(row2.contains("Page Two"), "row2: {row2}");

    // `--quiet` / `-q` must suppress both notice and progress lines.
    assert!(
        !stderr_text.contains("[crawl] notice:"),
        "quiet mode must suppress Crawl-delay notice:\n{stderr_text}"
    );
    assert!(
        !stderr_text.contains("[crawl] progress:"),
        "quiet mode must suppress progress output:\n{stderr_text}"
    );

    // Final JSON summary line remains intact.
    let last_line = stderr_text.lines().last().unwrap_or_default();
    let summary: Value = serde_json::from_str(last_line).unwrap();
    assert_eq!(summary["schema_version"], 1);
    assert_eq!(summary["summary"]["visited"], 2);
    assert_eq!(summary["summary"]["successful"], 2);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn crawl_request_rate_notice_and_long_quiet_flag() {
    let dir = scratch("request-rate");
    let fixture = CrawlDelayFixture::start("User-agent: *\nRequest-rate: 5/1\n");
    let spec_path = dir.join("crawl.toml");
    let spec = format!(
        "start_urls = [\"{}\"]\nallowed_domains = [\"127.0.0.1\"]\nmax_pages = 2\nmax_depth = 1\nconcurrency = 1\nobey_robots = true\n",
        fixture.url("/")
    );
    std::fs::write(&spec_path, spec).unwrap();

    let out = Command::new(binary())
        .args(["crawl", spec_path.to_str().unwrap(), "--format", "ndjson"])
        .output()
        .unwrap();
    let stderr_text = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "crawl failed: {stderr_text}");
    assert!(
        stderr_text.contains("[crawl] notice:")
            && stderr_text.contains("Request-rate=5/1")
            && stderr_text.contains("applied delay=0.2s")
            && stderr_text.contains("max_pages=2")
            && stderr_text.contains("eta~0.2s"),
        "missing expected Request-rate notice in stderr:\n{stderr_text}"
    );

    let quiet_out = Command::new(binary())
        .args([
            "crawl",
            spec_path.to_str().unwrap(),
            "--format",
            "ndjson",
            "--quiet",
        ])
        .output()
        .unwrap();
    let quiet_stderr = String::from_utf8_lossy(&quiet_out.stderr);
    assert!(quiet_out.status.success(), "crawl failed: {quiet_stderr}");
    assert!(!quiet_stderr.contains("[crawl] notice:"), "{quiet_stderr}");
    assert!(
        !quiet_stderr.contains("[crawl] progress:"),
        "{quiet_stderr}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
