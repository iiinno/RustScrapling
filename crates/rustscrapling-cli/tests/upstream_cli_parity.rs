//! Pinned upstream `scrapling.cli`, `scrapling.integrations.scrapy` and
//! `scrapling.core.utils._utils` (Scrapling v0.5) against the Rust CLI.
//!
//! Command-level cases run the built binary in a separate process, which is
//! the only way to see exit codes and the file/stream contracts; the
//! library-level cases (text cleaning, flattening, response conversion) use
//! the same crates the binary links. Expected values come from the pinned
//! upstream sources and tests, not from guesses. Only loopback servers are
//! used; nothing here installs or downloads anything.
//!
//! Upstream tests ported here:
//!   * `tests/cli/test_cli.py` (main/shell/extract/install/mcp)
//!   * `tests/integrations/test_scrapy.py` (`convert_response` field mapping)
//!   * `tests/parser/test_parser_advanced.py` (`TextHandler.clean`)

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use rustscrapling_dom::libxml_backend::{parse_html, CompatOptions};
use rustscrapling_fetch::{FetchResponse, FetchTier};
use rustscrapling_select::public_selector::Selectors;
use rustscrapling_select::text_search::clean_spaces;
use rustscrapling_select::{RegexOptions, RegexPattern, Selector};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_rustscrapling");

fn run(args: &[&str]) -> (i32, String, String) {
    let output = Command::new(BIN)
        .args(args)
        .env("NO_PROXY", "127.0.0.1")
        .output()
        .unwrap();
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// The typed `{"schema_version":1,"error":{...}}` envelope on stderr.
fn error_envelope(stderr: &str) -> Value {
    let last = stderr.lines().last().unwrap_or_default();
    serde_json::from_str(last).unwrap_or_else(|_| panic!("not a typed error envelope: {stderr}"))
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

/// Echoes method, target, body, cookie, `X-Test` and content type into a page
/// shaped like `fixtures/oracle/extract_cli`'s `/echo` endpoint.
fn serve_echo() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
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
                let page = format!(
                    "<html><body><main><h1>Echo</h1><p id=m>{method}</p><p id=p>{path}</p>\
                     <p id=b>{body}</p><p id=c>{}</p><p id=x>{}</p><p id=ct>{}</p></main></body></html>",
                    header(&head, "cookie"),
                    header(&head, "x-test"),
                    header(&head, "content-type"),
                );
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
                    page.len()
                );
                let _ = stream.write_all(response.as_bytes());
            });
        }
    });
    base
}

fn tempdir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rs-cli-parity-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

// ------------------------------------------------------------------ main

