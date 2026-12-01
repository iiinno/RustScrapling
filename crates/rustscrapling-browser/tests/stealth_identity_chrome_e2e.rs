//! 実 Chrome で UA-CH と `window.outer*` の整合を読み戻す E2E（G-03 の残差）。
//!
//! 外部検知実測（run 46218295580）では製品経路でも
//! `navigator.userAgentData` が未設定（rebrowser の `platformMismatch` 🔴）で、
//! `window.outerWidth`/`outerHeight` が 1280x960、`screen` が 1920x1080 だった。
//! この試験は、その2点が**実ブラウザで**直っていることをページ自身の値と
//! 送信ヘッダの両方で確かめる:
//!
//! * `navigator.userAgentData`（brands / platform / mobile / 高エントロピー値）が
//!   指紋表の `Sec-CH-UA*` と同じ identity を返す。
//! * 同じリクエストの `sec-ch-ua` / `sec-ch-ua-platform` ヘッダが、表の値と一致する。
//! * `window.outerWidth`/`outerHeight` が `screen`（と viewport）に一致する。
//!
//! 外部ネットワークへは出ない（127.0.0.1 のみ）。`--ignored` で実行する。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use rustscrapling_browser::{fingerprint_for, BrowserClient, LaunchOptions, PageSettings};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// viewport / screen / window は本家 `StealthySessionMixin` の 1920x1080。
const WIDTH: u64 = 1920;
const HEIGHT: u64 = 1080;

/// ページ自身の値を 1 回の往復でまとめて読む。`evaluate` は
/// `awaitPromise` を立てるので、高エントロピー値もここで待てる。
const PROBE: &str = r#"(async () => {
  const data = navigator.userAgentData || null;
  const high = data && data.getHighEntropyValues
    ? await data.getHighEntropyValues(['fullVersionList', 'platformVersion',
        'architecture', 'bitness', 'model', 'wow64', 'formFactors'])
    : null;
  return {
    present: data !== null,
    user_agent: navigator.userAgent,
    platform: data ? data.platform : null,
    mobile: data ? data.mobile : null,
    brands: data ? data.brands.map((b) => b.brand + '/' + b.version) : null,
    full_version_list: high ? high.fullVersionList.map((b) => b.brand + '/' + b.version) : null,
    platform_version: high ? high.platformVersion : null,
    architecture: high ? high.architecture : null,
    bitness: high ? high.bitness : null,
    model: high ? high.model : null,
    wow64: high ? high.wow64 : null,
    form_factors: high ? high.formFactors : null,
    screen: [screen.width, screen.height],
    outer: [outerWidth, outerHeight],
    inner: [innerWidth, innerHeight],
    headers: document.getElementById('headers').textContent,
  };
})()"#;

fn chrome_binary() -> PathBuf {
    let path = PathBuf::from(
        std::env::var_os("RUSTSCRAPLING_CHROME_FOR_TESTING")
            .expect("set RUSTSCRAPLING_CHROME_FOR_TESTING to a real Chrome executable"),
    );
    assert!(path.is_file(), "{} is not a file", path.display());
    path
}

/// 受け取ったリクエストヘッダを本文に載せて返すだけの fixture。
/// 送信ヘッダとページ内の値を同じ読み込みで比べられる。
async fn serve() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buffer = [0u8; 2048];
                while request.len() < 8192 && !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let Ok(Ok(count)) =
                        tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buffer))
                            .await
                    else {
                        return;
                    };
                    if count == 0 {
                        return;
                    }
                    request.extend_from_slice(&buffer[..count]);
                }
                let head = String::from_utf8_lossy(&request).into_owned();
                let headers: Vec<&str> = head
                    .lines()
                    .skip(1)
                    .take_while(|line| !line.is_empty())
                    .collect();
                let body = format!(
                    "<html><body><h1>identity fixture</h1>\
                     <pre id=\"headers\">{}</pre></body></html>",
                    headers.join("\n")
                );
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.flush().await;
                let _ = stream.shutdown().await;
            });
        }
    });
    port
}

