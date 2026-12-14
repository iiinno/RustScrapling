//! Track L4-05 (De-Obscura Pillar D): Zero-Leak CDP Stealth, Minimum-Jerk
//! Human Input, and Fast-Exit Content Readiness tests & micro-benchmarks.

use std::process::Command;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use rustscrapling_browser::cloudflare::{
    minimum_jerk_s, minimum_jerk_velocity, plan_human_trajectory, HumanTrajectoryConfig,
};
use rustscrapling_browser::nav_ready::{
    evaluate_content_readiness, probe_expression, FastExitVerdict, NavProbe, NavReadinessTracker,
    PageActivity, PostCommitReadiness, CHROME_RICH_FAST_EXIT_TEXT, CHROME_SPA_HYDRATION_GRACE,
    RICH_STABLE_FAST_EXIT_PROBES, RICH_STABLE_FAST_EXIT_TEXT_MIN,
};
use rustscrapling_browser::{
    fingerprint_for, solve_cloudflare, BrowserBackend, BrowserClient, MouseButton, PageSettings,
    CHROME_THIN_PAGE_QUIET, INIT_SCRIPT_CDP_METHOD, UPSTREAM_VIEWPORT,
};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::Message};

const INJECTED_JS: &str = include_str!("../src/injected.js");

// ============================================================================
// 1. Minimum-Jerk Curve Math & Human Trajectory Invariants
// ============================================================================

#[test]
fn minimum_jerk_polynomial_satisfies_boundary_monotonicity_and_symmetry() {
    assert_eq!(minimum_jerk_s(0.0), 0.0);
    assert_eq!(minimum_jerk_s(1.0), 1.0);
    assert_eq!(minimum_jerk_s(-0.5), 0.0);
    assert_eq!(minimum_jerk_s(1.5), 1.0);
    assert!((minimum_jerk_s(0.5) - 0.5).abs() < 1e-12);

    assert_eq!(minimum_jerk_velocity(0.0), 0.0);
    assert_eq!(minimum_jerk_velocity(1.0), 0.0);
    assert!((minimum_jerk_velocity(0.5) - 1.875).abs() < 1e-12);

    let mut prev = -1.0_f64;
    for i in 0..=1000 {
        let t = f64::from(i) / 1000.0;
        let s = minimum_jerk_s(t);
        assert!(s >= prev, "non-monotonic at t={t}: {s} < {prev}");
        assert!((0.0..=1.0).contains(&s));
        let sym = minimum_jerk_s(1.0 - t);
        assert!(
            ((s + sym) - 1.0).abs() < 1e-11,
            "asymmetry at t={t}: {s} + {sym}"
        );
        let v_left = minimum_jerk_velocity(t);
        let v_right = minimum_jerk_velocity(1.0 - t);
        assert!((v_left - v_right).abs() < 1e-11);
        assert!((0.0..=1.875 + 1e-12).contains(&v_left));
        prev = s;
    }
}

