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

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read as _;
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
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum MapSource {
    LlmsTxt,
    LlmsFullTxt,
    Sitemap,
    Feed,
    PageLinks,
}

impl MapSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LlmsTxt => "llms_txt",
            Self::LlmsFullTxt => "llms_full_txt",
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
    sitemap: usize,
    feed: usize,
    page_links: usize,
}

impl SourceCounts {
    fn bump(&mut self, source: MapSource) {
        match source {
            MapSource::LlmsTxt => self.llms_txt += 1,
            MapSource::LlmsFullTxt => self.llms_full_txt += 1,
            MapSource::Sitemap => self.sitemap += 1,
            MapSource::Feed => self.feed += 1,
            MapSource::PageLinks => self.page_links += 1,
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "llms_txt": self.llms_txt,
            "llms_full_txt": self.llms_full_txt,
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
    let robots_url = origin.join("/robots.txt").ok().map(|u| u.to_string());

    // Phase 1: probe llms.txt, llms-full.txt, robots.txt, and target page concurrently.
    let (llms_resp, llms_full_resp, robots_resp, page_resp) = tokio::join!(
        fetch_optional(&client, llms_url.as_deref(), true),
        fetch_optional(&client, llms_full_url.as_deref(), true),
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

    // 1. Parse /llms.txt and /llms-full.txt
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

    // Parse target page HTML once for both alternate feeds and internal links.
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
    let mut page_link_entries = Vec::new();
    if let Some((base, html)) = page_html.as_ref() {
        feed_seeds = discover_feed_links_from_html(base, html);
        page_link_entries =
            extract_page_links(base, html, &effective_host, args.include_subdomains);
    }
    if feed_seeds.is_empty() {
        for path in DEFAULT_FALLBACK_FEEDS {
            if let Ok(u) = origin.join(path) {
                feed_seeds.push(u.to_string());
            }
        }
    }

    // Phase 2: fetch sitemaps (recursive + .xml.gz) and RSS/Atom feeds concurrently.
    let (sitemap_entries, feed_entries) = tokio::join!(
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
            + llms_full_entries.len()
            + sitemap_entries.len()
            + feed_entries.len()
            + page_link_entries.len(),
    );
    ordered_candidates.extend(llms_entries);
    ordered_candidates.extend(llms_full_entries);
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

fn host_allowed(candidate_host: &str, target_host: &str, include_subdomains: bool) -> bool {
    let cand = candidate_host.to_ascii_lowercase();
    let target = target_host.to_ascii_lowercase();
    if cand == target {
        return true;
    }
    if include_subdomains {
        return cand.ends_with(&format!(".{target}"));
    }
    // Allow matching with/without leading `www.`? Keep strict host matching so
    // subdomains are excluded unless `--include-subdomains` is explicitly set.
    false
}

fn has_ignored_extension(url: &Url) -> bool {
    let last = url.path().rsplit('/').next().unwrap_or_default();
    if !last.contains('.') {
        return false;
    }
    let lower = last.to_ascii_lowercase();
    let parts: Vec<&str> = lower.split('.').collect();
    for idx in 1..parts.len() {
        if parts[idx].is_empty() {
            continue;
        }
        let ext = parts[idx..].join(".");
        if IGNORED_EXTENSIONS.contains(&ext.as_str()) {
            return true;
        }
    }
    false
}

fn normalize_candidate_url(
    raw: &str,
    target_host: &str,
    include_subdomains: bool,
    ignore_query: bool,
) -> Option<String> {
    let mut parsed = Url::parse(raw.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?;
    if !host_allowed(host, target_host, include_subdomains) {
        return None;
    }
    if has_ignored_extension(&parsed) {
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
    let mut entries: Vec<MappedUrl> = Vec::new();
    let mut index_by_url: HashMap<String, usize> = HashMap::new();
    let mut counts = SourceCounts::default();

    for cand in candidates {
        let Some(norm_url) =
            normalize_candidate_url(&cand.url, target_host, include_subdomains, ignore_query)
        else {
            continue;
        };
        if let Some(&idx) = index_by_url.get(&norm_url) {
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
        index_by_url.insert(norm_url.clone(), idx);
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
    let docs: Vec<String> = entries.iter().map(build_rank_document).collect();
    let ranked = rank_paragraphs(&docs, query);
    let mut out = Vec::new();
    for item in ranked {
        if item.score <= 0.0 {
            continue;
        }
        let mut entry = entries[item.index].clone();
        entry.score = Some(item.score);
        out.push(entry);
    }
    out
}

fn build_rank_document(entry: &MappedUrl) -> String {
    let mut parts = Vec::new();
    if let Ok(parsed) = Url::parse(&entry.url) {
        let path_tokens: String = parsed
            .path()
            .chars()
            .map(|c| match c {
                '/' | '-' | '_' | '.' => ' ',
                other => other,
            })
            .collect();
        let trimmed = path_tokens.trim();
        if !trimmed.is_empty() {
            parts.push(trimmed.to_owned());
        }
        if let Some(q) = parsed.query() {
            let q_tokens: String = q
                .chars()
                .map(|c| match c {
                    '&' | '=' | '+' | '-' | '_' | '%' => ' ',
                    other => other,
                })
                .collect();
            let q_trimmed = q_tokens.trim();
            if !q_trimmed.is_empty() {
                parts.push(q_trimmed.to_owned());
            }
        }
    }
    if let Some(title) = entry.title.as_deref() {
        if !title.is_empty() {
            parts.push(title.to_owned());
        }
    }
    if let Some(desc) = entry.description.as_deref() {
        if !desc.is_empty() {
            parts.push(desc.to_owned());
        }
    }
    parts.join(" ")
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
    let mut seen = HashSet::new();
    for raw_line in text.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.len() < 8 {
            continue;
        }
        let prefix = &line[..8];
        if !prefix.eq_ignore_ascii_case("sitemap:") {
            continue;
        }
        let value = line[8..].trim();
        if value.is_empty() {
            continue;
        }
        if let Ok(resolved) = base.join(value) {
            if matches!(resolved.scheme(), "http" | "https") {
                let s = resolved.to_string();
                if seen.insert(s.clone()) {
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

fn parse_sitemap_xml(xml: &str) -> ParsedSitemap {
    let mut parsed = ParsedSitemap::default();
    let lower = xml.to_ascii_lowercase();

    if lower.contains("<sitemapindex") || lower.contains(":sitemapindex") {
        for block in extract_xml_blocks(xml, "sitemap") {
            if let Some(loc) = extract_xml_tag_text(block, "loc") {
                if !loc.is_empty() {
                    parsed.child_sitemaps.push(loc);
                }
            }
        }
    }

    if lower.contains("<urlset") || lower.contains(":urlset") {
        for block in extract_xml_blocks(xml, "url") {
            if let Some(loc) = extract_xml_tag_text(block, "loc") {
                if !loc.is_empty() {
                    let lastmod = extract_xml_tag_text(block, "lastmod").filter(|s| !s.is_empty());
                    parsed.urls.push(SitemapUrlEntry { loc, lastmod });
                }
            }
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

/// Discover RSS/Atom feed URLs from HTML `<link rel="alternate" type="...">` tags.
fn discover_feed_links_from_html(base_url: &str, html: &str) -> Vec<String> {
    let Ok(base) = Url::parse(base_url) else {
        return Vec::new();
    };
    let Ok(dom) = parse_html(html, &Html5Options::default()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    walk_elements(&dom, dom.root, &mut |node_id| {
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
        let mime_lower = mime
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let is_feed = matches!(
            mime_lower.as_str(),
            "application/rss+xml" | "application/atom+xml" | "application/feed+json"
        ) || (matches!(mime_lower.as_str(), "application/xml" | "text/xml")
            && dom.attr(node_id, "href").is_some_and(|h| {
                let hl = h.to_ascii_lowercase();
                hl.contains("rss") || hl.contains("atom") || hl.contains("feed")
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
    let lower = xml.to_ascii_lowercase();
    if !(lower.contains("<rss") || lower.contains("<feed") || lower.contains("<rdf:rdf")) {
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
        if rel.as_deref().is_none()
            || rel
                .as_deref()
                .is_some_and(|r| r.eq_ignore_ascii_case("alternate"))
        {
            return Some(decode_xml_entities(&href));
        }
        if fallback.is_none() {
            fallback = Some(decode_xml_entities(&href));
        }
    }
    fallback
}

fn extract_xml_attr(tag_inner: &str, attr_name: &str) -> Option<String> {
    let lower = tag_inner.to_ascii_lowercase();
    let needle = format!("{}=", attr_name.to_ascii_lowercase());
    let mut search_from = 0usize;
    while let Some(pos) = lower[search_from..].find(&needle) {
        let abs = search_from + pos;
        let boundary_ok = abs == 0
            || tag_inner.as_bytes()[abs - 1].is_ascii_whitespace()
            || tag_inner.as_bytes()[abs - 1] == b':';
        if !boundary_ok {
            search_from = abs + needle.len();
            continue;
        }
        let after_eq = tag_inner[abs + needle.len()..].trim_start();
        let quote = after_eq.chars().next()?;
        if quote == '"' || quote == '\'' {
            let rest = &after_eq[quote.len_utf8()..];
            if let Some(end) = rest.find(quote) {
                return Some(rest[..end].to_owned());
            }
        }
        search_from = abs + needle.len();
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

    let anchor_map = collect_anchor_titles(base_url, html);
    urls.into_iter()
        .filter(|u| {
            Url::parse(u)
                .ok()
                .and_then(|parsed| {
                    parsed
                        .host_str()
                        .map(|h| host_allowed(h, target_host, include_subdomains))
                })
                .unwrap_or(false)
        })
        .map(|u| {
            let title = anchor_map.get(&u).cloned();
            RawCandidate {
                url: u,
                source: MapSource::PageLinks,
                title,
                description: None,
                lastmod: None,
            }
        })
        .collect()
}

fn collect_anchor_titles(base_url: &str, html: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(base) = Url::parse(base_url) else {
        return map;
    };
    let Ok(dom) = parse_html(html, &Html5Options::default()) else {
        return map;
    };
    walk_elements(&dom, dom.root, &mut |node_id| {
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
        let text = collapse_whitespace(&collect_text(&dom, node_id));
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
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Extract inner XML slices for every `<[ns:]tag ...>...</[ns:]tag>` element.
fn extract_xml_blocks<'a>(xml: &'a str, local_tag: &str) -> Vec<&'a str> {
    let mut blocks = Vec::new();
    let lower = xml.to_ascii_lowercase();
    let target = local_tag.to_ascii_lowercase();
    let mut cursor = 0usize;

    while let Some(open_rel) = lower[cursor..].find('<') {
        let open_start = cursor + open_rel;
        let Some(open_end_rel) = lower[open_start..].find('>') else {
            break;
        };
        let open_end = open_start + open_end_rel;
        let tag_header = &lower[open_start + 1..open_end];
        let trimmed = tag_header.trim();
        if trimmed.starts_with('/') || trimmed.starts_with('!') || trimmed.starts_with('?') {
            cursor = open_end + 1;
            continue;
        }
        let raw_name = trimmed
            .split(|c: char| c.is_ascii_whitespace() || c == '/')
            .next()
            .unwrap_or("");
        let local = raw_name.rsplit(':').next().unwrap_or(raw_name);
        if local != target || trimmed.ends_with('/') {
            cursor = open_end + 1;
            continue;
        }
        let close_needle = format!("</{raw_name}");
        if let Some(close_rel) = lower[open_end + 1..].find(&close_needle) {
            let close_start = open_end + 1 + close_rel;
            let content = &xml[open_end + 1..close_start];
            blocks.push(content);
            if let Some(close_gt) = lower[close_start..].find('>') {
                cursor = close_start + close_gt + 1;
            } else {
                break;
            }
        } else {
            cursor = open_end + 1;
        }
    }

    blocks
}

fn extract_xml_tag_text(xml: &str, local_tag: &str) -> Option<String> {
    extract_xml_blocks(xml, local_tag)
        .into_iter()
        .next()
        .map(clean_xml_text)
}

fn extract_all_xml_tag_texts(xml: &str, local_tag: &str) -> Vec<String> {
    extract_xml_blocks(xml, local_tag)
        .into_iter()
        .map(clean_xml_text)
        .collect()
}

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
    decode_xml_entities(unwrapped).trim().to_owned()
}

fn decode_xml_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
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
}
