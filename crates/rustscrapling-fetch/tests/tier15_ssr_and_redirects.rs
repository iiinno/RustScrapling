use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use rustscrapling_fetch::{
    detect_client_redirect, extract_ssr_hydration, BrowserBackend, BrowserFuture, FetchErrorKind,
    FetchOptions, FetchResponse, FetchTier, Fetcher, SsrPayloadKind,
};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use std::collections::HashMap;
use std::hint::black_box;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

struct RouteResponse {
    status: u16,
    content_type: String,
    body: Vec<u8>,
}

impl RouteResponse {
    fn html(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            content_type: "text/html; charset=utf-8".into(),
            body: body.into().into_bytes(),
        }
    }
}

type HeaderLog = Arc<Mutex<HashMap<String, Vec<(String, String)>>>>;

struct MockServer {
    base_url: String,
    received_headers: HeaderLog,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn new(routes: HashMap<String, RouteResponse>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let received_headers: HeaderLog = Arc::new(Mutex::new(HashMap::new()));
        let headers_bg = Arc::clone(&received_headers);
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);

        let worker = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(15);
            while !stopping.load(Ordering::SeqCst) && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        let _ = socket.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = socket.set_write_timeout(Some(Duration::from_secs(2)));
                        let mut request = Vec::new();
                        let mut buffer = [0u8; 1024];
                        while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                            match socket.read(&mut buffer) {
                                Ok(0) | Err(_) => break,
                                Ok(size) => {
                                    request.extend_from_slice(&buffer[..size]);
                                    if request.len() > 16384 {
                                        break;
                                    }
                                }
                            }
                        }
                        let req_text = String::from_utf8_lossy(&request);
                        let mut lines = req_text.lines();
                        let path = lines
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("/")
                            .to_owned();
                        let mut hdrs = Vec::new();
                        for line in lines {
                            if let Some((k, v)) = line.split_once(':') {
                                hdrs.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
                            }
                        }
                        headers_bg.lock().unwrap().insert(path.clone(), hdrs);

                        let (status, ct, body) = match routes.get(&path) {
                            Some(resp) => (
                                resp.status,
                                resp.content_type.as_str(),
                                resp.body.as_slice(),
                            ),
                            None => (404, "text/plain; charset=utf-8", b"not found".as_slice()),
                        };
                        let mut wire = format!(
                            "HTTP/1.1 {status} OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        )
                        .into_bytes();
                        wire.extend_from_slice(body);
                        let _ = socket.write_all(&wire);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("mock server accept failed: {error}"),
                }
            }
        });

        Self {
            base_url,
            received_headers,
            stop,
            worker: Some(worker),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    fn headers_for(&self, path: &str) -> Vec<(String, String)> {
        self.received_headers
            .lock()
            .unwrap()
            .get(path)
            .cloned()
            .unwrap_or_default()
    }
}

impl Drop for MockServer {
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

impl CountingBrowser {
    fn new() -> (Arc<Self>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Arc::new(Self {
                calls: Arc::clone(&calls),
            }),
            calls,
        )
    }
}

impl BrowserBackend for CountingBrowser {
    fn fetch<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let prose = "Browser fallback rendered dynamic SPA content successfully. ".repeat(8);
            Ok(FetchResponse::new(
                200,
                url,
                vec![("Content-Type".into(), "text/html; charset=utf-8".into())],
                format!("<html><body><article><p>{prose}</p></article></body></html>").into_bytes(),
                FetchTier::Browser,
            )
            .with_protocol("CDP"))
        })
    }
}

fn http_client(options: HttpOptions) -> HttpClient {
    HttpClient::new(HttpOptions {
        direct: true,
        retries: 0,
        timeout: Duration::from_secs(3),
        ..options
    })
    .unwrap()
}

