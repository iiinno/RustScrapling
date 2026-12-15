//! Plan G-02: every public operation through the four front ends — CLI
//! single-shot, CLI over the authenticated daemon IPC, MCP over stdio and MCP
//! over streamable HTTP — as real separate processes against loopback-only
//! fixtures. The operation x path table these tests fill is
//! `docs/compat/G02_MATRIX.md`.
//!
//! Browser cells use Obscura (`RUSTSCRAPLING_OBSCURA_PATH`, installed by the CI
//! `linux` job). Without it the same calls must still return typed errors, so
//! the suite stays runnable on a machine with no browser.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The MCP catalog exposed by `tools/list` (16 upstream parity tools + RustScrapling extensions).
const TOOL_NAMES: [&str; 19] = [
    "auto_fetch",
    "auth_status",
    "auth_request",
    "browser_open",
    "browser_save_state",
    "browser_load_state",
    "open_request_session",
    "close_session",
    "list_sessions",
    "make_request",
    "browser_fetch_once",
    "browser_fetch",
    "session_make_request",
    "browser_extract",
    "browser_actions",
    "browser_evaluate",
    "browser_network_requests",
    "browser_network_request",
    "browser_screenshot",
];

/// The JSON string at `value`, or an empty string for any other type.
fn text_of(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

/// The JSON array at `value`, or an empty vector for any other type.
fn list_of(value: &Value) -> Vec<Value> {
    value.as_array().cloned().unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Loopback origin. Every response echoes its own path, so a reply that belongs
// to another request is detectable.
// ---------------------------------------------------------------------------

struct Origin {
    addr: String,
    hits: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn origin_reply(raw_path: &str, body: &str) -> (u16, &'static str, String) {
    let path = raw_path.split('?').next().unwrap_or(raw_path);
    if path == "/robots.txt" {
        return (200, "text/plain", "User-agent: *\nAllow: /\n".to_owned());
    }
    if path.starts_with("/xhr") || path == "/missing" {
        return (404, "text/plain", format!("no such resource: {path}"));
    }
    let page = escape(path);
    let echoed = escape(body);
    let html = format!(
        "<!doctype html><html><head><title>g02 {page}</title></head>\
<body><nav>navigation</nav><main><article><h1 id=\"title\">{page}</h1>\
<p class=\"content\">marker {page}</p>\
<p class=\"content\">echo {echoed}</p><p id=\"js\"></p></article></main>\
<script>document.getElementById('js').textContent='rendered-by-js';</script>\
<script>fetch('/xhr{page}').then(function (r) {{ return r.status; }});</script>\
</body></html>"
    );
    (200, "text/html; charset=utf-8", html)
}

fn serve_origin(mut stream: TcpStream, hits: Arc<AtomicUsize>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut data: Vec<u8> = Vec::new();
    let mut buffer = [0u8; 8192];
    let header_end = loop {
        if let Some(position) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break Some(position);
        }
        match stream.read(&mut buffer) {
            Ok(0) => break None,
            Ok(n) => data.extend_from_slice(&buffer[..n]),
            Err(_) => break None,
        }
    };
    let Some(header_end) = header_end else {
        return;
    };
    let head = String::from_utf8_lossy(&data[..header_end]).into_owned();
    let mut length = 0;
    for line in head.lines() {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("content-length") {
            length = value.trim().parse::<usize>().unwrap_or(0);
        }
    }
    while data.len() < header_end + 4 + length {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => data.extend_from_slice(&buffer[..n]),
            Err(_) => break,
        }
    }
    let body = String::from_utf8_lossy(&data[header_end + 4..]).into_owned();
    let mut request = head.lines().next().unwrap_or_default().split_whitespace();
    let _method = request.next().unwrap_or("GET");
    let path = request.next().unwrap_or("/").to_owned();
    hits.fetch_add(1, Ordering::SeqCst);
    let (status, content_type, payload) = origin_reply(&path, &body);
    let reason = if status == 200 { "OK" } else { "Not Found" };
    let reply = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\n\
ETag: \"g02\"\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{payload}",
        payload.len()
    );
    let _ = stream.write_all(reply.as_bytes());
}

