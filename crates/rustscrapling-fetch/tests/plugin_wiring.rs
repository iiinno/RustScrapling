use rustscrapling_fetch::{
    extract_with_playbook, BrowserBackend, BrowserFuture, FetchOptions, FetchResponse, FetchTier,
    Fetcher, PluginRegistry,
};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rustscrapling-plugin-wiring-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn http_client() -> HttpClient {
    HttpClient::new(HttpOptions {
        direct: true,
        retries: 0,
        timeout: Duration::from_secs(3),
        ..Default::default()
    })
    .unwrap()
}

struct RecordedServer {
    url: String,
    seen_requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl RecordedServer {
    fn new(handler: impl Fn(&str) -> (u16, String) + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/page", listener.local_addr().unwrap());
        let seen_requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&seen_requests);
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let worker = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !stopping.load(Ordering::SeqCst) && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        let _ = socket.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = socket.set_write_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 4096];
                        let n = socket.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                        seen.lock().unwrap().push(req.clone());
                        let (status, body) = handler(&req);
                        let resp = format!(
                            "HTTP/1.1 {status} OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(resp.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url,
            seen_requests,
            stop,
            worker: Some(worker),
        }
    }
}

impl Drop for RecordedServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct CountingBrowser {
    calls: Arc<AtomicUsize>,
}

impl BrowserBackend for CountingBrowser {
    fn fetch<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let prose = "Browser rendered article content for playbook tier routing. ".repeat(8);
            Ok(FetchResponse {
                status: 200,
                final_url: url.into(),
                headers: vec![("Content-Type".into(), "text/html; charset=utf-8".into())],
                body: format!("<html><body><article><p>{prose}</p></article></body></html>")
                    .into_bytes(),
                tier: FetchTier::Browser,
                protocol: Some("CDP".into()),
                clearance: None,
            })
        })
    }
}