#[test]
fn human_trajectory_converges_smoothly_within_bounds_and_settles_overshoot() {
    // Pure single-phase (overshoot disabled): monotonic projection along travel axis.
    let no_over = HumanTrajectoryConfig {
        max_overshoot_px: 0.0,
        max_jitter_px: 0.5,
        seed: Some(42),
        ..HumanTrajectoryConfig::default()
    };
    let from = (100.0, 150.0);
    let to = (620.0, 490.0);
    let pts = plan_human_trajectory(from, to, &no_over);
    assert!(pts.len() >= no_over.min_steps as usize);
    let last = pts.last().unwrap();
    assert_eq!((last.x, last.y), to);

    let dx = to.0 - from.0;
    let dy = to.1 - from.1;
    let dist = dx.hypot(dy);
    let ux = dx / dist;
    let uy = dy / dist;
    let nx = -uy;
    let ny = ux;

    let mut prev_proj = -1.0_f64;
    let mut total_delay = 0.0;
    for p in &pts {
        assert!(p.x.is_finite() && p.y.is_finite() && p.delay_ms.is_finite());
        assert!(p.delay_ms >= 0.0);
        total_delay += p.delay_ms;
        let rx = p.x - from.0;
        let ry = p.y - from.1;
        let proj = rx * ux + ry * uy;
        let lat = (rx * nx + ry * ny).abs();
        assert!(
            proj >= prev_proj - 1.0,
            "unexpected backward jump without overshoot: {proj} < {prev_proj}"
        );
        assert!(
            lat <= no_over.max_arc_px + no_over.max_jitter_px + 1.0,
            "lateral deviation {lat} exceeded bound"
        );
        prev_proj = proj;
    }
    assert!(
        total_delay >= no_over.duration_ms_bounds.0 - 1e-6
            && total_delay <= no_over.duration_ms_bounds.1 + 1e-6,
        "total_delay={total_delay} outside {:?}",
        no_over.duration_ms_bounds
    );

    // With overshoot enabled: exceeds target along travel axis, then settles cleanly.
    let with_over = HumanTrajectoryConfig {
        seed: Some(99),
        ..HumanTrajectoryConfig::turnstile()
    };
    let pts_over = plan_human_trajectory(from, to, &with_over);
    let last_over = pts_over.last().unwrap();
    assert_eq!((last_over.x, last_over.y), to);
    let max_proj = pts_over
        .iter()
        .map(|p| (p.x - from.0) * ux + (p.y - from.1) * uy)
        .fold(f64::NEG_INFINITY, f64::max);
    assert!(
        max_proj > dist + 1.0 && max_proj <= dist + with_over.max_overshoot_px + 2.0,
        "expected bounded overshoot: max_proj={max_proj}, dist={dist}"
    );

    // Zero / tiny distance edge case.
    let tiny = plan_human_trajectory((10.0, 20.0), (10.1, 20.1), &with_over);
    assert_eq!(tiny.len(), 1);
    assert_eq!((tiny[0].x, tiny[0].y), (10.1, 20.1));

    // Deterministic for same seed, distinct for different seeds.
    let pts_a = plan_human_trajectory(from, to, &HumanTrajectoryConfig::zero_delay(7));
    let pts_b = plan_human_trajectory(from, to, &HumanTrajectoryConfig::zero_delay(7));
    let pts_c = plan_human_trajectory(from, to, &HumanTrajectoryConfig::zero_delay(8));
    assert_eq!(pts_a, pts_b);
    assert_ne!(pts_a, pts_c);
}

// ============================================================================
// 2. Mock-CDP Tests: Human Input, Turnstile, & Stealth Hardening (Zero Runtime.enable)
// ============================================================================

