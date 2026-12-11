//! Batch URL acquisition (`--stdin` / multi-URL NDJSON), `--explain` dry-run
//! execution plans, and non-interactive fail-fast guards (Issue #247).
//!
//! Exit-code contract for batch mode (`auto` / `get` with `--stdin` or >1 URL):
//! - `0`: every deduplicated URL succeeded.
//! - `1`: one or more URLs failed. `stdout` always remains strictly valid NDJSON
//!   (one line per deduplicated URL, `schema_version: 1`); `stderr` carries a
//!   typed JSON summary (`error.kind` is `"partial_failure"` when at least one
//!   URL succeeded, or `"batch_failed"` when all URLs failed).

use std::collections::{HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufWriter, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use clap::Args;
use rustscrapling_fetch::auth::{daemon_auth_enabled, AuthProvider, AuthStore};
use rustscrapling_fetch::{AimdConfig, FetchTier, HostRateController, LimitBreakRuntime};
use serde_json::{json, Value};
use url::{Host, Url};

use crate::network::{self, OutputFormat, RequestOptions};
use crate::{daemon, policy};

/// Default worker concurrency in batch mode.
pub const DEFAULT_BATCH_CONCURRENCY: usize = 4;
/// Upper bound on worker concurrency in batch mode.
pub const MAX_BATCH_CONCURRENCY: usize = 16;

/// CLI flags controlling multi-URL batch acquisition (`auto` / `get`).
#[derive(Clone, Debug, Args)]
pub struct BatchArgs {
    /// Read newline-delimited URLs from stdin (blank lines and `#` comments ignored) and stream NDJSON.
    #[arg(long)]
    pub stdin: bool,
    /// Maximum concurrent requests in batch mode (`--stdin` or multiple URLs; range 1..=16).
    #[arg(long, default_value_t = DEFAULT_BATCH_CONCURRENCY, value_name = "N")]
    pub concurrency: usize,
    /// Minimum delay in milliseconds between consecutive requests to the same host in batch mode.
    #[arg(long, value_name = "MS")]
    pub domain_delay_ms: Option<u64>,
    /// Path to a resumable checkpoint file for batch mode (atomically records completed URLs and skips them on resume).
    #[arg(long, value_name = "PATH")]
    pub checkpoint: Option<PathBuf>,
}

impl Default for BatchArgs {
    fn default() -> Self {
        Self {
            stdin: false,
            concurrency: DEFAULT_BATCH_CONCURRENCY,
            domain_delay_ms: None,
            checkpoint: None,
        }
    }
}

/// CLI flag enabling zero-network dry-run execution plan JSON output.
#[derive(Clone, Debug, Default, Args)]
pub struct ExplainArgs {
    /// Print the resolved execution plan as JSON without performing any network requests.
    #[arg(long)]
    pub explain: bool,
}

/// Acquisition command targeted by `--explain`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExplainCommand {
    Get,
    Auto,
    Fetch,
    Stealth,
}

impl ExplainCommand {
    fn as_str(self) -> &'static str {
        match self {
            Self::Get => "get",
            Self::Auto => "auto",
            Self::Fetch => "fetch",
            Self::Stealth => "stealth",
        }
    }

    fn requested_tier(self) -> &'static str {
        match self {
            Self::Get => "http",
            Self::Auto => "auto",
            Self::Fetch | Self::Stealth => "browser",
        }
    }

    fn is_stealth(self) -> bool {
        matches!(self, Self::Stealth)
    }

    fn is_http_only(self) -> bool {
        matches!(self, Self::Get)
    }
}

/// Execution backend used for batch acquisition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchMode {
    Get,
    Auto,
}

impl BatchMode {
    fn explain_command(self) -> ExplainCommand {
        match self {
            Self::Get => ExplainCommand::Get,
            Self::Auto => ExplainCommand::Auto,
        }
    }
}

/// Deduplicated URL list preserving first-seen order.
#[derive(Debug, PartialEq, Eq)]
pub struct DeduplicatedUrls {
    pub urls: Vec<String>,
    pub deduplicated: usize,
}

/// When a batch caller explicitly requests `--md` (`OutputFormat::Md`) or
/// `--format text`, emit a compact per-URL payload instead of repeating raw
/// HTTP headers, HTML, paragraphs, and extraction diagnostics on every line.
/// Any `--max-chars` budget is applied directly to the extracted `markdown` or
/// `text` body so large HTTP headers/HTML never zero out the body.
fn compact_batch_result(
    doc: Value,
    request_url: &str,
    format: OutputFormat,
    max_chars: Option<usize>,
) -> Value {
    match format {
        OutputFormat::Md | OutputFormat::Text => {
            let mut out = serde_json::Map::new();
            if let Some(final_url) = doc.get("url").and_then(Value::as_str) {
                if final_url != request_url {
                    out.insert("final_url".to_owned(), json!(final_url));
                }
            }
            if let Some(status) = doc.get("status") {
                out.insert("status".to_owned(), status.clone());
            }
            let title_val = doc
                .pointer("/metadata/title")
                .or_else(|| doc.get("title"))
                .filter(|v| !v.is_null())
                .cloned();
            if let Some(outline) = doc.get("outline") {
                if let Some(title) = title_val {
                    out.insert("title".to_owned(), title);
                }
                out.insert("outline".to_owned(), outline.clone());
                return Value::Object(out);
            }
            if let Some(section) = doc.get("section") {
                out.insert("section".to_owned(), section.clone());
            }
            if let Some(sections) = doc.get("sections") {
                out.insert("sections".to_owned(), sections.clone());
            }
            if let Some(matches) = doc.pointer("/query/matches") {
                out.insert("query_matches".to_owned(), matches.clone());
            }
            let field = if matches!(format, OutputFormat::Md) {
                "markdown"
            } else {
                "text"
            };
            let mut truncated = doc.get("truncated").and_then(Value::as_bool) == Some(true);
            let body_val = doc
                .pointer(&format!("/content/{field}"))
                .cloned()
                .map(|val| {
                    if let (Some(limit), Some(s)) = (max_chars, val.as_str()) {
                        let mut chars = s.chars();
                        let prefix: String = chars.by_ref().take(limit).collect();
                        if chars.next().is_some() {
                            truncated = true;
                            return json!(prefix);
                        }
                    }
                    val
                });
            if let Some(title) = title_val {
                let redundant = title
                    .as_str()
                    .zip(body_val.as_ref().and_then(Value::as_str))
                    .is_some_and(|(t, body)| {
                        let first = body.lines().next().unwrap_or("").trim();
                        first == format!("# {t}") || first == t
                    });
                if !redundant {
                    out.insert("title".to_owned(), title);
                }
            }
            if let Some(body) = body_val {
                out.insert(field.to_owned(), body);
            }
            if truncated {
                out.insert("truncated".to_owned(), json!(true));
            }
            Value::Object(out)
        }
        _ => doc,
    }
}

