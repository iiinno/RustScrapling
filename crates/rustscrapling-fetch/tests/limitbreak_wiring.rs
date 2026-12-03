//! Verifies #47: LimitBreak playbooks, proxy_select/proxy_report providers,
//! and challenge_hook providers are wired into acquisition via `fetch_with_plugins`.

use rustscrapling_fetch::plugins::{apply_playbook_extraction, fetch_with_plugins};
use rustscrapling_fetch::{FetchOptions, FetchTier, Fetcher, PluginRegistry};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn scratch_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "rustscrapling-lb-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn direct_http() -> HttpClient {
    HttpClient::new(HttpOptions {
        direct: true,
        retries: 0,
        timeout: Duration::from_secs(5),
        ..HttpOptions::default()
    })
    .unwrap()
}

#[tokio::test]
async fn playbook_applies_headers_and_extract_selectors() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let seen_headers = Arc::new(Mutex::new(String::new()));
    let seen_clone = Arc::clone(&seen_headers);

    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            *seen_clone.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).into_owned();
            let body = "<html><body><h1 class=\"fqn\">rustscrapling</h1><div id=\"main-content\"><p>Fast adaptive scraping library in Rust with full playbook extraction support.</p></div></body></html>";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let dir = scratch_dir("playbook");
    std::fs::create_dir_all(dir.join("playbooks")).unwrap();
    std::fs::write(
        dir.join("playbooks/local.playbook.json"),
        r##"{
          "contract_version": 1,
          "id": "local-docs",
          "domain_pattern": "127.0.0.1",
          "preferred_tier": "http",
          "headers": {"X-Playbook-Applied": "limitbreak-ok"},
          "extract_selectors": {"title": "h1.fqn", "content": "#main-content"}
        }"##,
    )
    .unwrap();

    let reg = PluginRegistry::load_from_dir(&dir).unwrap();
    let fetcher = Fetcher::new(direct_http(), FetchOptions::default());
    let url = format!("http://{addr}/crate");
    let response = fetch_with_plugins(&fetcher, &reg, &[], HttpRequest::get(&url), FetchTier::Auto)
        .await
        .unwrap();
    assert_eq!(response.status, 200);

    let raw_req = seen_headers.lock().unwrap().to_ascii_lowercase();
    assert!(
        raw_req.contains("x-playbook-applied: limitbreak-ok"),
        "expected playbook header in request, got:\n{raw_req}"
    );

    let pb = reg.match_playbook("127.0.0.1").unwrap();
    let (decoded, _) = response.text();
    let extracted = apply_playbook_extraction(&decoded, pb);
    assert_eq!(
        extracted.get("title").map(String::as_str),
        Some("rustscrapling")
    );
    assert!(extracted
        .get("content")
        .is_some_and(|c| c.contains("Fast adaptive scraping library")));

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn proxy_select_and_proxy_report_are_wired_into_http_fetch() {
    let proxy_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let proxy_hits = Arc::new(Mutex::new(Vec::<String>::new()));
    let proxy_hits_clone = Arc::clone(&proxy_hits);

    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = proxy_listener.accept() {
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            proxy_hits_clone.lock().unwrap().push(req);
            let body = "<html><body><main><h1>Proxied Page</h1><p>Served through the proxy chosen by LimitBreak proxy_select provider.</p></main></body></html>";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let dir = scratch_dir("proxy");
    std::fs::create_dir_all(dir.join("providers")).unwrap();
    let report_log = dir.join("proxy_reports.json");
    let live_proxy = format!("http://{proxy_addr}");
    let dead_proxy = "http://127.0.0.1:1".to_owned();

    std::fs::write(
        dir.join("providers/proxy_rotator.py"),
        format!(
            r#"import json, pathlib, sys
req = json.loads(sys.stdin.read())
action = req.get("action", "")
payload = req.get("payload", {{}})
log_path = pathlib.Path({log_path:?})
if action == "select":
    proxies = payload.get("proxies", [])
    selected = proxies[-1]
    print(json.dumps({{"contract_version": 1, "ok": True, "data": {{"selected": selected}}}}))
elif action == "report":
    log_path.write_text(json.dumps(payload), encoding="utf-8")
    print(json.dumps({{"contract_version": 1, "ok": True, "data": {{"recorded": True}}}}))
else:
    print(json.dumps({{"contract_version": 1, "ok": False, "error": "unknown"}}))
"#,
            log_path = report_log.to_string_lossy()
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("providers/proxy-rotator.plugin.json"),
        r#"{
          "contract_version": 1,
          "id": "weighted-proxy-rotator",
          "kind": "provider",
          "version": "0.2.0",
          "entry": "python3 providers/proxy_rotator.py",
          "domain_patterns": ["*"],
          "capabilities": ["proxy_select", "proxy_report"],
          "enabled": true,
          "timeout_ms": 5000
        }"#,
    )
    .unwrap();

    let reg = PluginRegistry::load_from_dir(&dir).unwrap();
    let fetcher = Fetcher::new(direct_http(), FetchOptions::default());
    let pool = vec![dead_proxy, live_proxy.clone()];

    let response = fetch_with_plugins(
        &fetcher,
        &reg,
        &pool,
        HttpRequest::get("http://example.invalid/article"),
        FetchTier::Http,
    )
    .await
    .unwrap();
    assert_eq!(response.status, 200);
    assert!(String::from_utf8_lossy(&response.body).contains("Proxied Page"));
    assert_eq!(proxy_hits.lock().unwrap().len(), 1);

    let reported: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&report_log).unwrap()).unwrap();
    assert_eq!(reported["proxy"], live_proxy);
    assert_eq!(reported["success"], true);
    assert!(reported["elapsed_ms"].is_number());

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn challenge_hook_resolves_blocked_response() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    std::thread::spawn(move || {
        for stream in listener.incoming().flatten().take(2) {
            let mut stream = stream;
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            if req.contains("x-solver-token: cleared-123") {
                let body = "<html><body><main><h1>Challenge Cleared</h1><p>Real page content returned after challenge_hook supplied clearance header.</p></main></body></html>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            } else {
                let body = "<html><head><title>Just a moment...</title></head><body><div class=\"cf-chl-widget\">Verify you are human</div></body></html>";
                let resp = format!(
                    "HTTP/1.1 403 Forbidden\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        }
    });

    let dir = scratch_dir("challenge");
    std::fs::create_dir_all(dir.join("providers")).unwrap();
    std::fs::write(
        dir.join("providers/challenge_hook.py"),
        r#"import json, sys
req = json.loads(sys.stdin.read())
if req.get("action") == "solve":
    print(json.dumps({
        "contract_version": 1,
        "ok": True,
        "data": {"headers": {"X-Solver-Token": "cleared-123"}}
    }))
else:
    print(json.dumps({"contract_version": 1, "ok": False, "error": "unknown"}))
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("providers/challenge-solver.plugin.json"),
        r#"{
          "contract_version": 1,
          "id": "challenge-solver-hook",
          "kind": "provider",
          "version": "0.2.0",
          "entry": "python3 providers/challenge_hook.py",
          "domain_patterns": ["*"],
          "capabilities": ["challenge_hook"],
          "enabled": true,
          "timeout_ms": 5000
        }"#,
    )
    .unwrap();

    let reg = PluginRegistry::load_from_dir(&dir).unwrap();
    let fetcher = Fetcher::new(direct_http(), FetchOptions::default());
    let url = format!("http://{addr}/protected");
    let response = fetch_with_plugins(&fetcher, &reg, &[], HttpRequest::get(&url), FetchTier::Auto)
        .await
        .unwrap();
    assert_eq!(response.status, 200);
    assert!(String::from_utf8_lossy(&response.body).contains("Challenge Cleared"));

    let _ = std::fs::remove_dir_all(dir);
}
