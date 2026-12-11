//! `rustscrapling extract` versus the pinned upstream `scrapling extract`
//! (fixtures/oracle/extract_cli, recorded by oracle/extract_cli_oracle.py
//! against the same pages and echo endpoint served here).
use serde_json::Value;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn header(head: &str, name: &str) -> String {
    head.lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name)
                .then(|| value.trim().to_owned())
        })
        .unwrap_or_default()
}

/// Same behaviour as the oracle's Python handler.
fn serve() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let pages = root().join("fixtures/extraction");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let pages = pages.clone();
            std::thread::spawn(move || {
                let mut data = Vec::new();
                let mut buffer = [0u8; 8192];
                let (head, body) = loop {
                    let n = stream.read(&mut buffer).unwrap_or(0);
                    data.extend_from_slice(&buffer[..n]);
                    let text = String::from_utf8_lossy(&data).to_string();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let length: usize =
                            header(&text[..end], "content-length").parse().unwrap_or(0);
                        if data.len() >= end + 4 + length || n == 0 {
                            break (text[..end].to_owned(), text[end + 4..].to_owned());
                        }
                    }
                    if n == 0 {
                        break (text, String::new());
                    }
                };
                let mut request_line = head.lines().next().unwrap_or_default().split_whitespace();
                let method = request_line.next().unwrap_or_default().to_owned();
                let path = request_line.next().unwrap_or("/").to_owned();
                let page = if path.starts_with("/echo") {
                    Some(format!(
                        "<html><body><main><h1>Echo</h1><p id=m>{method}</p><p id=p>{path}</p>\
                         <p id=t>{}</p><p id=b>{body}</p><p id=c>{}</p><p id=x>{}</p></main></body></html>",
                        header(&head, "content-type"),
                        header(&head, "cookie"),
                        header(&head, "x-test")
                    ))
                } else {
                    let nohidden = path.starts_with("/nohidden/");
                    let name = path.trim_start_matches("/nohidden").trim_start_matches('/');
                    std::fs::read_to_string(pages.join(name)).ok().map(|html| {
                        if nohidden {
                            let start = html.find("<p hidden>").unwrap();
                            let end = start + html[start..].find("</p>").unwrap() + 4;
                            format!("{}{}", &html[..start], &html[end..])
                        } else {
                            html
                        }
                    })
                };
                let response = match page {
                    Some(page) => format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
                        page.len()
                    ),
                    None => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
                };
                let _ = stream.write_all(response.as_bytes());
            });
        }
    });
    base
}