fn typed_error(kind: &str, message: &str, hint: &str) -> String {
    json!({
        "schema_version": 1,
        "error": {
            "kind": kind,
            "message": message,
            "hint": hint,
        }
    })
    .to_string()
}

fn batch_summary_error(
    kind: &str,
    message: &str,
    hint: &str,
    total: usize,
    succeeded: usize,
    failed: usize,
    deduplicated: usize,
) -> String {
    json!({
        "schema_version": 1,
        "error": {
            "kind": kind,
            "message": message,
            "hint": hint,
            "total": total,
            "succeeded": succeeded,
            "failed": failed,
            "deduplicated": deduplicated,
        }
    })
    .to_string()
}

/// Normalize a URL for deterministic batch deduplication:
/// - Trim surrounding whitespace
/// - Lowercase scheme and host, drop default port (handled by `url::Url`)
/// - Strip trailing dot on DNS hostnames (`example.com.` -> `example.com`)
/// - Remove `#fragment`
/// - Preserve path and query parameters verbatim
///
/// Unparseable strings are returned trimmed so the caller can emit a per-URL
/// typed error line instead of aborting the whole batch.
pub fn normalize_url(raw: &str) -> String {
    let trimmed = raw.trim();
    let Ok(mut parsed) = Url::parse(trimmed) else {
        return trimmed.to_owned();
    };
    parsed.set_fragment(None);
    if let Some(Host::Domain(domain)) = parsed.host() {
        let stripped = domain.trim_end_matches('.');
        if !stripped.is_empty() && stripped.len() != domain.len() {
            let owned = stripped.to_owned();
            let _ = parsed.set_host(Some(&owned));
        }
    }
    parsed.to_string()
}

/// Parse newline-delimited URLs from a reader, skipping blank lines and `#` comments.
pub fn read_urls_from_reader(reader: impl BufRead) -> Result<Vec<String>, String> {
    let mut urls = Vec::new();
    for line in reader.lines() {
        let line = line.map_err(|e| {
            typed_error(
                "io",
                &format!("reading URLs from stdin: {e}"),
                "Ensure stdin contains UTF-8 newline-delimited URLs",
            )
        })?;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        urls.push(trimmed.to_owned());
    }
    Ok(urls)
}

/// Deduplicate raw URL strings by normalized canonical form, preserving first-seen order.
pub fn deduplicate_urls(raw: impl IntoIterator<Item = String>) -> DeduplicatedUrls {
    let mut seen = HashSet::new();
    let mut urls = Vec::new();
    let mut deduplicated = 0usize;
    for entry in raw {
        let trimmed = entry.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let normalized = normalize_url(trimmed);
        if seen.insert(normalized.clone()) {
            urls.push(normalized);
        } else {
            deduplicated += 1;
        }
    }
    DeduplicatedUrls { urls, deduplicated }
}

fn collect_batch_urls(
    positional: &[String],
    read_stdin: bool,
    no_input: bool,
) -> Result<DeduplicatedUrls, String> {
    let mut raw = Vec::with_capacity(positional.len());
    for u in positional {
        let trimmed = u.trim();
        if !trimmed.is_empty() {
            raw.push(trimmed.to_owned());
        }
    }
    if read_stdin {
        let stdin = io::stdin();
        if no_input && stdin.is_terminal() {
            return Err(typed_error(
                "invalid_arguments",
                "refusing to wait for interactive stdin because --no-input is set",
                "Pipe newline-delimited URLs to stdin or pass URLs as positional arguments",
            ));
        }
        raw.extend(read_urls_from_reader(stdin.lock())?);
    }
    let deduped = deduplicate_urls(raw);
    if deduped.urls.is_empty() {
        return Err(typed_error(
            "invalid_arguments",
            "no URLs provided for batch fetch",
            "Pass one or more URLs as arguments or pipe newline-delimited URLs with --stdin",
        ));
    }
    Ok(deduped)
}

/// Atomic, crash-safe checkpoint tracking completed canonical URLs for batch resume.
struct BatchCheckpoint {
    path: PathBuf,
    completed: HashSet<String>,
    ordered: Vec<String>,
    write_seq: u64,
}