/// Upstream `main` (cli.py): a click group with `version_option`, whose
/// subcommands are `install`, `shell`, `extract` and `mcp`. Running the group
/// without a subcommand prints its help and exits 0; an unknown command is a
/// usage error (exit 2).
#[test]
fn cli_main_group_prints_help_and_usage_errors_like_upstream() {
    let (code, stdout, stderr) = run(&["--version"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(
        stdout.contains(env!("CARGO_PKG_VERSION")),
        "version output: {stdout}"
    );

    let (code, stdout, stderr) = run(&[]);
    assert_eq!(code, 0, "{stderr}");
    for command in ["extract", "install", "mcp", "shell"] {
        assert!(
            stdout.contains(command),
            "help is missing {command}: {stdout}"
        );
    }

    let (code, stdout, stderr) = run(&["--help"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("Usage"), "{stdout}");

    let (code, _, stderr) = run(&["no-such-command"]);
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("no-such-command"), "{stderr}");
}

/// Upstream `extract` (cli.py): the click group of `get`, `post`, `put`,
/// `delete` and `fetch`; it prints its help and exits 0 with no subcommand.
#[test]
fn cli_extract_group_prints_its_help_without_a_subcommand() {
    let (code, stdout, stderr) = run(&["extract"]);
    assert_eq!(code, 0, "{stderr}");
    for command in ["get", "post", "put", "delete", "fetch"] {
        assert!(
            stdout.contains(command),
            "help is missing {command}: {stdout}"
        );
    }

    let (code, _, stderr) = run(&["extract", "no-such-command"]);
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("no-such-command"), "{stderr}");
}

// --------------------------------------------------------------- install

/// Upstream `install` (cli.py): `-f/--force` reinstalls and the command is a
/// no-op ("The dependencies are already installed") otherwise. The Rust
/// command keeps the flag and reports the plan before any side effect.
#[test]
fn cli_install_keeps_the_upstream_force_flag_and_reports_a_plan() {
    let dir = tempdir("install");
    let path = dir.to_str().unwrap().to_owned();
    for flag in [None, Some("-f"), Some("--force")] {
        let mut args = vec!["install", "--dry-run", "--dir", path.as_str()];
        if let Some(flag) = flag {
            args.push(flag);
        }
        let (code, stdout, stderr) = run(&args);
        assert_eq!(code, 0, "{args:?}: {stderr}");
        let plan: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
        assert!(plan["dry_run"].as_bool().unwrap_or(false), "{plan}");
        assert_eq!(plan["checksum_source"], "pinned", "{plan}");
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            0,
            "no side effects"
        );
    }

    let (code, stdout, stderr) = run(&["install", "--help"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("--force"), "{stdout}");
    std::fs::remove_dir_all(dir).ok();
}

// -------------------------------------------------------------------- mcp

fn post(address: &str, host: &str, token: Option<&str>, body: &Value) -> (u16, String) {
    let payload = body.to_string();
    let mut stream = std::net::TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(20)))
        .unwrap();
    let mut request = format!(
        "POST /mcp HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\n\
         Accept: application/json, text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n",
        payload.len()
    );
    if let Some(token) = token {
        request.push_str(&format!("Authorization: Bearer {token}\r\n"));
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
        .unwrap();
    (status, body.to_owned())
}

/// Serves `mcp --http` on a free port and returns the process plus its address.
fn serve_mcp(extra: &[&str]) -> (std::process::Child, String) {
    let mut command = Command::new(BIN);
    command
        .args(["mcp", "--http", "--port", "0"])
        .args(extra.iter().copied());
    command
        .env_remove("SCRAPLING_MCP_AUTH_TOKEN")
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    for _ in 0..10 {
        let mut line = String::new();
        if stderr.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        if let Some(url) = line
            .split_whitespace()
            .find(|word| word.starts_with("http://"))
        {
            let address = url
                .trim_start_matches("http://")
                .trim_end_matches("/mcp")
                .to_owned();
            // Keep the pipe open and drained: a closed stderr would make the
            // server's own progress lines fail.
            std::thread::spawn(move || {
                let mut sink = String::new();
                while stderr.read_line(&mut sink).unwrap_or(0) > 0 {
                    sink.clear();
                }
            });
            return (child, address);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!("the MCP server never reported its address");
}

/// Upstream `mcp` (cli.py): `--no-auth` serves the streamable-http transport
/// without a token (`allow_unauthenticated=True`), and every `--allowed-host`
/// is enforced against the `Host` header.
#[test]
fn cli_mcp_http_honours_no_auth_and_allowed_hosts() {
    let initialize = serde_json::json!({
        "jsonrpc":"2.0","id":1,"method":"initialize",
        "params":{"protocolVersion":"2025-06-18","capabilities":{},
                  "clientInfo":{"name":"cli-parity","version":"1"}}
    });

    let (mut open, address) = serve_mcp(&["--no-auth"]);
    let (status, body) = post(&address, &address, None, &initialize);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("protocolVersion"), "{body}");
    let _ = open.kill();
    let _ = open.wait();

    let (mut guarded, address) = serve_mcp(&[
        "--no-auth",
        "--allowed-host",
        "mcp.example.com:8000",
        "--allowed-host",
        "other.example:8000",
    ]);
    // Both listed hosts are accepted by the parser; the real Host is not one
    // of them, so the request is refused (DNS-rebinding protection).
    let (status, body) = post(&address, &address, None, &initialize);
    assert_eq!(status, 403, "{body}");
    let _ = guarded.kill();
    let _ = guarded.wait();
}

// ------------------------------------------------------------------ shell

/// Upstream `shell` (cli.py): `-c/--code` evaluates and exits, `-L/--loglevel`
/// accepts debug/info/warning/error/critical/fatal, case-insensitively.
#[test]
fn cli_shell_runs_code_and_accepts_upstream_loglevels() {
    let levels = [
        "debug", "info", "warning", "error", "critical", "fatal", "DEBUG", "Warning",
    ];
    for level in levels {
        let (code, stdout, stderr) = run(&["shell", "-L", level, "-c", "help"]);
        assert_eq!(code, 0, "{level}: {stderr}");
        assert!(stdout.contains("fetch"), "{level}: {stdout}");
    }

    let (code, _, stderr) = run(&["shell", "--loglevel", "error", "-c", "help"]);
    assert_eq!(code, 0, "{stderr}");

    // click's Choice rejects unknown levels with a usage error (exit 2).
    let (code, _, stderr) = run(&["shell", "-L", "verbose", "-c", "help"]);
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("debug"), "{stderr}");
}

