use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use rustscrapling_fetch::{
    challenge_detected, classify_waf, extract_primary_source_meta, extract_rsc_flight,
    extract_ssr_hydration, has_academic_citation_markers, has_rsc_flight_markers,
    is_direct_markdown_response, BrowserBackend, BrowserFuture, ContentInput, FetchErrorKind,
    FetchOptions, FetchResponse, FetchTier, Fetcher, PrimarySourceMeta, SsrPayloadKind, WafVendor,
};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use std::collections::HashMap;
use std::hint::black_box;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

struct RouteResponse {
    status: u16,
    content_type: String,
    body: Vec<u8>,
}

impl RouteResponse {
    fn new(content_type: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            status: 200,
            content_type: content_type.into(),
            body: body.into().into_bytes(),
        }
    }

    fn html(body: impl Into<String>) -> Self {
        Self::new("text/html; charset=utf-8", body)
    }
}

struct MockServer {
    base_url: String,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn new(routes: HashMap<String, RouteResponse>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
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
                        let path = req_text
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("/")
                            .to_owned();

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
            stop,
            worker: Some(worker),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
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

fn http_client() -> HttpClient {
    HttpClient::new(HttpOptions {
        direct: true,
        retries: 0,
        timeout: Duration::from_secs(3),
        ..HttpOptions::default()
    })
    .unwrap()
}

#[test]
fn extracts_nextjs_app_router_rsc_flight_streaming_payloads() {
    let text_chunk = "Streaming React Server Component T-chunks deliver long-form technical documentation directly inside the flight wire format without requiring client-side JavaScript execution.";
    let hex_len = format!("{:x}", text_chunk.len());
    let html = format!(
        r#"<!doctype html><html><head><title>App Router</title></head><body>
        <div id="__next"></div>
        <script>(self.__next_f=self.__next_f||[]).push([0])</script>
        <script>self.__next_f.push([1,"1:I[\"(app-pages-browser)/./src/app/layout.tsx\",[\"chunks/main.js\"],\"default\"]\n"])</script>
        <script>self.__next_f.push([1,"2:[\"$\",\"article\",null,{{\"children\":[[\"$\",\"h1\",null,{{\"children\":\"Next.js App Router Flight Hydration\"}}],[\"$\",\"script\",null,{{\"children\":\"console.log('should be ignored')\"}}],[\"$\",\"p\",null,{{\"children\":\"Modern Next.js App Router applications stream React Server Components via self.__next_f.push calls, embedding complete structured prose directly in the initial HTTP response.\"}}]]}}]\n"])</script>
        <script>self.__next_f.push([1,"3:T{hex_len},{text_chunk}\n"])</script>
        <script src="/_next/static/chunks/webpack.js"></script>
        </body></html>"#
    );

    assert!(has_rsc_flight_markers(html.as_bytes()));
    let res = extract_rsc_flight(&html, "https://example.test/rsc")
        .expect("should extract Next.js App Router RSC flight payload");
    assert_eq!(res.kind, SsrPayloadKind::NextFlight);
    assert_eq!(
        res.title.as_deref(),
        Some("Next.js App Router Flight Hydration")
    );
    assert!(res.html.contains("data-ssr-source=\"next_flight\""));
    assert!(res.html.contains("stream React Server Components"));
    assert!(res
        .html
        .contains("Streaming React Server Component T-chunks"));
    assert!(!res.html.contains("should be ignored"));
    assert!(!res.html.contains("app-pages-browser"));

    // Unified entry point `extract_ssr_hydration` must pick the same result.
    let unified = extract_ssr_hydration(&html, "https://example.test/rsc")
        .expect("extract_ssr_hydration should resolve NextFlight");
    assert_eq!(unified.kind, SsrPayloadKind::NextFlight);
}

#[test]
fn rsc_flight_enforces_dos_bounds_gracefully() {
    // Deeply nested JSON inside RSC push must not stack-overflow.
    let deep = format!("{}{}", "[".repeat(120), "]".repeat(120));
    let html = format!(
        r#"<html><body><script>self.__next_f.push([1,"1:{deep}\n"])</script></body></html>"#
    );
    assert!(extract_rsc_flight(&html, "https://example.test/deep").is_none());

    // Unterminated string literal must return None cleanly.
    let unterminated =
        r#"<html><body><script>self.__next_f.push([1,"unterminated</script></body></html>"#;
    assert!(extract_rsc_flight(unterminated, "https://example.test/bad").is_none());

    // Clean HTML without `__next_f` skips immediately via zero-alloc pre-filter.
    let clean = "<html><body><p>Plain static HTML article without RSC payloads.</p></body></html>";
    assert!(!has_rsc_flight_markers(clean.as_bytes()));
    assert!(extract_rsc_flight(clean, "https://example.test/clean").is_none());
}

#[test]
fn extracts_remix_context_and_sveltekit_hydration_payloads() {
    let remix_html = r#"<!doctype html><html><head><title>Remix</title></head><body>
        <div id="root"></div>
        <script>window.__remixContext = {
            "url": "/research/remix-zero-browser",
            "state": {
                "loaderData": {
                    "root": {"theme": "light"},
                    "routes/research.$slug": {
                        "title": "Remix Loader Data Zero-Browser Extraction",
                        "body": "Remix embeds full server loaderData inside window.__remixContext so client navigation hydrates instantaneously. Pure-Rust Tier 1.5 extraction reads the loaderData directly on HTTP without launching Chrome."
                    }
                }
            }
        };</script>
        <script type="module" src="/build/entry.client.js"></script>
    </body></html>"#;

    let remix = extract_ssr_hydration(remix_html, "https://example.test/research/remix")
        .expect("should extract Remix context");
    assert_eq!(remix.kind, SsrPayloadKind::RemixContext);
    assert_eq!(
        remix.title.as_deref(),
        Some("Remix Loader Data Zero-Browser Extraction")
    );
    assert!(remix.html.contains("data-ssr-source=\"remix_context\""));
    assert!(remix.html.contains("reads the loaderData directly on HTTP"));

    let svelte_html = r#"<!doctype html><html><head><title>SvelteKit</title></head><body>
        <div style="display: contents"></div>
        <script>
        {
            __sveltekit_1a2b3c = { base: "" };
            const element = document.currentScript.parentElement;
            const data = [
                {"type":"data","data":{"meta":void 0},"uses":{}},
                {"type":"data","data":{"article":{"title":"SvelteKit Zero-Browser Hydration","content":"SvelteKit serializes route load outputs into an inline bootstrap data array alongside __sveltekit_ metadata. Parsing the array with lenient void 0 handling recovers the complete article on Tier 1.5 HTTP."}},"uses":{"params":["slug"]}}
            ];
            Promise.all([]).then(([kit, app]) => {
                kit.start(app, element, { node_ids: [0, 2], data, form: null, error: null });
            });
        }
        </script>
    </body></html>"#;

    let svelte = extract_ssr_hydration(svelte_html, "https://example.test/svelte")
        .expect("should extract SvelteKit payload");
    assert_eq!(svelte.kind, SsrPayloadKind::SvelteKitData);
    assert_eq!(
        svelte.title.as_deref(),
        Some("SvelteKit Zero-Browser Hydration")
    );
    assert!(svelte.html.contains("data-ssr-source=\"sveltekit_data\""));
    assert!(svelte.html.contains("lenient void 0 handling"));
}

#[test]
fn extracts_academic_primary_source_metadata_and_alternates_in_head_window() {
    let arxiv_html = r#"<!doctype html>
    <html lang="en">
    <head>
        <meta charset="utf-8">
        <!-- <meta name="citation_title" content="Ignored Comment Title"> -->
        <script>const fake = '<meta name="citation_doi" content="10.9999/ignored">';</script>
        <meta name="citation_title" content="Attention &amp; Zero-Browser Extraction in Pure Rust">
        <meta name="citation_author" content="Ada Lovelace">
        <meta name="citation_author" content="Alan Turing">
        <meta name="citation_author" content="Ada Lovelace">
        <meta name="citation_doi" content="https://doi.org/10.48550/arXiv.2501.01234">
        <meta name="citation_arxiv_id" content="arXiv:2501.01234">
        <meta name="citation_publication_date" content="2025/01/15">
        <meta name="citation_pdf_url" content="/pdf/2501.01234.pdf">
        <meta name="citation_journal_title" content="Journal of Fast Systems">
        <meta name="DC.title" content="Attention &amp; Zero-Browser Extraction in Pure Rust">
        <meta name="DC.identifier" content="doi:10.48550/arXiv.2501.01234">
        <link rel="canonical" href="https://arxiv.org/abs/2501.01234">
        <link rel="alternate" type="text/markdown" title="Markdown version" href="/md/2501.01234.md">
        <link rel="alternate" type="application/rss+xml" title="cs.IR Feed" href="/rss/cs.IR">
        <link rel="alternate" type="application/atom+xml" title="Atom Feed" href="https://arxiv.org/atom/cs.IR">
    </head>
    <body>
        <meta name="citation_title" content="Body Tag Should Not Override Head">
        <p>Abstract text.</p>
    </body>
    </html>"#;

    assert!(has_academic_citation_markers(arxiv_html.as_bytes()));
    let meta = extract_primary_source_meta(arxiv_html, "https://arxiv.org/abs/2501.01234");
    assert!(meta.has_academic_citation());
    assert_eq!(
        meta.title.as_deref(),
        Some("Attention & Zero-Browser Extraction in Pure Rust")
    );
    assert_eq!(meta.authors, vec!["Ada Lovelace", "Alan Turing"]);
    assert_eq!(meta.doi.as_deref(), Some("10.48550/arXiv.2501.01234"));
    assert_eq!(meta.arxiv_id.as_deref(), Some("2501.01234"));
    assert_eq!(meta.publication_date.as_deref(), Some("2025/01/15"));
    assert_eq!(
        meta.pdf_url.as_deref(),
        Some("https://arxiv.org/pdf/2501.01234.pdf")
    );
    assert_eq!(
        meta.journal_title.as_deref(),
        Some("Journal of Fast Systems")
    );
    assert_eq!(
        meta.dc_title.as_deref(),
        Some("Attention & Zero-Browser Extraction in Pure Rust")
    );
    assert_eq!(meta.dc_identifiers, vec!["doi:10.48550/arXiv.2501.01234"]);
    assert_eq!(
        meta.canonical_url.as_deref(),
        Some("https://arxiv.org/abs/2501.01234")
    );
    assert_eq!(
        meta.markdown_url.as_deref(),
        Some("https://arxiv.org/md/2501.01234.md")
    );
    assert_eq!(meta.alternate_links.len(), 3);
    assert_eq!(meta.alternate_links[0].media_type, "text/markdown");
    assert_eq!(meta.alternate_links[1].media_type, "application/rss+xml");
    assert_eq!(meta.alternate_links[2].media_type, "application/atom+xml");
}

#[test]
fn detects_direct_markdown_responses_without_html_stripping() {
    let md_headers = vec![(
        "content-type".to_owned(),
        "text/markdown; charset=utf-8".to_owned(),
    )];
    let md_body = b"# Agent Guide\n\n```html\n<div id=\"app\"></div>\n<script src=\"/app.js\"></script>\n```\n";
    assert!(is_direct_markdown_response(
        200,
        &md_headers,
        md_body,
        "https://docs.example.test/guide"
    ));

    let input = ContentInput::new(
        200,
        &md_headers,
        md_body,
        FetchTier::Http,
        "https://docs.example.test/guide",
    );
    assert!(input.is_direct_markdown());
    assert!(input.defect().is_none());
    let decoded = input
        .extract(None)
        .expect("markdown should pass straight through");
    assert!(decoded.extracted.is_none());
    assert!(decoded.source.contains("<div id=\"app\"></div>"));

    let plain_headers = vec![(
        "content-type".to_owned(),
        "text/plain; charset=utf-8".to_owned(),
    )];
    assert!(is_direct_markdown_response(
        200,
        &plain_headers,
        b"# llms.txt\n\n- [Guide](https://docs.example.test/guide)\n",
        "https://docs.example.test/llms.txt"
    ));
    assert!(is_direct_markdown_response(
        200,
        &plain_headers,
        md_body,
        "https://docs.example.test/raw/guide"
    ));
    assert!(!is_direct_markdown_response(
        200,
        &plain_headers,
        b"<!doctype html><html><body>SPA fallback</body></html>",
        "https://docs.example.test/llms.txt"
    ));
    assert!(!is_direct_markdown_response(
        200,
        &plain_headers,
        br#"{"ok":true}"#,
        "https://docs.example.test/api"
    ));
}

#[tokio::test]
async fn tier15_zero_browser_resolution_for_rsc_remix_svelte_arxiv_and_markdown() {
    let mut routes = HashMap::new();

    // 1. Next.js App Router RSC streaming flight shell
    routes.insert(
        "/rsc-app".into(),
        RouteResponse::html(
            r#"<!doctype html><html><head><title>RSC App</title></head><body>
            <div id="__next"></div>
            <script>self.__next_f.push([1,"1:[\"$\",\"main\",null,{\"children\":[[\"$\",\"h1\",null,{\"children\":\"Zero-Browser RSC Article\"}],[\"$\",\"p\",null,{\"children\":\"Next.js App Router streams React Server Components directly inside self.__next_f.push calls so Tier 1.5 can hydrate the full article without ever launching headless Chrome, cutting latency by over 100x on modern JavaScript-heavy web applications.\"}]]}]\n"])</script>
            <script src="/_next/static/chunks/app.js"></script>
            </body></html>"#,
        ),
    );

    // 2. Remix shell
    routes.insert(
        "/remix".into(),
        RouteResponse::html(
            r#"<!doctype html><html><head><title>Remix App</title></head><body>
            <div id="root"></div>
            <script>window.__remixContext={"state":{"loaderData":{"routes/article":{"title":"Remix Zero-Browser Report","content":"Remix ships the complete route loaderData inside window.__remixContext so RustScrapling Tier 1.5 resolves the page on the HTTP tier with zero browser launches and preserves structured JSON payloads for downstream extraction."}}}};</script>
            <script type="module" src="/build/root.js"></script>
            </body></html>"#,
        ),
    );

    // 3. SvelteKit shell
    routes.insert(
        "/sveltekit".into(),
        RouteResponse::html(
            r#"<!doctype html><html><head><title>SvelteKit App</title></head><body>
            <div style="display:contents"></div>
            <script>{__sveltekit_9f8e7d={base:""};const data=[{"type":"data","data":{"title":"SvelteKit Zero-Browser Report","body":"SvelteKit inline bootstrap payloads carry route data directly in the initial HTTP HTML response so Tier 1.5 hydrates them in microseconds without Chrome, avoiding costly headless browser startup on modern server-rendered apps."},"uses":{}}];}</script>
            <script type="module" src="/_app/start.js"></script>
            </body></html>"#,
        ),
    );

    // 4. Academic arXiv/DOI citation HTML page
    routes.insert(
        "/arxiv/2501.01234".into(),
        RouteResponse::html(
            r#"<!doctype html><html><head>
            <title>[2501.01234] High-Throughput Pure-Rust Research Extraction</title>
            <meta name="citation_title" content="High-Throughput Pure-Rust Research Extraction">
            <meta name="citation_author" content="Grace Hopper">
            <meta name="citation_author" content="Donald Knuth">
            <meta name="citation_doi" content="10.48550/arXiv.2501.01234">
            <meta name="citation_arxiv_id" content="2501.01234">
            <meta name="citation_publication_date" content="2025/01/15">
            <meta name="citation_pdf_url" content="/pdf/2501.01234.pdf">
            <meta name="citation_journal_title" content="arXiv Preprint">
            <link rel="canonical" href="https://arxiv.org/abs/2501.01234">
            <link rel="alternate" type="text/markdown" href="/md/2501.01234.md">
            </head><body><main><article>
            <h1>High-Throughput Pure-Rust Research Extraction</h1>
            <p>Abstract: We present a zero-browser Tier 1.5 acquisition pipeline that extracts React Server Component flight streams, Remix and SvelteKit hydration state, academic citation metadata, and negotiated Markdown endpoints directly over HTTP.</p>
            </article></main></body></html>"#,
        ),
    );

    // 5. Direct `text/markdown` endpoint containing HTML/script inside fenced code block
    routes.insert(
        "/docs/markdown-for-agents".into(),
        RouteResponse::new(
            "text/markdown; charset=utf-8",
            "# Markdown for Agents\n\nShort native markdown with embedded HTML example:\n\n```html\n<div id=\"root\"></div>\n<script src=\"/bundle.js\"></script>\n```\n",
        ),
    );

    // 6. Direct `text/plain` `/llms.txt` endpoint
    routes.insert(
        "/llms.txt".into(),
        RouteResponse::new(
            "text/plain; charset=utf-8",
            "# RustScrapling Docs\n\n> Fast pure-Rust web acquisition.\n\n- [Overview](https://example.test/overview)\n",
        ),
    );

    let server = MockServer::new(routes);
    let (browser, browser_calls) = CountingBrowser::new();
    let fetcher = Fetcher::new(http_client(), FetchOptions::default()).with_browser(browser);

    // Verify RSC, Remix, and SvelteKit hydrate on HTTP with 0 browser launches.
    for (path, expected_kind, expected_text) in [
        ("/rsc-app", "next_flight", "Zero-Browser RSC Article"),
        ("/remix", "remix_context", "Remix Zero-Browser Report"),
        (
            "/sveltekit",
            "sveltekit_data",
            "SvelteKit Zero-Browser Report",
        ),
    ] {
        let resp = fetcher
            .fetch(HttpRequest::get(server.url(path)), FetchTier::Auto)
            .await
            .unwrap_or_else(|e| panic!("fetch failed for {path}: {e:?}"));
        assert_eq!(resp.tier, FetchTier::Http, "expected HTTP tier for {path}");
        assert!(
            String::from_utf8_lossy(&resp.body).contains(expected_text),
            "missing hydrated content for {path}"
        );
        let source = resp.source.as_ref().expect("expected SSR ResponseSource");
        assert_eq!(source.via, "ssr_hydration");
        assert_eq!(source.alternate_id.as_deref(), Some(expected_kind));
        assert!(
            resp.tier_attempts
                .iter()
                .any(|t| t.outcome == "ssr_hydrated"),
            "expected ssr_hydrated trace for {path}"
        );
    }

    // Verify academic HTML resolves on HTTP and attaches structured PrimarySourceMeta.
    let arxiv = fetcher
        .fetch(
            HttpRequest::get(server.url("/arxiv/2501.01234")),
            FetchTier::Auto,
        )
        .await
        .expect("academic HTML fetch should succeed on HTTP");
    assert_eq!(arxiv.tier, FetchTier::Http);
    let meta_json = arxiv
        .captured_json
        .iter()
        .find(|c| c.url.ends_with("#primary_source_meta"))
        .expect("expected #primary_source_meta in captured_json");
    let parsed_meta: PrimarySourceMeta =
        serde_json::from_str(&meta_json.body).expect("valid PrimarySourceMeta JSON");
    assert_eq!(
        parsed_meta.doi.as_deref(),
        Some("10.48550/arXiv.2501.01234")
    );
    assert_eq!(parsed_meta.arxiv_id.as_deref(), Some("2501.01234"));
    assert_eq!(parsed_meta.authors, vec!["Grace Hopper", "Donald Knuth"]);
    assert!(parsed_meta
        .pdf_url
        .as_deref()
        .is_some_and(|u| u.ends_with("/pdf/2501.01234.pdf")));
    assert!(parsed_meta
        .markdown_url
        .as_deref()
        .is_some_and(|u| u.ends_with("/md/2501.01234.md")));

    // Verify `text/markdown` and `/llms.txt` pass straight through on HTTP without stripping or browser escalation.
    for (path, expected_alt, expected_snippet) in [
        (
            "/docs/markdown-for-agents",
            "text_markdown",
            "<div id=\"root\"></div>",
        ),
        ("/llms.txt", "llms_txt", "# RustScrapling Docs"),
    ] {
        let resp = fetcher
            .fetch(HttpRequest::get(server.url(path)), FetchTier::Auto)
            .await
            .unwrap_or_else(|e| panic!("markdown fetch failed for {path}: {e:?}"));
        assert_eq!(resp.tier, FetchTier::Http, "expected HTTP tier for {path}");
        let body = String::from_utf8_lossy(&resp.body);
        assert!(
            body.contains(expected_snippet),
            "markdown body should pass through intact for {path}"
        );
        let source = resp
            .source
            .as_ref()
            .expect("expected markdown_negotiation source");
        assert_eq!(source.via, "markdown_negotiation");
        assert_eq!(source.alternate_id.as_deref(), Some(expected_alt));
        assert!(
            resp.tier_attempts
                .iter()
                .any(|t| t.outcome == "markdown_direct"),
            "expected markdown_direct trace for {path}"
        );
    }

    assert_eq!(
        browser_calls.load(Ordering::SeqCst),
        0,
        "all Tier 1.5 / primary-source / markdown routes must resolve with zero browser launches"
    );
}

/// Legacy DOM-based baseline for benchmarking Before vs After.
fn legacy_dom_extract_primary_meta(html: &str) -> usize {
    let Ok(dom) = parse_html(html, &Html5Options::default()) else {
        return 0;
    };
    let mut found = 0usize;
    for id in dom.descendants_or_self(dom.root) {
        let tag = dom.node(id).tag.as_ref();
        if tag == "meta" {
            if let (Some(name), Some(content)) = (dom.attr(id, "name"), dom.attr(id, "content")) {
                if !content.is_empty()
                    && (name.eq_ignore_ascii_case("citation_title")
                        || name.eq_ignore_ascii_case("citation_author")
                        || name.eq_ignore_ascii_case("citation_doi")
                        || name.eq_ignore_ascii_case("citation_arxiv_id")
                        || name.eq_ignore_ascii_case("citation_publication_date")
                        || name.eq_ignore_ascii_case("citation_pdf_url")
                        || name.eq_ignore_ascii_case("citation_journal_title")
                        || name.eq_ignore_ascii_case("dc.title")
                        || name.eq_ignore_ascii_case("dc.identifier"))
                {
                    found += 1;
                }
            }
        } else if tag == "link" {
            if let (Some(rel), Some(href)) = (dom.attr(id, "rel"), dom.attr(id, "href")) {
                if !href.is_empty()
                    && (rel.eq_ignore_ascii_case("canonical")
                        || rel.eq_ignore_ascii_case("alternate"))
                {
                    found += 1;
                }
            }
        }
    }
    found
}

fn legacy_dom_scan_scripts(html: &str) -> usize {
    let Ok(dom) = parse_html(html, &Html5Options::default()) else {
        return 0;
    };
    let mut scripts = 0usize;
    for id in dom.descendants_or_self(dom.root) {
        if dom.node(id).tag == "script" {
            scripts += 1;
        }
    }
    scripts
}

#[test]
#[ignore]
fn bench_tier15_rsc_primary_release() {
    // 1. 100 KB Next.js App Router RSC `__next_f.push` payload
    let mut rsc_100k = String::with_capacity(110 * 1024);
    rsc_100k.push_str(
        r#"<!doctype html><html><head><title>RSC Bench</title></head><body><div id="__next"></div>"#,
    );
    rsc_100k.push_str(
        r#"<script>self.__next_f.push([1,"1:[\"$\",\"h1\",null,{\"children\":\"RSC 100KB Streaming Benchmark\"}]\n"])</script>"#,
    );
    let mut chunk_id = 2usize;
    while rsc_100k.len() < 100 * 1024 {
        let paragraph = format!(
            "Paragraph {chunk_id} benchmarks pure-Rust React Server Components flight stream extraction across large multi-chunk Next.js App Router payloads without invoking a browser engine."
        );
        rsc_100k.push_str(&format!(
            r#"<script>self.__next_f.push([1,"{chunk_id:x}:[\"$\",\"p\",null,{{\"children\":\"{paragraph}\"}}]\n"])</script>"#
        ));
        chunk_id += 1;
    }
    rsc_100k.push_str(r#"<script src="/_next/static/chunks/app.js"></script></body></html>"#);

    // 2. Academic HTML page (~40 KB body with full citation `<head>`)
    let mut academic_html = String::with_capacity(48 * 1024);
    academic_html.push_str(
        r#"<!doctype html><html><head>
        <meta charset="utf-8">
        <title>Pure-Rust Academic Extraction</title>
        <meta name="citation_title" content="Pure-Rust Academic Extraction at Multi-Gigabyte Throughput">
        <meta name="citation_author" content="Ada Lovelace">
        <meta name="citation_author" content="Alan Turing">
        <meta name="citation_author" content="Grace Hopper">
        <meta name="citation_doi" content="10.48550/arXiv.2501.09999">
        <meta name="citation_arxiv_id" content="2501.09999">
        <meta name="citation_publication_date" content="2025/01/20">
        <meta name="citation_pdf_url" content="/pdf/2501.09999.pdf">
        <meta name="citation_journal_title" content="Proceedings of Fast Web Extraction">
        <meta name="DC.title" content="Pure-Rust Academic Extraction at Multi-Gigabyte Throughput">
        <meta name="DC.identifier" content="doi:10.48550/arXiv.2501.09999">
        <link rel="canonical" href="https://arxiv.org/abs/2501.09999">
        <link rel="alternate" type="text/markdown" href="/md/2501.09999.md">
        <link rel="alternate" type="application/rss+xml" href="/rss/cs.IR">
        <link rel="alternate" type="application/atom+xml" href="/atom/cs.IR">
        </head><body><main><article>"#,
    );
    let body_para = "<p>Academic landing pages embed rich Highwire Press and Dublin Core citation tags in the document head alongside full paper abstracts and references.</p>\n";
    while academic_html.len() < 40 * 1024 {
        academic_html.push_str(body_para);
    }
    academic_html.push_str("</article></main></body></html>");

    // 3. Clean 400 KB HTML (fast-miss benchmark)
    let mut clean_400k = String::with_capacity(405 * 1024);
    clean_400k.push_str(
        "<!doctype html><html><head><title>Clean Article</title></head><body><main><article>",
    );
    let clean_para = "<p>RustScrapling processes large clean HTML documents with zero-allocation rare-byte pre-filters on the hot path.</p>\n";
    while clean_400k.len() < 400 * 1024 {
        clean_400k.push_str(clean_para);
    }
    clean_400k.push_str("</article></main></body></html>");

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
            "{name:<52} | {us:>9.2} us/op | {mb_s:>9.1} MB/s | ({iters} iters, {:.1} KB)",
            bytes as f64 / 1024.0
        );
    };

    println!("\n=== Tier 1.5 RSC Flight, Primary-Source Meta & Fast-Miss (--release) ===");
    run(
        "BEFORE legacy html5ever parse (RSC 100KB)",
        200,
        rsc_100k.len(),
        Box::new(|| {
            assert!(legacy_dom_scan_scripts(&rsc_100k) > 10);
            black_box(());
        }),
    );
    run(
        "AFTER  zero-DOM extract_rsc_flight (100KB)",
        500,
        rsc_100k.len(),
        Box::new(|| {
            let res = extract_rsc_flight(&rsc_100k, "https://example.test/rsc");
            assert_eq!(
                res.as_ref().map(|r| r.kind),
                Some(SsrPayloadKind::NextFlight)
            );
            black_box(res);
        }),
    );
    run(
        "BEFORE legacy html5ever meta scan (Academic 40KB)",
        300,
        academic_html.len(),
        Box::new(|| {
            assert!(legacy_dom_extract_primary_meta(&academic_html) >= 10);
            black_box(());
        }),
    );
    run(
        "AFTER  head-window extract_primary_source_meta",
        20_000,
        academic_html.len(),
        Box::new(|| {
            let meta =
                extract_primary_source_meta(&academic_html, "https://arxiv.org/abs/2501.09999");
            assert!(meta.has_academic_citation());
            black_box(meta);
        }),
    );
    run(
        "BEFORE legacy html5ever scan (Clean 400KB miss)",
        50,
        clean_400k.len(),
        Box::new(|| {
            assert_eq!(legacy_dom_scan_scripts(&clean_400k), 0);
            black_box(());
        }),
    );
    run(
        "AFTER  extract_ssr_hydration (Clean 400KB miss)",
        2_000,
        clean_400k.len(),
        Box::new(|| {
            let res = extract_ssr_hydration(&clean_400k, "https://example.test/clean");
            assert!(res.is_none());
            black_box(res);
        }),
    );
    run(
        "AFTER  has_academic_citation_markers (Clean 400KB)",
        20_000,
        clean_400k.len(),
        Box::new(|| {
            let hit = has_academic_citation_markers(clean_400k.as_bytes());
            assert!(!hit);
            black_box(hit);
        }),
    );

    // 4. 100 KB Nuxt 3 `__NUXT_DATA__` flat devalue array benchmark
    let mut nuxt_entries: Vec<serde_json::Value> = Vec::new();
    nuxt_entries.push(serde_json::json!(["ShallowReactive", 1]));
    nuxt_entries.push(serde_json::json!({
        "data": 2,
        "state": 3,
        "_errors": 3,
        "serverRendered": true,
        "path": 4
    }));
    nuxt_entries.push(serde_json::json!(["ShallowReactive", 5]));
    nuxt_entries.push(serde_json::json!({}));
    nuxt_entries.push(serde_json::json!("/docs/nuxt3-benchmark"));
    nuxt_entries.push(serde_json::json!({"page": 6}));
    let mut children_indices: Vec<usize> = Vec::new();
    nuxt_entries.push(serde_json::json!({
        "title": 7,
        "description": 8,
        "body": 9
    }));
    nuxt_entries.push(serde_json::json!("Nuxt 3 Flat Devalue 100KB Hydration"));
    nuxt_entries.push(serde_json::json!(
        "Nuxt 3 serializes SSR payloads into a flat indexed devalue JSON array embedded inside __NUXT_DATA__."
    ));
    let body_obj_idx = nuxt_entries.len();
    nuxt_entries.push(serde_json::json!({"children": []}));
    let mut approx_bytes = 2048usize;
    let mut section = 1usize;
    while approx_bytes < 100 * 1024 {
        let h_str_idx = nuxt_entries.len();
        nuxt_entries.push(serde_json::json!(format!("Section {section} Architecture")));
        let h_node_idx = nuxt_entries.len();
        nuxt_entries.push(serde_json::json!({"tag": "h2", "children": [h_str_idx]}));
        children_indices.push(h_node_idx);

        let p_str_idx = nuxt_entries.len();
        let para = format!(
            "Paragraph {section} benchmarks zero-DOM Nuxt 3 __NUXT_DATA__ flat-index dereferencing and deduplication on Tier 1.5 HTTP without launching headless Chrome."
        );
        approx_bytes += para.len() + 64;
        nuxt_entries.push(serde_json::json!(para));
        let p_node_idx = nuxt_entries.len();
        nuxt_entries.push(serde_json::json!({"tag": "p", "children": [p_str_idx]}));
        children_indices.push(p_node_idx);
        section += 1;
    }
    nuxt_entries[body_obj_idx] = serde_json::json!({"children": children_indices});
    let nuxt_json = serde_json::to_string(&nuxt_entries).unwrap();
    let nuxt_100k = format!(
        r#"<!doctype html><html><head><title>Nuxt 3</title></head><body><div id="__nuxt"></div><script type="application/json" id="__NUXT_DATA__" data-ssr="true">{nuxt_json}</script><script type="module" src="/_nuxt/entry.js"></script></body></html>"#
    );

    // 5. CrossRef `application/json` payload (acad-02)
    let crossref_headers = vec![(
        "content-type".to_owned(),
        "application/json; charset=utf-8".to_owned(),
    )];
    let crossref_json = br#"{"status":"ok","message-type":"work","message":{"DOI":"10.1038/nature12373","title":["Benchmarking Pure-Rust HTTP Acquisition for Scholarly Metadata"],"abstract":"<div class=\"jats-p\">CrossRef returns structured JSON metadata including JATS HTML abstract tags that must stay on Tier 1 HTTP without triggering HTML thinness or WAF checks.</div>","author":[{"given":"Ada","family":"Lovelace"}]}}"#;

    let legacy_waf_scan = |bytes: &[u8]| -> bool {
        let lower = String::from_utf8_lossy(bytes).to_ascii_lowercase();
        lower.contains("vercel security checkpoint")
            || lower.contains("/_vercel/security/challenge")
            || lower.contains("errors.edgesuite.net")
            || lower.contains("captcha-delivery.com")
            || lower.contains("px-captcha")
            || lower.contains("aws-waf-captcha")
            || lower.contains("incapsula incident id")
            || lower.contains("anubis_challenge")
    };

    println!("\n=== Loop 5-05: Nuxt 3 100KB, 400KB WAF Scan & CrossRef JSON (--release) ===");
    run(
        "BEFORE legacy html5ever scan (Nuxt 3 100KB)",
        200,
        nuxt_100k.len(),
        Box::new(|| {
            assert!(legacy_dom_scan_scripts(&nuxt_100k) >= 2);
            black_box(());
        }),
    );
    run(
        "AFTER  zero-DOM Nuxt 3 __NUXT_DATA__ (100KB)",
        500,
        nuxt_100k.len(),
        Box::new(|| {
            let res = extract_ssr_hydration(&nuxt_100k, "https://nuxt.com/docs");
            assert_eq!(res.as_ref().map(|r| r.kind), Some(SsrPayloadKind::NuxtData));
            black_box(res);
        }),
    );
    run(
        "BEFORE legacy lowercased WAF scan (Clean 400KB)",
        200,
        clean_400k.len(),
        Box::new(|| {
            assert!(!legacy_waf_scan(clean_400k.as_bytes()));
            black_box(());
        }),
    );
    run(
        "AFTER  zero-alloc classify_waf (Clean 400KB)",
        5_000,
        clean_400k.len(),
        Box::new(|| {
            let hit = classify_waf(200, &[], clean_400k.as_bytes());
            assert_eq!(hit, None);
            black_box(hit);
        }),
    );
    run(
        "BEFORE legacy lowercased WAF scan (CrossRef JSON)",
        50_000,
        crossref_json.len(),
        Box::new(|| {
            assert!(!legacy_waf_scan(crossref_json));
            black_box(());
        }),
    );
    run(
        "AFTER  CrossRef JSON classify_waf + defect",
        200_000,
        crossref_json.len(),
        Box::new(|| {
            assert_eq!(classify_waf(200, &crossref_headers, crossref_json), None);
            let defect = ContentInput::new(
                200,
                &crossref_headers,
                crossref_json,
                FetchTier::Http,
                "https://api.crossref.org/works/10.1038/nature12373",
            )
            .defect();
            assert!(defect.is_none());
            black_box(defect);
        }),
    );
}

#[test]
fn extracts_nuxt3_devalue_flat_array_and_handles_cycles_gracefully() {
    let nuxt_html = r#"<!doctype html><html><head><title>Nuxt</title></head><body>
        <div id="__nuxt"></div>
        <script type="application/json" id="__NUXT_DATA__" data-ssr="true">[
            ["ShallowReactive", 1],
            {"data": 2, "state": 16, "_errors": 16, "serverRendered": true, "path": 17},
            ["ShallowReactive", 3],
            {"content-guide": 4},
            {"title": 5, "description": 6, "body": 7, "_path": 17, "className": 18},
            "Nuxt 3 Zero-Browser Hydration Guide",
            "Nuxt 3 serializes server-fetched content into a flat devalue-indexed __NUXT_DATA__ script array.",
            {"children": [8, 9, 10, 11]},
            {"type": "element", "tag": "h2", "children": [12]},
            {"type": "element", "tag": "p", "children": [13]},
            {"type": "element", "tag": "style", "children": [14]},
            ["h3", {}, 15],
            {"type": "text", "value": "Architecture"},
            {"type": "text", "value": "Dereferencing flat index references with cycle guards recovers clean headings and paragraphs directly on Tier 1.5 HTTP in under a millisecond."},
            {"type": "text", "value": ".nuxt-hidden{display:none;color:red;}"},
            "Compact Minimark Heading",
            {},
            "/docs/getting-started",
            "flex items-center justify-between"
        ]</script>
        <script type="module" src="/_nuxt/entry.js"></script>
    </body></html>"#;

    let res = extract_ssr_hydration(nuxt_html, "https://nuxt.com/docs/getting-started")
        .expect("should hydrate Nuxt 3 __NUXT_DATA__ flat array");
    assert_eq!(res.kind, SsrPayloadKind::NuxtData);
    assert_eq!(
        res.title.as_deref(),
        Some("Nuxt 3 Zero-Browser Hydration Guide")
    );
    assert!(res.html.contains("data-ssr-source=\"nuxt_data\""));
    assert!(res.html.contains("<h2>Architecture</h2>"));
    assert!(res.html.contains("<h3>Compact Minimark Heading</h3>"));
    assert!(res.html.contains("Dereferencing flat index references"));
    assert!(!res.html.contains("nuxt-hidden"));
    assert!(!res.html.contains("flex items-center"));

    // Cyclic self-referential devalue array must terminate cleanly via DoS/cycle guard.
    let cyclic_html = r#"<!doctype html><html><body><div id="__nuxt"></div>
        <script type="application/json" id="__NUXT_DATA__">[
            ["ShallowReactive", 1],
            {"self": 1, "loop": [0, 1], "title": 2, "body": 3},
            "Cyclic Safe Title",
            "Even when a malicious or cyclic __NUXT_DATA__ graph references its own container index repeatedly, visited tracking guarantees O(N) termination and clean prose recovery directly on Tier 1.5 HTTP without launching a browser."
        ]</script>
    </body></html>"#;
    let cyclic = extract_ssr_hydration(cyclic_html, "https://nuxt.com/cyclic")
        .expect("cyclic Nuxt 3 payload should still extract safely");
    assert_eq!(cyclic.kind, SsrPayloadKind::NuxtData);
    assert_eq!(cyclic.title.as_deref(), Some("Cyclic Safe Title"));
    assert!(cyclic.html.contains("visited tracking guarantees"));
}

#[test]
fn rsc_prose_assembly_preserves_headings_inline_spans_and_skips_css_webpack_noise() {
    let html = r#"<!doctype html><html><head><title>Next App</title></head><body>
        <div id="__next"></div>
        <script>self.__next_f.push([1,"1:[\"$\",\"main\",null,{\"children\":[[\"$\",\"h1\",null,{\"children\":\"Next.js RSC Clean Assembly\"}],[\"$\",\"h2\",null,{\"children\":\"Overview\"}],[\"$\",\"p\",null,{\"children\":[\"Pure-Rust \",[\"$\",\"strong\",null,{\"children\":\"Tier 1.5\"}],\" assembles inline spans cleanly into coherent paragraphs without fragmenting words across blocks.\"]}],[\"$\",\"div\",null,{\"children\":\"@media(min-width:768px){.hero{display:flex;padding:16px;color:var(--tw-text);}}\"}],[\"$\",\"div\",null,{\"children\":\"webpackChunk_N_E /_next/static/chunks/main-abc123.js module.exports\"}],[\"$\",\"h3\",null,{\"children\":\"Benchmarks\"}],[\"$\",\"p\",null,{\"children\":\"Skipping minified CSS and webpack chunk noise keeps extracted Markdown crisp and high-signal for downstream research agents.\"}]]}]\n"])</script>
        <script src="/_next/static/chunks/app.js"></script>
    </body></html>"#;

    let res = extract_rsc_flight(html, "https://nextjs.org/docs")
        .expect("should extract RSC with headings and inline spans");
    assert_eq!(res.kind, SsrPayloadKind::NextFlight);
    assert_eq!(res.title.as_deref(), Some("Next.js RSC Clean Assembly"));
    assert!(res.html.contains("<h2>Overview</h2>"));
    assert!(res.html.contains("<h3>Benchmarks</h3>"));
    assert!(res
        .html
        .contains("Pure-Rust Tier 1.5 assembles inline spans cleanly"));
    assert!(!res.html.contains("@media"));
    assert!(!res.html.contains("webpackChunk"));
    assert!(!res.html.contains("/_next/static/chunks/"));
}

#[test]
fn extracts_docusaurus_and_astro_island_tier15_payloads() {
    let docusaurus_html = r#"<!doctype html><html><head><title>Docusaurus</title></head><body>
        <div id="__docusaurus"></div>
        <script id="__DOCUSAURUS_DATA__" type="application/json">{
            "title": "Docusaurus Tier 1.5 Documentation",
            "articleBody": "Docusaurus static documentation sites can embed structured page payloads inside __DOCUSAURUS_DATA__ so Tier 1.5 extracts the complete technical guide directly over HTTP."
        }</script>
        <script src="/assets/js/main.js"></script>
    </body></html>"#;
    let doc_res = extract_ssr_hydration(docusaurus_html, "https://docusaurus.io/docs/intro")
        .expect("should hydrate Docusaurus payload");
    assert_eq!(
        doc_res.title.as_deref(),
        Some("Docusaurus Tier 1.5 Documentation")
    );
    assert!(doc_res
        .html
        .contains("extracts the complete technical guide"));

    let astro_html = r#"<!doctype html><html><head><title>Astro</title></head><body>
        <astro-island uid="abc" component-url="/_astro/Article.js" props="{&quot;title&quot;:[0,&quot;Astro Islands Zero-Browser Hydration&quot;],&quot;content&quot;:[0,&quot;Astro islands serialize component props into HTML-escaped JSON attributes using tuple type tags. Unwrapping those tuples directly on Tier 1.5 recovers the full article prose without executing client JavaScript.&quot;]}"></astro-island>
        <script type="module" src="/_astro/hoisted.js"></script>
    </body></html>"#;
    let astro_res = extract_ssr_hydration(astro_html, "https://astro.build/blog/islands")
        .expect("should hydrate Astro island props");
    assert_eq!(
        astro_res.title.as_deref(),
        Some("Astro Islands Zero-Browser Hydration")
    );
    assert!(astro_res
        .html
        .contains("Unwrapping those tuples directly on Tier 1.5"));
}

#[test]
fn zero_false_negative_waf_and_200_ok_challenge_detection() {
    let html_hdrs = vec![(
        "content-type".to_owned(),
        "text/html; charset=utf-8".to_owned(),
    )];

    // 1. Vercel Security Checkpoint (header, title, and `/_vercel/security/challenge` 200 OK)
    assert_eq!(
        classify_waf(
            200,
            &[("x-vercel-mitigated".into(), "challenge".into())],
            b"<html><body>Checking...</body></html>",
        ),
        Some(WafVendor::Vercel)
    );
    let vercel_200 = b"<html><head><title>Security Check</title><script src=\"/_vercel/security/challenge/v1.js\"></script></head><body>We're verifying your browser</body></html>";
    assert_eq!(
        classify_waf(200, &html_hdrs, vercel_200),
        Some(WafVendor::Vercel)
    );
    assert!(challenge_detected(&html_hdrs, vercel_200));
    assert_eq!(
        ContentInput::new(
            200,
            &html_hdrs,
            vercel_200,
            FetchTier::Http,
            "https://vercel.test/"
        )
        .defect()
        .map(|e| e.kind),
        Some(FetchErrorKind::Blocked)
    );

    // 2. Akamai Edge (`Access Denied` + `Reference #` + `edgesuite` / `akamaiedge` on 200 OK)
    let akamai_edge_200 = b"<html><head><title>Access Denied</title></head><body><h1>Access Denied</h1><p>Reference #18.a1b2c3d4.1700000000.deadbeef on akamaiedge</p></body></html>";
    assert_eq!(
        classify_waf(200, &html_hdrs, akamai_edge_200),
        Some(WafVendor::Akamai)
    );
    assert!(challenge_detected(&html_hdrs, akamai_edge_200));
    assert_eq!(
        ContentInput::new(
            200,
            &html_hdrs,
            akamai_edge_200,
            FetchTier::Http,
            "https://akamai.test/"
        )
        .defect()
        .map(|e| e.kind),
        Some(FetchErrorKind::Blocked)
    );

    // 3. ScrapingCourse Antibot (200 OK)
    let scrapingcourse_200 = b"<html><head><title>Antibot Challenge</title></head><body><div id=\"antibot-challenge\">Please wait while your request is being verified...</div><script src=\"/antibot-challenge.js\"></script></body></html>";
    assert!(challenge_detected(&html_hdrs, scrapingcourse_200));
    assert_eq!(
        ContentInput::new(
            200,
            &html_hdrs,
            scrapingcourse_200,
            FetchTier::Http,
            "https://www.scrapingcourse.com/antibot-challenge"
        )
        .defect()
        .map(|e| e.kind),
        Some(FetchErrorKind::Blocked)
    );

    // 4. Anubis PoW Bot-Wall (200 OK)
    let anubis_200 = b"<html><head><title>Making sure you're not a bot!</title></head><body><script id=\"anubis_challenge\" type=\"application/json\">{\"challenge\":\"abc\"}</script><script src=\"/.within.website/x/cmd/anubis/static/js/main.mjs\"></script><p>Making sure you're not a bot! Protected by Anubis.</p></body></html>";
    assert!(challenge_detected(&html_hdrs, anubis_200));
    assert_eq!(
        ContentInput::new(
            200,
            &html_hdrs,
            anubis_200,
            FetchTier::Http,
            "https://git.example.org/"
        )
        .defect()
        .map(|e| e.kind),
        Some(FetchErrorKind::Blocked)
    );

    // 5. Cloudflare, DataDome, PerimeterX, AWS WAF, Incapsula 200 OK challenge pages
    let vendor_200_cases: &[(&str, &[u8], WafVendor)] = &[
        (
            "cloudflare turnstile",
            b"<html><head><title>Just a moment...</title></head><body><div class=\"cf-turnstile\"></div>Checking if the site connection is secure</body></html>",
            WafVendor::Cloudflare,
        ),
        (
            "datadome",
            b"<html><body><iframe src=\"https://geo.captcha-delivery.com/captcha/\"></iframe></body></html>",
            WafVendor::DataDome,
        ),
        (
            "perimeterx",
            b"<html><body><div id=\"px-captcha\"></div>Press & Hold to confirm you are a human.</body></html>",
            WafVendor::PerimeterX,
        ),
        (
            "aws waf",
            b"<html><body><div id=\"aws-waf-captcha\"></div><script src=\"https://token.awswaf.com/challenge.js\"></script></body></html>",
            WafVendor::AwsWaf,
        ),
        (
            "incapsula",
            b"<html><body>Request unsuccessful. Incapsula incident ID: 12345678</body></html>",
            WafVendor::Incapsula,
        ),
    ];
    for (name, body, expected_vendor) in vendor_200_cases {
        assert_eq!(
            classify_waf(200, &html_hdrs, body),
            Some(*expected_vendor),
            "{name} must classify on 200 OK"
        );
        assert!(
            challenge_detected(&html_hdrs, body),
            "{name} must trigger challenge_detected on 200 OK"
        );
        assert_eq!(
            ContentInput::new(200, &html_hdrs, body, FetchTier::Http, "https://waf.test/")
                .defect()
                .map(|e| e.kind),
            Some(FetchErrorKind::Blocked),
            "{name} 200 OK challenge must never pass as valid content"
        );
    }
}

#[tokio::test]
async fn tier1_zero_browser_pass_through_for_nuxt3_crossref_json_and_waf_escalation() {
    let mut routes = HashMap::new();

    // 1. Nuxt 3 `__NUXT_DATA__` shell -> Tier 1.5 HTTP (0 browser launches)
    routes.insert(
        "/nuxt3".into(),
        RouteResponse::html(
            r#"<!doctype html><html><head><title>Nuxt</title></head><body><div id="__nuxt"></div>
            <script type="application/json" id="__NUXT_DATA__" data-ssr="true">[
                ["ShallowReactive", 1],
                {"data": 2, "serverRendered": true},
                {"home": 3},
                {"title": 4, "body": 5},
                "Nuxt 3 Tier 1.5 Hydration",
                "Nuxt 3 pages embed full structured data in __NUXT_DATA__ flat arrays so RustScrapling resolves them on Tier 1.5 HTTP in milliseconds with zero browser escalations and preserves complete structured prose."
            ]</script>
            <script type="module" src="/_nuxt/entry.js"></script>
            </body></html>"#,
        ),
    );

    // 2. CrossRef `application/json` with embedded HTML `<div>` and WAF words in title -> Tier 1 HTTP (0 browser launches)
    routes.insert(
        "/crossref/works/10.1038/nature12373".into(),
        RouteResponse::new(
            "application/json; charset=utf-8",
            r#"{"status":"ok","message-type":"work","message":{"DOI":"10.1038/nature12373","title":["Analyzing Cloudflare and Vercel Security Checkpoint Reference #18.a1b2c3d4.1700000000.deadbeef"],"abstract":"<div>Short JATS HTML abstract with <script> mention</div>"}}"#,
        ),
    );

    // 3. 200 OK Vercel Security Checkpoint -> MUST escalate to browser
    routes.insert(
        "/vercel-200".into(),
        RouteResponse::html(
            r#"<html><head><title>Vercel Security Checkpoint</title><script src="/_vercel/security/challenge/c.js"></script></head><body>We're verifying your browser</body></html>"#,
        ),
    );

    // 4. 200 OK Anubis PoW -> MUST escalate to browser
    routes.insert(
        "/anubis-200".into(),
        RouteResponse::html(
            r#"<html><head><title>Making sure you're not a bot!</title></head><body><script id="anubis_challenge" type="application/json">{"difficulty":4}</script><p>Making sure you're not a bot! Protected by Anubis.</p></body></html>"#,
        ),
    );

    // 5. 200 OK ScrapingCourse Antibot -> MUST escalate to browser
    routes.insert(
        "/scrapingcourse-200".into(),
        RouteResponse::html(
            r#"<html><head><title>Antibot Challenge</title></head><body><div id="antibot-challenge">Please wait while your request is being verified...</div></body></html>"#,
        ),
    );

    let server = MockServer::new(routes);
    let (browser, browser_calls) = CountingBrowser::new();
    let fetcher = Fetcher::new(http_client(), FetchOptions::default()).with_browser(browser);

    // Nuxt 3 hydrates on Tier 1.5 HTTP with 0 browser calls.
    let nuxt_resp = fetcher
        .fetch(HttpRequest::get(server.url("/nuxt3")), FetchTier::Auto)
        .await
        .expect("Nuxt 3 should hydrate on HTTP");
    assert_eq!(nuxt_resp.tier, FetchTier::Http);
    assert!(String::from_utf8_lossy(&nuxt_resp.body).contains("Nuxt 3 Tier 1.5 Hydration"));
    assert_eq!(
        nuxt_resp
            .source
            .as_ref()
            .and_then(|s| s.alternate_id.as_deref()),
        Some("nuxt_data")
    );

    // CrossRef JSON stays on Tier 1 HTTP with 0 browser calls.
    let crossref_resp = fetcher
        .fetch(
            HttpRequest::get(server.url("/crossref/works/10.1038/nature12373")),
            FetchTier::Auto,
        )
        .await
        .expect("CrossRef JSON should resolve on Tier 1 HTTP");
    assert_eq!(crossref_resp.tier, FetchTier::Http);
    assert!(String::from_utf8_lossy(&crossref_resp.body).contains("10.1038/nature12373"));
    assert_eq!(
        browser_calls.load(Ordering::SeqCst),
        0,
        "Nuxt 3 and CrossRef JSON must not launch a browser"
    );

    // 200 OK challenge pages MUST escalate to browser rather than passing as valid HTTP content.
    for (idx, path) in ["/vercel-200", "/anubis-200", "/scrapingcourse-200"]
        .into_iter()
        .enumerate()
    {
        let resp = fetcher
            .fetch(HttpRequest::get(server.url(path)), FetchTier::Auto)
            .await
            .unwrap_or_else(|e| panic!("expected browser escalation for {path}: {e:?}"));
        assert_eq!(
            resp.tier,
            FetchTier::Browser,
            "200 OK challenge {path} must escalate to browser"
        );
        assert_eq!(browser_calls.load(Ordering::SeqCst), idx + 1);
    }
}