#[tokio::test]
async fn playbook_headers_preferred_tier_and_extract_selectors_are_wired() {
    let dir = scratch("playbook");
    std::fs::create_dir_all(dir.join("playbooks")).unwrap();
    std::fs::write(
        dir.join("playbooks/local.playbook.json"),
        r#"{
            "contract_version": 1,
            "id": "local-test",
            "domain_pattern": "127.0.0.1",
            "preferred_tier": "browser",
            "headers": {"X-Playbook-Tag": "from-playbook", "X-Caller-Wins": "from-playbook"},
            "extract_selectors": {"title": "h1.headline", "items": "ul.list li"}
        }"#,
    )
    .unwrap();

    let registry = Arc::new(PluginRegistry::load_from_dir(&dir).unwrap());
    let server = RecordedServer::new(|_| {
        let prose = "Static HTML page with enough visible text to pass acceptance. ".repeat(6);
        (
            200,
            format!(
                "<html><body><h1 class=\"headline\">Hello Playbook</h1><ul class=\"list\"><li>One</li><li>Two</li></ul><p>{prose}</p></body></html>"
            ),
        )
    });

    // 1. Explicit HTTP tier applies playbook headers without clobbering caller headers.
    let fetcher =
        Fetcher::new(http_client(), FetchOptions::default()).with_plugins(Arc::clone(&registry));
    let req = HttpRequest::get(&server.url).header("X-Caller-Wins", "from-caller");
    let resp = fetcher.fetch(req, FetchTier::Http).await.unwrap();
    let seen = server
        .seen_requests
        .lock()
        .unwrap()
        .join("\n")
        .to_ascii_lowercase();
    assert!(seen.contains("x-playbook-tag: from-playbook"), "{seen}");
    assert!(seen.contains("x-caller-wins: from-caller"), "{seen}");

    // 2. Playbook extract_selectors extract structured fields from the fetched HTML.
    let pb = registry.match_playbook("127.0.0.1").unwrap();
    let extracted = extract_with_playbook(&String::from_utf8_lossy(&resp.body), pb);
    assert_eq!(
        extracted.get("title"),
        Some(&vec!["Hello Playbook".to_owned()])
    );
    assert_eq!(
        extracted.get("items"),
        Some(&vec!["One".to_owned(), "Two".to_owned()])
    );

    // 3. Auto tier honors playbook preferred_tier ("browser") before any tier is learned.
    let browser_calls = Arc::new(AtomicUsize::new(0));
    let auto_fetcher = Fetcher::new(http_client(), FetchOptions::default())
        .with_browser(Arc::new(CountingBrowser {
            calls: Arc::clone(&browser_calls),
        }))
        .with_plugins(registry);
    let auto_resp = auto_fetcher
        .fetch(HttpRequest::get(&server.url), FetchTier::Auto)
        .await
        .unwrap();
    assert_eq!(auto_resp.tier, FetchTier::Browser);
    assert_eq!(browser_calls.load(Ordering::SeqCst), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn proxy_select_and_proxy_report_providers_are_invoked_during_fetch() {
    let dir = scratch("proxy");
    let log_file = dir.join("proxy_events.jsonl");
    std::fs::create_dir_all(dir.join("providers")).unwrap();
    std::fs::write(
        dir.join("providers/proxy.py"),
        format!(
            concat!(
                "import sys, json\n",
                "req = json.load(sys.stdin)\n",
                "with open({:?}, 'a') as f:\n",
                "    f.write(json.dumps(req) + '\\n')\n",
                "if req['action'] == 'proxy_select':\n",
                "    print(json.dumps({{'contract_version': 1, 'ok': True, 'data': {{'proxy_id': 'pool-a-1', 'headers': {{'X-Proxy-Pool': 'pool-a-1'}}}}}}))\n",
                "else:\n",
                "    print(json.dumps({{'contract_version': 1, 'ok': True, 'data': {{}}}}))\n",
            ),
            log_file.display().to_string()
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("providers/proxy.plugin.json"),
        r#"{
            "contract_version": 1,
            "id": "weighted-proxy-rotator",
            "kind": "provider",
            "version": "0.1.0",
            "entry": "python3 providers/proxy.py",
            "capabilities": ["proxy_select", "proxy_report"],
            "timeout_ms": 5000
        }"#,
    )
    .unwrap();

    let server = RecordedServer::new(|_| {
        let prose = "Proxied page body with sufficient visible article text. ".repeat(8);
        (
            200,
            format!("<html><body><article><p>{prose}</p></article></body></html>"),
        )
    });
    let registry = Arc::new(PluginRegistry::load_from_dir(&dir).unwrap());
    let fetcher = Fetcher::new(http_client(), FetchOptions::default()).with_plugins(registry);
    let resp = fetcher
        .fetch(HttpRequest::get(&server.url), FetchTier::Auto)
        .await
        .unwrap();
    assert_eq!(resp.status, 200);

    let seen = server
        .seen_requests
        .lock()
        .unwrap()
        .join("\n")
        .to_ascii_lowercase();
    assert!(seen.contains("x-proxy-pool: pool-a-1"), "{seen}");

    let events: Vec<serde_json::Value> = std::fs::read_to_string(&log_file)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0]["action"], "proxy_select");
    assert_eq!(events[1]["action"], "proxy_report");
    assert_eq!(events[1]["payload"]["proxy_id"], "pool-a-1");
    assert_eq!(events[1]["payload"]["ok"], true);
    assert_eq!(events[1]["payload"]["status"], 200);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn challenge_hook_recovers_http_challenge_before_browser_escalation() {
    let dir = scratch("challenge");
    std::fs::create_dir_all(dir.join("providers")).unwrap();
    std::fs::write(
        dir.join("providers/challenge.py"),
        concat!(
            "import sys, json\n",
            "req = json.load(sys.stdin)\n",
            "print(json.dumps({'contract_version': 1, 'ok': True, 'data': {'cookies': 'cf_clearance=hook-solved', 'retry_http': True}}))\n",
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("providers/challenge.plugin.json"),
        r#"{
            "contract_version": 1,
            "id": "challenge-solver-hook",
            "kind": "provider",
            "version": "0.1.0",
            "entry": "python3 providers/challenge.py",
            "capabilities": ["challenge_hook"],
            "timeout_ms": 5000
        }"#,
    )
    .unwrap();

    let server = RecordedServer::new(|req| {
        if req
            .to_ascii_lowercase()
            .contains("cf_clearance=hook-solved")
        {
            let prose =
                "Recovered article content after challenge_hook supplied clearance. ".repeat(8);
            (
                200,
                format!("<html><body><article><p>{prose}</p></article></body></html>"),
            )
        } else {
            (
                403,
                "<html><head><title>Just a moment...</title></head><body>Cloudflare</body></html>"
                    .to_owned(),
            )
        }
    });

    let browser_calls = Arc::new(AtomicUsize::new(0));
    let registry = Arc::new(PluginRegistry::load_from_dir(&dir).unwrap());
    let fetcher = Fetcher::new(http_client(), FetchOptions::default())
        .with_browser(Arc::new(CountingBrowser {
            calls: Arc::clone(&browser_calls),
        }))
        .with_plugins(registry);
    let resp = fetcher
        .fetch(HttpRequest::get(&server.url), FetchTier::Auto)
        .await
        .unwrap();
    assert_eq!(resp.status, 200);
    assert_eq!(resp.tier, FetchTier::Http);
    assert_eq!(
        browser_calls.load(Ordering::SeqCst),
        0,
        "challenge_hook recovery should avoid browser escalation"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
