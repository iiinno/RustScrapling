//! `rustscrapling dossier` (#292): concurrent multi-URL fetch -> Zero-LLM
//! cross-document deduplication & clustering -> IDF + fact-priority compression
//! within a token budget -> single cited Markdown or JSON research dossier.

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::{Args, ValueEnum};
use rustscrapling_daemon::{
    DaemonClient, FetchRequest as DaemonFetchRequest, FetchTier as DaemonTier,
};
use rustscrapling_extract::{
    build_dossier, detect_truncated_login_wall, extract, DossierInput, DossierOptions,
    ExtractOptions, DEFAULT_DOSSIER_MAX_TOKENS, DEFAULT_SIMILARITY_THRESHOLD,
};
use rustscrapling_fetch::{ContentInput, FetchOptions, FetchResponse, FetchTier, Fetcher};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use serde_json::json;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::research::{canonicalize_url, ResearchTier};

const DEFAULT_DOSSIER_TIMEOUT_SECS: u64 = 15;
const DEFAULT_DOSSIER_CONCURRENCY: usize = 12;
const MAX_DOSSIER_CONCURRENCY: usize = 32;
const DEFAULT_DOSSIER_MAX_URLS: usize = 50;

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum DossierFormat {
    /// Single cited Markdown dossier (`[S1]` citations + source list).
    #[default]
    Md,
    /// Structured JSON dossier (`schema_version: 1`).
    Json,
}

#[derive(Args, Debug, Clone)]
pub struct DossierArgs {
    /// Target URLs to fetch and compress into a single dossier. Optional when --stdin is set.
    #[arg(id = "url", value_name = "URL", required_unless_present = "stdin")]
    pub urls: Vec<String>,
    /// Read newline-delimited URLs from stdin (blank lines and `#` comments ignored).
    #[arg(long)]
    pub stdin: bool,
    /// Optional topic or research query used to boost matching facts.
    #[arg(long)]
    pub query: Option<String>,
    /// Maximum estimated token budget for the compressed dossier.
    #[arg(long, default_value_t = DEFAULT_DOSSIER_MAX_TOKENS)]
    pub max_tokens: usize,
    /// Maximum number of unique URLs to fetch.
    #[arg(long, default_value_t = DEFAULT_DOSSIER_MAX_URLS)]
    pub max_urls: usize,
    /// Output format (`md` or `json`).
    #[arg(long, value_enum, default_value_t = DossierFormat::Md)]
    pub format: DossierFormat,
    /// Shorthand for `--format json`.
    #[arg(long, conflicts_with = "format")]
    pub json: bool,
    /// Maximum concurrent fetch tasks (range 1..=32).
    #[arg(long, default_value_t = DEFAULT_DOSSIER_CONCURRENCY)]
    pub concurrency: usize,
    /// Acquisition tier: "auto" (HTTP with browser escalation) or "http".
    #[arg(long, value_enum, default_value_t = ResearchTier::Auto)]
    pub tier: ResearchTier,
    /// Shingle Jaccard similarity threshold (0.05..=1.0) for duplicate clustering.
    #[arg(long, default_value_t = DEFAULT_SIMILARITY_THRESHOLD)]
    pub similarity_threshold: f64,
    /// Write output to a file and print a compact JSON receipt on stdout.
    #[arg(long, value_name = "PATH")]
    pub out: Option<PathBuf>,
    /// Direct HTTP without environment proxies.
    #[arg(long)]
    pub direct: bool,
    /// Per-request timeout in seconds.
    #[arg(long, default_value_t = DEFAULT_DOSSIER_TIMEOUT_SECS)]
    pub timeout: u64,
    #[command(flatten)]
    pub limitbreak: crate::limitbreak::LimitBreakArgs,
}

impl DossierArgs {
    fn effective_format(&self) -> DossierFormat {
        if self.json {
            DossierFormat::Json
        } else {
            self.format
        }
    }
}

