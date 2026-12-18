//! Deterministic localhost CLI, daemon, MCP, and crawl tests for LimitBreak
//! opt-in toggle, profiles, playbooks, and disabled-mode invariance (#106).

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rustscrapling"))
}

fn scratch(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "rustscrapling-cli-lb-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct Fixture {
    addr: String,
    secret_hits: Arc<AtomicUsize>,
    last_request: Arc<Mutex<String>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Fixture {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let secret_hits = Arc::new(AtomicUsize::new(0));
        let last_request = Arc::new(Mutex::new(String::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (s, l, f) = (
            Arc::clone(&secret_hits),
            Arc::clone(&last_request),
            Arc::clone(&stop),
        );
        let thread = std::thread::spawn(move || {
            while !f.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let (s, l) = (Arc::clone(&s), Arc::clone(&l));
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
                            let req = String::from_utf8_lossy(&buf).into_owned();
                            if req.is_empty() {
                                return;
                            }
                            *l.lock().unwrap() = req.clone();
                            let first = req.lines().next().unwrap_or("");
                            let (content_type, body) = if first.contains("GET /robots.txt ") {
                                (
                                    "text/plain",
                                    "User-agent: *\nDisallow: /secret\n".to_string(),
                                )
                            } else if first.contains("GET /secret ") {
                                s.fetch_add(1, Ordering::SeqCst);
                                (
                                    "text/html; charset=utf-8",
                                    "<html><body><main><h1 class=\"fqn\">Secret Page</h1><div id=\"main-content\"><p>Disallowed by robots.txt unless speed profile is explicitly selected.</p><p>Extra text to pass visible length threshold easily without browser escalation.</p></div></main></body></html>".to_string(),
                                )
                            } else {
                                (
                                    "text/html; charset=utf-8",
                                    "<html><body><main><h1 class=\"fqn\">Localhost Article</h1><div id=\"main-content\"><p>Deterministic test content for LimitBreak CLI, daemon, and MCP integration.</p><p>Additional prose ensures the HTTP tier accepts this document without needing JavaScript rendering.</p><a href=\"/secret\">Secret link</a></div></main></body></html>".to_string(),
                                )
                            };
                            let reply = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(reply.as_bytes());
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
            secret_hits,
            last_request,
            stop,
            thread: Some(thread),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run_cli(args: &[&str], state: &Path, extra_env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(binary());
    cmd.args(args)
        .env("RUSTSCRAPLING_DAEMON_STATE_FILE", state)
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .env_remove("ALL_PROXY")
        .env_remove("http_proxy")
        .env_remove("https_proxy")
        .env_remove("all_proxy")
        .env_remove("RUSTSCRAPLING_LIMITBREAK")
        .env_remove("RUSTSCRAPLING_LIMITBREAK_PROFILE")
        .env_remove("RUSTSCRAPLING_LIMITBREAK_DIR")
        .env_remove("RUSTSCRAPLING_PROXIES")
        .env_remove("RUSTSCRAPLING_LIMITBREAK_PROXIES")
        .env_remove("LIMITBREAK_PROXIES")
        .env_remove("RUSTSCRAPLING_PLUGIN_DIR");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().expect("run rustscrapling CLI")
}

fn parse_ok(out: &Output) -> Value {
    assert!(
        out.status.success(),
        "stderr: {}\nstdout: {}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    serde_json::from_slice(&out.stdout).expect("valid JSON output")
}

#[test]
fn playbooks_are_standard_and_limitbreak_toggles_cleanly_via_flag_and_env() {
    let dir = scratch("toggle");
    let state = dir.join("daemon.json");
    let lb_dir = dir.join("lb");
    std::fs::create_dir_all(lb_dir.join("playbooks")).unwrap();
    std::fs::write(
        lb_dir.join("playbooks/local.playbook.json"),
        r#"{
            "contract_version": 1,
            "id": "local-test",
            "domain_pattern": "127.0.0.1",
            "preferred_tier": "http",
            "headers": {"X-LB-Playbook": "active"},
            "extract_selectors": {"title": "h1.fqn"}
        }"#,
    )
    .unwrap();
    let lb_dir_str = lb_dir.to_string_lossy().into_owned();
    let fixture = Fixture::start();
    let url = fixture.url("/article");

    // Default (LimitBreak off): playbooks are standard (D-062) and apply,
    // but no profile changes the tuning.
    let standard = parse_ok(&run_cli(
        &["auto", &url, "--direct", "--format", "json"],
        &state,
        &[("RUSTSCRAPLING_LIMITBREAK_DIR", &lb_dir_str)],
    ));
    assert_eq!(standard["limitbreak"]["enabled"], json!(false));
    assert_eq!(standard["limitbreak"]["profile"], Value::Null);
    assert_eq!(standard["limitbreak"]["playbook"], json!("local-test"));
    assert!(
        fixture
            .last_request
            .lock()
            .unwrap()
            .to_ascii_lowercase()
            .contains("x-lb-playbook: active"),
        "standard playbook headers must be sent"
    );

    // A standard profile needs no --limitbreak.
    let low_load = parse_ok(&run_cli(
        &[
            "auto",
            &url,
            "--direct",
            "--profile",
            "low-load",
            "--format",
            "json",
        ],
        &state,
        &[],
    ));
    assert_eq!(low_load["limitbreak"]["enabled"], json!(false));
    assert_eq!(low_load["limitbreak"]["profile"], json!("low-load"));

    // `speed` ignores robots.txt: without --limitbreak it is a typed error.
    let bad = run_cli(
        &["auto", &url, "--direct", "--profile", "speed"],
        &state,
        &[],
    );
    assert!(!bad.status.success());
    let err: Value = serde_json::from_slice(&bad.stderr).unwrap();
    assert_eq!(err["error"]["kind"], json!("invalid_arguments"));

    // Enabling via --limitbreak defaults to reliability and applies the playbook.
    let enabled = parse_ok(&run_cli(
        &["auto", &url, "--direct", "--limitbreak", "--format", "json"],
        &state,
        &[("RUSTSCRAPLING_LIMITBREAK_DIR", &lb_dir_str)],
    ));
    assert_eq!(enabled["limitbreak"]["enabled"], json!(true));
    assert_eq!(enabled["limitbreak"]["profile"], json!("reliability"));
    assert_eq!(enabled["limitbreak"]["playbook"], json!("local-test"));
    assert_eq!(
        enabled["limitbreak"]["extracted"]["title"],
        json!("Localhost Article")
    );
    assert!(fixture
        .last_request
        .lock()
        .unwrap()
        .to_ascii_lowercase()
        .contains("x-lb-playbook: active"));

    // Enabling via environment variables.
    let via_env = parse_ok(&run_cli(
        &[
            "auto", "--tier", "http", &url, "--direct", "--format", "json",
        ],
        &state,
        &[
            ("RUSTSCRAPLING_LIMITBREAK", "1"),
            ("RUSTSCRAPLING_LIMITBREAK_PROFILE", "research"),
            ("RUSTSCRAPLING_LIMITBREAK_DIR", &lb_dir_str),
        ],
    ));
    assert_eq!(via_env["limitbreak"]["enabled"], json!(true));
    assert_eq!(via_env["limitbreak"]["profile"], json!("research"));
    assert_eq!(via_env["limitbreak"]["playbook"], json!("local-test"));

    let _ = std::fs::remove_dir_all(&dir);
}

struct DaemonCleanup(PathBuf);
impl Drop for DaemonCleanup {
    fn drop(&mut self) {
        let _ = run_cli(&["daemon", "stop"], &self.0, &[]);
    }
}

#[test]
fn daemon_propagates_limitbreak_profile_and_isolates_disabled_clients() {
    let dir = scratch("daemon");
    let state = dir.join("private").join("daemon.json");
    let fixture = Fixture::start();
    let url = fixture.url("/article");

    // Start daemon with LimitBreak enabled and profile = low-load.
    let started = parse_ok(&run_cli(
        &[
            "daemon",
            "start",
            "--direct",
            "--limitbreak",
            "--profile",
            "low-load",
        ],
        &state,
        &[],
    ));
    let _cleanup = DaemonCleanup(state.clone());
    assert_eq!(started["daemon"]["started"], json!(true));
    assert_eq!(
        started["daemon"]["status"]["limitbreak"]["enabled"],
        json!(true)
    );
    assert_eq!(
        started["daemon"]["status"]["limitbreak"]["profile"],
        json!("low-load")
    );

    // A matching client (--limitbreak --profile low-load) uses the daemon.
    let via_daemon = parse_ok(&run_cli(
        &[
            "auto",
            &url,
            "--limitbreak",
            "--profile",
            "low-load",
            "--format",
            "json",
        ],
        &state,
        &[],
    ));
    assert_eq!(via_daemon["limitbreak"]["enabled"], json!(true));
    assert_eq!(via_daemon["limitbreak"]["profile"], json!("low-load"));

    let st1 = parse_ok(&run_cli(&["daemon", "status"], &state, &[]));
    assert_eq!(st1["daemon"]["status"]["requests"], json!(1));

    // A disabled client MUST NOT use the LimitBreak-enabled daemon.
    let disabled = parse_ok(&run_cli(&["auto", &url, "--format", "json"], &state, &[]));
    assert_eq!(disabled["limitbreak"]["enabled"], json!(false));
    assert_eq!(disabled["limitbreak"]["profile"], Value::Null);

    let st2 = parse_ok(&run_cli(&["daemon", "status"], &state, &[]));
    assert_eq!(st2["daemon"]["status"]["requests"], json!(1));

    let stopped = parse_ok(&run_cli(&["daemon", "stop"], &state, &[]));
    assert_eq!(stopped["daemon"]["stopping"], json!(true));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mcp_stdio_applies_limitbreak_flag_and_records_status_in_json() {
    let dir = scratch("mcp");
    let lb_dir = dir.join("lb");
    std::fs::create_dir_all(lb_dir.join("playbooks")).unwrap();
    std::fs::write(
        lb_dir.join("playbooks/local.playbook.json"),
        r#"{
            "contract_version": 1,
            "id": "mcp-local",
            "domain_pattern": "127.0.0.1",
            "preferred_tier": "http",
            "extract_selectors": {"title": "h1.fqn"}
        }"#,
    )
    .unwrap();
    let fixture = Fixture::start();
    let url = fixture.url("/article");

    let run_mcp_call = |extra_args: &[&str]| -> Value {
        let mut child = Command::new(binary())
            .arg("mcp")
            .args(extra_args)
            .env("RUSTSCRAPLING_LIMITBREAK_DIR", &lb_dir)
            .env_remove("RUSTSCRAPLING_LIMITBREAK")
            .env_remove("RUSTSCRAPLING_LIMITBREAK_PROFILE")
            .env_remove("RUSTSCRAPLING_PLUGIN_DIR")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env_remove("HTTP_PROXY")
            .env_remove("HTTPS_PROXY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn mcp");

        let mut stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let mut reader = BufReader::new(stdout);

        let init = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "lb-test", "version": "1"}
            }
        });
        writeln!(stdin, "{init}").unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();

        let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        writeln!(stdin, "{initialized}").unwrap();

        let call = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "make_request",
                "arguments": {"url": url}
            }
        });
        writeln!(stdin, "{call}").unwrap();
        stdin.flush().unwrap();

        let mut resp_line = String::new();
        reader.read_line(&mut resp_line).unwrap();
        drop(stdin);
        let _ = child.wait();
        serde_json::from_str(&resp_line).expect("valid JSON-RPC response")
    };

    // LimitBreak off by default; the playbook still applies (D-062).
    let off = run_mcp_call(&[]);
    let off_sc = &off["result"]["structuredContent"];
    assert_eq!(off_sc["status"], json!(200));
    assert_eq!(off_sc["limitbreak"]["enabled"], json!(false));
    assert_eq!(off_sc["limitbreak"]["profile"], Value::Null);
    assert_eq!(off_sc["limitbreak"]["playbook"], json!("mcp-local"));

    // Enabled with --limitbreak --profile reliability
    let on = run_mcp_call(&["--limitbreak", "--profile", "reliability"]);
    let on_sc = &on["result"]["structuredContent"];
    assert_eq!(on_sc["status"], json!(200));
    assert_eq!(on_sc["limitbreak"]["enabled"], json!(true));
    assert_eq!(on_sc["limitbreak"]["profile"], json!("reliability"));
    assert_eq!(on_sc["limitbreak"]["playbook"], json!("mcp-local"));
    assert_eq!(
        on_sc["limitbreak"]["extracted"]["title"],
        json!("Localhost Article")
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn crawl_speed_obey_robots_false_applies_only_when_explicitly_chosen() {
    let dir = scratch("crawl-robots");
    let state = dir.join("daemon.json");
    let fixture = Fixture::start();
    let spec_path = dir.join("crawl.toml");
    let base_spec = format!(
        "start_urls = [\"{}\"]\nallowed_domains = [\"127.0.0.1\"]\nmax_pages = 10\nmax_depth = 1\nobey_robots = true\n",
        fixture.url("/")
    );
    std::fs::write(&spec_path, &base_spec).unwrap();
    let spec_str = spec_path.to_string_lossy().into_owned();

    // --limitbreak without --profile defaults to reliability (obey_robots = true).
    let out_rel = run_cli(&["crawl", &spec_str, "--limitbreak"], &state, &[]);
    assert!(
        out_rel.status.success(),
        "{}",
        String::from_utf8_lossy(&out_rel.stderr)
    );
    assert_eq!(
        fixture.secret_hits.load(Ordering::SeqCst),
        0,
        "default --limitbreak must obey robots.txt"
    );

    // --limitbreak --profile speed explicitly sets obey_robots = false.
    let out_speed = run_cli(
        &["crawl", &spec_str, "--limitbreak", "--profile", "speed"],
        &state,
        &[],
    );
    assert!(
        out_speed.status.success(),
        "{}",
        String::from_utf8_lossy(&out_speed.stderr)
    );
    assert!(
        fixture.secret_hits.load(Ordering::SeqCst) >= 1,
        "explicit --profile speed must apply obey_robots = false"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