impl Origin {
    fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (counter, flag) = (hits.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            while !flag.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let counter = counter.clone();
                        std::thread::spawn(move || serve_origin(stream, counter));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            hits,
            stop,
            thread: Some(thread),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

impl Drop for Origin {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

// ---------------------------------------------------------------------------
// CLI processes
// ---------------------------------------------------------------------------

fn binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rustscrapling"))
}

fn temp_root(tag: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let name = format!("g02-{tag}-{}-{stamp}", std::process::id());
    let root = std::env::temp_dir().join(name);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// Runs the real CLI binary with the daemon discovery path and the private
/// state directory redirected into the test's temporary root.
fn run_cli(args: &[&str], state: &Path) -> Output {
    let parent = state.parent().unwrap_or_else(|| Path::new("."));
    let state_dir = parent.join("states");
    let mut child = Command::new(binary())
        .args(args)
        .env("RUSTSCRAPLING_DAEMON_STATE_FILE", state)
        .env("RUSTSCRAPLING_STATE_DIR", state_dir)
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .env_remove("ALL_PROXY")
        .env_remove("http_proxy")
        .env_remove("https_proxy")
        .env_remove("all_proxy")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn the CLI test process");
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        if child.try_wait().expect("query the CLI process").is_some() {
            return child.wait_with_output().expect("collect the CLI output");
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait_with_output();
            panic!("CLI process timed out for arguments {args:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn json_ok(result: &Output) -> Value {
    assert!(
        result.status.success(),
        "stderr: {} stdout: {}",
        String::from_utf8_lossy(&result.stderr),
        String::from_utf8_lossy(&result.stdout)
    );
    serde_json::from_slice::<Value>(&result.stdout).expect("one JSON document")
}

fn stdout_text(result: &Output) -> String {
    assert!(
        result.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8_lossy(&result.stdout).into_owned()
}

fn error_kind(result: &Output) -> String {
    assert!(
        !result.status.success(),
        "unexpected success: {}",
        String::from_utf8_lossy(&result.stdout)
    );
    let error: Value = serde_json::from_slice(&result.stderr).expect("typed CLI error");
    assert_eq!(error["schema_version"], 1, "{error}");
    text_of(&error["error"]["kind"])
}

/// Best-effort `/proc` descriptor count for the daemon resource-leak check.
fn open_fd_count(pid: u64) -> Option<usize> {
    if pid == 0 {
        return None;
    }
    let entries = std::fs::read_dir(format!("/proc/{pid}/fd")).ok()?;
    Some(entries.count())
}

// ---------------------------------------------------------------------------
// Daemon lifecycle
// ---------------------------------------------------------------------------

struct DaemonGuard {
    state: PathBuf,
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = run_cli(&["daemon", "stop"], &self.state);
    }
}

fn start_daemon(state: &Path) -> DaemonGuard {
    let started = json_ok(&run_cli(&["daemon", "start", "--direct"], state));
    assert_eq!(started["daemon"]["started"], true, "{started}");
    DaemonGuard {
        state: state.to_path_buf(),
    }
}

fn stop_daemon(state: &Path) {
    let stopped = json_ok(&run_cli(&["daemon", "stop"], state));
    assert_eq!(stopped["daemon"]["stopping"], true, "{stopped}");
    wait_for_state_gone(state);
}

fn wait_for_state_gone(state: &Path) {
    for _ in 0..200 {
        if !state.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("the daemon did not remove its state file");
}

/// `stop` replies before the process exits, so a reclaim test waits until the
/// recorded daemon can no longer be the holder of its state file.
fn wait_for_daemon_exit(state: &Value) {
    for _ in 0..200 {
        #[cfg(target_os = "linux")]
        let gone = std::fs::read_link(format!("/proc/{}/exe", state["pid"])).is_err();
        #[cfg(not(target_os = "linux"))]
        let gone = std::net::TcpStream::connect(state["address"].as_str().unwrap()).is_err();
        if gone {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("the stopped daemon did not exit");
}

fn daemon_status(state: &Path) -> Value {
    json_ok(&run_cli(&["daemon", "status"], state))
}

fn daemon_requests(state: &Path) -> u64 {
    let status = daemon_status(state);
    status["daemon"]["status"]["requests"].as_u64().unwrap_or(0)
}

// ---------------------------------------------------------------------------
// MCP clients
// ---------------------------------------------------------------------------

trait Tools {
    fn call_tool(&mut self, name: &str, arguments: Value) -> Value;
    fn list_tool_names(&mut self) -> Vec<String>;
}

struct StdioMcp {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    next: i64,
}

impl StdioMcp {
    fn start(state_dir: &Path) -> Self {
        let mut child = Command::new(binary())
            .arg("mcp")
            .env("RUSTSCRAPLING_STATE_DIR", state_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start the stdio MCP server");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let mut server = Self {
            child,
            stdin,
            lines,
            next: 1,
        };
        let initialize = json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "g02-matrix", "version": "1.0"}
        });
        let reply = server.request("initialize", initialize);
        assert!(
            reply["result"]["capabilities"]["tools"].is_object(),
            "{reply}"
        );
        let notification = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        server.send(notification);
        server
    }

    fn send(&mut self, message: Value) {
        writeln!(self.stdin, "{message}").expect("write one JSON-RPC message");
    }

    /// Sends a request and returns the whole JSON-RPC reply.
    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let id = self.next;
        let mut message = json!({"jsonrpc": "2.0", "id": id});
        message["method"] = json!(method);
        message["params"] = params;
        self.send(message);
        let deadline = Instant::now() + Duration::from_secs(180);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = self
                .lines
                .recv_timeout(left)
                .unwrap_or_else(|error| panic!("no reply for {method} id {id}: {error}"));
            let reply: Value = serde_json::from_str(&line).expect("JSON-RPC stdout");
            if reply["id"] == id {
                return reply;
            }
        }
    }
}

impl Drop for StdioMcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Tools for StdioMcp {
    fn call_tool(&mut self, name: &str, arguments: Value) -> Value {
        let params = json!({"name": name, "arguments": arguments});
        let reply = self.request("tools/call", params);
        assert!(reply.get("result").is_some(), "{name}: {reply}");
        reply["result"].clone()
    }

    fn list_tool_names(&mut self) -> Vec<String> {
        let reply = self.request("tools/list", json!({}));
        let tools = list_of(&reply["result"]["tools"]);
        tools.iter().map(|tool| text_of(&tool["name"])).collect()
    }
}

/// One HTTP/1.1 exchange with `Connection: close`; returns (status, head, body).
fn http_exchange(
    address: &str,
    host: &str,
    token: Option<&str>,
    session: Option<&str>,
    body: &Value,
) -> (u16, String, String) {
    let payload = body.to_string();
    let mut stream = TcpStream::connect(address).expect("connect to the MCP server");
    stream
        .set_read_timeout(Some(Duration::from_secs(180)))
        .unwrap();
    let mut request = format!("POST /mcp HTTP/1.1\r\nHost: {host}\r\n");
    request.push_str("Content-Type: application/json\r\n");
    request.push_str("Accept: application/json, text/event-stream\r\n");
    request.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    request.push_str("Connection: close\r\n");
    if let Some(token) = token {
        request.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    if let Some(session) = session {
        request.push_str(&format!("Mcp-Session-Id: {session}\r\n"));
        request.push_str("Mcp-Protocol-Version: 2025-06-18\r\n");
    }
    request.push_str("\r\n");
    request.push_str(&payload);
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    let (head, body) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
    let status = head
        .split_whitespace()
        .nth(1)
        .unwrap_or("0")
        .parse()
        .unwrap_or(0);
    (status, head.to_ascii_lowercase(), body.to_owned())
}

/// The JSON-RPC message with `id` from an SSE or plain-JSON body.
fn rpc_message(body: &str, id: i64) -> Value {
    body.lines()
        .map(|line| line.strip_prefix("data:").unwrap_or(line).trim())
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|value| value["id"] == id)
        .unwrap_or_else(|| panic!("no reply with id {id} in {body}"))
}

struct HttpMcp {
    child: Child,
    address: String,
    token: String,
    session: String,
    next: i64,
}

impl HttpMcp {
    fn start(state_dir: &Path) -> Self {
        let token = "g02-mcp-http-token";
        let mut child = Command::new(binary())
            .args(["mcp", "--http", "--port", "0"])
            .env("SCRAPLING_MCP_AUTH_TOKEN", token)
            .env("RUSTSCRAPLING_STATE_DIR", state_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start the HTTP MCP server");
        let mut stderr = BufReader::new(child.stderr.take().unwrap());
        let mut banner = String::new();
        stderr.read_line(&mut banner).expect("read the banner");
        let url = banner.trim().rsplit(' ').next().unwrap_or_default();
        assert!(url.starts_with("http://"), "unexpected banner: {banner}");
        let address = url.trim_start_matches("http://").trim_end_matches("/mcp");
        let mut server = Self {
            child,
            address: address.to_owned(),
            token: token.to_owned(),
            session: String::new(),
            next: 1,
        };
        let initialize = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "g02-matrix", "version": "1.0"},
            },
        });
        let address = server.address.clone();
        let token = server.token.clone();
        let (status, head, body) =
            http_exchange(&address, &address, Some(&token), None, &initialize);
        assert_eq!(status, 200, "{body}");
        assert!(rpc_message(&body, 1)["result"]["capabilities"]["tools"].is_object());
        let session = head.lines().find_map(|line| {
            let value = line.strip_prefix("mcp-session-id:")?;
            Some(value.trim().to_owned())
        });
        server.session = session.expect("the server issues a session id");
        let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        let (status, _, _) = server.post(initialized);
        assert_eq!(status, 202);
        server
    }

