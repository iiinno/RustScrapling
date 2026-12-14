//! Primary official data source adapters (`rscr official <edgar|egov|worldbank|edinet|estat>`, Issue #307).
//!
//! Provides deterministic, pure-HTTP adapters for public primary sources:
//! - **SEC EDGAR** (`edgar`): 10-K / 10-Q / 8-K submissions and XBRL company facts (no API key)
//! - **Japan e-Gov Law API v2** (`egov`): law search and article-level text retrieval (no API key)
//! - **World Bank Open Data API v2** (`worldbank`): indicator search and country time series (no API key)
//! - **Japan FSA EDINET API v2** (`edinet`): statutory filings list (opt-in API key via env / `rscr vault`)
//! - **Japan e-Stat API v3** (`estat`): government statistics search & data (opt-in App ID via env / `rscr vault`)
//!
//! Every response attaches `source_tier: "official"` and `source_role: "primary"` metadata,
//! provenance fields (`published_at`, `document_id`, `source_url`), and normalized
//! `ExtractedTable` payloads compatible with `--md`, `--json`, `--csv`, `--tables`,
//! `--outline`, `--section`, `--query`, `--fields`, `-o`, and `--max-chars`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use clap::{Args, Subcommand};
use rustscrapling_extract::{
    build_extracted_table, format_md_tier_tag, render_tables_markdown, ExtractedPage,
    ExtractedTable, Metadata, RankedParagraph, SourceTier, TableKind,
};
use rustscrapling_fetch::{LocalVault, VaultConfig};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use serde_json::{json, Value};
use url::Url;

use crate::network::OutputFormat;
use crate::output_controls::OutputControlArgs;
use crate::sources_common::{
    build_passthrough_request_options, classify_status_kind, decode_response_text,
    resolve_base_url, typed_error as official_error, PassthroughRequestOpts, SourceErrorKind,
};

pub const EDGAR_BASE_URL_ENV: &str = "RUSTSCRAPLING_EDGAR_BASE_URL";
pub const EDGAR_WWW_BASE_URL_ENV: &str = "RUSTSCRAPLING_EDGAR_WWW_BASE_URL";
pub const SEC_USER_AGENT_ENV: &str = "RUSTSCRAPLING_SEC_USER_AGENT";
pub const EGOV_BASE_URL_ENV: &str = "RUSTSCRAPLING_EGOV_BASE_URL";
pub const WORLDBANK_BASE_URL_ENV: &str = "RUSTSCRAPLING_WORLDBANK_BASE_URL";
pub const EDINET_BASE_URL_ENV: &str = "RUSTSCRAPLING_EDINET_BASE_URL";
pub const EDINET_API_KEY_ENV: &str = "EDINET_API_KEY";
pub const ESTAT_BASE_URL_ENV: &str = "RUSTSCRAPLING_ESTAT_BASE_URL";
pub const ESTAT_APP_ID_ENV: &str = "ESTAT_APP_ID";
pub const VAULT_PASSPHRASE_ENV: &str = "RUSTSCRAPLING_VAULT_PASSPHRASE";

const DEFAULT_EDGAR_BASE_URL: &str = "https://data.sec.gov";
const DEFAULT_EDGAR_WWW_BASE_URL: &str = "https://www.sec.gov";
const DEFAULT_EGOV_BASE_URL: &str = "https://laws.e-gov.go.jp";
const DEFAULT_WORLDBANK_BASE_URL: &str = "https://api.worldbank.org";
const DEFAULT_EDINET_BASE_URL: &str = "https://api.edinet-fsa.go.jp";
const DEFAULT_ESTAT_BASE_URL: &str = "https://api.e-stat.go.jp";

const DEFAULT_SEC_USER_AGENT: &str =
    "RustScrapling/0.1 (official-primary-sources; contact@rustscrapling.local)";
const DEFAULT_USER_AGENT: &str = "RustScrapling/0.1 (official-primary-sources)";

#[derive(Clone, Debug, Args)]
pub struct OfficialCommonArgs {
    /// Override the source API base URL (for tests or self-hosted mirrors).
    #[arg(long, global = true)]
    pub base_url: Option<String>,
    /// Response format (JSON by default; supports json, ndjson, md, text, csv).
    #[arg(long, value_enum, global = true)]
    pub format: Option<OutputFormat>,
    /// Save the entire response to a file, leaving only a JSON receipt on stdout.
    #[arg(long, global = true)]
    pub out: Option<PathBuf>,
    /// Maximum number of Unicode characters printed to stdout.
    #[arg(long, global = true)]
    pub max_chars: Option<usize>,
    /// Filter Markdown output to matching passages and rank JSON paragraphs.
    #[arg(long, global = true)]
    pub query: Option<String>,
    /// Total HTTP timeout in seconds.
    #[arg(long, default_value_t = 20, global = true)]
    pub timeout: u64,
    /// Disable environment proxy lookup and all explicit proxies.
    #[arg(long, global = true, conflicts_with = "proxy")]
    pub direct: bool,
    /// Explicit HTTP(S)/SOCKS proxy URL.
    #[arg(long, global = true)]
    pub proxy: Option<String>,
    /// Custom PEM certificate authority bundle; TLS verification stays on.
    #[arg(long, global = true)]
    pub ca_bundle: Option<PathBuf>,
    /// Allow returning exit 0 when 0 records are returned.
    #[arg(long, global = true)]
    pub allow_empty: bool,
}

#[derive(Clone, Debug, Args)]
pub struct OfficialArgs {
    #[command(subcommand)]
    pub source: OfficialSource,
    #[command(flatten)]
    pub common: OfficialCommonArgs,
}

#[derive(Clone, Debug, Subcommand)]
pub enum OfficialSource {
    /// Query SEC EDGAR company filings (10-K/10-Q/8-K) or XBRL company facts (no API key).
    Edgar(EdgarArgs),
    /// Search Japan e-Gov laws or retrieve law articles via e-Gov Law API v2 (no API key).
    Egov(EgovArgs),
    /// Query World Bank Open Data v2 indicators and country time series (no API key).
    Worldbank(WorldBankArgs),
    /// Query Japan FSA EDINET v2 filings list (opt-in API key via EDINET_API_KEY or rscr vault).
    Edinet(EdinetArgs),
    /// Query Japan e-Stat v3 government statistics (opt-in App ID via ESTAT_APP_ID or rscr vault).
    Estat(EstatArgs),
}

#[derive(Clone, Debug, Args)]
pub struct EdgarArgs {
    /// SEC CIK (e.g. 0000320193 or 320193) or stock ticker (e.g. AAPL).
    pub target: String,
    /// Comma-separated SEC form types to keep (e.g. "10-K,10-Q,8-K").
    #[arg(long)]
    pub form: Option<String>,
    /// Fetch XBRL company facts instead of recent filings list.
    #[arg(long)]
    pub facts: bool,
    /// Filter XBRL facts by concept name/substring (implies --facts, e.g. "Revenues").
    #[arg(long)]
    pub concept: Option<String>,
    /// Maximum number of filings or XBRL facts to return.
    #[arg(long, default_value_t = 15)]
    pub limit: usize,
    /// SEC-compliant User-Agent header (or set RUSTSCRAPLING_SEC_USER_AGENT).
    #[arg(long)]
    pub user_agent: Option<String>,
    /// Override www.sec.gov base URL for ticker resolution and filing links (defaults to --base-url when set).
    #[arg(long)]
    pub www_base_url: Option<String>,
    #[command(flatten)]
    pub output_controls: OutputControlArgs,
}

#[derive(Clone, Debug, Args)]
pub struct EgovArgs {
    /// Law ID (e.g. 415AC0000000057) to retrieve full text / articles. Omit when using --search.
    pub law_id: Option<String>,
    /// Search laws by title keyword via /api/2/laws.
    #[arg(long)]
    pub search: Option<String>,
    /// Optional law type filter for --search (e.g. Act, CabinetOrder, MinisterialOrdinance).
    #[arg(long)]
    pub law_type: Option<String>,
    /// Filter retrieved law text to a specific article number or title substring (e.g. "1" or "目的").
    #[arg(long)]
    pub article: Option<String>,
    /// Maximum number of search results or articles to return.
    #[arg(long, default_value_t = 20)]
    pub limit: usize,
    #[command(flatten)]
    pub output_controls: OutputControlArgs,
}

#[derive(Clone, Debug, Args)]
pub struct WorldBankArgs {
    /// World Bank indicator code (e.g. NY.GDP.MKTP.CD, SP.POP.TOTL). Omit when using --search.
    pub indicator: Option<String>,
    /// Search available indicators by keyword.
    #[arg(long)]
    pub search: Option<String>,
    /// Country ISO2/ISO3 code(s) separated by ',' or ';' (default: "all", e.g. "JPN;USA").
    #[arg(long, default_value = "all")]
    pub country: String,
    /// Optional year or year range (e.g. "2020:2025").
    #[arg(long)]
    pub date: Option<String>,
    /// Maximum observations or indicators per page.
    #[arg(long, default_value_t = 50)]
    pub per_page: usize,
    /// Include observations whose value is null (skipped by default for compactness).
    #[arg(long)]
    pub include_null: bool,
    #[command(flatten)]
    pub output_controls: OutputControlArgs,
}

#[derive(Clone, Debug, Args)]
pub struct EdinetArgs {
    /// Filing date in YYYY-MM-DD format.
    #[arg(long)]
    pub date: String,
    /// Optional EDINET document type code filter (e.g. "120" for annual securities report).
    #[arg(long)]
    pub doc_type: Option<String>,
    /// Optional filer name or EDINET code substring filter.
    #[arg(long)]
    pub filer: Option<String>,
    /// Maximum number of filings to return.
    #[arg(long, default_value_t = 20)]
    pub limit: usize,
    /// EDINET Subscription-Key (or set EDINET_API_KEY, or use --vault).
    #[arg(long)]
    pub api_key: Option<String>,
    /// Path to local rscr vault JSON (reads scope "edinet", key_id "api_key").
    #[arg(long)]
    pub vault: Option<PathBuf>,
    /// Passphrase for --vault (or set RUSTSCRAPLING_VAULT_PASSPHRASE).
    #[arg(long)]
    pub vault_passphrase: Option<String>,
    #[command(flatten)]
    pub output_controls: OutputControlArgs,
}

