//! G-03: 外部ボット検知ページの実測記録（CI 専用、外部ネットワークへ出る）。
//!
//! 目的: 直接通信できるランナー上で、実 Chrome（headless）がボット検知ページに
//! 対してどう判定されるかを、検知フラグの DOM 値・本文・スクリーンショットで
//! 残す。このリポジトリの開発コンテナは TLS 終端プロキシ配下で外部サイトへ
//! 直接出られないため、記録は CI の artifact が一次資料になる。
//!
//! 環境変数:
//! - `RUSTSCRAPLING_EXTERNAL_DETECTION_OUT`: 出力ディレクトリ。**未設定なら
//!   何もせずに戻る**（他の Chrome ジョブが `--ignored` でまとめて実行するため、
//!   ネットワークへ出るのは専用ジョブだけに閉じる）。
//! - `RUSTSCRAPLING_EXTERNAL_DETECTION_TARGETS`: 対象一覧 JSON。既定は
//!   `bench/bot_detection_targets.json`。
//! - `RUSTSCRAPLING_CHROME_FOR_TESTING`: 起動する Chrome。未設定ならスキップ。
//! - `RUSTSCRAPLING_CHROME_TEST_NO_SANDBOX`: サンドボックスを外す（既存テストと同じ）。
//!
//! サイトへのアクセスは 1 ページ 1 回。navigate が失敗しても再試行しない
//! （「ブロックされた」も記録すべき結果で、再試行は相手サイトへの負荷になる）。
//!
//! **ターゲットごとに新しいタブを開く。** 以前は 1 タブで 6 ターゲットを順に
//! navigate していたため、後から開くページの検知結果が「同一タブで先に走った
//! 別ページの評価」に汚染されていた（rebrowser の `runtimeEnableLeak` が 🔴 に
//! なった原因。`docs/DECISIONS.md` の D-029訂正を参照）。判定は各タブで
//! navigate → 待機 → `source()`（`DOM.getOuterHTML` のみ、Runtime を有効化しない）
//! → `screenshot()` → `evaluate(PROBE)`（指紋の生値の記録用）の順に取り、
//! **合否の判定は `source()` の HTML に現れたマーカーで行う**（JS の本文に依存
//! しない）。`runtimeEnableLeak` は HTML の該当行のアイコンで判定し、🔴 なら
//! テストを失敗させる（このテスト自身が Runtime を汚していないことを拘束する）。

use rustscrapling_browser::{BrowserClient, LaunchOptions, PageSettings};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 1 回の navigate の上限。サイト側のチャレンジ表示を待てる長さにする。
const NAVIGATION_TIMEOUT: Duration = Duration::from_secs(45);
/// navigate 完了後の待ち。検知ページは読み込み後に検査を走らせるため、
/// 固定で待ってから読む（ポーリングで evaluate を連打しない）。
const SETTLE: Duration = Duration::from_secs(6);
/// 判定をゲートする rebrowser の検査名。HTML 中の行見出しと一致する。
const RUNTIME_LEAK_TEST: &str = "runtimeEnableLeak";