    fn post(&self, body: Value) -> (u16, String, String) {
        let token = Some(self.token.as_str());
        let session = Some(self.session.as_str());
        http_exchange(&self.address, &self.address, token, session, &body)
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let id = self.next;
        let mut body = json!({"jsonrpc": "2.0", "id": id});
        body["method"] = json!(method);
        body["params"] = params;
        let (status, _, reply) = self.post(body);
        assert_eq!(status, 200, "{reply}");
        rpc_message(&reply, id)
    }
}

impl Drop for HttpMcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Tools for HttpMcp {
    fn call_tool(&mut self, name: &str, arguments: Value) -> Value {
        let params = json!({"name": name, "arguments": arguments});
        let reply = self.request("tools/call", params);
        assert!(reply.get("result").is_some(), "{name}: {reply}");
        reply["result"].clone()
    }

    fn list_tool_names(&mut self) -> Vec<String> {
        let reply = self.request("tools/list", json!({}));
        let tools = list_of(&reply["result"]["tools"]);
        tools.iter().map(|tool| text_of(&tool["name"])).collect()
    }
}

fn mcp_text(result: &Value) -> String {
    text_of(&result["content"][0]["text"])
}

fn mcp_error_kind(result: &Value) -> String {
    assert_eq!(result["isError"], true, "expected a typed error: {result}");
    let parsed: Value = serde_json::from_str(&mcp_text(result)).expect("error JSON");
    text_of(&parsed["error"]["kind"])
}

// ---------------------------------------------------------------------------
// Obscura (the browser the CI `linux` job installs)
// ---------------------------------------------------------------------------

struct Obscura {
    runtime: tokio::runtime::Runtime,
    client: Option<rustscrapling_browser::BrowserClient>,
    executable: PathBuf,
}

impl Obscura {
    fn start() -> Option<Self> {
        let executable = PathBuf::from(std::env::var_os("RUSTSCRAPLING_OBSCURA_PATH")?);
        assert!(
            executable.is_file(),
            "RUSTSCRAPLING_OBSCURA_PATH={} is not a file",
            executable.display()
        );
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("build the test runtime");
        let options = rustscrapling_browser::ObscuraOptions::new(executable.clone());
        let launch = rustscrapling_browser::BrowserClient::launch_obscura(options);
        let client = runtime.block_on(launch).expect("Obscura must start");
        Some(Self {
            runtime,
            client: Some(client),
            executable,
        })
    }

    fn endpoint(&self) -> String {
        let running = self.client.as_ref().expect("running Obscura");
        running.cdp_endpoint().to_owned()
    }

    fn executable(&self) -> String {
        self.executable.to_string_lossy().into_owned()
    }
}

impl Drop for Obscura {
    fn drop(&mut self) {
        if let Some(client) = self.client.take() {
            let _ = self.runtime.block_on(client.shutdown());
        }
    }
}

fn skip(test: &str) {
    let mut log = std::io::stderr();
    let _ = writeln!(log, "{test}: skipped without RUSTSCRAPLING_OBSCURA_PATH");
}

/// Browser tests run one at a time: several Obscura launches in parallel on a
/// small CI runner starve each other and the browser tests of other crates.
static BROWSER_SLOT: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn browser_slot() -> std::sync::MutexGuard<'static, ()> {
    BROWSER_SLOT
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

/// Obscura cannot read or write CDP storage state; the tool must refuse with a
/// typed browser error and must not create the file.
/// The browser tools refuse a state directory that is not private (0700).
fn private_state_dir(root: &Path) -> PathBuf {
    let dir = root.join("states");
    std::fs::create_dir_all(&dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::Permissions::from_mode(0o700);
        std::fs::set_permissions(&dir, mode).unwrap();
    }
    dir
}

/// `rustscrapling session tool <name> --args <json>` in its own process.
fn run_tool(state: &Path, tool: &str, arguments: &str) -> Output {
    run_cli(
        &["daemon", "session", "tool", tool, "--args", arguments],
        state,
    )
}

// ---------------------------------------------------------------------------
// The 16 tools, exercised identically over every MCP transport.
// ---------------------------------------------------------------------------

/// Arguments for browser tools used when no browser can be launched: each one
/// must still report a typed `session_not_found`.
fn session_only_browser_arguments(tool: &str, session: &str) -> Value {
    let wait = json!({"type": "wait_time", "milliseconds": 1});
    match tool {
        "browser_fetch" => json!({"session_id": session, "url": "http://127.0.0.1:1/"}),
        "browser_evaluate" => json!({"session_id": session, "expression": "1"}),
        "browser_actions" => json!({"session_id": session, "actions": [wait]}),
        "browser_network_request" => json!({"session_id": session, "request_id": 1}),
        "browser_save_state" => json!({"session_id": session, "path": "g02-state.json"}),
        "browser_load_state" => json!({"session_id": session, "path": "g02-state.json"}),
        _ => json!({"session_id": session}),
    }
}

fn check_tool_catalog<C: Tools>(client: &mut C) {
    let mut reported = client.list_tool_names();
    let mut expected: Vec<String> = TOOL_NAMES.iter().map(|name| (*name).to_owned()).collect();
    reported.sort();
    expected.sort();
    assert_eq!(reported, expected, "tools/list must expose 19 tools");
}

fn exercise_http_and_session_tools<C: Tools>(client: &mut C, origin: &Origin) {
    let article = origin.url("/mcp-article");
    let arguments = json!({"url": &article, "extraction_type": "text"});
    let made = client.call_tool("make_request", arguments);
    assert_eq!(made["isError"], false, "{made}");
    assert_eq!(made["structuredContent"]["status"], 200, "{made}");
    let content = &made["structuredContent"]["content"][0];
    assert!(text_of(content).contains("marker /mcp-article"), "{made}");

    // Argument validation uses the advertised schema before any backend call.
    let patch = json!({"url": &article, "method": "PATCH"});
    let invalid = client.call_tool("make_request", patch);
    assert_eq!(mcp_error_kind(&invalid), "invalid_arguments", "{invalid}");
    let extra = json!({"url": &article, "unexpected": true});
    let invalid = client.call_tool("make_request", extra);
    assert_eq!(mcp_error_kind(&invalid), "invalid_arguments", "{invalid}");

    let opened = json!({"session_id": "g02-http"});
    let opened = client.call_tool("open_request_session", opened);
    assert_eq!(opened["isError"], false, "{opened}");
    assert_eq!(opened["structuredContent"]["session_type"], "static");
    let again = json!({"session_id": "g02-http"});
    let duplicated = client.call_tool("open_request_session", again);
    assert_eq!(mcp_error_kind(&duplicated), "duplicate_session");

    let request = json!({
        "session_id": "g02-http",
        "url": origin.url("/session-request"),
        "extraction_type": "text",
    });
    let sessioned = client.call_tool("session_make_request", request);
    assert_eq!(sessioned["isError"], false, "{sessioned}");
    let content = &sessioned["structuredContent"]["content"][0];
    assert!(
        text_of(content).contains("marker /session-request"),
        "{sessioned}"
    );

    let listed = client.call_tool("list_sessions", json!({}));
    assert_eq!(listed["isError"], false, "{listed}");
    let sessions = list_of(&listed["structuredContent"]["result"]);
    assert!(sessions.iter().any(|s| s["session_id"] == "g02-http"));

    let closed = json!({"session_id": "g02-http"});
    let closed = client.call_tool("close_session", closed);
    assert_eq!(closed["isError"], false, "{closed}");
    let again = json!({"session_id": "g02-http"});
    let gone = client.call_tool("close_session", again);
    assert_eq!(mcp_error_kind(&gone), "session_not_found");
}