#[derive(Clone, Debug, Args)]
pub struct EstatArgs {
    /// e-Stat statistical table ID (statsDataId) for getStatsData.
    #[arg(long)]
    pub stats_id: Option<String>,
    /// Search e-Stat statistical tables by keyword via getStatsList.
    #[arg(long)]
    pub search: Option<String>,
    /// Maximum rows or tables to return.
    #[arg(long, default_value_t = 50)]
    pub limit: usize,
    /// e-Stat App ID (or set ESTAT_APP_ID, or use --vault).
    #[arg(long)]
    pub api_key: Option<String>,
    /// Path to local rscr vault JSON (reads scope "estat", key_id "app_id").
    #[arg(long)]
    pub vault: Option<PathBuf>,
    /// Passphrase for --vault (or set RUSTSCRAPLING_VAULT_PASSPHRASE).
    #[arg(long)]
    pub vault_passphrase: Option<String>,
    #[command(flatten)]
    pub output_controls: OutputControlArgs,
}

fn resolve_opt_in_secret(
    explicit: Option<&str>,
    env_var: &str,
    vault_path: Option<&PathBuf>,
    vault_passphrase: Option<&str>,
    scope: &str,
    key_id: &str,
    destination: &str,
) -> Result<String, String> {
    if let Some(val) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(val.to_owned());
    }
    if let Ok(val) = std::env::var(env_var) {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_owned());
        }
    }
    if let Some(path) = vault_path {
        let pass = vault_passphrase
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                std::env::var(VAULT_PASSPHRASE_ENV)
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            })
            .ok_or_else(|| {
                official_error(
                    "auth_required",
                    format!("Vault passphrase is required to read {scope}/{key_id}"),
                    format!(
                        "Pass --vault-passphrase or set {VAULT_PASSPHRASE_ENV} (or set {env_var} directly)"
                    ),
                )
            })?;
        let vault = LocalVault::new(VaultConfig::new(path));
        let secret = vault
            .get_secret(pass.as_bytes(), scope, key_id, Some(destination))
            .map_err(|err| {
                official_error(
                    "auth_required",
                    format!("Failed to read {scope}/{key_id} from vault: {err}"),
                    "Verify --vault path, passphrase, and key registration via `rscr vault list`",
                )
            })?;
        if let Some(val) = secret
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
        {
            return Ok(val);
        }
    }
    Err(official_error(
        "auth_required",
        format!("API credential required for {scope} ({env_var} not set)"),
        format!(
            "Set {env_var}, pass --api-key, or store it with `rscr vault set --scope {scope} --key-id {key_id}` and pass --vault"
        ),
    ))
}

async fn http_get_json(
    client: &HttpClient,
    url: &str,
    user_agent: &str,
    extra_headers: &[(&str, &str)],
    redact_secret: Option<&str>,
) -> Result<(u16, String, Value), String> {
    let sanitize = |msg: &str| -> String {
        match redact_secret {
            Some(secret) if !secret.is_empty() => msg.replace(secret, "[REDACTED]"),
            _ => msg.to_owned(),
        }
    };
    let mut req = HttpRequest::new("GET", url)
        .header("User-Agent", user_agent)
        .header("Accept", "application/json, */*;q=0.8");
    for (k, v) in extra_headers {
        req = req.header(*k, *v);
    }
    let resp = client.request(req).await.map_err(|err| {
        official_error(
            err.kind.as_str(),
            sanitize(&err.message),
            "Check network connectivity, proxy settings, or --base-url",
        )
    })?;
    let body = decode_response_text(&resp);
    if !(200..300).contains(&resp.status) {
        let excerpt: String = body.chars().take(240).collect();
        let kind = classify_status_kind(resp.status, true).as_str();
        return Err(official_error(
            kind,
            sanitize(&format!(
                "Official source returned HTTP {}: {}",
                resp.status,
                excerpt.trim()
            )),
            "Verify the target identifier, API key (if required), or --base-url",
        ));
    }
    let parsed: Value = serde_json::from_str(&body).map_err(|err| {
        official_error(
            "parse",
            sanitize(&format!("Failed to parse JSON response: {err}")),
            "Ensure the endpoint returns valid JSON",
        )
    })?;
    Ok((resp.status, sanitize(&resp.final_url), parsed))
}

struct OfficialDocSpec {
    source_id: &'static str,
    source_label: &'static str,
    title: String,
    language: &'static str,
    source_url: String,
    fetched_url: String,
    status: u16,
    published_at: Option<String>,
    document_id: Option<String>,
    summary_lines: Vec<String>,
    markdown_sections: Vec<(String, String)>,
    tables: Vec<ExtractedTable>,
    records: Value,
    extra_meta: Value,
}

fn build_official_document(spec: OfficialDocSpec, query: Option<&str>) -> (Value, ExtractedPage) {
    let tier_tag = format_md_tier_tag(
        SourceTier::Official,
        &["primary".to_owned(), spec.source_id.to_owned()],
    );

    let mut md_parts: Vec<String> = Vec::new();
    md_parts.push(format!("# {} {}", spec.title, tier_tag));

    let mut prov_items: Vec<String> = Vec::new();
    prov_items.push(format!("Source: {}", spec.source_label));
    if let Some(doc_id) = spec.document_id.as_deref().filter(|s| !s.is_empty()) {
        prov_items.push(format!("ID: {doc_id}"));
    }
    if let Some(pub_date) = spec.published_at.as_deref().filter(|s| !s.is_empty()) {
        prov_items.push(format!("Published: {pub_date}"));
    }
    prov_items.push(format!("URL: {}", spec.source_url));
    md_parts.push(prov_items.join(" | "));

    if !spec.summary_lines.is_empty() {
        md_parts.push(spec.summary_lines.join("\n"));
    }

    let mut headings: Vec<String> = vec![spec.title.clone()];
    let mut paragraphs: Vec<RankedParagraph> = Vec::new();

    for (heading, body) in &spec.markdown_sections {
        headings.push(heading.clone());
        md_parts.push(format!("## {heading}\n\n{body}"));
        if !body.trim().is_empty() {
            paragraphs.push(RankedParagraph {
                index: paragraphs.len(),
                text: format!("{heading}: {}", body.trim()),
                score: 0.0,
            });
        }
    }

    if !spec.tables.is_empty() {
        let table_md = render_tables_markdown(&spec.tables);
        if !table_md.trim().is_empty() {
            for t in &spec.tables {
                if let Some(h) = &t.heading {
                    if !headings.contains(h) {
                        headings.push(h.clone());
                    }
                }
            }
            md_parts.push(table_md.trim().to_owned());
        }
        for table in &spec.tables {
            paragraphs.reserve(table.rows.len());
            for row in &table.rows {
                let mut line = String::with_capacity(96);
                for (k, v) in table.headers.iter().zip(row.iter()) {
                    if v.is_empty() {
                        continue;
                    }
                    if !line.is_empty() {
                        line.push_str("; ");
                    }
                    line.push_str(k);
                    line.push('=');
                    line.push_str(v);
                }
                if !line.is_empty() {
                    paragraphs.push(RankedParagraph {
                        index: paragraphs.len(),
                        text: line,
                        score: 0.0,
                    });
                }
            }
        }
    }

    // Simple deterministic query scoring when --query is supplied (zero-alloc CI scan).
    if let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) {
        let terms: Vec<String> = q
            .split_whitespace()
            .map(|t| t.to_ascii_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        for p in &mut paragraphs {
            let hits = terms
                .iter()
                .filter(|t| contains_ascii_ci(&p.text, t.as_str()))
                .count();
            p.score = hits as f64;
        }
        paragraphs.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.index.cmp(&b.index))
        });
    }

    let markdown = md_parts.join("\n\n");
    let text = markdown.clone();
    let record_count = spec
        .records
        .as_array()
        .map(Vec::len)
        .unwrap_or_else(|| spec.tables.iter().map(|t| t.rows.len()).sum());

    let metadata = Metadata {
        title: Some(spec.title.clone()),
        canonical_url: Some(spec.source_url.clone()),
        description: spec.summary_lines.first().cloned(),
        author: Some(spec.source_label.to_owned()),
        published_at: spec.published_at.clone(),
        modified_at: None,
        language: Some(spec.language.to_owned()),
        ..Metadata::default()
    };

    let char_count = text.chars().count();
    let page = ExtractedPage {
        metadata: metadata.clone(),
        html: String::new(),
        markdown: markdown.clone(),
        text: text.clone(),
        headings: headings.clone(),
        paragraphs: paragraphs.clone(),
        stats: rustscrapling_extract::ExtractionStats {
            page_chars: char_count,
            extracted_chars: char_count,
            retained_ratio: 1.0,
            discarded_ratio: 0.0,
            used_full_page_fallback: false,
            removed_chrome_blocks: 0,
            removed_chrome_reasons: Vec::new(),
        },
        structured: None,
    };

    let document = json!({
        "schema_version": 1,
        "url": spec.source_url,
        "fetched_url": spec.fetched_url,
        "status": spec.status,
        "tier": "http",
        "protocol": "HTTP/1.1",
        "source_tier": SourceTier::Official.as_str(),
        "source_role": SourceTier::Primary.as_str(),
        "source_tiers": [SourceTier::Official.as_str(), SourceTier::Primary.as_str()],
        "official": {
            "source": spec.source_id,
            "source_label": spec.source_label,
            "source_tier": SourceTier::Official.as_str(),
            "source_role": SourceTier::Primary.as_str(),
            "published_at": spec.published_at,
            "document_id": spec.document_id,
            "source_url": spec.source_url,
            "fetched_url": spec.fetched_url,
            "record_count": record_count,
            "details": spec.extra_meta,
        },
        "metadata": metadata,
        "headings": headings,
        "paragraphs": paragraphs,
        "tables": spec.tables,
        "records": spec.records,
        "content": {
            "html": "",
            "text": text,
            "markdown": markdown,
        },
        "truncated": false,
    });

    (document, page)
}

// ---------------------------------------------------------------------------
// 1. SEC EDGAR Adapter
// ---------------------------------------------------------------------------

/// Normalize a numeric CIK string to 10 zero-padded digits.
pub fn normalize_cik(raw: &str) -> Option<String> {
    let trimmed = raw
        .trim()
        .trim_start_matches("CIK")
        .trim_start_matches("cik");
    if !trimmed.is_empty() && trimmed.len() <= 10 && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        Some(format!("{trimmed:0>10}"))
    } else {
        None
    }
}