impl BatchCheckpoint {
    fn load_or_new(path: PathBuf) -> Result<Self, String> {
        if !path.exists() {
            return Ok(Self {
                path,
                completed: HashSet::new(),
                ordered: Vec::new(),
                write_seq: 0,
            });
        }
        let raw = std::fs::read_to_string(&path).map_err(|e| {
            typed_error(
                "io",
                &format!("reading checkpoint {}: {e}", path.display()),
                "Check --checkpoint file permissions and path",
            )
        })?;
        let parsed: Value = serde_json::from_str(&raw).map_err(|e| {
            typed_error(
                "invalid_checkpoint",
                &format!("parsing checkpoint {}: {e}", path.display()),
                "Remove or repair the corrupted --checkpoint file before retrying",
            )
        })?;
        let entries = parsed
            .get("completed")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                typed_error(
                    "invalid_checkpoint",
                    &format!(
                        "checkpoint {} is missing a 'completed' array",
                        path.display()
                    ),
                    "Remove or repair the corrupted --checkpoint file before retrying",
                )
            })?;
        let mut completed = HashSet::with_capacity(entries.len());
        let mut ordered = Vec::with_capacity(entries.len());
        for entry in entries {
            let Some(url) = entry.as_str() else {
                return Err(typed_error(
                    "invalid_checkpoint",
                    &format!(
                        "checkpoint {} contains a non-string URL entry",
                        path.display()
                    ),
                    "Remove or repair the corrupted --checkpoint file before retrying",
                ));
            };
            let normalized = normalize_url(url);
            if completed.insert(normalized.clone()) {
                ordered.push(normalized);
            }
        }
        Ok(Self {
            path,
            completed,
            ordered,
            write_seq: 0,
        })
    }

    fn is_completed(&self, normalized_url: &str) -> bool {
        self.completed.contains(normalized_url)
    }

    /// Record `normalized_url` as completed using write-temp + sync + atomic rename.
    fn mark_completed(&mut self, normalized_url: String) -> Result<(), String> {
        if !self.completed.insert(normalized_url.clone()) {
            return Ok(());
        }
        self.ordered.push(normalized_url);
        self.write_seq = self.write_seq.wrapping_add(1);

        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    typed_error(
                        "io",
                        &format!("creating checkpoint directory {}: {e}", parent.display()),
                        "Check --checkpoint parent directory permissions",
                    )
                })?;
            }
        }

        let file_name = self
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("checkpoint");
        let tmp_name = format!(".{file_name}.tmp.{}.{}", std::process::id(), self.write_seq);
        let tmp_path = self.path.with_file_name(tmp_name);

        let payload = json!({
            "schema_version": 1,
            "completed": &self.ordered,
        });
        let serialized = serde_json::to_string_pretty(&payload).map_err(|e| {
            typed_error(
                "io",
                &format!("serializing checkpoint {}: {e}", self.path.display()),
                "Retry the batch command",
            )
        })?;

        let write_result = (|| -> io::Result<()> {
            let mut file = File::create(&tmp_path)?;
            file.write_all(serialized.as_bytes())?;
            file.write_all(b"\n")?;
            file.flush()?;
            file.sync_data()?;
            drop(file);
            std::fs::rename(&tmp_path, &self.path)?;
            Ok(())
        })();

        if let Err(e) = write_result {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(typed_error(
                "io",
                &format!("persisting checkpoint {}: {e}", self.path.display()),
                "Check --checkpoint disk space and permissions",
            ));
        }
        Ok(())
    }
}

fn validate_batch_concurrency(concurrency: usize) -> Result<usize, String> {
    if concurrency == 0 || concurrency > MAX_BATCH_CONCURRENCY {
        return Err(typed_error(
            "invalid_arguments",
            &format!(
                "--concurrency must be between 1 and {MAX_BATCH_CONCURRENCY} (got {concurrency})"
            ),
            &format!("Pass --concurrency with a value from 1 to {MAX_BATCH_CONCURRENCY}"),
        ));
    }
    Ok(concurrency)
}

