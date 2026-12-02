//! `rustscrapling research` (§4.4): pluggable search provider (native RustXNG / SearXNG
//! HTTP JSON or external CLI plugin) -> concurrent bounded fetch -> URL canonicalization
//! & SHA-256 content deduplication -> optional WARC archive -> mechanically cited
//! Markdown / JSONL output from §4.1 provenance.

use clap::{Args, ValueEnum};
use rustscrapling_extract::{
    extract_with_provenance, sha256_digest, ProvenanceDocument, ProvenanceMeta, WarcRecord,
};
use rustscrapling_fetch::{FetchOptions, FetchTier, Fetcher};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Command as StdCommand;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use url::Url;

#[derive(Copy, Clone, Debug, Default, ValueEnum)]
pub enum ResearchTier {
    Http,
    #[default]
    Auto,
}

#[derive(Args, Debug, Clone)]
pub struct ResearchArgs {
    /// Research question / query passed to the search provider and BM25 ranker.
    pub query: String,
    /// External search provider command (or set RUSTSCRAPLING_SEARCH_PROVIDER_CMD).
    #[arg(long)]
    pub provider_cmd: Option<String>,
    /// RustXNG / SearXNG or generic JSON search endpoint (or set RUSTXNG_ENDPOINT / RUSTSCRAPLING_SEARCH_PROVIDER_URL).
    #[arg(long)]
    pub provider_url: Option<String>,
    /// Optional search categories passed to RustXNG/SearXNG (e.g. "general,it,science").
    #[arg(long)]
    pub categories: Option<String>,
    /// Optional language code passed to RustXNG/SearXNG (e.g. "ja-JP", "en-US").
    #[arg(long)]
    pub language: Option<String>,
    /// Explicit seed URLs (combinable with or used without a search provider).
    #[arg(long = "url")]
    pub urls: Vec<String>,
    /// Maximum number of unique URLs to fetch.
    #[arg(long, default_value_t = 8)]
    pub max_urls: usize,
    /// Maximum concurrent fetch tasks.
    #[arg(long, default_value_t = 6)]
    pub concurrency: usize,
    /// Acquisition tier: "auto" (default) or "http".
    #[arg(long, value_enum, default_value_t = ResearchTier::Auto)]
    pub tier: ResearchTier,
    /// Optional WARC/1.1 archive path (.warc or .warc.gz) to record fetched pages for replay.
    #[arg(long)]
    pub warc: Option<PathBuf>,
    /// Output format: "md" (citable footnotes) or "jsonl" (provenance blocks).
    #[arg(long, default_value = "md")]
    pub format: String,
    /// Direct HTTP without environment proxies.
    #[arg(long)]
    pub direct: bool,
    /// Request timeout in seconds.
    #[arg(long, default_value_t = 15)]
    pub timeout: u64,
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub url: String,
    pub title: Option<String>,
}

pub trait SearchProvider {
    fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>, String>;
}

pub struct CommandSearchProvider {
    pub cmd_template: String,
}

impl SearchProvider for CommandSearchProvider {
    fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>, String> {
        let output = if self.cmd_template.contains("{query}") {
            let cmdline = self.cmd_template.replace("{query}", query);
            StdCommand::new("sh")
                .arg("-c")
                .arg(cmdline)
                .output()
                .map_err(|e| format!("running search provider command: {e}"))?
        } else {
            StdCommand::new(&self.cmd_template)
                .arg(query)
                .output()
                .map_err(|e| format!("running search provider command: {e}"))?
        };
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            return Err(format!("search provider exited with {}: {err}", output.status));
        }
        let raw = String::from_utf8_lossy(&output.stdout);
        parse_provider_json(&raw, limit)
    }
}