/// Zero-allocation ASCII case-insensitive substring check (`needle_lower` must be lowercase ASCII).
#[inline]
fn contains_ascii_ci(haystack: &str, needle_lower: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() {
        return true;
    }
    if n.len() > h.len() {
        return false;
    }
    let first_lo = n[0];
    let first_hi = first_lo.to_ascii_uppercase();
    let last_start = h.len() - n.len();
    let mut i = 0usize;
    if first_lo != first_hi {
        while i <= last_start {
            let Some(rel) = h[i..=last_start]
                .iter()
                .position(|&b| (b | 0x20) == first_lo)
            else {
                return false;
            };
            let pos = i + rel;
            if h[pos..pos + n.len()].eq_ignore_ascii_case(n) {
                return true;
            }
            i = pos + 1;
        }
    } else {
        while i <= last_start {
            let Some(rel) = h[i..=last_start].iter().position(|&b| b == first_lo) else {
                return false;
            };
            let pos = i + rel;
            if h[pos..pos + n.len()].eq_ignore_ascii_case(n) {
                return true;
            }
            i = pos + 1;
        }
    }
    false
}

fn match_ticker_entry(entry: &Value, needle: &str) -> Option<(String, String)> {
    let entry_ticker = entry
        .get("ticker")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !entry_ticker.eq_ignore_ascii_case(needle) {
        return None;
    }
    let cik10 = match entry.get("cik_str") {
        Some(Value::Number(n)) => normalize_cik(&n.to_string())?,
        Some(Value::String(s)) => normalize_cik(s)?,
        _ => return None,
    };
    let title = entry
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    Some((cik10, title))
}

fn lookup_cik_in_tickers_json(tickers_json: &Value, ticker: &str) -> Option<(String, String)> {
    let needle = ticker.trim();
    match tickers_json {
        Value::Object(map) => map
            .values()
            .find_map(|entry| match_ticker_entry(entry, needle)),
        Value::Array(arr) => arr
            .iter()
            .find_map(|entry| match_ticker_entry(entry, needle)),
        _ => None,
    }
}

async fn run_edgar(
    client: &HttpClient,
    args: &EdgarArgs,
    common: &OfficialCommonArgs,
) -> Result<(Value, ExtractedPage), String> {
    let data_base = resolve_base_url(
        common.base_url.as_deref(),
        EDGAR_BASE_URL_ENV,
        DEFAULT_EDGAR_BASE_URL,
    );
    let www_base = args
        .www_base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_owned())
        .or_else(|| {
            common
                .base_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.trim_end_matches('/').to_owned())
        })
        .unwrap_or_else(|| {
            resolve_base_url(None, EDGAR_WWW_BASE_URL_ENV, DEFAULT_EDGAR_WWW_BASE_URL)
        });
    let ua = args
        .user_agent
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            std::env::var(SEC_USER_AGENT_ENV)
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| DEFAULT_SEC_USER_AGENT.to_owned());

    let cik10 = match normalize_cik(&args.target) {
        Some(cik) => cik,
        None => {
            let tickers_url = format!("{www_base}/files/company_tickers.json");
            let (_, _, tickers_json) = http_get_json(client, &tickers_url, &ua, &[], None).await?;
            let (cik, _) =
                lookup_cik_in_tickers_json(&tickers_json, &args.target).ok_or_else(|| {
                    official_error(
                        "not_found",
                        format!("Could not resolve SEC ticker '{}' to a CIK", args.target),
                        "Pass a valid 10-digit CIK (e.g. 0000320193) or listed stock ticker",
                    )
                })?;
            cik
        }
    };
    let cik_int = cik10.trim_start_matches('0');
    let cik_int = if cik_int.is_empty() { "0" } else { cik_int };

    let want_facts = args.facts || args.concept.is_some();
    if want_facts {
        let facts_url = format!("{data_base}/api/xbrl/companyfacts/CIK{cik10}.json");
        let (status, fetched_url, payload) =
            http_get_json(client, &facts_url, &ua, &[], None).await?;
        let entity_name = payload
            .get("entityName")
            .and_then(Value::as_str)
            .unwrap_or(&cik10)
            .to_owned();
        let concept_filter = args.concept.as_deref().map(|s| s.to_ascii_lowercase());
        let form_filters: Vec<String> = args
            .form
            .as_deref()
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_ascii_uppercase())
            .filter(|s| !s.is_empty())
            .collect();

        let cap = args.limit.min(256);
        let mut rows: Vec<Vec<String>> = Vec::with_capacity(cap);
        let mut records: Vec<Value> = Vec::with_capacity(cap);
        let mut latest_date: Option<String> = None;
        let mut first_accn: Option<String> = None;

        if let Some(taxonomies) = payload.get("facts").and_then(Value::as_object) {
            'outer: for (taxonomy, concepts_val) in taxonomies {
                let Some(concepts) = concepts_val.as_object() else {
                    continue;
                };
                for (concept_name, concept_obj) in concepts {
                    let label = concept_obj
                        .get("label")
                        .and_then(Value::as_str)
                        .unwrap_or(concept_name);
                    if let Some(needle) = &concept_filter {
                        if !contains_ascii_ci(concept_name, needle)
                            && !contains_ascii_ci(label, needle)
                        {
                            continue;
                        }
                    }
                    let Some(units) = concept_obj.get("units").and_then(Value::as_object) else {
                        continue;
                    };
                    for (unit_name, items_val) in units {
                        let Some(items) = items_val.as_array() else {
                            continue;
                        };
                        // Iterate newest-first (EDGAR lists facts chronologically).
                        for item in items.iter().rev() {
                            let form = item.get("form").and_then(Value::as_str).unwrap_or_default();
                            if !form_filters.is_empty()
                                && !form_filters.iter().any(|f| f.eq_ignore_ascii_case(form))
                            {
                                continue;
                            }
                            let val_str = match item.get("val") {
                                Some(Value::Number(n)) => n.to_string(),
                                Some(Value::String(s)) => s.clone(),
                                _ => String::new(),
                            };
                            let end = item.get("end").and_then(Value::as_str).unwrap_or_default();
                            let filed = item
                                .get("filed")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            let fy = item
                                .get("fy")
                                .and_then(Value::as_i64)
                                .map(|n| n.to_string())
                                .unwrap_or_default();
                            let fp = item.get("fp").and_then(Value::as_str).unwrap_or_default();
                            let accn = item.get("accn").and_then(Value::as_str).unwrap_or_default();
                            if latest_date.is_none() && !filed.is_empty() {
                                latest_date = Some(filed.to_owned());
                            }
                            if first_accn.is_none() && !accn.is_empty() {
                                first_accn = Some(accn.to_owned());
                            }
                            rows.push(vec![
                                taxonomy.clone(),
                                concept_name.clone(),
                                unit_name.clone(),
                                val_str.clone(),
                                end.to_owned(),
                                form.to_owned(),
                                fy.clone(),
                                fp.to_owned(),
                                filed.to_owned(),
                            ]);
                            records.push(json!({
                                "taxonomy": taxonomy,
                                "concept": concept_name,
                                "label": label,
                                "unit": unit_name,
                                "value": item.get("val").cloned().unwrap_or(Value::Null),
                                "end_date": end,
                                "form": form,
                                "fy": fy,
                                "fp": fp,
                                "filed": filed,
                                "accession_number": accn,
                            }));
                            if rows.len() >= args.limit {
                                break 'outer;
                            }
                        }
                    }
                }
            }
        }

        let table = build_extracted_table(
            1,
            TableKind::HtmlTable,
            Some("XBRL Company Facts".to_owned()),
            Some(format!("{entity_name} (CIK {cik10})")),
            None,
            None,
            None,
            vec![
                "taxonomy".into(),
                "concept".into(),
                "unit".into(),
                "value".into(),
                "end_date".into(),
                "form".into(),
                "fy".into(),
                "fp".into(),
                "filed".into(),
            ],
            rows,
        );

        let canonical_url =
            format!("{DEFAULT_EDGAR_BASE_URL}/api/xbrl/companyfacts/CIK{cik10}.json");
        return Ok(build_official_document(
            OfficialDocSpec {
                source_id: "sec_edgar",
                source_label: "SEC EDGAR",
                title: format!("{entity_name} — SEC EDGAR XBRL Facts (CIK {cik10})"),
                language: "en",
                source_url: canonical_url,
                fetched_url,
                status,
                published_at: latest_date,
                document_id: first_accn.or_else(|| Some(format!("CIK{cik10}"))),
                summary_lines: vec![format!(
                    "Entity: {entity_name} | CIK: {cik10} | Facts returned: {}",
                    records.len()
                )],
                markdown_sections: Vec::new(),
                tables: vec![table],
                records: Value::Array(records),
                extra_meta: json!({
                    "cik": cik10,
                    "entity_name": entity_name,
                    "mode": "company_facts",
                }),
            },
            common.query.as_deref(),
        ));
    }

    let sub_url = format!("{data_base}/submissions/CIK{cik10}.json");
    let (status, fetched_url, payload) = http_get_json(client, &sub_url, &ua, &[], None).await?;
    let entity_name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(&cik10)
        .to_owned();
    let tickers: Vec<String> = payload
        .get("tickers")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let sic_desc = payload
        .get("sicDescription")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    let form_filters: Vec<String> = args
        .form
        .as_deref()
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty())
        .collect();

    let recent = payload.pointer("/filings/recent");
    fn recent_col<'a>(recent: Option<&'a Value>, name: &str) -> &'a [Value] {
        recent
            .and_then(|r| r.get(name))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
    fn col_str(arr: &[Value], idx: usize) -> &str {
        arr.get(idx).and_then(Value::as_str).unwrap_or_default()
    }
    let forms = recent_col(recent, "form");
    let filing_dates = recent_col(recent, "filingDate");
    let report_dates = recent_col(recent, "reportDate");
    let accns = recent_col(recent, "accessionNumber");
    let primary_docs = recent_col(recent, "primaryDocument");
    let primary_descs = recent_col(recent, "primaryDocDescription");

    let cap = args.limit.min(forms.len());
    let mut rows: Vec<Vec<String>> = Vec::with_capacity(cap);
    let mut records: Vec<Value> = Vec::with_capacity(cap);
    let mut latest_filing_date: Option<String> = None;
    let mut latest_accn: Option<String> = None;

    for i in 0..forms.len() {
        let form = col_str(forms, i);
        if !form_filters.is_empty() && !form_filters.iter().any(|f| f.eq_ignore_ascii_case(form)) {
            continue;
        }
        let filing_date = col_str(filing_dates, i);
        let report_date = col_str(report_dates, i);
        let accn = col_str(accns, i);
        let primary_doc = col_str(primary_docs, i);
        let desc = col_str(primary_descs, i);
        let accn_nodash = accn.replace('-', "");
        let doc_url = if !accn_nodash.is_empty() && !primary_doc.is_empty() {
            format!("{DEFAULT_EDGAR_WWW_BASE_URL}/Archives/edgar/data/{cik_int}/{accn_nodash}/{primary_doc}")
        } else {
            String::new()
        };
        if latest_filing_date.is_none() && !filing_date.is_empty() {
            latest_filing_date = Some(filing_date.to_owned());
        }
        if latest_accn.is_none() && !accn.is_empty() {
            latest_accn = Some(accn.to_owned());
        }
        rows.push(vec![
            form.to_owned(),
            filing_date.to_owned(),
            report_date.to_owned(),
            accn.to_owned(),
            desc.to_owned(),
            doc_url.clone(),
        ]);
        records.push(json!({
            "form": form,
            "filing_date": filing_date,
            "report_date": report_date,
            "accession_number": accn,
            "primary_document": primary_doc,
            "description": desc,
            "document_url": doc_url,
        }));
        if rows.len() >= args.limit {
            break;
        }
    }

    let table = build_extracted_table(
        1,
        TableKind::HtmlTable,
        Some("Recent SEC Filings".to_owned()),
        Some(format!("{entity_name} (CIK {cik10})")),
        None,
        None,
        None,
        vec![
            "form".into(),
            "filing_date".into(),
            "report_date".into(),
            "accession_number".into(),
            "description".into(),
            "document_url".into(),
        ],
        rows,
    );

    let mut summary = vec![format!(
        "Entity: {entity_name} | CIK: {cik10}{}",
        if tickers.is_empty() {
            String::new()
        } else {
            format!(" | Tickers: {}", tickers.join(", "))
        }
    )];
    if !sic_desc.is_empty() {
        summary.push(format!("Industry: {sic_desc}"));
    }

    let canonical_url = format!("{DEFAULT_EDGAR_WWW_BASE_URL}/edgar/browse/?CIK={cik10}");
    Ok(build_official_document(
        OfficialDocSpec {
            source_id: "sec_edgar",
            source_label: "SEC EDGAR",
            title: format!("{entity_name} — SEC EDGAR Filings (CIK {cik10})"),
            language: "en",
            source_url: canonical_url,
            fetched_url,
            status,
            published_at: latest_filing_date,
            document_id: latest_accn.or_else(|| Some(format!("CIK{cik10}"))),
            summary_lines: summary,
            markdown_sections: Vec::new(),
            tables: vec![table],
            records: Value::Array(records),
            extra_meta: json!({
                "cik": cik10,
                "entity_name": entity_name,
                "tickers": tickers,
                "sic_description": sic_desc,
                "mode": "submissions",
            }),
        },
        common.query.as_deref(),
    ))
}

