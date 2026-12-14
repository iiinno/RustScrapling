//! Semantic Web-Git tracker (`rscr ledger`) (#288):
//!
//! Combines `rustscrapling-adaptive` (DOM self-healing relocation),
//! `rustscrapling-extract` (outline headings, normalized text blocks, tables),
//! and `rustscrapling-extract::provenance` (SHA-256 cryptographic hashes) into a
//! local content-addressed semantic history store.
//!
//! Commands:
//! - `rscr ledger watch <url> [--selector ...] [--section ...] [--name ...] [--store <dir>]`
//! - `rscr ledger sync [--target <name-or-url>] [--store <dir>] [--direct] [--timeout <sec>]`
//! - `rscr ledger diff <target> [--since <rev-or-date>] [--md | --json] [--store <dir>]`
//! - `rscr ledger log <target> [--store <dir>]`
//! - `rscr ledger verify <target> [--store <dir>]`

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Write as _};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::Subcommand;
use rustscrapling_adaptive::{element_to_dict, relocate_with_report, ElementDict};
use rustscrapling_daemon::{FetchRequest as DaemonFetchRequest, FetchTier as DaemonTier};
use rustscrapling_dom::html5_backend::{parse_html as parse_html5, Html5Options};
use rustscrapling_dom::{Dom, NodeId, NodeKind};
use rustscrapling_extract::{
    extract, extract_tables_from_html, parse_markdown_sections, select_section, sha256_digest,
    ExtractOptions,
};
use rustscrapling_fetch::{ContentInput, FetchOptions, FetchResponse, FetchTier, Fetcher};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use rustscrapling_select::css::css;
use rustscrapling_select::Selection;
use serde_json::{json, Map, Value};
use url::Url;

pub const LEDGER_STORE_ENV: &str = "RUSTSCRAPLING_LEDGER_DIR";
const DEFAULT_LEDGER_TIMEOUT_SECS: u64 = 15;
const ADAPTIVE_MIN_FALLBACK_SCORE: f64 = 25.0;

#[derive(Subcommand)]
pub enum LedgerAction {
    /// Register a page (or CSS selector / heading section) to watch in the local ledger.
    Watch {
        /// Target URL to watch (`http://` or `https://`).
        url: String,
        /// Optional CSS selector scoping extraction (with adaptive self-healing on DOM drift).
        #[arg(long)]
        selector: Option<String>,
        /// Optional heading section slug or title to track.
        #[arg(long)]
        section: Option<String>,
        /// Optional human-friendly name for this watched target (defaults to URL slug).
        #[arg(long)]
        name: Option<String>,
        /// Local ledger store directory (defaults to user data dir or RUSTSCRAPLING_LEDGER_DIR).
        #[arg(long)]
        store: Option<PathBuf>,
    },
    /// Fetch watched target(s) and commit a new snapshot only when semantic content changed.
    Sync {
        /// Optional target name or URL (syncs all watched targets when omitted).
        #[arg(long)]
        target: Option<String>,
        /// Local ledger store directory.
        #[arg(long)]
        store: Option<PathBuf>,
        /// Direct HTTP without environment proxies or daemon routing.
        #[arg(long)]
        direct: bool,
        /// Request timeout in seconds.
        #[arg(long, default_value_t = DEFAULT_LEDGER_TIMEOUT_SECS)]
        timeout: u64,
    },
    /// Show low-noise semantic diff (headings, text blocks, tables) for a watched target.
    Diff {
        /// Target name or URL.
        target: String,
        /// Base revision (`1`, `r1`, `HEAD~1`, hash prefix) or date (`YYYY-MM-DD`, ISO-8601, Unix).
        #[arg(long)]
        since: Option<String>,
        /// Emit compact token-efficient Markdown diff (default).
        #[arg(long, conflicts_with = "json")]
        md: bool,
        /// Emit structured JSON diff (`schema_version: 1`).
        #[arg(long, conflicts_with = "md")]
        json: bool,
        /// Local ledger store directory.
        #[arg(long)]
        store: Option<PathBuf>,
    },
    /// Display snapshot history and provenance metadata for a watched target.
    Log {
        /// Target name or URL.
        target: String,
        /// Local ledger store directory.
        #[arg(long)]
        store: Option<PathBuf>,
    },
    /// Cryptographically verify SHA-256 content hashes and parent commit chain integrity.
    Verify {
        /// Target name or URL.
        target: String,
        /// Local ledger store directory.
        #[arg(long)]
        store: Option<PathBuf>,
    },
}

// ---------------------------------------------------------------------------
// Store paths & time formatting
// ---------------------------------------------------------------------------

pub fn resolve_store_dir(override_dir: Option<PathBuf>) -> PathBuf {
    if let Some(dir) = override_dir {
        return dir;
    }
    if let Ok(env_dir) = std::env::var(LEDGER_STORE_ENV) {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("rustscrapling").join("ledger");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed)
                .join(".local")
                .join("share")
                .join("rustscrapling")
                .join("ledger");
        }
    }
    PathBuf::from(".rustscrapling_ledger")
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Format Unix milliseconds as UTC ISO-8601 (`YYYY-MM-DDTHH:MM:SSZ`) without extra crates.
fn format_unix_ms_iso(ms: u64) -> String {
    let secs = (ms / 1000) as i64;
    let days = secs.div_euclid(86_400);
    let sec_of_day = secs.rem_euclid(86_400);
    let hour = sec_of_day / 3600;
    let minute = (sec_of_day % 3600) / 60;
    let second = sec_of_day % 60;

    // Howard Hinnant's civil_from_days algorithm (days since 1970-01-01).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn days_from_civil(year: i64, month: u64, day: u64) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m_adj = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * m_adj + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe as i64 - 719_468)
}

/// Parse a date/timestamp string (`YYYY-MM-DD`, `YYYY-MM-DDTHH:MM:SSZ`, or Unix seconds/ms)
/// into Unix milliseconds.
fn parse_since_timestamp_ms(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if s.bytes().all(|b| b.is_ascii_digit()) {
        let n = s.parse::<u64>().ok()?;
        // Treat >= 10^12 as milliseconds, smaller values as seconds (note: small integers
        // like "1" or "2" are handled as revision numbers before timestamp parsing).
        if n >= 1_000_000_000_000 {
            return Some(n);
        }
        if n >= 1_000_000_000 {
            return Some(n.saturating_mul(1000));
        }
        return None;
    }
    // YYYY-MM-DD or YYYY-MM-DDTHH:MM:SSZ
    let (date_part, time_part) = match s.split_once('T').or_else(|| s.split_once(' ')) {
        Some((d, t)) => (d, Some(t.trim_end_matches('Z'))),
        None => (s, None),
    };
    let mut d_it = date_part.split('-');
    let year: i64 = d_it.next()?.parse().ok()?;
    let month: u64 = d_it.next()?.parse().ok()?;
    let day: u64 = d_it.next()?.parse().ok()?;
    if d_it.next().is_some() {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    let (h, m, sec) = if let Some(tp) = time_part {
        let mut t_it = tp.split(':');
        let h: u64 = t_it.next()?.parse().ok()?;
        let m: u64 = t_it.next()?.parse().ok()?;
        let sec_raw = t_it.next().unwrap_or("0");
        let sec: u64 = sec_raw.split('.').next()?.parse().ok()?;
        if h > 23 || m > 59 || sec > 59 {
            return None;
        }
        (h, m, sec)
    } else {
        // End of day UTC for date-only filters so `--since 2026-12-11` includes snapshots on that day.
        (23, 59, 59)
    };
    let total_secs = days
        .checked_mul(86_400)?
        .checked_add((h * 3600 + m * 60 + sec) as i64)?;
    u64::try_from(total_secs)
        .ok()
        .map(|v| v.saturating_mul(1000))
}

fn sanitize_target_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("target name cannot be empty".into());
    }
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains("..") {
        return Err(format!(
            "invalid target name '{trimmed}': path separators and '..' are not allowed"
        ));
    }
    let ok = trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !ok {
        return Err(format!(
            "invalid target name '{trimmed}': use ASCII letters, digits, '-', '_', or '.'"
        ));
    }
    Ok(trimmed.to_string())
}

fn slugify_url(url: &Url) -> String {
    let mut raw = String::new();
    if let Some(host) = url.host_str() {
        raw.push_str(host);
    }
    let path = url.path().trim_matches('/');
    if !path.is_empty() {
        raw.push('-');
        raw.push_str(path);
    }
    let mut out = String::new();
    let mut last_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "target".to_string()
    } else {
        trimmed.chars().take(64).collect()
    }
}

fn short_hash(hash: &str) -> &str {
    let hex = hash.strip_prefix("sha256:").unwrap_or(hash);
    let take = hex.len().min(12);
    &hex[..take]
}

fn hex_of_sha256(hash: &str) -> Option<&str> {
    let hex = hash.strip_prefix("sha256:")?;
    if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(hex)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Data model (pure serde_json, zero extra Cargo dependencies)
// ---------------------------------------------------------------------------

// Fast zero-DOM canonical JSON writer helpers (exact byte parity with serde_json::Value).
#[inline]
fn write_json_str(buf: &mut Vec<u8>, s: &str) {
    if !s.bytes().any(|b| b < 0x20 || b == b'"' || b == b'\\') {
        buf.push(b'"');
        buf.extend_from_slice(s.as_bytes());
        buf.push(b'"');
    } else {
        let _ = serde_json::to_writer(&mut *buf, s);
    }
}

#[inline]
fn write_json_opt_str(buf: &mut Vec<u8>, s: Option<&str>) {
    match s {
        Some(v) => write_json_str(buf, v),
        None => buf.extend_from_slice(b"null"),
    }
}

#[inline]
fn write_json_str_slice(buf: &mut Vec<u8>, items: &[String]) {
    buf.push(b'[');
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            buf.push(b',');
        }
        write_json_str(buf, item);
    }
    buf.push(b']');
}

#[inline]
fn take_opt_str(obj: &mut Map<String, Value>, key: &str) -> Option<String> {
    match obj.remove(key) {
        Some(Value::String(s)) => Some(s),
        _ => None,
    }
}

#[derive(Clone, Debug)]
struct WatchTarget {
    name: String,
    url: String,
    selector: Option<String>,
    section: Option<String>,
    created_at_unix_ms: u64,
    updated_at_unix_ms: u64,
    head_rev: u64,
    head_commit_hash: Option<String>,
    head_content_hash: Option<String>,
    adaptive_fingerprint: Option<String>,
}