fn exercise_browser_tools_without_browser<C: Tools>(client: &mut C, origin: &Origin) {
    let article = origin.url("/mcp-article");
    let missing = json!({
        "session_id": "g02-browser",
        "executable_path": "/nonexistent/chrome",
    });
    let open = client.call_tool("browser_open", missing);
    assert_eq!(mcp_error_kind(&open), "invalid_arguments", "{open}");
    let once = json!({"url": &article, "executable_path": "/nonexistent/chrome"});
    let fetch = client.call_tool("browser_fetch_once", once);
    assert_eq!(mcp_error_kind(&fetch), "invalid_arguments", "{fetch}");
    for tool in [
        "browser_fetch",
        "browser_extract",
        "browser_evaluate",
        "browser_actions",
        "browser_network_requests",
        "browser_network_request",
        "browser_screenshot",
        "browser_save_state",
        "browser_load_state",
    ] {
        let arguments = session_only_browser_arguments(tool, "g02-browser");
        let result = client.call_tool(tool, arguments);
        assert_eq!(mcp_error_kind(&result), "session_not_found", "{tool}");
    }
}

fn exercise_browser_tools<C: Tools>(client: &mut C, origin: &Origin, obscura: &Obscura) {
    let opened = json!({"session_id": "g02-browser", "cdp_url": obscura.endpoint()});
    let opened = client.call_tool("browser_open", opened);
    assert_eq!(opened["isError"], false, "{opened}");
    assert_eq!(opened["structuredContent"]["session_type"], "stealthy");

    let once = json!({
        "url": origin.url("/fetch-once"),
        "cdp_url": obscura.endpoint(),
        "extraction_type": "text",
        "main_content_only": false,
    });
    let once = client.call_tool("browser_fetch_once", once);
    assert_eq!(once["isError"], false, "{once}");
    let content = &once["structuredContent"]["content"][0];
    assert!(text_of(content).contains("rendered-by-js"), "{once}");

    let fetched = json!({
        "session_id": "g02-browser",
        "url": origin.url("/browser-page"),
        "extraction_type": "text",
        "main_content_only": false,
        "network_idle": true,
    });
    let fetched = client.call_tool("browser_fetch", fetched);
    assert_eq!(fetched["isError"], false, "{fetched}");
    let content = &fetched["structuredContent"]["content"][0];
    assert!(text_of(content).contains("rendered-by-js"), "{fetched}");

    let extract = json!({"session_id": "g02-browser"});
    let extracted = client.call_tool("browser_extract", extract);
    assert_eq!(extracted["isError"], false, "{extracted}");
    assert!(
        mcp_text(&extracted).contains("/browser-page"),
        "{extracted}"
    );

    let script = "document.title.length >= 0";
    let expression = json!({"session_id": "g02-browser", "expression": script});
    let evaluated = client.call_tool("browser_evaluate", expression);
    assert_eq!(evaluated["isError"], false, "{evaluated}");
    assert_eq!(mcp_text(&evaluated), "true");

    let actions = json!({
        "session_id": "g02-browser",
        "actions": [{"type": "wait_time", "milliseconds": 5}],
    });
    let actions = client.call_tool("browser_actions", actions);
    assert_eq!(actions["isError"], false, "{actions}");

    let network = json!({"session_id": "g02-browser", "include_static": true});
    let network = client.call_tool("browser_network_requests", network);
    assert_eq!(network["isError"], false, "{network}");
    let requests = list_of(&network["structuredContent"]["requests"]);
    let first = requests.first().and_then(|entry| entry["id"].as_i64());
    let lookup = json!({
        "session_id": "g02-browser",
        "request_id": first.unwrap_or(1),
        "part": "summary",
    });
    let single = client.call_tool("browser_network_request", lookup);
    match first {
        // Either a real record or a typed not_found is truthful; a record that
        // belongs to another request is not.
        None => assert_eq!(mcp_error_kind(&single), "not_found", "{single}"),
        Some(id) => {
            assert_eq!(single["isError"], false, "{single}");
            assert_eq!(single["structuredContent"]["request_id"], id);
        }
    }

    let shot = json!({"session_id": "g02-browser"});
    let shot = client.call_tool("browser_screenshot", shot);
    assert_eq!(shot["isError"], false, "{shot}");
    let blocks = list_of(&shot["content"]);
    let images = blocks.iter().filter(|b| b["type"] == "image").count();
    assert_eq!(images, 1, "{shot}");

    // Obscura has no DOMStorage domain; save/load go through
    // `Runtime.evaluate` for localStorage (D-022) and round-trip.
    let save = json!({"session_id": "g02-browser", "path": "g02-state.json"});
    let saved = client.call_tool("browser_save_state", save);
    assert_eq!(saved["isError"], false, "{saved}");
    assert_eq!(saved["structuredContent"]["saved"], true, "{saved}");
    assert_eq!(
        saved["structuredContent"]["local_storage_via"], "runtime_evaluate",
        "{saved}"
    );
    let load = json!({"session_id": "g02-browser", "path": "g02-state.json"});
    let loaded = client.call_tool("browser_load_state", load);
    assert_eq!(loaded["isError"], false, "{loaded}");

    let closed = json!({"session_id": "g02-browser"});
    let closed = client.call_tool("close_session", closed);
    assert_eq!(closed["isError"], false, "{closed}");
}