fn validate_http_url(url: &str) -> Result<Url, String> {
    let parsed = Url::parse(url).map_err(|e| {
        typed_error(
            "invalid_request",
            &format!("invalid URL '{url}': {e}"),
            "Provide a valid http:// or https:// URL",
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(typed_error(
            "invalid_request",
            &format!("unsupported URL scheme '{}' for '{url}'", parsed.scheme()),
            "Only http:// and https:// URLs are supported",
        ));
    }
    Ok(parsed)
}

fn extract_error_object(raw: String) -> Value {
    if let Ok(val) = serde_json::from_str::<Value>(&raw) {
        if let Some(err_obj) = val.get("error") {
            return err_obj.clone();
        }
    }
    json!({
        "kind": "error",
        "message": raw,
        "hint": "Inspect the URL and request options",
    })
}

fn compact_batch_error(mut err: Value, request_url: &str, format: OutputFormat) -> Value {
    if matches!(format, OutputFormat::Md | OutputFormat::Text) {
        if let Some(obj) = err.as_object_mut() {
            obj.remove("attempts");
            if obj.get("final_url").and_then(Value::as_str) == Some(request_url) {
                obj.remove("final_url");
            }
        }
    }
    err
}

/// Dispatch `get` or `auto` for single-URL, batch (`--stdin` / multi-URL), and `--explain`.
pub fn dispatch_get_or_auto(
    mode: BatchMode,
    urls: Vec<String>,
    batch: BatchArgs,
    explain: ExplainArgs,
    options: &RequestOptions,
    no_input: bool,
) -> Result<(), String> {
    let is_batch = batch.stdin || urls.len() > 1;
    if is_batch {
        if explain.explain {
            return run_explain_batch(mode.explain_command(), &urls, &batch, options, no_input);
        }
        return run_batch(mode, &urls, &batch, options, no_input);
    }

    let Some(single_url) = urls.into_iter().next() else {
        return Err(typed_error(
            "invalid_arguments",
            "missing URL argument",
            "Provide a URL or pass --stdin with newline-delimited URLs",
        ));
    };

    if explain.explain {
        return run_explain_single(mode.explain_command(), &single_url, options);
    }

    match mode {
        BatchMode::Get => network::run_request("GET", &single_url, options),
        BatchMode::Auto => network::run_tier(&single_url, options, FetchTier::Auto),
    }
}

/// Dispatch `fetch` or `stealth`, handling `--explain` before any network/browser setup.
pub fn dispatch_browser_command(
    command: ExplainCommand,
    url: &str,
    explain: ExplainArgs,
    options: &RequestOptions,
) -> Result<(), String> {
    if explain.explain {
        return run_explain_single(command, url, options);
    }
    network::run_tier(url, options, FetchTier::Browser)
}

fn run_batch(
    mode: BatchMode,
    positional: &[String],
    batch: &BatchArgs,
    options: &RequestOptions,
    no_input: bool,
) -> Result<(), String> {
    if mode == BatchMode::Get {
        network::refuse_browser_only_options(options)?;
    }
    if options.timeout == 0 {
        return Err(typed_error(
            "invalid_request",
            "timeout must be positive",
            "Set --timeout to a positive number",
        ));
    }
    let concurrency = validate_batch_concurrency(batch.concurrency)?;
    let lb = options.limitbreak.resolve()?;
    let deduped = collect_batch_urls(positional, batch.stdin, no_input)?;

    let delay_ms = batch
        .domain_delay_ms
        .or_else(|| lb.as_deref().and_then(|r| r.profile_spec().delay_ms))
        .unwrap_or(0);
    let rate_limiter = HostRateController::new(AimdConfig {
        max_concurrency: concurrency,
        min_concurrency: 1,
        base_interval: Duration::from_millis(delay_ms),
        ..AimdConfig::default()
    });

    let checkpoint = match &batch.checkpoint {
        Some(path) => Some(Mutex::new(BatchCheckpoint::load_or_new(path.clone())?)),
        None => None,
    };

    let total = deduped.urls.len();
    let mut skipped = 0usize;
    let mut pending: VecDeque<(usize, String)> = VecDeque::with_capacity(total);
    if let Some(cp_mutex) = &checkpoint {
        let cp = cp_mutex.lock().unwrap_or_else(|p| p.into_inner());
        for (index, url) in deduped.urls.into_iter().enumerate() {
            if cp.is_completed(&url) {
                skipped += 1;
            } else {
                pending.push_back((index, url));
            }
        }
    } else {
        for (index, url) in deduped.urls.into_iter().enumerate() {
            pending.push_back((index, url));
        }
    }

    if pending.is_empty() {
        if let Some(path) = &options.out {
            println!(
                "{}",
                json!({
                    "schema_version": 1,
                    "saved_to": path.to_string_lossy(),
                    "format": "ndjson",
                    "total": total,
                    "succeeded": 0,
                    "failed": 0,
                    "skipped": skipped,
                    "deduplicated": deduped.deduplicated,
                })
            );
        }
        return Ok(());
    }

    let writer: Mutex<Box<dyn Write + Send>> = if let Some(path) = &options.out {
        let file = if checkpoint.is_some() && skipped > 0 {
            OpenOptions::new().create(true).append(true).open(path)
        } else {
            File::create(path)
        }
        .map_err(|e| {
            typed_error(
                "io",
                &format!("creating {}: {e}", path.display()),
                "Check --out permissions and parent directory",
            )
        })?;
        Mutex::new(Box::new(BufWriter::new(file)))
    } else {
        Mutex::new(Box::new(io::stdout()))
    };

    let pending_count = pending.len();
    let queue: Mutex<VecDeque<(usize, String)>> = Mutex::new(pending);
    let succeeded = AtomicUsize::new(0);
    let failed = AtomicUsize::new(0);
    let write_error: Mutex<Option<String>> = Mutex::new(None);
    let worker_count = concurrency.min(pending_count);

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| loop {
                let item = {
                    let mut guard = queue.lock().unwrap_or_else(|p| p.into_inner());
                    guard.pop_front()
                };
                let Some((index, url)) = item else { break };

                let outcome = match validate_http_url(&url) {
                    Ok(_) => match mode {
                        BatchMode::Get => network::fetch_request_document_with_rate_limiter(
                            "GET",
                            &url,
                            options,
                            Some(&rate_limiter),
                        ),
                        BatchMode::Auto => network::fetch_tier_document_with_rate_limiter(
                            &url,
                            options,
                            FetchTier::Auto,
                            Some(&rate_limiter),
                        ),
                    },
                    Err(err) => Err(err),
                };

                let is_ok = outcome.is_ok();
                let record = match outcome {
                    Ok(doc) => {
                        succeeded.fetch_add(1, Ordering::Relaxed);
                        let compact =
                            compact_batch_result(doc, &url, options.format, options.max_chars);
                        json!({
                            "schema_version": 1,
                            "index": index,
                            "url": url,
                            "ok": true,
                            "result": compact,
                        })
                    }
                    Err(err) => {
                        failed.fetch_add(1, Ordering::Relaxed);
                        json!({
                            "schema_version": 1,
                            "index": index,
                            "url": url,
                            "ok": false,
                            "error": compact_batch_error(extract_error_object(err), &url, options.format),
                        })
                    }
                };

                let line = match serde_json::to_string(&record) {
                    Ok(s) => s,
                    Err(e) => {
                        let mut err_slot = write_error.lock().unwrap_or_else(|p| p.into_inner());
                        if err_slot.is_none() {
                            *err_slot = Some(typed_error(
                                "io",
                                &format!("serializing NDJSON record: {e}"),
                                "Retry the batch command",
                            ));
                        }
                        break;
                    }
                };

                let mut out = writer.lock().unwrap_or_else(|p| p.into_inner());
                if let Err(e) = writeln!(out, "{line}").and_then(|()| out.flush()) {
                    let mut err_slot = write_error.lock().unwrap_or_else(|p| p.into_inner());
                    if err_slot.is_none() {
                        *err_slot = Some(typed_error(
                            "io",
                            &format!("writing NDJSON output: {e}"),
                            "Check stdout or --out disk space and permissions",
                        ));
                    }
                    break;
                }
                drop(out);

                if is_ok {
                    if let Some(cp_mutex) = &checkpoint {
                        let mut cp = cp_mutex.lock().unwrap_or_else(|p| p.into_inner());
                        if let Err(err) = cp.mark_completed(url) {
                            let mut err_slot =
                                write_error.lock().unwrap_or_else(|p| p.into_inner());
                            if err_slot.is_none() {
                                *err_slot = Some(err);
                            }
                            break;
                        }
                    }
                }
            });
        }
    });

    if let Some(err) = write_error.into_inner().unwrap_or_else(|p| p.into_inner()) {
        return Err(err);
    }

    let ok_count = succeeded.load(Ordering::Relaxed);
    let err_count = failed.load(Ordering::Relaxed);

    if let Some(path) = &options.out {
        let mut summary = json!({
            "schema_version": 1,
            "saved_to": path.to_string_lossy(),
            "format": "ndjson",
            "total": total,
            "succeeded": ok_count,
            "failed": err_count,
            "deduplicated": deduped.deduplicated,
        });
        if checkpoint.is_some() {
            summary["skipped"] = json!(skipped);
        }
        println!("{summary}");
    }

    if err_count == 0 {
        return Ok(());
    }
    if ok_count > 0 || skipped > 0 {
        return Err(batch_summary_error(
            "partial_failure",
            &format!(
                "batch completed with partial failure ({ok_count} succeeded, {err_count} failed out of {total})"
            ),
            "Inspect lines with \"ok\":false in the NDJSON output",
            total,
            ok_count,
            err_count,
            deduped.deduplicated,
        ));
    }
    Err(batch_summary_error(
        "batch_failed",
        &format!("all {total} URLs failed in batch fetch"),
        "Inspect lines with \"ok\":false in the NDJSON output",
        total,
        0,
        err_count,
        deduped.deduplicated,
    ))
}

