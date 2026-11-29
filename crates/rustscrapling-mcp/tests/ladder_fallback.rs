//! The MCP browser lane is Obscura with Chrome behind it (`BrowserLadder`'s
//! policy in `rustscrapling-fetch`). A primary that cannot start must be
//! recorded in the fetch result's `protocol` field as `fallback=chrome`, and
//! the session must continue on the fallback engine.
//!
//! The primary is a regular file that is not executable, so `obscura serve`
//! cannot start: the failure is immediate and never a timing race.
use std::io::{BufRead, BufReader, Lines, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};

fn article() -> String {
    let prose = "The ladder keeps the page arriving when Obscura cannot serve it. ".repeat(10);
    format!(
        "<!doctype html><html><head><title>Ladder fixture</title></head>\
         <body><main><article><h1>Ladder fixture</h1><p>{prose}</p></article></main></body></html>"
    )
}

fn serve() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut buffer = [0u8; 4096];
            let received = stream.read(&mut buffer).unwrap_or(0);
            let request = String::from_utf8_lossy(&buffer[..received]);
            let body = if request.starts_with("GET /article ") {
                article()
            } else {
                String::new()
            };
            let status = if body.is_empty() {
                "404 Not Found"
            } else {
                "200 OK"
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    port
}

fn chrome() -> Option<PathBuf> {
    for var in [
        "RUSTSCRAPLING_CHROME_PATH",
        "SCRAPLING_EXECUTABLE_PATH",
        "RUSTSCRAPLING_CHROME_FOR_TESTING",
    ] {
        if let Some(path) = std::env::var_os(var)
            .map(PathBuf::from)
            .filter(|path| path.is_file())
        {
            return Some(path);
        }
    }
    if let Some(installed) = rustscrapling_browser::installed::installed_chrome() {
        return Some(installed);
    }
    [
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
        "/opt/google/chrome/chrome",
    ]
    .iter()
    .map(PathBuf::from)
    .find(|path| path.is_file())
}

/// A newline-delimited stdio MCP client that waits for each response, because
/// rmcp dispatches buffered requests concurrently and `browser_fetch` may run
/// before `browser_open` registered its session.
struct Mcp {
    child: Child,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
    next_id: u64,
}

impl Mcp {
    fn start(envs: &[(&str, &Path)]) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rustscrapling-mcp"));
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (key, value) in envs {
            command.env(key, value);
        }
        let mut child = command.spawn().expect("start the MCP server");
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = BufReader::new(child.stdout.take().expect("piped stdout")).lines();
        let mut mcp = Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        };
        mcp.request(
            "initialize",
            json!({"protocolVersion":"2025-06-18","capabilities":{},
                   "clientInfo":{"name":"ladder-test","version":"1"}}),
        );
        let notification =
            json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}});
        writeln!(mcp.stdin, "{notification}").expect("write the initialized notification");
        mcp.stdin.flush().ok();
        mcp
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let message = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        writeln!(self.stdin, "{message}").expect("write a JSON-RPC request");
        self.stdin.flush().ok();
        loop {
            let line = self
                .stdout
                .next()
                .expect("the server answered")
                .expect("read stdout");
            let value: Value = serde_json::from_str(&line).expect("stdout is JSON-RPC");
            if value["id"] == id {
                return value;
            }
        }
    }

    fn tool(&mut self, name: &str, arguments: Value) -> Value {
        self.request("tools/call", json!({"name":name,"arguments":arguments}))
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn a_primary_that_cannot_start_falls_back_to_chrome() {
    let Some(chrome) = chrome() else {
        eprintln!("Chrome not available; MCP ladder fallback E2E skipped");
        return;
    };
    let port = serve();
    let url = format!("http://127.0.0.1:{port}/article");
    let root = std::env::temp_dir().join(format!("rs-mcp-ladder-{}", std::process::id()));
    std::fs::create_dir_all(&root).expect("create the fixture directory");
    let stub = root.join("obscura-stub");
    std::fs::write(&stub, b"this is not an executable").expect("write the stub");
    let mut mcp = Mcp::start(&[
        ("RUSTSCRAPLING_OBSCURA_PATH", stub.as_path()),
        ("RUSTSCRAPLING_CHROME_PATH", chrome.as_path()),
    ]);
    // No `executable_path` and no `cdp_url`: the default Obscura + Chrome lane.
    let opened = mcp.tool("browser_open", json!({"session_id":"ladder"}));
    assert_eq!(opened["result"]["isError"], false, "{opened}");
    let fetched = mcp.tool(
        "browser_fetch",
        json!({"session_id":"ladder","url":url,"extraction_type":"text",
               "main_content_only":false}),
    );
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(fetched["result"]["isError"], false, "{fetched}");
    let structured = &fetched["result"]["structuredContent"];
    let protocol = structured["protocol"].as_str().unwrap_or_default();
    assert!(protocol.contains("fallback=chrome"), "{structured}");
    assert!(protocol.contains("reason=unavailable"), "{structured}");
    let content = structured["content"][0].as_str().unwrap_or_default();
    assert!(content.contains("Ladder fixture"), "{structured}");
}