fn exercise_all_tools<C: Tools>(
    client: &mut C,
    origin: &Origin,
    state_dir: &Path,
    obscura: Option<&Obscura>,
) {
    check_tool_catalog(client);
    exercise_http_and_session_tools(client, origin);
    match obscura {
        None => exercise_browser_tools_without_browser(client, origin),
        Some(browser) => exercise_browser_tools(client, origin, browser),
    }
    // With a browser the state round-trips through a private file (D-022);
    // without one nothing may be written.
    assert_eq!(state_dir.join("g02-state.json").exists(), obscura.is_some());
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Every CLI operation that needs neither the daemon nor a browser, plus the
/// typed errors for bad input, a missing file and an absent daemon.
#[test]
fn cli_single_shot_operations_and_typed_errors() {
    let origin = Origin::new();
    let root = temp_root("cli");
    let state = root.join("daemon.json");
    let base = format!("http://{}", origin.addr);
    let host = origin.addr.split(':').next().unwrap().to_owned();

    let article = origin.url("/article");
    let got = json_ok(&run_cli(&["auto", "--tier", "http", &article], &state));
    assert_eq!(got["schema_version"], 1);
    assert_eq!(got["status"], 200);
    let text = text_of(&got["content"]["text"]);
    assert!(text.contains("marker /article"), "{got}");

    let markdown = stdout_text(&run_cli(&["auto", "--tier", "http", &article], &state));
    assert!(markdown.contains("marker /article"), "{markdown}");

    // The page is thin and fills a paragraph from a script, so `auto` renders
    // it when the deployment has a browser (Obscura or Chrome on PATH) and
    // answers over HTTP when it has none. Either way the article arrives.
    let auto = json_ok(&run_cli(&["auto", &article], &state));
    assert_eq!(auto["status"], 200);
    let auto_text = text_of(&auto["content"]["text"]);
    assert!(auto_text.contains("marker /article"), "{auto}");
    match auto["tier"].as_str() {
        Some("http") => {}
        Some("browser") => assert!(auto_text.contains("rendered-by-js"), "{auto}"),
        other => panic!("unexpected tier {other:?}: {auto}"),
    }

    let saved_path = root.join("article.json");
    let saved_arg = saved_path.to_str().unwrap();
    let receipt = run_cli(
        &["auto", "--tier", "http", &article, "--out", saved_arg],
        &state,
    );
    assert_eq!(json_ok(&receipt)["schema_version"], 1);
    let written = std::fs::read_to_string(&saved_path).unwrap();
    let saved: Value = serde_json::from_str(&written).unwrap();
    assert_eq!(saved["status"], 200, "{saved}");
    assert!(written.contains("marker /article"), "{written}");

    let echo_url = format!("{base}/echo");
    let posted = json_ok(&run_cli(
        &["auto", "--method", "POST", &echo_url, "--data", "g02"],
        &state,
    ));
    assert_eq!(posted["status"], 200);
    assert!(text_of(&posted["content"]["text"]).contains("echo g02"));
    let put = run_cli(
        &["auto", "--method", "PUT", &echo_url, "--data", "g02-put"],
        &state,
    );
    assert!(text_of(&json_ok(&put)["content"]["text"]).contains("echo g02-put"));
    let delete = run_cli(&["auto", "--method", "DELETE", &echo_url], &state);
    assert_eq!(json_ok(&delete)["status"], 200);

    let local = root.join("local.html");
    let page = "<html><body><main><article><h1>local</h1>\
<p class=\"content\">local marker</p>\
<p class=\"content\">second marker</p></article></main></body></html>";
    std::fs::write(&local, page).unwrap();
    let local_arg = local.to_str().unwrap();

    let local_md = json_ok(&run_cli(&["auto", local_arg], &state));
    assert_eq!(local_md["tier"], "local");
    let text = text_of(&local_md["content"]["text"]);
    assert!(text.contains("local marker"), "{local_md}");

    let selected = run_cli(&["select", local_arg, "--css", "h1"], &state);
    assert_eq!(list_of(&json_ok(&selected)["results"]).len(), 1);
    let by_xpath = run_cli(&["select", local_arg, "--xpath", "//p"], &state);
    assert_eq!(list_of(&json_ok(&by_xpath)["results"]).len(), 2);
    let by_text = run_cli(&["select", local_arg, "--text", "local marker"], &state);
    assert_eq!(list_of(&json_ok(&by_text)["results"]).len(), 1);
    let regex = run_cli(&["select", local_arg, "--regex", "^local marker$"], &state);
    assert_eq!(list_of(&json_ok(&regex)["results"]).len(), 1);
    let similar = run_cli(
        &["select", "similar", local_arg, "--css", "p.content"],
        &state,
    );
    assert!(!list_of(&json_ok(&similar)["results"]).is_empty());

    let no_reference = run_cli(&["select", "selector-gen", local_arg], &state);
    assert_eq!(error_kind(&no_reference), "invalid_arguments");
    let generated = run_cli(&["select", "selector-gen", local_arg, "--css", "p"], &state);
    let generated = json_ok(&generated);
    assert!(text_of(&generated["css"]).contains('p'), "{generated}");
    assert!(!text_of(&generated["xpath"]).is_empty(), "{generated}");

    let storage = root.join("adaptive.db");
    let storage_arg = storage.to_str().unwrap();
    let save = select_with_storage(&state, local_arg, storage_arg);
    json_ok(&save);
    let relocated = relocate_from_storage(&state, local_arg, storage_arg);
    assert_eq!(list_of(&relocated["results"]).len(), 1);

    let extracted = root.join("extract.md");
    let extracted_arg = extracted.to_str().unwrap();
    let receipt = run_cli(&["extract", "get", &article, extracted_arg], &state);
    assert_eq!(json_ok(&receipt)["status"], 200);
    let written = std::fs::read_to_string(&extracted).unwrap();
    assert!(written.contains("marker /article"), "{written}");

    let posted = root.join("extract-post.txt");
    let posted_arg = posted.to_str().unwrap();
    let echo = echo_url.as_str();
    let extract = ["extract", "post", echo, posted_arg, "--data", "g02-extract"];
    let receipt = json_ok(&run_cli(&extract, &state));
    assert_eq!(receipt["schema_version"], 1);
    let written = std::fs::read_to_string(&posted).unwrap();
    assert!(written.contains("echo g02-extract"), "{written}");

    let script = format!("get {base}/shell-page");
    let shell = stdout_text(&run_cli(&["shell", "-c", &script], &state));
    let first = shell.lines().next().unwrap_or_default();
    let summary: Value = serde_json::from_str(first).expect("shell JSON line");
    assert_eq!(summary["status"], 200);
    assert_eq!(summary["source"], "http");

    let spec = root.join("crawl.toml");
    let crawldir = root.join("crawldata");
    let spec_text = format!(
        "start_urls = [\"{base}/crawl-1\"]\nallowed_domains = [\"{host}\"]\n\
crawldir = \"{}\"\nmax_pages = 1\nmax_depth = 1\nconcurrency = 2\n\
obey_robots = true\n",
        crawldir.display()
    );
    std::fs::write(&spec, spec_text).unwrap();
    let crawl_out = root.join("crawl.ndjson");
    let spec_arg = spec.to_str().unwrap();
    let crawl_arg = crawl_out.to_str().unwrap();
    let crawl = ["crawl", spec_arg, "--out", crawl_arg];
    let crawled = run_cli(&crawl, &state);
    assert!(
        crawled.status.success(),
        "{}",
        String::from_utf8_lossy(&crawled.stderr)
    );
    assert!(crawled.stdout.is_empty(), "crawl writes to --out only");
    let entries: Vec<Value> = std::fs::read_to_string(&crawl_out)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["status"], 200);
    assert!(origin.hits() >= 10, "origin saw {} hits", origin.hits());

    // Typed errors on the same path.
    let missing = root.join("missing.html");
    let missing_arg = missing.to_str().unwrap();
    let zero = run_cli(
        &["auto", "--tier", "http", &article, "--timeout", "0"],
        &state,
    );
    assert_eq!(error_kind(&zero), "invalid_request");
    let absent = run_cli(&["select", missing_arg], &state);
    assert_eq!(error_kind(&absent), "io");
    let bad_parser = run_cli(&["select", local_arg, "--parser", "bogus"], &state);
    assert_eq!(error_kind(&bad_parser), "parse");
    let no_selector = run_cli(&["select", local_arg], &state);
    assert_eq!(error_kind(&no_selector), "invalid_arguments");
    let not_found = run_cli(&["auto", "--tier", "http", &origin.url("/missing")], &state);
    assert_eq!(error_kind(&not_found), "source_http");
    let network = run_cli(&["daemon", "network", "search"], &state);
    assert_eq!(error_kind(&network), "not_running");
    let session = run_cli(&["daemon", "session", "list"], &state);
    assert_eq!(error_kind(&session), "not_running");
    let install = run_cli(&["install", "--sha256", "zz"], &state);
    assert_eq!(error_kind(&install), "invalid_arguments");
    let unauthenticated = Command::new(binary())
        .args(["mcp", "--http", "--port", "0"])
        .env_remove("SCRAPLING_MCP_AUTH_TOKEN")
        .output()
        .unwrap();
    assert_eq!(error_kind(&unauthenticated), "invalid_arguments");

    std::fs::remove_dir_all(root).unwrap();
}