#[tokio::test]
async fn human_click_and_stealth_install_emit_zero_runtime_enable() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let recorded = Arc::new(Mutex::new(Vec::<Value>::new()));
    let log = Arc::clone(&recorded);

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(raw))) = socket.next().await {
            let cmd: Value = serde_json::from_str(&raw).unwrap();
            let method = cmd["method"].as_str().unwrap_or_default();
            log.lock().unwrap().push(cmd.clone());
            let result = match method {
                "Target.createTarget" => json!({"targetId": "stealth-tab"}),
                "Target.attachToTarget" => json!({"sessionId": "stealth-session"}),
                "Page.addScriptToEvaluateOnNewDocument" => json!({"identifier": "stealth-1"}),
                "Browser.getWindowForTarget" => json!({
                    "windowId": 3,
                    "bounds": {"left": 0, "top": 0, "width": 1920, "height": 1080, "windowState": "normal"}
                }),
                _ => json!({}),
            };
            let reply = json!({"id": cmd["id"], "result": result});
            socket
                .send(Message::Text(reply.to_string().into()))
                .await
                .unwrap();
        }
    });

    let client = BrowserClient::connect_with_backend(&endpoint, BrowserBackend::Chrome)
        .await
        .unwrap();
    let page = client.open_page(false).await.unwrap();
    recorded.lock().unwrap().clear();

    let fp = fingerprint_for(0);
    page.apply_settings_with_stealth(&PageSettings {
        viewport: Some(UPSTREAM_VIEWPORT),
        ..fp.page_settings()
    })
    .await
    .unwrap();

    let cfg = HumanTrajectoryConfig::zero_delay(12345);
    page.human_click_point(420.0, 310.0, MouseButton::Left, 1, 0.0, &cfg)
        .await
        .unwrap();

    let cmds = recorded.lock().unwrap().clone();
    // Zero Runtime.enable anywhere in the CDP trace.
    assert!(
        !cmds.iter().any(|c| c["method"] == "Runtime.enable"),
        "Runtime.enable must NEVER be sent"
    );

    // Zero-leak stealth init script registered via Page.addScriptToEvaluateOnNewDocument.
    let init_cmd = cmds
        .iter()
        .find(|c| c["method"] == INIT_SCRIPT_CDP_METHOD)
        .expect("stealth init script registered");
    assert_eq!(
        init_cmd["params"]["source"].as_str(),
        Some(PageSettings::zero_leak_stealth_script())
    );

    // Verify human mouse movement sequence: multi-step mouseMoved -> mousePressed -> mouseReleased.
    let mouse_events: Vec<&Value> = cmds
        .iter()
        .filter(|c| c["method"] == "Input.dispatchMouseEvent")
        .collect();
    assert!(
        mouse_events.len() >= 12,
        "expected multi-step minimum-jerk trajectory, got {} events",
        mouse_events.len()
    );
    let first_move = &mouse_events[0]["params"];
    assert_eq!(first_move["type"], "mouseMoved");
    assert!(
        first_move["x"].as_f64().unwrap() > 0.0 || first_move["y"].as_f64().unwrap() > 0.0,
        "cold pointer should not start at (0, 0)"
    );
    let n = mouse_events.len();
    assert_eq!(mouse_events[n - 3]["params"]["type"], "mouseMoved");
    assert_eq!(mouse_events[n - 3]["params"]["x"], 420.0);
    assert_eq!(mouse_events[n - 3]["params"]["y"], 310.0);
    assert_eq!(mouse_events[n - 2]["params"]["type"], "mousePressed");
    assert_eq!(mouse_events[n - 2]["params"]["x"], 420.0);
    assert_eq!(mouse_events[n - 2]["params"]["y"], 310.0);
    assert_eq!(mouse_events[n - 1]["params"]["type"], "mouseReleased");
    assert_eq!(mouse_events[n - 1]["params"]["x"], 420.0);
    assert_eq!(mouse_events[n - 1]["params"]["y"], 310.0);

    let _ = page.close().await;
    server.abort();
}