// ---------------------------------------------------------------------------
// `--explain` dry-run plan builder (strictly zero network I/O)
// ---------------------------------------------------------------------------

fn fetch_tier_name(tier: FetchTier) -> &'static str {
    match tier {
        FetchTier::Auto => "auto",
        FetchTier::Http => "http",
        FetchTier::Browser => "browser",
        FetchTier::Headed => "headed",
    }
}

fn daemon_tier_name(tier: rustscrapling_daemon::FetchTier) -> &'static str {
    match tier {
        rustscrapling_daemon::FetchTier::Auto => "auto",
        rustscrapling_daemon::FetchTier::Http => "http",
        rustscrapling_daemon::FetchTier::Browser => "browser",
        rustscrapling_daemon::FetchTier::Headed => "headed",
    }
}

fn daemon_db_path(state_file: &std::path::Path) -> Option<PathBuf> {
    let mut name = state_file.file_name()?.to_os_string();
    name.push(".sqlite3");
    Some(state_file.with_file_name(name))
}

fn lookup_learned_route(
    state_file: &std::path::Path,
    host: &str,
) -> Option<(rustscrapling_daemon::FetchTier, u64)> {
    let db = daemon_db_path(state_file)?;
    if !db.is_file() {
        return None;
    }
    let routes = rustscrapling_daemon::learned_routes(&db).ok()?;
    routes
        .into_iter()
        .find(|(h, _, _)| h.eq_ignore_ascii_case(host))
        .map(|(_, tier, expires_in_s)| (tier, expires_in_s))
}

fn daemon_incompatible_reasons(options: &RequestOptions) -> Vec<&'static str> {
    let mut reasons = Vec::new();
    if options.direct {
        reasons.push("direct");
    }
    if options.proxy.is_some() {
        reasons.push("proxy");
    }
    if options.impersonate.is_some() {
        reasons.push("impersonate");
    }
    if options.retries != 2 {
        reasons.push("retries_override");
    }
    if options.timeout != 30 {
        reasons.push("timeout_override");
    }
    if options.http3 {
        reasons.push("http3");
    }
    if options.no_redirects {
        reasons.push("no_redirects");
    }
    if options.ca_bundle.is_some() {
        reasons.push("ca_bundle");
    }
    if options.chrome_path.is_some() {
        reasons.push("chrome_path");
    }
    if options.obscura_path.is_some() {
        reasons.push("obscura_path");
    }
    if options.cdp_url.is_some() {
        reasons.push("cdp_url");
    }
    if options.data.is_some() {
        reasons.push("data");
    }
    if options.init_script.is_some() {
        reasons.push("init_script");
    }
    if options.network_idle {
        reasons.push("network_idle");
    }
    if options.wait.is_some() {
        reasons.push("wait");
    }
    if options.wait_selector.is_some() {
        reasons.push("wait_selector");
    }
    if options.chrome_no_sandbox {
        reasons.push("chrome_no_sandbox");
    }
    if options.timezone.is_some() {
        reasons.push("timezone");
    }
    if options.locale.is_some() {
        reasons.push("locale");
    }
    if options.accept_language.is_some() {
        reasons.push("accept_language");
    }
    if options.geoip_db.is_some() {
        reasons.push("geoip_db");
    }
    if options.archive_fallback {
        reasons.push("archive_fallback");
    }
    if options.warmup {
        reasons.push("warmup");
    }
    reasons
}

/// Redact username/password from a proxy URL so credentials are never printed.
pub fn redact_proxy_url(raw: &str) -> String {
    let trimmed = raw.trim();
    match Url::parse(trimmed) {
        Ok(mut parsed) => {
            if !parsed.username().is_empty() || parsed.password().is_some() {
                let _ = parsed.set_username("redacted");
                let _ = parsed.set_password(None);
            }
            parsed.to_string()
        }
        Err(_) => "<unparseable-proxy>".to_owned(),
    }
}

fn env_proxy_present() -> bool {
    [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ]
    .into_iter()
    .any(|var| {
        std::env::var(var)
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
    })
}

fn is_syntactically_non_public_host(parsed: &Url) -> bool {
    match parsed.host() {
        Some(Host::Domain(d)) => {
            let low = d.trim_end_matches('.').to_ascii_lowercase();
            low == "localhost" || low.ends_with(".localhost")
        }
        Some(Host::Ipv4(ip)) => {
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_unspecified()
                || ip.is_broadcast()
                || ip.is_multicast()
        }
        Some(Host::Ipv6(ip)) => {
            ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() || {
                let seg0 = ip.segments()[0];
                // Unique local (fc00::/7) or link-local unicast (fe80::/10)
                (seg0 & 0xfe00) == 0xfc00 || (seg0 & 0xffc0) == 0xfe80
            }
        }
        None => false,
    }
}

