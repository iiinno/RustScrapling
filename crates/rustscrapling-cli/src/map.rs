//! Fast, TOML-free site URL mapping (`rscr map`, Issue #299).
//!
//! Discovers and deduplicates URLs for a target site in strict priority order:
//! 1. `/llms.txt` and `/llms-full.txt`
//! 2. `/robots.txt` (`Sitemap:` directives) and `/sitemap.xml` (recursive
//!    `<sitemapindex>` expansion + `.xml.gz` gzip decompression)
//! 3. RSS / Atom feeds (`<link rel="alternate">` + common feed paths)
//! 4. Top-page navigation and internal links (`rustscrapling_spider::links`)
//!
//! When `--query` is provided, candidates are filtered and ranked using
//! `rustscrapling_extract::rank::rank_paragraphs` (Okapi BM25 / IDF) over URL
//! path tokens, anchor/link titles, and descriptions.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{BuildHasherDefault, Hasher};
use std::io::Read as _;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use clap::Args;
use flate2::read::GzDecoder;
use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use rustscrapling_dom::{Dom, NodeId, NodeKind};
use rustscrapling_extract::rank_paragraphs;
use rustscrapling_http::{
    decode_body, is_usable_llms_txt, llms_txt_candidates, HttpClient, HttpOptions, HttpRequest,
    HttpResponse, NativeMarkdownSource,
};
use rustscrapling_spider::{canonical_url, LinkExtractor, LinkExtractorConfig, IGNORED_EXTENSIONS};
use serde_json::{json, Map, Value};
use tokio::task::JoinSet;
use url::Url;

const MAX_SITEMAP_DECOMPRESSED_BYTES: u64 = 16 * 1024 * 1024;
const DEFAULT_MAX_LLMS_FULL_BYTES: usize = 4 * 1024 * 1024;
const MAX_CONCURRENT_SUBFETCHES: usize = 4;
const DEFAULT_FALLBACK_FEEDS: &[&str] = &["/feed.xml", "/rss.xml", "/atom.xml"];

#[derive(Args, Debug, Clone)]
pub struct MapArgs {
    /// Target site URL (e.g. https://docs.example.com).
    pub url: String,
    /// Optional relevance query to filter and rank discovered URLs via BM25/IDF.
    #[arg(long, short = 'q')]
    pub query: Option<String>,
    /// Maximum number of URLs to return (0 means unlimited).
    #[arg(long, short = 'n', default_value_t = 100)]
    pub limit: usize,
    /// Output structured JSON metadata instead of 1-URL-per-line plain text.
    #[arg(long)]
    pub json: bool,
    /// Include URLs on subdomains of the target host.
    #[arg(long)]
    pub include_subdomains: bool,
    /// Strip query strings before deduplicating discovered URLs.
    #[arg(long)]
    pub ignore_query: bool,
    /// Bypass environment proxy settings.
    #[arg(long)]
    pub direct: bool,
    /// Per-request HTTP timeout in seconds.
    #[arg(long, default_value_t = 10)]
    pub timeout: u64,
    /// Maximum `<sitemapindex>` recursion depth.
    #[arg(long, default_value_t = 3)]
    pub max_sitemap_depth: usize,
    /// Maximum number of sitemap documents to fetch.
    #[arg(long, default_value_t = 25)]
    pub max_sitemaps: usize,
    /// Opt in to parsing oversized `llms-full.txt` files above the default 4 MiB byte cap.
    #[arg(long)]
    pub allow_large_llms_full: bool,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum MapSource {
    LlmsTxt,
    LlmsFullTxt,
    MarkdownAlternate,
    Sitemap,
    Feed,
    PageLinks,
}

impl MapSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LlmsTxt => "llms_txt",
            Self::LlmsFullTxt => "llms_full_txt",
            Self::MarkdownAlternate => "markdown_alternate",
            Self::Sitemap => "sitemap",
            Self::Feed => "feed",
            Self::PageLinks => "page_links",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct MappedUrl {
    pub url: String,
    pub source: MapSource,
    pub title: Option<String>,
    pub description: Option<String>,
    pub lastmod: Option<String>,
    pub score: Option<f64>,
}

#[derive(Clone, Debug)]
struct RawCandidate {
    url: String,
    source: MapSource,
    title: Option<String>,
    description: Option<String>,
    lastmod: Option<String>,
}

#[derive(Default, Debug)]
struct SourceCounts {
    llms_txt: usize,
    llms_full_txt: usize,
    markdown_alternate: usize,
    sitemap: usize,
    feed: usize,
    page_links: usize,
}

impl SourceCounts {
    fn bump(&mut self, source: MapSource) {
        match source {
            MapSource::LlmsTxt => self.llms_txt += 1,
            MapSource::LlmsFullTxt => self.llms_full_txt += 1,
            MapSource::MarkdownAlternate => self.markdown_alternate += 1,
            MapSource::Sitemap => self.sitemap += 1,
            MapSource::Feed => self.feed += 1,
            MapSource::PageLinks => self.page_links += 1,
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "llms_txt": self.llms_txt,
            "llms_full_txt": self.llms_full_txt,
            "markdown_alternate": self.markdown_alternate,
            "sitemap": self.sitemap,
            "feed": self.feed,
            "page_links": self.page_links,
        })
    }
}

pub fn run(args: MapArgs) -> Result<(), String> {
    let parsed = validate_target_url(&args.url)?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| format!("creating runtime: {e}"))?;
    rt.block_on(run_async(args, parsed))
}

fn typed_error(kind: &str, message: impl Into<String>, hint: impl Into<String>) -> String {
    json!({
        "schema_version": 1,
        "error": {
            "kind": kind,
            "message": message.into(),
            "hint": hint.into(),
        }
    })
    .to_string()
}