// ---------------------------------------------------------------------------
// 2. Japan e-Gov Law API v2 Adapter
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct EgovArticle {
    num: String,
    caption: String,
    title: String,
    body: String,
}

fn collect_egov_text(node: &Value, out: &mut String) {
    match node {
        Value::String(s) => out.push_str(s),
        Value::Array(arr) => {
            for child in arr {
                collect_egov_text(child, out);
            }
        }
        Value::Object(map) => {
            if let Some(children) = map.get("children") {
                collect_egov_text(children, out);
            }
        }
        _ => {}
    }
}

fn extract_egov_articles(node: &Value, out: &mut Vec<EgovArticle>) {
    match node {
        Value::Array(arr) => {
            for item in arr {
                extract_egov_articles(item, out);
            }
        }
        Value::Object(map) => {
            let tag = map.get("tag").and_then(Value::as_str).unwrap_or_default();
            if tag == "Article" {
                let num = node
                    .pointer("/attr/Num")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let mut caption = String::new();
                let mut title = String::new();
                let mut body = String::new();
                let mut scratch = String::new();
                if let Some(children) = map.get("children").and_then(Value::as_array) {
                    for child in children {
                        let ctag = child.get("tag").and_then(Value::as_str).unwrap_or_default();
                        match ctag {
                            "ArticleCaption" => collect_egov_text(child, &mut caption),
                            "ArticleTitle" => collect_egov_text(child, &mut title),
                            _ => {
                                scratch.clear();
                                collect_egov_text(child, &mut scratch);
                                let cleaned = scratch.trim();
                                if !cleaned.is_empty() {
                                    if !body.is_empty() {
                                        body.push('\n');
                                    }
                                    body.push_str(cleaned);
                                }
                            }
                        }
                    }
                }
                out.push(EgovArticle {
                    num,
                    caption: caption.trim().to_owned(),
                    title: title.trim().to_owned(),
                    body,
                });
                return;
            }
            if let Some(children) = map.get("children") {
                extract_egov_articles(children, out);
            }
        }
        _ => {}
    }
}

async fn run_egov(
    client: &HttpClient,
    args: &EgovArgs,
    common: &OfficialCommonArgs,
) -> Result<(Value, ExtractedPage), String> {
    let base = resolve_base_url(
        common.base_url.as_deref(),
        EGOV_BASE_URL_ENV,
        DEFAULT_EGOV_BASE_URL,
    );

    if let Some(keyword) = args
        .search
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let mut url = Url::parse(&format!("{base}/api/2/laws")).map_err(|e| {
            official_error(
                "invalid_request",
                format!("Invalid e-Gov base URL: {e}"),
                "Check --base-url or RUSTSCRAPLING_EGOV_BASE_URL",
            )
        })?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("law_title", keyword);
            pairs.append_pair("limit", &args.limit.to_string());
            if let Some(lt) = args.law_type.as_deref().filter(|s| !s.is_empty()) {
                pairs.append_pair("law_type", lt);
            }
        }
        let (status, fetched_url, payload) =
            http_get_json(client, url.as_str(), DEFAULT_USER_AGENT, &[], None).await?;
        let laws: &[Value] = payload
            .get("laws")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let cap = args.limit.min(laws.len());
        let mut rows: Vec<Vec<String>> = Vec::with_capacity(cap);
        let mut records: Vec<Value> = Vec::with_capacity(cap);
        let mut first_date: Option<String> = None;
        let mut first_law_num: Option<String> = None;

        for item in laws.iter().take(args.limit) {
            let info = item.get("law_info").unwrap_or(&Value::Null);
            let rev = item.get("revision_info").unwrap_or(&Value::Null);
            let law_id = info
                .get("law_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let law_num = info
                .get("law_num")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let law_type = info
                .get("law_type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let promulgation = info
                .get("promulgation_date")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let title = rev
                .get("law_title")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let canonical = format!("{DEFAULT_EGOV_BASE_URL}/law/{law_id}");

            if first_date.is_none() && !promulgation.is_empty() {
                first_date = Some(promulgation.to_owned());
            }
            if first_law_num.is_none() && !law_num.is_empty() {
                first_law_num = Some(law_num.to_owned());
            }

            rows.push(vec![
                law_id.to_owned(),
                law_num.to_owned(),
                title.to_owned(),
                law_type.to_owned(),
                promulgation.to_owned(),
                canonical.clone(),
            ]);
            records.push(json!({
                "law_id": law_id,
                "law_num": law_num,
                "law_title": title,
                "law_type": law_type,
                "promulgation_date": promulgation,
                "source_url": canonical,
            }));
        }

        let table = build_extracted_table(
            1,
            TableKind::HtmlTable,
            Some("e-Gov Law Search Results".to_owned()),
            Some(format!("Query: {keyword}")),
            None,
            None,
            None,
            vec![
                "law_id".into(),
                "law_num".into(),
                "law_title".into(),
                "law_type".into(),
                "promulgation_date".into(),
                "source_url".into(),
            ],
            rows,
        );

        let canonical_url = format!("{DEFAULT_EGOV_BASE_URL}/api/2/laws");
        return Ok(build_official_document(
            OfficialDocSpec {
                source_id: "egov_law",
                source_label: "Japan e-Gov Law API",
                title: format!("e-Gov 法令検索: {keyword}"),
                language: "ja",
                source_url: canonical_url,
                fetched_url,
                status,
                published_at: first_date,
                document_id: first_law_num,
                summary_lines: vec![format!("Matched laws: {}", records.len())],
                markdown_sections: Vec::new(),
                tables: vec![table],
                records: Value::Array(records),
                extra_meta: json!({
                    "mode": "search",
                    "keyword": keyword,
                    "total_count": payload.get("total_count").cloned().unwrap_or(Value::Null),
                }),
            },
            common.query.as_deref(),
        ));
    }

    let law_id = args
        .law_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            official_error(
                "invalid_arguments",
                "Specify either a <LAW_ID> or --search <KEYWORD> for `rscr official egov`",
                "Example: `rscr official egov --search 個人情報保護法` or `rscr official egov 415AC0000000057`",
            )
        })?;

    let req_url = format!("{base}/api/2/law_data/{law_id}");
    let (status, fetched_url, payload) =
        http_get_json(client, &req_url, DEFAULT_USER_AGENT, &[], None).await?;

    let info = payload.get("law_info").unwrap_or(&Value::Null);
    let rev = payload.get("revision_info").unwrap_or(&Value::Null);
    let law_num = info
        .get("law_num")
        .and_then(Value::as_str)
        .unwrap_or(law_id)
        .to_owned();
    let law_title = rev
        .get("law_title")
        .and_then(Value::as_str)
        .unwrap_or(&law_num)
        .to_owned();
    let promulgation = info
        .get("promulgation_date")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let enforcement = rev
        .get("amendment_enforcement_date")
        .and_then(Value::as_str)
        .map(str::to_owned);

    let mut all_articles = Vec::new();
    if let Some(tree) = payload.get("law_full_text") {
        extract_egov_articles(tree, &mut all_articles);
    }

    let article_filter = args
        .article
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let filtered: Vec<EgovArticle> = all_articles
        .into_iter()
        .filter(|art| match article_filter {
            None => true,
            Some(f) => {
                art.num.eq_ignore_ascii_case(f) || art.title.contains(f) || art.caption.contains(f)
            }
        })
        .take(args.limit)
        .collect();

    let mut sections: Vec<(String, String)> = Vec::new();
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut records: Vec<Value> = Vec::new();

    for art in &filtered {
        let heading = match (art.title.is_empty(), art.caption.is_empty()) {
            (false, false) => format!("{} {}", art.title, art.caption),
            (false, true) => art.title.clone(),
            (true, false) => format!("第{}条 {}", art.num, art.caption),
            (true, true) => format!("第{}条", art.num),
        };
        sections.push((heading.clone(), art.body.clone()));
        rows.push(vec![
            art.num.clone(),
            art.title.clone(),
            art.caption.clone(),
            art.body.replace('\n', " "),
        ]);
        records.push(json!({
            "article_num": art.num,
            "title": art.title,
            "caption": art.caption,
            "text": art.body,
        }));
    }

    let table = build_extracted_table(
        1,
        TableKind::HtmlTable,
        Some("Law Articles".to_owned()),
        Some(format!("{law_title} ({law_num})")),
        None,
        None,
        None,
        vec![
            "article_num".into(),
            "title".into(),
            "caption".into(),
            "text".into(),
        ],
        rows,
    );

    let canonical_url = format!("{DEFAULT_EGOV_BASE_URL}/law/{law_id}");
    Ok(build_official_document(
        OfficialDocSpec {
            source_id: "egov_law",
            source_label: "Japan e-Gov Law API",
            title: format!("{law_title} ({law_num})"),
            language: "ja",
            source_url: canonical_url,
            fetched_url,
            status,
            published_at: promulgation.clone().or(enforcement.clone()),
            document_id: Some(law_num.clone()),
            summary_lines: vec![format!(
                "Law ID: {law_id} | Law Number: {law_num} | Articles returned: {}",
                records.len()
            )],
            markdown_sections: sections,
            tables: vec![table],
            records: Value::Array(records),
            extra_meta: json!({
                "mode": "law_data",
                "law_id": law_id,
                "law_num": law_num,
                "promulgation_date": promulgation,
                "enforcement_date": enforcement,
            }),
        },
        common.query.as_deref(),
    ))
}

