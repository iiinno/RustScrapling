//! Deterministic local mock-server integration tests for `rscr map` (Issue #299).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use flate2::write::GzEncoder;
use flate2::Compression;
use serde_json::Value;

struct MockResponse {
    status: u16,
    content_type: String,
    body: Vec<u8>,
}

impl MockResponse {
    fn ok(content_type: &str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status: 200,
            content_type: content_type.to_owned(),
            body: body.into(),
        }
    }

    fn not_found() -> Self {
        Self {
            status: 404,
            content_type: "text/plain; charset=utf-8".to_owned(),
            body: b"Not Found".to_vec(),
        }
    }
}

struct MockServer {
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
}

impl MockServer {
    fn start<F>(build_routes: F) -> Self
    where
        F: FnOnce(&str) -> HashMap<String, MockResponse>,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        listener.set_nonblocking(true).expect("set nonblocking");
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");
        let routes = Arc::new(build_routes(&origin));
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();

        std::thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("/");
                        let resp = routes.get(path);
                        let fallback = MockResponse::not_found();
                        let r = resp.unwrap_or(&fallback);
                        let reason = if r.status == 200 { "OK" } else { "Not Found" };
                        let head = format!(
                            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            r.status,
                            reason,
                            r.content_type,
                            r.body.len()
                        );
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(&r.body);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self { addr, stop }
    }

    fn origin(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn gzip_bytes(data: &[u8]) -> Vec<u8> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}

fn build_full_site(origin: &str) -> HashMap<String, MockResponse> {
    let mut routes = HashMap::new();

    // 1. /llms.txt (highest priority)
    let llms = format!(
        "# Acme Docs\n\n## Security\n- [OAuth2 Authentication]({origin}/docs/oauth2): Configure OAuth2 tokens and scopes\n- [API Spec]({origin}/docs/api.md): OpenAPI reference\n"
    );
    routes.insert(
        "/llms.txt".into(),
        MockResponse::ok("text/plain; charset=utf-8", llms),
    );

    // 1b. /llms-full.txt (second priority; overlaps /docs/oauth2, adds /docs/rate-limits)
    let llms_full = format!(
        "# Full Docs\n- [OAuth2]({origin}/docs/oauth2)\n- [Rate Limits]({origin}/docs/rate-limits): Quotas and burst handling\n"
    );
    routes.insert(
        "/llms-full.txt".into(),
        MockResponse::ok("text/plain; charset=utf-8", llms_full),
    );

    // 2. /robots.txt pointing to sitemap index
    let robots = format!("User-agent: *\nSitemap: {origin}/sitemap-index.xml\n");
    routes.insert(
        "/robots.txt".into(),
        MockResponse::ok("text/plain; charset=utf-8", robots),
    );

    // 2b. /sitemap-index.xml pointing to a gzipped child sitemap
    let sitemap_index = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<sitemapindex xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <sitemap><loc>{origin}/sitemap-docs.xml.gz</loc></sitemap>
</sitemapindex>"#
    );
    routes.insert(
        "/sitemap-index.xml".into(),
        MockResponse::ok("application/xml; charset=utf-8", sitemap_index),
    );

    // 2c. /sitemap-docs.xml.gz (contains duplicate /docs/oauth2 + unique /docs/webhooks)
    let sitemap_docs = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <url><loc>{origin}/docs/oauth2</loc><lastmod>2026-12-01</lastmod></url>
  <url><loc>{origin}/docs/webhooks</loc><lastmod>2026-12-05</lastmod></url>
</urlset>"#
    );
    routes.insert(
        "/sitemap-docs.xml.gz".into(),
        MockResponse::ok("application/gzip", gzip_bytes(sitemap_docs.as_bytes())),
    );

    // 3. RSS feed discovered via <link rel="alternate">
    let rss = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel>
  <title>Acme Changelog</title>
  <item>
    <title>Passkey Login Support</title>
    <link>{origin}/blog/passkeys</link>
    <description>Passwordless authentication with WebAuthn</description>
  </item>
</channel></rss>"#
    );
    routes.insert(
        "/changelog.rss".into(),
        MockResponse::ok("application/rss+xml; charset=utf-8", rss),
    );

    // 4. Target homepage HTML (alternate feed link + internal links + external link + ignored image)
    let home = r#"<!doctype html><html><head>
<title>Acme Home</title>
<link rel="alternate" type="application/rss+xml" href="/changelog.rss">
</head><body>
<nav>
  <a href="/docs/oauth2">OAuth2</a>
  <a href="/docs/webhooks">Webhooks Setup</a>
  <a href="/jp/auth">認証ガイド</a>
  <a href="/assets/logo.png">Logo</a>
  <a href="https://external.invalid/other">External</a>
</nav>
</body></html>"#;
    routes.insert(
        "/".into(),
        MockResponse::ok("text/html; charset=utf-8", home),
    );

    // Pages for `--stdin` pipeline test
    routes.insert(
        "/docs/oauth2".into(),
        MockResponse::ok(
            "text/html; charset=utf-8",
            "<!doctype html><html><head><title>OAuth2</title></head><body><main><article><h1>OAuth2 Authentication</h1><p>Use bearer tokens and PKCE flows for secure client authentication across all endpoints.</p></article></main></body></html>",
        ),
    );
    routes.insert(
        "/blog/passkeys".into(),
        MockResponse::ok(
            "text/html; charset=utf-8",
            "<!doctype html><html><head><title>Passkeys</title></head><body><main><article><h1>Passkeys</h1><p>Passwordless WebAuthn authentication is now generally available for all teams.</p></article></main></body></html>",
        ),
    );

    routes
}