fn validate_target_url(raw: &str) -> Result<Url, String> {
    let trimmed = raw.trim();
    let parsed = Url::parse(trimmed).map_err(|_| {
        typed_error(
            "invalid_arguments",
            format!("Invalid URL: {raw}"),
            "Pass a full http:// or https:// URL, e.g. `rscr map https://example.com`",
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(typed_error(
            "invalid_arguments",
            format!("Unsupported URL scheme or missing host: {raw}"),
            "Pass an http:// or https:// URL with a valid host",
        ));
    }
    Ok(parsed)
}

async fn run_async(args: MapArgs, target_url: Url) -> Result<(), String> {
    let started = Instant::now();
    let timeout = Duration::from_secs(args.timeout.max(1));
    let mut http_options = HttpOptions {
        direct: args.direct,
        timeout,
        read_timeout: timeout,
        connect_timeout: timeout.min(Duration::from_secs(10)),
        follow_redirects: true,
        max_redirects: Some(5),
        stealthy_headers: true,
        ..Default::default()
    };
    crate::policy::guard_http(&mut http_options);
    let client = HttpClient::new(http_options).map_err(|e| format!("http init: {e}"))?;

    let target_host = target_url
        .host_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let origin = origin_base(&target_url);

    let llms_candidates = llms_txt_candidates(target_url.as_str());
    let llms_url = llms_candidates
        .iter()
        .find(|(s, _)| *s == NativeMarkdownSource::LlmsTxt)
        .map(|(_, u)| u.clone());
    let llms_full_url = llms_candidates
        .iter()
        .find(|(s, _)| *s == NativeMarkdownSource::LlmsFullTxt)
        .map(|(_, u)| u.clone());
    let subdir_llms_urls = llms_v2_subdir_candidates(&target_url, llms_url.as_deref());
    let robots_url = origin.join("/robots.txt").ok().map(|u| u.to_string());

    // Phase 1: probe llms.txt, byte-cap-guarded llms-full.txt, robots.txt, and target page concurrently.
    let (llms_resp, (llms_full_resp, llms_full_skipped_large), robots_resp, page_resp) = tokio::join!(
        fetch_optional(&client, llms_url.as_deref(), true),
        fetch_llms_full_guarded(
            &client,
            llms_full_url.as_deref(),
            args.allow_large_llms_full,
        ),
        fetch_optional(&client, robots_url.as_deref(), false),
        fetch_optional(&client, Some(target_url.as_str()), false),
    );

    let final_url = page_resp
        .as_ref()
        .map(|r| r.final_url.clone())
        .unwrap_or_else(|| target_url.to_string());
    let effective_host = Url::parse(&final_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .unwrap_or_else(|| target_host.clone());

    // 1. Parse /llms.txt and /llms-full.txt (guarded against 25-56 MB giants unless opted in)
    let mut llms_entries = Vec::new();
    if let Some(resp) = llms_resp.as_ref() {
        if is_usable_llms_txt(resp.status, &resp.headers, &resp.body) {
            let text = decode_body(&resp.headers, &resp.body, &resp.final_url).0;
            llms_entries.extend(parse_llms_txt(&resp.final_url, &text, MapSource::LlmsTxt));
        }
    }
    let mut llms_full_entries = Vec::new();
    if let Some(resp) = llms_full_resp.as_ref() {
        if is_usable_llms_txt(resp.status, &resp.headers, &resp.body) {
            let text = decode_body(&resp.headers, &resp.body, &resp.final_url).0;
            llms_full_entries.extend(parse_llms_txt(
                &resp.final_url,
                &text,
                MapSource::LlmsFullTxt,
            ));
        }
    }

    // Parse target page HTML once for markdown alternates, feeds, and internal links.
    let page_html = page_resp
        .as_ref()
        .filter(|r| (200..300).contains(&r.status) && !r.body.is_empty())
        .map(|r| {
            let decoded = decode_body(&r.headers, &r.body, &r.final_url).0;
            (r.final_url.clone(), decoded)
        });

    let mut sitemap_seeds = Vec::new();
    if let Some(resp) = robots_resp.as_ref() {
        if (200..300).contains(&resp.status) {
            let text = decode_body(&resp.headers, &resp.body, &resp.final_url).0;
            sitemap_seeds.extend(parse_robots_sitemaps(&resp.final_url, &text));
        }
    }
    if let Ok(default_sm) = origin.join("/sitemap.xml") {
        let s = default_sm.to_string();
        if !sitemap_seeds.contains(&s) {
            sitemap_seeds.push(s);
        }
    }

    let mut feed_seeds = Vec::new();
    let mut markdown_alt_entries = Vec::new();
    let mut page_link_entries = Vec::new();
    if let Some((base, html)) = page_html.as_ref() {
        if let Ok(dom) = parse_html(html, &Html5Options::default()) {
            markdown_alt_entries = discover_markdown_alternate_links_from_dom(base, &dom);
            feed_seeds = discover_feed_links_from_dom(base, &dom);
            page_link_entries = extract_page_links_with_dom(
                base,
                html,
                Some(&dom),
                &effective_host,
                args.include_subdomains,
            );
        } else {
            page_link_entries =
                extract_page_links(base, html, &effective_host, args.include_subdomains);
        }
    }
    if feed_seeds.is_empty() {
        for path in DEFAULT_FALLBACK_FEEDS {
            if let Ok(u) = origin.join(path) {
                feed_seeds.push(u.to_string());
            }
        }
    }

    // Phase 2: fetch subdirectory llms.txt (v2), sitemaps (recursive + .xml.gz), and RSS/Atom feeds concurrently.
    let (subdir_llms_entries, sitemap_entries, feed_entries) = tokio::join!(
        collect_subdir_llms_txt(&client, subdir_llms_urls),
        collect_sitemaps(
            &client,
            sitemap_seeds,
            &effective_host,
            args.include_subdomains,
            args.max_sitemap_depth,
            args.max_sitemaps,
        ),
        collect_feeds(&client, feed_seeds),
    );

    // Phase 3: merge in strict priority order and deduplicate.
    let mut ordered_candidates = Vec::with_capacity(
        llms_entries.len()
            + subdir_llms_entries.len()
            + llms_full_entries.len()
            + markdown_alt_entries.len()
            + sitemap_entries.len()
            + feed_entries.len()
            + page_link_entries.len(),
    );
    ordered_candidates.extend(llms_entries);
    ordered_candidates.extend(subdir_llms_entries);
    ordered_candidates.extend(llms_full_entries);
    ordered_candidates.extend(markdown_alt_entries);
    ordered_candidates.extend(sitemap_entries);
    ordered_candidates.extend(feed_entries);
    ordered_candidates.extend(page_link_entries);

    let (mut entries, counts) = merge_and_deduplicate(
        ordered_candidates,
        &effective_host,
        args.include_subdomains,
        args.ignore_query,
    );
    let total_discovered = entries.len();

    // Phase 4: optional BM25/IDF query filtering and ranking.
    let query_trimmed = args
        .query
        .as_deref()
        .map(str::trim)
        .filter(|q| !q.is_empty());
    if let Some(query) = query_trimmed {
        entries = rank_and_filter_entries(entries, query);
    }

    if args.limit > 0 && entries.len() > args.limit {
        entries.truncate(args.limit);
    }

    // Phase 5: emit output.
    if args.json {
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let urls_json: Vec<Value> = entries.iter().map(entry_to_json).collect();
        let payload = json!({
            "schema_version": 1,
            "url": args.url,
            "final_url": final_url,
            "query": query_trimmed,
            "limit": args.limit,
            "total_discovered": total_discovered,
            "returned": entries.len(),
            "elapsed_ms": elapsed_ms,
            "llms_full_skipped_large": llms_full_skipped_large,
            "sources": counts.to_json(),
            "urls": urls_json,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload)
                .map_err(|e| format!("serializing map JSON: {e}"))?
        );
    } else {
        for entry in &entries {
            println!("{}", entry.url);
        }
    }

    Ok(())
}

fn entry_to_json(entry: &MappedUrl) -> Value {
    let mut obj = Map::new();
    obj.insert("url".to_owned(), Value::String(entry.url.clone()));
    obj.insert(
        "source".to_owned(),
        Value::String(entry.source.as_str().to_owned()),
    );
    if let Some(title) = entry.title.as_ref().filter(|s| !s.is_empty()) {
        obj.insert("title".to_owned(), Value::String(title.clone()));
    }
    if let Some(desc) = entry.description.as_ref().filter(|s| !s.is_empty()) {
        obj.insert("description".to_owned(), Value::String(desc.clone()));
    }
    if let Some(lastmod) = entry.lastmod.as_ref().filter(|s| !s.is_empty()) {
        obj.insert("lastmod".to_owned(), Value::String(lastmod.clone()));
    }
    if let Some(score) = entry.score {
        let rounded = (score * 10_000.0).round() / 10_000.0;
        obj.insert("score".to_owned(), json!(rounded));
    }
    Value::Object(obj)
}

fn origin_base(url: &Url) -> Url {
    let mut base = url.clone();
    base.set_path("/");
    base.set_query(None);
    base.set_fragment(None);
    base
}

async fn fetch_optional(
    client: &HttpClient,
    url: Option<&str>,
    prefer_markdown: bool,
) -> Option<HttpResponse> {
    let url = url?;
    let mut req = HttpRequest::get(url);
    if prefer_markdown {
        req = req.prefer_markdown();
    }
    client.request(req).await.ok()
}

/// Returns `true` if `llms-full.txt` exceeds `max_bytes` according to either
/// `Content-Length` or actual decoded body length. Guards against 25–56 MB
/// giant `llms-full.txt` files unless explicitly opted in.
fn llms_full_exceeds_byte_cap(
    headers: &[(String, String)],
    body_len: usize,
    max_bytes: usize,
) -> bool {
    if body_len > max_bytes {
        return true;
    }
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("content-length") {
            if let Ok(len) = v.trim().parse::<usize>() {
                if len > max_bytes {
                    return true;
                }
            }
        }
    }
    false
}

/// Fetch `/llms-full.txt` with a byte-cap safety guard.
/// When `allow_large` is false, issues a lightweight `HEAD` probe first to skip
/// downloading 25–56 MB files before falling back to a guarded `GET`.
async fn fetch_llms_full_guarded(
    client: &HttpClient,
    url: Option<&str>,
    allow_large: bool,
) -> (Option<HttpResponse>, bool) {
    let Some(url) = url else {
        return (None, false);
    };
    if !allow_large {
        let head_req = HttpRequest::new("HEAD", url).prefer_markdown();
        if let Ok(head_resp) = client.request(head_req).await {
            if (200..300).contains(&head_resp.status)
                && llms_full_exceeds_byte_cap(&head_resp.headers, 0, DEFAULT_MAX_LLMS_FULL_BYTES)
            {
                return (None, true);
            }
        }
    }
    let Some(resp) = fetch_optional(client, Some(url), true).await else {
        return (None, false);
    };
    if !allow_large
        && (200..300).contains(&resp.status)
        && llms_full_exceeds_byte_cap(&resp.headers, resp.body.len(), DEFAULT_MAX_LLMS_FULL_BYTES)
    {
        return (None, true);
    }
    (Some(resp), false)
}

/// `llms.txt` v2 subdirectory discovery: derives path-prefix `llms.txt` URLs
/// (e.g. `/docs/llms.txt`, `/api/v2/llms.txt`) deduplicated against the root URL.
fn llms_v2_subdir_candidates(target_url: &Url, existing_llms_url: Option<&str>) -> Vec<String> {
    let origin = origin_base(target_url);
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    if let Some(root) = existing_llms_url {
        seen.insert(root.to_owned());
    }

    let segments: Vec<&str> = target_url
        .path_segments()
        .map(|segs| segs.filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();

    // If the target path has directory segments, probe the deepest directory
    // prefix and top-level directory prefix (e.g. `/docs/api/auth` -> `/docs/api/llms.txt`, `/docs/llms.txt`).
    if !segments.is_empty() {
        let dir_count = if target_url.path().ends_with('/') {
            segments.len()
        } else if segments.len() > 1 {
            segments.len() - 1
        } else if !segments[0].contains('.') {
            1
        } else {
            0
        };
        if dir_count > 0 {
            let deep_path = format!("/{}/llms.txt", segments[..dir_count].join("/"));
            if let Ok(u) = origin.join(&deep_path) {
                let s = u.to_string();
                if seen.insert(s.clone()) {
                    out.push(s);
                }
            }
            if dir_count > 1 {
                let top_path = format!("/{}/llms.txt", segments[0]);
                if let Ok(u) = origin.join(&top_path) {
                    let s = u.to_string();
                    if seen.insert(s.clone()) {
                        out.push(s);
                    }
                }
            }
        }
    }

    if let Ok(docs_llms) = origin.join("/docs/llms.txt") {
        let s = docs_llms.to_string();
        if seen.insert(s.clone()) {
            out.push(s);
        }
    }
    out
}

async fn collect_subdir_llms_txt(client: &HttpClient, urls: Vec<String>) -> Vec<RawCandidate> {
    if urls.is_empty() {
        return Vec::new();
    }
    let mut join_set = JoinSet::new();
    for url in urls.into_iter().take(MAX_CONCURRENT_SUBFETCHES) {
        let http = client.clone();
        join_set.spawn(async move {
            let req = HttpRequest::get(url.clone()).prefer_markdown();
            http.request(req).await.ok()
        });
    }
    let mut out = Vec::new();
    while let Some(joined) = join_set.join_next().await {
        let Ok(Some(resp)) = joined else {
            continue;
        };
        if is_usable_llms_txt(resp.status, &resp.headers, &resp.body) {
            let text = decode_body(&resp.headers, &resp.body, &resp.final_url).0;
            out.extend(parse_llms_txt(&resp.final_url, &text, MapSource::LlmsTxt));
        }
    }
    out
}

/// Fast identity hasher for pre-hashed 64-bit keys.
#[derive(Default)]
struct IdentityU64Hasher(u64);

impl Hasher for IdentityU64Hasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        if bytes.len() == 8 {
            self.0 = u64::from_ne_bytes(bytes.try_into().unwrap());
        } else {
            let mut h = 0xcbf29ce484222325u64;
            for &b in bytes {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x100000001b3);
            }
            self.0 = h;
        }
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = i;
    }
}