pub fn parse_provider_json(raw: &str, limit: usize) -> Result<Vec<SearchHit>, String> {
    let val: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("invalid search provider JSON: {e}"))?;
    let mut hits = Vec::new();
    let arr_opt = val
        .as_array()
        .or_else(|| val.get("results").and_then(|v| v.as_array()))
        .or_else(|| val.get("urls").and_then(|v| v.as_array()));
    let Some(arr) = arr_opt else {
        return Err("search provider JSON must be an array or object with `results`/`urls`".into());
    };
    for item in arr {
        if let Some(u) = item.as_str() {
            hits.push(SearchHit {
                url: u.to_string(),
                title: None,
            });
        } else if let Some(u) = item.get("url").and_then(|v| v.as_str()) {
            hits.push(SearchHit {
                url: u.to_string(),
                title: item
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
            });
        }
    }
    hits.truncate(limit);
    Ok(hits)
}

/// Canonicalize URL by removing fragments, common tracking params (`utm_*`, `fbclid`, `gclid`),
/// and trailing slashes for accurate deduplication.
pub fn canonicalize_url(raw: &str) -> String {
    let trimmed = raw.trim();
    let Ok(mut parsed) = Url::parse(trimmed) else {
        return trimmed.trim_end_matches('/').to_string();
    };
    parsed.set_fragment(None);
    let kept: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| {
            let low = k.to_ascii_lowercase();
            !low.starts_with("utm_") && low != "fbclid" && low != "gclid" && low != "ref"
        })
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept.is_empty() {
        parsed.set_query(None);
    } else {
        let mut ser = parsed.query_pairs_mut();
        ser.clear();
        for (k, v) in kept {
            ser.append_pair(&k, &v);
        }
    }
    let s = parsed.to_string();
    s.trim_end_matches('/').to_string()
}