#[tokio::test]
async fn ssr_next_nuxt_initial_state_and_json_ld_hydrate_on_http_with_zero_browser_launches() {
    let mut routes = HashMap::new();
    routes.insert(
        "/next".into(),
        RouteResponse::html(
            r#"<!doctype html><html><head><title>Next App</title></head><body>
            <div id="__next"></div>
            <script id="__NEXT_DATA__" type="application/json">{
                "props": {
                    "pageProps": {
                        "post": {
                            "title": "Next.js Tier 1.5 Hydration",
                            "articleBody": "This Next.js shell has an empty DOM body, but its complete article content is embedded inside __NEXT_DATA__. Tier 1.5 extracts and hydrates it on the HTTP tier without ever launching a headless browser."
                        }
                    }
                }
            }</script>
            <script src="/_next/static/chunks/main.js"></script>
            </body></html>"#,
        ),
    );
    routes.insert(
        "/nuxt".into(),
        RouteResponse::html(
            r#"<!doctype html><html><body><div id="__nuxt">Loading...</div>
            <script>window.__NUXT__={"data":[{"title":"Nuxt Tier 1.5 Hydration","content":"This Nuxt server-rendered page ships a thin loading shell alongside a rich window.__NUXT__ JSON state object that Tier 1.5 hydrates directly in pure Rust without invoking Chrome."}]};</script>
            <script src="/_nuxt/app.js"></script>
            </body></html>"#,
        ),
    );
    routes.insert(
        "/state".into(),
        RouteResponse::html(
            r#"<!doctype html><html><body><div id="root"></div>
            <script>window.__INITIAL_STATE__ = JSON.parse("{\"headline\":\"Redux State Hydration\",\"description\":\"Embedded Redux and Apollo initial state payloads are safely parsed from JSON.parse string literals and rendered into clean semantic HTML directly on the HTTP tier with zero browser overhead.\"}");</script>
            <script src="/static/bundle.js"></script>
            </body></html>"#,
        ),
    );
    routes.insert(
        "/jsonld".into(),
        RouteResponse::html(
            r#"<!doctype html><html><head>
            <script type="application/ld+json">{
                "@context": "https://schema.org",
                "@type": "NewsArticle",
                "headline": "JSON-LD Hydrated Article",
                "articleBody": "Rich Schema.org NewsArticle JSON-LD blocks often carry the full article text even when the visible page body is a client-side JavaScript shell waiting for hydration, enabling fast pure-Rust extraction directly on the HTTP tier."
            }</script>
            </head><body><div id="app"></div><script src="/app.js"></script></body></html>"#,
        ),
    );
    routes.insert(
        "/empty-shell".into(),
        RouteResponse::html(
            r#"<!doctype html><html><head><script type="application/ld+json">{"name":"tiny"}</script></head>
            <body><div id="app"></div><script src="/spa.js"></script></body></html>"#,
        ),
    );

    let server = MockServer::new(routes);
    let (browser, browser_calls) = CountingBrowser::new();
    let fetcher = Fetcher::new(http_client(HttpOptions::default()), FetchOptions::default())
        .with_browser(browser);

    for (path, expected_kind, expected_marker) in [
        ("/next", "next_data", "Next.js Tier 1.5 Hydration"),
        ("/nuxt", "nuxt_data", "Nuxt Tier 1.5 Hydration"),
        ("/state", "initial_state", "Redux State Hydration"),
        ("/jsonld", "json_ld", "JSON-LD Hydrated Article"),
    ] {
        let resp = fetcher
            .fetch(HttpRequest::get(server.url(path)), FetchTier::Auto)
            .await
            .unwrap_or_else(|e| panic!("SSR fetch failed for {path}: {e:?}"));
        assert_eq!(resp.tier, FetchTier::Http, "expected HTTP tier for {path}");
        assert!(
            String::from_utf8_lossy(&resp.body).contains(expected_marker),
            "missing hydrated content for {path}"
        );
        let source = resp.source.as_ref().expect("expected SSR ResponseSource");
        assert_eq!(source.via, "ssr_hydration");
        assert_eq!(source.alternate_id.as_deref(), Some(expected_kind));
        assert!(
            !resp.captured_json.is_empty(),
            "expected captured_json for {path}"
        );
        assert!(
            resp.tier_attempts
                .iter()
                .any(|t| t.outcome == "ssr_hydrated"),
            "expected ssr_hydrated trace for {path}"
        );
    }
    assert_eq!(
        browser_calls.load(Ordering::SeqCst),
        0,
        "SSR-hydratable pages must never launch the browser"
    );

    // Tiny metadata-only JSON-LD + external script must still escalate to browser.
    let escalated = fetcher
        .fetch(
            HttpRequest::get(server.url("/empty-shell")),
            FetchTier::Auto,
        )
        .await
        .expect("empty shell should escalate to browser");
    assert_eq!(escalated.tier, FetchTier::Browser);
    assert_eq!(browser_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn set_timeout_js_redirect_and_html_entity_meta_refresh_work_on_http() {
    let mut routes = HashMap::new();
    routes.insert(
        "/start".into(),
        RouteResponse::html(
            r#"<!doctype html><html><head><meta http-equiv="refresh" content="0;url=/step2?a=1&amp;b=2"></head><body></body></html>"#,
        ),
    );
    routes.insert(
        "/step2?a=1&b=2".into(),
        RouteResponse::html(
            r#"<!doctype html><html><head><script>setTimeout(() => { location.replace("/done"); }, 50);</script></head><body></body></html>"#,
        ),
    );
    let article =
        "Client-side redirect chain resolved on HTTP tier without launching Chrome. ".repeat(6);
    routes.insert(
        "/done".into(),
        RouteResponse::html(format!(
            "<!doctype html><html><body><article><p>{article}</p></article></body></html>"
        )),
    );

    let server = MockServer::new(routes);
    let (browser, browser_calls) = CountingBrowser::new();
    let fetcher = Fetcher::new(http_client(HttpOptions::default()), FetchOptions::default())
        .with_browser(browser);

    let resp = fetcher
        .fetch(HttpRequest::get(server.url("/start")), FetchTier::Auto)
        .await
        .expect("redirect chain should succeed");
    assert_eq!(resp.tier, FetchTier::Http);
    assert_eq!(resp.final_url, server.url("/done"));
    assert_eq!(browser_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn cross_origin_client_redirect_strips_credentials_and_blocks_internal_hostname() {
    let target_article =
        "Cross-origin destination page served cleanly without leaked credentials. ".repeat(6);
    let mut target_routes = HashMap::new();
    target_routes.insert(
        "/landing".into(),
        RouteResponse::html(format!(
            "<!doctype html><html><body><article><p>{target_article}</p></article></body></html>"
        )),
    );
    let target_server = MockServer::new(target_routes);

    let mut origin_routes = HashMap::new();
    origin_routes.insert(
        "/jump".into(),
        RouteResponse::html(format!(
            r#"<html><head><meta http-equiv="refresh" content="0;url={}"></head><body></body></html>"#,
            target_server.url("/landing")
        )),
    );
    origin_routes.insert(
        "/to-internal-host".into(),
        RouteResponse::html(
            r#"<html><head><script>window.location = "http://metadata.google.internal/v1/";</script></head><body></body></html>"#,
        ),
    );
    let origin_server = MockServer::new(origin_routes);

    let fetcher = Fetcher::new(http_client(HttpOptions::default()), FetchOptions::default());
    let mut req = HttpRequest::get(origin_server.url("/jump"));
    req.headers
        .insert("Authorization".into(), "Bearer super-secret".into());
    req.headers
        .insert("Proxy-Authorization".into(), "Basic secret".into());
    req.headers.insert("Cookie".into(), "session=secret".into());

    let resp = fetcher
        .fetch(req, FetchTier::Auto)
        .await
        .expect("cross-origin redirect should succeed");
    assert_eq!(resp.final_url, target_server.url("/landing"));
    let landing_headers = target_server.headers_for("/landing");
    assert!(
        !landing_headers
            .iter()
            .any(|(k, _)| k == "authorization" || k == "proxy-authorization" || k == "cookie"),
        "credentials must be stripped on cross-origin client redirect: {landing_headers:?}"
    );

    // `safe_redirects: true` blocks reserved internal hostnames (`*.internal`).
    let safe_fetcher = Fetcher::new(
        http_client(HttpOptions {
            safe_redirects: true,
            ..Default::default()
        }),
        FetchOptions::default(),
    );
    let err = safe_fetcher
        .fetch(
            HttpRequest::get(origin_server.url("/to-internal-host")),
            FetchTier::Auto,
        )
        .await
        .expect_err("*.internal redirect must be blocked");
    assert_eq!(err.kind, FetchErrorKind::Blocked);
}

/// Legacy DOM-parsing baseline for Before/After `--release` benchmark comparison.
fn legacy_dom_detect_meta_refresh(source: &str) -> Option<String> {
    let dom = parse_html(source, &Html5Options::default()).ok()?;
    for id in dom.descendants_or_self(dom.root) {
        if dom.node(id).tag != "meta" {
            continue;
        }
        if dom
            .attr(id, "http-equiv")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("refresh"))
        {
            if let Some(content) = dom.attr(id, "content") {
                return Some(content.to_owned());
            }
        }
    }
    None
}

#[test]
#[ignore]
fn bench_tier15_fast_path_and_ssr_release() {
    let headers = vec![(
        "content-type".to_owned(),
        "text/html; charset=utf-8".to_owned(),
    )];
    let meta_stub = br#"<!doctype html><html><head><meta charset="utf-8"><meta http-equiv="refresh" content="0;url=/real-page?a=1&amp;b=2"></head><body><p>Redirecting...</p></body></html>"#;
    let js_stub = br#"<!doctype html><html><head><script>setTimeout(() => { window.location.replace("/real-page"); }, 50);</script></head><body></body></html>"#;

    let mut clean_400k = String::with_capacity(405 * 1024);
    clean_400k.push_str(
        "<!doctype html><html><head><title>Clean Article</title></head><body><main><article>",
    );
    let para = "<p>RustScrapling processes large HTML documents without unnecessary allocations or DOM parses on the fast path.</p>\n";
    while clean_400k.len() < 400 * 1024 {
        clean_400k.push_str(para);
    }
    clean_400k.push_str("</article></main></body></html>");

    let mut next_ssr = String::with_capacity(128 * 1024);
    next_ssr.push_str(r#"<!doctype html><html><head><title>Next App</title></head><body><div id="__next"></div><script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{"title":"SSR Benchmark Article","sections":["#);
    for i in 0..120 {
        if i > 0 {
            next_ssr.push(',');
        }
        next_ssr.push_str(&format!(
            r#"{{"id":"sec-{i}","body":"Section {i} provides detailed engineering commentary on pure-Rust SSR hydration extraction and zero-browser fast paths."}}"#
        ));
    }
    next_ssr.push_str(r#"]}},"buildId":"bench-build-001"}</script><script src="/_next/main.js"></script></body></html>"#);

    let run = |name: &str, iters: usize, bytes: usize, mut f: Box<dyn FnMut()>| {
        for _ in 0..5.min(iters) {
            f();
        }
        let t0 = Instant::now();
        for _ in 0..iters {
            f();
        }
        let elapsed = t0.elapsed();
        let us = elapsed.as_secs_f64() * 1_000_000.0 / iters as f64;
        let mb_s = (bytes as f64 * iters as f64 / (1024.0 * 1024.0)) / elapsed.as_secs_f64();
        println!(
            "{name:<48} | {us:>9.2} us/op | {mb_s:>9.1} MB/s | ({iters} iters, {:.1} KB)",
            bytes as f64 / 1024.0
        );
    };

    println!("\n=== Tier 1.5 Fast-Path & SSR Hydration (--release) ===");
    let meta_str = std::str::from_utf8(meta_stub).unwrap();
    run(
        "BEFORE legacy html5ever meta-refresh stub",
        5_000,
        meta_stub.len(),
        Box::new(|| {
            assert!(legacy_dom_detect_meta_refresh(meta_str).is_some());
            black_box(());
        }),
    );
    run(
        "AFTER  zero-DOM detect_client_redirect (meta)",
        50_000,
        meta_stub.len(),
        Box::new(|| {
            let res = detect_client_redirect(&headers, meta_stub, "https://example.test/");
            assert_eq!(res.as_deref(), Some("/real-page?a=1&b=2"));
            black_box(res);
        }),
    );
    run(
        "AFTER  zero-DOM detect_client_redirect (JS)",
        50_000,
        js_stub.len(),
        Box::new(|| {
            let res = detect_client_redirect(&headers, js_stub, "https://example.test/");
            assert_eq!(res.as_deref(), Some("/real-page"));
            black_box(res);
        }),
    );
    run(
        "AFTER  detect_client_redirect (clean 400KB)",
        2_000,
        clean_400k.len(),
        Box::new(|| {
            let res =
                detect_client_redirect(&headers, clean_400k.as_bytes(), "https://example.test/");
            assert!(res.is_none());
            black_box(res);
        }),
    );
    run(
        "NEW    extract_ssr_hydration (__NEXT_DATA__)",
        1_000,
        next_ssr.len(),
        Box::new(|| {
            let res = extract_ssr_hydration(&next_ssr, "https://example.test/bench");
            assert_eq!(res.as_ref().map(|r| r.kind), Some(SsrPayloadKind::NextData));
            black_box(res);
        }),
    );
    run(
        "NEW    extract_ssr_hydration (clean 400KB miss)",
        2_000,
        clean_400k.len(),
        Box::new(|| {
            let res = extract_ssr_hydration(&clean_400k, "https://example.test/clean");
            assert!(res.is_none());
            black_box(res);
        }),
    );
}