/// `<pre id="headers">` の中身をヘッダ名（小文字）→ 値にする。
fn parse_headers(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a dedicated real Chrome binary"]
async fn real_chrome_reports_the_table_identity_and_a_matching_window() {
    let chrome = chrome_binary();
    let port = serve().await;
    let mut launch = LaunchOptions::new(chrome.clone());
    launch.headless = true;
    // 製品経路（CLI の browser_adapter と MCP の backend）と同じ起動引数。
    launch.extra_args = rustscrapling_browser::upstream_launch_args(true);
    launch.extra_args.push("--no-proxy-server".into());
    if std::env::var_os("RUSTSCRAPLING_CHROME_TEST_NO_SANDBOX").is_some() {
        launch.extra_args.push("--no-sandbox".into());
    }
    let browser = BrowserClient::launch(launch)
        .await
        .unwrap_or_else(|error| panic!("launch {}: {error}", chrome.display()));
    let page = browser.open_page(false).await.expect("open page");
    let entry = fingerprint_for(0);
    page.apply_settings(&PageSettings {
        viewport: Some((WIDTH as u32, HEIGHT as u32)),
        ..entry.page_settings()
    })
    .await
    .expect("apply page settings");
    page.navigate(
        &format!("http://127.0.0.1:{port}/identity"),
        Duration::from_secs(20),
    )
    .await
    .expect("navigate to the local identity fixture");
    let probe = page.evaluate(PROBE).await.expect("evaluate the probe");

    // 1) ページ内の UA-CH が指紋表の identity そのもの。
    assert_eq!(
        probe["present"],
        json!(true),
        "navigator.userAgentData is unset: {probe}"
    );
    assert_eq!(probe["user_agent"], entry.user_agent, "{probe}");
    assert_eq!(probe["platform"], "Windows", "{probe}");
    assert_eq!(probe["mobile"], json!(false), "{probe}");
    assert_eq!(
        probe["brands"],
        json!(["Google Chrome/149", "Chromium/149", "Not_A Brand/24"]),
        "{probe}"
    );
    assert_eq!(
        probe["full_version_list"],
        json!([
            "Google Chrome/149.0.0.0",
            "Chromium/149.0.0.0",
            "Not_A Brand/24.0.0.0"
        ]),
        "{probe}"
    );
    assert_eq!(probe["platform_version"], "10.0.0", "{probe}");
    assert_eq!(probe["architecture"], "x86", "{probe}");
    assert_eq!(probe["bitness"], "64", "{probe}");
    assert_eq!(probe["model"], "", "{probe}");
    assert_eq!(probe["wow64"], json!(false), "{probe}");
    assert_eq!(probe["form_factors"], json!(["Desktop"]), "{probe}");

    // 2) 同じリクエストのヘッダも表の値。片方だけ書き換わった状態を作らない。
    let headers = parse_headers(probe["headers"].as_str().unwrap_or_default());
    assert_eq!(
        headers.get("user-agent").map(String::as_str),
        Some(entry.user_agent),
        "{headers:?}"
    );
    assert_eq!(
        headers.get("sec-ch-ua").map(String::as_str),
        Some(entry.sec_chua),
        "{headers:?}"
    );
    assert_eq!(
        headers.get("sec-ch-ua-platform").map(String::as_str),
        Some(entry.sec_chua_platform),
        "{headers:?}"
    );
    assert_eq!(
        headers.get("sec-ch-ua-mobile").map(String::as_str),
        Some(entry.sec_chua_mobile),
        "{headers:?}"
    );
    assert!(
        headers
            .get("accept-language")
            .is_some_and(|value| value.starts_with(entry.locale)),
        "{headers:?}"
    );

    // 3) viewport・screen・window が 1 つのサイズに揃っている。
    assert_eq!(probe["screen"], json!([WIDTH, HEIGHT]), "{probe}");
    assert_eq!(probe["inner"], json!([WIDTH, HEIGHT]), "{probe}");
    assert_eq!(
        probe["outer"], probe["screen"],
        "window.outer* must agree with screen: {probe}"
    );

    eprintln!(
        "ua-ch: {} / {} / mobile={} / screen={:?} / outer={:?}",
        probe["brands"], probe["platform"], probe["mobile"], probe["screen"], probe["outer"]
    );
    let _ = page.close().await;
    browser.shutdown().await.ok();
}

/// 表に無い User-Agent（製品経路が上書きする、起動した Chrome 自身の UA）でも
/// `userAgentData` は空にならず、その Chrome の major と現実の platform を返す。
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a dedicated real Chrome binary"]
async fn real_chrome_keeps_user_agent_data_without_a_table_row() {
    let chrome = chrome_binary();
    let port = serve().await;
    let mut launch = LaunchOptions::new(chrome.clone());
    launch.headless = true;
    launch.extra_args = rustscrapling_browser::upstream_launch_args(true);
    launch.extra_args.push("--no-proxy-server".into());
    if std::env::var_os("RUSTSCRAPLING_CHROME_TEST_NO_SANDBOX").is_some() {
        launch.extra_args.push("--no-sandbox".into());
    }
    let browser = BrowserClient::launch(launch)
        .await
        .unwrap_or_else(|error| panic!("launch {}: {error}", chrome.display()));
    let page = browser.open_page(false).await.expect("open page");
    // `user_agent: None` + headless: 起動した Chrome の UA を `HeadlessChrome`
    // 抜きで使う、製品経路の既定と同じ設定。
    page.apply_settings(&PageSettings {
        headless: true,
        viewport: Some((WIDTH as u32, HEIGHT as u32)),
        ..Default::default()
    })
    .await
    .expect("apply page settings");
    page.navigate(
        &format!("http://127.0.0.1:{port}/identity"),
        Duration::from_secs(20),
    )
    .await
    .expect("navigate to the local identity fixture");
    let probe = page.evaluate(PROBE).await.expect("evaluate the probe");

    assert_eq!(
        probe["present"],
        json!(true),
        "navigator.userAgentData is unset: {probe}"
    );
    let user_agent = probe["user_agent"].as_str().unwrap_or_default();
    assert!(!user_agent.contains("HeadlessChrome"), "{user_agent}");
    let major = user_agent
        .split("Chrome/")
        .nth(1)
        .and_then(|rest| rest.split('.').next())
        .unwrap_or_else(|| panic!("no Chrome major in {user_agent}"));
    let brands: Vec<String> = probe["brands"]
        .as_array()
        .expect("brands")
        .iter()
        .map(|brand| brand.as_str().unwrap_or_default().to_owned())
        .collect();
    assert!(
        brands
            .iter()
            .any(|brand| brand == &format!("Chromium/{major}")),
        "brands {brands:?} do not name the User-Agent's Chrome {major}"
    );
    // 実 Chrome は Linux ランナー上で動いている: platform が UA と食い違わない。
    let headers = parse_headers(probe["headers"].as_str().unwrap_or_default());
    let header_platform = headers
        .get("sec-ch-ua-platform")
        .map(|value| value.trim_matches('"').to_owned())
        .unwrap_or_default();
    assert_eq!(
        probe["platform"].as_str(),
        Some(header_platform.as_str()),
        "userAgentData.platform and sec-ch-ua-platform disagree: {probe}"
    );
    assert_eq!(probe["outer"], probe["screen"], "{probe}");
    eprintln!("ua-ch (no table row): {brands:?} / {}", probe["platform"]);
    let _ = page.close().await;
    browser.shutdown().await.ok();
}
