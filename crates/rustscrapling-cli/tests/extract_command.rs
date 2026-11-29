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
        assert_eq!(output.status.code(), Some(1), "{args:?}");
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
        assert_eq!(output.status.code(), Some(1), "{option}");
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