// ---------------------------------------------------------------------------
// 3. World Bank Open Data API v2 Adapter
// ---------------------------------------------------------------------------

async fn run_worldbank(
    client: &HttpClient,
    args: &WorldBankArgs,
    common: &OfficialCommonArgs,
) -> Result<(Value, ExtractedPage), String> {
    let base = resolve_base_url(
        common.base_url.as_deref(),
        WORLDBANK_BASE_URL_ENV,
        DEFAULT_WORLDBANK_BASE_URL,
    );

    if let Some(keyword) = args
        .search
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let mut url = Url::parse(&format!("{base}/v2/indicator")).map_err(|e| {
            official_error(
                "invalid_request",
                format!("Invalid World Bank base URL: {e}"),
                "Check --base-url or RUSTSCRAPLING_WORLDBANK_BASE_URL",
            )
        })?;
        url.query_pairs_mut()
            .append_pair("format", "json")
            .append_pair("per_page", &args.per_page.to_string());
        let (status, fetched_url, payload) =
            http_get_json(client, url.as_str(), DEFAULT_USER_AGENT, &[], None).await?;
        let data_rows: &[Value] = payload
            .as_array()
            .and_then(|arr| arr.get(1))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let needle = keyword.to_ascii_lowercase();
        let cap = args.per_page.min(data_rows.len());
        let mut rows: Vec<Vec<String>> = Vec::with_capacity(cap);
        let mut records: Vec<Value> = Vec::with_capacity(cap);
        for item in data_rows {
            let id = item.get("id").and_then(Value::as_str).unwrap_or_default();
            let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
            let note = item
                .get("sourceNote")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let org = item
                .get("sourceOrganization")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !contains_ascii_ci(id, &needle)
                && !contains_ascii_ci(name, &needle)
                && !contains_ascii_ci(note, &needle)
            {
                continue;
            }
            rows.push(vec![
                id.to_owned(),
                name.to_owned(),
                org.to_owned(),
                format!("https://data.worldbank.org/indicator/{id}"),
            ]);
            records.push(json!({
                "indicator_id": id,
                "name": name,
                "source_organization": org,
                "source_url": format!("https://data.worldbank.org/indicator/{id}"),
            }));
            if rows.len() >= args.per_page {
                break;
            }
        }
        let table = build_extracted_table(
            1,
            TableKind::HtmlTable,
            Some("World Bank Indicators".to_owned()),
            Some(format!("Search: {keyword}")),
            None,
            None,
            None,
            vec![
                "indicator_id".into(),
                "name".into(),
                "source_organization".into(),
                "source_url".into(),
            ],
            rows,
        );
        return Ok(build_official_document(
            OfficialDocSpec {
                source_id: "world_bank",
                source_label: "World Bank Open Data",
                title: format!("World Bank Indicators — Search: {keyword}"),
                language: "en",
                source_url: "https://data.worldbank.org/indicator".to_owned(),
                fetched_url,
                status,
                published_at: None,
                document_id: None,
                summary_lines: vec![format!("Matching indicators: {}", records.len())],
                markdown_sections: Vec::new(),
                tables: vec![table],
                records: Value::Array(records),
                extra_meta: json!({ "mode": "indicator_search", "keyword": keyword }),
            },
            common.query.as_deref(),
        ));
    }

    let indicator = args
        .indicator
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            official_error(
                "invalid_arguments",
                "Specify an <INDICATOR> code or --search <KEYWORD> for `rscr official worldbank`",
                "Example: `rscr official worldbank NY.GDP.MKTP.CD --country JPN;USA --date 2020:2024`",
            )
        })?;
    let country_param = args.country.trim().replace(',', ";");
    let mut url = Url::parse(&format!(
        "{base}/v2/country/{country_param}/indicator/{indicator}"
    ))
    .map_err(|e| {
        official_error(
            "invalid_request",
            format!("Invalid World Bank URL: {e}"),
            "Check indicator code, --country, and --base-url",
        )
    })?;
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("format", "json");
        pairs.append_pair("per_page", &args.per_page.to_string());
        if let Some(date) = args
            .date
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            pairs.append_pair("date", date);
        }
    }

    let (status, fetched_url, payload) =
        http_get_json(client, url.as_str(), DEFAULT_USER_AGENT, &[], None).await?;

    // World Bank returns [{"message": [{"id": "...", "value": "..."}]}] on logical errors.
    if let Some(msg) = payload
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|first| first.get("message"))
        .and_then(Value::as_array)
        .and_then(|msgs| msgs.first())
    {
        let detail = msg
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or("World Bank API error");
        return Err(official_error(
            "invalid_request",
            detail,
            "Verify the indicator code and ISO country codes",
        ));
    }

    let meta = payload
        .as_array()
        .and_then(|arr| arr.first())
        .cloned()
        .unwrap_or(Value::Null);
    let last_updated = meta
        .get("lastupdated")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let data_rows: &[Value] = payload
        .as_array()
        .and_then(|arr| arr.get(1))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut indicator_name = indicator.to_owned();
    let mut rows: Vec<Vec<String>> = Vec::with_capacity(data_rows.len());
    let mut records: Vec<Value> = Vec::with_capacity(data_rows.len());
    let mut latest_year: Option<String> = None;

    for item in data_rows {
        if let Some(name) = item.pointer("/indicator/value").and_then(Value::as_str) {
            if !name.is_empty() {
                indicator_name = name.to_owned();
            }
        }
        let val = item.get("value").cloned().unwrap_or(Value::Null);
        if val.is_null() && !args.include_null {
            continue;
        }
        let country_name = item
            .pointer("/country/value")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let iso3 = item
            .get("countryiso3code")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| item.pointer("/country/id").and_then(Value::as_str))
            .unwrap_or_default();
        let year = item.get("date").and_then(Value::as_str).unwrap_or_default();
        let val_str = match &val {
            Value::Null => String::new(),
            Value::Number(n) => n.to_string(),
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        if latest_year.is_none() && !year.is_empty() {
            latest_year = Some(year.to_owned());
        }
        rows.push(vec![
            country_name.to_owned(),
            iso3.to_owned(),
            year.to_owned(),
            val_str,
            indicator.to_owned(),
        ]);
        records.push(json!({
            "country": country_name,
            "country_iso3": iso3,
            "year": year,
            "value": val,
            "indicator_id": indicator,
            "indicator_name": indicator_name,
        }));
    }

    let table = build_extracted_table(
        1,
        TableKind::HtmlTable,
        Some(indicator_name.clone()),
        Some(format!("Indicator: {indicator} | Country: {country_param}")),
        None,
        None,
        None,
        vec![
            "country".into(),
            "country_iso3".into(),
            "year".into(),
            "value".into(),
            "indicator_id".into(),
        ],
        rows,
    );

    let canonical_url = format!("https://data.worldbank.org/indicator/{indicator}");
    Ok(build_official_document(
        OfficialDocSpec {
            source_id: "world_bank",
            source_label: "World Bank Open Data",
            title: format!("{indicator_name} ({indicator})"),
            language: "en",
            source_url: canonical_url,
            fetched_url,
            status,
            published_at: last_updated.or(latest_year),
            document_id: Some(indicator.to_owned()),
            summary_lines: vec![format!(
                "Indicator: {indicator} | Countries: {country_param} | Observations: {}",
                records.len()
            )],
            markdown_sections: Vec::new(),
            tables: vec![table],
            records: Value::Array(records),
            extra_meta: json!({
                "indicator_id": indicator,
                "indicator_name": indicator_name,
                "country": country_param,
                "meta": meta,
            }),
        },
        common.query.as_deref(),
    ))
}

// ---------------------------------------------------------------------------
// 4. Japan FSA EDINET API v2 Adapter (Opt-in API Key)
// ---------------------------------------------------------------------------

fn parse_json_status_code(val: Option<&Value>) -> Option<u16> {
    match val {
        Some(Value::Number(n)) => n.as_u64().and_then(|v| u16::try_from(v).ok()),
        Some(Value::String(s)) => s.trim().parse::<u16>().ok(),
        _ => None,
    }
}

