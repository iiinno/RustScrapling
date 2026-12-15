//! Batch URL acquisition (`--stdin` / multi-URL NDJSON), `--explain` dry-run
//! execution plans, and non-interactive fail-fast guards (Issue #247).
//!
//! Exit-code contract for batch mode (`auto` / `get` with `--stdin` or >1 URL):
//! - `0`: every deduplicated URL succeeded.
//! - `1`: one or more URLs failed. `stdout` always remains strictly valid NDJSON
//!   (one line per deduplicated URL, `schema_version: 1`); `stderr` carries a
//!   typed JSON summary (`error.kind` is `"partial_failure"` when at least one
//!   URL succeeded, or `"batch_failed"` when all URLs failed).

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufWriter, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use clap::Args;
use rustscrapling_fetch::auth::{daemon_auth_enabled, AuthProvider, AuthStore};
use rustscrapling_fetch::{AimdConfig, FetchTier, HostRateController, LimitBreakRuntime};
use serde_json::{json, Value};
use url::{Host, Url};

/// Buffered I/O capacity for high-throughput NDJSON batch streams.
const NDJSON_BUF_CAPACITY: usize = 64 * 1024;

/// Serialize a successful batch NDJSON record directly into a reusable byte
/// buffer with zero intermediate `serde_json::Map` or `String` allocations.
#[inline]
fn write_batch_ok_ndjson_line(
    buf: &mut Vec<u8>,
    index: usize,
    url: &str,
    result: &Value,
) -> serde_json::Result<()> {
    buf.clear();
    let _ = std::io::Write::write_fmt(
        buf,
        format_args!("{{\"schema_version\":1,\"index\":{index},\"url\":"),
    );
    serde_json::to_writer(&mut *buf, url)?;
    buf.extend_from_slice(b",\"ok\":true,\"result\":");
    serde_json::to_writer(&mut *buf, result)?;
    buf.extend_from_slice(b"}\n");
    Ok(())
}

