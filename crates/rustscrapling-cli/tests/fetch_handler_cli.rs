//! Deterministic local CLI integration tests for `fetch_handler` plugins (#314).

use serde_json::Value;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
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
        "rustscrapling-fh-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct LocalHttpFixture {
    addr: String,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl LocalHttpFixture {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            while !flag.load(Ordering::SeqCst) {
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
                            let (status_line, content_type, body) = if first
                                .contains("GET /broken ")
                            {
                                (
                                    "HTTP/1.1 500 Internal Server Error",
                                    "text/plain; charset=utf-8",
                                    "upstream error".to_owned(),
                                )
                            } else {
                                (
                                    "HTTP/1.1 200 OK",
                                    "text/html; charset=utf-8",
                                    "<html><head><title>Normal HTTP Article</title></head><body><main><h1>Normal HTTP Article</h1><p>This body came from the normal HTTP origin server rather than a fetch_handler plugin.</p><p>Extra deterministic content ensures the HTTP tier accepts this document without browser escalation.</p></main></body></html>".to_owned(),
                                )
                            };
                            let reply = format!(
                                "{status_line}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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
            stop,
            thread: Some(thread),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }
}

impl Drop for LocalHttpFixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn run_cli(plugin_dir: &Path, home_dir: &Path, args: &[&str]) -> Output {
    Command::new(binary())
        .args(args)
        .env("RUSTSCRAPLING_PLUGIN_DIR", plugin_dir)
        .env("HOME", home_dir)
        .env_remove("RUSTSCRAPLING_LIMITBREAK")
        .env_remove("RUSTSCRAPLING_PROFILE")
        .env_remove("RUSTSCRAPLING_LIMITBREAK_PROFILE")
        .env_remove("RUSTSCRAPLING_PUBLIC_ONLY")
        .output()
        .expect("failed to execute rustscrapling binary")
}

#[test]
fn prefer_handler_replaces_fetch_sets_handler_tier_and_supports_md_query_outline_untrusted() {
    let root = scratch("prefer-yt");
    let plugin_dir = root.join("plugins");
    let home_dir = root.join("home");
    std::fs::create_dir_all(plugin_dir.join("providers")).unwrap();
    std::fs::create_dir_all(&home_dir).unwrap();

    std::fs::write(
        plugin_dir.join("providers/yt_stub.py"),
        concat!(
            "import sys, json\n",
            "req = json.load(sys.stdin)\n",
            "url = req['payload']['url']\n",
            "md = (\n",
            "    '# Quantum Computing Explained\\n\\n'\n",
            "    '## Intro\\n\\n'\n",
            "    'Welcome to the intro transcript segment about classical bits.\\n\\n'\n",
            "    '## Qubits\\n\\n'\n",
            "    'Quantum entanglement and qubits allow superposed states during computation.\\n'\n",
            ")\n",
            "print(json.dumps({\n",
            "    'contract_version': 1,\n",
            "    'ok': True,\n",
            "    'data': {\n",
            "        'status': 200,\n",
            "        'url': url,\n",
            "        'title': 'Quantum Computing Explained',\n",
            "        'markdown': md,\n",
            "        'metadata': {'author': 'Stub Channel', 'published_at': '2026-12-10'}\n",
            "    }\n",
            "}))\n",
        ),
    )
    .unwrap();
    std::fs::write(
        plugin_dir.join("providers/youtube.plugin.json"),
        r#"{
            "contract_version": 1,
            "id": "youtube-transcript",
            "kind": "provider",
            "entry": "python3 providers/yt_stub.py",
            "capabilities": ["fetch_handler"],
            "domain_patterns": ["*.youtube.com", "youtu.be"],
            "url_pattern": "/watch|/shorts/|youtu\\.be/",
            "when": "prefer",
            "timeout_ms": 10000
        }"#,
    )
    .unwrap();

    // 1. JSON output carries handler:<id> tier, title, metadata, and markdown.
    let out = run_cli(
        &plugin_dir,
        &home_dir,
        &[
            "auto",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "--direct",
        ],
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["tier"], "handler:youtube-transcript");
    assert_eq!(doc["status"], 200);
    assert_eq!(doc["metadata"]["title"], "Quantum Computing Explained");
    assert_eq!(doc["metadata"]["author"], "Stub Channel");
    assert!(doc["content"]["markdown"]
        .as_str()
        .unwrap()
        .contains("Quantum entanglement"));

    // 2. `--format md --query` filters the handler's transcript paragraphs.
    let md_query = run_cli(
        &plugin_dir,
        &home_dir,
        &[
            "auto",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "--direct",
            "--format",
            "md",
            "--query",
            "entanglement",
        ],
    );
    assert!(
        md_query.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&md_query.stderr)
    );
    let md_text = String::from_utf8_lossy(&md_query.stdout);
    assert!(md_text.contains("Quantum entanglement"), "{md_text}");

    // 3. `--outline` lists Markdown headings from the handler output.
    let outline = run_cli(
        &plugin_dir,
        &home_dir,
        &[
            "auto",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "--direct",
            "--outline",
        ],
    );
    assert!(
        outline.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&outline.stderr)
    );
    let outline_doc: Value = serde_json::from_slice(&outline.stdout).unwrap();
    let outline_titles: Vec<&str> = outline_doc["outline"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["title"].as_str())
        .collect();
    assert!(outline_titles.contains(&"Qubits"), "{outline_titles:?}");

    // 4. `--wrap-untrusted` wraps handler content in untrusted boundaries.
    let wrapped = run_cli(
        &plugin_dir,
        &home_dir,
        &[
            "auto",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "--direct",
            "--wrap-untrusted",
        ],
    );
    assert!(
        wrapped.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&wrapped.stderr)
    );
    let wrapped_doc: Value = serde_json::from_slice(&wrapped.stdout).unwrap();
    assert!(wrapped_doc["content"]["markdown"]
        .as_str()
        .unwrap()
        .contains("<<<RUSTSCRAPLING_UNTRUSTED_CONTENT"));
    assert!(wrapped_doc.get("untrusted_boundary").is_some());

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn prefer_handler_failure_falls_back_to_normal_http_fetch() {
    let fixture = LocalHttpFixture::start();
    let root = scratch("prefer-fallback");
    let plugin_dir = root.join("plugins");
    let home_dir = root.join("home");
    std::fs::create_dir_all(plugin_dir.join("providers")).unwrap();
    std::fs::create_dir_all(&home_dir).unwrap();

    std::fs::write(
        plugin_dir.join("providers/fail.py"),
        "import sys\nsys.stderr.write('temporary handler failure\\n')\nsys.exit(1)\n",
    )
    .unwrap();
    std::fs::write(
        plugin_dir.join("providers/fail.plugin.json"),
        r#"{
            "contract_version": 1,
            "id": "flaky-prefer",
            "kind": "provider",
            "entry": "python3 providers/fail.py",
            "capabilities": ["fetch_handler"],
            "domain_patterns": ["127.0.0.1"],
            "when": "prefer",
            "timeout_ms": 5000
        }"#,
    )
    .unwrap();

    let out = run_cli(
        &plugin_dir,
        &home_dir,
        &["auto", &fixture.url("/article"), "--direct"],
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["tier"], "http");
    assert_eq!(doc["status"], 200);
    assert!(doc["content"]["markdown"]
        .as_str()
        .unwrap()
        .contains("normal HTTP origin server"));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn always_handler_failure_returns_typed_error_without_fallback() {
    let fixture = LocalHttpFixture::start();
    let root = scratch("always-fail");
    let plugin_dir = root.join("plugins");
    let home_dir = root.join("home");
    std::fs::create_dir_all(plugin_dir.join("providers")).unwrap();
    std::fs::create_dir_all(&home_dir).unwrap();

    std::fs::write(
        plugin_dir.join("providers/fail42.py"),
        "import sys\nsys.stderr.write('handler hard failure\\n')\nsys.exit(42)\n",
    )
    .unwrap();
    std::fs::write(
        plugin_dir.join("providers/always.plugin.json"),
        r#"{
            "contract_version": 1,
            "id": "strict-always",
            "kind": "provider",
            "entry": "python3 providers/fail42.py",
            "capabilities": ["fetch_handler"],
            "domain_patterns": ["127.0.0.1"],
            "when": "always",
            "timeout_ms": 5000
        }"#,
    )
    .unwrap();

    let out = run_cli(
        &plugin_dir,
        &home_dir,
        &["auto", &fixture.url("/article"), "--direct"],
    );
    assert!(
        !out.status.success(),
        "always handler failure must not fall back"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let err_doc: Value = serde_json::from_str(stderr.trim())
        .unwrap_or_else(|e| panic!("expected typed JSON error on stderr, got {stderr:?}: {e}"));
    assert_eq!(err_doc["error"]["kind"], "plugin");
    assert_eq!(err_doc["error"]["handler_id"], "strict-always");
    assert_eq!(err_doc["error"]["handler_error_kind"], "non_zero_exit");
    assert_eq!(err_doc["error"]["exit_code"], 42);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn always_handler_timeout_kills_process_and_returns_typed_timeout_error() {
    let root = scratch("always-timeout");
    let plugin_dir = root.join("plugins");
    let home_dir = root.join("home");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::create_dir_all(&home_dir).unwrap();

    std::fs::write(
        plugin_dir.join("slow.plugin.json"),
        r#"{
            "contract_version": 1,
            "id": "slow-always",
            "kind": "provider",
            "entry": "sleep 30",
            "capabilities": ["fetch_handler"],
            "domain_patterns": ["timeout.example.test"],
            "when": "always",
            "timeout_ms": 200
        }"#,
    )
    .unwrap();

    let started = Instant::now();
    let out = run_cli(
        &plugin_dir,
        &home_dir,
        &["auto", "https://timeout.example.test/page", "--direct"],
    );
    assert!(!out.status.success());
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "handler timeout should kill child quickly"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let err_doc: Value = serde_json::from_str(stderr.trim()).unwrap();
    assert_eq!(err_doc["error"]["kind"], "timeout");
    assert_eq!(err_doc["error"]["handler_id"], "slow-always");
    assert_eq!(err_doc["error"]["handler_error_kind"], "timeout");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn fallback_handler_runs_only_when_normal_fetch_fails() {
    let fixture = LocalHttpFixture::start();
    let root = scratch("fallback-mode");
    let plugin_dir = root.join("plugins");
    let home_dir = root.join("home");
    let marker = root.join("invoked.txt");
    std::fs::create_dir_all(plugin_dir.join("providers")).unwrap();
    std::fs::create_dir_all(&home_dir).unwrap();

    std::fs::write(
        plugin_dir.join("providers/fb.py"),
        format!(
            concat!(
                "import sys, json, pathlib\n",
                "req = json.load(sys.stdin)\n",
                "pathlib.Path({:?}).write_text('called\\n')\n",
                "print(json.dumps({{\n",
                "    'status': 200,\n",
                "    'url': req['payload']['url'],\n",
                "    'title': 'Fallback Rescue',\n",
                "    'markdown': '# Fallback Rescue\\n\\nRecovered via fallback handler.'\n",
                "}}))\n",
            ),
            marker.to_string_lossy().as_ref()
        ),
    )
    .unwrap();
    std::fs::write(
        plugin_dir.join("providers/fb.plugin.json"),
        r#"{
            "contract_version": 1,
            "id": "rescue-fallback",
            "kind": "provider",
            "entry": "python3 providers/fb.py",
            "capabilities": ["fetch_handler"],
            "domain_patterns": ["127.0.0.1"],
            "when": "fallback",
            "timeout_ms": 5000
        }"#,
    )
    .unwrap();

    // Normal 200 URL succeeds via HTTP without invoking the fallback handler.
    let ok_out = run_cli(
        &plugin_dir,
        &home_dir,
        &["auto", &fixture.url("/article"), "--direct"],
    );
    assert!(
        ok_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    let ok_doc: Value = serde_json::from_slice(&ok_out.stdout).unwrap();
    assert_eq!(ok_doc["tier"], "http");
    assert!(!marker.exists(), "fallback handler must not run on 200 OK");

    // 500 URL fails normal fetch, triggering the fallback handler.
    let fb_out = run_cli(
        &plugin_dir,
        &home_dir,
        &["auto", &fixture.url("/broken"), "--direct"],
    );
    assert!(
        fb_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&fb_out.stderr)
    );
    let fb_doc: Value = serde_json::from_slice(&fb_out.stdout).unwrap();
    assert_eq!(fb_doc["tier"], "handler:rescue-fallback");
    assert_eq!(fb_doc["metadata"]["title"], "Fallback Rescue");
    assert!(marker.exists(), "fallback handler should have been invoked");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn get_and_stdin_batch_also_use_fetch_handler() {
    let root = scratch("get-and-batch");
    let plugin_dir = root.join("plugins");
    let home_dir = root.join("home");
    std::fs::create_dir_all(plugin_dir.join("providers")).unwrap();
    std::fs::create_dir_all(&home_dir).unwrap();

    std::fs::write(
        plugin_dir.join("providers/api.py"),
        concat!(
            "import sys, json\n",
            "req = json.load(sys.stdin)\n",
            "url = req['payload']['url']\n",
            "print(json.dumps({\n",
            "    'status': 200,\n",
            "    'url': url,\n",
            "    'title': 'API Doc',\n",
            "    'markdown': f'# API Doc\\n\\nFetched {url} via custom API handler.'\n",
            "}))\n",
        ),
    )
    .unwrap();
    std::fs::write(
        plugin_dir.join("providers/api.plugin.json"),
        r#"{
            "contract_version": 1,
            "id": "custom-api",
            "kind": "provider",
            "entry": "python3 providers/api.py",
            "capabilities": ["fetch_handler"],
            "domain_patterns": ["api.example.test"],
            "when": "always",
            "timeout_ms": 5000
        }"#,
    )
    .unwrap();

    // `get` command uses fetch_handler.
    let get_out = run_cli(
        &plugin_dir,
        &home_dir,
        &[
            "auto",
            "--tier",
            "http",
            "https://api.example.test/repos/a/b",
            "--direct",
        ],
    );
    assert!(
        get_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&get_out.stderr)
    );
    let get_doc: Value = serde_json::from_slice(&get_out.stdout).unwrap();
    assert_eq!(get_doc["tier"], "handler:custom-api");

    // `auto --stdin` batch mode uses fetch_handler too.
    let mut child = Command::new(binary())
        .args(["auto", "--stdin", "--direct"])
        .env("RUSTSCRAPLING_PLUGIN_DIR", &plugin_dir)
        .env("HOME", &home_dir)
        .env_remove("RUSTSCRAPLING_LIMITBREAK")
        .env_remove("RUSTSCRAPLING_PROFILE")
        .env_remove("RUSTSCRAPLING_LIMITBREAK_PROFILE")
        .env_remove("RUSTSCRAPLING_PUBLIC_ONLY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn batch auto");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"https://api.example.test/one\nhttps://api.example.test/two\n")
        .unwrap();
    let batch_out = child.wait_with_output().unwrap();
    assert!(
        batch_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&batch_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&batch_out.stdout);
    let lines: Vec<Value> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2, "expected 2 NDJSON lines, got: {stdout}");
    for record in &lines {
        assert_eq!(record["ok"], true, "unexpected batch record: {record}");
        assert_eq!(record["result"]["tier"], "handler:custom-api");
    }

    let _ = std::fs::remove_dir_all(&root);
}
