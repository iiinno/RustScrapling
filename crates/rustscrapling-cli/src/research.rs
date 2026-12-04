//! `rustscrapling research` (§4.4): pluggable search provider (native RustXNG / SearXNG
//! HTTP JSON or external CLI plugin) -> concurrent bounded fetch -> URL canonicalization
//! & SHA-256 content deduplication -> optional WARC archive -> mechanically cited
//! Markdown / JSONL output from §4.1 provenance.

use clap::{Args, ValueEnum};
use rustscrapling_extract::{
    extract_with_provenance, sha256_digest, ProvenanceDocument, ProvenanceMeta, WarcRecord,
    WarcWriter,
};
use rustscrapling_fetch::{ContentInput, FetchOptions, FetchTier, Fetcher};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use serde_json::json;
use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Command as StdCommand;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use url::Url;

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum ResearchFormat {
    /// Markdown with numbered, mechanically generated footnotes.
    #[default]
    Md,
    /// One provenance block per line.
    Jsonl,
}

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
    /// It is split on whitespace and run without a shell; `{query}` inside an
    /// argument is replaced by the query, otherwise the query is the last argument.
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
    /// Acquisition tier: "auto" (default; escalates to Obscura or Chrome when
    /// one is installed, as `rustscrapling auto` does) or "http".
    #[arg(long, value_enum, default_value_t = ResearchTier::Auto)]
    pub tier: ResearchTier,
    /// Optional WARC/1.1 archive path (.warc or .warc.gz) to record fetched pages for replay.
    #[arg(long)]
    pub warc: Option<PathBuf>,
    /// Output format.
    #[arg(long, value_enum, default_value_t = ResearchFormat::Md)]
    pub format: ResearchFormat,
    /// Direct HTTP without environment proxies.
    #[arg(long)]
    pub direct: bool,
    /// Request timeout in seconds.
    #[arg(long, default_value_t = 15)]
    pub timeout: u64,
    #[command(flatten)]
    pub limitbreak: crate::limitbreak::LimitBreakArgs,
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub url: String,
}

pub trait SearchProvider {
    fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>, String>;
}

pub struct CommandSearchProvider {
    pub cmd_template: String,
}

impl CommandSearchProvider {
    /// The provider's argv. The query is always one argument of its own (or
    /// part of one), never shell text: a query such as `$(rm -rf ~)` reaches
    /// the provider verbatim instead of being executed.
    pub fn argv(&self, query: &str) -> Result<Vec<String>, String> {
        let mut argv: Vec<String> = self
            .cmd_template
            .split_whitespace()
            .map(|part| part.replace("{query}", query))
            .collect();
        if argv.is_empty() {
            return Err("search provider command is empty".into());
        }
        if !self.cmd_template.contains("{query}") {
            argv.push(query.to_string());
        }
        Ok(argv)
    }
}