#[test]
fn extract_matches_pinned_upstream_cli_outputs() {
    let expected: Value = serde_json::from_str(
        &std::fs::read_to_string(root().join("fixtures/oracle/extract_cli/expected.json")).unwrap(),
    )
    .unwrap();
    let base = serve();
    let dir = std::env::temp_dir().join(format!("rs-extract-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut mismatches = Vec::new();
    for (name, case) in expected.as_object().unwrap() {
        let out = dir.join(name).to_string_lossy().into_owned();
        let args: Vec<String> = case["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| {
                a.as_str()
                    .unwrap()
                    .replace("{base}", &base)
                    .replace("{out}", &out)
            })
            .collect();
        let output = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
            .arg("extract")
            .args(&args)
            .env("NO_PROXY", "127.0.0.1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
        let written = std::fs::read_to_string(&args[2]).unwrap();
        assert_eq!(receipt["saved_to"].as_str().unwrap(), args[2]);
        if written != case["content"].as_str().unwrap() {
            mismatches.push(format!(
                "{name}:\n--- upstream\n{}\n--- rust\n{written}",
                case["content"].as_str().unwrap()
            ));
        }
    }
    std::fs::remove_dir_all(&dir).ok();
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n\n"));
}

#[test]
fn extract_rejects_unknown_extensions_and_bodies_on_get_without_writing() {
    let dir = std::env::temp_dir().join(format!("rs-extract-neg-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (args, kind) in [
        (
            vec!["get", "http://127.0.0.1:9/", "out.pdf"],
            "invalid_arguments",
        ),
        (
            vec!["get", "http://127.0.0.1:9/", "out.md", "--json", "{}"],
            "invalid_arguments",
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
            .arg("extract")
            .args(&args)
            .current_dir(&dir)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["error"]["kind"], kind, "{args:?}");
    }
    // --block-ads and --dns-over-https are implemented, so neither may be
    // refused before the browser is reached: whatever fails here (no Chrome in
    // this job), it is not the option. The applied domain set is checked by the
    // browser crate tests, the launch switch by
    // extract_fetch_passes_the_dns_over_https_launch_flag.
    for option in ["--block-ads", "--dns-over-https"] {
        let output = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
            .arg("extract")
            .args(["fetch", "http://127.0.0.1:9/", "out.md", option])
            .env("SCRAPLING_EXECUTABLE_PATH", "/nonexistent/block-ads-chrome")
            .current_dir(&dir)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{option}");
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_ne!(error["error"]["kind"], "unsupported", "{option}: {error}");
    }
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        0,
        "no file written"
    );
    std::fs::remove_dir_all(dir).ok();
}

/// Real Chrome (opt-in): `extract fetch` renders JavaScript and honours
/// --css-selector/--ai-targeted like upstream StealthyFetcher + Convertor.
#[test]
#[ignore = "requires Chrome; set RUSTSCRAPLING_CHROME_FOR_TESTING"]
fn extract_fetch_renders_javascript_with_real_chrome() {
    let chrome = std::env::var("RUSTSCRAPLING_CHROME_FOR_TESTING")
        .expect("set RUSTSCRAPLING_CHROME_FOR_TESTING");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buffer = [0u8; 4096];
            let _ = stream.read(&mut buffer);
            let page = "<html><body><main><ul id=list></ul></main><script>for (const n of ['alpha','beta']) { const li = document.createElement('li'); li.textContent = n; document.getElementById('list').appendChild(li); }</script></body></html>";
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}", page.len());
        }
    });
    let dir = std::env::temp_dir().join(format!("rs-extract-fetch-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("items.txt");
    let output = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
        .args([
            "extract",
            "fetch",
            &format!("http://127.0.0.1:{port}/"),
            out.to_str().unwrap(),
            "-s",
            "li",
            "--ai-targeted",
            "--executable-path",
            &chrome,
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "alphabeta");
    std::fs::remove_dir_all(dir).ok();
}

/// Write a stand-in browser that records the argument vector it was launched
/// with and exits, so the launch switches of a real Chrome run are observable
/// without one. `read_debugging_endpoint` sees the exit and reports a typed
/// browser failure, which is the failure this test expects.
#[cfg(unix)]
fn recording_browser(dir: &std::path::Path, name: &str) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let log = dir.join(format!("{name}.argv"));
    let script = dir.join(format!("{name}.sh"));
    let escaped = log.to_string_lossy().replace('\'', r"'\''");
    std::fs::write(
        &script,
        format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{escaped}'\nexit 0\n"),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    (script, log)
}

/// Upstream `--dns-over-https` is the Chromium launch switch
/// `--dns-over-https-templates=https://cloudflare-dns.com/dns-query`
/// (`_base.py`), not a fetch option: the CLI must put it in the browser's
/// argument vector, and only when the flag is given.
#[cfg(unix)]
#[test]
fn extract_fetch_passes_the_dns_over_https_launch_flag() {
    let dir = std::env::temp_dir().join(format!("rs-extract-doh-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let flag = "--dns-over-https-templates=https://cloudflare-dns.com/dns-query";
    for (name, given, expected) in [("on", true, true), ("off", false, false)] {
        let (browser, log) = recording_browser(&dir, name);
        let out = dir.join(format!("{name}.md"));
        let mut args = vec![
            "extract".to_owned(),
            "fetch".to_owned(),
            "http://127.0.0.1:9/".to_owned(),
            out.to_str().unwrap().to_owned(),
            "--executable-path".to_owned(),
            browser.to_string_lossy().into_owned(),
            "--headless".to_owned(),
        ];
        if given {
            args.push("--dns-over-https".to_owned());
        }
        let output = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
            .args(&args)
            .output()
            .unwrap();
        // The stand-in browser never opens a CDP port, so the fetch fails; the
        // argument vector it recorded is the point of the test.
        assert_eq!(
            output.status.code(),
            Some(1),
            "{name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let argv = std::fs::read_to_string(&log).unwrap_or_else(|error| {
            panic!("{name}: the browser never ran ({error})");
        });
        assert_eq!(
            argv.lines().any(|arg| arg == flag),
            expected,
            "{name}: {argv}"
        );
        assert!(!out.exists(), "{name} wrote a file");
    }
    std::fs::remove_dir_all(dir).ok();
}

/// Real Chrome (opt-in): the DoH launch switch must not break a launch, so the
/// same localhost page still renders with `--dns-over-https`. Cloudflare DoH
/// needs no reachable network here: the page is an IP literal.
#[test]
#[ignore = "requires Chrome; set RUSTSCRAPLING_CHROME_FOR_TESTING"]
fn extract_fetch_accepts_dns_over_https_with_real_chrome() {
    let chrome = std::env::var("RUSTSCRAPLING_CHROME_FOR_TESTING")
        .expect("set RUSTSCRAPLING_CHROME_FOR_TESTING");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buffer = [0u8; 4096];
            let _ = stream.read(&mut buffer);
            let page = "<html><body><main><p id=probe>DoH launch</p></main></body></html>";
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}", page.len());
        }
    });
    let dir = std::env::temp_dir().join(format!("rs-extract-doh-chrome-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("probe.txt");
    let output = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
        .args([
            "extract",
            "fetch",
            &format!("http://127.0.0.1:{port}/"),
            out.to_str().unwrap(),
            "--dns-over-https",
            "--executable-path",
            &chrome,
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "DoH launch");
    std::fs::remove_dir_all(dir).ok();
}

// ---------------------------------------------------------------------------
// `--solve-cloudflare`, without a browser.
//
// Upstream `extract fetch` forwards `solve_cloudflare` to `StealthyFetcher`,
// whose `fetch` runs `_cloudflare_solver(page)` after the page is stable and
// raises the request timeout to 60 s (`StealthConfig.__post_init__`). The CLI
// therefore has to put the flag into `browser_fetch`, and the MCP executor has
// to run the browser crate's solver — a flag that is accepted but not connected
// would report a challenge page as a success.
//
// The test below drives the real `rustscrapling extract fetch` binary against a
// stand-in Chrome that reports a loopback CDP endpoint. The CDP server is
// scripted: it serves a Cloudflare interstitial for the first `DOM.getOuterHTML`
// and an ordinary page afterwards, and records every CDP method. A solved run
// writes the ordinary page; an unflagged run is a typed `blocked` error, never
// a saved challenge page.

#[cfg(unix)]
const CHALLENGE_PAGE: &str = "<html><head><title>Just a moment...</title></head><body>\
<div id=\"cf-chl-widget\"><p>Verifying you are human</p></div>\
<script>window._cf_chl_opt={};window.__cf={cType: 'managed'};</script></body></html>";

#[cfg(unix)]
const CLEARED_PAGE: &str = "<html><head><title>Cleared</title></head><body><main>\
<h1>Cleared page</h1><p>the challenge was solved</p></main></body></html>";

/// RFC 6455 `Sec-WebSocket-Accept` for a client key.
#[cfg(unix)]
fn websocket_accept(key: &str) -> String {
    let mut data = key.as_bytes().to_vec();
    data.extend_from_slice(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    base64(&sha1(&data))
}

#[cfg(unix)]
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut state: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for block in message.chunks(64) {
        let mut words = [0u32; 80];
        for (index, word) in block.chunks(4).enumerate() {
            words[index] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for index in 16..80 {
            words[index] =
                (words[index - 3] ^ words[index - 8] ^ words[index - 14] ^ words[index - 16])
                    .rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = state;
        for (index, word) in words.iter().enumerate() {
            let (mixed, constant) = match index {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(mixed)
                .wrapping_add(e)
                .wrapping_add(constant)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        for (slot, value) in state.iter_mut().zip([a, b, c, d, e]) {
            *slot = slot.wrapping_add(value);
        }
    }
    let mut digest = [0u8; 20];
    for (index, word) in state.iter().enumerate() {
        digest[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    digest
}

#[cfg(unix)]
fn base64(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::new();
    for chunk in data.chunks(3) {
        let bytes = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let packed = (u32::from(bytes[0]) << 16) | (u32::from(bytes[1]) << 8) | u32::from(bytes[2]);
        for index in 0..4 {
            if index <= chunk.len() {
                let value = (packed >> (18 - 6 * index)) & 0x3f;
                encoded.push(ALPHABET[value as usize] as char);
            } else {
                encoded.push('=');
            }
        }
    }
    encoded
}

/// One unmasked server frame holding a complete message.
#[cfg(unix)]
fn write_frame<W: Write>(writer: &mut W, opcode: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut frame = Vec::with_capacity(payload.len() + 10);
    frame.push(0x80 | opcode);
    if payload.len() < 126 {
        frame.push(payload.len() as u8);
    } else {
        frame.push(126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    }
    frame.extend_from_slice(payload);
    writer.write_all(&frame)?;
    writer.flush()
}

/// One client frame. `tokio-tungstenite` always masks and never fragments the
/// short CDP messages this test sends.
#[cfg(unix)]
fn read_frame<R: Read>(reader: &mut R) -> Option<(u8, Vec<u8>)> {
    let mut head = [0u8; 2];
    reader.read_exact(&mut head).ok()?;
    let opcode = head[0] & 0x0f;
    let masked = head[1] & 0x80 != 0;
    let mut length = u64::from(head[1] & 0x7f);
    if length == 126 {
        let mut wide = [0u8; 2];
        reader.read_exact(&mut wide).ok()?;
        length = u64::from(u16::from_be_bytes(wide));
    } else if length == 127 {
        let mut wide = [0u8; 8];
        reader.read_exact(&mut wide).ok()?;
        length = u64::from_be_bytes(wide);
    }
    if length > 1 << 20 {
        return None;
    }
    let mut mask = [0u8; 4];
    if masked {
        reader.read_exact(&mut mask).ok()?;
    }
    let mut payload = vec![0u8; usize::try_from(length).ok()?];
    reader.read_exact(&mut payload).ok()?;
    if masked {
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
    }
    Some((opcode, payload))
}

/// Answer one CDP connection: the commands the CLI's browser path sends, the
/// Cloudflare page on the first `DOM.getOuterHTML`, and the settled page after.
#[cfg(unix)]
fn serve_cdp(
    stream: std::net::TcpStream,
    log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    page_action: String,
) {
    use std::io::BufRead;
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = std::io::BufReader::new(stream);
    let mut key = String::new();
    loop {
        let mut line = String::new();
        if reader
            .read_line(&mut line)
            .map(|read| read == 0)
            .unwrap_or(true)
        {
            return;
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("sec-websocket-key") {
                key = value.trim().to_owned();
            }
        }
    }
    if key.is_empty() {
        return;
    }
    let accept = websocket_accept(&key);
    let handshake = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    if writer
        .write_all(handshake.as_bytes())
        .and_then(|()| writer.flush())
        .is_err()
    {
        return;
    }
    let mut navigated = String::from("about:blank");
    let mut document_reads = 0usize;
    while let Some((opcode, payload)) = read_frame(&mut reader) {
        match opcode {
            0x8 => {
                let _ = write_frame(&mut writer, 0x8, &[]);
                return;
            }
            0x9 => {
                let _ = write_frame(&mut writer, 0xa, &payload);
                continue;
            }
            // Only text frames carry CDP messages here.
            0x1 => {}
            _ => continue,
        }
        let Ok(message) = serde_json::from_slice::<Value>(&payload) else {
            return;
        };
        let Some(method) = message["method"].as_str().map(str::to_owned) else {
            continue;
        };
        // The browser path calls JS for three different reasons: the solver
        // measures the widget, a `wait_selector` counts matches, and the
        // solver's page-stability wait reads `document.readyState`. Tag the
        // last two so the test can tell them from the widget measurement.
        let declaration = message["params"]["functionDeclaration"]
            .as_str()
            .unwrap_or_default();
        let query = method == "Runtime.callFunctionOn" && declaration.contains("__rsx.query");
        let ready_state =
            method == "Runtime.callFunctionOn" && declaration.contains("document.readyState");
        let entry = if query {
            format!("{method}(query)")
        } else if ready_state {
            format!("{method}(readyState)")
        } else {
            method.clone()
        };
        log.lock().expect("CDP log").push(entry);
        let url = message["params"]["url"].as_str().unwrap_or_default();
        let result = match method.as_str() {
            "Target.createTarget" => serde_json::json!({"targetId": "mock-tab"}),
            "Target.attachToTarget" => serde_json::json!({"sessionId": "mock-session"}),
            "Browser.getVersion" => serde_json::json!({
                "protocolVersion": "1.3",
                "product": "Chrome/140.0.0.0",
                "revision": "@mock",
                "userAgent": "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/140.0.0.0 Safari/537.36",
                "jsVersion": "14.0"
            }),
            "Page.navigate" => {
                navigated = url.to_owned();
                serde_json::json!({"frameId": "mock-tab", "loaderId": "nav-loader"})
            }
            // The challenge mounts its Turnstile widget as a child frame whose
            // `<iframe>` element sits at (120, 240).
            "Page.getFrameTree" => serde_json::json!({"frameTree": {
                "frame": {"id": "mock-tab", "loaderId": "nav-loader", "url": navigated.clone()},
                "childFrames": [{"frame": {"id": "mock-widget",
                    "url": "https://challenges.cloudflare.com/cdn-cgi/challenge-platform/h/b/turnstile/if/ov2/"}}]
            }}),
            "DOM.getFrameOwner" => serde_json::json!({"backendNodeId": 42, "nodeId": 0}),
            "DOM.getBoxModel" => serde_json::json!({"model": {
                "width": 300, "height": 65,
                "border": [120.0, 240.0, 420.0, 240.0, 420.0, 305.0, 120.0, 305.0]
            }}),
            "DOM.getDocument" => serde_json::json!({"root": {
                "nodeId": 1, "backendNodeId": 1, "nodeType": 9, "nodeName": "#document",
                "localName": "", "nodeValue": ""
            }}),
            "DOM.getOuterHTML" => {
                document_reads += 1;
                let html = if document_reads == 1 {
                    CHALLENGE_PAGE
                } else {
                    page_action.as_str()
                };
                serde_json::json!({"outerHTML": html})
            }
            "Page.createIsolatedWorld" => serde_json::json!({"executionContextId": 7}),
            "Runtime.evaluate" => {
                serde_json::json!({"result": {"type": "string", "value": "complete"}})
            }
            // A `wait_selector` count sees exactly one match; the stability
            // wait reads a finished document.
            "Runtime.callFunctionOn" => {
                let value = if query {
                    serde_json::json!([1, true])
                } else if ready_state {
                    serde_json::json!("complete")
                } else {
                    serde_json::Value::Null
                };
                serde_json::json!({"result": {"type": "object", "value": value}})
            }
            "DOM.querySelector" => serde_json::json!({"nodeId": 7}),
            "Page.getLayoutMetrics" => serde_json::json!({
                "cssContentSize": {"width": 1280.0, "height": 960.0},
                "cssLayoutViewport": {
                    "pageX": 0.0, "pageY": 0.0, "clientWidth": 1280.0, "clientHeight": 960.0
                }
            }),
            _ => serde_json::json!({}),
        };
        let response = serde_json::json!({"id": message["id"], "result": result});
        if write_frame(&mut writer, 0x1, response.to_string().as_bytes()).is_err() {
            return;
        }
        if method != "Page.navigate" {
            continue;
        }
        for event in [
            serde_json::json!({"method": "Page.frameNavigated", "sessionId": "mock-session",
                "params": {"frame": {"id": "mock-tab", "loaderId": "nav-loader",
                    "url": navigated.clone()}}}),
            serde_json::json!({"method": "Page.lifecycleEvent", "sessionId": "mock-session",
                "params": {"frameId": "mock-tab", "loaderId": "nav-loader", "name": "commit"}}),
            serde_json::json!({"method": "Page.loadEventFired", "sessionId": "mock-session",
                "params": {"timestamp": 0}}),
            serde_json::json!({"method": "Page.lifecycleEvent", "sessionId": "mock-session",
                "params": {"frameId": "mock-tab", "loaderId": "nav-loader", "name": "load"}}),
            serde_json::json!({"method": "Page.lifecycleEvent", "sessionId": "mock-session",
                "params": {"frameId": "mock-tab", "loaderId": "nav-loader",
                    "name": "DOMContentLoaded"}}),
            serde_json::json!({"method": "Page.lifecycleEvent", "sessionId": "mock-session",
                "params": {"frameId": "mock-tab", "loaderId": "nav-loader",
                    "name": "networkIdle"}}),
        ] {
            if write_frame(&mut writer, 0x1, event.to_string().as_bytes()).is_err() {
                return;
            }
        }
    }
}

/// A CDP endpoint for one `extract fetch` run, plus the method log.
#[cfg(unix)]
fn mock_cdp(page_action: &str) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a mock CDP port");
    let port = listener.local_addr().unwrap().port();
    let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let shared = std::sync::Arc::clone(&log);
    let page_action = page_action.to_owned();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let log = std::sync::Arc::clone(&shared);
            let page_action = page_action.clone();
            std::thread::spawn(move || serve_cdp(stream, log, page_action));
        }
    });
    (port, log)
}

/// A stand-in browser: it writes the CDP endpoint where Chrome writes
/// `DevToolsActivePort` and stays alive until the CLI kills it.
#[cfg(unix)]
fn stand_in_browser(dir: &std::path::Path, port: u16) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join("stand-in-browser.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             profile=''\n\
             for arg in \"$@\"; do\n\
               case \"$arg\" in\n\
                 --user-data-dir=*) profile=\"${{arg#--user-data-dir=}}\" ;;\n\
               esac\n\
             done\n\
             [ -n \"$profile\" ] || exit 2\n\
             printf '%s\\n%s\\n' '{port}' '/devtools/browser/mock' > \"$profile/DevToolsActivePort\"\n\
             exec sleep 600\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

#[cfg(unix)]
#[test]
fn the_mock_websocket_handshake_matches_rfc6455() {
    // The example from RFC 6455 section 1.3.
    assert_eq!(
        websocket_accept("dGhlIHNhbXBsZSBub25jZQ=="),
        "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
    );
}

#[cfg(unix)]
#[test]
fn extract_fetch_solve_cloudflare_runs_the_browser_solver() {
    let dir = std::env::temp_dir().join(format!("rs-extract-cf-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (port, log) = mock_cdp(CLEARED_PAGE);
    let browser = stand_in_browser(&dir, port);
    let url = "http://127.0.0.1:9/";
    let run = |name: &str, flags: &[&str]| {
        log.lock().unwrap().clear();
        let out = dir.join(format!("{name}.html"));
        let mut args = vec![
            "extract".to_owned(),
            "fetch".to_owned(),
            url.to_owned(),
            out.to_string_lossy().into_owned(),
            "--executable-path".to_owned(),
            browser.to_string_lossy().into_owned(),
            "--headless".to_owned(),
        ];
        args.extend(flags.iter().map(|flag| (*flag).to_owned()));
        let output = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
            .args(&args)
            .output()
            .unwrap();
        let methods = log.lock().unwrap().clone();
        (out, output, methods)
    };
    let count = |methods: &[String], method: &str| {
        methods
            .iter()
            .filter(|seen| seen.as_str() == method)
            .count()
    };

    // With the flag the solver clears the interstitial, so the settled page is
    // what the command saves.
    let (solved, output, methods) = run("solved", &["--solve-cloudflare"]);
    assert!(
        output.status.success(),
        "stderr: {}\nCDP: {methods:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let solved = std::fs::read_to_string(&solved).unwrap();
    assert!(solved.contains("Cleared page"), "{solved}");
    assert!(!solved.contains("Verifying you are human"), "{solved}");
    assert!(
        count(&methods, "DOM.getFrameOwner") >= 1
            && count(&methods, "Input.dispatchMouseEvent") >= 2,
        "the browser-layer solver never ran: {methods:?}"
    );
    assert!(
        count(&methods, "DOM.getOuterHTML") >= 2,
        "the solver did not re-read the document: {methods:?}"
    );

    // Upstream solves before `wait_selector`, so the caller's selector is waited
    // for on the settled page. The solver's click therefore precedes the first
    // selector query, and the run still saves the ordinary page.
    let (waited, output, methods) = run(
        "selector",
        &["--solve-cloudflare", "--wait-selector", "#probe"],
    );
    assert!(
        output.status.success(),
        "stderr: {}\nCDP: {methods:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(std::fs::read_to_string(&waited)
        .unwrap()
        .contains("Cleared page"));
    let solved_at = methods
        .iter()
        .position(|seen| seen == "Input.dispatchMouseEvent")
        .unwrap_or_else(|| panic!("the solver never clicked: {methods:?}"));
    let waited_at = methods
        .iter()
        .position(|seen| seen == "Runtime.callFunctionOn(query)")
        .unwrap_or_else(|| panic!("--wait-selector never ran: {methods:?}"));
    assert!(
        solved_at < waited_at,
        "the selector was waited for on the challenge page: {methods:?}"
    );

    // Without the flag the challenge page is a typed refusal, never a success.
    let unflagged: [(&str, &[&str]); 2] =
        [("default", &[]), ("no-solve", &["--no-solve-cloudflare"])];
    for (name, flags) in unflagged {
        let (out, output, methods) = run(name, flags);
        assert_eq!(
            output.status.code(),
            Some(4),
            "{name}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["error"]["kind"], "blocked", "{name}: {error}");
        assert!(!out.exists(), "{name} wrote a file");
        assert_eq!(
            count(&methods, "Page.createIsolatedWorld"),
            0,
            "{name}: the solver ran without the flag: {methods:?}"
        );
        assert_eq!(
            count(&methods, "Input.dispatchMouseEvent"),
            0,
            "{name}: the solver clicked without the flag: {methods:?}"
        );
        assert_eq!(
            count(&methods, "DOM.getOuterHTML"),
            1,
            "{name}: unexpected extra document reads: {methods:?}"
        );
    }
    std::fs::remove_dir_all(dir).ok();
}

/// Real Chrome (opt-in): `--solve-cloudflare` must not disturb an ordinary page.
/// Upstream runs `_cloudflare_solver` only when a challenge is present, so a
/// plain document is returned unchanged.
#[test]
#[ignore = "requires Chrome; set RUSTSCRAPLING_CHROME_FOR_TESTING"]
fn extract_fetch_solve_cloudflare_returns_an_ordinary_page_with_real_chrome() {
    let chrome = std::env::var("RUSTSCRAPLING_CHROME_FOR_TESTING")
        .expect("set RUSTSCRAPLING_CHROME_FOR_TESTING");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buffer = [0u8; 4096];
            let _ = stream.read(&mut buffer);
            let page = "<html><body><main><p id=probe>ordinary page</p></main></body></html>";
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}", page.len());
        }
    });
    let dir = std::env::temp_dir().join(format!("rs-extract-cf-chrome-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("ordinary.txt");
    let output = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
        .args([
            "extract",
            "fetch",
            &format!("http://127.0.0.1:{port}/"),
            out.to_str().unwrap(),
            "--solve-cloudflare",
            "--executable-path",
            &chrome,
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "ordinary page");
    std::fs::remove_dir_all(dir).ok();
}

/// Real Chrome (opt-in): an interstitial that never clears is a typed
/// `blocked` error from the solver itself — the challenge page is never saved
/// and the flag never turns a failure into a success. `--solve-cloudflare`
/// gives up after the upstream three solve passes, each with the 10 s
/// clearance wait, so this test takes ~35 s.
#[test]
#[ignore = "requires Chrome; set RUSTSCRAPLING_CHROME_FOR_TESTING"]
fn extract_fetch_solve_cloudflare_reports_an_unsolved_challenge_with_real_chrome() {
    let chrome = std::env::var("RUSTSCRAPLING_CHROME_FOR_TESTING")
        .expect("set RUSTSCRAPLING_CHROME_FOR_TESTING");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buffer = [0u8; 4096];
            let _ = stream.read(&mut buffer);
            let page = "<html><head><title>Just a moment...</title></head><body>\
                        <p>Verifying you are human</p>\
                        <script>window._cf_chl_opt={};window.__cf={cType: 'managed'};</script>\
                        </body></html>";
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}", page.len());
        }
    });
    let dir = std::env::temp_dir().join(format!("rs-extract-cf-stuck-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("stuck.html");
    let output = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
        .args([
            "extract",
            "fetch",
            &format!("http://127.0.0.1:{port}/"),
            out.to_str().unwrap(),
            "--solve-cloudflare",
            "--timeout",
            "5000",
            "--executable-path",
            &chrome,
        ])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(4),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["kind"], "blocked", "{error}");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("not cleared"),
        "the browser-layer solver did not run: {error}"
    );
    assert!(!out.exists(), "the challenge page was saved");
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn extract_accepts_output_flag_and_rejects_positional_conflict() {
    let base = serve();
    let dir = std::env::temp_dir().join(format!("rs-extract-outflag-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let echo_url = format!("{base}/echo");

    // 1. `-o` short flag on `extract get`
    let short_out = dir.join("short.html");
    let output = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
        .args([
            "extract",
            "get",
            &echo_url,
            "-o",
            short_out.to_str().unwrap(),
        ])
        .env("NO_PROXY", "127.0.0.1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["saved_to"], short_out.to_str().unwrap());
    let short_html = std::fs::read_to_string(&short_out).unwrap();
    assert!(
        short_html.contains("<h1>Echo</h1>") && short_html.contains("GET"),
        "unexpected html: {short_html}"
    );

    // 2. `--output` long flag on `extract get`
    let long_out = dir.join("long.md");
    let output = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
        .args([
            "extract",
            "get",
            &echo_url,
            "--output",
            long_out.to_str().unwrap(),
        ])
        .env("NO_PROXY", "127.0.0.1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["saved_to"], long_out.to_str().unwrap());
    assert!(std::fs::read_to_string(&long_out).unwrap().contains("Echo"));

    // 3. `-o` short flag on `extract post`
    let post_out = dir.join("post.txt");
    let output = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
        .args([
            "extract",
            "post",
            &echo_url,
            "-o",
            post_out.to_str().unwrap(),
            "-d",
            "a=1",
        ])
        .env("NO_PROXY", "127.0.0.1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(std::fs::read_to_string(&post_out).unwrap().contains("POST"));

    // 4. Conflict: both positional output file and `-o` / `--output` -> rc=2 without writing
    for flag in ["-o", "--output"] {
        let pos_file = dir.join(format!(
            "conflict-pos-{}.html",
            flag.trim_start_matches('-')
        ));
        let flag_file = dir.join(format!(
            "conflict-flag-{}.html",
            flag.trim_start_matches('-')
        ));
        let output = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
            .args([
                "extract",
                "get",
                &echo_url,
                pos_file.to_str().unwrap(),
                flag,
                flag_file.to_str().unwrap(),
            ])
            .env("NO_PROXY", "127.0.0.1")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "flag={flag}");
        let err: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(err["error"]["kind"], "invalid_arguments", "{err}");
        assert!(
            err["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("both"),
            "{err}"
        );
        assert_eq!(
            err["error"]["suggested_command"],
            format!("rustscrapling extract get {echo_url} <OUTPUT_FILE>"),
            "{err}"
        );
        assert!(!pos_file.exists(), "positional file must not be written");
        assert!(!flag_file.exists(), "flag file must not be written");
    }

    // 5. Missing both positional output and `-o`/`--output` -> rc=2 with suggested_command
    let missing = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
        .args(["extract", "get", &echo_url])
        .env("NO_PROXY", "127.0.0.1")
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(2));
    let err: Value = serde_json::from_slice(&missing.stderr).unwrap();
    assert_eq!(err["error"]["kind"], "invalid_arguments", "{err}");
    assert_eq!(
        err["error"]["suggested_command"],
        format!("rustscrapling extract get {echo_url} <OUTPUT_FILE>"),
        "{err}"
    );

    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn extract_rc2_parse_errors_emit_suggested_command_and_usage() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");

    // 1. Missing subcommand: `extract <URL> -o out.html`
    let missing_sub = Command::new(bin)
        .args(["extract", "https://example.com/page", "-o", "out.html"])
        .output()
        .unwrap();
    assert_eq!(missing_sub.status.code(), Some(2));
    let err: Value = serde_json::from_slice(&missing_sub.stderr).unwrap();
    assert_eq!(err["schema_version"], 1);
    assert_eq!(err["error"]["kind"], "invalid_arguments", "{err}");
    assert_eq!(err["error"]["suggested_action"], "fix_arguments", "{err}");
    assert!(
        err["error"]["hint"]
            .as_str()
            .unwrap_or_default()
            .contains("extract get <URL> <OUTPUT_FILE>"),
        "{err}"
    );
    assert_eq!(
        err["error"]["suggested_command"],
        "rustscrapling extract get https://example.com/page <OUTPUT_FILE>",
        "{err}"
    );

    // 2. Secret-bearing URL in missing-subcommand invocation is sanitized
    let secret_sub = Command::new(bin)
        .args([
            "extract",
            "https://user:s3cr3t@example.com/p?token=tok123",
            "-o",
            "out.html",
        ])
        .output()
        .unwrap();
    assert_eq!(secret_sub.status.code(), Some(2));
    let err: Value = serde_json::from_slice(&secret_sub.stderr).unwrap();
    assert_eq!(
        err["error"]["suggested_command"],
        "rustscrapling extract get https://example.com/p <OUTPUT_FILE>",
        "{err}"
    );

    // 3. Missing URL on `extract get` and `extract fetch`
    let missing_url = Command::new(bin).args(["extract", "get"]).output().unwrap();
    assert_eq!(missing_url.status.code(), Some(2));
    let err: Value = serde_json::from_slice(&missing_url.stderr).unwrap();
    assert_eq!(err["error"]["kind"], "invalid_arguments", "{err}");
    assert_eq!(
        err["error"]["suggested_command"], "rustscrapling extract get <URL> <OUTPUT_FILE>",
        "{err}"
    );

    let missing_fetch_url = Command::new(bin)
        .args(["extract", "fetch", "--output", "out.md"])
        .output()
        .unwrap();
    assert_eq!(missing_fetch_url.status.code(), Some(2));
    let err: Value = serde_json::from_slice(&missing_fetch_url.stderr).unwrap();
    assert_eq!(err["error"]["kind"], "invalid_arguments", "{err}");
    assert_eq!(
        err["error"]["suggested_command"], "rustscrapling extract fetch <URL> <OUTPUT_FILE>",
        "{err}"
    );
}