impl WatchTarget {
    fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "url": self.url,
            "selector": self.selector,
            "section": self.section,
            "created_at_unix_ms": self.created_at_unix_ms,
            "updated_at_unix_ms": self.updated_at_unix_ms,
            "head_rev": self.head_rev,
            "head_commit_hash": self.head_commit_hash,
            "head_content_hash": self.head_content_hash,
            "adaptive_fingerprint": self.adaptive_fingerprint,
        })
    }

    fn from_json_owned(v: Value) -> Result<Self, String> {
        let mut obj = match v {
            Value::Object(m) => m,
            _ => return Err("target entry must be a JSON object".to_string()),
        };
        let name = take_opt_str(&mut obj, "name").ok_or("target missing 'name'")?;
        let url = take_opt_str(&mut obj, "url").ok_or("target missing 'url'")?;
        Ok(Self {
            name,
            url,
            selector: take_opt_str(&mut obj, "selector"),
            section: take_opt_str(&mut obj, "section"),
            created_at_unix_ms: obj
                .get("created_at_unix_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            updated_at_unix_ms: obj
                .get("updated_at_unix_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            head_rev: obj.get("head_rev").and_then(Value::as_u64).unwrap_or(0),
            head_commit_hash: take_opt_str(&mut obj, "head_commit_hash"),
            head_content_hash: take_opt_str(&mut obj, "head_content_hash"),
            adaptive_fingerprint: take_opt_str(&mut obj, "adaptive_fingerprint"),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SemanticHeading {
    level: u8,
    id: String,
    title: String,
}

impl SemanticHeading {
    fn to_json(&self) -> Value {
        json!({
            "level": self.level,
            "id": self.id,
            "title": self.title,
        })
    }

    fn write_canonical_json(&self, buf: &mut Vec<u8>) {
        // Keys in exact alphabetical order: id, level, title.
        buf.extend_from_slice(b"{\"id\":");
        write_json_str(buf, &self.id);
        buf.extend_from_slice(b",\"level\":");
        let _ = write!(buf, "{}", self.level);
        buf.extend_from_slice(b",\"title\":");
        write_json_str(buf, &self.title);
        buf.push(b'}');
    }

    fn from_json_owned(v: Value) -> Result<Self, String> {
        let mut obj = match v {
            Value::Object(m) => m,
            _ => return Err("heading must be a JSON object".into()),
        };
        Ok(Self {
            level: obj.get("level").and_then(Value::as_u64).unwrap_or(1) as u8,
            id: take_opt_str(&mut obj, "id").unwrap_or_default(),
            title: take_opt_str(&mut obj, "title").unwrap_or_default(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SemanticBlock {
    section_id: Option<String>,
    section_title: Option<String>,
    text: String,
    block_hash: String,
}

impl SemanticBlock {
    fn to_json(&self) -> Value {
        json!({
            "section_id": self.section_id,
            "section_title": self.section_title,
            "text": self.text,
            "block_hash": self.block_hash,
        })
    }

    fn write_canonical_json(&self, buf: &mut Vec<u8>) {
        // Keys in exact alphabetical order: block_hash, section_id, section_title, text.
        buf.extend_from_slice(b"{\"block_hash\":");
        write_json_str(buf, &self.block_hash);
        buf.extend_from_slice(b",\"section_id\":");
        write_json_opt_str(buf, self.section_id.as_deref());
        buf.extend_from_slice(b",\"section_title\":");
        write_json_opt_str(buf, self.section_title.as_deref());
        buf.extend_from_slice(b",\"text\":");
        write_json_str(buf, &self.text);
        buf.push(b'}');
    }

    fn from_json_owned(v: Value) -> Result<Self, String> {
        let mut obj = match v {
            Value::Object(m) => m,
            _ => return Err("block must be a JSON object".into()),
        };
        Ok(Self {
            section_id: take_opt_str(&mut obj, "section_id"),
            section_title: take_opt_str(&mut obj, "section_title"),
            text: take_opt_str(&mut obj, "text").unwrap_or_default(),
            block_hash: take_opt_str(&mut obj, "block_hash").unwrap_or_default(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SemanticTable {
    heading: Option<String>,
    caption: Option<String>,
    headers: Vec<String>,
    rows: Vec<Vec<String>>,
    table_hash: String,
}

impl SemanticTable {
    fn to_json(&self) -> Value {
        json!({
            "heading": self.heading,
            "caption": self.caption,
            "headers": self.headers,
            "rows": self.rows,
            "table_hash": self.table_hash,
        })
    }

    fn write_canonical_json(&self, buf: &mut Vec<u8>) {
        // Keys in exact alphabetical order: caption, headers, heading, rows, table_hash.
        buf.extend_from_slice(b"{\"caption\":");
        write_json_opt_str(buf, self.caption.as_deref());
        buf.extend_from_slice(b",\"headers\":");
        write_json_str_slice(buf, &self.headers);
        buf.extend_from_slice(b",\"heading\":");
        write_json_opt_str(buf, self.heading.as_deref());
        buf.extend_from_slice(b",\"rows\":[");
        for (i, row) in self.rows.iter().enumerate() {
            if i > 0 {
                buf.push(b',');
            }
            write_json_str_slice(buf, row);
        }
        buf.extend_from_slice(b"],\"table_hash\":");
        write_json_str(buf, &self.table_hash);
        buf.push(b'}');
    }

    fn from_json_owned(v: Value) -> Result<Self, String> {
        let mut obj = match v {
            Value::Object(m) => m,
            _ => return Err("table must be a JSON object".into()),
        };
        let headers = match obj.remove("headers") {
            Some(Value::Array(arr)) => arr
                .into_iter()
                .filter_map(|x| match x {
                    Value::String(s) => Some(s),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        let rows = match obj.remove("rows") {
            Some(Value::Array(arr)) => arr
                .into_iter()
                .filter_map(|r| match r {
                    Value::Array(cells) => Some(
                        cells
                            .into_iter()
                            .filter_map(|c| match c {
                                Value::String(s) => Some(s),
                                _ => None,
                            })
                            .collect(),
                    ),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        Ok(Self {
            heading: take_opt_str(&mut obj, "heading"),
            caption: take_opt_str(&mut obj, "caption"),
            headers,
            rows,
            table_hash: take_opt_str(&mut obj, "table_hash").unwrap_or_default(),
        })
    }

    fn label(&self, fallback_idx: usize) -> String {
        if let Some(h) = &self.heading {
            if !h.is_empty() {
                return h.clone();
            }
        }
        if let Some(c) = &self.caption {
            if !c.is_empty() {
                return c.clone();
            }
        }
        if !self.headers.is_empty() {
            return self.headers.join(" / ");
        }
        format!("Table {}", fallback_idx + 1)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SemanticSnapshotContent {
    title: Option<String>,
    headings: Vec<SemanticHeading>,
    blocks: Vec<SemanticBlock>,
    tables: Vec<SemanticTable>,
}

impl SemanticSnapshotContent {
    fn write_canonical_json(&self, buf: &mut Vec<u8>) {
        // Keys in exact alphabetical order: blocks, headings, schema_version, tables, title.
        buf.extend_from_slice(b"{\"blocks\":[");
        for (i, b) in self.blocks.iter().enumerate() {
            if i > 0 {
                buf.push(b',');
            }
            b.write_canonical_json(buf);
        }
        buf.extend_from_slice(b"],\"headings\":[");
        for (i, h) in self.headings.iter().enumerate() {
            if i > 0 {
                buf.push(b',');
            }
            h.write_canonical_json(buf);
        }
        buf.extend_from_slice(b"],\"schema_version\":1,\"tables\":[");
        for (i, t) in self.tables.iter().enumerate() {
            if i > 0 {
                buf.push(b',');
            }
            t.write_canonical_json(buf);
        }
        buf.extend_from_slice(b"],\"title\":");
        write_json_opt_str(buf, self.title.as_deref());
        buf.push(b'}');
    }

    fn canonical_json_bytes(&self) -> Vec<u8> {
        let est =
            128 + self.headings.len() * 64 + self.blocks.len() * 256 + self.tables.len() * 512;
        let mut buf = Vec::with_capacity(est);
        self.write_canonical_json(&mut buf);
        buf
    }

    fn content_hash(&self) -> Result<String, String> {
        let canonical = self.canonical_json_bytes();
        Ok(sha256_digest(&canonical))
    }

    fn from_json_owned(v: Value) -> Result<Self, String> {
        let mut obj = match v {
            Value::Object(m) => m,
            _ => return Err("snapshot object must be JSON object".into()),
        };
        let headings = match obj.remove("headings") {
            Some(Value::Array(arr)) => arr
                .into_iter()
                .map(SemanticHeading::from_json_owned)
                .collect::<Result<Vec<_>, _>>()?,
            _ => return Err("snapshot object missing 'headings'".into()),
        };
        let blocks = match obj.remove("blocks") {
            Some(Value::Array(arr)) => arr
                .into_iter()
                .map(SemanticBlock::from_json_owned)
                .collect::<Result<Vec<_>, _>>()?,
            _ => return Err("snapshot object missing 'blocks'".into()),
        };
        let tables = match obj.remove("tables") {
            Some(Value::Array(arr)) => arr
                .into_iter()
                .map(SemanticTable::from_json_owned)
                .collect::<Result<Vec<_>, _>>()?,
            _ => return Err("snapshot object missing 'tables'".into()),
        };
        Ok(Self {
            title: take_opt_str(&mut obj, "title"),
            headings,
            blocks,
            tables,
        })
    }
}

#[derive(Clone, Debug)]
struct SnapshotCommit {
    rev: u64,
    target: String,
    url: String,
    final_url: String,
    parent_hash: Option<String>,
    content_hash: String,
    raw_html_hash: String,
    commit_hash: String,
    fetched_at_unix_ms: u64,
    fetched_at_iso: String,
    http_status: u16,
    fetch_tier: String,
    selector: Option<String>,
    section: Option<String>,
    selector_status: String,
    healed: bool,
    heal_score: Option<f64>,
    heal_confidence: Option<f64>,
    relocated_dom_path: Option<String>,
    headings_count: usize,
    blocks_count: usize,
    tables_count: usize,
}

impl SnapshotCommit {
    fn compute_commit_hash(&self) -> String {
        // Keys in exact alphabetical order matching serde_json::Value Map:
        // content_hash, fetch_tier, fetched_at_unix_ms, final_url, healed, http_status,
        // parent_hash, raw_html_hash, rev, section, selector, selector_status, target, url.
        let mut buf = Vec::with_capacity(512);
        buf.extend_from_slice(b"{\"content_hash\":");
        write_json_str(&mut buf, &self.content_hash);
        buf.extend_from_slice(b",\"fetch_tier\":");
        write_json_str(&mut buf, &self.fetch_tier);
        buf.extend_from_slice(b",\"fetched_at_unix_ms\":");
        let _ = write!(buf, "{}", self.fetched_at_unix_ms);
        buf.extend_from_slice(b",\"final_url\":");
        write_json_str(&mut buf, &self.final_url);
        buf.extend_from_slice(b",\"healed\":");
        buf.extend_from_slice(if self.healed { b"true" } else { b"false" });
        buf.extend_from_slice(b",\"http_status\":");
        let _ = write!(buf, "{}", self.http_status);
        buf.extend_from_slice(b",\"parent_hash\":");
        write_json_opt_str(&mut buf, self.parent_hash.as_deref());
        buf.extend_from_slice(b",\"raw_html_hash\":");
        write_json_str(&mut buf, &self.raw_html_hash);
        buf.extend_from_slice(b",\"rev\":");
        let _ = write!(buf, "{}", self.rev);
        buf.extend_from_slice(b",\"section\":");
        write_json_opt_str(&mut buf, self.section.as_deref());
        buf.extend_from_slice(b",\"selector\":");
        write_json_opt_str(&mut buf, self.selector.as_deref());
        buf.extend_from_slice(b",\"selector_status\":");
        write_json_str(&mut buf, &self.selector_status);
        buf.extend_from_slice(b",\"target\":");
        write_json_str(&mut buf, &self.target);
        buf.extend_from_slice(b",\"url\":");
        write_json_str(&mut buf, &self.url);
        buf.push(b'}');
        sha256_digest(&buf)
    }

    fn write_json_line(&self, buf: &mut Vec<u8>) {
        buf.extend_from_slice(b"{\"commit_hash\":");
        write_json_str(buf, &self.commit_hash);
        buf.extend_from_slice(b",\"content_hash\":");
        write_json_str(buf, &self.content_hash);
        buf.extend_from_slice(b",\"fetch_tier\":");
        write_json_str(buf, &self.fetch_tier);
        buf.extend_from_slice(b",\"fetched_at_iso\":");
        write_json_str(buf, &self.fetched_at_iso);
        buf.extend_from_slice(b",\"fetched_at_unix_ms\":");
        let _ = write!(buf, "{}", self.fetched_at_unix_ms);
        buf.extend_from_slice(b",\"final_url\":");
        write_json_str(buf, &self.final_url);
        buf.extend_from_slice(b",\"heal_confidence\":");
        match self.heal_confidence {
            Some(v) => {
                let _ = serde_json::to_writer(&mut *buf, &v);
            }
            None => buf.extend_from_slice(b"null"),
        }
        buf.extend_from_slice(b",\"heal_score\":");
        match self.heal_score {
            Some(v) => {
                let _ = serde_json::to_writer(&mut *buf, &v);
            }
            None => buf.extend_from_slice(b"null"),
        }
        buf.extend_from_slice(b",\"healed\":");
        buf.extend_from_slice(if self.healed { b"true" } else { b"false" });
        buf.extend_from_slice(b",\"http_status\":");
        let _ = write!(buf, "{}", self.http_status);
        buf.extend_from_slice(b",\"parent_hash\":");
        write_json_opt_str(buf, self.parent_hash.as_deref());
        buf.extend_from_slice(b",\"raw_html_hash\":");
        write_json_str(buf, &self.raw_html_hash);
        buf.extend_from_slice(b",\"relocated_dom_path\":");
        write_json_opt_str(buf, self.relocated_dom_path.as_deref());
        buf.extend_from_slice(b",\"rev\":");
        let _ = write!(buf, "{}", self.rev);
        buf.extend_from_slice(b",\"schema_version\":1,\"section\":");
        write_json_opt_str(buf, self.section.as_deref());
        buf.extend_from_slice(b",\"selector\":");
        write_json_opt_str(buf, self.selector.as_deref());
        buf.extend_from_slice(b",\"selector_status\":");
        write_json_str(buf, &self.selector_status);
        buf.extend_from_slice(b",\"summary\":{\"blocks\":");
        let _ = write!(buf, "{}", self.blocks_count);
        buf.extend_from_slice(b",\"headings\":");
        let _ = write!(buf, "{}", self.headings_count);
        buf.extend_from_slice(b",\"tables\":");
        let _ = write!(buf, "{}", self.tables_count);
        buf.extend_from_slice(b"},\"target\":");
        write_json_str(buf, &self.target);
        buf.extend_from_slice(b",\"url\":");
        write_json_str(buf, &self.url);
        buf.extend_from_slice(b"}\n");
    }

    fn to_json(&self) -> Value {
        json!({
            "schema_version": 1,
            "rev": self.rev,
            "target": self.target,
            "url": self.url,
            "final_url": self.final_url,
            "parent_hash": self.parent_hash,
            "content_hash": self.content_hash,
            "raw_html_hash": self.raw_html_hash,
            "commit_hash": self.commit_hash,
            "fetched_at_unix_ms": self.fetched_at_unix_ms,
            "fetched_at_iso": self.fetched_at_iso,
            "http_status": self.http_status,
            "fetch_tier": self.fetch_tier,
            "selector": self.selector,
            "section": self.section,
            "selector_status": self.selector_status,
            "healed": self.healed,
            "heal_score": self.heal_score,
            "heal_confidence": self.heal_confidence,
            "relocated_dom_path": self.relocated_dom_path,
            "summary": {
                "headings": self.headings_count,
                "blocks": self.blocks_count,
                "tables": self.tables_count,
            },
        })
    }

    fn from_json_owned(v: Value) -> Result<Self, String> {
        let mut obj = match v {
            Value::Object(m) => m,
            _ => return Err("commit line must be a JSON object".into()),
        };
        let summary = match obj.remove("summary") {
            Some(Value::Object(m)) => Some(m),
            _ => None,
        };
        Ok(Self {
            rev: obj
                .get("rev")
                .and_then(Value::as_u64)
                .ok_or("commit missing 'rev'")?,
            target: take_opt_str(&mut obj, "target").ok_or("commit missing 'target'")?,
            url: take_opt_str(&mut obj, "url").ok_or("commit missing 'url'")?,
            final_url: take_opt_str(&mut obj, "final_url").unwrap_or_default(),
            parent_hash: take_opt_str(&mut obj, "parent_hash"),
            content_hash: take_opt_str(&mut obj, "content_hash")
                .ok_or("commit missing 'content_hash'")?,
            raw_html_hash: take_opt_str(&mut obj, "raw_html_hash").unwrap_or_default(),
            commit_hash: take_opt_str(&mut obj, "commit_hash")
                .ok_or("commit missing 'commit_hash'")?,
            fetched_at_unix_ms: obj
                .get("fetched_at_unix_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            fetched_at_iso: take_opt_str(&mut obj, "fetched_at_iso").unwrap_or_default(),
            http_status: obj.get("http_status").and_then(Value::as_u64).unwrap_or(0) as u16,
            fetch_tier: take_opt_str(&mut obj, "fetch_tier").unwrap_or_else(|| "http".to_string()),
            selector: take_opt_str(&mut obj, "selector"),
            section: take_opt_str(&mut obj, "section"),
            selector_status: take_opt_str(&mut obj, "selector_status")
                .unwrap_or_else(|| "none".to_string()),
            healed: obj.get("healed").and_then(Value::as_bool).unwrap_or(false),
            heal_score: obj.get("heal_score").and_then(Value::as_f64),
            heal_confidence: obj.get("heal_confidence").and_then(Value::as_f64),
            relocated_dom_path: take_opt_str(&mut obj, "relocated_dom_path"),
            headings_count: summary
                .as_ref()
                .and_then(|s| s.get("headings"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            blocks_count: summary
                .as_ref()
                .and_then(|s| s.get("blocks"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            tables_count: summary
                .as_ref()
                .and_then(|s| s.get("tables"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
        })
    }

    /// Zero-`BTreeMap` fast-path parser for canonical JSONL commit lines without
    /// backslash escapes. Returns `None` on any escape sequence or unexpected
    /// syntax so callers seamlessly fall back to `serde_json::from_str::<Value>`.
    fn from_json_line_fast(line: &str) -> Option<Self> {
        let b = line.as_bytes();
        if b.len() < 2 || b[0] != b'{' || b[b.len() - 1] != b'}' || b.contains(&b'\\') {
            return None;
        }
        let mut pos = 1usize;
        let len = b.len();
        let skip_ws = |p: &mut usize| {
            while *p < len && matches!(b[*p], b' ' | b'\t' | b'\r' | b'\n') {
                *p += 1;
            }
        };
        let parse_str = |p: &mut usize| -> Option<&str> {
            skip_ws(p);
            if *p >= len || b[*p] != b'"' {
                return None;
            }
            *p += 1;
            let start = *p;
            let rel = b[start..].iter().position(|&c| c == b'"')?;
            *p = start + rel + 1;
            std::str::from_utf8(&b[start..start + rel]).ok()
        };
        let parse_opt_str = |p: &mut usize| -> Option<Option<String>> {
            skip_ws(p);
            if b[*p..].starts_with(b"null") {
                *p += 4;
                Some(None)
            } else {
                Some(Some(parse_str(p)?.to_owned()))
            }
        };
        let parse_u64 = |p: &mut usize| -> Option<u64> {
            skip_ws(p);
            let start = *p;
            while *p < len && b[*p].is_ascii_digit() {
                *p += 1;
            }
            if *p == start {
                return None;
            }
            std::str::from_utf8(&b[start..*p]).ok()?.parse().ok()
        };
        let parse_opt_f64 = |p: &mut usize| -> Option<Option<f64>> {
            skip_ws(p);
            if b[*p..].starts_with(b"null") {
                *p += 4;
                return Some(None);
            }
            let start = *p;
            while *p < len
                && (b[*p].is_ascii_digit() || matches!(b[*p], b'-' | b'+' | b'.' | b'e' | b'E'))
            {
                *p += 1;
            }
            if *p == start {
                return None;
            }
            let v: f64 = std::str::from_utf8(&b[start..*p]).ok()?.parse().ok()?;
            Some(Some(v))
        };

        let mut rev: Option<u64> = None;
        let mut target: Option<String> = None;
        let mut url: Option<String> = None;
        let mut final_url = String::new();
        let mut parent_hash: Option<String> = None;
        let mut content_hash: Option<String> = None;
        let mut raw_html_hash = String::new();
        let mut commit_hash: Option<String> = None;
        let mut fetched_at_unix_ms = 0u64;
        let mut fetched_at_iso = String::new();
        let mut http_status = 0u16;
        let mut fetch_tier: Option<String> = None;
        let mut selector: Option<String> = None;
        let mut section: Option<String> = None;
        let mut selector_status: Option<String> = None;
        let mut healed = false;
        let mut heal_score: Option<f64> = None;
        let mut heal_confidence: Option<f64> = None;
        let mut relocated_dom_path: Option<String> = None;
        let mut headings_count = 0usize;
        let mut blocks_count = 0usize;
        let mut tables_count = 0usize;

        loop {
            skip_ws(&mut pos);
            if pos >= len {
                return None;
            }
            if b[pos] == b'}' {
                pos += 1;
                break;
            }
            let key = parse_str(&mut pos)?;
            skip_ws(&mut pos);
            if pos >= len || b[pos] != b':' {
                return None;
            }
            pos += 1;
            match key {
                "schema_version" => {
                    let _ = parse_u64(&mut pos)?;
                }
                "rev" => rev = Some(parse_u64(&mut pos)?),
                "target" => target = Some(parse_str(&mut pos)?.to_owned()),
                "url" => url = Some(parse_str(&mut pos)?.to_owned()),
                "final_url" => final_url = parse_str(&mut pos)?.to_owned(),
                "parent_hash" => parent_hash = parse_opt_str(&mut pos)?,
                "content_hash" => content_hash = Some(parse_str(&mut pos)?.to_owned()),
                "raw_html_hash" => raw_html_hash = parse_str(&mut pos)?.to_owned(),
                "commit_hash" => commit_hash = Some(parse_str(&mut pos)?.to_owned()),
                "fetched_at_unix_ms" => fetched_at_unix_ms = parse_u64(&mut pos)?,
                "fetched_at_iso" => fetched_at_iso = parse_str(&mut pos)?.to_owned(),
                "http_status" => http_status = parse_u64(&mut pos)? as u16,
                "fetch_tier" => fetch_tier = Some(parse_str(&mut pos)?.to_owned()),
                "selector" => selector = parse_opt_str(&mut pos)?,
                "section" => section = parse_opt_str(&mut pos)?,
                "selector_status" => selector_status = Some(parse_str(&mut pos)?.to_owned()),
                "healed" => {
                    skip_ws(&mut pos);
                    if b[pos..].starts_with(b"true") {
                        healed = true;
                        pos += 4;
                    } else if b[pos..].starts_with(b"false") {
                        healed = false;
                        pos += 5;
                    } else {
                        return None;
                    }
                }
                "heal_score" => heal_score = parse_opt_f64(&mut pos)?,
                "heal_confidence" => heal_confidence = parse_opt_f64(&mut pos)?,
                "relocated_dom_path" => relocated_dom_path = parse_opt_str(&mut pos)?,
                "summary" => {
                    skip_ws(&mut pos);
                    if pos >= len || b[pos] != b'{' {
                        return None;
                    }
                    pos += 1;
                    loop {
                        skip_ws(&mut pos);
                        if pos >= len {
                            return None;
                        }
                        if b[pos] == b'}' {
                            pos += 1;
                            break;
                        }
                        let sk = parse_str(&mut pos)?;
                        skip_ws(&mut pos);
                        if pos >= len || b[pos] != b':' {
                            return None;
                        }
                        pos += 1;
                        let sv = parse_u64(&mut pos)? as usize;
                        match sk {
                            "headings" => headings_count = sv,
                            "blocks" => blocks_count = sv,
                            "tables" => tables_count = sv,
                            _ => return None,
                        }
                        skip_ws(&mut pos);
                        if pos < len && b[pos] == b',' {
                            pos += 1;
                        } else if pos < len && b[pos] == b'}' {
                            pos += 1;
                            break;
                        } else {
                            return None;
                        }
                    }
                }
                _ => return None,
            }
            skip_ws(&mut pos);
            if pos < len && b[pos] == b',' {
                pos += 1;
            } else if pos < len && b[pos] == b'}' {
                pos += 1;
                break;
            } else {
                return None;
            }
        }
        skip_ws(&mut pos);
        if pos != len {
            return None;
        }
        Some(Self {
            rev: rev?,
            target: target?,
            url: url?,
            final_url,
            parent_hash,
            content_hash: content_hash?,
            raw_html_hash,
            commit_hash: commit_hash?,
            fetched_at_unix_ms,
            fetched_at_iso,
            http_status,
            fetch_tier: fetch_tier.unwrap_or_else(|| "http".to_string()),
            selector,
            section,
            selector_status: selector_status.unwrap_or_else(|| "none".to_string()),
            healed,
            heal_score,
            heal_confidence,
            relocated_dom_path,
            headings_count,
            blocks_count,
            tables_count,
        })
    }
}

// ---------------------------------------------------------------------------
// Store persistence
// ---------------------------------------------------------------------------

struct LedgerStore {
    root: PathBuf,
}

impl LedgerStore {
    fn new(root: PathBuf) -> Self {
        Self { root }
    }

    fn ensure_dirs(&self) -> Result<(), String> {
        fs::create_dir_all(self.objects_dir())
            .map_err(|e| format!("creating ledger objects dir: {e}"))?;
        fs::create_dir_all(self.logs_dir())
            .map_err(|e| format!("creating ledger logs dir: {e}"))?;
        Ok(())
    }

    fn targets_path(&self) -> PathBuf {
        self.root.join("targets.json")
    }

    fn objects_dir(&self) -> PathBuf {
        self.root.join("objects")
    }

    fn logs_dir(&self) -> PathBuf {
        self.root.join("logs")
    }

    fn object_path(&self, content_hash: &str) -> Result<PathBuf, String> {
        let hex = hex_of_sha256(content_hash)
            .ok_or_else(|| format!("invalid sha256 content hash: {content_hash}"))?;
        Ok(self.objects_dir().join(format!("{hex}.json")))
    }

    fn log_path(&self, target_name: &str) -> PathBuf {
        self.logs_dir().join(format!("{target_name}.jsonl"))
    }

    fn load_targets(&self) -> Result<Vec<WatchTarget>, String> {
        let path = self.targets_path();
        if !path.exists() {
            return Ok(Vec::new());
        }
        let raw =
            fs::read_to_string(&path).map_err(|e| format!("reading {}: {e}", path.display()))?;
        let mut val: Value =
            serde_json::from_str(&raw).map_err(|e| format!("parsing {}: {e}", path.display()))?;
        let arr = match val.as_object_mut().and_then(|o| o.remove("targets")) {
            Some(Value::Array(arr)) => arr,
            _ => return Err(format!("{}: missing 'targets' array", path.display())),
        };
        arr.into_iter().map(WatchTarget::from_json_owned).collect()
    }

    fn save_targets(&self, targets: &[WatchTarget]) -> Result<(), String> {
        self.ensure_dirs()?;
        let payload = json!({
            "schema_version": 1,
            "targets": targets.iter().map(WatchTarget::to_json).collect::<Vec<_>>(),
        });
        let text = serde_json::to_string_pretty(&payload)
            .map_err(|e| format!("serializing targets.json: {e}"))?;
        let path = self.targets_path();
        let tmp = self
            .root
            .join(format!(".targets.json.tmp.{}", std::process::id()));
        fs::write(&tmp, format!("{text}\n"))
            .map_err(|e| format!("writing {}: {e}", tmp.display()))?;
        fs::rename(&tmp, &path).map_err(|e| format!("replacing {}: {e}", path.display()))?;
        Ok(())
    }

    fn find_target<'a>(&self, targets: &'a [WatchTarget], query: &str) -> Option<&'a WatchTarget> {
        targets.iter().find(|t| t.name == query || t.url == query)
    }

    fn write_object(
        &self,
        content: &SemanticSnapshotContent,
        content_hash: &str,
    ) -> Result<(), String> {
        let path = self.object_path(content_hash)?;
        if path.exists() {
            return Ok(());
        }
        self.ensure_dirs()?;
        let canonical = content.canonical_json_bytes();
        let tmp = self.objects_dir().join(format!(
            ".obj.tmp.{}.{}",
            std::process::id(),
            short_hash(content_hash)
        ));
        fs::write(&tmp, &canonical)
            .map_err(|e| format!("writing snapshot object {}: {e}", tmp.display()))?;
        fs::rename(&tmp, &path)
            .map_err(|e| format!("committing snapshot object {}: {e}", path.display()))?;
        Ok(())
    }

    fn read_object_raw(&self, content_hash: &str) -> Result<String, String> {
        let path = self.object_path(content_hash)?;
        fs::read_to_string(&path)
            .map_err(|e| format!("reading snapshot object {}: {e}", path.display()))
    }

    fn load_object(&self, content_hash: &str) -> Result<SemanticSnapshotContent, String> {
        let raw = self.read_object_raw(content_hash)?;
        let val: Value = serde_json::from_str(&raw)
            .map_err(|e| format!("parsing snapshot object {content_hash}: {e}"))?;
        SemanticSnapshotContent::from_json_owned(val)
    }

    fn append_commit(&self, commit: &SnapshotCommit) -> Result<(), String> {
        let path = self.log_path(&commit.target);
        let mut line = Vec::with_capacity(512);
        commit.write_json_line(&mut line);
        let mut file = match OpenOptions::new().create(true).append(true).open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                self.ensure_dirs()?;
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)
                    .map_err(|e| format!("opening {}: {e}", path.display()))?
            }
            Err(e) => return Err(format!("opening {}: {e}", path.display())),
        };
        file.write_all(&line)
            .map_err(|e| format!("appending commit to {}: {e}", path.display()))?;
        Ok(())
    }

    fn load_commits(&self, target_name: &str) -> Result<Vec<SnapshotCommit>, String> {
        let path = self.log_path(target_name);
        let file = match File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("reading {}: {e}", path.display())),
        };
        let est = file
            .metadata()
            .map(|m| (m.len() as usize / 480).clamp(8, 65_536))
            .unwrap_or(16);
        let mut commits = Vec::with_capacity(est);
        let mut reader = BufReader::with_capacity(64 * 1024, file);
        let mut line = String::with_capacity(768);
        let mut line_no = 0usize;
        loop {
            line.clear();
            let n = reader
                .read_line(&mut line)
                .map_err(|e| format!("reading {}: {e}", path.display()))?;
            if n == 0 {
                break;
            }
            line_no += 1;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(commit) = SnapshotCommit::from_json_line_fast(trimmed) {
                commits.push(commit);
            } else {
                let val: Value = serde_json::from_str(trimmed).map_err(|e| {
                    format!("{}:{line_no}: invalid JSON commit: {e}", path.display())
                })?;
                commits.push(
                    SnapshotCommit::from_json_owned(val)
                        .map_err(|e| format!("{}:{line_no}: {e}", path.display()))?,
                );
            }
        }
        Ok(commits)
    }
}

// ---------------------------------------------------------------------------
// DOM noise stripping, adaptive selector healing & semantic extraction
// ---------------------------------------------------------------------------

const NOISE_TAGS: &[&str] = &["script", "style", "noscript", "template", "iframe", "svg"];

const NOISE_CLASS_OR_ID_TOKENS: &[&str] = &[
    "ad",
    "ads",
    "advert",
    "advertisement",
    "sponsor",
    "sponsored",
    "promo",
    "cookie",
    "cookies",
    "ephemeral",
    "timestamp",
    "clock",
    "pageview",
    "pageviews",
    "counter",
    "nonce",
    "banner-ad",
];

const VOID_TAGS: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr",
];

fn has_noise_token(val: &str) -> bool {
    for token in val.split(|c: char| !c.is_ascii_alphanumeric()) {
        if !token.is_empty()
            && NOISE_CLASS_OR_ID_TOKENS
                .iter()
                .any(|&pat| token.eq_ignore_ascii_case(pat))
        {
            return true;
        }
    }
    false
}

fn is_noisy_element(dom: &Dom, id: NodeId) -> bool {
    let node = dom.node(id);
    if !node.is_element() {
        return false;
    }
    let tag = node.tag.as_ref();
    if NOISE_TAGS.contains(&tag) {
        return true;
    }
    if matches!(tag, "html" | "head" | "body" | "main" | "article") {
        return false;
    }
    for (k, v) in &node.attrs {
        let key = k.as_ref();
        if key == "hidden" || key == "data-ephemeral" || key == "data-ad" || key == "data-timestamp"
        {
            return true;
        }
        if key == "aria-hidden" && v.trim().eq_ignore_ascii_case("true") {
            return true;
        }
        if key == "role" {
            let trimmed = v.trim();
            if trimmed.eq_ignore_ascii_case("banner")
                || trimmed.eq_ignore_ascii_case("complementary")
            {
                return true;
            }
        }
        if (key == "class" || key == "id") && has_noise_token(v) {
            return true;
        }
    }
    false
}

fn escape_html_text(s: &str, out: &mut String) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}

fn escape_html_attr(s: &str, out: &mut String) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}

/// Serialize a DOM subtree to clean HTML while pruning ad/timestamp/ephemeral noise elements.
fn serialize_clean_node(dom: &Dom, id: NodeId, out: &mut String) {
    let node = dom.node(id);
    match node.kind {
        NodeKind::Document => {
            for &child in dom.children(id) {
                serialize_clean_node(dom, child, out);
            }
        }
        NodeKind::Text => {
            escape_html_text(&node.data, out);
        }
        NodeKind::Element => {
            if is_noisy_element(dom, id) {
                return;
            }
            let tag = node.tag.as_ref();
            out.push('<');
            out.push_str(tag);
            for (k, v) in &node.attrs {
                // Keep structural attributes (`href`, `colspan`, `rowspan`, `scope`, `id`)
                // and drop ephemeral class/style/data-* attributes so semantic extraction
                // is completely immune to CSS hash churn.
                let key = k.as_ref();
                if matches!(
                    key,
                    "href" | "colspan" | "rowspan" | "scope" | "title" | "alt"
                ) {
                    out.push(' ');
                    out.push_str(key);
                    out.push_str("=\"");
                    escape_html_attr(v, out);
                    out.push('"');
                }
            }
            out.push('>');
            if VOID_TAGS.contains(&tag) {
                return;
            }
            for &child in dom.children(id) {
                serialize_clean_node(dom, child, out);
            }
            out.push_str("</");
            out.push_str(tag);
            out.push('>');
        }
        _ => {}
    }
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_dynamic_boilerplate_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.eq_ignore_ascii_case("advertisement")
        || trimmed.eq_ignore_ascii_case("sponsored")
        || trimmed.eq_ignore_ascii_case("sponsored content")
        || trimmed.eq_ignore_ascii_case("ad")
    {
        return true;
    }
    let bytes = trimmed.as_bytes();
    for prefix in [
        b"last updated:".as_slice(),
        b"updated at:",
        b"updated:",
        b"generated at:",
        b"rendered in ",
        b"page generated ",
        b"fetched at:",
        b"server time:",
        b"request id:",
        b"build id:",
    ] {
        if bytes.len() >= prefix.len() && bytes[..prefix.len()].eq_ignore_ascii_case(prefix) {
            return true;
        }
    }
    false
}

fn is_markdown_table_line(line: &str) -> bool {
    let t = line.trim();
    t.starts_with('|') && t.ends_with('|') && t.matches('|').count() >= 2
}

fn extract_blocks_from_section_body(
    body: &str,
    section_id: Option<&str>,
    section_title: Option<&str>,
) -> Vec<SemanticBlock> {
    let mut blocks = Vec::new();
    let mut current = Vec::new();
    let flush = |buf: &mut Vec<String>, out: &mut Vec<SemanticBlock>| {
        if buf.is_empty() {
            return;
        }
        let joined = collapse_ws(&buf.join(" "));
        buf.clear();
        if joined.is_empty() || is_dynamic_boilerplate_line(&joined) {
            return;
        }
        out.push(SemanticBlock {
            section_id: section_id.map(ToOwned::to_owned),
            section_title: section_title.map(ToOwned::to_owned),
            block_hash: sha256_digest(joined.as_bytes()),
            text: joined,
        });
    };

    for raw_line in body.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            flush(&mut current, &mut blocks);
            continue;
        }
        // Skip ATX headings (tracked separately in `headings`) and Markdown pipe tables
        // (tracked separately in `tables`).
        if trimmed.starts_with('#') || is_markdown_table_line(trimmed) {
            flush(&mut current, &mut blocks);
            continue;
        }
        if is_dynamic_boilerplate_line(trimmed) {
            flush(&mut current, &mut blocks);
            continue;
        }
        // Treat list items as discrete semantic blocks so individual added/changed items diff cleanly.
        if trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ ") {
            flush(&mut current, &mut blocks);
            let item = collapse_ws(trimmed);
            if !item.is_empty() && !is_dynamic_boilerplate_line(&item) {
                blocks.push(SemanticBlock {
                    section_id: section_id.map(ToOwned::to_owned),
                    section_title: section_title.map(ToOwned::to_owned),
                    block_hash: sha256_digest(item.as_bytes()),
                    text: item,
                });
            }
            continue;
        }
        current.push(trimmed.to_string());
    }
    flush(&mut current, &mut blocks);
    blocks
}

struct SelectorOutcome {
    clean_html: String,
    selector_status: String,
    healed: bool,
    heal_score: Option<f64>,
    heal_confidence: Option<f64>,
    relocated_dom_path: Option<String>,
    updated_fingerprint: Option<String>,
}

fn scope_html_with_adaptive(
    raw_html: &str,
    selector: Option<&str>,
    saved_fingerprint: Option<&str>,
) -> Result<SelectorOutcome, String> {
    let dom = parse_html5(raw_html, &Html5Options::default())
        .map_err(|e| format!("parsing HTML: {e}"))?;
    let root = dom
        .document_element()
        .ok_or_else(|| "parsed HTML has no root element".to_string())?;

    let Some(css_expr) = selector else {
        let mut clean = String::new();
        serialize_clean_node(&dom, root, &mut clean);
        return Ok(SelectorOutcome {
            clean_html: clean,
            selector_status: "none".to_string(),
            healed: false,
            heal_score: None,
            heal_confidence: None,
            relocated_dom_path: None,
            updated_fingerprint: None,
        });
    };

    let matched: Vec<NodeId> = css(&dom, root, css_expr)
        .map_err(|e| format!("evaluating CSS selector '{css_expr}': {e}"))?
        .into_iter()
        .filter_map(|sel| match sel {
            Selection::Element(id) => Some(id),
            Selection::Text(_) => None,
        })
        .collect();

    if !matched.is_empty() {
        let fp = element_to_dict(&dom, matched[0]).to_json();
        let mut inner = String::from("<!doctype html><html><body>");
        for id in matched {
            serialize_clean_node(&dom, id, &mut inner);
        }
        inner.push_str("</body></html>");
        return Ok(SelectorOutcome {
            clean_html: inner,
            selector_status: "matched".to_string(),
            healed: false,
            heal_score: None,
            heal_confidence: None,
            relocated_dom_path: None,
            updated_fingerprint: Some(fp),
        });
    }

    // Selector broke — attempt adaptive DOM self-healing using the saved ElementDict fingerprint.
    let fp_json = saved_fingerprint.ok_or_else(|| {
        format!(
            "CSS selector '{css_expr}' matched 0 elements and no prior adaptive fingerprint exists"
        )
    })?;
    let dict = ElementDict::from_json(fp_json)
        .ok_or_else(|| "saved adaptive fingerprint is corrupted".to_string())?;
    let report = relocate_with_report(&dom, root, &dict, 0, 5, 0.0);
    let best = report.selected.first().or_else(|| {
        report
            .top_k
            .first()
            .filter(|cand| cand.raw_score >= ADAPTIVE_MIN_FALLBACK_SCORE)
    });
    let Some(cand) = best else {
        return Err(format!(
            "CSS selector '{css_expr}' matched 0 elements and adaptive relocation abstained ({})",
            report
                .abstain_reason
                .as_deref()
                .unwrap_or("no matching candidate")
        ));
    };

    let relocated_id = cand.node_id;
    let new_fp = element_to_dict(&dom, relocated_id).to_json();
    let relocated_path = dom.element_path(relocated_id);
    let mut inner = String::from("<!doctype html><html><body>");
    serialize_clean_node(&dom, relocated_id, &mut inner);
    inner.push_str("</body></html>");

    Ok(SelectorOutcome {
        clean_html: inner,
        selector_status: "healed".to_string(),
        healed: true,
        heal_score: Some(cand.raw_score),
        heal_confidence: Some(cand.confidence),
        relocated_dom_path: Some(relocated_path),
        updated_fingerprint: Some(new_fp),
    })
}

fn extract_semantic_snapshot(
    clean_html: &str,
    section_filter: Option<&str>,
) -> Result<SemanticSnapshotContent, String> {
    let page = extract(clean_html, ExtractOptions::default())
        .map_err(|e| format!("extracting semantic content: {e}"))?;

    let working_markdown = if let Some(sec_query) = section_filter {
        let all_sections = parse_markdown_sections(&page.markdown);
        let selected = select_section(&all_sections, sec_query)
            .map_err(|e| format!("selecting section '{sec_query}': {e:?}"))?;
        selected.content.clone()
    } else {
        page.markdown.clone()
    };

    let parsed_sections = parse_markdown_sections(&working_markdown);
    let mut headings = Vec::new();
    let mut allowed_headings_lower: HashSet<String> = HashSet::new();

    for sec in &parsed_sections {
        if sec.level > 0 && !sec.title.is_empty() {
            let norm_title = collapse_ws(&sec.title);
            allowed_headings_lower.insert(norm_title.to_ascii_lowercase());
            headings.push(SemanticHeading {
                level: sec.level,
                id: sec.id.clone(),
                title: norm_title,
            });
        }
    }

    // Linear pass over working_markdown to extract non-duplicated blocks with active section context.
    let mut blocks = Vec::new();
    let mut heading_cursor = 0usize;
    let mut cur_sec_id: Option<String> = None;
    let mut cur_sec_title: Option<String> = None;
    let mut section_buf = String::new();
    for line in working_markdown.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
            if (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ') {
                if !section_buf.is_empty() {
                    blocks.extend(extract_blocks_from_section_body(
                        &section_buf,
                        cur_sec_id.as_deref(),
                        cur_sec_title.as_deref(),
                    ));
                    section_buf.clear();
                }
                if let Some(h) = headings.get(heading_cursor) {
                    cur_sec_id = Some(h.id.clone());
                    cur_sec_title = Some(h.title.clone());
                    heading_cursor += 1;
                } else {
                    let title = collapse_ws(trimmed[hashes..].trim());
                    cur_sec_id = Some(rustscrapling_extract::slugify_heading(&title));
                    cur_sec_title = Some(title);
                }
                continue;
            }
        }
        section_buf.push_str(line);
        section_buf.push('\n');
    }
    if !section_buf.is_empty() {
        blocks.extend(extract_blocks_from_section_body(
            &section_buf,
            cur_sec_id.as_deref(),
            cur_sec_title.as_deref(),
        ));
    }

    let extracted_tables = extract_tables_from_html(clean_html)
        .map_err(|e| format!("extracting semantic tables: {e}"))?;
    let mut tables = Vec::new();
    for t in extracted_tables.tables {
        let norm_heading = t
            .heading
            .as_deref()
            .map(collapse_ws)
            .filter(|s| !s.is_empty());
        if section_filter.is_some() && !allowed_headings_lower.is_empty() {
            if let Some(ref h) = norm_heading {
                if !allowed_headings_lower.contains(&h.to_ascii_lowercase()) {
                    continue;
                }
            }
        }
        let norm_caption = t
            .caption
            .as_deref()
            .map(collapse_ws)
            .filter(|s| !s.is_empty());
        let headers: Vec<String> = t.headers.iter().map(|h| collapse_ws(h)).collect();
        let rows: Vec<Vec<String>> = t
            .rows
            .iter()
            .map(|r| r.iter().map(|c| collapse_ws(c)).collect())
            .collect();
        let hash_payload = json!({
            "heading": norm_heading,
            "caption": norm_caption,
            "headers": headers,
            "rows": rows,
        });
        let table_hash = sha256_digest(&serde_json::to_vec(&hash_payload).unwrap_or_default());
        tables.push(SemanticTable {
            heading: norm_heading,
            caption: norm_caption,
            headers,
            rows,
            table_hash,
        });
    }

    let title = page
        .metadata
        .title
        .as_deref()
        .map(collapse_ws)
        .filter(|s| !s.is_empty());

    Ok(SemanticSnapshotContent {
        title,
        headings,
        blocks,
        tables,
    })
}

// ---------------------------------------------------------------------------
// Semantic diff engine
// ---------------------------------------------------------------------------

struct HeadingChange {
    id: String,
    before_level: u8,
    after_level: u8,
    before_title: String,
    after_title: String,
}

struct BlockChange {
    section_id: Option<String>,
    section_title: Option<String>,
    before: String,
    after: String,
}

struct TableRowChange {
    key: String,
    before: Vec<String>,
    after: Vec<String>,
}

struct TableDiff {
    label: String,
    added_columns: Vec<String>,
    removed_columns: Vec<String>,
    added_rows: Vec<Vec<String>>,
    removed_rows: Vec<Vec<String>>,
    changed_rows: Vec<TableRowChange>,
}

struct SemanticDiff {
    added_headings: Vec<SemanticHeading>,
    removed_headings: Vec<SemanticHeading>,
    changed_headings: Vec<HeadingChange>,
    added_blocks: Vec<SemanticBlock>,
    removed_blocks: Vec<SemanticBlock>,
    changed_blocks: Vec<BlockChange>,
    added_tables: Vec<SemanticTable>,
    removed_tables: Vec<SemanticTable>,
    changed_tables: Vec<TableDiff>,
}

impl SemanticDiff {
    fn has_changes(&self) -> bool {
        !self.added_headings.is_empty()
            || !self.removed_headings.is_empty()
            || !self.changed_headings.is_empty()
            || !self.added_blocks.is_empty()
            || !self.removed_blocks.is_empty()
            || !self.changed_blocks.is_empty()
            || !self.added_tables.is_empty()
            || !self.removed_tables.is_empty()
            || !self.changed_tables.is_empty()
    }
}

fn tokenize_sorted_unique_words(text: &str) -> Vec<String> {
    let mut words: Vec<String> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| {
            if w.is_ascii() {
                w.to_ascii_lowercase()
            } else {
                w.to_lowercase()
            }
        })
        .collect();
    words.sort_unstable();
    words.dedup();
    words
}

fn sorted_word_jaccard(a: &[String], b: &[String], min_required: f64) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    let max_len = a.len().max(b.len());
    if max_len == 0 {
        return 0.0;
    }
    // Upper bound on Jaccard is min(|A|, |B|) / max(|A|, |B|); prune before scanning.
    let min_len = a.len().min(b.len());
    if (min_len as f64) / (max_len as f64) < min_required {
        return 0.0;
    }
    let mut i = 0usize;
    let mut j = 0usize;
    let mut inter = 0usize;
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Equal => {
                inter += 1;
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
        }
    }
    let union = a.len() + b.len() - inter;
    if union == 0 {
        0.0
    } else {
        inter as f64 / union as f64
    }
}

fn diff_table_pair(before: &SemanticTable, after: &SemanticTable, idx: usize) -> Option<TableDiff> {
    if before.table_hash == after.table_hash {
        return None;
    }
    let before_hdrs: HashSet<&str> = before.headers.iter().map(String::as_str).collect();
    let after_hdrs: HashSet<&str> = after.headers.iter().map(String::as_str).collect();
    let added_columns: Vec<String> = after
        .headers
        .iter()
        .filter(|h| !before_hdrs.contains(h.as_str()))
        .cloned()
        .collect();
    let removed_columns: Vec<String> = before
        .headers
        .iter()
        .filter(|h| !after_hdrs.contains(h.as_str()))
        .cloned()
        .collect();

    // If first column values are non-empty and unique in both tables, align rows by key.
    fn unique_keys(rows: &[Vec<String>]) -> Option<Vec<(String, &Vec<String>)>> {
        let mut seen = HashSet::new();
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let k = r.first()?.trim();
            if k.is_empty() || !seen.insert(k.to_string()) {
                return None;
            }
            out.push((k.to_string(), r));
        }
        Some(out)
    }

    let mut added_rows = Vec::new();
    let mut removed_rows = Vec::new();
    let mut changed_rows = Vec::new();

    if let (Some(b_keyed), Some(a_keyed)) = (unique_keys(&before.rows), unique_keys(&after.rows)) {
        let b_map: HashMap<&str, &Vec<String>> =
            b_keyed.iter().map(|(k, r)| (k.as_str(), *r)).collect();
        let a_map: HashMap<&str, &Vec<String>> =
            a_keyed.iter().map(|(k, r)| (k.as_str(), *r)).collect();
        for (k, b_row) in &b_keyed {
            match a_map.get(k.as_str()) {
                Some(a_row) => {
                    if *b_row != *a_row {
                        changed_rows.push(TableRowChange {
                            key: k.clone(),
                            before: (*b_row).clone(),
                            after: (*a_row).clone(),
                        });
                    }
                }
                None => removed_rows.push((*b_row).clone()),
            }
        }
        for (k, a_row) in &a_keyed {
            if !b_map.contains_key(k.as_str()) {
                added_rows.push((*a_row).clone());
            }
        }
    } else {
        let b_set: HashSet<&Vec<String>> = before.rows.iter().collect();
        let a_set: HashSet<&Vec<String>> = after.rows.iter().collect();
        for r in &before.rows {
            if !a_set.contains(r) {
                removed_rows.push(r.clone());
            }
        }
        for r in &after.rows {
            if !b_set.contains(r) {
                added_rows.push(r.clone());
            }
        }
    }

    if added_columns.is_empty()
        && removed_columns.is_empty()
        && added_rows.is_empty()
        && removed_rows.is_empty()
        && changed_rows.is_empty()
    {
        return None;
    }

    Some(TableDiff {
        label: after.label(idx),
        added_columns,
        removed_columns,
        added_rows,
        removed_rows,
        changed_rows,
    })
}

fn compute_semantic_diff(
    before: &SemanticSnapshotContent,
    after: &SemanticSnapshotContent,
) -> SemanticDiff {
    // 1. Headings diff
    let mut added_headings = Vec::new();
    let mut removed_headings = Vec::new();
    let mut changed_headings = Vec::new();

    let before_by_id: HashMap<&str, &SemanticHeading> =
        before.headings.iter().map(|h| (h.id.as_str(), h)).collect();
    let after_by_id: HashMap<&str, &SemanticHeading> =
        after.headings.iter().map(|h| (h.id.as_str(), h)).collect();

    for h in &before.headings {
        match after_by_id.get(h.id.as_str()) {
            Some(ah) => {
                if ah.title != h.title || ah.level != h.level {
                    changed_headings.push(HeadingChange {
                        id: h.id.clone(),
                        before_level: h.level,
                        after_level: ah.level,
                        before_title: h.title.clone(),
                        after_title: ah.title.clone(),
                    });
                }
            }
            None => removed_headings.push(h.clone()),
        }
    }
    for h in &after.headings {
        if !before_by_id.contains_key(h.id.as_str()) {
            added_headings.push(h.clone());
        }
    }

    // 2. Blocks diff (exact matches removed first, then high-similarity pairing within section)
    let mut after_counts: HashMap<(Option<&str>, &str), usize> = HashMap::new();
    for b in &after.blocks {
        *after_counts
            .entry((b.section_id.as_deref(), b.text.as_str()))
            .or_insert(0) += 1;
    }
    let mut unmatched_before = Vec::new();
    let mut matched_after_counts: HashMap<(Option<&str>, &str), usize> = HashMap::new();
    for b in &before.blocks {
        let key = (b.section_id.as_deref(), b.text.as_str());
        if let Some(rem) = after_counts.get_mut(&key) {
            if *rem > 0 {
                *rem -= 1;
                *matched_after_counts.entry(key).or_insert(0) += 1;
                continue;
            }
        }
        unmatched_before.push(b.clone());
    }
    let mut unmatched_after = Vec::new();
    for b in &after.blocks {
        let key = (b.section_id.as_deref(), b.text.as_str());
        if let Some(m) = matched_after_counts.get_mut(&key) {
            if *m > 0 {
                *m -= 1;
                continue;
            }
        }
        unmatched_after.push(b.clone());
    }

    let before_tokens: Vec<Vec<String>> = unmatched_before
        .iter()
        .map(|b| tokenize_sorted_unique_words(&b.text))
        .collect();
    let after_tokens: Vec<Vec<String>> = unmatched_after
        .iter()
        .map(|a| tokenize_sorted_unique_words(&a.text))
        .collect();

    let mut used_after = vec![false; unmatched_after.len()];
    let mut changed_blocks = Vec::new();
    let mut removed_blocks = Vec::new();

    for (bi, b) in unmatched_before.into_iter().enumerate() {
        let mut best_idx: Option<usize> = None;
        let mut best_sim = 0.0_f64;
        let b_toks = &before_tokens[bi];
        for (j, a) in unmatched_after.iter().enumerate() {
            if used_after[j] {
                continue;
            }
            let same_section = b.section_id == a.section_id;
            let threshold: f64 = if same_section { 0.25 } else { 0.55 };
            let sim = sorted_word_jaccard(b_toks, &after_tokens[j], threshold.max(best_sim));
            if sim >= threshold && sim > best_sim {
                best_sim = sim;
                best_idx = Some(j);
            }
        }
        if let Some(j) = best_idx {
            used_after[j] = true;
            let a = &unmatched_after[j];
            changed_blocks.push(BlockChange {
                section_id: a.section_id.clone().or(b.section_id),
                section_title: a.section_title.clone().or(b.section_title),
                before: b.text,
                after: a.text.clone(),
            });
        } else {
            removed_blocks.push(b);
        }
    }
    let added_blocks: Vec<SemanticBlock> = unmatched_after
        .into_iter()
        .enumerate()
        .filter_map(|(j, a)| if used_after[j] { None } else { Some(a) })
        .collect();

    // 3. Tables diff
    let mut matched_after_tables = vec![false; after.tables.len()];
    let mut changed_tables = Vec::new();
    let mut removed_tables = Vec::new();

    for (bi, bt) in before.tables.iter().enumerate() {
        // Match by heading+headers, then heading, then headers, then same index.
        let found = after
            .tables
            .iter()
            .enumerate()
            .find(|(ai, at)| {
                !matched_after_tables[*ai]
                    && bt.heading.is_some()
                    && bt.heading == at.heading
                    && bt.headers == at.headers
            })
            .or_else(|| {
                after.tables.iter().enumerate().find(|(ai, at)| {
                    !matched_after_tables[*ai] && bt.heading.is_some() && bt.heading == at.heading
                })
            })
            .or_else(|| {
                after.tables.iter().enumerate().find(|(ai, at)| {
                    !matched_after_tables[*ai] && !bt.headers.is_empty() && bt.headers == at.headers
                })
            })
            .or_else(|| {
                if bi < after.tables.len() && !matched_after_tables[bi] {
                    Some((bi, &after.tables[bi]))
                } else {
                    None
                }
            });

        if let Some((ai, at)) = found {
            matched_after_tables[ai] = true;
            if let Some(td) = diff_table_pair(bt, at, ai) {
                changed_tables.push(td);
            }
        } else {
            removed_tables.push(bt.clone());
        }
    }

    let added_tables: Vec<SemanticTable> = after
        .tables
        .iter()
        .enumerate()
        .filter_map(|(ai, at)| {
            if matched_after_tables[ai] {
                None
            } else {
                Some(at.clone())
            }
        })
        .collect();

    SemanticDiff {
        added_headings,
        removed_headings,
        changed_headings,
        added_blocks,
        removed_blocks,
        changed_blocks,
        added_tables,
        removed_tables,
        changed_tables,
    }
}

fn render_diff_markdown(
    target: &WatchTarget,
    from: &SnapshotCommit,
    to: &SnapshotCommit,
    diff: &SemanticDiff,
    single_snapshot_note: bool,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# Ledger Diff: {} (r{} -> r{})",
        target.name, from.rev, to.rev
    );
    let _ = writeln!(out, "- URL: {}", target.url);
    let _ = writeln!(
        out,
        "- From: r{} (`sha256:{}`, {})",
        from.rev,
        short_hash(&from.content_hash),
        from.fetched_at_iso
    );
    let heal_note = if to.healed {
        ", selector: healed"
    } else if to.selector_status != "none" {
        ", selector: matched"
    } else {
        ""
    };
    let _ = writeln!(
        out,
        "- To: r{} (`sha256:{}`, {}{})",
        to.rev,
        short_hash(&to.content_hash),
        to.fetched_at_iso,
        heal_note
    );

    if single_snapshot_note {
        out.push_str("\n_Only 1 snapshot recorded; no prior revision to diff against._\n");
        return out;
    }

    if !diff.has_changes() {
        out.push_str("\n_No semantic changes._\n");
        return out;
    }

    if !diff.added_headings.is_empty()
        || !diff.removed_headings.is_empty()
        || !diff.changed_headings.is_empty()
    {
        out.push_str("\n## Headings\n");
        for h in &diff.added_headings {
            let hashes = "#".repeat(h.level.clamp(1, 6) as usize);
            let _ = writeln!(out, "- + `{hashes} {}`", h.title);
        }
        for h in &diff.removed_headings {
            let hashes = "#".repeat(h.level.clamp(1, 6) as usize);
            let _ = writeln!(out, "- - `{hashes} {}`", h.title);
        }
        for c in &diff.changed_headings {
            let _ = writeln!(
                out,
                "- ~ `h{} {}` -> `h{} {}`",
                c.before_level, c.before_title, c.after_level, c.after_title
            );
        }
    }

    if !diff.added_blocks.is_empty()
        || !diff.removed_blocks.is_empty()
        || !diff.changed_blocks.is_empty()
    {
        out.push_str("\n## Blocks\n");
        for c in &diff.changed_blocks {
            let sec = c
                .section_title
                .as_deref()
                .map(|s| format!("[{s}] "))
                .unwrap_or_default();
            let _ = writeln!(out, "- ~ {sec}\"{}\" -> \"{}\"", c.before, c.after);
        }
        for b in &diff.added_blocks {
            let sec = b
                .section_title
                .as_deref()
                .map(|s| format!("[{s}] "))
                .unwrap_or_default();
            let _ = writeln!(out, "- + {sec}\"{}\"", b.text);
        }
        for b in &diff.removed_blocks {
            let sec = b
                .section_title
                .as_deref()
                .map(|s| format!("[{s}] "))
                .unwrap_or_default();
            let _ = writeln!(out, "- - {sec}\"{}\"", b.text);
        }
    }

    if !diff.added_tables.is_empty()
        || !diff.removed_tables.is_empty()
        || !diff.changed_tables.is_empty()
    {
        out.push_str("\n## Tables\n");
        for (idx, t) in diff.added_tables.iter().enumerate() {
            let _ = writeln!(
                out,
                "- + Table `{}` ({} cols, {} rows)",
                t.label(idx),
                t.headers.len(),
                t.rows.len()
            );
        }
        for (idx, t) in diff.removed_tables.iter().enumerate() {
            let _ = writeln!(
                out,
                "- - Table `{}` ({} cols, {} rows)",
                t.label(idx),
                t.headers.len(),
                t.rows.len()
            );
        }
        for td in &diff.changed_tables {
            let _ = writeln!(out, "### {}", td.label);
            if !td.added_columns.is_empty() {
                let _ = writeln!(out, "- + cols: {}", td.added_columns.join(", "));
            }
            if !td.removed_columns.is_empty() {
                let _ = writeln!(out, "- - cols: {}", td.removed_columns.join(", "));
            }
            for r in &td.changed_rows {
                let _ = writeln!(
                    out,
                    "- ~ [{}] `{}` -> `{}`",
                    r.key,
                    r.before.join(" | "),
                    r.after.join(" | ")
                );
            }
            for r in &td.added_rows {
                let _ = writeln!(out, "- + `{}`", r.join(" | "));
            }
            for r in &td.removed_rows {
                let _ = writeln!(out, "- - `{}`", r.join(" | "));
            }
        }
    }

    out
}

fn render_diff_json(
    target: &WatchTarget,
    from: &SnapshotCommit,
    to: &SnapshotCommit,
    diff: &SemanticDiff,
    single_snapshot_note: bool,
) -> Value {
    let commit_ref = |c: &SnapshotCommit| {
        json!({
            "rev": c.rev,
            "commit_hash": c.commit_hash,
            "content_hash": c.content_hash,
            "fetched_at_unix_ms": c.fetched_at_unix_ms,
            "fetched_at_iso": c.fetched_at_iso,
            "http_status": c.http_status,
            "fetch_tier": c.fetch_tier,
            "selector_status": c.selector_status,
            "healed": c.healed,
        })
    };
    json!({
        "schema_version": 1,
        "target": target.name,
        "url": target.url,
        "from": commit_ref(from),
        "to": commit_ref(to),
        "single_snapshot": single_snapshot_note,
        "has_changes": diff.has_changes(),
        "headings": {
            "added": diff.added_headings.iter().map(SemanticHeading::to_json).collect::<Vec<_>>(),
            "removed": diff.removed_headings.iter().map(SemanticHeading::to_json).collect::<Vec<_>>(),
            "changed": diff.changed_headings.iter().map(|c| json!({
                "id": c.id,
                "before_level": c.before_level,
                "after_level": c.after_level,
                "before_title": c.before_title,
                "after_title": c.after_title,
            })).collect::<Vec<_>>(),
        },
        "blocks": {
            "added": diff.added_blocks.iter().map(SemanticBlock::to_json).collect::<Vec<_>>(),
            "removed": diff.removed_blocks.iter().map(SemanticBlock::to_json).collect::<Vec<_>>(),
            "changed": diff.changed_blocks.iter().map(|c| json!({
                "section_id": c.section_id,
                "section_title": c.section_title,
                "before": c.before,
                "after": c.after,
            })).collect::<Vec<_>>(),
        },
        "tables": {
            "added": diff.added_tables.iter().map(SemanticTable::to_json).collect::<Vec<_>>(),
            "removed": diff.removed_tables.iter().map(SemanticTable::to_json).collect::<Vec<_>>(),
            "changed": diff.changed_tables.iter().map(|t| json!({
                "label": t.label,
                "added_columns": t.added_columns,
                "removed_columns": t.removed_columns,
                "added_rows": t.added_rows,
                "removed_rows": t.removed_rows,
                "changed_rows": t.changed_rows.iter().map(|r| json!({
                    "key": r.key,
                    "before": r.before,
                    "after": r.after,
                })).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
        },
    })
}

// ---------------------------------------------------------------------------
// Fetching helper
// ---------------------------------------------------------------------------

fn tier_label(tier: FetchTier) -> &'static str {
    match tier {
        FetchTier::Auto => "auto",
        FetchTier::Http => "http",
        FetchTier::Browser => "browser",
        FetchTier::Headed => "headed",
    }
}

async fn fetch_target_html(
    url: &str,
    direct: bool,
    timeout_secs: u64,
) -> Result<FetchResponse, String> {
    let timeout = Duration::from_secs(timeout_secs.max(1));
    if !direct && timeout_secs == DEFAULT_LEDGER_TIMEOUT_SECS {
        if let Some(client) = crate::daemon::discover_compatible_client(None).await? {
            let mut req = DaemonFetchRequest::get(url.to_string());
            req.tier = DaemonTier::Auto;
            let result = tokio::time::timeout(timeout, client.fetch(req))
                .await
                .map_err(|_| format!("daemon fetch timed out after {timeout_secs}s for {url}"))?
                .map_err(|e| {
                    format!("daemon fetch failed for {url}: {} ({})", e.message, e.kind)
                })?;
            let tier = match result.tier {
                DaemonTier::Auto => FetchTier::Auto,
                DaemonTier::Http => FetchTier::Http,
                DaemonTier::Browser => FetchTier::Browser,
                DaemonTier::Headed => FetchTier::Headed,
            };
            return Ok(FetchResponse::new(
                result.status,
                result.final_url,
                result.headers,
                result.body,
                tier,
            )
            .with_optional_protocol(result.protocol));
        }
    }

    let mut http_opts = HttpOptions {
        direct,
        timeout,
        ..HttpOptions::default()
    };
    crate::policy::guard_http(&mut http_opts);
    let http = HttpClient::new(http_opts).map_err(|e| format!("initializing HTTP client: {e}"))?;
    let mut fetcher = Fetcher::new(http, FetchOptions::default());
    let lane = crate::browser_adapter::BrowserLane::open(None, None, None, None, None);
    if let Some(ref lane) = lane {
        fetcher = fetcher.with_browser(lane.backend());
    }
    let resp = fetcher
        .fetch(HttpRequest::get(url.to_string()), FetchTier::Auto)
        .await
        .map_err(|e| format!("fetching {url}: {} ({})", e.message, e.kind.as_str()))?;
    drop(lane);
    Ok(resp)
}

// ---------------------------------------------------------------------------
// Command handlers
// ---------------------------------------------------------------------------

fn resolve_since_commit<'a>(
    commits: &'a [SnapshotCommit],
    since: &str,
) -> Result<&'a SnapshotCommit, String> {
    let s = since.trim();
    if s.is_empty() {
        return Err("--since cannot be empty".into());
    }

    // 1. HEAD~N shorthand
    if let Some(rest) = s.strip_prefix("HEAD~").or_else(|| s.strip_prefix("head~")) {
        let n: usize = rest
            .parse()
            .map_err(|_| format!("invalid --since revision '{s}'"))?;
        let idx = commits.len().saturating_sub(1 + n);
        return commits
            .get(idx)
            .ok_or_else(|| format!("revision '{s}' out of range"));
    }

    // 2. Revision number: `1`, `r1`, `rev1`
    let rev_digits = s
        .strip_prefix("rev")
        .or_else(|| s.strip_prefix('r'))
        .or_else(|| s.strip_prefix('R'))
        .unwrap_or(s);
    if !rev_digits.is_empty()
        && rev_digits.len() <= 9
        && rev_digits.bytes().all(|b| b.is_ascii_digit())
    {
        if let Ok(rev) = rev_digits.parse::<u64>() {
            // Fast O(1) direct index lookup for standard 1..=N revision sequences.
            if rev > 0 {
                if let Some(c) = commits.get((rev - 1) as usize) {
                    if c.rev == rev {
                        return Ok(c);
                    }
                }
            }
            if let Some(found) = commits.iter().find(|c| c.rev == rev) {
                return Ok(found);
            }
            return Err(format!("revision r{rev} not found"));
        }
    }

    // 3. Hash prefix (`sha256:...` or hex prefix matching commit_hash or content_hash)
    let hash_probe = s.strip_prefix("sha256:").unwrap_or(s);
    if hash_probe.len() >= 6 && hash_probe.bytes().all(|b| b.is_ascii_hexdigit()) {
        let probe_bytes = hash_probe.as_bytes();
        let starts_ci = |full: &str| {
            let hex = full.strip_prefix("sha256:").unwrap_or(full).as_bytes();
            hex.len() >= probe_bytes.len()
                && hex[..probe_bytes.len()].eq_ignore_ascii_case(probe_bytes)
        };
        if let Some(found) = commits
            .iter()
            .rev()
            .find(|c| starts_ci(&c.commit_hash) || starts_ci(&c.content_hash))
        {
            return Ok(found);
        }
    }

    // 4. Date / ISO-8601 / Unix timestamp: latest snapshot at or before `since`
    //    (falling back to earliest snapshot if all snapshots are newer).
    if let Some(target_ms) = parse_since_timestamp_ms(s) {
        if let Some(found) = commits
            .iter()
            .rev()
            .find(|c| c.fetched_at_unix_ms <= target_ms)
        {
            return Ok(found);
        }
        return commits
            .first()
            .ok_or_else(|| "no snapshots available".to_string());
    }

    Err(format!(
        "could not resolve --since '{s}' as a revision (e.g. r1, HEAD~1), hash prefix, or date (YYYY-MM-DD)"
    ))
}

fn run_watch(
    url: String,
    selector: Option<String>,
    section: Option<String>,
    name: Option<String>,
    store_dir: Option<PathBuf>,
) -> Result<(), String> {
    let parsed = Url::parse(&url).map_err(|e| format!("invalid URL '{url}': {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "unsupported URL scheme '{}': only http:// and https:// are supported",
            parsed.scheme()
        ));
    }
    let store = LedgerStore::new(resolve_store_dir(store_dir));
    let mut targets = store.load_targets()?;
    let now = now_unix_ms();

    let existing_idx = if let Some(ref explicit) = name {
        let clean = sanitize_target_name(explicit)?;
        targets.iter().position(|t| t.name == clean)
    } else {
        targets.iter().position(|t| t.url == url)
    };

    let (created, saved_target) = if let Some(idx) = existing_idx {
        let t = &mut targets[idx];
        let selector_changed = t.selector != selector;
        t.url = url;
        t.selector = selector;
        t.section = section;
        t.updated_at_unix_ms = now;
        if selector_changed {
            t.adaptive_fingerprint = None;
        }
        (false, t.clone())
    } else {
        let target_name = if let Some(explicit) = name {
            sanitize_target_name(&explicit)?
        } else {
            let base = slugify_url(&parsed);
            if !targets.iter().any(|t| t.name == base) {
                base
            } else {
                let mut n = 2usize;
                loop {
                    let cand = format!("{base}-{n}");
                    if !targets.iter().any(|t| t.name == cand) {
                        break cand;
                    }
                    n += 1;
                }
            }
        };
        let target = WatchTarget {
            name: target_name,
            url,
            selector,
            section,
            created_at_unix_ms: now,
            updated_at_unix_ms: now,
            head_rev: 0,
            head_commit_hash: None,
            head_content_hash: None,
            adaptive_fingerprint: None,
        };
        targets.push(target.clone());
        (true, target)
    };

    store.save_targets(&targets)?;
    let out = json!({
        "schema_version": 1,
        "action": "watch",
        "created": created,
        "store": store.root.display().to_string(),
        "target": saved_target.to_json(),
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&out).map_err(|e| format!("serializing watch output: {e}"))?
    );
    Ok(())
}

fn run_sync(
    target_filter: Option<String>,
    store_dir: Option<PathBuf>,
    direct: bool,
    timeout: u64,
) -> Result<(), String> {
    let store = LedgerStore::new(resolve_store_dir(store_dir));
    let mut targets = store.load_targets()?;
    if targets.is_empty() {
        return Err(
            "no watched targets in ledger store; run 'rscr ledger watch <url>' first".into(),
        );
    }

    let indices: Vec<usize> = if let Some(ref query) = target_filter {
        let idx = targets
            .iter()
            .position(|t| t.name == *query || t.url == *query)
            .ok_or_else(|| format!("watched target '{query}' not found"))?;
        vec![idx]
    } else {
        (0..targets.len()).collect()
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("starting async runtime: {e}"))?;

    let mut results = Vec::new();
    let mut committed_count = 0usize;
    let mut unchanged_count = 0usize;

    for idx in indices {
        let target = &mut targets[idx];
        let resp = rt.block_on(fetch_target_html(&target.url, direct, timeout))?;
        if !(200..300).contains(&resp.status) {
            return Err(format!(
                "fetching '{}' ({}) returned HTTP {}",
                target.name, target.url, resp.status
            ));
        }
        let decoded = ContentInput::new(
            resp.status,
            &resp.headers,
            &resp.body,
            resp.tier,
            &resp.final_url,
        )
        .decode_source()
        .map_err(|e| format!("decoding HTML for '{}': {}", target.name, e.message))?;

        let raw_html_hash = sha256_digest(decoded.as_bytes());
        let scoped = scope_html_with_adaptive(
            &decoded,
            target.selector.as_deref(),
            target.adaptive_fingerprint.as_deref(),
        )?;
        let snapshot = extract_semantic_snapshot(&scoped.clean_html, target.section.as_deref())?;
        let content_hash = snapshot.content_hash()?;
        let fetched_at_unix_ms = now_unix_ms();
        let fetched_at_iso = format_unix_ms_iso(fetched_at_unix_ms);

        if let Some(fp) = scoped.updated_fingerprint {
            target.adaptive_fingerprint = Some(fp);
        }
        target.updated_at_unix_ms = fetched_at_unix_ms;

        if target.head_content_hash.as_deref() == Some(content_hash.as_str()) {
            unchanged_count += 1;
            results.push(json!({
                "target": target.name,
                "url": target.url,
                "committed": false,
                "changed": false,
                "rev": target.head_rev,
                "commit_hash": target.head_commit_hash,
                "content_hash": content_hash,
                "http_status": resp.status,
                "fetch_tier": tier_label(resp.tier),
                "selector_status": scoped.selector_status,
                "healed": scoped.healed,
                "heal_score": scoped.heal_score,
                "heal_confidence": scoped.heal_confidence,
                "relocated_dom_path": scoped.relocated_dom_path,
            }));
            continue;
        }

        store.write_object(&snapshot, &content_hash)?;
        let rev = target.head_rev + 1;
        let mut commit = SnapshotCommit {
            rev,
            target: target.name.clone(),
            url: target.url.clone(),
            final_url: resp.final_url.clone(),
            parent_hash: target.head_commit_hash.clone(),
            content_hash: content_hash.clone(),
            raw_html_hash,
            commit_hash: String::new(),
            fetched_at_unix_ms,
            fetched_at_iso,
            http_status: resp.status,
            fetch_tier: tier_label(resp.tier).to_string(),
            selector: target.selector.clone(),
            section: target.section.clone(),
            selector_status: scoped.selector_status.clone(),
            healed: scoped.healed,
            heal_score: scoped.heal_score,
            heal_confidence: scoped.heal_confidence,
            relocated_dom_path: scoped.relocated_dom_path.clone(),
            headings_count: snapshot.headings.len(),
            blocks_count: snapshot.blocks.len(),
            tables_count: snapshot.tables.len(),
        };
        commit.commit_hash = commit.compute_commit_hash();
        store.append_commit(&commit)?;

        target.head_rev = rev;
        target.head_commit_hash = Some(commit.commit_hash.clone());
        target.head_content_hash = Some(content_hash);
        committed_count += 1;

        let mut entry = Map::new();
        entry.insert("target".into(), json!(target.name));
        entry.insert("url".into(), json!(target.url));
        entry.insert("committed".into(), json!(true));
        entry.insert("changed".into(), json!(true));
        entry.insert("rev".into(), json!(commit.rev));
        entry.insert("commit_hash".into(), json!(commit.commit_hash));
        entry.insert("parent_hash".into(), json!(commit.parent_hash));
        entry.insert("content_hash".into(), json!(commit.content_hash));
        entry.insert("http_status".into(), json!(commit.http_status));
        entry.insert("fetch_tier".into(), json!(commit.fetch_tier));
        entry.insert("selector_status".into(), json!(commit.selector_status));
        entry.insert("healed".into(), json!(commit.healed));
        entry.insert("heal_score".into(), json!(commit.heal_score));
        entry.insert("heal_confidence".into(), json!(commit.heal_confidence));
        entry.insert(
            "relocated_dom_path".into(),
            json!(commit.relocated_dom_path),
        );
        entry.insert(
            "summary".into(),
            json!({
                "headings": commit.headings_count,
                "blocks": commit.blocks_count,
                "tables": commit.tables_count,
            }),
        );
        results.push(Value::Object(entry));
    }

    store.save_targets(&targets)?;

    let out = json!({
        "schema_version": 1,
        "action": "sync",
        "store": store.root.display().to_string(),
        "synced": results.len(),
        "committed": committed_count,
        "unchanged": unchanged_count,
        "results": results,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&out).map_err(|e| format!("serializing sync output: {e}"))?
    );
    Ok(())
}

fn run_diff(
    target_query: String,
    since: Option<String>,
    _md: bool,
    as_json: bool,
    store_dir: Option<PathBuf>,
) -> Result<(), String> {
    let store = LedgerStore::new(resolve_store_dir(store_dir));
    let targets = store.load_targets()?;
    let target = store
        .find_target(&targets, &target_query)
        .ok_or_else(|| format!("watched target '{target_query}' not found"))?;
    let commits = store.load_commits(&target.name)?;
    if commits.is_empty() {
        return Err(format!(
            "no snapshots recorded for target '{}'; run 'rscr ledger sync' first",
            target.name
        ));
    }

    let to_commit = commits.last().unwrap();
    let (from_commit, single_snapshot_note) = if let Some(ref since_raw) = since {
        (resolve_since_commit(&commits, since_raw)?, false)
    } else if commits.len() >= 2 {
        (&commits[commits.len() - 2], false)
    } else {
        (&commits[0], true)
    };

    let before = store.load_object(&from_commit.content_hash)?;
    let after = store.load_object(&to_commit.content_hash)?;
    let diff = compute_semantic_diff(&before, &after);

    if as_json {
        let payload = render_diff_json(target, from_commit, to_commit, &diff, single_snapshot_note);
        println!(
            "{}",
            serde_json::to_string_pretty(&payload)
                .map_err(|e| format!("serializing diff JSON: {e}"))?
        );
    } else {
        print!(
            "{}",
            render_diff_markdown(target, from_commit, to_commit, &diff, single_snapshot_note)
        );
    }
    Ok(())
}

fn run_log(target_query: String, store_dir: Option<PathBuf>) -> Result<(), String> {
    let store = LedgerStore::new(resolve_store_dir(store_dir));
    let targets = store.load_targets()?;
    let target = store
        .find_target(&targets, &target_query)
        .ok_or_else(|| format!("watched target '{target_query}' not found"))?;
    let commits = store.load_commits(&target.name)?;
    let newest_first: Vec<Value> = commits.iter().rev().map(SnapshotCommit::to_json).collect();
    let out = json!({
        "schema_version": 1,
        "action": "log",
        "store": store.root.display().to_string(),
        "target": target.name,
        "url": target.url,
        "selector": target.selector,
        "section": target.section,
        "total_commits": commits.len(),
        "head_rev": target.head_rev,
        "head_commit_hash": target.head_commit_hash,
        "commits": newest_first,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&out).map_err(|e| format!("serializing log output: {e}"))?
    );
    Ok(())
}

fn run_verify(target_query: String, store_dir: Option<PathBuf>) -> Result<(), String> {
    let store = LedgerStore::new(resolve_store_dir(store_dir));
    let targets = store.load_targets()?;
    let target = store
        .find_target(&targets, &target_query)
        .ok_or_else(|| format!("watched target '{target_query}' not found"))?;
    let commits = store.load_commits(&target.name)?;

    let mut issues: Vec<String> = Vec::new();
    let mut prev_commit_hash: Option<String> = None;
    let mut checked = 0usize;

    for (idx, commit) in commits.iter().enumerate() {
        checked += 1;
        let expected_rev = (idx + 1) as u64;
        if commit.rev != expected_rev {
            issues.push(format!(
                "rev sequence mismatch at index {idx}: expected r{expected_rev}, found r{}",
                commit.rev
            ));
        }
        if commit.parent_hash != prev_commit_hash {
            issues.push(format!(
                "parent hash chain broken at r{}: expected {:?}, found {:?}",
                commit.rev, prev_commit_hash, commit.parent_hash
            ));
        }

        let expected_commit_hash = commit.compute_commit_hash();
        if commit.commit_hash != expected_commit_hash {
            issues.push(format!(
                "commit hash mismatch at r{}: recorded {}, computed {expected_commit_hash}",
                commit.rev, commit.commit_hash
            ));
        }

        match store.read_object_raw(&commit.content_hash) {
            Ok(raw_bytes) => {
                let raw_digest = sha256_digest(raw_bytes.as_bytes());
                if raw_digest != commit.content_hash {
                    issues.push(format!(
                        "content object tampered at r{}: expected {}, actual file hash {raw_digest}",
                        commit.rev, commit.content_hash
                    ));
                } else {
                    match serde_json::from_str::<Value>(&raw_bytes)
                        .map_err(|e| e.to_string())
                        .and_then(SemanticSnapshotContent::from_json_owned)
                        .and_then(|c| c.content_hash())
                    {
                        Ok(canonical_hash) if canonical_hash == commit.content_hash => {}
                        Ok(canonical_hash) => {
                            issues.push(format!(
                                "canonical content hash mismatch at r{}: expected {}, recomputed {canonical_hash}",
                                commit.rev, commit.content_hash
                            ));
                        }
                        Err(e) => {
                            issues
                                .push(format!("corrupted snapshot object at r{}: {e}", commit.rev));
                        }
                    }
                }
            }
            Err(e) => {
                issues.push(format!("missing snapshot object at r{}: {e}", commit.rev));
            }
        }

        prev_commit_hash = Some(commit.commit_hash.clone());
    }

    if let Some(last) = commits.last() {
        if target.head_rev != last.rev {
            issues.push(format!(
                "target head_rev mismatch: targets.json has r{}, log ends at r{}",
                target.head_rev, last.rev
            ));
        }
        if target.head_commit_hash.as_deref() != Some(last.commit_hash.as_str()) {
            issues.push(format!(
                "target head_commit_hash mismatch: targets.json has {:?}, log ends at {}",
                target.head_commit_hash, last.commit_hash
            ));
        }
    }

    let verified = issues.is_empty();
    let payload = json!({
        "schema_version": 1,
        "action": "verify",
        "store": store.root.display().to_string(),
        "target": target.name,
        "url": target.url,
        "verified": verified,
        "checked_commits": checked,
        "head_rev": commits.last().map(|c| c.rev).unwrap_or(0),
        "head_commit_hash": commits.last().map(|c| c.commit_hash.clone()),
        "issues": issues,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&payload)
            .map_err(|e| format!("serializing verify output: {e}"))?
    );

    if verified {
        Ok(())
    } else {
        Err(format!(
            "ledger verification failed for '{}' ({} issue(s))",
            target.name,
            issues.len()
        ))
    }
}

pub fn run(action: LedgerAction) -> Result<(), String> {
    match action {
        LedgerAction::Watch {
            url,
            selector,
            section,
            name,
            store,
        } => run_watch(url, selector, section, name, store),
        LedgerAction::Sync {
            target,
            store,
            direct,
            timeout,
        } => run_sync(target, store, direct, timeout),
        LedgerAction::Diff {
            target,
            since,
            md,
            json,
            store,
        } => run_diff(target, since, md, json, store),
        LedgerAction::Log { target, store } => run_log(target, store),
        LedgerAction::Verify { target, store } => run_verify(target, store),
    }
}

#[cfg(test)]
pub(crate) fn bench_ledger_workload() -> (f64, f64, f64) {
    use std::time::Instant;

    let dir = std::env::temp_dir().join(format!("rscr-lb2-ledger-bench-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let store = LedgerStore::new(dir.clone());
    store.ensure_dirs().unwrap();

    // Seed 500 targets
    let now = 1_700_000_000_000u64;
    let targets: Vec<WatchTarget> = (0..500)
        .map(|i| WatchTarget {
            name: format!("target-{i:04}"),
            url: format!("https://site-{}.example.com/docs/v1/page-{i}", i % 25),
            selector: Some("main article".to_owned()),
            section: None,
            created_at_unix_ms: now - 10_000,
            updated_at_unix_ms: now,
            head_rev: 0,
            head_commit_hash: None,
            head_content_hash: None,
            adaptive_fingerprint: None,
        })
        .collect();
    store.save_targets(&targets).unwrap();

    let make_snapshot = |variant: usize| -> SemanticSnapshotContent {
        let headings = (0..10)
            .map(|h| SemanticHeading {
                level: if h == 0 { 1 } else { 2 },
                id: format!("sec-{h}"),
                title: format!("Section {h} Title"),
            })
            .collect();
        let blocks = (0..40)
            .map(|b| {
                let text = if b % 5 == 0 {
                    format!(
                        "Section {} paragraph {} revision {} with updated throughput metrics and latency figures.",
                        b / 4,
                        b,
                        variant
                    )
                } else {
                    format!(
                        "Section {} stable paragraph {} documenting architecture, hashing, and verification.",
                        b / 4,
                        b
                    )
                };
                SemanticBlock {
                    section_id: Some(format!("sec-{}", b / 4)),
                    section_title: Some(format!("Section {} Title", b / 4)),
                    block_hash: sha256_digest(text.as_bytes()),
                    text,
                }
            })
            .collect();
        let tables = (0..3)
            .map(|t| {
                let headers = vec!["Metric".into(), "Value".into(), "Unit".into()];
                let rows: Vec<Vec<String>> = (0..15)
                    .map(|r| {
                        vec![
                            format!("row-{r}"),
                            format!("{}", r * 10 + if r == 7 { variant } else { 0 }),
                            "ms".into(),
                        ]
                    })
                    .collect();
                let hash_payload = json!({
                    "heading": format!("Table {t}"),
                    "caption": Value::Null,
                    "headers": headers,
                    "rows": rows,
                });
                let table_hash =
                    sha256_digest(&serde_json::to_vec(&hash_payload).unwrap_or_default());
                SemanticTable {
                    heading: Some(format!("Table {t}")),
                    caption: None,
                    headers,
                    rows,
                    table_hash,
                }
            })
            .collect();
        SemanticSnapshotContent {
            title: Some(format!("Benchmark Snapshot {variant}")),
            headings,
            blocks,
            tables,
        }
    };

    let snap_a = make_snapshot(1);
    let snap_b = make_snapshot(2);
    let hash_a = snap_a.content_hash().unwrap();
    let hash_b = snap_b.content_hash().unwrap();

    // (b1) Append 500 commits + write 50 objects (with dedup hits)
    let t_append = Instant::now();
    let mut prev_hash: Option<String> = None;
    for rev in 1..=500u64 {
        let (snap, chash) = if rev % 2 == 0 {
            (&snap_a, &hash_a)
        } else {
            (&snap_b, &hash_b)
        };
        if rev <= 50 {
            store.write_object(snap, chash).unwrap();
        }
        let ts = now + rev * 60_000;
        let mut commit = SnapshotCommit {
            rev,
            target: "target-0000".to_owned(),
            url: "https://site-0.example.com/docs/v1/page-0".to_owned(),
            final_url: "https://site-0.example.com/docs/v1/page-0".to_owned(),
            parent_hash: prev_hash.clone(),
            content_hash: chash.clone(),
            raw_html_hash: chash.clone(),
            commit_hash: String::new(),
            fetched_at_unix_ms: ts,
            fetched_at_iso: format_unix_ms_iso(ts),
            http_status: 200,
            fetch_tier: "http".to_owned(),
            selector: Some("main article".to_owned()),
            section: None,
            selector_status: "matched".to_owned(),
            healed: false,
            heal_score: None,
            heal_confidence: None,
            relocated_dom_path: None,
            headings_count: snap.headings.len(),
            blocks_count: snap.blocks.len(),
            tables_count: snap.tables.len(),
        };
        commit.commit_hash = commit.compute_commit_hash();
        store.append_commit(&commit).unwrap();
        prev_hash = Some(commit.commit_hash);
    }
    let append_ms = t_append.elapsed().as_secs_f64() * 1000.0;

    // (b2) Record lookup & query: 20x load_commits + 20x load_targets/find_target + 2,000x resolve_since_commit
    let t_query = Instant::now();
    let mut commits = Vec::new();
    for _ in 0..20 {
        let loaded_targets = store.load_targets().unwrap();
        let found = store.find_target(&loaded_targets, "target-0499").unwrap();
        assert_eq!(found.name, "target-0499");
        commits = store.load_commits("target-0000").unwrap();
    }
    assert_eq!(commits.len(), 500);
    let sample_prefix = commits[250].commit_hash[7..15].to_owned();
    let mut resolved_revs = 0u64;
    for i in 0..2_000 {
        let q = match i % 4 {
            0 => format!("r{}", (i % 500) + 1),
            1 => format!("HEAD~{}", i % 100),
            2 => sample_prefix.clone(),
            _ => format!("{}", (now + ((i as u64 % 500) + 1) * 60_000) / 1000),
        };
        let c = resolve_since_commit(&commits, &q).unwrap();
        resolved_revs += c.rev;
    }
    assert!(resolved_revs > 0);
    let query_ms = t_query.elapsed().as_secs_f64() * 1000.0;

    // (b3) Semantic diff (200x) + object load/hash verification (20x)
    let t_diff = Instant::now();
    let mut change_sum = 0usize;
    for _ in 0..200 {
        let diff = compute_semantic_diff(&snap_a, &snap_b);
        change_sum += diff.changed_blocks.len() + diff.changed_tables.len();
    }
    for _ in 0..20 {
        let obj = store.load_object(&hash_a).unwrap();
        assert_eq!(obj.content_hash().unwrap(), hash_a);
    }
    assert!(change_sum > 0);
    let diff_ms = t_diff.elapsed().as_secs_f64() * 1000.0;

    let _ = fs::remove_dir_all(&dir);
    (append_ms, query_ms, diff_ms)
}