/// Saves an element under an id into an explicit SQLite storage file.
fn select_with_storage(state: &Path, target: &str, storage: &str) -> Output {
    run_cli(
        &[
            "select",
            target,
            "--css",
            "h1",
            "--id",
            "g02",
            "--auto-save",
            "--storage-file",
            storage,
        ],
        state,
    )
}

/// Relocates the element saved by `select_with_storage` in another process.
fn relocate_from_storage(state: &Path, target: &str, storage: &str) -> Value {
    let relocated = run_cli(
        &[
            "select",
            "relocate",
            target,
            "--id",
            "g02",
            "--storage-file",
            storage,
        ],
        state,
    );
    json_ok(&relocated)
}

/// Browser acquisition through the CLI itself with the same Obscura the MCP
/// tests attach to, plus the typed error for a browser that cannot start.
#[test]
fn cli_browser_tier_commands_use_obscura() {
    let _slot = browser_slot();
    let Some(browser) = Obscura::start() else {
        skip("cli_browser_tier_commands_use_obscura");
        return;
    };
    let origin = Origin::new();
    let root = temp_root("cli-browser");
    let state = root.join("daemon.json");
    let page = origin.url("/cli-browser");
    let executable = browser.executable();

    let fetched = run_cli(
        &[
            "auto",
            "--tier",
            "browser",
            &page,
            "--obscura-path",
            &executable,
        ],
        &state,
    );
    let fetched = json_ok(&fetched);
    assert_eq!(fetched["status"], 200, "{fetched}");
    assert_eq!(fetched["tier"], "browser");
    assert!(text_of(&fetched["content"]["text"]).contains("rendered-by-js"));

    let stealth = run_cli(
        &[
            "auto",
            "--tier",
            "stealth",
            &page,
            "--obscura-path",
            &executable,
        ],
        &state,
    );
    let stealth = json_ok(&stealth);
    assert_eq!(stealth["tier"], "browser");
    assert!(text_of(&stealth["content"]["text"]).contains("rendered-by-js"));

    let broken = run_cli(
        &[
            "auto",
            "--tier",
            "browser",
            &page,
            "--obscura-path",
            "/missing",
        ],
        &state,
    );
    // An engine that cannot start is `unavailable` (D-041).
    assert_eq!(error_kind(&broken), "unavailable");

    std::fs::remove_dir_all(root).unwrap();
}

