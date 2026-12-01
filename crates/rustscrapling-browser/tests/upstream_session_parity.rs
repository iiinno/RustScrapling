//! Upstream `StealthySession`/`StealthyFetcher` semantics against a real
//! browser (Obscura when `RUSTSCRAPLING_OBSCURA_PATH` is set, otherwise a
//! local Chrome). The rest of the file checks the launch/settings table that
//! the session is built from without starting a browser.
//!
//! The timezone test is the important one: Obscura v0.2.7 answers
//! `Emulation.setTimezoneOverride` with `{}` and changes nothing, so a
//! successful `apply_settings` must mean the page really reports the zone.

use rustscrapling_browser::{
    BrowserClient, BrowserError, InitScript, LaunchOptions, ObscuraOptions, PageSettings,
    DISABLED_RESOURCE_TYPES,
};
use serde_json::json;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn obscura_binary() -> Option<PathBuf> {
    let path = PathBuf::from(std::env::var_os("RUSTSCRAPLING_OBSCURA_PATH")?);
    assert!(
        path.is_file(),
        "RUSTSCRAPLING_OBSCURA_PATH={} is not a file",
        path.display()
    );
    Some(path)
}

fn chrome_binary() -> Option<PathBuf> {
    [
        "RUSTSCRAPLING_CHROME_FOR_TESTING",
        "CHROME_FOR_TESTING",
        "RUSTSCRAPLING_CHROME",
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

/// Launch whichever browser this runner provides. `None` means neither an
/// Obscura download nor Chrome is configured, so the test prints the standard
/// skip note instead of failing.
async fn launch_any() -> Option<(BrowserClient, &'static str)> {
    if let Some(path) = obscura_binary() {
        let client = BrowserClient::launch_obscura(ObscuraOptions::new(path))
            .await
            .expect("launch Obscura");
        return Some((client, "obscura"));
    }
    if let Some(path) = chrome_binary() {
        let client = BrowserClient::launch(LaunchOptions::new(path))
            .await
            .expect("launch Chrome");
        return Some((client, "chrome"));
    }
    eprintln!("No browser available; set RUSTSCRAPLING_OBSCURA_PATH or Chrome");
    None
}

/// A page that only exists so the browser has a JavaScript realm before the
/// timezone read-back (Obscura creates its V8 runtime on navigation).
const PAGE_FOR_TIMEZONE: &str = "<!doctype html><html><body><p>timezone probe</p></body></html>";

async fn serve(html: &'static str) -> u16 {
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
                    html.to_owned()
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

/// `StealthySession.__init__` defaults and `StealthyFetcher` launch arguments.
#[test]
fn session_defaults_and_launch_arguments_match_upstream() {
    let defaults = PageSettings::default();
    assert_eq!(defaults.locale, None);
    assert_eq!(defaults.timezone_id, None);
    assert_eq!(defaults.user_agent, None);
    assert!(!defaults.headless);
    assert!(defaults.cookies.is_empty());
    assert_eq!(defaults.viewport, None);

    let args = rustscrapling_browser::upstream_launch_args(true);
    for expected in [
        "--disable-blink-features=AutomationControlled",
        "--disable-dev-shm-usage",
        "--disable-background-timer-throttling",
        "--no-pings",
        "--mute-audio",
    ] {
        assert!(args.iter().any(|arg| arg == expected), "{expected}");
    }
    assert!(!args.iter().any(|arg| arg == "--no-sandbox"));

    let identity = rustscrapling_browser::fingerprint_for(0).page_settings();
    assert_eq!(identity.locale.as_deref(), Some("ja-JP"));
    assert_eq!(identity.timezone_id.as_deref(), Some("Asia/Tokyo"));
    assert_eq!(
        identity.user_agent,
        Some(
            rustscrapling_browser::fingerprint_for(0)
                .user_agent
                .to_owned()
        )
    );
}

/// `disable_resources` names the same resource classes in both code bases
/// (upstream `EXTRA_RESOURCES`; CDP spells `beacon` as `Ping` and
/// `csp_report` as `CSPViolationReport`).
#[test]
fn disabled_resource_types_cover_upstream_extra_resources() {
    for expected in [
        "Font",
        "Image",
        "Media",
        "Ping",
        "TextTrack",
        "WebSocket",
        "CSPViolationReport",
        "Stylesheet",
    ] {
        assert!(
            DISABLED_RESOURCE_TYPES.contains(&expected),
            "{expected} missing from {DISABLED_RESOURCE_TYPES:?}"
        );
    }
}

/// `StealthySession.__init__` options reach the page: locale, user agent and
/// viewport are observable from JavaScript (upstream `Emulation` overrides).
#[tokio::test(flavor = "multi_thread")]
async fn page_settings_are_observable_in_the_page() {
    let Some((client, kind)) = launch_any().await else {
        return;
    };
    let port = serve(PAGE_FOR_TIMEZONE).await;
    let page = client.open_page(false).await.expect("open page");
    page.navigate(
        &format!("http://127.0.0.1:{port}/settings"),
        Duration::from_secs(20),
    )
    .await
    .expect("navigate before applying settings");
    page.apply_settings(&PageSettings {
        locale: Some("ja-JP".into()),
        user_agent: Some("RustScraplingParity/1.0".into()),
        viewport: Some((1024, 768)),
        ..PageSettings::default()
    })
    .await
    .unwrap_or_else(|error| panic!("{kind} rejected supported settings: {error}"));
    let observed = page
        .evaluate("[navigator.language, navigator.userAgent, innerWidth, innerHeight]")
        .await
        .expect("evaluate");
    assert_eq!(
        observed,
        json!(["ja-JP", "RustScraplingParity/1.0", 1024, 768]),
        "{kind}"
    );
    page.close().await.expect("close page");
    client.shutdown().await.expect("shutdown");
}

/// `timezone_id` must either take effect or fail loudly. Obscura v0.2.7
/// silently ignores the CDP command, which used to look like success.
#[tokio::test(flavor = "multi_thread")]
async fn timezone_override_is_verified_against_the_page() {
    let Some((client, kind)) = launch_any().await else {
        return;
    };
    let port = serve(PAGE_FOR_TIMEZONE).await;
    let page = client.open_page(false).await.expect("open page");
    page.navigate(
        &format!("http://127.0.0.1:{port}/timezone"),
        Duration::from_secs(20),
    )
    .await
    .expect("navigate before applying the timezone");
    let result = page
        .apply_settings(&PageSettings {
            timezone_id: Some("Pacific/Kiritimati".into()),
            ..PageSettings::default()
        })
        .await;
    let observed = page
        .evaluate("Intl.DateTimeFormat().resolvedOptions().timeZone")
        .await
        .expect("evaluate timezone");
    match result {
        Ok(()) => assert_eq!(
            observed.as_str(),
            Some("Pacific/Kiritimati"),
            "{kind} reported success but the page kept {observed}"
        ),
        Err(BrowserError::Protocol(message)) => {
            assert!(message.contains("Pacific/Kiritimati"), "{message}");
            assert!(
                message.contains("not honoured"),
                "{kind} must say the override was not honoured: {message}"
            );
            assert_ne!(
                observed.as_str(),
                Some("Pacific/Kiritimati"),
                "{kind} failed the override but the page already reports it"
            );
        }
        Err(other) => panic!("{kind} returned an unexpected error: {other}"),
    }
    page.close().await.expect("close page");
    client.shutdown().await.expect("shutdown");
}

/// The concrete Obscura regression: the command is accepted, so the session
/// must surface a typed error instead of a false success.
#[tokio::test(flavor = "multi_thread")]
async fn obscura_rejects_the_timezone_it_does_not_emulate() {
    let Some(path) = obscura_binary() else {
        eprintln!("Obscura unavailable; set RUSTSCRAPLING_OBSCURA_PATH to run this test");
        return;
    };
    let port = serve(PAGE_FOR_TIMEZONE).await;
    let client = BrowserClient::launch_obscura(ObscuraOptions::new(path))
        .await
        .expect("launch Obscura");
    let page = client.open_page(false).await.expect("open page");
    page.navigate(
        &format!("http://127.0.0.1:{port}/timezone"),
        Duration::from_secs(20),
    )
    .await
    .expect("navigate before applying the timezone");
    let error = page
        .apply_settings(&PageSettings {
            timezone_id: Some("Pacific/Kiritimati".into()),
            ..PageSettings::default()
        })
        .await
        .expect_err("Obscura must not report a timezone override it ignores");
    assert!(
        matches!(
            &error,
            BrowserError::Protocol(message) if message.contains("setTimezoneOverride")
        ),
        "{error:?}"
    );
    let observed = page
        .evaluate("Intl.DateTimeFormat().resolvedOptions().timeZone")
        .await
        .expect("evaluate timezone");
    assert_ne!(observed.as_str(), Some("Pacific/Kiritimati"));
    page.close().await.expect("close page");
    client.shutdown().await.expect("shutdown");
}

/// The Emulation commands Obscura does implement stay usable, so the
/// timezone error is not a blanket rejection of session settings.
#[tokio::test(flavor = "multi_thread")]
async fn obscura_applies_the_emulation_it_supports() {
    let Some(path) = obscura_binary() else {
        eprintln!("Obscura unavailable; set RUSTSCRAPLING_OBSCURA_PATH to run this test");
        return;
    };
    let port = serve(PAGE_FOR_TIMEZONE).await;
    let client = BrowserClient::launch_obscura(ObscuraOptions::new(path))
        .await
        .expect("launch Obscura");
    let page = client.open_page(false).await.expect("open page");
    page.navigate(
        &format!("http://127.0.0.1:{port}/settings"),
        Duration::from_secs(20),
    )
    .await
    .expect("navigate before applying settings");
    page.apply_settings(&PageSettings {
        locale: Some("de-DE".into()),
        user_agent: Some("RustScraplingObscura/1.0".into()),
        viewport: Some((1111, 777)),
        ..PageSettings::default()
    })
    .await
    .expect("Obscura implements locale, user agent and viewport emulation");
    let observed = page
        .evaluate("[navigator.language, navigator.userAgent, innerWidth, innerHeight]")
        .await
        .expect("evaluate");
    assert_eq!(
        observed,
        json!(["de-DE", "RustScraplingObscura/1.0", 1111, 777])
    );
    page.close().await.expect("close page");
    client.shutdown().await.expect("shutdown");
}

/// `StealthySession.fetch`/`BrowserClient::get`: navigation returns the
/// rendered DOM, the final URL and the explicit evaluation value.
#[tokio::test(flavor = "multi_thread")]
async fn navigation_returns_rendered_dom_and_final_url() {
    const PAGE: &str = r#"<!doctype html><html><body><main>
<h1 id="title">Session parity</h1><p id="js"></p>
<script>document.getElementById('js').textContent = 'rendered-by-js';</script>
</main></body></html>"#;
    let Some((client, kind)) = launch_any().await else {
        return;
    };
    let port = serve(PAGE).await;
    let url = format!("http://127.0.0.1:{port}/page");
    let page = client.open_page(true).await.expect("open page");
    page.navigate(&url, Duration::from_secs(20))
        .await
        .unwrap_or_else(|error| panic!("{kind} navigation failed: {error}"));
    let source = page.source().await.expect("source");
    assert!(source.contains("rendered-by-js"), "{kind}: {source}");
    assert_eq!(page.current_url().await.expect("url"), url);
    let title = page
        .evaluate("document.getElementById('title').textContent")
        .await
        .expect("evaluate");
    assert_eq!(title, json!("Session parity"));
    page.close().await.expect("close page");
    client.shutdown().await.expect("shutdown");
}

/// `StealthySession.__init__(init_script=...)`: upstream reads the file while
/// the config is built and registers it on the context, so every new document
/// runs it before the document's own scripts. The page appends its own marker,
/// so the observed order proves the script ran first rather than merely ran.
const PAGE_FOR_INIT_SCRIPT: &str = "<!doctype html><html><body><p>init probe</p><script>\
window.__order = (window.__order || '') + 'page;';</script></body></html>";

#[tokio::test(flavor = "multi_thread")]
async fn init_script_runs_before_every_document() {
    let path = std::env::temp_dir().join(format!("rustscrapling-init-{}.js", std::process::id()));
    std::fs::write(
        &path,
        "window.__order = (window.__order || '') + 'init;';\n",
    )
    .expect("write the script");
    let script = InitScript::from_path(&path).expect("valid init script");
    let launched = if let Some(binary) = obscura_binary() {
        let mut options = ObscuraOptions::new(binary);
        options.init_script = Some(script);
        BrowserClient::launch_obscura(options)
            .await
            .map(|client| (client, "obscura"))
    } else if let Some(binary) = chrome_binary() {
        let mut options = LaunchOptions::new(binary);
        options.init_script = Some(script);
        BrowserClient::launch(options)
            .await
            .map(|client| (client, "chrome"))
    } else {
        eprintln!("No browser available; set RUSTSCRAPLING_OBSCURA_PATH or Chrome");
        std::fs::remove_file(&path).ok();
        return;
    };
    let (client, kind) = launched.unwrap_or_else(|error| panic!("{error}"));
    let port = serve(PAGE_FOR_INIT_SCRIPT).await;
    let page = client.open_page(false).await.expect("open page");
    // A second navigation is a new document: the script must run again there.
    for round in 1..=2 {
        page.navigate(
            &format!("http://127.0.0.1:{port}/probe?round={round}"),
            Duration::from_secs(20),
        )
        .await
        .unwrap_or_else(|error| panic!("{kind} navigation {round} failed: {error}"));
        let observed = page.evaluate("window.__order").await.expect("evaluate");
        assert_eq!(observed, json!("init;page;"), "{kind} round {round}");
    }
    page.close().await.expect("close page");
    client.shutdown().await.expect("shutdown");
    std::fs::remove_file(&path).ok();
}