/// Serialize a failed batch NDJSON record directly into a reusable byte buffer
/// with zero intermediate `serde_json::Map` or `String` allocations.
#[inline]
fn write_batch_err_ndjson_line(
    buf: &mut Vec<u8>,
    index: usize,
    url: &str,
    error: &Value,
) -> serde_json::Result<()> {
    buf.clear();
    let _ = std::io::Write::write_fmt(
        buf,
        format_args!("{{\"schema_version\":1,\"index\":{index},\"url\":"),
    );
    serde_json::to_writer(&mut *buf, url)?;
    buf.extend_from_slice(b",\"ok\":false,\"error\":");
    serde_json::to_writer(&mut *buf, error)?;
    buf.extend_from_slice(b"}\n");
    Ok(())
}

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
    mut doc: Value,
    request_url: &str,
    format: OutputFormat,
    max_chars: Option<usize>,
) -> Value {
    match format {
        OutputFormat::Md | OutputFormat::Text => {
            let Some(obj) = doc.as_object_mut() else {
                return doc;
            };
            let mut out = serde_json::Map::with_capacity(8);
            if let Some(final_url) = obj.get("url").and_then(Value::as_str) {
                if final_url != request_url {
                    if let Some(url_val) = obj.remove("url") {
                        out.insert("final_url".to_owned(), url_val);
                    }
                }
            }
            if let Some(status) = obj.remove("status") {
                out.insert("status".to_owned(), status);
            }
            let title_val = obj
                .get_mut("metadata")
                .and_then(Value::as_object_mut)
                .and_then(|m| m.remove("title"))
                .filter(|v| !v.is_null())
                .or_else(|| obj.remove("title").filter(|v| !v.is_null()));
            if let Some(outline) = obj.remove("outline") {
                if let Some(title) = title_val {
                    out.insert("title".to_owned(), title);
                }
                out.insert("outline".to_owned(), outline);
                return Value::Object(out);
            }
            if let Some(section) = obj.remove("section") {
                out.insert("section".to_owned(), section);
            }
            if let Some(sections) = obj.remove("sections") {
                out.insert("sections".to_owned(), sections);
            }
            if let Some(matches) = obj
                .get_mut("query")
                .and_then(Value::as_object_mut)
                .and_then(|q| q.remove("matches"))
            {
                out.insert("query_matches".to_owned(), matches);
            }
            let field = if matches!(format, OutputFormat::Md) {
                "markdown"
            } else {
                "text"
            };
            let mut truncated = obj.get("truncated").and_then(Value::as_bool) == Some(true);
            let body_val = obj
                .get_mut("content")
                .and_then(Value::as_object_mut)
                .and_then(|c| c.remove(field))
                .map(|val| {
                    if let (Some(limit), Some(s)) = (max_chars, val.as_str()) {
                        if limit > 0 {
                            let res = crate::output_controls::smart_truncate_markdown(s, limit);
                            if res.truncated {
                                truncated = true;
                                return Value::String(res.text);
                            }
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
                        first == t || first.strip_prefix("# ") == Some(t)
                    });
                if !redundant {
                    out.insert("title".to_owned(), title);
                }
            }
            if let Some(body) = body_val {
                out.insert(field.to_owned(), body);
            }
            if truncated {
                out.insert("truncated".to_owned(), Value::Bool(true));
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

/// Percentile latency summary computed from per-URL request durations (ms).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LatencyStats {
    pub count: usize,
    pub min_ms: u64,
    pub p50_ms: u64,
    pub p95_ms: u64,
    pub max_ms: u64,
}

#[inline]
fn nearest_rank_index(n: usize, pct: usize) -> usize {
    debug_assert!(n > 0);
    (pct * n).div_ceil(100).clamp(1, n) - 1
}

/// Compute `min`, `p50`, `p95`, and `max` latency statistics in milliseconds.
///
/// Uses linear-time `select_nth_unstable` partitioning rather than a full sort.
pub fn compute_latency_stats(samples_ms: &[u64]) -> Option<LatencyStats> {
    let n = samples_ms.len();
    if n == 0 {
        return None;
    }
    let mut buf = samples_ms.to_vec();
    let idx95 = nearest_rank_index(n, 95);
    let idx50 = nearest_rank_index(n, 50);

    let (left, p95_ref, right) = buf.select_nth_unstable(idx95);
    let p95_ms = *p95_ref;
    let max_ms = right.iter().copied().max().unwrap_or(p95_ms);

    let (p50_ms, min_ms) = if idx50 == idx95 {
        let min_v = left.iter().copied().min().unwrap_or(p95_ms);
        (p95_ms, min_v)
    } else {
        let (left2, p50_ref, _) = left.select_nth_unstable(idx50);
        let p50 = *p50_ref;
        let min_v = left2.iter().copied().min().unwrap_or(p50);
        (p50, min_v)
    };

    Some(LatencyStats {
        count: n,
        min_ms,
        p50_ms,
        p95_ms,
        max_ms,
    })
}

/// Grouped failure category with occurrence count and actionable hint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailureGroup {
    pub kind: String,
    pub count: usize,
    pub hint: String,
}

/// Structured telemetry for a completed batch run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchTelemetry {
    pub total: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub skipped: usize,
    pub deduplicated: usize,
    pub wall_ms: u64,
    pub latency: Option<LatencyStats>,
    pub failure_groups: Vec<FailureGroup>,
}

#[inline]
fn write_duration_compact(out: &mut String, ms: u64) {
    if ms < 1_000 {
        let _ = write!(out, "{ms}ms");
    } else {
        let _ = write!(out, "{:.2}s", ms as f64 / 1_000.0);
    }
}

struct SummaryAnsiCache {
    bold_summary: String,
    dim_zero_failed: String,
    cyan_latency: String,
    yellow_failures: String,
    green_pre: String,
    green_suf: String,
    red_pre: String,
    red_suf: String,
    dim_pre: String,
    dim_suf: String,
}

fn summary_ansi_cache() -> &'static SummaryAnsiCache {
    static CACHE: std::sync::OnceLock<SummaryAnsiCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        use crate::ai_ergonomics::{
            style_bold, style_cyan, style_dim, style_green, style_red, style_yellow,
        };
        fn split_wrap(wrapped: String) -> (String, String) {
            match wrapped.split_once('\0') {
                Some((pre, suf)) => (pre.to_owned(), suf.to_owned()),
                None => (String::new(), String::new()),
            }
        }
        let (green_pre, green_suf) = split_wrap(style_green("\0", true));
        let (red_pre, red_suf) = split_wrap(style_red("\0", true));
        let (dim_pre, dim_suf) = split_wrap(style_dim("\0", true));
        SummaryAnsiCache {
            bold_summary: style_bold("Batch summary:", true),
            dim_zero_failed: style_dim("0 failed", true),
            cyan_latency: style_cyan("Latency:", true),
            yellow_failures: style_yellow("Failures by kind:", true),
            green_pre,
            green_suf,
            red_pre,
            red_suf,
            dim_pre,
            dim_suf,
        }
    })
}