/// 汎用の指紋・検知フラグ。`docs/STEALTH.md` の検出点に対応させる。
///
/// 注意: iframe を 1 つ作って `contentWindow` を見る程度の副作用しか持たない。
/// 合否の判定には使わない（HTML のマーカーで判定する）。検知ページ自身の検査は
/// 読み込み直後に終わっているため、6 秒後のこの評価は記録済みの判定を変えない。
const PROBE: &str = r#"(() => {
  const webgl = (() => {
    try {
      const canvas = document.createElement('canvas');
      const context = canvas.getContext('webgl') || canvas.getContext('experimental-webgl');
      if (!context) { return null; }
      const info = context.getExtension('WEBGL_debug_renderer_info');
      if (!info) { return { supported: true }; }
      return {
        supported: true,
        vendor: String(context.getParameter(info.UNMASKED_VENDOR_WEBGL)),
        renderer: String(context.getParameter(info.UNMASKED_RENDERER_WEBGL))
      };
    } catch (error) { return { error: String(error) }; }
  })();
  const iframe = (() => {
    try {
      const frame = document.createElement('iframe');
      frame.style.display = 'none';
      document.documentElement.appendChild(frame);
      const visible = frame.contentWindow !== undefined && frame.contentWindow !== null;
      frame.remove();
      return visible;
    } catch (error) { return 'error: ' + error; }
  })();
  const uaData = navigator.userAgentData || null;
  const text = document.body ? (document.body.innerText || '') : '';
  return {
    url: location.href,
    title: document.title,
    ready_state: document.readyState,
    text_length: text.length,
    text_head: text.slice(0, 4000),
    navigator_webdriver: navigator.webdriver === undefined ? null : navigator.webdriver,
    user_agent: navigator.userAgent,
    app_version: navigator.appVersion,
    platform: navigator.platform,
    ua_ch_platform: uaData ? uaData.platform : null,
    ua_ch_brands: uaData ? uaData.brands.map((b) => b.brand + '/' + b.version).join(', ') : null,
    ua_ch_mobile: uaData ? uaData.mobile : null,
    language: navigator.language,
    languages: (navigator.languages || []).join(','),
    timezone: Intl.DateTimeFormat().resolvedOptions().timeZone,
    hardware_concurrency: navigator.hardwareConcurrency,
    device_memory: navigator.deviceMemory === undefined ? null : navigator.deviceMemory,
    plugins: navigator.plugins ? navigator.plugins.length : null,
    mime_types: navigator.mimeTypes ? navigator.mimeTypes.length : null,
    window_chrome: typeof window.chrome === 'object' && window.chrome !== null,
    notification_permission: typeof Notification === 'undefined' ? null : Notification.permission,
    webgl: webgl,
    iframe_content_window: iframe,
    screen: { width: screen.width, height: screen.height, avail_height: screen.availHeight, dpr: devicePixelRatio },
    window_outer: { width: outerWidth, height: outerHeight },
    automation_markers: {
      cdp_document: typeof document.$cdc_asdjflasutopfhvcZLmcfl_ !== 'undefined',
      cdp_window: typeof window.cdc_adoQpoasnfa76pfcZLmcfl_ !== 'undefined',
      playwright_binding: Object.keys(window).filter((key) => key.startsWith('__playwright')).length,
      puppeteer_binding: Object.keys(window).filter((key) => key.startsWith('__puppeteer')).length
    }
  };
})()"#;

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).map(PathBuf::from)
}

/// 起動する Chrome。専用ジョブは明示パスを渡す。
fn chrome_binary() -> Option<PathBuf> {
    [
        "RUSTSCRAPLING_CHROME_FOR_TESTING",
        "RUSTSCRAPLING_CHROME_PATH",
    ]
    .into_iter()
    .filter_map(std::env::var_os)
    .map(PathBuf::from)
    .find(|path| path.is_file())
}