/// The daemon-hosted HTTP session tools, daemon-scoped request history, daemon
/// lifecycle, and the abnormal paths: wrong token, stale state, restart.
#[test]
fn daemon_ipc_operations_and_restart_are_typed() {
    let origin = Origin::new();
    let root = temp_root("daemon");
    let state = root.join("private").join("daemon.json");
    let daemon = start_daemon(&state);

    let before = daemon_requests(&state);
    let article = origin.url("/daemon-article");
    let got = json_ok(&run_cli(&["auto", "--tier", "http", &article], &state));
    assert_eq!(got["status"], 200);
    let auto = json_ok(&run_cli(&["auto", &article], &state));
    assert_eq!(auto["status"], 200);
    let markdown = json_ok(&run_cli(&["auto", &article], &state));
    assert_eq!(markdown["status"], 200);
    assert!(daemon_requests(&state) >= before + 3);

    let echo = origin.url("/echo");
    let posted = run_cli(
        &["auto", "--method", "POST", &echo, "--data", "g02"],
        &state,
    );
    assert_eq!(json_ok(&posted)["status"], 200);

    // The browser tier through the daemon: without a per-request browser
    // option the daemon owns the browser (`RUSTSCRAPLING_OBSCURA_PATH` in CI,
    // or a system Chrome/Obscura binary if installed on the host).
    let page = origin.url("/daemon-browser-tier");
    let fetched = run_cli(&["auto", "--tier", "browser", &page], &state);
    if std::env::var_os("RUSTSCRAPLING_OBSCURA_PATH").is_some() || fetched.status.success() {
        let fetched = json_ok(&fetched);
        assert_eq!(fetched["tier"], "browser", "{fetched}");
        assert_eq!(fetched["status"], 200, "{fetched}");
        let rendered = text_of(&fetched["content"]["text"]);
        assert!(rendered.contains("rendered-by-js"), "{fetched}");
    } else {
        // No browser at all is a typed error, never a fabricated page.
        let kind = error_kind(&fetched);
        assert_eq!(kind, "unavailable");
    }

    let search = run_cli(&["daemon", "network", "search", "--limit", "5"], &state);
    let search = json_ok(&search);
    assert_eq!(search["network"]["source"], "daemon_fetch");
    assert_eq!(search["network"]["in_memory"], true);
    let records = list_of(&search["network"]["records"]);
    assert!(!records.is_empty(), "{search}");

    // A named HTTP session opened in one process, used from the others.
    let open_named = ["daemon", "session", "open", "--http", "--session-id", "g02"];
    let opened = json_ok(&run_cli(&open_named, &state));
    assert_eq!(opened["tool"], "open_request_session");
    assert_eq!(opened["result"]["session_type"], "static");
    let duplicate = run_cli(&open_named, &state);
    assert_eq!(error_kind(&duplicate), "duplicate_session");
    let fresh_list = json_ok(&run_cli(&["daemon", "session", "list"], &state));
    assert_eq!(list_of(&fresh_list["result"]["result"]).len(), 1);

    let request = origin.url("/session-request");
    let sessioned = ["daemon", "session", "request", "g02", request.as_str()];
    let sessioned = json_ok(&run_cli(&sessioned, &state));
    assert_eq!(sessioned["result"]["status"], 200);
    let content = &sessioned["result"]["content"][0];
    assert!(text_of(content).contains("marker /session-request"));

    let tool_args = json!({"url": &article, "extraction_type": "text"}).to_string();
    let missing_url = run_cli(&["daemon", "session", "tool", "make_request"], &state);
    assert_eq!(error_kind(&missing_url), "invalid_arguments");
    let made = json_ok(&run_tool(&state, "make_request", &tool_args));
    assert_eq!(made["result"]["status"], 200);

    let args = json!({"session_id": "g02-http"}).to_string();
    let second = json_ok(&run_tool(&state, "open_request_session", &args));
    assert_eq!(second["result"]["session_type"], "static");
    let via = json!({"session_id": "g02-http", "url": &request}).to_string();
    let via_session = run_tool(&state, "session_make_request", &via);
    assert_eq!(json_ok(&via_session)["result"]["status"], 200);
    json_ok(&run_cli(
        &["daemon", "session", "close", "g02-http"],
        &state,
    ));
    let listed = json_ok(&run_cli(&["daemon", "session", "list"], &state));
    assert_eq!(list_of(&listed["result"]["result"]).len(), 1);
    json_ok(&run_cli(&["daemon", "session", "close", "g02"], &state));
    let gone = run_cli(&["daemon", "session", "close", "g02"], &state);
    assert_eq!(error_kind(&gone), "session_not_found");

    // Typed tool, argument and session errors over the same authenticated IPC.
    let unknown = run_cli(&["daemon", "session", "tool", "not_a_tool"], &state);
    assert_eq!(error_kind(&unknown), "invalid_request");
    let not_object = run_cli(&["daemon", "session", "tool", "list_sessions"], &state);
    assert_eq!(json_ok(&not_object)["result"]["result"], json!([]));
    let bad_args = run_tool(&state, "list_sessions", "[1]");
    assert_eq!(error_kind(&bad_args), "invalid_arguments");
    let no_session = run_tool(&state, "browser_extract", "{\"session_id\":\"x\"}");
    assert_eq!(error_kind(&no_session), "session_not_found");

    // A tampered token is refused everywhere and never leaks into output.
    let private = std::fs::read_to_string(&state).unwrap();
    let token = text_of(&serde_json::from_str::<Value>(&private).unwrap()["token"]);
    let tampered = private.replace(&token, &"0".repeat(64));
    std::fs::write(&state, tampered).unwrap();
    let denied = run_cli(&["daemon", "session", "list"], &state);
    let denied_status = run_cli(&["daemon", "status"], &state);
    let denied_get = run_cli(&["auto", "--tier", "http", &article], &state);
    std::fs::write(&state, &private).unwrap();
    assert_eq!(error_kind(&denied), "unauthorized");
    assert_eq!(error_kind(&denied_status), "unauthorized");
    assert_eq!(error_kind(&denied_get), "unauthorized");
    for refused in [&denied, &denied_status, &denied_get] {
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(!stderr.contains(&token));
    }
    assert!(daemon_requests(&state) >= before + 3);

    // Restart: the state file of a stopped daemon means "no daemon" (never a
    // silent fallback or an invented session), and once its process is gone
    // `start` reclaims the file instead of needing a manual delete.
    let stale = private.clone();
    stop_daemon(&state);
    let stopped = run_cli(&["daemon", "session", "list"], &state);
    assert_eq!(error_kind(&stopped), "not_running");
    let stopped = run_cli(&["daemon", "status"], &state);
    assert_eq!(error_kind(&stopped), "not_running");
    std::fs::write(&state, &stale).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let restarting = run_cli(&["daemon", "session", "list"], &state);
    assert_eq!(error_kind(&restarting), "not_running");
    wait_for_daemon_exit(&serde_json::from_str::<Value>(&stale).unwrap());
    let restarted = start_daemon(&state);
    let fresh = json_ok(&run_cli(&["daemon", "session", "list"], &state));
    assert_eq!(list_of(&fresh["result"]["result"]).len(), 0);
    let fetched = json_ok(&run_cli(&["auto", "--tier", "http", &article], &state));
    assert_eq!(fetched["status"], 200);

    drop(restarted);
    drop(daemon);
    wait_for_state_gone(&state);
    std::fs::remove_dir_all(root).unwrap();
}

/// Browser session tools hosted by the daemon and driven from separate CLI
/// processes (session open/fetch/tool/close), with Obscura as the browser.
#[test]
fn daemon_hosts_browser_session_tools() {
    let _slot = browser_slot();
    let Some(browser) = Obscura::start() else {
        skip("daemon_hosts_browser_session_tools");
        return;
    };
    let origin = Origin::new();
    let root = temp_root("daemon-browser");
    let state = root.join("private").join("daemon.json");
    let daemon = start_daemon(&state);
    let endpoint = browser.endpoint();

    let open = [
        "daemon",
        "session",
        "open",
        "--session-id",
        "tab",
        "--cdp-url",
        endpoint.as_str(),
    ];
    let opened = json_ok(&run_cli(&open, &state));
    assert_eq!(opened["result"]["session_type"], "stealthy");

    let page = origin.url("/daemon-browser");
    let fetched = run_cli(&["daemon", "session", "fetch", "tab", &page], &state);
    let fetched = json_ok(&fetched);
    assert_eq!(fetched["result"]["status"], 200);
    let content = &fetched["result"]["content"][0];
    assert!(text_of(content).contains("rendered-by-js"), "{fetched}");

    let missing_session = run_cli(&["daemon", "session", "tool", "browser_extract"], &state);
    assert_eq!(error_kind(&missing_session), "invalid_arguments");
    let extract_args = "{\"session_id\":\"tab\"}";
    let extracted = json_ok(&run_tool(&state, "browser_extract", extract_args));
    let snapshot = text_of(&extracted["result"][0]["text"]);
    assert!(snapshot.contains("/daemon-browser"), "{extracted}");

    let script = "document.title.length >= 0";
    let evaluate = json!({"session_id": "tab", "expression": script}).to_string();
    let evaluated = json_ok(&run_tool(&state, "browser_evaluate", &evaluate));
    assert_eq!(text_of(&evaluated["result"][0]["text"]), "true");

    let actions = json!({
        "session_id": "tab",
        "actions": [{"type": "wait_time", "milliseconds": 5}],
    })
    .to_string();
    json_ok(&run_tool(&state, "browser_actions", &actions));

    let network = json!({"session_id": "tab", "include_static": true}).to_string();
    let network = json_ok(&run_tool(&state, "browser_network_requests", &network));
    let requests = list_of(&network["result"]["requests"]);
    let first = requests.first().and_then(|entry| entry["id"].as_i64());
    let lookup = json!({"session_id": "tab", "request_id": first.unwrap_or(1)});
    let single = run_tool(&state, "browser_network_request", &lookup.to_string());
    match first {
        None => assert_eq!(error_kind(&single), "not_found"),
        Some(id) => {
            let single = json_ok(&single);
            assert_eq!(single["result"]["request_id"], id);
        }
    }

    let shot = json_ok(&run_tool(&state, "browser_screenshot", extract_args));
    assert_eq!(shot["result"][0]["type"], "image", "{shot}");

    // Obscura has no DOMStorage domain; the save falls back to
    // `Runtime.evaluate` for localStorage (D-022) and says so.
    let save = json_ok(&run_cli(
        &["daemon", "session", "save-state", "tab", "g02.json"],
        &state,
    ));
    assert_eq!(save["result"]["saved"], true, "{save}");
    assert_eq!(
        save["result"]["local_storage_via"], "runtime_evaluate",
        "{save}"
    );

    json_ok(&run_cli(&["daemon", "session", "close", "tab"], &state));
    let closed = json_ok(&run_cli(&["daemon", "session", "list"], &state));
    assert_eq!(list_of(&closed["result"]["result"]).len(), 0);

    drop(daemon);
    wait_for_state_gone(&state);
    std::fs::remove_dir_all(root).unwrap();
}