/// Format a crisp, scannable batch summary with success/failure breakdown,
/// p50/p95 latency line, and grouped failure hints.
///
/// When `use_color` is `false`, output is 100% ANSI-free for piped/machine use.
pub fn format_batch_summary(telemetry: &BatchTelemetry, use_color: bool) -> String {
    let cap = 160
        + if telemetry.latency.is_some() { 64 } else { 0 }
        + telemetry.failure_groups.len() * 64
        + if use_color {
            96 + telemetry.failure_groups.len() * 12
        } else {
            0
        };
    let mut out = String::with_capacity(cap);

    if use_color {
        let ansi = summary_ansi_cache();
        let _ = write!(
            out,
            "{} {}{}/{} succeeded{}, ",
            ansi.bold_summary, ansi.green_pre, telemetry.succeeded, telemetry.total, ansi.green_suf
        );
        if telemetry.failed == 0 {
            out.push_str(&ansi.dim_zero_failed);
        } else {
            let _ = write!(
                out,
                "{}{} failed{}",
                ansi.red_pre, telemetry.failed, ansi.red_suf
            );
        }
    } else {
        let _ = write!(
            out,
            "Batch summary: {}/{} succeeded, {} failed",
            telemetry.succeeded, telemetry.total, telemetry.failed
        );
    }

    if telemetry.skipped > 0 || telemetry.deduplicated > 0 {
        out.push_str(" (");
        if telemetry.skipped > 0 {
            let _ = write!(out, "{} skipped", telemetry.skipped);
            if telemetry.deduplicated > 0 {
                out.push_str(", ");
            }
        }
        if telemetry.deduplicated > 0 {
            let _ = write!(out, "{} deduplicated", telemetry.deduplicated);
        }
        out.push(')');
    }

    if use_color {
        let ansi = summary_ansi_cache();
        out.push(' ');
        out.push_str(&ansi.dim_pre);
        out.push_str("in ");
        write_duration_compact(&mut out, telemetry.wall_ms);
        out.push_str(&ansi.dim_suf);
    } else {
        out.push_str(" in ");
        write_duration_compact(&mut out, telemetry.wall_ms);
    }

    if let Some(lat) = telemetry.latency {
        if use_color {
            let ansi = summary_ansi_cache();
            out.push('\n');
            out.push_str(&ansi.cyan_latency);
            out.push_str(" p50 ");
        } else {
            out.push_str("\nLatency: p50 ");
        }
        write_duration_compact(&mut out, lat.p50_ms);
        out.push_str(" | p95 ");
        write_duration_compact(&mut out, lat.p95_ms);
        out.push_str(" | min ");
        write_duration_compact(&mut out, lat.min_ms);
        out.push_str(" | max ");
        write_duration_compact(&mut out, lat.max_ms);
    }

    if !telemetry.failure_groups.is_empty() {
        if use_color {
            let ansi = summary_ansi_cache();
            out.push('\n');
            out.push_str(&ansi.yellow_failures);
            for group in &telemetry.failure_groups {
                let _ = write!(
                    out,
                    "\n  - {}{}{} ({}): {}",
                    ansi.red_pre, group.kind, ansi.red_suf, group.count, group.hint
                );
            }
        } else {
            out.push_str("\nFailures by kind:");
            for group in &telemetry.failure_groups {
                let _ = write!(
                    out,
                    "\n  - {} ({}): {}",
                    group.kind, group.count, group.hint
                );
            }
        }
    }

    out
}