fn daemon_compatible(args: &DossierArgs) -> bool {
    !args.direct && args.timeout == DEFAULT_DOSSIER_TIMEOUT_SECS
}

enum DossierBackend {
    Daemon(DaemonClient),
    Direct(Box<Fetcher>),
}

struct FetchedDoc {
    order: usize,
    input: DossierInput,
}

#[derive(Clone, Debug)]
struct SkippedUrl {
    url: String,
    error_kind: String,
    message: String,
}

impl SkippedUrl {
    fn to_json(&self) -> serde_json::Value {
        json!({
            "url": self.url,
            "error_kind": self.error_kind,
            "message": self.message,
        })
    }
}

fn skipped(url: &str, kind: &str, message: impl Into<String>) -> SkippedUrl {
    SkippedUrl {
        url: url.to_string(),
        error_kind: kind.to_string(),
        message: message.into(),
    }
}

async fn fetch_one(
    backend: &DossierBackend,
    url: String,
    tier: FetchTier,
    timeout: Duration,
    query: Option<&str>,
) -> Result<DossierInput, SkippedUrl> {
    let resp = match backend {
        DossierBackend::Daemon(client) => {
            let mut req = DaemonFetchRequest::get(url.clone());
            req.tier = match tier {
                FetchTier::Auto => DaemonTier::Auto,
                FetchTier::Http => DaemonTier::Http,
                FetchTier::Browser => DaemonTier::Browser,
                FetchTier::Headed => DaemonTier::Headed,
            };
            let result = tokio::time::timeout(timeout, client.fetch(req))
                .await
                .map_err(|_| skipped(&url, "timeout", "daemon fetch timed out"))?
                .map_err(|e| skipped(&url, &e.kind, e.message))?;
            FetchResponse::new(
                result.status,
                result.final_url,
                result.headers,
                result.body,
                match result.tier {
                    DaemonTier::Auto => FetchTier::Auto,
                    DaemonTier::Http => FetchTier::Http,
                    DaemonTier::Browser => FetchTier::Browser,
                    DaemonTier::Headed => FetchTier::Headed,
                },
            )
            .with_optional_protocol(result.protocol)
        }
        DossierBackend::Direct(fetcher) => fetcher
            .fetch(HttpRequest::get(url.clone()), tier)
            .await
            .map_err(|e| skipped(&url, e.kind.as_str(), e.message))?,
    };

    if !(200..300).contains(&resp.status) {
        return Err(skipped(
            &url,
            "http_status",
            format!("status {}", resp.status),
        ));
    }

    let content_input = ContentInput::from(&resp);
    let content_language = content_input.header("content-language").map(str::to_owned);
    let html = content_input
        .decode_source()
        .map_err(|e| skipped(&url, e.kind.as_str(), e.message))?;

    let page = extract(
        &html,
        ExtractOptions {
            page_url: Some(&resp.final_url),
            query,
            content_language: content_language.as_deref(),
        },
    )
    .map_err(|e| skipped(&url, "extract_failed", e))?;

    let body_text = if !page.text.trim().is_empty() {
        page.text
    } else {
        page.paragraphs
            .iter()
            .map(|p| p.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    };

    if body_text.trim().is_empty() {
        return Err(skipped(&url, "empty_extraction", "no extractable text"));
    }
    if let Some(reason) = detect_truncated_login_wall(&body_text) {
        return Err(skipped(
            &url,
            "login_wall",
            format!("truncated by login wall ({reason})"),
        ));
    }

    Ok(DossierInput {
        url: resp.final_url,
        title: page.metadata.title,
        text: body_text,
        source_tier: None,
    })
}

fn collect_urls(args: &DossierArgs, no_input: bool) -> Result<(Vec<String>, usize), String> {
    let mut raw = args.urls.clone();
    if args.stdin {
        crate::batch_explain::guard_no_input_stdin(
            no_input,
            !raw.is_empty(),
            "dossier --stdin",
            "Pipe newline-delimited URLs on stdin or pass URLs as positional arguments",
        )?;
        let stdin = std::io::stdin();
        let from_stdin = crate::batch_explain::read_urls_from_reader(stdin.lock())?;
        raw.extend(from_stdin);
    }

    let input_count = raw.len();
    let mut seen = std::collections::HashSet::new();
    let mut unique = Vec::new();
    let limit = args.max_urls.max(1);
    for u in raw {
        let trimmed = u.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let key = canonicalize_url(trimmed);
        if seen.insert(key) {
            unique.push(trimmed.to_string());
            if unique.len() >= limit {
                break;
            }
        }
    }
    if unique.is_empty() {
        return Err("no URLs provided; pass URLs as arguments or via --stdin".into());
    }
    Ok((unique, input_count))
}

pub fn run(args: DossierArgs, no_input: bool) -> Result<(), String> {
    if args.concurrency == 0 || args.concurrency > MAX_DOSSIER_CONCURRENCY {
        return Err(format!(
            "--concurrency must be between 1 and {MAX_DOSSIER_CONCURRENCY} (got {})",
            args.concurrency
        ));
    }
    if !(0.05..=1.0).contains(&args.similarity_threshold) {
        return Err(format!(
            "--similarity-threshold must be between 0.05 and 1.0 (got {})",
            args.similarity_threshold
        ));
    }

    let (urls, urls_input) = collect_urls(&args, no_input)?;
    let urls_unique = urls.len();
    let lb = args.limitbreak.resolve()?;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("creating tokio runtime: {e}"))?;

    rt.block_on(async move {
        let mut options = HttpOptions {
            direct: args.direct,
            timeout: Duration::from_secs(args.timeout),
            ..HttpOptions::default()
        };
        crate::policy::guard_http(&mut options);
        let http =
            HttpClient::new(options).map_err(|e| format!("initializing HTTP client: {e}"))?;

        let tier = match args.tier {
            ResearchTier::Http => FetchTier::Http,
            ResearchTier::Auto => FetchTier::Auto,
        };

        let daemon_client = if daemon_compatible(&args) {
            crate::daemon::discover_compatible_client(lb.as_deref()).await?
        } else {
            None
        };

        let (backend, lane) = if let Some(client) = daemon_client {
            (Arc::new(DossierBackend::Daemon(client)), None)
        } else {
            let mut fetcher = Fetcher::new(http, FetchOptions::default());
            if let Some(runtime) = &lb {
                fetcher = fetcher.with_limitbreak(Arc::clone(runtime));
            }
            let lane = match args.tier {
                ResearchTier::Auto => {
                    crate::browser_adapter::BrowserLane::open(None, None, None, None, None)
                }
                ResearchTier::Http => None,
            };
            if let Some(lane) = &lane {
                fetcher = fetcher.with_browser(lane.backend());
            }
            (Arc::new(DossierBackend::Direct(Box::new(fetcher))), lane)
        };

        let sem = Arc::new(Semaphore::new(args.concurrency));
        let query = args.query.clone().map(Arc::new);
        let timeout = Duration::from_secs(args.timeout);

        let mut join_set = JoinSet::new();
        for (order, url) in urls.into_iter().enumerate() {
            let backend = Arc::clone(&backend);
            let sem = Arc::clone(&sem);
            let query = query.clone();
            join_set.spawn(async move {
                let _permit = sem
                    .acquire()
                    .await
                    .map_err(|_| skipped(&url, "cancelled", "fetch queue closed"))?;
                let input = fetch_one(
                    &backend,
                    url,
                    tier,
                    timeout,
                    query.as_deref().map(String::as_str),
                )
                .await?;
                Ok::<_, SkippedUrl>(FetchedDoc { order, input })
            });
        }

        let mut fetched: Vec<FetchedDoc> = Vec::new();
        let mut failures: Vec<SkippedUrl> = Vec::new();
        while let Some(res) = join_set.join_next().await {
            match res {
                Ok(Ok(doc)) => fetched.push(doc),
                Ok(Err(skip)) => failures.push(skip),
                Err(e) => failures.push(skipped("", "task_failed", e.to_string())),
            }
        }
        if let Some(lane) = lane {
            lane.shutdown().await;
        }

        // Preserve input order deterministically despite concurrent completion.
        fetched.sort_by_key(|f| f.order);

        for skip in &failures {
            eprintln!(
                "{}",
                json!({
                    "schema_version": 1,
                    "event": "dossier_skipped",
                    "url": skip.url,
                    "error_kind": skip.error_kind,
                    "message": skip.message,
                })
            );
        }

        if fetched.is_empty() {
            return Err(format!(
                "all {} URLs failed or yielded no extractable content",
                urls_unique
            ));
        }

        let inputs: Vec<DossierInput> = fetched.into_iter().map(|f| f.input).collect();
        let dossier = build_dossier(
            &inputs,
            &DossierOptions {
                max_tokens: args.max_tokens,
                query: args.query.clone(),
                similarity_threshold: args.similarity_threshold,
                ..DossierOptions::default()
            },
        );

        let format = args.effective_format();
        let rendered = match format {
            DossierFormat::Md => dossier.to_markdown(),
            DossierFormat::Json => {
                let payload = json!({
                    "schema_version": dossier.schema_version,
                    "query": dossier.query,
                    "max_tokens": dossier.max_tokens,
                    "urls_input": urls_input,
                    "urls_unique": urls_unique,
                    "urls_fetched": inputs.len(),
                    "urls_skipped": failures.len(),
                    "stats": dossier.stats,
                    "sources": dossier.sources,
                    "facts": dossier.facts,
                    "skipped": failures.iter().map(SkippedUrl::to_json).collect::<Vec<_>>(),
                });
                serde_json::to_string_pretty(&payload)
                    .map_err(|e| format!("serializing dossier JSON: {e}"))?
            }
        };

        if let Some(out_path) = &args.out {
            if let Some(parent) = out_path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("creating output directory: {e}"))?;
                }
            }
            std::fs::write(out_path, rendered.as_bytes())
                .map_err(|e| format!("writing dossier to {}: {e}", out_path.display()))?;
            let receipt = json!({
                "schema_version": 1,
                "saved_to": out_path.display().to_string(),
                "format": match format {
                    DossierFormat::Md => "md",
                    DossierFormat::Json => "json",
                },
                "bytes": rendered.len(),
                "urls_fetched": inputs.len(),
                "urls_skipped": failures.len(),
                "unique_clusters": dossier.stats.unique_clusters,
                "duplicate_documents": dossier.stats.duplicate_documents,
                "selected_facts": dossier.stats.selected_facts,
                "dossier_tokens": dossier.stats.dossier_tokens,
            });
            println!("{receipt}");
        } else {
            let mut stdout = std::io::stdout().lock();
            writeln!(stdout, "{rendered}").map_err(|e| format!("writing stdout: {e}"))?;
        }

        eprintln!(
            "{}",
            json!({
                "schema_version": 1,
                "event": "dossier_summary",
                "urls_input": urls_input,
                "urls_unique": urls_unique,
                "urls_fetched": inputs.len(),
                "urls_skipped": failures.len(),
                "unique_clusters": dossier.stats.unique_clusters,
                "duplicate_documents": dossier.stats.duplicate_documents,
                "selected_facts": dossier.stats.selected_facts,
                "dossier_tokens": dossier.stats.dossier_tokens,
                "raw_tokens": dossier.stats.raw_tokens,
                "token_savings_ratio": dossier.stats.token_savings_ratio,
            })
        );

        Ok(())
    })
}