fn build_explain_plan(
    command: ExplainCommand,
    url: &str,
    options: &RequestOptions,
    lb: Option<&LimitBreakRuntime>,
) -> Result<Value, String> {
    let parsed = validate_http_url(url)?;
    let canonical = normalize_url(url);
    let host = parsed
        .host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase());
    let mut warnings: Vec<String> = Vec::new();

    // 1. Playbook match (pure in-memory index lookup)
    let matched_pb = lb.and_then(|runtime| runtime.match_playbook_url(&canonical));
    let playbook_preferred = matched_pb.and_then(|pb| pb.preferred_tier);
    let playbook_json = match matched_pb {
        Some(pb) => json!({
            "matched": true,
            "id": pb.spec.id,
            "domain_pattern": pb.spec.domain_pattern,
            "preferred_tier": pb.preferred_tier.map(fetch_tier_name),
            "wait_selector": pb.spec.wait_selector,
        }),
        None => json!({
            "matched": false,
            "id": null,
            "domain_pattern": null,
            "preferred_tier": null,
            "wait_selector": null,
        }),
    };

    // 2. Local daemon state & read-only learned route lookup (ZERO IPC/socket!)
    let state_file = daemon::state_file();
    let state_file_present = state_file.is_file();
    let learned = host
        .as_deref()
        .and_then(|h| lookup_learned_route(&state_file, h));
    let learned_json = learned.map(|(tier, expires_in_s)| {
        json!({
            "tier": daemon_tier_name(tier),
            "expires_in_s": expires_in_s,
            "source": "daemon_db",
        })
    });

    // 3. Effective starting tier & escalation order
    let (effective_tier, escalation_order): (&'static str, Vec<&'static str>) = match command {
        ExplainCommand::Get => ("http", vec!["http"]),
        ExplainCommand::Fetch | ExplainCommand::Stealth => ("browser", vec!["browser"]),
        ExplainCommand::Auto => {
            if let Some((learned_tier, _)) = learned {
                let name = daemon_tier_name(learned_tier);
                if matches!(
                    learned_tier,
                    rustscrapling_daemon::FetchTier::Browser
                        | rustscrapling_daemon::FetchTier::Headed
                ) {
                    (name, vec![name])
                } else {
                    ("http", vec!["http", "browser"])
                }
            } else if let Some(pb_tier) = playbook_preferred {
                let name = fetch_tier_name(pb_tier);
                if matches!(pb_tier, FetchTier::Browser | FetchTier::Headed) {
                    (name, vec![name])
                } else {
                    ("http", vec!["http", "browser"])
                }
            } else {
                ("http", vec!["http", "browser"])
            }
        }
    };

    // 4. Auth grant metadata (read-only; NEVER reads or prints cookie values or emails)
    let auth_json = match AuthStore::open_default() {
        Ok(store) => match store.grant_for_url(&canonical) {
            Ok(Some(grant)) => json!({
                "granted": true,
                "domain": grant.domain,
                "session": grant.session,
                "provider": grant.provider,
                "daemon_auth_enabled": daemon_auth_enabled(),
                "earliest_cookie_expiry_unix_s": grant.earliest_cookie_expiry_unix_s,
            }),
            Ok(None) => json!({
                "granted": false,
                "domain": null,
                "session": null,
                "provider": null,
                "daemon_auth_enabled": daemon_auth_enabled(),
                "earliest_cookie_expiry_unix_s": null,
            }),
            Err(e) => {
                warnings.push(format!("auth grant check skipped ({})", e.kind.as_str()));
                json!({
                    "granted": false,
                    "domain": null,
                    "session": null,
                    "provider": null,
                    "daemon_auth_enabled": daemon_auth_enabled(),
                    "earliest_cookie_expiry_unix_s": null,
                })
            }
        },
        Err(e) => {
            warnings.push(format!("auth store unavailable ({})", e.kind.as_str()));
            json!({
                "granted": false,
                "domain": null,
                "session": null,
                "provider": null,
                "daemon_auth_enabled": daemon_auth_enabled(),
                "earliest_cookie_expiry_unix_s": null,
            })
        }
    };

    // 5. Public-only & proxy configuration (credentials always redacted)
    let public_only = policy::public_only();
    let effective_direct = options.direct || public_only;
    let env_proxy = !effective_direct && env_proxy_present();
    let lb_proxy_pool = if effective_direct {
        0
    } else {
        lb.map_or(0, |r| r.proxies().len())
    };
    let explicit_proxy_redacted = options.proxy.as_deref().map(redact_proxy_url);
    let proxy_mode = if public_only && !options.direct {
        "direct_forced_by_public_only"
    } else if options.direct {
        "direct"
    } else if options.proxy.is_some() {
        "explicit"
    } else if lb_proxy_pool > 0 {
        "limitbreak_pool"
    } else if env_proxy {
        "env"
    } else {
        "none"
    };

    if public_only && is_syntactically_non_public_host(&parsed) {
        warnings.push(
            "RUSTSCRAPLING_PUBLIC_ONLY is enabled; loopback/private destinations will be refused at connect time"
                .to_owned(),
        );
    }
    if public_only && options.proxy.is_some() {
        warnings.push(
            "RUSTSCRAPLING_PUBLIC_ONLY is enabled; explicit --proxy will be refused at connect time"
                .to_owned(),
        );
    }

    // 6. robots.txt policy
    let profile_obey = lb.and_then(|r| r.effective_obey_robots());
    let (obey_robots, robots_policy, robots_source) = match profile_obey {
        Some(false) => (false, "ignore", "profile"),
        Some(true) => (true, "obey", "profile"),
        None => (true, "obey", "default"),
    };

    // 7. Daemon compatibility
    let daemon_compat = network::daemon_compatible(options);
    let incompatible_reasons = daemon_incompatible_reasons(options);

    Ok(json!({
        "schema_version": 1,
        "mode": "explain",
        "dry_run": true,
        "network_performed": false,
        "command": command.as_str(),
        "url": url,
        "canonical_url": canonical,
        "host": host,
        "tier": {
            "requested": command.requested_tier(),
            "effective": effective_tier,
            "learned": learned_json,
            "playbook_preferred": playbook_preferred.map(fetch_tier_name),
            "escalation_order": escalation_order,
            "stealth": command.is_stealth(),
        },
        "playbook": playbook_json,
        "auth": auth_json,
        "daemon": {
            "compatible": daemon_compat,
            "state_file_present": state_file_present,
            "incompatible_reasons": incompatible_reasons,
        },
        "proxy": {
            "mode": proxy_mode,
            "direct": effective_direct,
            "explicit_proxy": options.proxy.is_some(),
            "explicit_proxy_redacted": explicit_proxy_redacted,
            "env_proxy_present": env_proxy,
            "limitbreak_proxy_pool_size": lb_proxy_pool,
        },
        "robots": {
            "obey_robots": obey_robots,
            "policy": robots_policy,
            "source": robots_source,
        },
        "timeout_s": options.timeout,
        "retries": options.retries,
        "follow_redirects": !options.no_redirects,
        "http3": options.http3,
        "max_chars": options.max_chars,
        "public_only": public_only,
        "limitbreak": crate::limitbreak::status_json(lb),
        "warnings": warnings,
    }))
}