#[allow(clippy::too_many_arguments)]
fn batch_summary_error(
    kind: &str,
    message: &str,
    hint: &str,
    total: usize,
    succeeded: usize,
    failed: usize,
    deduplicated: usize,
    telemetry: Option<&BatchTelemetry>,
) -> String {
    let mut err_obj = serde_json::Map::with_capacity(12);
    err_obj.insert("kind".to_owned(), json!(kind));
    err_obj.insert("message".to_owned(), json!(message));
    err_obj.insert("hint".to_owned(), json!(hint));
    err_obj.insert("total".to_owned(), json!(total));
    err_obj.insert("succeeded".to_owned(), json!(succeeded));
    err_obj.insert("failed".to_owned(), json!(failed));
    err_obj.insert("deduplicated".to_owned(), json!(deduplicated));

    if let Some(t) = telemetry {
        err_obj.insert("wall_ms".to_owned(), json!(t.wall_ms));
        if let Some(lat) = t.latency {
            err_obj.insert(
                "latency_ms".to_owned(),
                json!({
                    "count": lat.count,
                    "min": lat.min_ms,
                    "p50": lat.p50_ms,
                    "p95": lat.p95_ms,
                    "max": lat.max_ms,
                }),
            );
        }
        if !t.failure_groups.is_empty() {
            let breakdown: Vec<Value> = t
                .failure_groups
                .iter()
                .map(|g| {
                    json!({
                        "kind": g.kind,
                        "count": g.count,
                        "hint": g.hint,
                    })
                })
                .collect();
            err_obj.insert("failure_breakdown".to_owned(), Value::Array(breakdown));
        }
        err_obj.insert("summary".to_owned(), json!(format_batch_summary(t, false)));
    }

    json!({
        "schema_version": 1,
        "error": Value::Object(err_obj),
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
    if parsed.fragment().is_some() {
        parsed.set_fragment(None);
    }
    if let Some(Host::Domain(domain)) = parsed.host() {
        let stripped = domain.trim_end_matches('.');
        if !stripped.is_empty() && stripped.len() != domain.len() {
            let owned = stripped.to_owned();
            let _ = parsed.set_host(Some(&owned));
        }
    }
    parsed.into()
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
    let iter = raw.into_iter();
    let hint = iter.size_hint().0;
    let mut seen = HashSet::with_capacity(hint);
    let mut urls = Vec::with_capacity(hint);
    let mut deduplicated = 0usize;
    for entry in iter {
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

    let flush_per_line = options.out.is_none();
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
        Mutex::new(Box::new(BufWriter::with_capacity(
            NDJSON_BUF_CAPACITY,
            file,
        )))
    } else {
        Mutex::new(Box::new(BufWriter::with_capacity(
            NDJSON_BUF_CAPACITY,
            io::stdout(),
        )))
    };

    let batch_started = Instant::now();
    let pending_count = pending.len();
    let queue: Mutex<VecDeque<(usize, String)>> = Mutex::new(pending);
    let succeeded = AtomicUsize::new(0);
    let failed = AtomicUsize::new(0);
    let latencies_ms: Mutex<Vec<u64>> = Mutex::new(Vec::with_capacity(pending_count));
    let failure_map: Mutex<BTreeMap<String, (usize, String)>> = Mutex::new(BTreeMap::new());
    let write_error: Mutex<Option<String>> = Mutex::new(None);
    let worker_count = concurrency.min(pending_count);

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                let mut line_buf: Vec<u8> = Vec::with_capacity(4_096);
                loop {
                    let item = {
                        let mut guard = queue.lock().unwrap_or_else(|p| p.into_inner());
                        guard.pop_front()
                    };
                    let Some((index, url)) = item else { break };

                    let req_started = Instant::now();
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
                    let elapsed_ms =
                        req_started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
                    {
                        let mut guard = latencies_ms.lock().unwrap_or_else(|p| p.into_inner());
                        guard.push(elapsed_ms);
                    }

                    let is_ok = outcome.is_ok();
                    let serialize_res = match outcome {
                        Ok(doc) => {
                            succeeded.fetch_add(1, Ordering::Relaxed);
                            let compact =
                                compact_batch_result(doc, &url, options.format, options.max_chars);
                            write_batch_ok_ndjson_line(&mut line_buf, index, &url, &compact)
                        }
                        Err(err) => {
                            failed.fetch_add(1, Ordering::Relaxed);
                            let err_obj = compact_batch_error(
                                extract_error_object(err),
                                &url,
                                options.format,
                            );
                            let err_kind = err_obj
                                .get("kind")
                                .and_then(Value::as_str)
                                .unwrap_or("error")
                                .to_owned();
                            let err_hint = err_obj
                                .get("recovery_command")
                                .and_then(Value::as_str)
                                .map(|cmd| format!("Try: {cmd}"))
                                .or_else(|| {
                                    err_obj
                                        .get("hint")
                                        .and_then(Value::as_str)
                                        .map(str::to_owned)
                                })
                                .unwrap_or_else(|| {
                                    "Inspect lines with \"ok\":false in the NDJSON output"
                                        .to_owned()
                                });
                            {
                                let mut guard =
                                    failure_map.lock().unwrap_or_else(|p| p.into_inner());
                                guard
                                    .entry(err_kind)
                                    .and_modify(|(count, _)| *count += 1)
                                    .or_insert((1, err_hint));
                            }
                            write_batch_err_ndjson_line(&mut line_buf, index, &url, &err_obj)
                        }
                    };

                    if let Err(e) = serialize_res {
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

                    let mut out = writer.lock().unwrap_or_else(|p| p.into_inner());
                    let write_res = if flush_per_line {
                        out.write_all(&line_buf).and_then(|()| out.flush())
                    } else {
                        out.write_all(&line_buf)
                    };
                    if let Err(e) = write_res {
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
                }
            });
        }
    });

    if let Err(e) = writer
        .into_inner()
        .unwrap_or_else(|p| p.into_inner())
        .flush()
    {
        return Err(typed_error(
            "io",
            &format!("flushing NDJSON output: {e}"),
            "Check stdout or --out disk space and permissions",
        ));
    }

    if let Some(err) = write_error.into_inner().unwrap_or_else(|p| p.into_inner()) {
        return Err(err);
    }

    let ok_count = succeeded.load(Ordering::Relaxed);
    let err_count = failed.load(Ordering::Relaxed);
    let wall_ms = batch_started
        .elapsed()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64;
    let latency =
        compute_latency_stats(&latencies_ms.into_inner().unwrap_or_else(|p| p.into_inner()));
    let mut failure_groups: Vec<FailureGroup> = failure_map
        .into_inner()
        .unwrap_or_else(|p| p.into_inner())
        .into_iter()
        .map(|(kind, (count, hint))| FailureGroup { kind, count, hint })
        .collect();
    failure_groups.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.kind.cmp(&b.kind)));

    let telemetry = BatchTelemetry {
        total,
        succeeded: ok_count,
        failed: err_count,
        skipped,
        deduplicated: deduped.deduplicated,
        wall_ms,
        latency,
        failure_groups,
    };

    if let Some(path) = &options.out {
        let mut summary = json!({
            "schema_version": 1,
            "saved_to": path.to_string_lossy(),
            "format": "ndjson",
            "total": total,
            "succeeded": ok_count,
            "failed": err_count,
            "deduplicated": deduped.deduplicated,
            "wall_ms": wall_ms,
        });
        if let Some(lat) = latency {
            summary["latency_ms"] = json!({
                "count": lat.count,
                "min": lat.min_ms,
                "p50": lat.p50_ms,
                "p95": lat.p95_ms,
                "max": lat.max_ms,
            });
        }
        if checkpoint.is_some() {
            summary["skipped"] = json!(skipped);
        }
        println!("{summary}");
    }

    if err_count == 0 {
        if io::stderr().is_terminal() {
            eprintln!(
                "{}",
                format_batch_summary(&telemetry, crate::ai_ergonomics::should_color_stderr())
            );
        }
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
            Some(&telemetry),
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
        Some(&telemetry),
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

struct ExplainSharedContext {
    state_file: PathBuf,
    state_file_present: bool,
    auth_store: Result<AuthStore, String>,
    daemon_auth_on: bool,
    public_only: bool,
    effective_direct: bool,
    env_proxy: bool,
    lb_proxy_pool: usize,
    explicit_proxy_redacted: Option<String>,
    proxy_mode: &'static str,
    obey_robots: bool,
    robots_policy: &'static str,
    robots_source: &'static str,
    daemon_compat: bool,
    incompatible_reasons: Vec<&'static str>,
    limitbreak_status: Value,
}

impl ExplainSharedContext {
    fn new(options: &RequestOptions, lb: Option<&LimitBreakRuntime>) -> Self {
        let state_file = daemon::state_file();
        let state_file_present = state_file.is_file();
        let auth_store = AuthStore::open_default().map_err(|e| e.kind.as_str().to_owned());
        let daemon_auth_on = daemon_auth_enabled();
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
        let profile_obey = lb.and_then(|r| r.effective_obey_robots());
        let (obey_robots, robots_policy, robots_source) = match profile_obey {
            Some(false) => (false, "ignore", "profile"),
            Some(true) => (true, "obey", "profile"),
            None => (true, "obey", "default"),
        };
        let daemon_compat = network::daemon_compatible(options);
        let incompatible_reasons = daemon_incompatible_reasons(options);
        let limitbreak_status = crate::limitbreak::status_json(lb);

        Self {
            state_file,
            state_file_present,
            auth_store,
            daemon_auth_on,
            public_only,
            effective_direct,
            env_proxy,
            lb_proxy_pool,
            explicit_proxy_redacted,
            proxy_mode,
            obey_robots,
            robots_policy,
            robots_source,
            daemon_compat,
            incompatible_reasons,
            limitbreak_status,
        }
    }
}

fn build_explain_plan_with_ctx(
    command: ExplainCommand,
    url: &str,
    options: &RequestOptions,
    lb: Option<&LimitBreakRuntime>,
    ctx: &ExplainSharedContext,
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
    let learned = host
        .as_deref()
        .and_then(|h| lookup_learned_route(&ctx.state_file, h));
    let learned_json = learned.map(|(tier, expires_in_s)| {
        json!({
            "tier": daemon_tier_name(tier),
            "expires_in_s": expires_in_s,
            "source": "daemon_db",
        })
    });

    // 3. Effective starting tier & escalation order
    let (effective_tier, escalation_order): (&'static str, &[&'static str]) = match command {
        ExplainCommand::Get => ("http", &["http"]),
        ExplainCommand::Fetch | ExplainCommand::Stealth => ("browser", &["browser"]),
        ExplainCommand::Auto => {
            if let Some((learned_tier, _)) = learned {
                let name = daemon_tier_name(learned_tier);
                if matches!(
                    learned_tier,
                    rustscrapling_daemon::FetchTier::Browser
                        | rustscrapling_daemon::FetchTier::Headed
                ) {
                    (
                        name,
                        if name == "headed" {
                            &["headed"]
                        } else {
                            &["browser"]
                        },
                    )
                } else {
                    ("http", &["http", "browser"])
                }
            } else if let Some(pb_tier) = playbook_preferred {
                let name = fetch_tier_name(pb_tier);
                if matches!(pb_tier, FetchTier::Browser | FetchTier::Headed) {
                    (
                        name,
                        if name == "headed" {
                            &["headed"]
                        } else {
                            &["browser"]
                        },
                    )
                } else {
                    ("http", &["http", "browser"])
                }
            } else {
                ("http", &["http", "browser"])
            }
        }
    };

    // 4. Auth grant metadata (read-only; NEVER reads or prints cookie values or emails)
    let auth_json = match &ctx.auth_store {
        Ok(store) => match store.grant_for_url(&canonical) {
            Ok(Some(grant)) => json!({
                "granted": true,
                "domain": grant.domain,
                "session": grant.session,
                "provider": grant.provider,
                "daemon_auth_enabled": ctx.daemon_auth_on,
                "earliest_cookie_expiry_unix_s": grant.earliest_cookie_expiry_unix_s,
            }),
            Ok(None) => json!({
                "granted": false,
                "domain": null,
                "session": null,
                "provider": null,
                "daemon_auth_enabled": ctx.daemon_auth_on,
                "earliest_cookie_expiry_unix_s": null,
            }),
            Err(e) => {
                warnings.push(format!("auth grant check skipped ({})", e.kind.as_str()));
                json!({
                    "granted": false,
                    "domain": null,
                    "session": null,
                    "provider": null,
                    "daemon_auth_enabled": ctx.daemon_auth_on,
                    "earliest_cookie_expiry_unix_s": null,
                })
            }
        },
        Err(kind) => {
            warnings.push(format!("auth store unavailable ({kind})"));
            json!({
                "granted": false,
                "domain": null,
                "session": null,
                "provider": null,
                "daemon_auth_enabled": ctx.daemon_auth_on,
                "earliest_cookie_expiry_unix_s": null,
            })
        }
    };

    if ctx.public_only && is_syntactically_non_public_host(&parsed) {
        warnings.push(
            "RUSTSCRAPLING_PUBLIC_ONLY is enabled; loopback/private destinations will be refused at connect time"
                .to_owned(),
        );
    }
    if ctx.public_only && options.proxy.is_some() {
        warnings.push(
            "RUSTSCRAPLING_PUBLIC_ONLY is enabled; explicit --proxy will be refused at connect time"
                .to_owned(),
        );
    }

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
            "compatible": ctx.daemon_compat,
            "state_file_present": ctx.state_file_present,
            "incompatible_reasons": ctx.incompatible_reasons,
        },
        "proxy": {
            "mode": ctx.proxy_mode,
            "direct": ctx.effective_direct,
            "explicit_proxy": options.proxy.is_some(),
            "explicit_proxy_redacted": ctx.explicit_proxy_redacted,
            "env_proxy_present": ctx.env_proxy,
            "limitbreak_proxy_pool_size": ctx.lb_proxy_pool,
        },
        "robots": {
            "obey_robots": ctx.obey_robots,
            "policy": ctx.robots_policy,
            "source": ctx.robots_source,
        },
        "timeout_s": options.timeout,
        "retries": options.retries,
        "follow_redirects": !options.no_redirects,
        "http3": options.http3,
        "max_chars": options.max_chars,
        "public_only": ctx.public_only,
        "limitbreak": ctx.limitbreak_status,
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
    let shared = ExplainSharedContext::new(options, lb.as_deref());
    let plan = build_explain_plan_with_ctx(command, url, options, lb.as_deref(), &shared)?;
    let rendered = serde_json::to_string_pretty(&plan)
        .map_err(|e| typed_error("io", &format!("serializing explain plan: {e}"), "Retry"))?;
    if let Some(path) = &options.out {
        let mut with_nl = String::with_capacity(rendered.len() + 1);
        with_nl.push_str(&rendered);
        with_nl.push('\n');
        std::fs::write(path, &with_nl).map_err(|e| {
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
    let shared = ExplainSharedContext::new(options, lb.as_deref());

    let mut out: Box<dyn Write> = if let Some(path) = &options.out {
        let file = File::create(path).map_err(|e| {
            typed_error(
                "io",
                &format!("creating {}: {e}", path.display()),
                "Check --out permissions and parent directory",
            )
        })?;
        Box::new(BufWriter::with_capacity(NDJSON_BUF_CAPACITY, file))
    } else {
        Box::new(BufWriter::with_capacity(NDJSON_BUF_CAPACITY, io::stdout()))
    };

    let total = deduped.urls.len();
    let mut succeeded = 0usize;
    let mut failed = 0usize;
    let mut line_buf: Vec<u8> = Vec::with_capacity(2_048);
    for (index, url) in deduped.urls.into_iter().enumerate() {
        match build_explain_plan_with_ctx(command, &url, options, lb.as_deref(), &shared) {
            Ok(plan) => {
                succeeded += 1;
                write_batch_ok_ndjson_line(&mut line_buf, index, &url, &plan)
            }
            Err(err) => {
                failed += 1;
                let err_obj = extract_error_object(err);
                write_batch_err_ndjson_line(&mut line_buf, index, &url, &err_obj)
            }
        }
        .map_err(|e| typed_error("io", &format!("serializing explain record: {e}"), "Retry"))?;
        out.write_all(&line_buf).map_err(|e| {
            typed_error(
                "io",
                &format!("writing explain NDJSON: {e}"),
                "Check stdout or --out permissions",
            )
        })?;
    }
    out.flush().map_err(|e| {
        typed_error(
            "io",
            &format!("flushing explain NDJSON: {e}"),
            "Check stdout or --out permissions",
        )
    })?;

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
            None,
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
        None,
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

    #[test]
    fn compute_latency_stats_computes_exact_p50_and_p95() {
        assert_eq!(compute_latency_stats(&[]), None);
        assert_eq!(
            compute_latency_stats(&[120]),
            Some(LatencyStats {
                count: 1,
                min_ms: 120,
                p50_ms: 120,
                p95_ms: 120,
                max_ms: 120,
            })
        );

        let samples: Vec<u64> = (1..=20).map(|i| i * 50).collect();
        let stats = compute_latency_stats(&samples).expect("stats");
        assert_eq!(stats.count, 20);
        assert_eq!(stats.min_ms, 50);
        assert_eq!(stats.p50_ms, 500);
        assert_eq!(stats.p95_ms, 950);
        assert_eq!(stats.max_ms, 1000);
    }

    #[test]
    fn format_batch_summary_renders_breakdown_latency_and_grouped_hints() {
        let telemetry = BatchTelemetry {
            total: 10,
            succeeded: 7,
            failed: 3,
            skipped: 1,
            deduplicated: 2,
            wall_ms: 1420,
            latency: Some(LatencyStats {
                count: 9,
                min_ms: 42,
                p50_ms: 185,
                p95_ms: 640,
                max_ms: 810,
            }),
            failure_groups: vec![
                FailureGroup {
                    kind: "timeout".to_owned(),
                    count: 2,
                    hint: "Try: rscr auto https://example.com --timeout 30".to_owned(),
                },
                FailureGroup {
                    kind: "bot_wall".to_owned(),
                    count: 1,
                    hint: "Try: rscr fetch https://example.com/wall".to_owned(),
                },
            ],
        };

        let plain = format_batch_summary(&telemetry, false);
        assert!(
            !plain.contains('\x1b'),
            "plain summary must not contain ANSI"
        );
        assert!(plain.contains(
            "Batch summary: 7/10 succeeded, 3 failed (1 skipped, 2 deduplicated) in 1.42s"
        ));
        assert!(plain.contains("Latency: p50 185ms | p95 640ms | min 42ms | max 810ms"));
        assert!(plain.contains("Failures by kind:"));
        assert!(plain.contains("- timeout (2): Try: rscr auto https://example.com --timeout 30"));
        assert!(plain.contains("- bot_wall (1): Try: rscr fetch https://example.com/wall"));

        let colored = format_batch_summary(&telemetry, true);
        assert!(colored.contains("\x1b[32m7/10 succeeded\x1b[0m"));
        assert!(colored.contains("\x1b[31m3 failed\x1b[0m"));

        // Verify batch_summary_error includes additive telemetry without dropping legacy fields.
        let err_str = batch_summary_error(
            "partial_failure",
            "partial failure",
            "Inspect NDJSON",
            10,
            7,
            3,
            2,
            Some(&telemetry),
        );
        let parsed: Value = serde_json::from_str(&err_str).unwrap();
        assert_eq!(parsed["error"]["total"], 10);
        assert_eq!(parsed["error"]["succeeded"], 7);
        assert_eq!(parsed["error"]["failed"], 3);
        assert_eq!(parsed["error"]["latency_ms"]["p50"], 185);
        assert_eq!(parsed["error"]["latency_ms"]["p95"], 640);
        assert_eq!(
            parsed["error"]["failure_breakdown"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert!(parsed["error"]["summary"]
            .as_str()
            .unwrap()
            .contains("Latency: p50 185ms | p95 640ms"));
    }

    #[test]
    fn compact_batch_result_uses_smart_markdown_truncation() {
        let doc = json!({
            "url": "https://example.com/code",
            "status": 200,
            "content": {
                "markdown": "# Code\n\n```rust\nfn one() {}\nfn two() {}\nfn three() {}\nfn four() {}\n```\n"
            }
        });
        let compact =
            compact_batch_result(doc, "https://example.com/code", OutputFormat::Md, Some(45));
        assert_eq!(compact["truncated"], true);
        let md = compact["markdown"].as_str().unwrap();
        assert_eq!(md.matches("```").count(), 2, "must close open fence: {md}");
        assert!(md.contains("pass --max-chars 0 for full output]"));
    }

    #[test]
    #[ignore]
    fn perf_bench_l3_09_batch_explain() {
        use std::hint::black_box;
        use std::time::Instant;

        let telemetry = BatchTelemetry {
            total: 500,
            succeeded: 442,
            failed: 58,
            skipped: 12,
            deduplicated: 37,
            wall_ms: 14_320,
            latency: Some(LatencyStats {
                count: 500,
                min_ms: 42,
                p50_ms: 185,
                p95_ms: 1_240,
                max_ms: 4_890,
            }),
            failure_groups: vec![
                FailureGroup {
                    kind: "timeout".to_owned(),
                    count: 24,
                    hint: "Try: rscr auto <URL> --timeout 60".to_owned(),
                },
                FailureGroup {
                    kind: "bot_wall".to_owned(),
                    count: 16,
                    hint: "Try: rscr stealth <URL>".to_owned(),
                },
                FailureGroup {
                    kind: "rate_limited".to_owned(),
                    count: 10,
                    hint: "Try: rscr auto <URL> --profile low-load".to_owned(),
                },
                FailureGroup {
                    kind: "dns".to_owned(),
                    count: 5,
                    hint: "Try: rscr auto <URL> --retries 2".to_owned(),
                },
                FailureGroup {
                    kind: "soft_404".to_owned(),
                    count: 3,
                    hint: "Try: rscr fetch <URL>".to_owned(),
                },
            ],
        };

        let t0 = Instant::now();
        let mut sum_bytes = 0usize;
        for _ in 0..20_000 {
            let s1 = format_batch_summary(black_box(&telemetry), false);
            let s2 = format_batch_summary(black_box(&telemetry), true);
            sum_bytes += s1.len() + s2.len();
        }
        let summary_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let big_md = format!(
            "# Benchmark Article\n\n{}",
            "RustScrapling extracts structured markdown with low overhead. ".repeat(150)
        );
        let template_doc = json!({
            "url": "https://example.com/final/article",
            "status": 200,
            "metadata": { "title": "Benchmark Article" },
            "content": { "markdown": big_md },
            "section": "intro",
            "query": { "matches": ["RustScrapling", "markdown"] }
        });

        let samples: Vec<u64> = (0..2_000u64).map(|i| (i * 7919) % 5000 + 10).collect();
        let raw_urls: Vec<String> = (0..500)
            .map(|i| format!("https://EXAMPLE.com./articles/{}#frag{}", i % 300, i))
            .collect();

        let t1 = Instant::now();
        let mut assembly_bytes = 0usize;
        for _ in 0..2_000 {
            let compacted = compact_batch_result(
                black_box(template_doc.clone()),
                "https://example.com/article",
                OutputFormat::Md,
                Some(2048),
            );
            assembly_bytes += compacted["markdown"].as_str().map_or(0, str::len);
        }
        for _ in 0..1_000 {
            let stats = compute_latency_stats(black_box(&samples)).unwrap();
            assembly_bytes += stats.p95_ms as usize;
        }
        for _ in 0..200 {
            let dedup = deduplicate_urls(black_box(raw_urls.clone()));
            assembly_bytes += dedup.urls.len();
        }
        let assembly_ms = t1.elapsed().as_secs_f64() * 1000.0;

        let mut ndjson_buf: Vec<u8> = Vec::with_capacity(4_096);
        let sample_result = compact_batch_result(
            template_doc.clone(),
            "https://example.com/article",
            OutputFormat::Md,
            Some(2048),
        );
        let t2 = Instant::now();
        let mut ndjson_bytes = 0usize;
        for i in 0..20_000usize {
            write_batch_ok_ndjson_line(
                &mut ndjson_buf,
                i,
                "https://example.com/article",
                black_box(&sample_result),
            )
            .unwrap();
            ndjson_bytes += ndjson_buf.len();
        }
        let ndjson_ms = t2.elapsed().as_secs_f64() * 1000.0;

        println!(
            "BENCH batch_explain: summary_40k={:.2} ms (bytes={}) | assembly={:.2} ms (acc={}) | ndjson_20k={:.2} ms (bytes={})",
            summary_ms, sum_bytes, assembly_ms, assembly_bytes, ndjson_ms, ndjson_bytes
        );
    }

    #[test]
    fn l5_07_zero_alloc_ndjson_record_serializers_match_contract() {
        let mut buf = Vec::with_capacity(512);
        let res_val = json!({"status": 200, "markdown": "# Hello"});
        write_batch_ok_ndjson_line(&mut buf, 0, "https://example.com/a", &res_val).unwrap();
        assert!(buf.ends_with(b"\n"));
        let parsed_ok: Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(parsed_ok["schema_version"], 1);
        assert_eq!(parsed_ok["index"], 0);
        assert_eq!(parsed_ok["url"], "https://example.com/a");
        assert_eq!(parsed_ok["ok"], true);
        assert_eq!(parsed_ok["result"]["status"], 200);

        let err_val = json!({"kind": "blocked", "message": "WAF challenge"});
        write_batch_err_ndjson_line(&mut buf, 1, "https://example.com/b", &err_val).unwrap();
        assert!(buf.ends_with(b"\n"));
        let parsed_err: Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(parsed_err["schema_version"], 1);
        assert_eq!(parsed_err["index"], 1);
        assert_eq!(parsed_err["url"], "https://example.com/b");
        assert_eq!(parsed_err["ok"], false);
        assert_eq!(parsed_err["error"]["kind"], "blocked");
    }
}