#[tokio::test]
async fn turnstile_solver_uses_minimum_jerk_curve_without_runtime_enable() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let presses = Arc::new(AtomicUsize::new(0));
    let recorded = Arc::new(Mutex::new(Vec::<Value>::new()));
    let presses_srv = Arc::clone(&presses);
    let log_srv = Arc::clone(&recorded);

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(raw))) = socket.next().await {
            let cmd: Value = serde_json::from_str(&raw).unwrap();
            let method = cmd["method"].as_str().unwrap_or_default();
            log_srv.lock().unwrap().push(cmd.clone());
            let cleared = presses_srv.load(Ordering::SeqCst) >= 1;
            let result = match method {
                "Target.createTarget" => json!({"targetId": "cf-tab"}),
                "Target.attachToTarget" => json!({"sessionId": "cf-page"}),
                "Page.createIsolatedWorld" => json!({"executionContextId": 9}),
                "Target.getTargets" => json!({"targetInfos": []}),
                "Page.getFrameTree" if cleared => json!({"frameTree": {
                    "frame": {"id": "cf-tab", "url": "https://protected.example/"}
                }}),
                "Page.getFrameTree" => json!({"frameTree": {
                    "frame": {"id": "cf-tab", "url": "https://protected.example/"},
                    "childFrames": [{"frame": {
                        "id": "cf-widget",
                        "url": "https://challenges.cloudflare.com/cdn-cgi/challenge-platform/h/b/turnstile/if/ov2/"
                    }}]
                }}),
                "DOM.getFrameOwner" => json!({"backendNodeId": 42, "nodeId": 0}),
                "DOM.getBoxModel" => json!({"model": {
                    "width": 300, "height": 65,
                    "border": [180.0, 260.0, 480.0, 260.0, 480.0, 325.0, 180.0, 325.0]
                }}),
                "DOM.getDocument" => json!({"root": {
                    "nodeId": 1, "backendNodeId": 1, "nodeType": 9, "nodeName": "#document",
                    "localName": "", "nodeValue": ""
                }}),
                "DOM.getOuterHTML" => {
                    let html = if cleared {
                        "<html><head><title>OK</title></head><body><main>Cleared</main></body></html>"
                    } else {
                        "<html><head><title>Just a moment...</title></head><body><script>window._cf_chl_opt={};window.__cf={cType: 'managed'};</script></body></html>"
                    };
                    json!({"outerHTML": html})
                }
                "Runtime.callFunctionOn" => {
                    json!({"result": {"type": "string", "value": "complete"}})
                }
                "Input.dispatchMouseEvent" => {
                    if cmd["params"]["type"] == "mousePressed" {
                        presses_srv.fetch_add(1, Ordering::SeqCst);
                    }
                    json!({})
                }
                _ => json!({}),
            };
            socket
                .send(Message::Text(
                    json!({"id": cmd["id"], "result": result})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
        }
    });

    let client = BrowserClient::connect_with_backend(&endpoint, BrowserBackend::Chrome)
        .await
        .unwrap();
    let page = client.open_page(false).await.unwrap();
    solve_cloudflare(&page, 5_000.0).await.unwrap();

    let cmds = recorded.lock().unwrap().clone();
    assert!(
        !cmds.iter().any(|c| c["method"] == "Runtime.enable"),
        "Turnstile solver must never enable Runtime"
    );
    let moves = cmds
        .iter()
        .filter(|c| {
            c["method"] == "Input.dispatchMouseEvent" && c["params"]["type"] == "mouseMoved"
        })
        .count();
    assert!(
        moves >= 10,
        "Turnstile click must sweep along minimum-jerk curve (saw {moves} mouseMoved)"
    );
    assert_eq!(presses.load(Ordering::SeqCst), 1);

    let _ = page.close().await;
    server.abort();
}

// ============================================================================
// 3. Zero-Leak Stealth Script & injected.js Syntax + Descriptor Invariants
// ============================================================================

