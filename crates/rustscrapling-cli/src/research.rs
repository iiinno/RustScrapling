use clap::Args;
use rustscrapling_extract::{
    deterministic_hash, extract_with_provenance, ProvenanceDocument, ProvenanceMeta,
};
use rustscrapling_fetch::{FetchOptions, FetchTier, Fetcher};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use std::collections::HashSet;
use std::process::Command as StdCommand;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Args, Debug, Clone)]
pub struct ResearchArgs {
    /// Research question / query passed to the search provider and BM25 ranker.
    pub query: String,
    /// External search provider command (or set RUSTSCRAPLING_SEARCH_PROVIDER_CMD).
    #[arg(long)]
    pub provider_cmd: Option<String>,
    /// External search provider HTTP endpoint (or set RUSTSCRAPLING_SEARCH_PROVIDER_URL).
    #[arg(long)]
    pub provider_url: Option<String>,
    /// Explicit seed URLs (can be combined with or used without a search provider).
    #[arg(long = "url")]
    pub urls: Vec<String>,
    /// Maximum number of unique URLs to fetch.
    #[arg(long, default_value_t = 8)]
    pub max_urls: usize,
    /// Output format: "md" (citable footnote markdown) or "jsonl" (provenance blocks).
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

/// Pluggable search provider contract for `rustscrapling research`.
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
    if let Some(arr) = val.as_array() {
        for item in arr {
            if let Some(u) = item.as_str() {
                hits.push(SearchHit {
                    url: u.to_string(),
                    title: None,
                });
            } else if let Some(u) = item.get("url").and_then(|v| v.as_str()) {
                hits.push(SearchHit {
                    url: u.to_string(),
                    title: item.get("title").and_then(|v| v.as_str()).map(str::to_string),
                });
            }
        }
    } else if let Some(arr) = val.get("urls").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(u) = item.as_str() {
                hits.push(SearchHit {
                    url: u.to_string(),
                    title: None,
                });
            }
        }
    } else if let Some(arr) = val.get("results").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(u) = item.get("url").and_then(|v| v.as_str()) {
                hits.push(SearchHit {
                    url: u.to_string(),
                    title: item.get("title").and_then(|v| v.as_str()).map(str::to_string),
                });
            }
        }
    } else {
        return Err("search provider JSON must be an array or object with `urls`/`results`".into());
    }
    hits.truncate(limit);
    Ok(hits)
}

pub fn deduplicate_urls(urls: impl IntoIterator<Item = String>, limit: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for u in urls {
        let trimmed = u.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = trimmed.trim_end_matches('/').to_string();
        if seen.insert(key) {
            out.push(trimmed.to_string());
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

fn percent_encode_query(q: &str) -> String {
    let mut out = String::with_capacity(q.len());
    for b in q.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char);
            }
            b' ' => out.push('+'),
            _ => {
                use std::fmt::Write as _;
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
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
            let sep = if endpoint.contains('?') { '&' } else { '?' };
            let encoded = percent_encode_query(&args.query);
            let search_url = format!("{endpoint}{sep}q={encoded}");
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
            return Err("no URLs from search provider or --url; specify --provider-cmd, --provider-url, or --url".into());
        }

        let fetcher = Fetcher::new(http, FetchOptions::default());
        let mut docs: Vec<ProvenanceDocument> = Vec::new();
        let mut seen_doc_hashes = HashSet::new();

        for url in urls {
            let Ok(resp) = fetcher.fetch(HttpRequest::get(url.clone()), FetchTier::Http).await else {
                continue;
            };
            let html = String::from_utf8_lossy(&resp.body);
            let content_digest = deterministic_hash(html.as_bytes());
            if !seen_doc_hashes.insert(content_digest) {
                continue;
            }
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            if let Ok(doc) = extract_with_provenance(
                &html,
                &ProvenanceMeta {
                    source_url: resp.final_url,
                    fetched_at_unix_ms: now_ms,
                    status: resp.status,
                },
                Some(&args.query),
            ) {
                if !doc.blocks.is_empty() {
                    docs.push(doc);
                }
            }
        }

        for doc in docs {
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
    fn parses_provider_formats_and_deduplicates_urls() {
        let hits = parse_provider_json(
            r#"{"results":[{"url":"https://a.example/1","title":"A"},{"url":"https://a.example/1/"}]}"#,
            10,
        )
        .unwrap();
        let dedup = deduplicate_urls(hits.into_iter().map(|h| h.url), 10);
        assert_eq!(dedup, vec!["https://a.example/1"]);
    }
}