#[inline]
fn hash_bytes_64(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    // Finalizer mix (Murmur3 fmix64) for strong avalanche across 64 bits.
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51afd7ed558ccd);
    h ^= h >> 33;
    h = h.wrapping_mul(0xc4ceb9fe1a85ec53);
    h ^ (h >> 33)
}

#[inline]
fn ignored_extensions_set() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| IGNORED_EXTENSIONS.iter().copied().collect())
}

#[inline]
fn host_allowed(candidate_host: &str, target_host: &str, include_subdomains: bool) -> bool {
    if candidate_host.eq_ignore_ascii_case(target_host) {
        return true;
    }
    if include_subdomains && candidate_host.len() > target_host.len() {
        let prefix_len = candidate_host.len() - target_host.len();
        return candidate_host.as_bytes()[prefix_len - 1] == b'.'
            && candidate_host[prefix_len..].eq_ignore_ascii_case(target_host);
    }
    // Keep strict host matching so subdomains are excluded unless
    // `--include-subdomains` is explicitly set.
    false
}

#[inline]
fn has_ignored_extension_path(path: &str) -> bool {
    let last = path.rsplit('/').next().unwrap_or_default();
    let bytes = last.as_bytes();
    if !bytes.contains(&b'.') {
        return false;
    }
    let set = ignored_extensions_set();
    let has_upper = bytes.iter().any(u8::is_ascii_uppercase);
    if !has_upper {
        for (i, &b) in bytes.iter().enumerate() {
            if b == b'.' {
                let ext = &last[i + 1..];
                if !ext.is_empty() && !ext.starts_with('.') && set.contains(ext) {
                    return true;
                }
            }
        }
        return false;
    }
    let mut stack_buf = [0u8; 32];
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'.' {
            let ext = &last[i + 1..];
            if ext.is_empty() || ext.starts_with('.') {
                continue;
            }
            if ext.len() <= stack_buf.len() {
                for (dst, &src) in stack_buf[..ext.len()].iter_mut().zip(ext.as_bytes()) {
                    *dst = src.to_ascii_lowercase();
                }
                if let Ok(lower_ext) = std::str::from_utf8(&stack_buf[..ext.len()]) {
                    if set.contains(lower_ext) {
                        return true;
                    }
                }
            } else {
                let lower = ext.to_ascii_lowercase();
                if set.contains(lower.as_str()) {
                    return true;
                }
            }
        }
    }
    false
}

#[inline]
fn is_safe_canonical_host_byte(b: u8) -> bool {
    matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.')
}

#[inline]
fn is_safe_canonical_path_byte(b: u8) -> bool {
    b > 0x20 && b < 0x7f && !matches!(b, b'\\' | b'%' | b'<' | b'>' | b'"' | b'`' | b'{' | b'}')
}

#[inline]
fn is_safe_canonical_query_byte(b: u8) -> bool {
    b > 0x20
        && b < 0x7f
        && !matches!(
            b,
            b'\\' | b'%' | b'<' | b'>' | b'"' | b'`' | b'{' | b'}' | b'&' | b'+'
        )
}

/// Fast-path URL normalization & filtering for clean ASCII HTTP(S) URLs.
/// Falls back to `Url::parse` + `canonical_url` for any complex or non-canonical URL.
fn normalize_candidate_url(
    raw: &str,
    target_host: &str,
    include_subdomains: bool,
    ignore_query: bool,
) -> Option<String> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();

    // Fast path: lowercase `https://` or `http://`
    let after_scheme = if bytes.starts_with(b"https://") {
        8
    } else if bytes.starts_with(b"http://") {
        7
    } else {
        return normalize_candidate_url_slow(
            trimmed,
            target_host,
            include_subdomains,
            ignore_query,
        );
    };

    // Scan host up to `/`, `?`, `#`, or end.
    let mut host_end = after_scheme;
    while host_end < bytes.len() {
        let b = bytes[host_end];
        if b == b'/' || b == b'?' || b == b'#' {
            break;
        }
        if !is_safe_canonical_host_byte(b) {
            return normalize_candidate_url_slow(
                trimmed,
                target_host,
                include_subdomains,
                ignore_query,
            );
        }
        host_end += 1;
    }
    if host_end == after_scheme {
        return None;
    }
    let host = &trimmed[after_scheme..host_end];
    if host.starts_with('.') || host.ends_with('.') || host.contains("..") {
        return normalize_candidate_url_slow(
            trimmed,
            target_host,
            include_subdomains,
            ignore_query,
        );
    }
    if !host_allowed(host, target_host, include_subdomains) {
        return None;
    }

    // Must have a path starting with `/` to stay on the fast path (otherwise Url::parse adds `/`).
    if host_end >= bytes.len() || bytes[host_end] != b'/' {
        return normalize_candidate_url_slow(
            trimmed,
            target_host,
            include_subdomains,
            ignore_query,
        );
    }

    // Scan path up to `?`, `#`, or end.
    let mut path_end = host_end;
    let mut prev = 0u8;
    while path_end < bytes.len() {
        let b = bytes[path_end];
        if b == b'?' || b == b'#' {
            break;
        }
        if !is_safe_canonical_path_byte(b) || (prev == b'/' && b == b'.') {
            return normalize_candidate_url_slow(
                trimmed,
                target_host,
                include_subdomains,
                ignore_query,
            );
        }
        prev = b;
        path_end += 1;
    }
    let path = &trimmed[host_end..path_end];
    if has_ignored_extension_path(path) {
        return None;
    }

    if path_end == bytes.len() {
        return Some(trimmed.to_owned());
    }

    if ignore_query || bytes[path_end] == b'#' {
        // Strip query (if ignore_query) and/or fragment directly.
        return Some(trimmed[..path_end].to_owned());
    }

    // `bytes[path_end] == b'?'` and `!ignore_query`:
    // Fast-path empty query (`?` or `?#`) or single clean query parameter (no `&`).
    let mut query_end = path_end + 1;
    while query_end < bytes.len() {
        let b = bytes[query_end];
        if b == b'#' {
            break;
        }
        if !is_safe_canonical_query_byte(b) {
            return normalize_candidate_url_slow(
                trimmed,
                target_host,
                include_subdomains,
                ignore_query,
            );
        }
        query_end += 1;
    }
    if query_end == path_end + 1 {
        // Empty query `?` collapses to path without `?`.
        return Some(trimmed[..path_end].to_owned());
    }
    Some(trimmed[..query_end].to_owned())
}

fn normalize_candidate_url_slow(
    trimmed: &str,
    target_host: &str,
    include_subdomains: bool,
    ignore_query: bool,
) -> Option<String> {
    let mut parsed = Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?;
    if !host_allowed(host, target_host, include_subdomains) {
        return None;
    }
    if has_ignored_extension_path(parsed.path()) {
        return None;
    }
    if ignore_query {
        parsed.set_query(None);
    }
    canonical_url(parsed.as_str(), false)
}

fn merge_and_deduplicate(
    candidates: Vec<RawCandidate>,
    target_host: &str,
    include_subdomains: bool,
    ignore_query: bool,
) -> (Vec<MappedUrl>, SourceCounts) {
    let cap = candidates.len();
    let mut entries: Vec<MappedUrl> = Vec::with_capacity(cap);
    let mut index_by_hash: HashMap<u64, usize, BuildHasherDefault<IdentityU64Hasher>> =
        HashMap::with_capacity_and_hasher(cap, BuildHasherDefault::default());
    let mut hash_collisions: Vec<(u64, usize)> = Vec::new();
    let mut counts = SourceCounts::default();

    for cand in candidates {
        let Some(norm_url) =
            normalize_candidate_url(&cand.url, target_host, include_subdomains, ignore_query)
        else {
            continue;
        };
        let h = hash_bytes_64(norm_url.as_bytes());
        let mut existing_idx = None;
        if let Some(&idx) = index_by_hash.get(&h) {
            if entries[idx].url == norm_url {
                existing_idx = Some(idx);
            } else {
                for &(ch, cidx) in &hash_collisions {
                    if ch == h && entries[cidx].url == norm_url {
                        existing_idx = Some(cidx);
                        break;
                    }
                }
            }
        }
        if let Some(idx) = existing_idx {
            let existing = &mut entries[idx];
            if existing.title.is_none() && cand.title.is_some() {
                existing.title = cand.title;
            }
            if existing.description.is_none() && cand.description.is_some() {
                existing.description = cand.description;
            }
            if existing.lastmod.is_none() && cand.lastmod.is_some() {
                existing.lastmod = cand.lastmod;
            }
            continue;
        }
        let idx = entries.len();
        if let Some(prev) = index_by_hash.insert(h, idx) {
            hash_collisions.push((h, prev));
        }
        counts.bump(cand.source);
        entries.push(MappedUrl {
            url: norm_url,
            source: cand.source,
            title: cand.title,
            description: cand.description,
            lastmod: cand.lastmod,
            score: None,
        });
    }

    (entries, counts)
}

/// Build searchable text for a `MappedUrl` and rank/filter with Okapi BM25/IDF.
fn rank_and_filter_entries(entries: Vec<MappedUrl>, query: &str) -> Vec<MappedUrl> {
    let mut docs: Vec<String> = Vec::with_capacity(entries.len());
    for entry in &entries {
        docs.push(build_rank_document(entry));
    }
    let ranked = rank_paragraphs(&docs, query);
    let mut slots: Vec<Option<MappedUrl>> = entries.into_iter().map(Some).collect();
    let mut out = Vec::with_capacity(ranked.len());
    for item in ranked {
        if item.score <= 0.0 {
            continue;
        }
        if let Some(mut entry) = slots[item.index].take() {
            entry.score = Some(item.score);
            out.push(entry);
        }
    }
    out
}

