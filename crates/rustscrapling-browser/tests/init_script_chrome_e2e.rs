//! Upstream `init_script` against a real Chrome (`#[ignore]`; the Chrome jobs
//! run this file with `--ignored`).
//!
//! Upstream reads the file once while the config is built and registers it on
//! the browser context, so every new document of the session — the first
//! navigation and every later one — runs it before the document's own scripts
//! (`_browsers/_validators.py`, `_browsers/_base.py`).

use rustscrapling_browser::{BrowserClient, InitScript, LaunchOptions, INIT_SCRIPT_CDP_METHOD};
use serde_json::json;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// The page appends its own marker, so the observed order proves the script
/// ran first rather than merely ran at some point.
const PAGE: &str = "<!doctype html><html><body><p>init probe</p><script>\
window.__order = (window.__order || '') + 'page;';</script></body></html>";

fn chrome_binary() -> Option<PathBuf> {
    [
        "RUSTSCRAPLING_CHROME_FOR_TESTING",
        "CHROME_FOR_TESTING",
        "RUSTSCRAPLING_CHROME_PATH",
        "SCRAPLING_EXECUTABLE_PATH",
    ]
    .into_iter()
    .filter_map(std::env::var_os)
    .map(PathBuf::from)
    .filter(|path| path.is_file())
    .chain(
        ["/usr/bin/google-chrome", "/usr/bin/chromium"]
            .into_iter()
            .map(PathBuf::from)
            .filter(|path| path.is_file()),
    )
    .next()
}

async fn serve() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buffer = vec![0u8; 8192];
                let size = stream.read(&mut buffer).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..size]).to_string();
                let body = if request.starts_with("GET /favicon") {
                    String::new()
                } else {
                    PAGE.to_owned()
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    port
}

/// A private file per test, so a parallel run never shares a path.
fn write_script(name: &str, source: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "rustscrapling-init-script-{}-{name}.js",
        std::process::id()
    ));
    std::fs::write(&path, source).unwrap();
    path
}

/// The script runs before the page's own script, and again on every later
/// navigation, from the source the file held when the session was built.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Chrome; set RUSTSCRAPLING_CHROME_FOR_TESTING"]
async fn the_init_script_runs_before_every_document() {
    let chrome = chrome_binary().expect("set RUSTSCRAPLING_CHROME_FOR_TESTING");
    let path = write_script(
        "order",
        "window.__order = (window.__order || '') + 'init;';\n",
    );
    let script = InitScript::from_path(&path).expect("valid init script");
    let mut options = LaunchOptions::new(chrome);
    options.init_script = Some(script);
    let client = BrowserClient::launch(options).await.expect("launch Chrome");
    let port = serve().await;
    let page = client.open_page(false).await.expect("open page");

    for round in 1..=2 {
        page.navigate(
            &format!("http://127.0.0.1:{port}/probe?round={round}"),
            Duration::from_secs(20),
        )
        .await
        .expect("navigate");
        let observed = page.evaluate("window.__order").await.expect("evaluate");
        assert_eq!(observed, json!("init;page;"), "navigation {round}");
    }

    // The registration is per page, sent before the caller could navigate it.
    let commands = client.commands().await;
    assert!(
        commands
            .iter()
            .any(|method| method == INIT_SCRIPT_CDP_METHOD),
        "{commands:?}"
    );
    page.close().await.expect("close page");
    client.shutdown().await.expect("shutdown");
    std::fs::remove_file(&path).ok();
}

/// A session without `init_script` keeps the page's own script first, so the
/// registration is the option's effect and not something the launch always
/// does.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Chrome; set RUSTSCRAPLING_CHROME_FOR_TESTING"]
async fn a_session_without_the_option_registers_nothing() {
    let chrome = chrome_binary().expect("set RUSTSCRAPLING_CHROME_FOR_TESTING");
    let client = BrowserClient::launch(LaunchOptions::new(chrome))
        .await
        .expect("launch Chrome");
    let port = serve().await;
    let page = client.open_page(false).await.expect("open page");
    page.navigate(
        &format!("http://127.0.0.1:{port}/probe"),
        Duration::from_secs(20),
    )
    .await
    .expect("navigate");
    let observed = page.evaluate("window.__order").await.expect("evaluate");
    assert_eq!(observed, json!("page;"));
    assert!(
        !client
            .commands()
            .await
            .iter()
            .any(|method| method == INIT_SCRIPT_CDP_METHOD),
        "no init script was requested"
    );
    page.close().await.expect("close page");
    client.shutdown().await.expect("shutdown");
}
