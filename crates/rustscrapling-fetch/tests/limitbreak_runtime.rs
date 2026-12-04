//! Deterministic localhost integration tests for LimitBreak runtime wiring
//! (playbooks, native Rust weighted proxy rotator, challenge hooks, and
//! disabled-mode isolation).

use rustscrapling_fetch::{
    BrowserBackend, BrowserFuture, FetchErrorKind, FetchOptions, FetchResponse, FetchTier, Fetcher,
    LimitBreakConfig, LimitBreakProfile, LimitBreakRuntime,
};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rustscrapling-lb-test-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct MockBrowser {
    calls: Arc<AtomicUsize>,
    html: String,
}

impl BrowserBackend for MockBrowser {
    fn fetch<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
        let calls = Arc::clone(&self.calls);
        let html = self.html.clone();
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(FetchResponse {
                status: 200,
                final_url: url.to_owned(),
                headers: vec![("content-type".into(), "text/html; charset=utf-8".into())],
                body: html.into_bytes(),
                tier: FetchTier::Browser,
                protocol: Some("CDP".into()),
                clearance: None,
            })
        })
    }
}

struct LocalServer {
    addr: String,
    hits: Arc<AtomicUsize>,
    last_request: Arc<Mutex<String>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl LocalServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&str) -> (u16, Vec<(&'static str, &'static str)>, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let hits = Arc::new(AtomicUsize::new(0));
        let last_request = Arc::new(Mutex::new(String::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let handler = Arc::new(handler);

        let (hits_c, last_c, stop_c) = (
            Arc::clone(&hits),
            Arc::clone(&last_request),
            Arc::clone(&stop),
        );
        let thread = std::thread::spawn(move || {
            while !stop_c.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let hits_c = Arc::clone(&hits_c);
                        let last_c = Arc::clone(&last_c);
                        let handler = Arc::clone(&handler);
                        std::thread::spawn(move || {
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                            let mut buf = Vec::new();
                            let mut chunk = [0u8; 2048];
                            while buf.len() < 16384 && !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                match stream.read(&mut chunk) {
                                    Ok(0) | Err(_) => break,
                                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                                }
                            }
                            let req = String::from_utf8_lossy(&buf).into_owned();
                            if req.is_empty() {
                                return;
                            }
                            hits_c.fetch_add(1, Ordering::SeqCst);
                            *last_c.lock().unwrap() = req.clone();
                            let (status, headers, body) = handler(&req);
                            let reason = match status {
                                200 => "OK",
                                403 => "Forbidden",
                                502 => "Bad Gateway",
                                503 => "Service Unavailable",
                                _ => "Status",
                            };
                            let mut reply = format!("HTTP/1.1 {status} {reason}\r\n");
                            for (k, v) in headers {
                                reply.push_str(&format!("{k}: {v}\r\n"));
                            }
                            reply.push_str(&format!(
                                "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            ));
                            let _ = stream.write_all(reply.as_bytes());
                        });
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            hits,
            last_request,
            stop,
            thread: Some(thread),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }
}

impl Drop for LocalServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn direct_http() -> HttpClient {
    HttpClient::new(HttpOptions {
        direct: true,
        retries: 0,
        ..HttpOptions::default()
    })
    .unwrap()
}

fn proxy_capable_http() -> HttpClient {
    HttpClient::new(HttpOptions {
        direct: false,
        retries: 0,
        ..HttpOptions::default()
    })
    .unwrap()
}

fn rich_article(title: &str, body: &str) -> String {
    format!(
        "<!doctype html><html><head><title>{title}</title></head><body><main><h1 class=\"fqn\">{title}</h1><div id=\"main-content\"><p>{body}</p><p>Deterministic localhost article body with enough visible content for HTTP acceptance testing without escalating to browser tiers.</p></div></main></body></html>"
    )
}

#[tokio::test]
async fn disabled_mode_never_touches_playbooks_or_hooks() {
    let server = LocalServer::start(|_| {
        (
            200,
            vec![("Content-Type", "text/html; charset=utf-8")],
            rich_article("Plain Page", "No limitbreak headers expected here."),
        )
    });
    let fetcher = Fetcher::new(direct_http(), FetchOptions::default());
    assert!(fetcher.limitbreak().is_none());
    let resp = fetcher
        .fetch(HttpRequest::get(server.url("/page")), FetchTier::Auto)
        .await
        .unwrap();
    assert_eq!(resp.status, 200);
    assert_eq!(resp.tier, FetchTier::Http);
    let raw_req = server.last_request.lock().unwrap().to_ascii_lowercase();
    assert!(!raw_req.contains("x-playbook-test"));
}

#[tokio::test]
async fn playbook_preferred_tier_headers_and_extract_selectors_take_effect() {
    let dir = scratch("playbook-wiring");
    std::fs::create_dir_all(dir.join("playbooks")).unwrap();
    std::fs::write(
        dir.join("playbooks/local-browser.playbook.json"),
        r##"{
            "contract_version": 1,
            "id": "local-browser",
            "domain_pattern": "127.0.0.1",
            "preferred_tier": "browser",
            "headers": {"X-Playbook-Test": "lb-v1"},
            "extract_selectors": {"title": "h1.fqn", "content": "#main-content"}
        }"##,
    )
    .unwrap();

    let server = LocalServer::start(|_| {
        (
            200,
            vec![("Content-Type", "text/html; charset=utf-8")],
            rich_article("From HTTP", "HTTP body."),
        )
    });
    let browser_calls = Arc::new(AtomicUsize::new(0));
    let browser = Arc::new(MockBrowser {
        calls: Arc::clone(&browser_calls),
        html: rich_article("From Browser", "Rendered browser body."),
    });

    let lb = Arc::new(
        LimitBreakRuntime::load(LimitBreakConfig {
            limitbreak: true,
            profile: Some(LimitBreakProfile::Reliability),
            explicit_profile: Some(LimitBreakProfile::Reliability),
            extra_dir: Some(dir.clone()),
            proxies: Vec::new(),
            proxy_state_path: None,
            load_default_plugin_dirs: false,
        })
        .unwrap(),
    );
    let fetcher = Fetcher::new(direct_http(), FetchOptions::default())
        .with_browser(browser)
        .with_limitbreak(Arc::clone(&lb));

    // `preferred_tier = "browser"` skips HTTP completely on `auto`.
    let resp = fetcher
        .fetch(HttpRequest::get(server.url("/doc")), FetchTier::Auto)
        .await
        .unwrap();
    assert_eq!(resp.tier, FetchTier::Browser);
    assert_eq!(browser_calls.load(Ordering::SeqCst), 1);
    assert_eq!(server.hits.load(Ordering::SeqCst), 0);

    let html = String::from_utf8(resp.body).unwrap();
    let receipt = lb.extract_for_url(&resp.final_url, &html).unwrap();
    assert_eq!(receipt.playbook.as_deref(), Some("local-browser"));
    let extracted = receipt.extracted.unwrap();
    assert_eq!(
        extracted.get("title").map(String::as_str),
        Some("From Browser")
    );
    assert!(extracted["content"].contains("Rendered browser body."));

    // Now verify playbook headers reach the HTTP server when `preferred_tier = "http"`.
    std::fs::write(
        dir.join("playbooks/local-browser.playbook.json"),
        r#"{
            "contract_version": 1,
            "id": "local-http",
            "domain_pattern": "127.0.0.1",
            "preferred_tier": "http",
            "headers": {"X-Playbook-Test": "lb-http-header"},
            "extract_selectors": {"title": "h1.fqn"}
        }"#,
    )
    .unwrap();
    let lb_http = Arc::new(
        LimitBreakRuntime::load(LimitBreakConfig {
            limitbreak: true,
            profile: Some(LimitBreakProfile::Reliability),
            explicit_profile: Some(LimitBreakProfile::Reliability),
            extra_dir: Some(dir.clone()),
            proxies: Vec::new(),
            proxy_state_path: None,
            load_default_plugin_dirs: false,
        })
        .unwrap(),
    );
    let fetcher_http =
        Fetcher::new(direct_http(), FetchOptions::default()).with_limitbreak(lb_http);
    let resp_http = fetcher_http
        .fetch(HttpRequest::get(server.url("/doc")), FetchTier::Auto)
        .await
        .unwrap();
    assert_eq!(resp_http.tier, FetchTier::Http);
    assert_eq!(server.hits.load(Ordering::SeqCst), 1);
    let raw_req = server.last_request.lock().unwrap().to_ascii_lowercase();
    assert!(
        raw_req.contains("x-playbook-test: lb-http-header"),
        "{raw_req}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn native_rust_proxy_rotator_retries_reports_and_avoids_python_overhead() {
    let dir = scratch("proxy-e2e");
    let state_path = dir.join("proxy_state.json");

    // Local forward proxy 1: always fails with 502.
    let bad_proxy = LocalServer::start(|_| {
        (
            502,
            vec![("Content-Type", "text/plain")],
            "Bad Gateway".into(),
        )
    });
    // Local forward proxy 2: serves valid HTML article directly as a forward proxy.
    let good_proxy = LocalServer::start(|_| {
        (
            200,
            vec![("Content-Type", "text/html; charset=utf-8")],
            rich_article(
                "Via Good Proxy",
                "Proxied content delivered deterministically.",
            ),
        )
    });

    let bad_url = format!("http://user:topsecret1@{}/", bad_proxy.addr);
    let good_url = format!("http://user:topsecret2@{}/", good_proxy.addr);

    let lb = Arc::new(
        LimitBreakRuntime::load(LimitBreakConfig {
            limitbreak: true,
            profile: Some(LimitBreakProfile::Reliability),
            explicit_profile: Some(LimitBreakProfile::Reliability),
            extra_dir: None,
            proxies: vec![bad_url.clone(), good_url.clone()],
            proxy_state_path: Some(state_path.clone()),
            load_default_plugin_dirs: false,
        })
        .unwrap(),
    );

    // Hot-path proxy selection must be pure Rust (far below the 35ms Python subprocess cost).
    let start = Instant::now();
    for _ in 0..1000 {
        let _ = lb.select_proxy().unwrap().unwrap();
    }
    let avg_us = start.elapsed().as_micros() as f64 / 1000.0;
    assert!(
        avg_us < 1000.0,
        "expected sub-ms Rust selection, got {avg_us} us"
    );

    let fetcher = Fetcher::new(proxy_capable_http(), FetchOptions::default())
        .with_limitbreak(Arc::clone(&lb));

    // Request 1 tries bad_proxy (502 -> fail), then retries on good_proxy (200 -> ok).
    let resp1 = fetcher
        .fetch(
            HttpRequest::get("http://example.invalid/page1"),
            FetchTier::Http,
        )
        .await
        .unwrap();
    assert_eq!(resp1.status, 200);
    assert_eq!(bad_proxy.hits.load(Ordering::SeqCst), 1);
    assert_eq!(good_proxy.hits.load(Ordering::SeqCst), 1);

    // Request 2 selects good_proxy immediately (0 additional hits to bad_proxy).
    let resp2 = fetcher
        .fetch(
            HttpRequest::get("http://example.invalid/page2"),
            FetchTier::Http,
        )
        .await
        .unwrap();
    assert_eq!(resp2.status, 200);
    assert_eq!(bad_proxy.hits.load(Ordering::SeqCst), 1);
    assert_eq!(good_proxy.hits.load(Ordering::SeqCst), 2);

    // Private state file exists, is 0600, and contains zero credentials.
    let disk = std::fs::read_to_string(&state_path).unwrap();
    assert!(!disk.contains("topsecret1"), "{disk}");
    assert!(!disk.contains("topsecret2"), "{disk}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&state_path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn challenge_hook_fires_only_on_challenges_and_failures_are_typed_errors() {
    let dir = scratch("challenge-hook");
    let marker = dir.join("hook_calls.log");
    std::fs::create_dir_all(dir.join("providers")).unwrap();

    let write_hook = |script: &str| {
        std::fs::write(dir.join("providers/hook.py"), script).unwrap();
        std::fs::write(
            dir.join("providers/hook.plugin.json"),
            r#"{
                "contract_version": 1,
                "id": "test-challenge-hook",
                "kind": "provider",
                "version": "0.1.0",
                "entry": "python3 providers/hook.py",
                "domain_patterns": ["*"],
                "capabilities": ["challenge_hook"],
                "enabled": true,
                "timeout_ms": 5000
            }"#,
        )
        .unwrap();
    };

    let server = LocalServer::start(|req| {
        let first_line = req.lines().next().unwrap_or("");
        if first_line.contains("/ok") {
            return (
                200,
                vec![("Content-Type", "text/html; charset=utf-8")],
                rich_article("Normal Page", "No challenge here."),
            );
        }
        if first_line.contains("/plain-403") {
            return (
                403,
                vec![("Content-Type", "text/plain")],
                "Forbidden".into(),
            );
        }
        if req
            .to_ascii_lowercase()
            .contains("cookie: cf_clearance=solved-token")
        {
            return (
                200,
                vec![("Content-Type", "text/html; charset=utf-8")],
                rich_article("Solved Page", "Challenge cleared via hook replay."),
            );
        }
        (
            403,
            vec![
                ("Content-Type", "text/html; charset=utf-8"),
                ("cf-mitigated", "challenge"),
            ],
            "<html><head><title>Just a moment...</title></head><body>Cloudflare checking your browser before accessing</body></html>".into(),
        )
    });

    // 1) Hook that fails with ok=false.
    write_hook(&format!(
        "import json, pathlib, sys\npathlib.Path({:?}).open('a').write('called\\n')\nprint(json.dumps({{'contract_version': 1, 'ok': False, 'error': 'solver api key missing'}}))\n",
        marker
    ));
    let lb_fail = Arc::new(
        LimitBreakRuntime::load(LimitBreakConfig {
            limitbreak: true,
            profile: Some(LimitBreakProfile::Reliability),
            explicit_profile: Some(LimitBreakProfile::Reliability),
            extra_dir: Some(dir.clone()),
            proxies: Vec::new(),
            proxy_state_path: None,
            load_default_plugin_dirs: false,
        })
        .unwrap(),
    );
    let fetcher_fail =
        Fetcher::new(direct_http(), FetchOptions::default()).with_limitbreak(lb_fail);

    // Normal 200 page: hook MUST NOT be called.
    let ok_resp = fetcher_fail
        .fetch(HttpRequest::get(server.url("/ok")), FetchTier::Auto)
        .await
        .unwrap();
    assert_eq!(ok_resp.status, 200);
    assert!(!marker.exists(), "hook must not run on normal 200 pages");

    // Plain 403 refusal without challenge markers: hook MUST NOT be called.
    let plain_err = fetcher_fail
        .fetch(HttpRequest::get(server.url("/plain-403")), FetchTier::Auto)
        .await
        .unwrap_err();
    assert_eq!(plain_err.kind, FetchErrorKind::Blocked);
    assert!(!marker.exists(), "hook must not run on non-challenge 403");

    // Challenge page with failing hook: returns typed Plugin error (never fake success).
    let hook_err = fetcher_fail
        .fetch(HttpRequest::get(server.url("/challenge")), FetchTier::Auto)
        .await
        .unwrap_err();
    assert_eq!(hook_err.kind, FetchErrorKind::Plugin);
    assert!(
        hook_err.message.contains("solver api key missing"),
        "{hook_err}"
    );
    assert_eq!(std::fs::read_to_string(&marker).unwrap().lines().count(), 1);

    // 2) Hook that returns ok=true with empty data: MUST STILL fail with typed Plugin error.
    write_hook(&format!(
        "import json, pathlib, sys\npathlib.Path({:?}).open('a').write('empty\\n')\nprint(json.dumps({{'contract_version': 1, 'ok': True, 'data': {{}}}}))\n",
        marker
    ));
    let lb_empty = Arc::new(
        LimitBreakRuntime::load(LimitBreakConfig {
            limitbreak: true,
            profile: Some(LimitBreakProfile::Reliability),
            explicit_profile: Some(LimitBreakProfile::Reliability),
            extra_dir: Some(dir.clone()),
            proxies: Vec::new(),
            proxy_state_path: None,
            load_default_plugin_dirs: false,
        })
        .unwrap(),
    );
    let fetcher_empty =
        Fetcher::new(direct_http(), FetchOptions::default()).with_limitbreak(lb_empty);
    let empty_err = fetcher_empty
        .fetch(HttpRequest::get(server.url("/challenge")), FetchTier::Auto)
        .await
        .unwrap_err();
    assert_eq!(empty_err.kind, FetchErrorKind::Plugin);

    // 3) Hook that returns valid clearance cookie: replays and succeeds.
    write_hook(&format!(
        "import json, pathlib, sys\npathlib.Path({:?}).open('a').write('solved\\n')\nprint(json.dumps({{'contract_version': 1, 'ok': True, 'data': {{'cookies': {{'cf_clearance': 'solved-token'}}}}}}))\n",
        marker
    ));
    let lb_ok = Arc::new(
        LimitBreakRuntime::load(LimitBreakConfig {
            limitbreak: true,
            profile: Some(LimitBreakProfile::Reliability),
            explicit_profile: Some(LimitBreakProfile::Reliability),
            extra_dir: Some(dir.clone()),
            proxies: Vec::new(),
            proxy_state_path: None,
            load_default_plugin_dirs: false,
        })
        .unwrap(),
    );
    let fetcher_ok = Fetcher::new(direct_http(), FetchOptions::default()).with_limitbreak(lb_ok);
    let solved = fetcher_ok
        .fetch(HttpRequest::get(server.url("/challenge")), FetchTier::Auto)
        .await
        .unwrap();
    assert_eq!(solved.status, 200);
    assert!(String::from_utf8_lossy(&solved.body).contains("Challenge cleared via hook replay."));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn standard_mode_keeps_user_playbooks_but_never_loads_challenge_hooks() {
    let dir = scratch("standard-mode-plugins");
    std::fs::create_dir_all(dir.join("providers")).unwrap();
    std::fs::create_dir_all(dir.join("playbooks")).unwrap();
    std::fs::write(
        dir.join("providers/hook.plugin.json"),
        r#"{
            "contract_version": 1,
            "id": "test-challenge-hook",
            "kind": "provider",
            "version": "0.1.0",
            "entry": "python3 providers/hook.py",
            "domain_patterns": ["*"],
            "capabilities": ["challenge_hook"],
            "enabled": true,
            "timeout_ms": 5000
        }"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("playbooks/user.playbook.json"),
        r#"{"contract_version": 1, "id": "user-site", "domain_pattern": "user.example.test", "preferred_tier": "http"}"#,
    )
    .unwrap();
    let load = |limitbreak: bool| {
        LimitBreakRuntime::load(LimitBreakConfig {
            limitbreak,
            profile: None,
            explicit_profile: None,
            extra_dir: Some(dir.clone()),
            proxies: Vec::new(),
            proxy_state_path: None,
            load_default_plugin_dirs: false,
        })
        .unwrap()
    };
    let standard = load(false);
    assert!(standard.challenge_hook().is_none());
    assert_eq!(
        standard
            .match_playbook_host("user.example.test")
            .map(|pb| pb.spec.id.as_str()),
        Some("user-site")
    );
    let limitbreak = load(true);
    assert_eq!(
        limitbreak.challenge_hook().map(|p| p.id.as_str()),
        Some("test-challenge-hook")
    );
}