#[inline]
fn split_url_path_and_query(url: &str) -> (&str, Option<&str>) {
    let bytes = url.as_bytes();
    let start = if let Some(pos) = url.find("://") {
        pos + 3
    } else {
        return ("", None);
    };
    let rest = &bytes[start..];
    let path_rel = match rest
        .iter()
        .position(|&b| b == b'/' || b == b'?' || b == b'#')
    {
        Some(p) => p,
        None => return ("", None),
    };
    let path_start = start + path_rel;
    let tail = &bytes[path_start..];
    let hash_pos = tail.iter().position(|&b| b == b'#').unwrap_or(tail.len());
    let no_frag = &url[path_start..path_start + hash_pos];
    if let Some(q_pos) = no_frag.find('?') {
        (&no_frag[..q_pos], Some(&no_frag[q_pos + 1..]))
    } else {
        (no_frag, None)
    }
}

fn push_tokenized_trimmed(out: &mut String, input: &str, is_sep: impl Fn(u8) -> bool) {
    let bytes = input.as_bytes();
    let mut start = 0usize;
    while start < bytes.len() && (bytes[start].is_ascii_whitespace() || is_sep(bytes[start])) {
        start += 1;
    }
    let mut end = bytes.len();
    while end > start && (bytes[end - 1].is_ascii_whitespace() || is_sep(bytes[end - 1])) {
        end -= 1;
    }
    if start >= end {
        return;
    }
    if !out.is_empty() {
        out.push(' ');
    }
    let slice = &input[start..end];
    if slice.is_ascii() {
        out.reserve(slice.len());
        for &b in slice.as_bytes() {
            out.push(if is_sep(b) { ' ' } else { b as char });
        }
    } else {
        for c in slice.chars() {
            if c.is_ascii() && is_sep(c as u8) {
                out.push(' ');
            } else {
                out.push(c);
            }
        }
    }
}

fn build_rank_document(entry: &MappedUrl) -> String {
    let (path, query) = split_url_path_and_query(&entry.url);
    let cap = path.len()
        + query.map_or(0, str::len)
        + entry.title.as_deref().map_or(0, str::len)
        + entry.description.as_deref().map_or(0, str::len)
        + 4;
    let mut out = String::with_capacity(cap);
    push_tokenized_trimmed(&mut out, path, |b| matches!(b, b'/' | b'-' | b'_' | b'.'));
    if let Some(q) = query {
        push_tokenized_trimmed(&mut out, q, |b| {
            matches!(b, b'&' | b'=' | b'+' | b'-' | b'_' | b'%')
        });
    }
    if let Some(title) = entry.title.as_deref() {
        if !title.is_empty() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(title);
        }
    }
    if let Some(desc) = entry.description.as_deref() {
        if !desc.is_empty() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(desc);
        }
    }
    out
}

/// Parse `/llms.txt` or `/llms-full.txt` Markdown links and bare URLs.
fn parse_llms_txt(base_url: &str, text: &str, source: MapSource) -> Vec<RawCandidate> {
    let Ok(base) = Url::parse(base_url) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut current_heading: Option<String> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('#') {
            let heading = line.trim_start_matches('#').trim();
            if !heading.is_empty() {
                current_heading = Some(heading.to_owned());
            }
            continue;
        }

        let mut found_md_link = false;
        let mut rest = line;
        while let Some(open_bracket) = rest.find('[') {
            let after_open = &rest[open_bracket + 1..];
            let Some(close_bracket) = after_open.find(']') else {
                break;
            };
            let label = after_open[..close_bracket].trim();
            let after_bracket = &after_open[close_bracket + 1..];
            if !after_bracket.starts_with('(') {
                rest = after_bracket;
                continue;
            }
            let after_paren = &after_bracket[1..];
            let Some(close_paren) = find_matching_paren(after_paren) else {
                break;
            };
            let raw_target = after_paren[..close_paren].trim();
            let tail = after_paren[close_paren + 1..].trim();
            rest = tail;

            let href = extract_markdown_href(raw_target);
            if href.is_empty() {
                continue;
            }
            if let Ok(resolved) = base.join(href) {
                found_md_link = true;
                let cleaned_tail = clean_llms_description(tail);
                let desc = match (cleaned_tail, current_heading.as_deref()) {
                    (Some(d), Some(h)) if !d.eq_ignore_ascii_case(h) => Some(format!("{h}: {d}")),
                    (Some(d), _) => Some(d),
                    (None, Some(h)) => Some(h.to_owned()),
                    (None, None) => None,
                };
                out.push(RawCandidate {
                    url: resolved.to_string(),
                    source,
                    title: (!label.is_empty()).then(|| label.to_owned()),
                    description: desc,
                    lastmod: None,
                });
            }
        }

        if !found_md_link {
            for token in line.split_whitespace() {
                let candidate = token.trim_matches(|c: char| {
                    matches!(c, '<' | '>' | '(' | ')' | '[' | ']' | ',' | ';' | '.' | '"')
                });
                if candidate.starts_with("http://") || candidate.starts_with("https://") {
                    if let Ok(resolved) = Url::parse(candidate) {
                        out.push(RawCandidate {
                            url: resolved.to_string(),
                            source,
                            title: None,
                            description: current_heading.clone(),
                            lastmod: None,
                        });
                    }
                }
            }
        }
    }
    out
}