fn check_edinet_payload_status(payload: &Value, api_key: &str) -> Result<(), String> {
    let code = parse_json_status_code(payload.get("statusCode"))
        .or_else(|| parse_json_status_code(payload.pointer("/metadata/status")));
    let Some(code) = code else {
        return Ok(());
    };
    if (200..300).contains(&code) {
        return Ok(());
    }
    let raw_msg = payload
        .get("message")
        .or_else(|| payload.pointer("/metadata/message"))
        .and_then(Value::as_str)
        .unwrap_or("EDINET API returned an error");
    let msg = if api_key.is_empty() {
        raw_msg.to_owned()
    } else {
        raw_msg.replace(api_key, "[REDACTED]")
    };
    let (kind, hint) = match code {
        401 | 403 => (
            SourceErrorKind::AuthRequired.as_str(),
            "Verify your EDINET Subscription-Key (--api-key / EDINET_API_KEY / --vault)",
        ),
        400 => (
            SourceErrorKind::InvalidRequest.as_str(),
            "Verify --date (YYYY-MM-DD) and query parameters",
        ),
        other => (
            classify_status_kind(other, true).as_str(),
            "Check EDINET API status and parameters",
        ),
    };
    Err(official_error(
        kind,
        format!("EDINET API error (status {code}): {msg}"),
        hint,
    ))
}

async fn run_edinet(
    client: &HttpClient,
    args: &EdinetArgs,
    common: &OfficialCommonArgs,
) -> Result<(Value, ExtractedPage), String> {
    let base = resolve_base_url(
        common.base_url.as_deref(),
        EDINET_BASE_URL_ENV,
        DEFAULT_EDINET_BASE_URL,
    );
    let api_key = resolve_opt_in_secret(
        args.api_key.as_deref(),
        EDINET_API_KEY_ENV,
        args.vault.as_ref(),
        args.vault_passphrase.as_deref(),
        "edinet",
        "api_key",
        &base,
    )?;

    let mut url = Url::parse(&format!("{base}/api/v2/documents.json")).map_err(|e| {
        official_error(
            "invalid_request",
            format!("Invalid EDINET base URL: {e}"),
            "Check --base-url or RUSTSCRAPLING_EDINET_BASE_URL",
        )
    })?;
    url.query_pairs_mut()
        .append_pair("date", args.date.trim())
        .append_pair("type", "2");

    let (status, fetched_url, payload) = http_get_json(
        client,
        url.as_str(),
        DEFAULT_USER_AGENT,
        &[("Ocp-Apim-Subscription-Key", api_key.as_str())],
        Some(&api_key),
    )
    .await?;

    check_edinet_payload_status(&payload, &api_key)?;

    let results: &[Value] = payload
        .get("results")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let doc_type_filter = args
        .doc_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let filer_filter = args
        .filer
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let cap = args.limit.min(results.len());
    let mut rows: Vec<Vec<String>> = Vec::with_capacity(cap);
    let mut records: Vec<Value> = Vec::with_capacity(cap);
    let mut first_doc_id: Option<String> = None;

    for item in results {
        let doc_id = item
            .get("docID")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let edinet_code = item
            .get("edinetCode")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let sec_code = item
            .get("secCode")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let filer_name = item
            .get("filerName")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let doc_type = item
            .get("docTypeCode")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let desc = item
            .get("docDescription")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let submitted = item
            .get("submitDateTime")
            .and_then(Value::as_str)
            .unwrap_or_default();

        if let Some(dt) = doc_type_filter {
            if doc_type != dt {
                continue;
            }
        }
        if let Some(needle) = &filer_filter {
            if !contains_ascii_ci(filer_name, needle) && !contains_ascii_ci(edinet_code, needle) {
                continue;
            }
        }
        if first_doc_id.is_none() && !doc_id.is_empty() {
            first_doc_id = Some(doc_id.to_owned());
        }
        rows.push(vec![
            doc_id.to_owned(),
            edinet_code.to_owned(),
            sec_code.to_owned(),
            filer_name.to_owned(),
            doc_type.to_owned(),
            desc.to_owned(),
            submitted.to_owned(),
        ]);
        records.push(json!({
            "doc_id": doc_id,
            "edinet_code": edinet_code,
            "sec_code": sec_code,
            "filer_name": filer_name,
            "doc_type_code": doc_type,
            "doc_description": desc,
            "submit_date_time": submitted,
        }));
        if rows.len() >= args.limit {
            break;
        }
    }

    let table = build_extracted_table(
        1,
        TableKind::HtmlTable,
        Some(format!("EDINET Filings ({})", args.date)),
        None,
        None,
        None,
        None,
        vec![
            "doc_id".into(),
            "edinet_code".into(),
            "sec_code".into(),
            "filer_name".into(),
            "doc_type_code".into(),
            "doc_description".into(),
            "submit_date_time".into(),
        ],
        rows,
    );

    let canonical_url = format!(
        "{DEFAULT_EDINET_BASE_URL}/api/v2/documents.json?date={}",
        args.date
    );
    Ok(build_official_document(
        OfficialDocSpec {
            source_id: "edinet",
            source_label: "Japan FSA EDINET",
            title: format!("EDINET 提出書類一覧 ({})", args.date),
            language: "ja",
            source_url: canonical_url,
            fetched_url,
            status,
            published_at: Some(args.date.clone()),
            document_id: first_doc_id.or_else(|| Some(args.date.clone())),
            summary_lines: vec![format!(
                "Date: {} | Filings returned: {}",
                args.date,
                records.len()
            )],
            markdown_sections: Vec::new(),
            tables: vec![table],
            records: Value::Array(records),
            extra_meta: json!({
                "date": args.date,
                "doc_type_filter": args.doc_type,
            }),
        },
        common.query.as_deref(),
    ))
}

// ---------------------------------------------------------------------------
// 5. Japan e-Stat API v3 Adapter (Opt-in App ID)
// ---------------------------------------------------------------------------

fn estat_text(val: Option<&Value>) -> String {
    match val {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Object(map)) => map
            .get("$")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        _ => String::new(),
    }
}

fn check_estat_result_status(
    payload: &Value,
    result_pointer: &str,
    allow_empty: bool,
    app_id: &str,
) -> Result<(), String> {
    let Some(result) = payload.pointer(result_pointer) else {
        return Ok(());
    };
    let Some(code) = parse_json_status_code(result.get("STATUS")) else {
        return Ok(());
    };
    let raw_msg = result
        .get("ERROR_MSG")
        .and_then(Value::as_str)
        .unwrap_or("e-Stat API error");
    let msg = if app_id.is_empty() {
        raw_msg.to_owned()
    } else {
        raw_msg.replace(app_id, "[REDACTED]")
    };
    match code {
        0 => Ok(()),
        1 => {
            if allow_empty {
                Ok(())
            } else {
                Err(official_error(
                    SourceErrorKind::Empty.as_str(),
                    format!("e-Stat returned no matching records (STATUS 1): {msg}"),
                    "Broaden your query or pass --allow-empty to accept 0 records",
                ))
            }
        }
        100 => Err(official_error(
            SourceErrorKind::AuthRequired.as_str(),
            format!("e-Stat authentication failed (STATUS 100): {msg}"),
            "Verify your e-Stat App ID (--api-key / ESTAT_APP_ID / --vault)",
        )),
        101..=299 => Err(official_error(
            SourceErrorKind::InvalidRequest.as_str(),
            format!("e-Stat rejected request (STATUS {code}): {msg}"),
            "Verify --stats-id, --search, or query parameters",
        )),
        _ => Err(official_error(
            SourceErrorKind::Transport.as_str(),
            format!("e-Stat API error (STATUS {code}): {msg}"),
            "Retry later or check e-Stat API status",
        )),
    }
}