#[test]
fn map_merges_all_sources_in_priority_order_with_dedup_and_gzip_sitemap() {
    let server = MockServer::start(build_full_site);
    let bin = env!("CARGO_BIN_EXE_rustscrapling");

    let out = Command::new(bin)
        .args(["crawl", "map", &server.origin(), "--json", "--direct"])
        .output()
        .expect("run rscr map --json");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(doc["schema_version"], 1);
    assert_eq!(doc["sources"]["llms_txt"], 2);
    assert_eq!(doc["sources"]["llms_full_txt"], 1);
    assert_eq!(doc["sources"]["sitemap"], 1);
    assert_eq!(doc["sources"]["feed"], 1);
    assert_eq!(doc["sources"]["page_links"], 1);
    assert_eq!(doc["total_discovered"], 6);
    assert_eq!(doc["returned"], 6);

    let urls = doc["urls"].as_array().expect("urls array");
    let origin = server.origin();
    let by_url: HashMap<&str, &Value> = urls
        .iter()
        .map(|u| (u["url"].as_str().unwrap(), u))
        .collect();

    // Duplicate /docs/oauth2 keeps highest priority source `llms_txt` AND absorbs `lastmod` from sitemap.
    let oauth = by_url[format!("{origin}/docs/oauth2").as_str()];
    assert_eq!(oauth["source"], "llms_txt");
    assert_eq!(oauth["title"], "OAuth2 Authentication");
    assert_eq!(oauth["lastmod"], "2026-12-01");

    // .md from llms.txt is preserved.
    assert_eq!(
        by_url[format!("{origin}/docs/api.md").as_str()]["source"],
        "llms_txt"
    );
    // llms-full.txt unique URL
    assert_eq!(
        by_url[format!("{origin}/docs/rate-limits").as_str()]["source"],
        "llms_full_txt"
    );
    // gzipped child sitemap URL enriched with anchor title from page_links
    let webhooks = by_url[format!("{origin}/docs/webhooks").as_str()];
    assert_eq!(webhooks["source"], "sitemap");
    assert_eq!(webhooks["title"], "Webhooks Setup");
    assert_eq!(webhooks["lastmod"], "2026-12-05");
    // RSS feed URL
    assert_eq!(
        by_url[format!("{origin}/blog/passkeys").as_str()]["source"],
        "feed"
    );
    // Top-page internal link
    assert_eq!(
        by_url[format!("{origin}/jp/auth").as_str()]["source"],
        "page_links"
    );

    // External URLs and ignored extensions (.png) must not appear.
    assert!(!by_url.contains_key("https://external.invalid/other"));
    assert!(!by_url.contains_key(format!("{origin}/assets/logo.png").as_str()));
}

#[test]
fn map_query_filters_and_ranks_english_and_cjk_and_respects_limit() {
    let server = MockServer::start(build_full_site);
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let origin = server.origin();

    // English query
    let out = Command::new(bin)
        .args([
            "crawl",
            "map",
            &origin,
            "--query",
            "oauth2 tokens",
            "--limit",
            "1",
            "--json",
            "--direct",
        ])
        .output()
        .expect("run map --query");
    assert!(out.status.success());
    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(doc["returned"], 1);
    assert_eq!(doc["urls"][0]["url"], format!("{origin}/docs/oauth2"));
    assert!(doc["urls"][0]["score"].as_f64().unwrap_or(0.0) > 0.0);

    // Japanese CJK query matching anchor text "認証ガイド"
    let jp_out = Command::new(bin)
        .args([
            "crawl", "map", &origin, "--query", "認証", "--json", "--direct",
        ])
        .output()
        .expect("run map --query CJK");
    assert!(jp_out.status.success());
    let jp_doc: Value = serde_json::from_slice(&jp_out.stdout).expect("valid CJK JSON");
    assert_eq!(jp_doc["returned"], 1);
    assert_eq!(jp_doc["urls"][0]["url"], format!("{origin}/jp/auth"));
}

#[test]
fn map_plain_text_pipes_directly_into_auto_stdin() {
    let server = MockServer::start(build_full_site);
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let origin = server.origin();

    let map_out = Command::new(bin)
        .args([
            "crawl",
            "map",
            &origin,
            "--query",
            "authentication",
            "--limit",
            "2",
            "--direct",
        ])
        .output()
        .expect("run rscr map plain");
    assert!(
        map_out.status.success(),
        "map stderr: {}",
        String::from_utf8_lossy(&map_out.stderr)
    );
    let lines: Vec<&str> = std::str::from_utf8(&map_out.stdout)
        .unwrap()
        .lines()
        .collect();
    assert_eq!(lines.len(), 2, "expected 2 URL lines, got: {lines:?}");
    assert!(lines.iter().all(|l| l.starts_with(&origin)));

    // Pipe stdout directly into `rustscrapling auto --stdin --direct --format json`.
    let mut child = Command::new(bin)
        .args(["auto", "--stdin", "--direct", "--format", "json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn auto --stdin");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(&map_out.stdout)
        .unwrap();
    let auto_out = child.wait_with_output().expect("wait auto --stdin");
    assert!(
        auto_out.status.success(),
        "auto --stdin stderr: {}",
        String::from_utf8_lossy(&auto_out.stderr)
    );
    let ndjson: Vec<Value> = String::from_utf8_lossy(&auto_out.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("valid NDJSON line"))
        .collect();
    assert_eq!(ndjson.len(), 2);
}

#[test]
fn map_rejects_invalid_url_with_exit_code_2() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let out = Command::new(bin)
        .args(["crawl", "map", "not-a-valid-url"])
        .output()
        .expect("run map invalid url");
    assert_eq!(out.status.code(), Some(2));
    let err: Value = serde_json::from_slice(&out.stderr).expect("typed error JSON");
    assert_eq!(err["error"]["kind"], "invalid_arguments");
}