fn find_matching_paren(s: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (idx, ch) in s.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                if depth == 0 {
                    return Some(idx);
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    None
}

fn extract_markdown_href(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('<') {
        if let Some(end) = inner.find('>') {
            return inner[..end].trim();
        }
    }
    trimmed.split_whitespace().next().unwrap_or("")
}

fn clean_llms_description(tail: &str) -> Option<String> {
    let trimmed = tail
        .trim_start_matches([':', '-', '–', '—', '|', ' ', '\t'])
        .trim();
    if trimmed.is_empty() || trimmed.starts_with('[') {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Extract `Sitemap:` URLs from `robots.txt`.
fn parse_robots_sitemaps(base_url: &str, text: &str) -> Vec<String> {
    let Ok(base) = Url::parse(base_url) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen_raw: HashSet<&str> = HashSet::new();
    let mut seen_resolved: HashSet<String> = HashSet::new();
    for raw_line in text.lines() {
        let trimmed_start = raw_line.trim_start();
        let bytes = trimmed_start.as_bytes();
        // Fast reject: 95%+ of robots.txt lines do not start with `sitemap:` (case-insensitive).
        if bytes.len() < 8
            || !bytes[0].eq_ignore_ascii_case(&b's')
            || !trimmed_start.as_bytes()[..8].eq_ignore_ascii_case(b"sitemap:")
        {
            continue;
        }
        let rest = &trimmed_start[8..];
        let before_comment = match rest.find('#') {
            Some(pos) => &rest[..pos],
            None => rest,
        };
        let value = before_comment.trim();
        if value.is_empty() || !seen_raw.insert(value) {
            continue;
        }
        if let Ok(resolved) = base.join(value) {
            if matches!(resolved.scheme(), "http" | "https") {
                let s = resolved.to_string();
                if seen_resolved.insert(s.clone()) {
                    out.push(s);
                }
            }
        }
    }
    out
}

/// Recursively fetch and expand XML sitemaps (including `<sitemapindex>` and `.xml.gz`).
async fn collect_sitemaps(
    client: &HttpClient,
    seeds: Vec<String>,
    target_host: &str,
    include_subdomains: bool,
    max_depth: usize,
    max_sitemaps: usize,
) -> Vec<RawCandidate> {
    if max_sitemaps == 0 || seeds.is_empty() {
        return Vec::new();
    }

    let mut queue: VecDeque<(String, usize)> = VecDeque::new();
    let mut visited: HashSet<String> = HashSet::new();
    for seed in seeds {
        if visited.insert(seed.clone()) {
            queue.push_back((seed, 0));
        }
    }

    let mut fetched = 0usize;
    let mut out = Vec::new();

    while !queue.is_empty() && fetched < max_sitemaps {
        let mut batch = Vec::new();
        while batch.len() < MAX_CONCURRENT_SUBFETCHES && fetched < max_sitemaps {
            let Some(item) = queue.pop_front() else {
                break;
            };
            fetched += 1;
            batch.push(item);
        }

        let mut join_set = JoinSet::new();
        for (url, depth) in batch {
            let http = client.clone();
            join_set.spawn(async move {
                let resp = http.request(HttpRequest::get(url.clone())).await.ok();
                (url, depth, resp)
            });
        }

        while let Some(joined) = join_set.join_next().await {
            let Ok((url, depth, Some(resp))) = joined else {
                continue;
            };
            if !(200..300).contains(&resp.status) || resp.body.is_empty() {
                continue;
            }
            let Some(xml) = decode_sitemap_body(&url, &resp.headers, &resp.body) else {
                continue;
            };
            let parsed = parse_sitemap_xml(&xml);
            if depth < max_depth {
                for child in parsed.child_sitemaps {
                    let Ok(resolved) = Url::parse(&resp.final_url)
                        .and_then(|base| base.join(&child))
                        .or_else(|_| Url::parse(&child))
                    else {
                        continue;
                    };
                    let Some(host) = resolved.host_str() else {
                        continue;
                    };
                    if !host_allowed(host, target_host, include_subdomains) {
                        continue;
                    }
                    let child_str = resolved.to_string();
                    if visited.insert(child_str.clone()) {
                        queue.push_back((child_str, depth + 1));
                    }
                }
            }
            for entry in parsed.urls {
                out.push(RawCandidate {
                    url: entry.loc,
                    source: MapSource::Sitemap,
                    title: None,
                    description: None,
                    lastmod: entry.lastmod,
                });
            }
        }
    }

    out
}

fn decode_sitemap_body(url: &str, headers: &[(String, String)], body: &[u8]) -> Option<String> {
    let has_gzip_magic = body.len() >= 2 && body[0] == 0x1f && body[1] == 0x8b;
    let is_gz_hint = has_gzip_magic
        || url.to_ascii_lowercase().ends_with(".gz")
        || headers.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("content-type") && v.to_ascii_lowercase().contains("gzip")
        });

    if has_gzip_magic || (is_gz_hint && has_gzip_magic) {
        let mut decoder = GzDecoder::new(body).take(MAX_SITEMAP_DECOMPRESSED_BYTES);
        let mut decompressed = Vec::new();
        decoder.read_to_end(&mut decompressed).ok()?;
        Some(String::from_utf8_lossy(&decompressed).into_owned())
    } else {
        Some(decode_body(headers, body, url).0)
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct SitemapUrlEntry {
    loc: String,
    lastmod: Option<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ParsedSitemap {
    child_sitemaps: Vec<String>,
    urls: Vec<SitemapUrlEntry>,
}

#[inline]
fn find_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> Option<usize> {
    if needle_lower.is_empty() || needle_lower.len() > haystack.len() {
        return None;
    }
    let first_lo = needle_lower[0];
    let first_hi = first_lo.to_ascii_uppercase();
    let limit = haystack.len() - needle_lower.len();
    let mut i = 0usize;
    while i <= limit {
        let b = haystack[i];
        if (b == first_lo || b == first_hi)
            && haystack[i..i + needle_lower.len()].eq_ignore_ascii_case(needle_lower)
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[inline]
fn find_byte(haystack: &[u8], needle: u8, from: usize) -> Option<usize> {
    haystack[from..]
        .iter()
        .position(|&b| b == needle)
        .map(|rel| from + rel)
}

#[inline]
fn xml_tag_name_and_local(header_trimmed: &[u8]) -> (&[u8], &[u8]) {
    let name_end = header_trimmed
        .iter()
        .position(|&b| b.is_ascii_whitespace() || b == b'/')
        .unwrap_or(header_trimmed.len());
    let raw_name = &header_trimmed[..name_end];
    let local = match raw_name.iter().rposition(|&b| b == b':') {
        Some(colon) => &raw_name[colon + 1..],
        None => raw_name,
    };
    (raw_name, local)
}

/// Find the closing tag `</raw_name...>` (ASCII case-insensitive) starting at `from`.
/// Returns `(close_tag_start, after_close_gt)`.
#[inline]
fn find_closing_tag(bytes: &[u8], raw_name: &[u8], from: usize) -> Option<(usize, usize)> {
    let nlen = raw_name.len();
    let mut pos = from;
    while let Some(lt) = find_byte(bytes, b'<', pos) {
        let after_lt = lt + 1;
        if after_lt + 1 + nlen <= bytes.len()
            && bytes[after_lt] == b'/'
            && bytes[after_lt + 1..after_lt + 1 + nlen].eq_ignore_ascii_case(raw_name)
        {
            let after_name = after_lt + 1 + nlen;
            if after_name < bytes.len()
                && (bytes[after_name] == b'>' || bytes[after_name].is_ascii_whitespace())
            {
                let gt = find_byte(bytes, b'>', after_name)?;
                return Some((lt, gt + 1));
            }
        }
        pos = after_lt;
    }
    None
}

/// Single-pass scanner over a `<url>...</url>` block extracting `<loc>` and `<lastmod>`.
#[inline]
fn parse_url_block(block: &str) -> (Option<String>, Option<String>) {
    let bytes = block.as_bytes();
    let mut loc: Option<String> = None;
    let mut lastmod: Option<String> = None;
    let mut cursor = 0usize;

    while let Some(open_start) = find_byte(bytes, b'<', cursor) {
        let Some(open_end) = find_byte(bytes, b'>', open_start + 1) else {
            break;
        };
        let header = bytes[open_start + 1..open_end].trim_ascii();
        if header.is_empty() || matches!(header[0], b'/' | b'!' | b'?') || header.ends_with(b"/") {
            cursor = open_end + 1;
            continue;
        }
        let (raw_name, local) = xml_tag_name_and_local(header);
        if loc.is_none() && local.eq_ignore_ascii_case(b"loc") {
            if let Some((close_start, next_cursor)) =
                find_closing_tag(bytes, raw_name, open_end + 1)
            {
                let text = clean_xml_text(&block[open_end + 1..close_start]);
                if !text.is_empty() {
                    loc = Some(text);
                }
                cursor = next_cursor;
                if loc.is_some() && lastmod.is_some() {
                    break;
                }
                continue;
            }
        } else if lastmod.is_none() && local.eq_ignore_ascii_case(b"lastmod") {
            if let Some((close_start, next_cursor)) =
                find_closing_tag(bytes, raw_name, open_end + 1)
            {
                let text = clean_xml_text(&block[open_end + 1..close_start]);
                if !text.is_empty() {
                    lastmod = Some(text);
                }
                cursor = next_cursor;
                if loc.is_some() && lastmod.is_some() {
                    break;
                }
                continue;
            }
        }
        cursor = open_end + 1;
    }
    (loc, lastmod)
}

fn parse_sitemap_xml(xml: &str) -> ParsedSitemap {
    let mut parsed = ParsedSitemap::default();
    let bytes = xml.as_bytes();

    let has_sitemapindex = find_ascii_ci(bytes, b"<sitemapindex").is_some()
        || find_ascii_ci(bytes, b":sitemapindex").is_some();
    let has_urlset =
        find_ascii_ci(bytes, b"<urlset").is_some() || find_ascii_ci(bytes, b":urlset").is_some();

    if has_urlset {
        parsed.urls.reserve(xml.len() / 110);
    }

    if has_sitemapindex || has_urlset {
        let mut cursor = 0usize;
        while let Some(open_start) = find_byte(bytes, b'<', cursor) {
            let Some(open_end) = find_byte(bytes, b'>', open_start + 1) else {
                break;
            };
            let header = bytes[open_start + 1..open_end].trim_ascii();
            if header.is_empty()
                || matches!(header[0], b'/' | b'!' | b'?')
                || header.ends_with(b"/")
            {
                cursor = open_end + 1;
                continue;
            }
            let (raw_name, local) = xml_tag_name_and_local(header);
            if has_urlset && local.eq_ignore_ascii_case(b"url") {
                if let Some((close_start, next_cursor)) =
                    find_closing_tag(bytes, raw_name, open_end + 1)
                {
                    let (loc, lastmod) = parse_url_block(&xml[open_end + 1..close_start]);
                    if let Some(loc) = loc {
                        parsed.urls.push(SitemapUrlEntry { loc, lastmod });
                    }
                    cursor = next_cursor;
                    continue;
                }
            } else if has_sitemapindex && local.eq_ignore_ascii_case(b"sitemap") {
                if let Some((close_start, next_cursor)) =
                    find_closing_tag(bytes, raw_name, open_end + 1)
                {
                    let (loc, _) = parse_url_block(&xml[open_end + 1..close_start]);
                    if let Some(loc) = loc {
                        parsed.child_sitemaps.push(loc);
                    }
                    cursor = next_cursor;
                    continue;
                }
            }
            cursor = open_end + 1;
        }
    }

    // Fallback: plain list of <loc> tags if neither wrapper element was matched.
    if parsed.child_sitemaps.is_empty() && parsed.urls.is_empty() {
        for loc in extract_all_xml_tag_texts(xml, "loc") {
            if !loc.is_empty() {
                parsed.urls.push(SitemapUrlEntry { loc, lastmod: None });
            }
        }
    }

    parsed
}

/// Discover `llms.txt` v2 `<link rel="alternate" type="text/markdown">` URLs from HTML.
#[allow(dead_code)]
fn discover_markdown_alternate_links_from_html(base_url: &str, html: &str) -> Vec<RawCandidate> {
    let Ok(dom) = parse_html(html, &Html5Options::default()) else {
        return Vec::new();
    };
    discover_markdown_alternate_links_from_dom(base_url, &dom)
}

fn discover_markdown_alternate_links_from_dom(base_url: &str, dom: &Dom) -> Vec<RawCandidate> {
    let Ok(base) = Url::parse(base_url) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    walk_elements(dom, dom.root, &mut |node_id| {
        let node = dom.node(node_id);
        if node.tag != "link" {
            return;
        }
        let Some(rel) = dom.attr(node_id, "rel") else {
            return;
        };
        let is_alternate = rel
            .split_ascii_whitespace()
            .any(|tok| tok.eq_ignore_ascii_case("alternate"));
        if !is_alternate {
            return;
        }
        let Some(mime) = dom.attr(node_id, "type") else {
            return;
        };
        let mime_base = mime.split(';').next().unwrap_or("").trim();
        let is_markdown = mime_base.eq_ignore_ascii_case("text/markdown")
            || mime_base.eq_ignore_ascii_case("text/x-markdown");
        if !is_markdown {
            return;
        }
        if let Some(href) = dom.attr(node_id, "href") {
            if let Ok(resolved) = base.join(href.trim()) {
                if matches!(resolved.scheme(), "http" | "https") {
                    let s = resolved.to_string();
                    if seen.insert(s.clone()) {
                        let title = dom
                            .attr(node_id, "title")
                            .map(collapse_whitespace)
                            .filter(|t| !t.is_empty());
                        out.push(RawCandidate {
                            url: s,
                            source: MapSource::MarkdownAlternate,
                            title,
                            description: None,
                            lastmod: None,
                        });
                    }
                }
            }
        }
    });
    out
}

/// Discover RSS/Atom feed URLs from HTML `<link rel="alternate" type="...">` tags.
#[allow(dead_code)]
fn discover_feed_links_from_html(base_url: &str, html: &str) -> Vec<String> {
    let Ok(dom) = parse_html(html, &Html5Options::default()) else {
        return Vec::new();
    };
    discover_feed_links_from_dom(base_url, &dom)
}

fn discover_feed_links_from_dom(base_url: &str, dom: &Dom) -> Vec<String> {
    let Ok(base) = Url::parse(base_url) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    walk_elements(dom, dom.root, &mut |node_id| {
        let node = dom.node(node_id);
        if node.tag != "link" {
            return;
        }
        let Some(rel) = dom.attr(node_id, "rel") else {
            return;
        };
        let is_alternate = rel
            .split_ascii_whitespace()
            .any(|tok| tok.eq_ignore_ascii_case("alternate"));
        if !is_alternate {
            return;
        }
        let Some(mime) = dom.attr(node_id, "type") else {
            return;
        };
        let mime_base = mime.split(';').next().unwrap_or("").trim();
        let is_feed = mime_base.eq_ignore_ascii_case("application/rss+xml")
            || mime_base.eq_ignore_ascii_case("application/atom+xml")
            || mime_base.eq_ignore_ascii_case("application/feed+json")
            || ((mime_base.eq_ignore_ascii_case("application/xml")
                || mime_base.eq_ignore_ascii_case("text/xml"))
                && dom.attr(node_id, "href").is_some_and(|h| {
                    let hb = h.as_bytes();
                    find_ascii_ci(hb, b"rss").is_some()
                        || find_ascii_ci(hb, b"atom").is_some()
                        || find_ascii_ci(hb, b"feed").is_some()
                }));
        if !is_feed {
            return;
        }
        if let Some(href) = dom.attr(node_id, "href") {
            if let Ok(resolved) = base.join(href.trim()) {
                if matches!(resolved.scheme(), "http" | "https") {
                    let s = resolved.to_string();
                    if seen.insert(s.clone()) {
                        out.push(s);
                    }
                }
            }
        }
    });
    out
}

async fn collect_feeds(client: &HttpClient, feed_urls: Vec<String>) -> Vec<RawCandidate> {
    if feed_urls.is_empty() {
        return Vec::new();
    }
    let mut join_set = JoinSet::new();
    for url in feed_urls.into_iter().take(6) {
        let http = client.clone();
        join_set.spawn(async move {
            let resp = http.request(HttpRequest::get(url.clone())).await.ok();
            (url, resp)
        });
    }
    let mut out = Vec::new();
    while let Some(joined) = join_set.join_next().await {
        let Ok((_url, Some(resp))) = joined else {
            continue;
        };
        if !(200..300).contains(&resp.status) || resp.body.is_empty() {
            continue;
        }
        let text = decode_body(&resp.headers, &resp.body, &resp.final_url).0;
        out.extend(parse_feed_xml(&resp.final_url, &text));
    }
    out
}

fn parse_feed_xml(base_url: &str, xml: &str) -> Vec<RawCandidate> {
    let Ok(base) = Url::parse(base_url) else {
        return Vec::new();
    };
    let bytes = xml.as_bytes();
    if find_ascii_ci(bytes, b"<rss").is_none()
        && find_ascii_ci(bytes, b"<feed").is_none()
        && find_ascii_ci(bytes, b"<rdf:rdf").is_none()
    {
        return Vec::new();
    }

    let mut out = Vec::new();
    // RSS 2.0 / RDF <item>
    for block in extract_xml_blocks(xml, "item") {
        let Some(raw_link) = extract_xml_tag_text(block, "link") else {
            continue;
        };
        if let Ok(resolved) = base.join(raw_link.trim()) {
            let title = extract_xml_tag_text(block, "title")
                .map(|s| strip_html_tags(&s))
                .filter(|s| !s.is_empty());
            let description = extract_xml_tag_text(block, "description")
                .map(|s| strip_html_tags(&s))
                .filter(|s| !s.is_empty());
            out.push(RawCandidate {
                url: resolved.to_string(),
                source: MapSource::Feed,
                title,
                description,
                lastmod: extract_xml_tag_text(block, "pubdate").filter(|s| !s.is_empty()),
            });
        }
    }

    // Atom <entry>
    for block in extract_xml_blocks(xml, "entry") {
        let link = extract_atom_entry_link(block)
            .or_else(|| extract_xml_tag_text(block, "link"))
            .filter(|s| !s.is_empty());
        let Some(raw_link) = link else {
            continue;
        };
        if let Ok(resolved) = base.join(raw_link.trim()) {
            let title = extract_xml_tag_text(block, "title")
                .map(|s| strip_html_tags(&s))
                .filter(|s| !s.is_empty());
            let description = extract_xml_tag_text(block, "summary")
                .or_else(|| extract_xml_tag_text(block, "content"))
                .map(|s| strip_html_tags(&s))
                .filter(|s| !s.is_empty());
            let lastmod = extract_xml_tag_text(block, "updated")
                .or_else(|| extract_xml_tag_text(block, "published"))
                .filter(|s| !s.is_empty());
            out.push(RawCandidate {
                url: resolved.to_string(),
                source: MapSource::Feed,
                title,
                description,
                lastmod,
            });
        }
    }

    out
}

fn extract_atom_entry_link(block: &str) -> Option<String> {
    let mut fallback: Option<String> = None;
    let mut cursor = 0usize;
    let bytes = block.as_bytes();
    while cursor < bytes.len() {
        let Some(rel_pos) = block[cursor..].find('<') else {
            break;
        };
        let start = cursor + rel_pos;
        let Some(end_rel) = block[start..].find('>') else {
            break;
        };
        let tag = &block[start..=start + end_rel];
        cursor = start + end_rel + 1;

        let inner = tag.trim_start_matches('<').trim_end_matches('>').trim();
        if inner.starts_with('/') || inner.starts_with('!') || inner.starts_with('?') {
            continue;
        }
        let name = inner
            .split(|c: char| c.is_ascii_whitespace() || c == '/')
            .next()
            .unwrap_or("");
        let local_name = name.rsplit(':').next().unwrap_or(name);
        if !local_name.eq_ignore_ascii_case("link") {
            continue;
        }
        let Some(href) = extract_xml_attr(inner, "href") else {
            continue;
        };
        let rel = extract_xml_attr(inner, "rel");
        if rel.is_none() || rel.is_some_and(|r| r.eq_ignore_ascii_case("alternate")) {
            return Some(decode_xml_entities(href).into_owned());
        }
        if fallback.is_none() {
            fallback = Some(decode_xml_entities(href).into_owned());
        }
    }
    fallback
}

fn extract_xml_attr<'a>(tag_inner: &'a str, attr_name: &str) -> Option<&'a str> {
    let bytes = tag_inner.as_bytes();
    let name_bytes = attr_name.as_bytes();
    let nlen = name_bytes.len();
    if nlen == 0 || bytes.len() <= nlen {
        return None;
    }
    let mut search_from = 0usize;
    while search_from + nlen < bytes.len() {
        let Some(rel) = find_ascii_ci(&bytes[search_from..], name_bytes) else {
            break;
        };
        let abs = search_from + rel;
        let boundary_ok =
            abs == 0 || bytes[abs - 1].is_ascii_whitespace() || bytes[abs - 1] == b':';
        let eq_pos = abs + nlen;
        if !boundary_ok || eq_pos >= bytes.len() || bytes[eq_pos] != b'=' {
            search_from = abs + 1;
            continue;
        }
        let after_eq = tag_inner[eq_pos + 1..].trim_start();
        let quote = after_eq.chars().next()?;
        if quote == '"' || quote == '\'' {
            let rest = &after_eq[quote.len_utf8()..];
            if let Some(end) = rest.find(quote) {
                return Some(&rest[..end]);
            }
        }
        search_from = eq_pos + 1;
    }
    None
}

/// Extract internal links from the target page using `rustscrapling_spider::links::LinkExtractor`
/// and enrich each link with anchor text / title attribute from the parsed DOM.
fn extract_page_links(
    base_url: &str,
    html: &str,
    target_host: &str,
    include_subdomains: bool,
) -> Vec<RawCandidate> {
    extract_page_links_with_dom(base_url, html, None, target_host, include_subdomains)
}

fn extract_page_links_with_dom(
    base_url: &str,
    html: &str,
    dom: Option<&Dom>,
    target_host: &str,
    include_subdomains: bool,
) -> Vec<RawCandidate> {
    let config = LinkExtractorConfig {
        allow_domains: vec![target_host.to_owned()],
        ..LinkExtractorConfig::upstream_defaults()
    };
    let Ok(extractor) = LinkExtractor::new(config) else {
        return Vec::new();
    };
    let Ok(urls) = extractor.extract(base_url, html) else {
        return Vec::new();
    };

    let anchor_map = match dom {
        Some(parsed) => collect_anchor_titles_from_dom(base_url, parsed),
        None => match parse_html(html, &Html5Options::default()) {
            Ok(parsed) => collect_anchor_titles_from_dom(base_url, &parsed),
            Err(_) => HashMap::new(),
        },
    };
    let mut out = Vec::with_capacity(urls.len());
    for u in urls {
        let allowed = Url::parse(&u)
            .ok()
            .and_then(|parsed| {
                parsed
                    .host_str()
                    .map(|h| host_allowed(h, target_host, include_subdomains))
            })
            .unwrap_or(false);
        if !allowed {
            continue;
        }
        let title = anchor_map.get(&u).cloned();
        out.push(RawCandidate {
            url: u,
            source: MapSource::PageLinks,
            title,
            description: None,
            lastmod: None,
        });
    }
    out
}

fn collect_anchor_titles_from_dom(base_url: &str, dom: &Dom) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(base) = Url::parse(base_url) else {
        return map;
    };
    walk_elements(dom, dom.root, &mut |node_id| {
        let node = dom.node(node_id);
        if node.tag != "a" && node.tag != "area" {
            return;
        }
        let Some(href) = dom.attr(node_id, "href") else {
            return;
        };
        let Ok(joined) = base.join(href.trim()) else {
            return;
        };
        let Some(canon) = canonical_url(joined.as_str(), false) else {
            return;
        };
        if map.contains_key(&canon) {
            return;
        }
        let text = collapse_whitespace(&collect_text(dom, node_id));
        let label = if !text.is_empty() {
            text
        } else {
            dom.attr(node_id, "aria-label")
                .or_else(|| dom.attr(node_id, "title"))
                .map(collapse_whitespace)
                .unwrap_or_default()
        };
        if !label.is_empty() {
            map.insert(canon, label);
        }
    });
    map
}

fn walk_elements(dom: &Dom, id: NodeId, visit: &mut impl FnMut(NodeId)) {
    let node = dom.node(id);
    if node.is_element() {
        visit(id);
    }
    for &child in dom.children(id) {
        let child_node = dom.node(child);
        if child_node.is_element() || child_node.kind == NodeKind::Document {
            walk_elements(dom, child, visit);
        }
    }
}

fn collect_text(dom: &Dom, id: NodeId) -> String {
    let mut buf = String::new();
    collect_text_into(dom, id, &mut buf);
    buf
}

fn collect_text_into(dom: &Dom, id: NodeId, buf: &mut String) {
    let node = dom.node(id);
    if node.kind == NodeKind::Text {
        if !buf.is_empty() && !buf.ends_with(' ') {
            buf.push(' ');
        }
        buf.push_str(&node.data);
        return;
    }
    for &child in dom.children(id) {
        collect_text_into(dom, child, buf);
    }
}

fn collapse_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_space = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

/// Extract inner XML slices for every `<[ns:]tag ...>...</[ns:]tag>` element (zero-alloc scan).
fn extract_xml_blocks<'a>(xml: &'a str, local_tag: &str) -> Vec<&'a str> {
    let mut blocks = Vec::new();
    let bytes = xml.as_bytes();
    let target = local_tag.as_bytes();
    let mut cursor = 0usize;

    while let Some(open_start) = find_byte(bytes, b'<', cursor) {
        let Some(open_end) = find_byte(bytes, b'>', open_start + 1) else {
            break;
        };
        let header = bytes[open_start + 1..open_end].trim_ascii();
        if header.is_empty() || matches!(header[0], b'/' | b'!' | b'?') || header.ends_with(b"/") {
            cursor = open_end + 1;
            continue;
        }
        let (raw_name, local) = xml_tag_name_and_local(header);
        if !local.eq_ignore_ascii_case(target) {
            cursor = open_end + 1;
            continue;
        }
        if let Some((close_start, next_cursor)) = find_closing_tag(bytes, raw_name, open_end + 1) {
            blocks.push(&xml[open_end + 1..close_start]);
            cursor = next_cursor;
        } else {
            cursor = open_end + 1;
        }
    }

    blocks
}

fn extract_xml_tag_text(xml: &str, local_tag: &str) -> Option<String> {
    let bytes = xml.as_bytes();
    let target = local_tag.as_bytes();
    let mut cursor = 0usize;
    while let Some(open_start) = find_byte(bytes, b'<', cursor) {
        let Some(open_end) = find_byte(bytes, b'>', open_start + 1) else {
            break;
        };
        let header = bytes[open_start + 1..open_end].trim_ascii();
        if header.is_empty() || matches!(header[0], b'/' | b'!' | b'?') || header.ends_with(b"/") {
            cursor = open_end + 1;
            continue;
        }
        let (raw_name, local) = xml_tag_name_and_local(header);
        if local.eq_ignore_ascii_case(target) {
            if let Some((close_start, _)) = find_closing_tag(bytes, raw_name, open_end + 1) {
                return Some(clean_xml_text(&xml[open_end + 1..close_start]));
            }
        }
        cursor = open_end + 1;
    }
    None
}

fn extract_all_xml_tag_texts(xml: &str, local_tag: &str) -> Vec<String> {
    extract_xml_blocks(xml, local_tag)
        .into_iter()
        .map(clean_xml_text)
        .collect()
}

#[inline]
fn clean_xml_text(raw: &str) -> String {
    let trimmed = raw.trim();
    let unwrapped = if let Some(after_start) = trimmed.strip_prefix("<![CDATA[") {
        after_start
            .strip_suffix("]]>")
            .unwrap_or(after_start)
            .trim()
    } else {
        trimmed
    };
    match decode_xml_entities(unwrapped) {
        Cow::Borrowed(s) => s.to_owned(),
        Cow::Owned(s) => {
            let trimmed_owned = s.trim();
            if trimmed_owned.len() == s.len() {
                s
            } else {
                trimmed_owned.to_owned()
            }
        }
    }
}

/// Zero-alloc fast-path XML entity decoder: returns `Cow::Borrowed` when no `&` is present,
/// and decodes all standard entities in a single pass otherwise.
#[inline]
fn decode_xml_entities(s: &str) -> Cow<'_, str> {
    let bytes = s.as_bytes();
    let Some(first_amp) = bytes.iter().position(|&b| b == b'&') else {
        return Cow::Borrowed(s);
    };
    let mut out = String::with_capacity(s.len());
    out.push_str(&s[..first_amp]);
    let mut i = first_amp;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            let rest = &bytes[i..];
            if rest.starts_with(b"&amp;") {
                out.push('&');
                i += 5;
                continue;
            } else if rest.starts_with(b"&lt;") {
                out.push('<');
                i += 4;
                continue;
            } else if rest.starts_with(b"&gt;") {
                out.push('>');
                i += 4;
                continue;
            } else if rest.starts_with(b"&quot;") {
                out.push('"');
                i += 6;
                continue;
            } else if rest.starts_with(b"&apos;") {
                out.push('\'');
                i += 6;
                continue;
            } else if rest.starts_with(b"&#39;") {
                out.push('\'');
                i += 5;
                continue;
            }
            out.push('&');
            i += 1;
        } else {
            let next_amp = bytes[i..]
                .iter()
                .position(|&b| b == b'&')
                .map_or(bytes.len(), |rel| i + rel);
            out.push_str(&s[i..next_amp]);
            i = next_amp;
        }
    }
    Cow::Owned(out)
}