async fn run_estat(
    client: &HttpClient,
    args: &EstatArgs,
    common: &OfficialCommonArgs,
) -> Result<(Value, ExtractedPage), String> {
    let base = resolve_base_url(
        common.base_url.as_deref(),
        ESTAT_BASE_URL_ENV,
        DEFAULT_ESTAT_BASE_URL,
    );
    let app_id = resolve_opt_in_secret(
        args.api_key.as_deref(),
        ESTAT_APP_ID_ENV,
        args.vault.as_ref(),
        args.vault_passphrase.as_deref(),
        "estat",
        "app_id",
        &base,
    )?;

    if let Some(keyword) = args
        .search
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let mut url =
            Url::parse(&format!("{base}/rest/3.0/app/json/getStatsList")).map_err(|e| {
                official_error(
                    "invalid_request",
                    format!("Invalid e-Stat base URL: {e}"),
                    "Check --base-url or RUSTSCRAPLING_ESTAT_BASE_URL",
                )
            })?;
        url.query_pairs_mut()
            .append_pair("appId", &app_id)
            .append_pair("searchWord", keyword)
            .append_pair("limit", &args.limit.to_string());

        let (status, fetched_url, payload) =
            http_get_json(client, url.as_str(), DEFAULT_USER_AGENT, &[], Some(&app_id)).await?;
        check_estat_result_status(
            &payload,
            "/GET_STATS_LIST/RESULT",
            common.allow_empty,
            &app_id,
        )?;
        let raw_list = payload.pointer("/GET_STATS_LIST/DATALIST_INF/TABLE_INF");
        let items: Vec<&Value> = match raw_list {
            Some(Value::Array(arr)) => arr.iter().collect(),
            Some(obj @ Value::Object(_)) => vec![obj],
            _ => Vec::new(),
        };

        let mut rows: Vec<Vec<String>> = Vec::new();
        let mut records: Vec<Value> = Vec::new();
        let mut first_id: Option<String> = None;

        for item in items.into_iter().take(args.limit) {
            let id = estat_text(item.get("@id"));
            let stat_name = estat_text(item.get("STAT_NAME"));
            let title = estat_text(item.get("TITLE"));
            let gov_org = estat_text(item.get("GOV_ORG"));
            let survey_date = estat_text(item.get("SURVEY_DATE"));
            if first_id.is_none() && !id.is_empty() {
                first_id = Some(id.clone());
            }
            rows.push(vec![
                id.clone(),
                stat_name.clone(),
                title.clone(),
                gov_org.clone(),
                survey_date.clone(),
            ]);
            records.push(json!({
                "stats_data_id": id,
                "stat_name": stat_name,
                "title": title,
                "gov_org": gov_org,
                "survey_date": survey_date,
            }));
        }

        let table = build_extracted_table(
            1,
            TableKind::HtmlTable,
            Some("e-Stat Statistical Tables".to_owned()),
            Some(format!("Search: {keyword}")),
            None,
            None,
            None,
            vec![
                "stats_data_id".into(),
                "stat_name".into(),
                "title".into(),
                "gov_org".into(),
                "survey_date".into(),
            ],
            rows,
        );

        return Ok(build_official_document(
            OfficialDocSpec {
                source_id: "e_stat",
                source_label: "Japan e-Stat Government Statistics",
                title: format!("e-Stat 統計表検索: {keyword}"),
                language: "ja",
                source_url: "https://www.e-stat.go.jp/".to_owned(),
                fetched_url,
                status,
                published_at: None,
                document_id: first_id,
                summary_lines: vec![format!("Matched tables: {}", records.len())],
                markdown_sections: Vec::new(),
                tables: vec![table],
                records: Value::Array(records),
                extra_meta: json!({ "mode": "getStatsList", "keyword": keyword }),
            },
            common.query.as_deref(),
        ));
    }

    let stats_id = args
        .stats_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            official_error(
                "invalid_arguments",
                "Specify --stats-id <ID> or --search <KEYWORD> for `rscr official estat`",
                "Example: `rscr official estat --stats-id 0003410379` or `rscr official estat --search 人口推計`",
            )
        })?;

    let mut url = Url::parse(&format!("{base}/rest/3.0/app/json/getStatsData")).map_err(|e| {
        official_error(
            "invalid_request",
            format!("Invalid e-Stat base URL: {e}"),
            "Check --base-url or RUSTSCRAPLING_ESTAT_BASE_URL",
        )
    })?;
    url.query_pairs_mut()
        .append_pair("appId", &app_id)
        .append_pair("statsDataId", stats_id)
        .append_pair("limit", &args.limit.to_string());

    let (status, fetched_url, payload) =
        http_get_json(client, url.as_str(), DEFAULT_USER_AGENT, &[], Some(&app_id)).await?;
    check_estat_result_status(
        &payload,
        "/GET_STATS_DATA/RESULT",
        common.allow_empty,
        &app_id,
    )?;

    let stat_data = payload
        .pointer("/GET_STATS_DATA/STATISTICAL_DATA")
        .unwrap_or(&Value::Null);
    let table_inf = stat_data.get("TABLE_INF").unwrap_or(&Value::Null);
    let title = {
        let t = estat_text(table_inf.get("TITLE"));
        if t.is_empty() {
            format!("e-Stat Table {stats_id}")
        } else {
            t
        }
    };
    let updated = {
        let u = estat_text(table_inf.get("UPDATED_DATE"));
        if u.is_empty() {
            None
        } else {
            Some(u)
        }
    };

    // Build class code -> label lookup map (keyed by class_id -> code -> name)
    // so per-row lookups allocate zero temporary key strings.
    let mut class_labels: HashMap<String, HashMap<String, String>> = HashMap::new();
    if let Some(class_objs) = stat_data
        .pointer("/CLASS_INF/CLASS_OBJ")
        .and_then(Value::as_array)
    {
        for cobj in class_objs {
            let cid = estat_text(cobj.get("@id"));
            if cid.is_empty() {
                continue;
            }
            let inner = class_labels.entry(cid).or_default();
            let entries: &[Value] = match cobj.get("CLASS") {
                Some(Value::Array(arr)) => arr.as_slice(),
                Some(obj @ Value::Object(_)) => std::slice::from_ref(obj),
                _ => &[],
            };
            for entry in entries {
                let code = estat_text(entry.get("@code"));
                let name = estat_text(entry.get("@name"));
                if !code.is_empty() && !name.is_empty() {
                    inner.insert(code, name);
                }
            }
        }
    }

    let values: &[Value] = match stat_data.pointer("/DATA_INF/VALUE") {
        Some(Value::Array(arr)) => arr.as_slice(),
        Some(obj @ Value::Object(_)) => std::slice::from_ref(obj),
        _ => &[],
    };

    let area_map = class_labels.get("area");
    let time_map = class_labels.get("time");
    let cat_map = class_labels.get("cat01");
    let cap = args.limit.min(values.len());
    let mut rows: Vec<Vec<String>> = Vec::with_capacity(cap);
    let mut records: Vec<Value> = Vec::with_capacity(cap);
    for item in values.iter().take(args.limit) {
        let area_code = estat_text(item.get("@area"));
        let area = area_map
            .and_then(|m| m.get(area_code.as_str()))
            .cloned()
            .unwrap_or(area_code);
        let time_code = estat_text(item.get("@time"));
        let time = time_map
            .and_then(|m| m.get(time_code.as_str()))
            .cloned()
            .unwrap_or(time_code);
        let cat_code = estat_text(item.get("@cat01"));
        let category = cat_map
            .and_then(|m| m.get(cat_code.as_str()))
            .cloned()
            .unwrap_or(cat_code);
        let unit = estat_text(item.get("@unit"));
        let value = estat_text(item.get("$"));
        rows.push(vec![
            area.clone(),
            time.clone(),
            category.clone(),
            value.clone(),
            unit.clone(),
        ]);
        records.push(json!({
            "area": area,
            "time": time,
            "category": category,
            "value": value,
            "unit": unit,
        }));
    }

    let table = build_extracted_table(
        1,
        TableKind::HtmlTable,
        Some(title.clone()),
        Some(format!("statsDataId: {stats_id}")),
        None,
        None,
        None,
        vec![
            "area".into(),
            "time".into(),
            "category".into(),
            "value".into(),
            "unit".into(),
        ],
        rows,
    );

    let canonical_url = format!("https://www.e-stat.go.jp/dbview?sid={stats_id}");
    Ok(build_official_document(
        OfficialDocSpec {
            source_id: "e_stat",
            source_label: "Japan e-Stat Government Statistics",
            title,
            language: "ja",
            source_url: canonical_url,
            fetched_url,
            status,
            published_at: updated,
            document_id: Some(stats_id.to_owned()),
            summary_lines: vec![format!(
                "statsDataId: {stats_id} | Observations: {}",
                records.len()
            )],
            markdown_sections: Vec::new(),
            tables: vec![table],
            records: Value::Array(records),
            extra_meta: json!({
                "mode": "getStatsData",
                "stats_data_id": stats_id,
            }),
        },
        common.query.as_deref(),
    ))
}

// ---------------------------------------------------------------------------
// Entry Point
// ---------------------------------------------------------------------------