// ---------------------------------------------------------------- extract

/// `%Y-%m-%d %H:%M:%S` for a Unix timestamp read as UTC. Kept here so the
/// expectation does not come from the code under test.
fn utc_stamp(seconds: i64) -> String {
    let (days, rest) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}",
        rest / 3_600,
        (rest % 3_600) / 60,
        rest % 60
    )
}

/// Upstream `setup_logger()` formats `asctime` with `logging.Formatter`, which
/// renders `record.created` through `time.localtime`; the offset therefore
/// comes from the process's zone (`TZ` on Unix). Both cases use POSIX zone
/// strings (`STDoffset`, no DST), so the expectation needs no zoneinfo data. A
/// timestamp pinned to UTC cannot satisfy either zone.
#[test]
fn cli_logger_asctime_follows_the_process_time_zone() {
    let base = serve_echo();
    let dir = tempdir("asctime-tz");
    let url = format!("{base}/echo");
    for (tz, offset) in [("XXX-9", 9 * 3_600_i64), ("XXX+5", -5 * 3_600)] {
        let out = dir.join(format!("asctime-{offset}.txt"));
        let out_arg = out.to_str().expect("temporary path is UTF-8");
        let url_arg: &str = &url;
        let before = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let output = Command::new(BIN)
            .args(["extract", "get", url_arg, out_arg])
            .env("NO_PROXY", "127.0.0.1")
            .env("TZ", tz)
            .output()
            .unwrap();
        let after = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(0), "TZ={tz}: {stderr}");
        let stamp = stderr
            .lines()
            .find(|line| line.contains(" INFO: Content successfully saved to '"))
            .and_then(|line| line.strip_prefix('['))
            .and_then(|rest| rest.split_once(']'))
            .map(|(stamp, _)| stamp.to_owned())
            .unwrap_or_else(|| panic!("no timestamped INFO line for TZ={tz}: {stderr}"));
        let local: Vec<String> = (before..=after + 1)
            .map(|second| utc_stamp(second + offset))
            .collect();
        assert!(
            local.contains(&stamp),
            "TZ={tz} rendered {stamp}, expected one of {local:?}"
        );
        let utc: Vec<String> = (before..=after + 1).map(utc_stamp).collect();
        assert!(
            !utc.contains(&stamp),
            "TZ={tz} rendered the UTC time {stamp} instead of local time"
        );
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// Upstream `get` (cli.py): `-H/--headers`, `--cookies`, `-p/--params` and
/// `-s/--css-selector` reach the request and the saved file; the command logs
/// `Content successfully saved to '<path>'` through the logger at INFO.
#[test]
fn cli_get_sends_headers_cookies_and_params() {
    let base = serve_echo();
    let dir = tempdir("get");
    let out = dir.join("page.txt");
    let out_text = out.to_str().unwrap().to_owned();
    let url = format!("{base}/echo");
    let (code, _, stderr) = run(&[
        "extract",
        "get",
        &url,
        &out_text,
        "-H",
        "X-Test: yes",
        "--cookies",
        "sid=abc",
        "-p",
        "page=1",
        "-s",
        "#x",
    ]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(std::fs::read_to_string(&out).unwrap().trim(), "yes");
    // Upstream `__Request_and_Save` logs the saved path at INFO.
    let log_line = stderr
        .lines()
        .find(|line| line.contains("INFO: Content successfully saved to '"))
        .unwrap_or_else(|| panic!("no INFO save line: {stderr}"))
        .to_owned();
    assert!(log_line.starts_with('['), "{log_line}");
    assert!(
        log_line.contains(&out_text) || log_line.contains("page.txt"),
        "{log_line}"
    );

    let cases = [("#m", "GET"), ("#p", "/echo?page=1"), ("#c", "sid=abc")];
    for (index, (selector, expected)) in cases.into_iter().enumerate() {
        let target = dir.join(format!("{index}.txt"));
        let (code, _, stderr) = run(&[
            "extract",
            "get",
            &url,
            target.to_str().unwrap(),
            "-H",
            "X-Test: yes",
            "--cookies",
            "sid=abc",
            "-p",
            "page=1",
            "-s",
            selector,
        ]);
        assert_eq!(code, 0, "{selector}: {stderr}");
        assert_eq!(
            std::fs::read_to_string(&target).unwrap().trim(),
            expected,
            "{selector}"
        );
    }
    std::fs::remove_dir_all(dir).ok();
}

/// Upstream `post`/`put` (cli.py): a falsy `--json` body (`{}`, `[]`, `0`,
/// `false`) still reaches the request, and no `--json` sends no body at all
/// (`test_extract_keeps_falsy_json_body`,
/// `test_extract_without_json_body_sends_no_json`).
#[test]
fn cli_post_and_put_keep_falsy_json_bodies() {
    let base = serve_echo();
    let dir = tempdir("post");
    let url = format!("{base}/echo");
    let bodies = [("{}", "{}"), ("[]", "[]"), ("0", "0"), ("false", "false")];
    for (index, (raw, expected)) in bodies.into_iter().enumerate() {
        let out = dir.join(format!("json{index}.txt"));
        let (code, _, stderr) = run(&[
            "extract",
            "post",
            &url,
            out.to_str().unwrap(),
            "-j",
            raw,
            "-s",
            "#b",
        ]);
        assert_eq!(code, 0, "{raw}: {stderr}");
        assert_eq!(
            std::fs::read_to_string(&out).unwrap().trim(),
            expected,
            "{raw}"
        );
    }

    // No `--json` leaves the body out of the request.
    let out = dir.join("empty.txt");
    let (code, _, stderr) = run(&["extract", "post", &url, out.to_str().unwrap(), "-s", "#b"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(std::fs::read_to_string(&out).unwrap().trim().is_empty());

    // `put` accepts the same body options and keeps the JSON value.
    let out = dir.join("put.txt");
    let (code, _, stderr) = run(&[
        "extract",
        "put",
        &url,
        out.to_str().unwrap(),
        "-j",
        "{\"data\": \"test\"}",
        "-s",
        "#b",
    ]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        std::fs::read_to_string(&out).unwrap().trim(),
        "{\"data\":\"test\"}"
    );
    std::fs::remove_dir_all(dir).ok();
}

/// Upstream `delete` (cli.py): a body-less DELETE whose cookies are sent.
#[test]
fn cli_delete_sends_no_body() {
    let base = serve_echo();
    let dir = tempdir("delete");
    let url = format!("{base}/echo");
    let cases = [("#m", "DELETE"), ("#b", ""), ("#c", "theme=dark")];
    for (index, (selector, expected)) in cases.into_iter().enumerate() {
        let out = dir.join(format!("delete{index}.txt"));
        let (code, _, stderr) = run(&[
            "extract",
            "delete",
            &url,
            out.to_str().unwrap(),
            "--cookies",
            "theme=dark",
            "-s",
            selector,
        ]);
        assert_eq!(code, 0, "{selector}: {stderr}");
        assert_eq!(
            std::fs::read_to_string(&out).unwrap().trim(),
            expected,
            "{selector}"
        );
    }
    std::fs::remove_dir_all(dir).ok();
}

/// Upstream `fetch` (cli.py): every `StealthyFetcher` option is accepted (none
/// is refused as `unsupported` any more), and a missing browser is a typed
/// failure that writes no file.
#[test]
fn cli_fetch_matches_the_upstream_option_surface_and_typed_errors() {
    let dir = tempdir("fetch");
    let out = dir.join("page.html");
    let out_text = out.to_str().unwrap().to_owned();
    let (code, _, stderr) = run(&[
        "extract",
        "fetch",
        "http://127.0.0.1:9/",
        &out_text,
        "--ai-targeted",
        "--executable-path",
        "/nonexistent/chrome-for-testing",
        "--extra-headers",
        "X-Test: yes",
        "--proxy",
        "http://127.0.0.1:9",
        "--real-chrome",
        "--locale",
        "en-US",
        "--wait-selector",
        "h1",
        "--css-selector",
        "h1",
        "--wait",
        "10",
        "--timeout",
        "5000",
        "--pierce-shadow",
        "--network-idle",
        "--disable-resources",
        "--headless",
        "--block-webrtc",
        "--solve-cloudflare",
        "--allow-webgl",
        "--hide-canvas",
    ]);
    assert_eq!(code, 1, "{stderr}");
    let error = error_envelope(&stderr);
    assert!(error["error"]["kind"].is_string(), "{error}");
    assert!(
        !out.exists(),
        "a failed fetch must not write the output file"
    );

    // Upstream `--dns-over-https` is a Chromium launch switch, so it is
    // accepted too; whatever fails here is not the option itself.
    let flag = "--dns-over-https";
    let (code, _, stderr) = run(&[
        "extract",
        "fetch",
        "http://127.0.0.1:9/",
        &out_text,
        flag,
        "--executable-path",
        "/nonexistent/chrome-for-testing",
    ]);
    assert_eq!(code, 1, "{flag}: {stderr}");
    assert_ne!(
        error_envelope(&stderr)["error"]["kind"],
        "unsupported",
        "{flag}: {stderr}"
    );
    assert!(!out.exists(), "{flag} wrote a file");
    // Upstream `--block-ads` reaches the fetcher as `block_ads=True`; the port
    // sends the union of the built-in list through `blocked_domains`, so the
    // flag is accepted and whatever fails is not the option itself.
    let (code, _, stderr) = run(&[
        "extract",
        "fetch",
        "http://127.0.0.1:9/",
        &out_text,
        "--block-ads",
        "--executable-path",
        "/nonexistent/chrome-for-testing",
    ]);
    assert_eq!(code, 1, "{stderr}");
    assert_ne!(
        error_envelope(&stderr)["error"]["kind"],
        "unsupported",
        "{stderr}"
    );
    assert!(!out.exists(), "--block-ads wrote a file");
    std::fs::remove_dir_all(dir).ok();
}

// -------------------------------------------- core.utils._utils.clean_spaces

/// Upstream `clean_spaces` (`_utils.__CLEANING_TABLE__`: tabs become spaces,
/// newlines and carriage returns are dropped, consecutive spaces collapse) and
/// `tests/parser/test_parser_advanced.py::TextHandler.clean`.
#[test]
fn clean_spaces_matches_the_upstream_cleaning_table() {
    assert_eq!(clean_spaces("a\t\tb\nc\r d  e"), "a bc d e");
    assert_eq!(clean_spaces("no change"), "no change");
    // clean_spaces does not strip: `TextHandler.clean()` does that afterwards.
    assert_eq!(clean_spaces("  x  "), " x ");
    assert_eq!(clean_spaces("line\nbreak"), "linebreak");
    assert_eq!(clean_spaces("Hello\n   World\t!"), "Hello World !");
}

// ------------------------------------------------------ _utils.flatten

/// Upstream `flatten` = `list(chain.from_iterable(lst))`. Rust has no
/// standalone helper: `Selectors.css/xpath/re` and `TextHandlers.re` flatten
/// with `Iterator::flatten`/`extend` exactly where upstream calls it
/// (`parser.py` and `core/custom_types.py`).
#[test]
fn flatten_accumulates_nested_results_like_upstream() {
    let dom = parse_html(
        "<div><p>A</p><span>B</span></div><section><p>C</p></section>",
        &CompatOptions::default(),
    )
    .expect("parse HTML");
    let root = dom.document_element().expect("document element");
    let page = Selector::new(&dom, root).expect("page selector");
    let blocks = Selectors::new(page.css("div").expect("divs"));
    assert_eq!(blocks.css("p").expect("css flatten").len(), 1);
    assert_eq!(
        blocks.xpath(".//span", &[]).expect("xpath flatten").len(),
        1
    );
    assert_eq!(blocks.xpath(".//missing", &[]).expect("empty").len(), 0);

    let nested = parse_html(
        "<div><p>a1 b2</p><p>c3 d4</p></div>",
        &CompatOptions::default(),
    )
    .expect("parse HTML");
    let nested_root = nested.document_element().expect("document element");
    let paragraphs = Selector::new(&nested, nested_root).expect("page selector");
    let paragraphs = Selectors::new(paragraphs.css("p").expect("paragraphs"));
    let matches = paragraphs
        .re(RegexPattern::Text("[a-z][0-9]"), RegexOptions::default())
        .expect("re");
    assert_eq!(matches, ["a1", "b2", "c3", "d4"]);
}

// --------------------------------- integrations.scrapy.convert_response

/// Upstream `convert_response` (`tests/integrations/test_scrapy.py::
/// TestConvertResponse`): the response's parts become a parse-ready object in
/// which `css` and `urljoin` work. Rust keeps the parts in `FetchResponse` and
/// attaches the URL and raw body to `Selector`.
#[test]
fn convert_response_parts_build_a_parse_ready_selector() {
    let upstream_page = b"<html>\n  <head><title>Test page</title></head>\n  <body>\n    <!-- hidden comment -->\n    <h1>Hello</h1>\n    <a href=\"/next\">Next</a>\n  </body>\n</html>";
    let headers = vec![(
        "Content-Type".to_owned(),
        "text/html; charset=utf-8".to_owned(),
    )];
    let response = FetchResponse {
        status: 200,
        final_url: "http://example.com/page".to_owned(),
        headers,
        body: upstream_page.to_vec(),
        tier: FetchTier::Http,
        protocol: None,
        attempts: Vec::new(),
        source: None,
        actions: Vec::new(),
        clearance: None,
        frames: Vec::new(),
        warnings: Vec::new(),
        degraded: None,
        attempt_metadata: rustscrapling_fetch::AttemptMetadata::default(),
        tier_attempts: Vec::new(),
        fingerprint: None,
    };
    // `Response.url`, `.status`, `.headers` and `.body`, then `.encoding`.
    assert_eq!(response.final_url, "http://example.com/page");
    assert_eq!(response.status, 200);
    assert_eq!(response.headers[0].0, "Content-Type");
    assert_eq!(response.body, upstream_page);
    let (text, encoding) = response.text();
    assert!(encoding.eq_ignore_ascii_case("utf-8"), "{encoding}");

    let dom = parse_html(&text, &CompatOptions::default()).expect("parse HTML");
    let root = dom.document_element().expect("document element");
    let selector = Selector::new(&dom, root)
        .expect("page selector")
        .with_url(&response.final_url)
        .with_body(text.as_str());
    let mut headings = selector.css("h1").expect("css");
    assert_eq!(headings.remove(0).text(), "Hello");
    assert_eq!(selector.urljoin("/next"), "http://example.com/next");
    let links = selector.css("a").expect("css");
    assert_eq!(
        links[0].attrib().get("href").map(|href| href.as_str()),
        Some("/next")
    );
}