#[test]
fn stealth_scripts_preserve_zero_leak_invariants_and_valid_js_descriptors() {
    let stealth = PageSettings::zero_leak_stealth_script();
    for script in [stealth, INJECTED_JS] {
        assert!(script.contains("Function.prototype") || script.contains("g.Function.prototype"));
        assert!(script.contains("new WeakMap()"));
        assert!(script.contains("new Proxy(nativeToString"));
        assert!(script.contains("get webdriver"));
        assert!(script.contains("Permissions"));
        assert!(script.contains("chromeObj.runtime"));
        assert!(script.contains("chromeObj.app"));
        assert!(script.contains("chromeObj.csi"));
        assert!(script.contains("chromeObj.loadTimes"));
        assert!(script.contains("0x9245"));
        assert!(script.contains("0x9246"));
        // Must never attach global Symbol.for markers onto window.
        assert!(!script.contains("Symbol.for("));
    }
    assert!(INJECTED_JS.contains("Object.defineProperty(globalThis, '__rsx'"));
    assert!(INJECTED_JS.contains("enumerable: false"));

    // If Node.js is installed, execute both scripts inside isolated V8 realms
    // to verify real runtime syntax, property descriptors, and zero leaks.
    let node_ok = Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !node_ok {
        return;
    }

    let harness = r#"
const vm = require('vm');
const assert = require('assert');
const stealthSrc = process.env.STEALTH_SRC;
const injectedSrc = process.env.INJECTED_SRC;

// Syntax check both scripts.
new vm.Script(stealthSrc, { filename: 'zero_leak_stealth.js' });
new vm.Script(injectedSrc, { filename: 'injected.js' });

async function verifyStealth(platform, expectedVendorSub, expectedRendererSub) {
  const ctx = vm.createContext({
    console,
    performance: { timeOrigin: 1700000000000, now: () => 42.5 },
  });
  vm.runInContext(`
    function Navigator() {}
    Object.defineProperty(Navigator.prototype, 'webdriver', {
      get() { return true; },
      enumerable: true,
      configurable: true,
    });
    Object.defineProperty(Navigator.prototype, 'platform', {
      get() { return ${JSON.stringify(platform)}; },
      enumerable: true,
      configurable: true,
    });
    globalThis.navigator = Object.create(Navigator.prototype);
    globalThis.Notification = { permission: 'default' };
    function Permissions() {}
    Permissions.prototype.query = function query(desc) {
      return Promise.resolve({ state: 'denied', name: desc.name, onchange: null });
    };
    globalThis.Permissions = Permissions;
    globalThis.navigator.permissions = Object.create(Permissions.prototype);
    function WebGLRenderingContext() {}
    WebGLRenderingContext.prototype.getParameter = function getParameter(p) {
      if (p === 0x9245) return 'Google Inc. (Google)';
      if (p === 0x9246) return 'ANGLE (Google, Vulkan 1.3.0 (SwiftShader Device (Subzero)), SwiftShader)';
      return 16384;
    };
    globalThis.WebGLRenderingContext = WebGLRenderingContext;
    globalThis.WebGL2RenderingContext = function WebGL2RenderingContext() {};
    globalThis.WebGL2RenderingContext.prototype.getParameter = WebGLRenderingContext.prototype.getParameter;
  `, ctx);

  const beforeKeys = new Set(vm.runInContext('Object.getOwnPropertyNames(globalThis)', ctx));
  vm.runInContext(stealthSrc, ctx);
  const afterKeys = Array.from(vm.runInContext('Object.getOwnPropertyNames(globalThis)', ctx));
  const addedKeys = afterKeys.filter((k) => !beforeKeys.has(k));
  assert.deepStrictEqual(addedKeys, ['chrome'], 'only standard window.chrome may be added: ' + addedKeys);
  assert.strictEqual(vm.runInContext('Object.getOwnPropertySymbols(globalThis).length', ctx), 0);

  // navigator.webdriver must be prototype-clean false (not an own property).
  assert.strictEqual(vm.runInContext('navigator.webdriver', ctx), false);
  assert.strictEqual(vm.runInContext('Object.prototype.hasOwnProperty.call(navigator, "webdriver")', ctx), false);
  assert.strictEqual(
    vm.runInContext('Function.prototype.toString.call(Object.getOwnPropertyDescriptor(Object.getPrototypeOf(navigator), "webdriver").get)', ctx),
    'function get webdriver() { [native code] }'
  );

  // Function.prototype.toString masking & descriptor shape.
  assert.strictEqual(
    vm.runInContext('Function.prototype.toString.toString()', ctx),
    'function toString() { [native code] }'
  );
  assert.strictEqual(
    vm.runInContext('Object.getOwnPropertyDescriptor(Function.prototype, "toString").enumerable', ctx),
    false
  );
  assert.strictEqual(
    vm.runInContext('(() => { try { new Function.prototype.toString(); return false; } catch (e) { return e instanceof TypeError; } })()', ctx),
    true
  );

  // Permissions.query consistency.
  const permState = await vm.runInContext('navigator.permissions.query({ name: "notifications" }).then(r => r.state)', ctx);
  assert.strictEqual(permState, 'prompt');
  assert.strictEqual(
    vm.runInContext('Function.prototype.toString.call(Permissions.prototype.query)', ctx),
    'function query() { [native code] }'
  );

  // window.chrome shape & native toString.
  assert.strictEqual(vm.runInContext('typeof chrome.csi === "function" && typeof chrome.loadTimes === "function"', ctx), true);
  assert.strictEqual(vm.runInContext('chrome.csi().tran', ctx), 15);
  assert.strictEqual(vm.runInContext('chrome.loadTimes().connectionInfo', ctx), 'h2');
  assert.strictEqual(vm.runInContext('chrome.app.isInstalled', ctx), false);
  assert.strictEqual(vm.runInContext('chrome.runtime.id', ctx), undefined);
  assert.strictEqual(vm.runInContext('Function.prototype.toString.call(chrome.csi)', ctx), 'function csi() { [native code] }');
  assert.strictEqual(vm.runInContext('Function.prototype.toString.call(chrome.runtime.connect)', ctx), 'function connect() { [native code] }');

  // WebGL software-renderer masking aligned with platform.
  const vendor = vm.runInContext('WebGLRenderingContext.prototype.getParameter(0x9245)', ctx);
  const renderer = vm.runInContext('WebGLRenderingContext.prototype.getParameter(0x9246)', ctx);
  assert(vendor.includes(expectedVendorSub), 'vendor mismatch: ' + vendor);
  assert(renderer.includes(expectedRendererSub), 'renderer mismatch: ' + renderer);
  assert(!/SwiftShader/i.test(renderer), 'SwiftShader leaked: ' + renderer);
  assert.strictEqual(vm.runInContext('WebGLRenderingContext.prototype.getParameter(0x0D33)', ctx), 16384);
  assert.strictEqual(
    vm.runInContext('Function.prototype.toString.call(WebGLRenderingContext.prototype.getParameter)', ctx),
    'function getParameter() { [native code] }'
  );
}

(async () => {
  await verifyStealth('Win32', 'Intel', 'Direct3D11');
  await verifyStealth('MacIntel', 'Apple', 'Metal');
  await verifyStealth('Linux x86_64', 'Intel', 'Mesa');

  // Verify injected.js installs non-enumerable __rsx and clean auditStealth.
  const iso = vm.createContext({
    console,
    performance: { timeOrigin: 1700000000000, now: () => 12.0 },
    document: {
      body: {
        getBoundingClientRect: () => ({ x: 10, y: 20, left: 10, top: 20, width: 100, height: 50, right: 110, bottom: 70 }),
        getClientRects: () => [{ x: 10, y: 20, left: 10, top: 20, width: 100, height: 50, right: 110, bottom: 70 }],
      },
    },
  });
  vm.runInContext('globalThis.navigator = Object.create({ webdriver: false, platform: "Win32" });', iso);
  assert.strictEqual(vm.runInContext(injectedSrc, iso), true);
  assert.strictEqual(vm.runInContext('Object.keys(globalThis).includes("__rsx")', iso), false);
  assert.strictEqual(vm.runInContext('globalThis.__rsx.applyStealthHardening(globalThis)', iso), true);
  const audit = vm.runInContext('globalThis.__rsx.auditStealth(globalThis)', iso);
  assert.strictEqual(audit.webdriver, false);
  assert.strictEqual(audit.webdriverOwn, false);
  assert.strictEqual(audit.toStringNative, true);
  assert.strictEqual(audit.toStringEnumerable, false);
  assert.strictEqual(audit.hasChrome, true);
  assert.strictEqual(audit.rectConsistent, true);
})().catch((err) => {
  console.error(err);
  process.exit(1);
});
"#;

    let output = Command::new("node")
        .arg("-e")
        .arg(harness)
        .env("STEALTH_SRC", stealth)
        .env("INJECTED_SRC", INJECTED_JS)
        .output()
        .expect("run node stealth verifier");
    assert!(
        output.status.success(),
        "node stealth verification failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

// ============================================================================
// 4. Fast-Exit Content Readiness (Chrome vs Obscura & Late-Hydrated SPAs)
// ============================================================================

#[test]
fn chrome_fast_exit_avoids_obscura_8s_tax_while_catching_late_hydrated_spas() {
    // 1. Rich content exits immediately on Chrome (0 ms D-048 tax).
    let rich = PageActivity {
        text: Some(CHROME_RICH_FAST_EXIT_TEXT + 50),
        nodes: Some(120),
    };
    assert_eq!(
        evaluate_content_readiness(
            BrowserBackend::Chrome,
            Duration::from_millis(50),
            rich,
            Some(120),
            false,
            Duration::ZERO,
        ),
        FastExitVerdict::ExitRich
    );

    // 2. Empty SPA shell on Chrome waits during hydration grace and while mutating or in-flight.
    let empty_shell = PageActivity {
        text: Some(0),
        nodes: Some(12),
    };
    assert_eq!(
        evaluate_content_readiness(
            BrowserBackend::Chrome,
            CHROME_SPA_HYDRATION_GRACE - Duration::from_millis(50),
            empty_shell,
            Some(12),
            false,
            Duration::from_millis(550),
        ),
        FastExitVerdict::WaitHydration
    );
    assert_eq!(
        evaluate_content_readiness(
            BrowserBackend::Chrome,
            Duration::from_secs(2),
            empty_shell,
            Some(12),
            true,
            CHROME_THIN_PAGE_QUIET,
        ),
        FastExitVerdict::WaitInFlight
    );
    assert_eq!(
        evaluate_content_readiness(
            BrowserBackend::Chrome,
            Duration::from_secs(2),
            PageActivity {
                text: Some(40),
                nodes: Some(25)
            },
            Some(12),
            false,
            CHROME_THIN_PAGE_QUIET,
        ),
        FastExitVerdict::WaitHydration
    );

    // 3. Once settled and quiet on Chrome, thin page exits cleanly at ~1.5 s instead of 8 s.
    let short_settled = PageActivity {
        text: Some(45),
        nodes: Some(25),
    };
    assert_eq!(
        evaluate_content_readiness(
            BrowserBackend::Chrome,
            Duration::from_secs(2),
            short_settled,
            Some(25),
            false,
            CHROME_THIN_PAGE_QUIET,
        ),
        FastExitVerdict::ExitSettled
    );
    // Obscura preserves the full 8 s D-048 base floor on the same thin page.
    assert_eq!(
        evaluate_content_readiness(
            BrowserBackend::Obscura,
            Duration::from_secs(2),
            short_settled,
            Some(25),
            false,
            CHROME_THIN_PAGE_QUIET,
        ),
        FastExitVerdict::WaitBaseFloor
    );

    // 4. NavReadinessTracker::observe_chrome_fast_exit fast-exits rich idle pages
    //    while keeping thin/in-flight SPAs and rejecting WAF challenges.
    let mut tracker = NavReadinessTracker::default();
    let rich_interactive = NavProbe {
        href: "https://example.test/article".into(),
        ready_state: "interactive".into(),
        title: "Article".into(),
        text_len: RICH_STABLE_FAST_EXIT_TEXT_MIN,
    };
    assert_eq!(
        tracker.observe_chrome_fast_exit(
            &rich_interactive,
            "https://example.test/article",
            None,
            false
        ),
        PostCommitReadiness::ReadyState
    );

    // Same page with in-flight data fetches still waits for second interactive probe.
    let mut tracker_inflight = NavReadinessTracker::default();
    assert_eq!(
        tracker_inflight.observe_chrome_fast_exit(
            &rich_interactive,
            "https://example.test/article",
            None,
            true
        ),
        PostCommitReadiness::NotReady
    );

    // Rich loading page exits after RICH_STABLE_FAST_EXIT_PROBES (2) stable probes.
    let mut tracker_loading = NavReadinessTracker::default();
    let rich_loading = NavProbe {
        ready_state: "loading".into(),
        ..rich_interactive.clone()
    };
    for i in 1..=RICH_STABLE_FAST_EXIT_PROBES {
        let res = tracker_loading.observe_chrome_fast_exit(
            &rich_loading,
            "https://example.test/article",
            None,
            false,
        );
        if i < RICH_STABLE_FAST_EXIT_PROBES {
            assert_eq!(res, PostCommitReadiness::NotReady);
        } else {
            assert_eq!(res, PostCommitReadiness::StableLoading);
        }
    }

    // WAF interstitial is never accepted even with rich text.
    let waf_probe = NavProbe {
        title: "Just a moment...".into(),
        ready_state: "complete".into(),
        ..rich_interactive
    };
    assert_eq!(
        tracker.observe_chrome_fast_exit(&waf_probe, "https://example.test/article", None, false),
        PostCommitReadiness::NotReady
    );
    assert!(!probe_expression().contains("innerText"));
}

// ============================================================================
// 5. Micro-Benchmarks (prints metrics with `--release -- --nocapture`)
// ============================================================================

#[test]
fn bench_minimum_jerk_trajectory_and_fast_exit_readiness() {
    let iters: usize = 10_000;
    let start = Instant::now();
    let mut acc_x = 0.0_f64;
    let mut total_pts = 0usize;
    for i in 0..iters {
        let cfg = HumanTrajectoryConfig::zero_delay(i as u64 + 1);
        let to_x = 180.0 + f64::from((i % 1200) as u32);
        let to_y = 120.0 + f64::from(((i * 7) % 800) as u32);
        let pts = plan_human_trajectory((80.0, 90.0), (to_x, to_y), &cfg);
        total_pts += pts.len();
        acc_x += pts.last().map_or(0.0, |p| p.x);
    }
    let traj_elapsed = start.elapsed();
    let traj_ns_per_op = traj_elapsed.as_nanos() as f64 / iters as f64;
    assert!(acc_x > 0.0 && total_pts >= iters * 8);

    let ready_iters: usize = 100_000;
    let start_ready = Instant::now();
    let mut exits = 0usize;
    let probe = NavProbe {
        href: "https://example.test/article".into(),
        ready_state: "interactive".into(),
        title: "Article".into(),
        text_len: RICH_STABLE_FAST_EXIT_TEXT_MIN,
    };
    for i in 0..ready_iters {
        let mut tracker = NavReadinessTracker::default();
        if tracker.observe_chrome_fast_exit(
            &probe,
            "https://example.test/article",
            None,
            i % 4 == 0,
        ) != PostCommitReadiness::NotReady
        {
            exits += 1;
        }
        let v = evaluate_content_readiness(
            BrowserBackend::Chrome,
            Duration::from_millis(1800),
            PageActivity {
                text: Some(if i % 2 == 0 { 600 } else { 40 }),
                nodes: Some(40),
            },
            Some(40),
            false,
            CHROME_THIN_PAGE_QUIET,
        );
        if v.should_exit() {
            exits += 1;
        }
    }
    let ready_elapsed = start_ready.elapsed();
    let ready_ns_per_op = ready_elapsed.as_nanos() as f64 / ready_iters as f64;
    assert!(exits > ready_iters);

    println!(
        "[L4-05 bench] plan_human_trajectory: {iters} runs ({total_pts} pts) in {:?} ({traj_ns_per_op:.1} ns/trajectory)",
        traj_elapsed
    );
    println!(
        "[L4-05 bench] fast_exit_readiness:   {ready_iters} evals in {:?} ({ready_ns_per_op:.1} ns/eval)",
        ready_elapsed
    );
}