pub fn run(args: OfficialArgs) -> Result<(), String> {
    let format = args.common.format.unwrap_or(OutputFormat::Json);
    let mut output_controls = match &args.source {
        OfficialSource::Edgar(a) => a.output_controls.clone(),
        OfficialSource::Egov(a) => a.output_controls.clone(),
        OfficialSource::Worldbank(a) => a.output_controls.clone(),
        OfficialSource::Edinet(a) => a.output_controls.clone(),
        OfficialSource::Estat(a) => a.output_controls.clone(),
    };
    if matches!(format, OutputFormat::Csv)
        && !output_controls.outline
        && output_controls.section.is_none()
    {
        output_controls.tables = true;
    }
    output_controls.check_options(format)?;

    if args.common.timeout == 0 {
        return Err(official_error(
            "invalid_request",
            "timeout must be positive",
            "Set --timeout to a positive number",
        ));
    }

    let mut http_opts = HttpOptions {
        direct: args.common.direct,
        proxy: args.common.proxy.clone(),
        ca_bundle: args.common.ca_bundle.clone(),
        timeout: Duration::from_secs(args.common.timeout),
        ..Default::default()
    };
    crate::policy::guard_http(&mut http_opts);

    let client = HttpClient::new(http_opts).map_err(|err| {
        official_error(
            err.kind.as_str(),
            &err.message,
            "Check network/proxy/TLS settings",
        )
    })?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| official_error("transport", e.to_string(), "Check async runtime"))?;

    let (document, page) = rt.block_on(async {
        match &args.source {
            OfficialSource::Edgar(a) => run_edgar(&client, a, &args.common).await,
            OfficialSource::Egov(a) => run_egov(&client, a, &args.common).await,
            OfficialSource::Worldbank(a) => run_worldbank(&client, a, &args.common).await,
            OfficialSource::Edinet(a) => run_edinet(&client, a, &args.common).await,
            OfficialSource::Estat(a) => run_estat(&client, a, &args.common).await,
        }
    })?;

    if !args.common.allow_empty
        && document
            .pointer("/official/record_count")
            .and_then(Value::as_u64)
            == Some(0)
    {
        let src_label = document
            .pointer("/official/source_label")
            .and_then(Value::as_str)
            .unwrap_or("Official source");
        return Err(official_error(
            SourceErrorKind::Empty.as_str(),
            format!("{src_label} returned 0 matching records"),
            "Relax filters or pass --allow-empty to return exit 0 on empty results",
        ));
    }

    let req_opts = build_passthrough_request_options(PassthroughRequestOpts {
        format,
        out: args.common.out,
        max_chars: args.common.max_chars,
        query: args.common.query,
        proxy: args.common.proxy,
        timeout: args.common.timeout,
        direct: args.common.direct,
        ca_bundle: args.common.ca_bundle,
        accept_language: None,
        output_controls,
    });

    crate::network::emit_output(document, &req_opts, Some(&page), None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_cik_pads_short_and_prefixed_digits() {
        assert_eq!(normalize_cik("320193").as_deref(), Some("0000320193"));
        assert_eq!(normalize_cik("0000320193").as_deref(), Some("0000320193"));
        assert_eq!(normalize_cik("CIK320193").as_deref(), Some("0000320193"));
        assert_eq!(normalize_cik("AAPL"), None);
        assert_eq!(normalize_cik(""), None);
        assert_eq!(normalize_cik("12345678901"), None);
    }

    #[test]
    fn lookup_cik_in_tickers_json_matches_case_insensitively() {
        let data = json!({
            "0": { "cik_str": 320193, "ticker": "AAPL", "title": "Apple Inc." },
            "1": { "cik_str": "789019", "ticker": "MSFT", "title": "MICROSOFT CORP" }
        });
        assert_eq!(
            lookup_cik_in_tickers_json(&data, "aapl"),
            Some(("0000320193".to_owned(), "Apple Inc.".to_owned()))
        );
        assert_eq!(
            lookup_cik_in_tickers_json(&data, "MSFT"),
            Some(("0000789019".to_owned(), "MICROSOFT CORP".to_owned()))
        );
        assert_eq!(lookup_cik_in_tickers_json(&data, "UNKNOWN"), None);
    }

    #[test]
    fn extract_egov_articles_parses_nested_v2_tree() {
        let tree = json!({
            "tag": "Law",
            "children": [
                {
                    "tag": "LawBody",
                    "children": [
                        {
                            "tag": "MainProvision",
                            "children": [
                                {
                                    "tag": "Article",
                                    "attr": { "Num": "1" },
                                    "children": [
                                        { "tag": "ArticleCaption", "children": ["（目的）"] },
                                        { "tag": "ArticleTitle", "children": ["第一条"] },
                                        {
                                            "tag": "Paragraph",
                                            "children": [
                                                { "tag": "ParagraphSentence", "children": ["この法律は、個人情報の適正な取扱いを定める。"] }
                                            ]
                                        }
                                    ]
                                }
                            ]
                        }
                    ]
                }
            ]
        });
        let mut out = Vec::new();
        extract_egov_articles(&tree, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].num, "1");
        assert_eq!(out[0].caption, "（目的）");
        assert_eq!(out[0].title, "第一条");
        assert!(out[0].body.contains("個人情報の適正な取扱い"));
    }

    #[test]
    fn build_official_document_attaches_official_and_primary_tiers() {
        let table = build_extracted_table(
            1,
            TableKind::HtmlTable,
            Some("Metrics".to_owned()),
            None,
            None,
            None,
            None,
            vec!["year".into(), "value".into()],
            vec![vec!["2024".into(), "100".into()]],
        );
        let (doc, page) = build_official_document(
            OfficialDocSpec {
                source_id: "world_bank",
                source_label: "World Bank Open Data",
                title: "GDP".to_owned(),
                language: "en",
                source_url: "https://data.worldbank.org/indicator/NY.GDP.MKTP.CD".to_owned(),
                fetched_url: "http://127.0.0.1:9999/v2/country/JPN/indicator/NY.GDP.MKTP.CD"
                    .to_owned(),
                status: 200,
                published_at: Some("2025-01-01".to_owned()),
                document_id: Some("NY.GDP.MKTP.CD".to_owned()),
                summary_lines: vec!["Observations: 1".to_owned()],
                markdown_sections: Vec::new(),
                tables: vec![table],
                records: json!([{"year": "2024", "value": 100}]),
                extra_meta: json!({}),
            },
            None,
        );
        assert_eq!(doc["source_tier"], "official");
        assert_eq!(doc["source_role"], "primary");
        assert_eq!(doc["official"]["source_tier"], "official");
        assert_eq!(doc["official"]["source_role"], "primary");
        assert_eq!(doc["official"]["document_id"], "NY.GDP.MKTP.CD");
        assert!(page
            .markdown
            .contains("[tier: official | primary, world_bank]"));
    }

    #[test]
    fn resolve_opt_in_secret_reads_from_local_vault() {
        let dir =
            std::env::temp_dir().join(format!("rscr-official-vault-unit-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let vault_path = dir.join("vault.json");
        let vault = LocalVault::new(VaultConfig::new(&vault_path));
        vault
            .set_secret(b"test-pass", "edinet", "api_key", "secret-edinet-token-123")
            .expect("store secret in vault");

        let resolved = resolve_opt_in_secret(
            None,
            "NONEXISTENT_TEST_ENV_VAR_307",
            Some(&vault_path),
            Some("test-pass"),
            "edinet",
            "api_key",
            "http://127.0.0.1",
        )
        .expect("resolve from vault");
        assert_eq!(resolved, "secret-edinet-token-123");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn edinet_and_estat_status_checks_classify_auth_invalid_and_empty() {
        let edinet_401 = json!({"statusCode": 401, "message": "Access denied"});
        let err = check_edinet_payload_status(&edinet_401, "k").unwrap_err();
        let v: Value = serde_json::from_str(&err).unwrap();
        assert_eq!(v["error"]["kind"], "auth_required");

        let edinet_400 = json!({"metadata": {"status": "400", "message": "Bad date"}});
        let err = check_edinet_payload_status(&edinet_400, "k").unwrap_err();
        let v: Value = serde_json::from_str(&err).unwrap();
        assert_eq!(v["error"]["kind"], "invalid_request");

        let estat_100 =
            json!({"GET_STATS_LIST": {"RESULT": {"STATUS": 100, "ERROR_MSG": "Invalid appId"}}});
        let err = check_estat_result_status(&estat_100, "/GET_STATS_LIST/RESULT", false, "app")
            .unwrap_err();
        let v: Value = serde_json::from_str(&err).unwrap();
        assert_eq!(v["error"]["kind"], "auth_required");

        let estat_1 =
            json!({"GET_STATS_LIST": {"RESULT": {"STATUS": 1, "ERROR_MSG": "No matching data"}}});
        let err = check_estat_result_status(&estat_1, "/GET_STATS_LIST/RESULT", false, "app")
            .unwrap_err();
        let v: Value = serde_json::from_str(&err).unwrap();
        assert_eq!(v["error"]["kind"], "empty");
        assert!(check_estat_result_status(&estat_1, "/GET_STATS_LIST/RESULT", true, "app").is_ok());
    }

    #[test]
    fn official_300kb_edgar_zero_alloc_parsing_speedup() {
        use std::time::Instant;

        // Build a realistic >300KB SEC EDGAR submissions JSON fixture with 2,400 filings.
        let n_filings = 2_400usize;
        let mut forms = Vec::with_capacity(n_filings);
        let mut filing_dates = Vec::with_capacity(n_filings);
        let mut report_dates = Vec::with_capacity(n_filings);
        let mut accns = Vec::with_capacity(n_filings);
        let mut primary_docs = Vec::with_capacity(n_filings);
        let mut primary_descs = Vec::with_capacity(n_filings);
        for i in 0..n_filings {
            let form = match i % 15 {
                0 => "10-K",
                1..=3 => "10-Q",
                _ => "8-K",
            };
            forms.push(Value::String(form.to_owned()));
            filing_dates.push(Value::String(format!(
                "2026-{:02}-{:02}",
                (i % 12) + 1,
                (i % 28) + 1
            )));
            report_dates.push(Value::String(format!(
                "2025-{:02}-{:02}",
                (i % 12) + 1,
                (i % 28) + 1
            )));
            accns.push(Value::String(format!("0000320193-26-{i:06}")));
            primary_docs.push(Value::String(format!("aapl-2026{i:04}.htm")));
            primary_descs.push(Value::String(format!(
                "Quarterly or Current Report Exhibit Filing Description #{i:04}"
            )));
        }
        let payload = json!({
            "name": "Apple Inc.",
            "filings": {
                "recent": {
                    "form": forms,
                    "filingDate": filing_dates,
                    "reportDate": report_dates,
                    "accessionNumber": accns,
                    "primaryDocument": primary_docs,
                    "primaryDocDescription": primary_descs,
                }
            }
        });
        let raw_len = serde_json::to_string(&payload).unwrap().len();
        assert!(raw_len >= 300_000, "fixture must be >=300KB, got {raw_len}");

        let recent = payload.pointer("/filings/recent");
        let limit = 20usize;
        let iters = if cfg!(debug_assertions) {
            40usize
        } else {
            300usize
        };

        // Before: cloning all 6 Vec<String> columns eagerly before filtering to limit=20.
        let t_before = Instant::now();
        let mut before_rows: Vec<(String, String, String)> = Vec::new();
        for _ in 0..iters {
            let str_vec = |name: &str| -> Vec<String> {
                recent
                    .and_then(|r| r.get(name))
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .map(|v| v.as_str().unwrap_or_default().to_owned())
                            .collect()
                    })
                    .unwrap_or_default()
            };
            let f = str_vec("form");
            let fd = str_vec("filingDate");
            let rd = str_vec("reportDate");
            let ac = str_vec("accessionNumber");
            let pd = str_vec("primaryDocument");
            let pdesc = str_vec("primaryDocDescription");
            let mut out = Vec::with_capacity(limit);
            for i in 0..f.len() {
                if !f[i].eq_ignore_ascii_case("10-K") {
                    continue;
                }
                let _ = (rd.get(i), pd.get(i), pdesc.get(i));
                out.push((f[i].clone(), fd[i].clone(), ac[i].clone()));
                if out.len() >= limit {
                    break;
                }
            }
            before_rows = std::hint::black_box(out);
        }
        let before_us = t_before.elapsed().as_micros();

        // After: zero-copy &[Value] column slicing, allocating only the `limit` matching rows.
        fn recent_col<'a>(recent: Option<&'a Value>, name: &str) -> &'a [Value] {
            recent
                .and_then(|r| r.get(name))
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[])
        }
        fn col_str(arr: &[Value], idx: usize) -> &str {
            arr.get(idx).and_then(Value::as_str).unwrap_or_default()
        }

        let t_after = Instant::now();
        let mut after_rows: Vec<(String, String, String)> = Vec::new();
        for _ in 0..iters {
            let f = recent_col(recent, "form");
            let fd = recent_col(recent, "filingDate");
            let rd = recent_col(recent, "reportDate");
            let ac = recent_col(recent, "accessionNumber");
            let pd = recent_col(recent, "primaryDocument");
            let pdesc = recent_col(recent, "primaryDocDescription");
            let mut out = Vec::with_capacity(limit);
            for i in 0..f.len() {
                let form = col_str(f, i);
                if !form.eq_ignore_ascii_case("10-K") {
                    continue;
                }
                let _ = (col_str(rd, i), col_str(pd, i), col_str(pdesc, i));
                out.push((
                    form.to_owned(),
                    col_str(fd, i).to_owned(),
                    col_str(ac, i).to_owned(),
                ));
                if out.len() >= limit {
                    break;
                }
            }
            after_rows = std::hint::black_box(out);
        }
        let after_us = t_after.elapsed().as_micros();

        assert_eq!(before_rows, after_rows);
        assert_eq!(after_rows.len(), limit);
        let speedup = (before_us as f64) / (after_us.max(1) as f64);
        eprintln!(
            "[LB2-05 PROOF] Official EDGAR 300KB columnar filter ({raw_len}B JSON, {iters} iters): before={:.2}ms vs after={:.2}ms => {:.2}x speedup",
            before_us as f64 / 1000.0,
            after_us as f64 / 1000.0,
            speedup
        );
        assert!(
            speedup >= 5.0,
            "zero-copy columnar EDGAR extraction must be >=5x faster than eager Vec<String> cloning, got {speedup:.2}x"
        );
    }
}