fn run_explain_single(
    command: ExplainCommand,
    url: &str,
    options: &RequestOptions,
) -> Result<(), String> {
    if command.is_http_only() {
        network::refuse_browser_only_options(options)?;
    }
    if options.timeout == 0 {
        return Err(typed_error(
            "invalid_request",
            "timeout must be positive",
            "Set --timeout to a positive number",
        ));
    }
    let lb = options.limitbreak.resolve()?;
    let plan = build_explain_plan(command, url, options, lb.as_deref())?;
    let rendered = serde_json::to_string_pretty(&plan)
        .map_err(|e| typed_error("io", &format!("serializing explain plan: {e}"), "Retry"))?;
    if let Some(path) = &options.out {
        std::fs::write(path, format!("{rendered}\n")).map_err(|e| {
            typed_error(
                "io",
                &format!("writing {}: {e}", path.display()),
                "Check --out permissions and path",
            )
        })?;
        println!(
            "{}",
            json!({
                "schema_version": 1,
                "saved_to": path.to_string_lossy(),
                "mode": "explain",
                "chars": rendered.chars().count(),
            })
        );
        return Ok(());
    }
    println!("{rendered}");
    Ok(())
}

fn run_explain_batch(
    command: ExplainCommand,
    positional: &[String],
    batch: &BatchArgs,
    options: &RequestOptions,
    no_input: bool,
) -> Result<(), String> {
    if command.is_http_only() {
        network::refuse_browser_only_options(options)?;
    }
    if options.timeout == 0 {
        return Err(typed_error(
            "invalid_request",
            "timeout must be positive",
            "Set --timeout to a positive number",
        ));
    }
    let _ = validate_batch_concurrency(batch.concurrency)?;
    let lb = options.limitbreak.resolve()?;
    let deduped = collect_batch_urls(positional, batch.stdin, no_input)?;

    let mut out: Box<dyn Write> = if let Some(path) = &options.out {
        let file = File::create(path).map_err(|e| {
            typed_error(
                "io",
                &format!("creating {}: {e}", path.display()),
                "Check --out permissions and parent directory",
            )
        })?;
        Box::new(BufWriter::new(file))
    } else {
        Box::new(io::stdout())
    };

    let total = deduped.urls.len();
    let mut succeeded = 0usize;
    let mut failed = 0usize;
    for (index, url) in deduped.urls.into_iter().enumerate() {
        let line_val = match build_explain_plan(command, &url, options, lb.as_deref()) {
            Ok(plan) => {
                succeeded += 1;
                json!({
                    "schema_version": 1,
                    "index": index,
                    "url": url,
                    "ok": true,
                    "result": plan,
                })
            }
            Err(err) => {
                failed += 1;
                json!({
                    "schema_version": 1,
                    "index": index,
                    "url": url,
                    "ok": false,
                    "error": extract_error_object(err),
                })
            }
        };
        let encoded = serde_json::to_string(&line_val)
            .map_err(|e| typed_error("io", &format!("serializing explain record: {e}"), "Retry"))?;
        writeln!(out, "{encoded}")
            .and_then(|()| out.flush())
            .map_err(|e| {
                typed_error(
                    "io",
                    &format!("writing explain NDJSON: {e}"),
                    "Check stdout or --out permissions",
                )
            })?;
    }

    if let Some(path) = &options.out {
        println!(
            "{}",
            json!({
                "schema_version": 1,
                "saved_to": path.to_string_lossy(),
                "mode": "explain",
                "format": "ndjson",
                "total": total,
                "succeeded": succeeded,
                "failed": failed,
                "deduplicated": deduped.deduplicated,
            })
        );
    }

    if failed == 0 {
        return Ok(());
    }
    if succeeded > 0 {
        return Err(batch_summary_error(
            "partial_failure",
            &format!("explain batch found {failed} invalid URL(s) out of {total}"),
            "Inspect lines with \"ok\":false in the NDJSON output",
            total,
            succeeded,
            failed,
            deduped.deduplicated,
        ));
    }
    Err(batch_summary_error(
        "batch_failed",
        &format!("all {total} URLs were invalid in explain batch"),
        "Inspect lines with \"ok\":false in the NDJSON output",
        total,
        0,
        failed,
        deduped.deduplicated,
    ))
}

// ---------------------------------------------------------------------------
// Non-interactive fail-fast guards (`--no-input` / non-TTY)
// ---------------------------------------------------------------------------

fn safe_auth_target_hint(target: &str) -> String {
    if let Some(provider) = AuthProvider::parse(target) {
        return provider.as_str().to_owned();
    }
    if let Ok(mut parsed) = Url::parse(target.trim()) {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        parsed.set_query(None);
        parsed.set_fragment(None);
        return parsed.to_string();
    }
    "<TARGET>".to_owned()
}

fn check_interactive_auth_login(
    no_input: bool,
    stdin_is_tty: bool,
    target: &str,
    session: &str,
) -> Result<(), String> {
    if !no_input && stdin_is_tty {
        return Ok(());
    }
    let safe_target = safe_auth_target_hint(target);
    let suggested = if session == "default" {
        format!("rustscrapling auth login {safe_target}")
    } else {
        format!("rustscrapling auth login {safe_target} --session {session}")
    };
    let message = if no_input {
        "auth login requires an interactive session, refused because --no-input is set"
    } else {
        "auth login requires an interactive terminal (stdin is not a TTY)"
    };
    Err(json!({
        "schema_version": 1,
        "error": {
            "kind": "auth_required",
            "reason": "non_interactive",
            "no_input": no_input,
            "stdin_is_tty": stdin_is_tty,
            "message": message,
            "hint": format!("Run `{suggested}` in an interactive terminal, or pass `--dry-run` to inspect the launch plan"),
            "suggested_command": suggested,
        }
    })
    .to_string())
}