/// All 16 tools over MCP stdio: a real `rustscrapling mcp` process.
#[test]
fn mcp_stdio_serves_all_tools() {
    let _slot = browser_slot();
    let browser = Obscura::start();
    let origin = Origin::new();
    let root = temp_root("stdio");
    let state_dir = private_state_dir(&root);
    let mut client = StdioMcp::start(&state_dir);
    exercise_all_tools(&mut client, &origin, &state_dir, browser.as_ref());
    drop(client);

    // An unknown tool is a JSON-RPC error, not a tool result.
    let mut probe = StdioMcp::start(&state_dir);
    let unknown = json!({"name": "not_a_tool", "arguments": {}});
    let reply = probe.request("tools/call", unknown);
    assert!(reply["error"]["code"].as_i64().unwrap() < 0, "{reply}");
    drop(probe);
    std::fs::remove_dir_all(root).unwrap();
}

/// All 16 tools over streamable HTTP, including authentication, host checking
/// and MCP session handling.
#[test]
fn mcp_http_serves_all_tools_and_rejects_bad_auth() {
    let _slot = browser_slot();
    let browser = Obscura::start();
    let origin = Origin::new();
    let root = temp_root("http");
    let state_dir = private_state_dir(&root);
    let mut client = HttpMcp::start(&state_dir);

    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 9,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "g02-auth", "version": "1.0"},
        },
    });
    let address = client.address.clone();
    let token = client.token.clone();
    let (status, _, _) = http_exchange(&address, &address, None, None, &initialize);
    assert_eq!(status, 401);
    let wrong = http_exchange(&address, &address, Some("wrong"), None, &initialize);
    assert_eq!(wrong.0, 401);
    let headers = wrong.1;
    assert!(headers.contains("www-authenticate: bearer"), "{headers}");
    let rebound = http_exchange(&address, "evil.example", Some(&token), None, &initialize);
    assert_eq!(rebound.0, 403);

    exercise_all_tools(&mut client, &origin, &state_dir, browser.as_ref());
    drop(client);
    std::fs::remove_dir_all(root).unwrap();
}

/// Eight clients in parallel against one daemon: no crosstalk, no deadlock and
/// no descriptor growth. The counters are written to the real stderr so the
/// concurrency evidence stays in the CI log (libtest swallows `println!`).
#[test]
fn concurrent_clients_share_one_daemon_without_crosstalk() {
    const CLIENTS: usize = 8;
    let origin = Origin::new();
    let root = temp_root("concurrent");
    let state = root.join("private").join("daemon.json");
    let daemon = start_daemon(&state);
    let opened = run_cli(&["daemon", "session", "open", "--http"], &state);
    let opened = json_ok(&opened);
    assert_eq!(opened["result"]["session_type"], "static");
    let listed = json_ok(&run_cli(&["daemon", "session", "list"], &state));
    let sessions = list_of(&listed["result"]["result"]);
    let shared = text_of(&sessions[0]["session_id"]);

    let status = daemon_status(&state);
    let pid = status["daemon"]["status"]["pid"].as_u64().unwrap_or(0);
    let before = status["daemon"]["status"]["requests"].as_u64().unwrap_or(0);
    let fds_before = open_fd_count(pid);
    let started = Instant::now();

    let mut threads = Vec::new();
    for index in 0..CLIENTS {
        let state = state.clone();
        let addr = origin.addr.clone();
        let shared = shared.clone();
        threads.push(std::thread::spawn(move || {
            let marker = format!("/unique/plain-{index}");
            let url = format!("http://{addr}{marker}");
            let fetched = json_ok(&run_cli(&["auto", "--tier", "http", &url], &state));
            assert_eq!(fetched["status"], 200);
            let text = text_of(&fetched["content"]["text"]);
            assert!(text.contains(&marker), "plain {index}: {fetched}");

            let marker = format!("/unique/session-{index}");
            let url = format!("http://{addr}{marker}");
            let sessioned = run_cli(&["daemon", "session", "request", &shared, &url], &state);
            let sessioned = json_ok(&sessioned);
            assert_eq!(sessioned["result"]["status"], 200);
            let text = text_of(&sessioned["result"]["content"][0]);
            assert!(text.contains(&marker), "session {index}: {sessioned}");

            let marker = format!("/unique/tool-{index}");
            let url = format!("http://{addr}{marker}");
            let arguments = json!({"url": url, "extraction_type": "text"});
            let arguments = arguments.to_string();
            let tool = json_ok(&run_tool(&state, "make_request", &arguments));
            assert_eq!(tool["result"]["status"], 200);
            let text = text_of(&tool["result"]["content"][0]);
            assert!(text.contains(&marker), "tool {index}: {tool}");

            let marker = format!("/unique/tier-{index}");
            let url = format!("http://{addr}{marker}");
            let auto = json_ok(&run_cli(&["auto", &url], &state));
            assert_eq!(auto["status"], 200);
            let text = text_of(&auto["content"]["text"]);
            assert!(text.contains(&marker), "auto {index}: {auto}");
        }));
    }
    for thread in threads {
        thread.join().expect("a concurrent client panicked");
    }
    let elapsed = started.elapsed();

    let status = daemon_status(&state);
    let requests = status["daemon"]["status"]["requests"].as_u64().unwrap_or(0);
    let fds_after = open_fd_count(pid);
    let operations = CLIENTS * 4;
    let expected = before + (CLIENTS * 2) as u64;
    assert!(requests >= expected, "{requests} requests after {before}");
    if let (Some(before), Some(after)) = (fds_before, fds_after) {
        let limit = before + CLIENTS;
        assert!(after <= limit, "descriptor growth: {before} -> {after}");
    }
    assert!(elapsed < Duration::from_secs(180), "took {elapsed:?}");
    let mut log = std::io::stderr();
    let _ = writeln!(
        log,
        "[G-02 concurrency] clients={CLIENTS} operations={operations} errors=0 \
elapsed={elapsed:?} daemon_requests={requests} fds={fds_before:?}->{fds_after:?}"
    );
    drop(daemon);
    wait_for_state_gone(&state);
    std::fs::remove_dir_all(root).unwrap();
}