impl SearchProvider for CommandSearchProvider {
    fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>, String> {
        let argv = self.argv(query)?;
        let output = StdCommand::new(&argv[0])
            .args(&argv[1..])
            .output()
            .map_err(|e| format!("running search provider command {:?}: {e}", argv[0]))?;
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "search provider exited with {}: {err}",
                output.status
            ));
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
            hits.push(SearchHit { url: u.to_string() });
        } else if let Some(u) = item.get("url").and_then(|v| v.as_str()) {
            hits.push(SearchHit { url: u.to_string() });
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
            // `ref` is not stripped: on sites such as GitHub it selects
            // different content (`?ref=<branch>`).
            !low.starts_with("utm_") && low != "fbclid" && low != "gclid"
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

/// One fetched page that yielded citable blocks.
struct Fetched {
    order: usize,
    digest: String,
    doc: ProvenanceDocument,
}

/// Why a candidate URL produced no document.
struct Skipped {
    url: String,
    kind: String,
    message: String,
}

fn skipped(url: &str, kind: &str, message: impl Into<String>) -> Skipped {
    Skipped {
        url: url.to_string(),
        kind: kind.to_string(),
        message: message.into(),
    }
}

async fn fetch_one(
    fetcher: &Fetcher,
    url: String,
    tier: FetchTier,
    query: &str,
    warc: Option<&WarcWriter>,
) -> Result<(String, ProvenanceDocument), Skipped> {
    let resp = fetcher
        .fetch(HttpRequest::get(url.clone()), tier)
        .await
        .map_err(|e| skipped(&url, e.kind.as_str(), e.message))?;
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    if let Some(writer) = warc {
        let rec = WarcRecord::new(
            resp.final_url.clone(),
            now_ms,
            resp.status,
            resp.headers.clone(),
            resp.body.clone(),
        );
        writer
            .append(&rec)
            .map_err(|e| skipped(&url, "warc_write_failed", e))?;
    }
    if !(200..300).contains(&resp.status) {
        return Err(skipped(
            &url,
            "http_status",
            format!("status {}", resp.status),
        ));
    }
    // The same charset resolution as `get`/`auto`: header, <meta>, BOM, UTF-8.
    let html = ContentInput::from(&resp)
        .decode_source()
        .map_err(|e| skipped(&url, e.kind.as_str(), e.message))?;
    let digest = sha256_digest(html.as_bytes());
    let doc = extract_with_provenance(
        &html,
        &ProvenanceMeta {
            source_url: resp.final_url,
            fetched_at_unix_ms: now_ms,
            status: resp.status,
        },
        Some(query),
    )
    .map_err(|e| skipped(&url, "extract_failed", e))?;
    if doc.blocks.is_empty() {
        return Err(skipped(&url, "empty_extraction", "no citable text blocks"));
    }
    Ok((digest, doc))
}

pub fn run(args: ResearchArgs) -> Result<(), String> {
    let lb = args.limitbreak.resolve()?;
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

        let mut options = HttpOptions {
            direct: args.direct,
            timeout: std::time::Duration::from_secs(args.timeout),
            ..HttpOptions::default()
        };
        crate::policy::guard_http(&mut options);
        let http = HttpClient::new(options)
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
            if !(200..300).contains(&resp.status) {
                return Err(format!(
                    "search provider answered HTTP {} (is the JSON format enabled?)",
                    resp.status
                ));
            }
            let raw = String::from_utf8_lossy(&resp.body);
            let hits = parse_provider_json(&raw, args.max_urls)?;
            candidate_urls.extend(hits.into_iter().map(|h| h.url));
        }

        let urls = deduplicate_urls(candidate_urls, args.max_urls);
        if urls.is_empty() {
            return Err("no URLs from search provider or --url; specify --provider-url (or RUSTXNG_ENDPOINT), --provider-cmd, or --url".into());
        }

        let tier = match args.tier {
            ResearchTier::Http => FetchTier::Http,
            ResearchTier::Auto => FetchTier::Auto,
        };
        let mut fetcher = Fetcher::new(http, FetchOptions::default());
        if let Some(runtime) = &lb {
            fetcher = fetcher.with_limitbreak(Arc::clone(runtime));
        }
        // `auto` escalates to a browser exactly like `rustscrapling auto`:
        // Obscura first, Chrome as fallback, whichever is installed.
        let lane = match args.tier {
            ResearchTier::Auto => crate::browser_adapter::BrowserLane::open(None, None, None, None, None),
            ResearchTier::Http => None,
        };
        if let Some(lane) = &lane {
            fetcher = fetcher.with_browser(lane.backend());
        }
        let fetcher = Arc::new(fetcher);
        let warc = match &args.warc {
            Some(path) => Some(Arc::new(WarcWriter::create(path)?)),
            None => None,
        };
        let sem = Arc::new(Semaphore::new(args.concurrency.max(1)));
        let query = Arc::new(args.query.clone());

        let mut join_set = JoinSet::new();
        for (order, url) in urls.into_iter().enumerate() {
            let fetcher = Arc::clone(&fetcher);
            let sem = Arc::clone(&sem);
            let query = Arc::clone(&query);
            let warc = warc.clone();
            join_set.spawn(async move {
                let _permit = sem
                    .acquire()
                    .await
                    .map_err(|_| skipped(&url, "cancelled", "fetch queue closed"))?;
                let (digest, doc) = fetch_one(&fetcher, url, tier, &query, warc.as_deref()).await?;
                Ok::<_, Skipped>(Fetched { order, digest, doc })
            });
        }

        let mut fetched: Vec<Fetched> = Vec::new();
        let mut failures: Vec<Skipped> = Vec::new();
        while let Some(res) = join_set.join_next().await {
            match res {
                Ok(Ok(item)) => fetched.push(item),
                Ok(Err(skip)) => failures.push(skip),
                Err(e) => failures.push(skipped("", "task_failed", e.to_string())),
            }
        }
        if let Some(lane) = lane {
            lane.shutdown().await;
        }
        // Preserve the search ranking despite concurrent completion.
        fetched.sort_by_key(|f| f.order);

        // Every skipped URL is reported (stderr, one JSON object per line) so
        // a short answer is never mistaken for a complete one.
        for skip in &failures {
            eprintln!(
                "{}",
                json!({
                    "schema_version": 1,
                    "event": "research_skipped",
                    "url": skip.url,
                    "error_kind": skip.kind,
                    "message": skip.message,
                })
            );
        }

        let mut seen_digests = HashSet::new();
        let mut emitted = 0usize;
        for item in fetched {
            if !seen_digests.insert(item.digest) {
                continue;
            }
            emitted += 1;
            match args.format {
                ResearchFormat::Jsonl => print!("{}", item.doc.to_jsonl()?),
                ResearchFormat::Md => println!("{}", item.doc.to_footnote_markdown()),
            }
        }
        if failures.iter().any(|f| f.kind == "warc_write_failed") {
            return Err("the WARC archive is incomplete; see the research_skipped lines".into());
        }
        if emitted == 0 {
            return Err(format!(
                "no page yielded citable text ({} skipped; see the research_skipped lines)",
                failures.len()
            ));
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

    #[test]
    fn the_query_is_one_argument_and_never_shell_text() {
        let templated = CommandSearchProvider {
            cmd_template: "search-tool --json --q={query}".into(),
        };
        let hostile = "x; touch /tmp/pwned $(id) `id`";
        assert_eq!(
            templated.argv(hostile).unwrap(),
            vec!["search-tool", "--json", &format!("--q={hostile}")]
        );
        let bare = CommandSearchProvider {
            cmd_template: "search-tool --json".into(),
        };
        assert_eq!(
            bare.argv(hostile).unwrap(),
            vec!["search-tool", "--json", hostile]
        );
        let empty = CommandSearchProvider {
            cmd_template: "  ".into(),
        };
        assert!(empty.argv("q").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_hostile_query_is_not_executed_by_the_provider_command() {
        let marker = std::env::temp_dir().join(format!(
            "rustscrapling-research-pwned-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&marker);
        // `echo` prints its arguments; the old `sh -c` path would have run `touch`.
        let provider = CommandSearchProvider {
            cmd_template: "echo {query}".into(),
        };
        let query = format!("[]; touch {}", marker.display());
        let error = provider.search(&query, 5).unwrap_err();
        assert!(error.contains("invalid search provider JSON"), "{error}");
        assert!(!marker.exists());
    }

    #[test]
    fn ref_parameters_select_different_pages() {
        assert_eq!(
            deduplicate_urls(
                [
                    "https://github.com/o/r/blob/x?ref=main".to_string(),
                    "https://github.com/o/r/blob/x?ref=dev".to_string(),
                ],
                10
            )
            .len(),
            2
        );
    }
}