fn strip_html_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    collapse_whitespace(&out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write as _;

    #[test]
    fn parses_llms_txt_markdown_links_descriptions_and_bare_urls() {
        let md = "\
# Example Docs

## Authentication
- [OAuth2 Guide](/docs/oauth2): Configure OAuth2 tokens and scopes
- [API Keys](https://docs.example.com/docs/api-keys) - Create and rotate keys
- https://docs.example.com/docs/security.md

## Getting Started
- [Quickstart](https://docs.example.com/docs/quickstart)
";
        let items = parse_llms_txt("https://docs.example.com/llms.txt", md, MapSource::LlmsTxt);
        assert_eq!(items.len(), 4);
        assert_eq!(items[0].url, "https://docs.example.com/docs/oauth2");
        assert_eq!(items[0].title.as_deref(), Some("OAuth2 Guide"));
        assert_eq!(
            items[0].description.as_deref(),
            Some("Authentication: Configure OAuth2 tokens and scopes")
        );
        assert_eq!(items[1].url, "https://docs.example.com/docs/api-keys");
        assert_eq!(items[1].title.as_deref(), Some("API Keys"));
        assert_eq!(
            items[1].description.as_deref(),
            Some("Authentication: Create and rotate keys")
        );
        assert_eq!(items[2].url, "https://docs.example.com/docs/security.md");
        assert_eq!(items[3].url, "https://docs.example.com/docs/quickstart");
    }

    #[test]
    fn parses_robots_txt_sitemap_directives_case_insensitively() {
        let robots = "\
User-agent: *
Disallow: /admin
Sitemap: https://example.com/sitemap-index.xml # primary
sitemap: /extra-sitemap.xml.gz
Sitemap: https://example.com/sitemap-index.xml
";
        let sitemaps = parse_robots_sitemaps("https://example.com/robots.txt", robots);
        assert_eq!(
            sitemaps,
            vec![
                "https://example.com/sitemap-index.xml".to_owned(),
                "https://example.com/extra-sitemap.xml.gz".to_owned(),
            ]
        );
    }

    #[test]
    fn parses_sitemap_index_urlset_and_gzipped_xml() {
        let index_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<sitemapindex xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <sitemap><loc>https://example.com/sitemap-docs.xml.gz</loc></sitemap>
  <sitemap><loc><![CDATA[https://example.com/sitemap-blog.xml]]></loc></sitemap>
</sitemapindex>"#;
        let idx = parse_sitemap_xml(index_xml);
        assert_eq!(
            idx.child_sitemaps,
            vec![
                "https://example.com/sitemap-docs.xml.gz".to_owned(),
                "https://example.com/sitemap-blog.xml".to_owned(),
            ]
        );
        assert!(idx.urls.is_empty());

        let urlset_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <url>
    <loc>https://example.com/docs/auth?a=1&amp;b=2</loc>
    <lastmod>2026-12-01</lastmod>
  </url>
</urlset>"#;
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(urlset_xml.as_bytes()).unwrap();
        let gz_bytes = encoder.finish().unwrap();

        let decoded = decode_sitemap_body(
            "https://example.com/sitemap-docs.xml.gz",
            &[("content-type".into(), "application/gzip".into())],
            &gz_bytes,
        )
        .expect("gzip decode");
        let parsed = parse_sitemap_xml(&decoded);
        assert_eq!(parsed.urls.len(), 1);
        assert_eq!(parsed.urls[0].loc, "https://example.com/docs/auth?a=1&b=2");
        assert_eq!(parsed.urls[0].lastmod.as_deref(), Some("2026-12-01"));
    }

    #[test]
    fn parses_rss_and_atom_feeds() {
        let rss = r#"<?xml version="1.0"?>
<rss version="2.0"><channel>
  <item>
    <title>Release 2.0</title>
    <link>https://example.com/blog/release-2</link>
    <description><![CDATA[<p>Fast site mapping</p>]]></description>
  </item>
</channel></rss>"#;
        let rss_items = parse_feed_xml("https://example.com/rss.xml", rss);
        assert_eq!(rss_items.len(), 1);
        assert_eq!(rss_items[0].url, "https://example.com/blog/release-2");
        assert_eq!(rss_items[0].title.as_deref(), Some("Release 2.0"));
        assert_eq!(
            rss_items[0].description.as_deref(),
            Some("Fast site mapping")
        );

        let atom = r#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <entry>
    <title>Auth Migration</title>
    <link rel="self" href="https://example.com/atom.xml"/>
    <link rel="alternate" href="/blog/auth-migration"/>
    <summary>OAuth2 migration notes</summary>
    <updated>2026-12-10T00:00:00Z</updated>
  </entry>
</feed>"#;
        let atom_items = parse_feed_xml("https://example.com/atom.xml", atom);
        assert_eq!(atom_items.len(), 1);
        assert_eq!(atom_items[0].url, "https://example.com/blog/auth-migration");
        assert_eq!(atom_items[0].title.as_deref(), Some("Auth Migration"));
        assert_eq!(
            atom_items[0].description.as_deref(),
            Some("OAuth2 migration notes")
        );
    }

    #[test]
    fn deduplicates_by_priority_enriches_metadata_and_ranks_by_query() {
        let candidates = vec![
            RawCandidate {
                url: "https://example.com/docs/intro".into(),
                source: MapSource::LlmsTxt,
                title: Some("Introduction".into()),
                description: Some("Overview of the platform".into()),
                lastmod: None,
            },
            RawCandidate {
                url: "https://example.com/docs/auth".into(),
                source: MapSource::Sitemap,
                title: None,
                description: None,
                lastmod: Some("2026-12-01".into()),
            },
            RawCandidate {
                url: "https://example.com/docs/auth#section".into(),
                source: MapSource::PageLinks,
                title: Some("Authentication & OAuth2".into()),
                description: None,
                lastmod: None,
            },
            RawCandidate {
                url: "https://sub.example.com/docs/sub".into(),
                source: MapSource::Sitemap,
                title: Some("Subdomain page".into()),
                description: None,
                lastmod: None,
            },
        ];

        let (merged, counts) = merge_and_deduplicate(candidates, "example.com", false, false);
        assert_eq!(merged.len(), 2);
        assert_eq!(counts.llms_txt, 1);
        assert_eq!(counts.sitemap, 1);
        assert_eq!(counts.page_links, 0);
        // Sitemap entry kept its higher-priority source and absorbed PageLinks title.
        assert_eq!(merged[1].source, MapSource::Sitemap);
        assert_eq!(merged[1].title.as_deref(), Some("Authentication & OAuth2"));
        assert_eq!(merged[1].lastmod.as_deref(), Some("2026-12-01"));

        let ranked = rank_and_filter_entries(merged, "oauth2 authentication");
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].url, "https://example.com/docs/auth");
        assert!(ranked[0].score.unwrap_or(0.0) > 0.0);
    }

    #[test]
    fn llms_v2_discovers_subdir_paths_and_deduplicates() {
        let root = Url::parse("https://example.com/").unwrap();
        let root_cands = llms_v2_subdir_candidates(&root, Some("https://example.com/llms.txt"));
        assert_eq!(root_cands, vec!["https://example.com/docs/llms.txt"]);

        let nested = Url::parse("https://example.com/api/v2/auth").unwrap();
        let nested_cands = llms_v2_subdir_candidates(&nested, Some("https://example.com/llms.txt"));
        assert_eq!(
            nested_cands,
            vec![
                "https://example.com/api/v2/llms.txt",
                "https://example.com/api/llms.txt",
                "https://example.com/docs/llms.txt",
            ]
        );

        let docs_page = Url::parse("https://example.com/docs/quickstart").unwrap();
        let docs_cands =
            llms_v2_subdir_candidates(&docs_page, Some("https://example.com/llms.txt"));
        assert_eq!(docs_cands, vec!["https://example.com/docs/llms.txt"]);
    }

    #[test]
    fn llms_v2_discovers_markdown_alternate_links_in_html() {
        let html = r#"<!doctype html>
<html>
<head>
  <link rel="alternate" type="application/rss+xml" href="/rss.xml" title="RSS">
  <link rel="alternate" type="text/markdown" href="/docs/guide.md" title="Guide Markdown">
  <link rel="alternate" type="text/markdown; charset=utf-8" href="https://example.com/docs/api.md">
  <link rel="alternate" type="text/x-markdown" href="/docs/guide.md">
</head>
<body><p>Hello</p></body>
</html>"#;
        let items = discover_markdown_alternate_links_from_html("https://example.com/docs/", html);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].url, "https://example.com/docs/guide.md");
        assert_eq!(items[0].source, MapSource::MarkdownAlternate);
        assert_eq!(items[0].title.as_deref(), Some("Guide Markdown"));
        assert_eq!(items[1].url, "https://example.com/docs/api.md");
        assert_eq!(items[1].source, MapSource::MarkdownAlternate);
        assert_eq!(items[1].title, None);
    }

    #[test]
    fn llms_full_byte_cap_guards_giant_files_by_header_or_body() {
        // 25 MB and 56 MB giant llms-full.txt blocked by Content-Length header
        let hdr_25mb = vec![("Content-Length".to_owned(), (25 * 1024 * 1024).to_string())];
        assert!(llms_full_exceeds_byte_cap(
            &hdr_25mb,
            0,
            DEFAULT_MAX_LLMS_FULL_BYTES
        ));
        let hdr_56mb = vec![("content-length".to_owned(), (56 * 1024 * 1024).to_string())];
        assert!(llms_full_exceeds_byte_cap(
            &hdr_56mb,
            0,
            DEFAULT_MAX_LLMS_FULL_BYTES
        ));

        // Oversized chunked body without Content-Length blocked by body_len
        assert!(llms_full_exceeds_byte_cap(
            &[],
            DEFAULT_MAX_LLMS_FULL_BYTES + 1,
            DEFAULT_MAX_LLMS_FULL_BYTES
        ));

        // Normal 512 KiB llms-full.txt allowed
        let hdr_ok = vec![("Content-Length".to_owned(), (512 * 1024).to_string())];
        assert!(!llms_full_exceeds_byte_cap(
            &hdr_ok,
            512 * 1024,
            DEFAULT_MAX_LLMS_FULL_BYTES
        ));
    }

    #[test]
    #[ignore]
    fn map_crawler_bench_a_sitemap_50k() {
        let mut xml = String::with_capacity(6 * 1024 * 1024);
        xml.push_str(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n",
        );
        for i in 0..50_000usize {
            let url = match i % 20 {
                0 => format!(
                    "https://docs.example.com/guide/oauth2/authentication-flow-{i}?tab=api&amp;v=2"
                ),
                1 => format!("<![CDATA[https://docs.example.com/reference/streaming-api-{i}]]>"),
                2 => format!("https://docs.example.com/assets/diagram-{i}.png"),
                3 => format!("https://other.example.org/external/page-{i}"),
                4 => format!(
                    "https://docs.example.com/guide/section-{}/page-{}#top",
                    i / 100,
                    i % 50
                ),
                _ => format!(
                    "https://docs.example.com/docs/section-{}/article-{i}",
                    i % 200
                ),
            };
            xml.push_str("  <url><loc>");
            xml.push_str(&url);
            xml.push_str("</loc><lastmod>2026-12-01</lastmod></url>\n");
        }
        xml.push_str("</urlset>\n");

        let t0 = Instant::now();
        let parsed = parse_sitemap_xml(&xml);
        let t_parse = t0.elapsed();

        let candidates: Vec<RawCandidate> = parsed
            .urls
            .into_iter()
            .map(|entry| RawCandidate {
                url: entry.loc,
                source: MapSource::Sitemap,
                title: None,
                description: None,
                lastmod: entry.lastmod,
            })
            .collect();

        let t1 = Instant::now();
        let (merged, counts) = merge_and_deduplicate(candidates, "docs.example.com", false, false);
        let t_dedup = t1.elapsed();

        let t2 = Instant::now();
        let ranked = rank_and_filter_entries(merged, "oauth2 authentication streaming");
        let t_rank = t2.elapsed();

        let total = t_parse + t_dedup + t_rank;
        println!(
            "[BENCH-A sitemap 50k] xml_bytes={} sitemap_kept={} ranked={} | parse={:.2}ms dedup={:.2}ms rank={:.2}ms TOTAL={:.2}ms",
            xml.len(),
            counts.sitemap,
            ranked.len(),
            t_parse.as_secs_f64() * 1000.0,
            t_dedup.as_secs_f64() * 1000.0,
            t_rank.as_secs_f64() * 1000.0,
            total.as_secs_f64() * 1000.0,
        );
        assert_eq!(counts.sitemap, 45_000);
        assert_eq!(ranked.len(), 5_000);
    }

    #[test]
    #[ignore]
    fn map_crawler_bench_b1_robots_sitemaps() {
        let mut robots = String::with_capacity(256 * 1024);
        for i in 0..10_000usize {
            match i % 10 {
                0 => robots.push_str(&format!("User-agent: bot-{i}\n")),
                1 => robots.push_str(&format!("Disallow: /private/section-{i}/\n")),
                2 => robots.push_str(&format!("Allow: /public/section-{i}/\n")),
                3 => robots.push_str(&format!(
                    "Sitemap: https://docs.example.com/sitemaps/sitemap-{}.xml.gz # shard\n",
                    i % 500
                )),
                _ => robots.push_str(&format!("Disallow: /tmp/cache-{i}\n")),
            }
        }

        let t0 = Instant::now();
        let mut total_found = 0usize;
        for _ in 0..20 {
            let sitemaps = parse_robots_sitemaps("https://docs.example.com/robots.txt", &robots);
            total_found += sitemaps.len();
        }
        let elapsed = t0.elapsed();
        println!(
            "[BENCH-B1 robots sitemaps x20 over 10k lines] total_found={} | elapsed={:.2}ms",
            total_found,
            elapsed.as_secs_f64() * 1000.0,
        );
        assert_eq!(total_found, 20 * 50);
    }
}