pub fn deduplicate_urls(urls: impl IntoIterator<Item = String>, limit: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for u in urls {
        let trimmed = u.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = canonicalize_url(trimmed);
        if seen.insert(key) {
            out.push(trimmed.to_string());
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

pub fn build_search_endpoint_url(
    endpoint: &str,
    query: &str,
    categories: Option<&str>,
    language: Option<&str>,
) -> Result<String, String> {
    let mut parsed =
        Url::parse(endpoint).map_err(|e| format!("invalid provider_url '{endpoint}': {e}"))?;
    {
        let mut pairs = parsed.query_pairs_mut();
        pairs.append_pair("q", query);
        if !endpoint.contains("format=") {
            pairs.append_pair("format", "json");
        }
        if let Some(cats) = categories {
            if !cats.is_empty() {
                pairs.append_pair("categories", cats);
            }
        }
        if let Some(lang) = language {
            if !lang.is_empty() {
                pairs.append_pair("language", lang);
            }
        }
    }
    Ok(parsed.to_string())
}

pub fn run(args: ResearchArgs) -> Result<(), String> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("creating tokio runtime: {e}"))?;

    rt.block_on(async move {
        let mut candidate_urls = args.urls.clone();
        let provider_cmd = args
            .provider_cmd
            .clone()
            .or_else(|| std::env::var("RUSTSCRAPLING_SEARCH_PROVIDER_CMD").ok());
        let provider_url = args
            .provider_url
            .clone()
            .or_else(|| std::env::var("RUSTXNG_ENDPOINT").ok())
            .or_else(|| std::env::var("RUSTSCRAPLING_SEARCH_PROVIDER_URL").ok());

        if let Some(cmd) = &provider_cmd {
            let provider = CommandSearchProvider {
                cmd_template: cmd.clone(),
            };
            let hits = provider.search(&args.query, args.max_urls)?;
            candidate_urls.extend(hits.into_iter().map(|h| h.url));
        }

        let http = HttpClient::new(HttpOptions {
            direct: args.direct,
            timeout: std::time::Duration::from_secs(args.timeout),
            ..HttpOptions::default()
        })
        .map_err(|e| format!("initializing HTTP client: {e}"))?;

        if let Some(endpoint) = &provider_url {
            let search_url = build_search_endpoint_url(
                endpoint,
                &args.query,
                args.categories.as_deref(),
                args.language.as_deref(),
            )?;
            let resp = http
                .get(search_url)
                .await
                .map_err(|e| format!("querying search provider URL: {e}"))?;
            let raw = String::from_utf8_lossy(&resp.body);
            let hits = parse_provider_json(&raw, args.max_urls)?;
            candidate_urls.extend(hits.into_iter().map(|h| h.url));
        }

        let urls = deduplicate_urls(candidate_urls, args.max_urls);
        if urls.is_empty() {
            return Err("no URLs from search provider or --url; specify --provider-url (or RUSTXNG_ENDPOINT), --provider-cmd, or --url".into());
        }

        let fetcher = Arc::new(Fetcher::new(http, FetchOptions::default()));
        let sem = Arc::new(Semaphore::new(args.concurrency.max(1)));
        let tier = match args.tier {
            ResearchTier::Http => FetchTier::Http,
            ResearchTier::Auto => FetchTier::Auto,
        };
        let query = Arc::new(args.query.clone());
        let warc_lock = args.warc.clone().map(|p| Arc::new(std::sync::Mutex::new(p)));

        let mut join_set = JoinSet::new();
        for (order_idx, url) in urls.into_iter().enumerate() {
            let fetcher = Arc::clone(&fetcher);
            let sem = Arc::clone(&sem);
            let query = Arc::clone(&query);
            let warc_lock = warc_lock.clone();
            join_set.spawn(async move {
                let _permit = sem.acquire().await.ok()?;
                let resp = fetcher.fetch(HttpRequest::get(url), tier).await.ok()?;
                let now_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                if let Some(warc_path) = &warc_lock {
                    if let Ok(path) = warc_path.lock() {
                        let rec = WarcRecord::new(
                            resp.final_url.clone(),
                            format!("{now_ms}"),
                            now_ms,
                            resp.status,
                            resp.headers.clone(),
                            resp.body.clone(),
                        );
                        let _ = rustscrapling_extract::append_warc_response(&path, &rec);
                    }
                }
                let html = String::from_utf8_lossy(&resp.body);
                let digest = sha256_digest(html.as_bytes());
                let doc = extract_with_provenance(
                    &html,
                    &ProvenanceMeta {
                        source_url: resp.final_url,
                        fetched_at_unix_ms: now_ms,
                        status: resp.status,
                    },
                    Some(&query),
                )
                .ok()?;
                if doc.blocks.is_empty() {
                    return None;
                }
                Some((order_idx, digest, doc))
            });
        }

        let mut fetched: Vec<(usize, String, ProvenanceDocument)> = Vec::new();
        while let Some(res) = join_set.join_next().await {
            if let Ok(Some(item)) = res {
                fetched.push(item);
            }
        }
        // Preserve deterministic search-ranking order across concurrent tasks
        fetched.sort_by_key(|(idx, _, _)| *idx);

        let mut seen_digests = HashSet::new();
        for (_, digest, doc) in fetched {
            if !seen_digests.insert(digest) {
                continue;
            }
            if args.format == "jsonl" {
                print!("{}", doc.to_jsonl()?);
            } else {
                println!("{}", doc.to_footnote_markdown());
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonicalizes_tracking_params_and_deduplicates_urls() {
        let hits = parse_provider_json(
            r#"{"results":[
                {"url":"https://docs.rs/tokio/latest?utm_source=rustxng#top","title":"Tokio"},
                {"url":"https://docs.rs/tokio/latest/"},
                {"url":"https://example.com/a?id=1&fbclid=xyz"}
            ]}"#,
            10,
        )
        .unwrap();
        let dedup = deduplicate_urls(hits.into_iter().map(|h| h.url), 10);
        assert_eq!(dedup.len(), 2);
        assert_eq!(
            canonicalize_url("https://example.com/a?id=1&fbclid=xyz"),
            "https://example.com/a?id=1"
        );
    }

    #[test]
    fn builds_rustxng_search_url_with_format_categories_and_language() {
        let url = build_search_endpoint_url(
            "http://127.0.0.1:8080/search",
            "rust async",
            Some("it,science"),
            Some("ja-JP"),
        )
        .unwrap();
        assert!(url.contains("q=rust+async"));
        assert!(url.contains("format=json"));
        assert!(url.contains("categories=it%2Cscience"));
        assert!(url.contains("language=ja-JP"));
    }
}