/// Fail fast before launching interactive Chrome in `auth login` when running
/// under `--no-input` or without a TTY on stdin. Callers should skip this guard
/// when `--dry-run` is active so non-TTY plan checks continue to work.
pub fn require_interactive_auth_login(
    no_input: bool,
    target: &str,
    session: &str,
) -> Result<(), String> {
    check_interactive_auth_login(no_input, io::stdin().is_terminal(), target, session)
}

/// Fail fast on `shell` if `--no-input` is active and stdin would open an
/// interactive prompt (piped scripts and `-c <code>` remain allowed).
pub fn guard_no_input_shell(no_input: bool, has_inline_code: bool) -> Result<(), String> {
    if no_input && !has_inline_code && io::stdin().is_terminal() {
        return Err(typed_error(
            "invalid_arguments",
            "shell cannot open an interactive prompt when --no-input is set",
            "Pass `-c <COMMAND>` or pipe commands on stdin",
        ));
    }
    Ok(())
}

/// Fail fast on commands that fall back to reading from stdin when `--no-input`
/// is set and stdin is an interactive TTY (piped stdin remains allowed).
pub fn guard_no_input_stdin(
    no_input: bool,
    has_file_source: bool,
    command_name: &str,
    hint: &str,
) -> Result<(), String> {
    if no_input && !has_file_source && io::stdin().is_terminal() {
        return Err(typed_error(
            "invalid_arguments",
            &format!("{command_name} cannot wait for interactive stdin when --no-input is set"),
            hint,
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn normalize_and_deduplicate_strips_fragments_lowercases_host_and_drops_default_ports() {
        let input = "\n\
            # leading comment\n\
            https://Example.COM:443/docs/page?b=2&a=1#intro\n\
            HTTPS://example.com./docs/page?b=2&a=1#footer\n\
               # indented comment\n\
            http://example.com:80/other\n\
            http://example.com/other#dup\n\
            not-a-url\n\
            not-a-url\n\
        ";
        let lines = read_urls_from_reader(Cursor::new(input)).unwrap();
        assert_eq!(lines.len(), 6);
        let deduped = deduplicate_urls(lines);
        assert_eq!(
            deduped.urls,
            vec![
                "https://example.com/docs/page?b=2&a=1",
                "http://example.com/other",
                "not-a-url",
            ]
        );
        assert_eq!(deduped.deduplicated, 3);
    }

    #[test]
    fn redact_proxy_url_never_exposes_credentials() {
        let redacted = redact_proxy_url("http://alice:s3cr3t@proxy.example.com:8080/path");
        assert!(!redacted.contains("alice"));
        assert!(!redacted.contains("s3cr3t"));
        assert!(redacted.contains("redacted@proxy.example.com:8080"));
        assert_eq!(
            redact_proxy_url("http://proxy.example.com:8080"),
            "http://proxy.example.com:8080/"
        );
    }

    #[test]
    fn interactive_auth_guard_matrix_and_secret_redaction() {
        // Allowed only when interactive TTY and --no-input is false.
        assert!(check_interactive_auth_login(false, true, "google", "default").is_ok());

        for (no_input, is_tty) in [(true, true), (true, false), (false, false)] {
            let err = check_interactive_auth_login(
                no_input,
                is_tty,
                "https://user:pw@idp.example.test/auth?token=secret#frag",
                "work",
            )
            .unwrap_err();
            let parsed: Value = serde_json::from_str(&err).unwrap();
            assert_eq!(parsed["schema_version"], 1);
            assert_eq!(parsed["error"]["kind"], "auth_required");
            assert_eq!(parsed["error"]["reason"], "non_interactive");
            assert_eq!(parsed["error"]["no_input"], no_input);
            assert_eq!(parsed["error"]["stdin_is_tty"], is_tty);
            let cmd = parsed["error"]["suggested_command"].as_str().unwrap();
            assert!(cmd.contains("auth login https://idp.example.test/auth --session work"));
            assert!(!err.contains("pw"));
            assert!(!err.contains("secret"));
        }
    }

    #[test]
    fn batch_checkpoint_persists_atomically_and_reloads_normalized_urls() {
        let dir = std::env::temp_dir().join(format!(
            "rustscrapling-batch-checkpoint-unit-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let cp_path = dir.join("nested").join("progress.json");

        let mut cp = BatchCheckpoint::load_or_new(cp_path.clone()).unwrap();
        assert!(!cp.is_completed("https://example.com/a"));

        cp.mark_completed(normalize_url("HTTPS://Example.COM/a#frag"))
            .unwrap();
        cp.mark_completed(normalize_url("https://example.com/b"))
            .unwrap();
        // Duplicate mark is a no-op
        cp.mark_completed(normalize_url("https://example.com/a"))
            .unwrap();

        let reloaded = BatchCheckpoint::load_or_new(cp_path.clone()).unwrap();
        assert!(reloaded.is_completed("https://example.com/a"));
        assert!(reloaded.is_completed("https://example.com/b"));
        assert!(!reloaded.is_completed("https://example.com/c"));
        assert_eq!(reloaded.ordered.len(), 2);

        // Malformed checkpoint returns typed invalid_checkpoint error
        std::fs::write(&cp_path, "{not-valid-json").unwrap();
        let err = BatchCheckpoint::load_or_new(cp_path.clone())
            .err()
            .expect("corrupt checkpoint must fail");
        let parsed: Value = serde_json::from_str(&err).unwrap();
        assert_eq!(parsed["error"]["kind"], "invalid_checkpoint");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrency_bounds_reject_zero_and_above_max() {
        assert!(validate_batch_concurrency(0).is_err());
        assert!(validate_batch_concurrency(1).is_ok());
        assert!(validate_batch_concurrency(MAX_BATCH_CONCURRENCY).is_ok());
        assert!(validate_batch_concurrency(MAX_BATCH_CONCURRENCY + 1).is_err());
    }
}