fn targets_path() -> PathBuf {
    // cargo test の作業ディレクトリはクレート直下なので、相対パスは
    // ワークスペースのルート（このクレートの 2 つ上）から解決する。
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    match env_path("RUSTSCRAPLING_EXTERNAL_DETECTION_TARGETS") {
        Some(path) if path.is_absolute() => path,
        Some(path) => root.join(path),
        None => root.join("bench/bot_detection_targets.json"),
    }
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn strings(value: &Value, key: &str) -> Vec<String> {
    value[key]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// 対象一覧 JSON を [`Value`] の配列として読む。
fn load_targets(path: &Path) -> Vec<Value> {
    let raw = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    let parsed: Value = serde_json::from_str(&raw)
        .unwrap_or_else(|error| panic!("parse {}: {error}", path.display()));
    let targets = parsed["targets"]
        .as_array()
        .unwrap_or_else(|| panic!("{} has no `targets` array", path.display()));
    assert!(
        !targets.is_empty(),
        "{} has an empty target list",
        path.display()
    );
    targets.clone()
}

/// 検知ページの HTML から、検査 `test_name` の行のアイコンを読む。
///
/// rebrowser は `<span class="text-nowrap">🔴 runtimeEnableLeak</span>` の形で
/// 検査名の直前にアイコンを置く。`Runtime.evaluate` を使わずに判定するため、
/// 生の HTML を文字列として見る（検査名は HTML 中に 1 回だけ現れる）。
fn detection_rating(html: &str, test_name: &str) -> Option<&'static str> {
    let index = html.find(test_name)?;
    // アイコンと空白だけを見れば足りるので、直前 8 文字に限る。
    let before: String = html[..index].chars().rev().take(8).collect();
    [
        ("🔴", "red"),
        ("🟡", "yellow"),
        ("🟢", "green"),
        ("⚪", "idle"),
    ]
    .into_iter()
    .find(|(icon, _)| before.contains(icon))
    .map(|(_, rating)| rating)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "opens external bot-detection pages; opt in with RUSTSCRAPLING_EXTERNAL_DETECTION_OUT"]
async fn external_bot_detection_pages_are_recorded() {
    // 他の Chrome ジョブは `--ignored` でこのバイナリも実行する。出力先が
    // 指定されていないときは外部へ出ずに戻る。
    let Some(out) = env_path("RUSTSCRAPLING_EXTERNAL_DETECTION_OUT") else {
        eprintln!("skip: RUSTSCRAPLING_EXTERNAL_DETECTION_OUT is not set");
        return;
    };
    let Some(chrome) = chrome_binary() else {
        eprintln!("skip: no Chrome binary (set RUSTSCRAPLING_CHROME_FOR_TESTING)");
        return;
    };
    let targets_path = targets_path();
    let targets = load_targets(&targets_path);
    std::fs::create_dir_all(&out)
        .unwrap_or_else(|error| panic!("create {}: {error}", out.display()));

    let mut options = LaunchOptions::new(chrome.clone());
    options.headless = true;
    // 製品経路（CLI の browser_adapter と MCP の backend）と同じ起動引数を渡す。
    // 素の `BrowserClient::launch` では `--disable-blink-features=AutomationControlled`
    // が無く、`navigator.webdriver` が true のままになる（レポートの比較を参照）。
    options.extra_args = rustscrapling_browser::upstream_launch_args(true);
    // CI ランナーに環境プロキシ設定が残っていても直接出られるようにする。
    options.extra_args.push("--no-proxy-server".into());
    if std::env::var_os("RUSTSCRAPLING_CHROME_TEST_NO_SANDBOX").is_some() {
        options.extra_args.push("--no-sandbox".into());
    }
    let launch_args = options.extra_args.clone();
    let browser = BrowserClient::launch(options)
        .await
        .unwrap_or_else(|error| panic!("launch {}: {error}", chrome.display()));
    // CLI の `get_options()` と同じページ設定（headless の UA 補正と viewport）。
    let settings = PageSettings {
        headless: true,
        viewport: Some((1920, 1080)),
        ..Default::default()
    };

    let mut records = Vec::new();
    let mut navigated = 0usize;
    let mut runtime_leak_red = Vec::new();
    for target in &targets {
        let id = target["id"].as_str().expect("target id");
        let url = target["url"].as_str().expect("target url");
        let blocked_markers = strings(target, "blocked_markers");
        let pass_markers = strings(target, "pass_markers");
        let mut record = json!({
            "id": id,
            "url": url,
            "why": target["why"].clone(),
            "corpus_id": target["corpus_id"].clone(),
            "started_at_unix": unix_seconds(),
            "headless": true,
            "chrome": chrome.display().to_string(),
            "blocked_markers": blocked_markers,
            "pass_markers": pass_markers,
        });

        // ターゲットごとに新しいタブ。前のターゲットの Runtime 状態や実行文脈を
        // 持ち越さない（持ち越すと、後から開くページの検知結果が汚染される）。
        let page = match browser.open_page(false).await {
            Ok(page) => page,
            Err(error) => {
                record["navigate"] = json!("error");
                record["navigate_error"] = json!(format!("open_page: {error}"));
                record["finished_at_unix"] = json!(unix_seconds());
                let path = out.join(format!("{id}.json"));
                std::fs::write(&path, serde_json::to_vec_pretty(&record).unwrap())
                    .unwrap_or_else(|error| panic!("write {}: {error}", path.display()));
                eprintln!("{id}: navigate=error open_page: {error}");
                records.push(record);
                continue;
            }
        };
        page.apply_settings(&settings)
            .await
            .expect("apply page settings");

        // upstream StealthyFetcher と同じく Google を referrer にする。
        let navigation = page
            .navigate_with_referrer(url, NAVIGATION_TIMEOUT, Some("https://www.google.com/"))
            .await;
        match navigation {
            Ok(()) => {
                navigated += 1;
                record["navigate"] = json!("ok");
            }
            Err(error) => {
                // 再試行しない。失敗もそのまま記録する。
                record["navigate"] = json!("error");
                record["navigate_error"] = json!(error.to_string());
            }
        }

        // チャレンジの検査が走る時間を固定で与える。ここで evaluate を連打すると
        // 記録対象の Runtime 痕跡を自分で作ってしまう。
        tokio::time::sleep(SETTLE).await;

        // 1) Runtime を有効化しない読み取り（DOM.getOuterHTML）。合否の判定は
        //    この HTML のマーカーで行う（JS の本文は 4000 字で切れる）。
        match page.source().await {
            Ok(source) => {
                let _ = std::fs::write(out.join(format!("{id}.html")), &source);
                record["source_chars"] = json!(source.chars().count());
                record["source_marker_hits"] = json!(markers_found(&blocked_markers, &source));
                record["source_pass_hits"] = json!(markers_found(&pass_markers, &source));
                // 検知器が Runtime の痕跡を赤にしたかを HTML だけで判定する。
                let rating = detection_rating(&source, RUNTIME_LEAK_TEST);
                record["runtime_enable_leak"] = json!(rating.unwrap_or("absent"));
                if rating == Some("red") {
                    runtime_leak_red.push(id.to_string());
                }
            }
            Err(error) => {
                record["source_error"] = json!(error.to_string());
            }
        }

        // 2) スクリーンショット（PNG の base64 をそのまま保存し、復号は
        //    artifact をまとめる側で行う。クレートに base64 依存を足さない）。
        match page.screenshot("png", None, false).await {
            Ok(encoded) => {
                let path = out.join(format!("{id}.png.b64"));
                match std::fs::write(&path, encoded.as_bytes()) {
                    Ok(()) => {
                        record["screenshot"] = json!(path.display().to_string());
                        record["screenshot_base64_chars"] = json!(encoded.len());
                    }
                    Err(error) => record["screenshot_error"] = json!(error.to_string()),
                }
            }
            Err(error) => record["screenshot_error"] = json!(error.to_string()),
        }

        // 3) 指紋の生値を記録する（合否の判定には使わない）。Runtime は
        //    有効化しない（`Runtime.evaluate` の応答だけを使う。D-007）。
        match page.evaluate(PROBE).await {
            Ok(probe) => {
                let text = probe["text_head"].as_str().unwrap_or_default();
                record["text_marker_hits"] = json!(markers_found(&blocked_markers, text));
                record["text_pass_hits"] = json!(markers_found(&pass_markers, text));
                record["probe"] = probe;
            }
            Err(error) => record["probe_error"] = json!(error.to_string()),
        }
        if let Ok(current) = page.current_url().await {
            record["current_url"] = json!(current);
        }
        record["finished_at_unix"] = json!(unix_seconds());

        // タブを閉じる。開きっぱなしにすると Target が残り、次のターゲットの
        // 測定に資源の影響が出る。
        page.close().await.ok();

        let path = out.join(format!("{id}.json"));
        std::fs::write(&path, serde_json::to_vec_pretty(&record).unwrap())
            .unwrap_or_else(|error| panic!("write {}: {error}", path.display()));
        eprintln!(
            "{id}: navigate={} source_chars={} blocked={} passed={} runtime_enable_leak={}",
            record["navigate"].as_str().unwrap_or("?"),
            record["source_chars"].as_u64().unwrap_or(0),
            record["source_marker_hits"]
                .as_array()
                .map(Vec::len)
                .unwrap_or(0),
            record["source_pass_hits"]
                .as_array()
                .map(Vec::len)
                .unwrap_or(0),
            record["runtime_enable_leak"].as_str().unwrap_or("?"),
        );
        records.push(record);
    }

    // このテスト自身が Runtime を有効化していないことを、主張ではなく記録にする。
    let commands = browser.commands().await;
    let runtime_enable_sent = commands.iter().any(|method| method == "Runtime.enable");
    let results = json!({
        "schema_version": 1,
        "generated_at_unix": unix_seconds(),
        "targets_file": targets_path.display().to_string(),
        "chrome": chrome.display().to_string(),
        "headless": true,
        "launch": "product (upstream_launch_args + PageSettings headless UA fix, 1920x1080)",
        "launch_args": launch_args,
        "tab_policy": "one fresh tab per target (closed after each measurement)",
        "runtime_enable_sent": runtime_enable_sent,
        "settings": {
            "headless": true,
            "viewport": [1920, 1080],
            "referrer": "https://www.google.com/",
        },
        "pages": records.len(),
        "navigated": navigated,
        "records": records,
    });
    std::fs::write(
        out.join("results.json"),
        serde_json::to_vec_pretty(&results).unwrap(),
    )
    .expect("write results.json");

    // 全ページで navigate が失敗したら、緑のまま空の証跡を残さず失敗させる。
    assert!(
        navigated > 0,
        "every external bot-detection page failed to navigate; see {}/results.json",
        out.display()
    );
    // D-007: このテストの経路も Runtime を有効化しない。
    assert!(
        !runtime_enable_sent,
        "the detection test itself sent Runtime.enable (D-007): {commands:?}"
    );
    // rebrowser の Runtime 痕跡検査が 🔴 なら、判定を赤のまま緑にしない。
    assert!(
        runtime_leak_red.is_empty(),
        "{RUNTIME_LEAK_TEST} was red for {runtime_leak_red:?}; see {}/results.json",
        out.display()
    );

    browser.shutdown().await.ok();
}

/// 本文に現れたマーカー文字列を返す（サイトの判定をそのまま記録するため）。
fn markers_found(markers: &[String], haystack: &str) -> Vec<String> {
    markers
        .iter()
        .filter(|marker| haystack.contains(marker.as_str()))
        .cloned()
        .collect()
}

#[test]
fn detection_rating_reads_the_icon_before_the_test_name() {
    let html = "<tr><td><span class=\"text-nowrap\">🔴 runtimeEnableLeak</span></td></tr>";
    assert_eq!(detection_rating(html, RUNTIME_LEAK_TEST), Some("red"));
    let html = "<tr><td><span class=\"text-nowrap\">🟢 runtimeEnableLeak</span></td></tr>";
    assert_eq!(detection_rating(html, RUNTIME_LEAK_TEST), Some("green"));
    let html = "<tr><td><span class=\"text-nowrap\">⚪️ runtimeEnableLeak</span></td></tr>";
    assert_eq!(detection_rating(html, RUNTIME_LEAK_TEST), Some("idle"));
    let html = "<tr><td><span class=\"text-nowrap\">🟡 runtimeEnableLeak</span></td></tr>";
    assert_eq!(detection_rating(html, RUNTIME_LEAK_TEST), Some("yellow"));
    assert_eq!(detection_rating("<html></html>", RUNTIME_LEAK_TEST), None);
}
