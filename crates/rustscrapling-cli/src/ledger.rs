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
use std::fs::{self, OpenOptions};
use std::io::Write as _;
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

    fn from_json(v: &Value) -> Result<Self, String> {
        let obj = v
            .as_object()
            .ok_or_else(|| "target entry must be a JSON object".to_string())?;
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .ok_or("target missing 'name'")?
            .to_string();
        let url = obj
            .get("url")
            .and_then(Value::as_str)
            .ok_or("target missing 'url'")?
            .to_string();
        Ok(Self {
            name,
            url,
            selector: obj
                .get("selector")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            section: obj
                .get("section")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            created_at_unix_ms: obj
                .get("created_at_unix_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            updated_at_unix_ms: obj
                .get("updated_at_unix_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            head_rev: obj.get("head_rev").and_then(Value::as_u64).unwrap_or(0),
            head_commit_hash: obj
                .get("head_commit_hash")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            head_content_hash: obj
                .get("head_content_hash")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            adaptive_fingerprint: obj
                .get("adaptive_fingerprint")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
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

    fn from_json(v: &Value) -> Result<Self, String> {
        let obj = v.as_object().ok_or("heading must be a JSON object")?;
        Ok(Self {
            level: obj.get("level").and_then(Value::as_u64).unwrap_or(1) as u8,
            id: obj
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            title: obj
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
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

    fn from_json(v: &Value) -> Result<Self, String> {
        let obj = v.as_object().ok_or("block must be a JSON object")?;
        Ok(Self {
            section_id: obj
                .get("section_id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            section_title: obj
                .get("section_title")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            text: obj
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            block_hash: obj
                .get("block_hash")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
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

    fn from_json(v: &Value) -> Result<Self, String> {
        let obj = v.as_object().ok_or("table must be a JSON object")?;
        let headers = obj
            .get("headers")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let rows = obj
            .get("rows")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_array)
                    .map(|r| {
                        r.iter()
                            .filter_map(Value::as_str)
                            .map(ToOwned::to_owned)
                            .collect()
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(Self {
            heading: obj
                .get("heading")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            caption: obj
                .get("caption")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            headers,
            rows,
            table_hash: obj
                .get("table_hash")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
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
    fn to_json(&self) -> Value {
        json!({
            "schema_version": 1,
            "title": self.title,
            "headings": self.headings.iter().map(SemanticHeading::to_json).collect::<Vec<_>>(),
            "blocks": self.blocks.iter().map(SemanticBlock::to_json).collect::<Vec<_>>(),
            "tables": self.tables.iter().map(SemanticTable::to_json).collect::<Vec<_>>(),
        })
    }

    fn canonical_json_string(&self) -> Result<String, String> {
        serde_json::to_string(&self.to_json())
            .map_err(|e| format!("serializing canonical snapshot content: {e}"))
    }

    fn content_hash(&self) -> Result<String, String> {
        let canonical = self.canonical_json_string()?;
        Ok(sha256_digest(canonical.as_bytes()))
    }

    fn from_json(v: &Value) -> Result<Self, String> {
        let obj = v.as_object().ok_or("snapshot object must be JSON object")?;
        let headings = obj
            .get("headings")
            .and_then(Value::as_array)
            .ok_or("snapshot object missing 'headings'")?
            .iter()
            .map(SemanticHeading::from_json)
            .collect::<Result<Vec<_>, _>>()?;
        let blocks = obj
            .get("blocks")
            .and_then(Value::as_array)
            .ok_or("snapshot object missing 'blocks'")?
            .iter()
            .map(SemanticBlock::from_json)
            .collect::<Result<Vec<_>, _>>()?;
        let tables = obj
            .get("tables")
            .and_then(Value::as_array)
            .ok_or("snapshot object missing 'tables'")?
            .iter()
            .map(SemanticTable::from_json)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            title: obj
                .get("title")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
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
        let payload = json!({
            "rev": self.rev,
            "target": self.target,
            "url": self.url,
            "final_url": self.final_url,
            "parent_hash": self.parent_hash,
            "content_hash": self.content_hash,
            "raw_html_hash": self.raw_html_hash,
            "fetched_at_unix_ms": self.fetched_at_unix_ms,
            "http_status": self.http_status,
            "fetch_tier": self.fetch_tier,
            "selector": self.selector,
            "section": self.section,
            "selector_status": self.selector_status,
            "healed": self.healed,
        });
        let bytes = serde_json::to_vec(&payload).unwrap_or_default();
        sha256_digest(&bytes)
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

    fn from_json(v: &Value) -> Result<Self, String> {
        let obj = v.as_object().ok_or("commit line must be a JSON object")?;
        let summary = obj.get("summary").and_then(Value::as_object);
        Ok(Self {
            rev: obj
                .get("rev")
                .and_then(Value::as_u64)
                .ok_or("commit missing 'rev'")?,
            target: obj
                .get("target")
                .and_then(Value::as_str)
                .ok_or("commit missing 'target'")?
                .to_string(),
            url: obj
                .get("url")
                .and_then(Value::as_str)
                .ok_or("commit missing 'url'")?
                .to_string(),
            final_url: obj
                .get("final_url")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            parent_hash: obj
                .get("parent_hash")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            content_hash: obj
                .get("content_hash")
                .and_then(Value::as_str)
                .ok_or("commit missing 'content_hash'")?
                .to_string(),
            raw_html_hash: obj
                .get("raw_html_hash")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            commit_hash: obj
                .get("commit_hash")
                .and_then(Value::as_str)
                .ok_or("commit missing 'commit_hash'")?
                .to_string(),
            fetched_at_unix_ms: obj
                .get("fetched_at_unix_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            fetched_at_iso: obj
                .get("fetched_at_iso")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            http_status: obj.get("http_status").and_then(Value::as_u64).unwrap_or(0) as u16,
            fetch_tier: obj
                .get("fetch_tier")
                .and_then(Value::as_str)
                .unwrap_or("http")
                .to_string(),
            selector: obj
                .get("selector")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            section: obj
                .get("section")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            selector_status: obj
                .get("selector_status")
                .and_then(Value::as_str)
                .unwrap_or("none")
                .to_string(),
            healed: obj.get("healed").and_then(Value::as_bool).unwrap_or(false),
            heal_score: obj.get("heal_score").and_then(Value::as_f64),
            heal_confidence: obj.get("heal_confidence").and_then(Value::as_f64),
            relocated_dom_path: obj
                .get("relocated_dom_path")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            headings_count: summary
                .and_then(|s| s.get("headings"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            blocks_count: summary
                .and_then(|s| s.get("blocks"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            tables_count: summary
                .and_then(|s| s.get("tables"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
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
        let val: Value =
            serde_json::from_str(&raw).map_err(|e| format!("parsing {}: {e}", path.display()))?;
        let arr = val
            .get("targets")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("{}: missing 'targets' array", path.display()))?;
        arr.iter().map(WatchTarget::from_json).collect()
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
        self.ensure_dirs()?;
        let path = self.object_path(content_hash)?;
        if path.exists() {
            return Ok(());
        }
        let canonical = content.canonical_json_string()?;
        let tmp = self.objects_dir().join(format!(
            ".obj.tmp.{}.{}",
            std::process::id(),
            short_hash(content_hash)
        ));
        fs::write(&tmp, canonical.as_bytes())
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
        SemanticSnapshotContent::from_json(&val)
    }

    fn append_commit(&self, commit: &SnapshotCommit) -> Result<(), String> {
        self.ensure_dirs()?;
        let path = self.log_path(&commit.target);
        let line = serde_json::to_string(&commit.to_json())
            .map_err(|e| format!("serializing commit line: {e}"))?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| format!("opening {}: {e}", path.display()))?;
        writeln!(file, "{line}")
            .map_err(|e| format!("appending commit to {}: {e}", path.display()))?;
        Ok(())
    }

    fn load_commits(&self, target_name: &str) -> Result<Vec<SnapshotCommit>, String> {
        let path = self.log_path(target_name);
        if !path.exists() {
            return Ok(Vec::new());
        }
        let raw =
            fs::read_to_string(&path).map_err(|e| format!("reading {}: {e}", path.display()))?;
        let mut commits = Vec::new();
        for (idx, line) in raw.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let val: Value = serde_json::from_str(trimmed)
                .map_err(|e| format!("{}:{}: invalid JSON commit: {e}", path.display(), idx + 1))?;
            commits.push(
                SnapshotCommit::from_json(&val)
                    .map_err(|e| format!("{}:{}: {e}", path.display(), idx + 1))?,
            );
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
    let lower = val.to_ascii_lowercase();
    for token in lower.split(|c: char| !c.is_ascii_alphanumeric()) {
        if NOISE_CLASS_OR_ID_TOKENS.contains(&token) {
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
        if key == "role"
            && matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "banner" | "complementary"
            )
        {
            return true;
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
    let lower = line.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return true;
    }
    if matches!(
        lower.as_str(),
        "advertisement" | "sponsored" | "sponsored content" | "ad"
    ) {
        return true;
    }
    for prefix in [
        "last updated:",
        "updated at:",
        "updated:",
        "generated at:",
        "rendered in ",
        "page generated ",
        "fetched at:",
        "server time:",
        "request id:",
        "build id:",
    ] {
        if lower.starts_with(prefix) {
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

fn word_jaccard(a: &str, b: &str) -> f64 {
    let set_a: HashSet<String> = a
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_lowercase())
        .collect();
    let set_b: HashSet<String> = b
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_lowercase())
        .collect();
    if set_a.is_empty() && set_b.is_empty() {
        return 1.0;
    }
    let inter = set_a.intersection(&set_b).count();
    let union = set_a.union(&set_b).count();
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

    let mut used_after = vec![false; unmatched_after.len()];
    let mut changed_blocks = Vec::new();
    let mut removed_blocks = Vec::new();

    for b in unmatched_before {
        let mut best_idx: Option<usize> = None;
        let mut best_sim = 0.0_f64;
        for (j, a) in unmatched_after.iter().enumerate() {
            if used_after[j] {
                continue;
            }
            let same_section = b.section_id == a.section_id;
            let sim = word_jaccard(&b.text, &a.text);
            let threshold = if same_section { 0.25 } else { 0.55 };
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
            if let Some(found) = commits.iter().find(|c| c.rev == rev) {
                return Ok(found);
            }
            return Err(format!("revision r{rev} not found"));
        }
    }

    // 3. Hash prefix (`sha256:...` or hex prefix matching commit_hash or content_hash)
    let hash_probe = s.strip_prefix("sha256:").unwrap_or(s).to_ascii_lowercase();
    if hash_probe.len() >= 6 && hash_probe.bytes().all(|b| b.is_ascii_hexdigit()) {
        if let Some(found) = commits.iter().rev().find(|c| {
            c.commit_hash
                .strip_prefix("sha256:")
                .unwrap_or(&c.commit_hash)
                .starts_with(&hash_probe)
                || c.content_hash
                    .strip_prefix("sha256:")
                    .unwrap_or(&c.content_hash)
                    .starts_with(&hash_probe)
        }) {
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
                        .and_then(|v| SemanticSnapshotContent::from_json(&v))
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
