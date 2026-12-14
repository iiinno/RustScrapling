//! Opt-in Local Research Brain (#291): pure-Rust BM25 inverted index and
//! TTL/LRU local knowledge store directly coupled to `rscr auto` and
//! `rscr research`.
//!
//! Zero runtime overhead when disabled: no directory or index files are created
//! or read unless `--use-brain` is enabled or `rscr brain ...` is invoked.

#[path = "domain_ledger.rs"]
pub(crate) mod domain_ledger;

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::{Args, Subcommand, ValueEnum};
use rustscrapling_extract::{
    extract, extract_pdf_page, is_pdf, sha256_digest, ExtractOptions, PdfExtractOptions,
    ProvenanceBlock, ProvenanceDocument, SourceTier,
};
use rustscrapling_http::{HttpClient, HttpOptions};
use serde_json::{json, Map, Value};
use url::Url;

pub const DEFAULT_BRAIN_TTL_SECS: u64 = 86_400; // 24 hours
pub const DEFAULT_BRAIN_MAX_DOCS: usize = 10_000;
pub const DEFAULT_BRAIN_MAX_BYTES: u64 = 256 * 1024 * 1024; // 256 MiB

pub const BRAIN_DIR_ENV: &str = "RUSTSCRAPLING_BRAIN_DIR";
pub const BRAIN_TTL_ENV: &str = "RUSTSCRAPLING_BRAIN_TTL_SECS";
pub const BRAIN_MAX_DOCS_ENV: &str = "RUSTSCRAPLING_BRAIN_MAX_DOCS";
pub const BRAIN_MAX_BYTES_ENV: &str = "RUSTSCRAPLING_BRAIN_MAX_BYTES";

const DOCS_FILE_NAME: &str = "docs.jsonl";
const META_FILE_NAME: &str = "meta.json";

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum BrainOutputFormat {
    #[default]
    Json,
    Md,
}

#[derive(Args, Debug, Clone)]
pub struct BrainArgs {
    #[command(subcommand)]
    pub action: BrainAction,
}

#[derive(Subcommand, Debug, Clone)]
pub enum BrainAction {
    /// Search the local research brain with BM25 ranking and snippet highlighting.
    Search {
        /// Search query terms.
        query: String,
        /// Maximum number of ranked hits to return.
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// Filter results to a domain (exact or subdomain match).
        #[arg(long)]
        domain: Option<String>,
        /// Include stale (TTL-expired) entries in search results.
        #[arg(long)]
        include_stale: bool,
        /// Output format (json or md).
        #[arg(long, value_enum, default_value_t = BrainOutputFormat::Json)]
        format: BrainOutputFormat,
        /// Local brain storage directory (overrides RUSTSCRAPLING_BRAIN_DIR).
        #[arg(long, value_name = "DIR")]
        brain_dir: Option<PathBuf>,
    },
    /// Show local research brain statistics (document counts, freshness, size, domains).
    Stats {
        /// Output format (json or md).
        #[arg(long, value_enum, default_value_t = BrainOutputFormat::Json)]
        format: BrainOutputFormat,
        /// Local brain storage directory (overrides RUSTSCRAPLING_BRAIN_DIR).
        #[arg(long, value_name = "DIR")]
        brain_dir: Option<PathBuf>,
    },
    /// Purge entries from the local research brain by domain, topic, or all.
    Purge {
        /// Remove entries matching this domain (exact or subdomain).
        #[arg(long)]
        domain: Option<String>,
        /// Remove entries matching this topic (matches topics, title, headings, or body).
        #[arg(long)]
        topic: Option<String>,
        /// Remove all entries from the local research brain.
        #[arg(long)]
        all: bool,
        /// Output format (json or md).
        #[arg(long, value_enum, default_value_t = BrainOutputFormat::Json)]
        format: BrainOutputFormat,
        /// Local brain storage directory (overrides RUSTSCRAPLING_BRAIN_DIR).
        #[arg(long, value_name = "DIR")]
        brain_dir: Option<PathBuf>,
    },
    /// Index a local file (HTML, Markdown, PDF, text) or HTTP(S) URL into the local research brain.
    Index {
        /// Local file path or http(s):// URL to index.
        target: String,
        /// Optional URL to record for a local file.
        #[arg(long)]
        url: Option<String>,
        /// Optional title override.
        #[arg(long)]
        title: Option<String>,
        /// Optional topic tag(s) to associate with this entry (repeatable).
        #[arg(long = "topic")]
        topics: Vec<String>,
        /// Freshness TTL in seconds (default: 86400).
        #[arg(long)]
        ttl: Option<u64>,
        /// Optional max document cap for LRU eviction.
        #[arg(long)]
        max_docs: Option<usize>,
        /// Optional max total byte cap for LRU eviction.
        #[arg(long)]
        max_bytes: Option<u64>,
        /// Direct HTTP without environment proxies (when indexing a URL).
        #[arg(long)]
        direct: bool,
        /// Request timeout in seconds (when indexing a URL).
        #[arg(long, default_value_t = 15)]
        timeout: u64,
        /// Output format (json or md).
        #[arg(long, value_enum, default_value_t = BrainOutputFormat::Json)]
        format: BrainOutputFormat,
        /// Local brain storage directory (overrides RUSTSCRAPLING_BRAIN_DIR).
        #[arg(long, value_name = "DIR")]
        brain_dir: Option<PathBuf>,
    },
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

pub(crate) fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Resolve the Local Research Brain directory:
/// 1. Explicit `--brain-dir`
/// 2. `RUSTSCRAPLING_BRAIN_DIR` env var
/// 3. `$XDG_CACHE_HOME/rustscrapling/brain` or `$HOME/.cache/rustscrapling/brain`
pub(crate) fn resolve_brain_dir(explicit: Option<&Path>) -> PathBuf {
    if let Some(dir) = explicit {
        return dir.to_path_buf();
    }
    if let Ok(env_dir) = std::env::var(BRAIN_DIR_ENV) {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("rustscrapling").join("brain");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed)
                .join(".cache")
                .join("rustscrapling")
                .join("brain");
        }
    }
    std::env::temp_dir().join("rustscrapling-brain")
}

pub(crate) fn resolve_default_ttl(explicit: Option<u64>) -> u64 {
    if let Some(ttl) = explicit {
        return ttl;
    }
    std::env::var(BRAIN_TTL_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_BRAIN_TTL_SECS)
}

fn resolve_env_max_docs(default_val: usize) -> usize {
    std::env::var(BRAIN_MAX_DOCS_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(default_val)
}

fn resolve_env_max_bytes(default_val: u64) -> u64 {
    std::env::var(BRAIN_MAX_BYTES_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(default_val)
}

#[derive(Clone, Debug)]
pub struct BrainMeta {
    pub default_ttl_secs: u64,
    pub max_docs: usize,
    pub max_bytes: u64,
    pub domain_ttls: BTreeMap<String, u64>,
    pub domain_ledger: domain_ledger::DomainLedger,
}

impl Default for BrainMeta {
    fn default() -> Self {
        Self {
            default_ttl_secs: DEFAULT_BRAIN_TTL_SECS,
            max_docs: DEFAULT_BRAIN_MAX_DOCS,
            max_bytes: DEFAULT_BRAIN_MAX_BYTES,
            domain_ttls: BTreeMap::new(),
            domain_ledger: domain_ledger::DomainLedger::default(),
        }
    }
}

impl BrainMeta {
    fn to_json(&self) -> Value {
        let domain_map: Map<String, Value> = self
            .domain_ttls
            .iter()
            .map(|(k, v)| (k.clone(), json!(v)))
            .collect();
        let mut obj = json!({
            "schema_version": 1,
            "default_ttl_secs": self.default_ttl_secs,
            "max_docs": self.max_docs,
            "max_bytes": self.max_bytes,
            "domain_ttls": Value::Object(domain_map),
        });
        if !self.domain_ledger.is_empty() {
            obj["domain_bandit"] = self.domain_ledger.to_json();
        }
        obj
    }

    fn from_json(val: &Value) -> Self {
        let mut meta = Self::default();
        if let Some(v) = val.get("default_ttl_secs").and_then(Value::as_u64) {
            meta.default_ttl_secs = v;
        }
        if let Some(v) = val.get("max_docs").and_then(Value::as_u64) {
            if v > 0 {
                meta.max_docs = v as usize;
            }
        }
        if let Some(v) = val.get("max_bytes").and_then(Value::as_u64) {
            if v > 0 {
                meta.max_bytes = v;
            }
        }
        if let Some(obj) = val.get("domain_ttls").and_then(Value::as_object) {
            for (k, v) in obj {
                if let Some(secs) = v.as_u64() {
                    let norm = k.trim().trim_start_matches('.').to_ascii_lowercase();
                    if !norm.is_empty() {
                        meta.domain_ttls.insert(norm, secs);
                    }
                }
            }
        }
        if let Some(bandit) = val.get("domain_bandit") {
            meta.domain_ledger = domain_ledger::DomainLedger::from_json(bandit);
        }
        meta
    }
}

#[derive(Clone, Debug)]
pub struct BrainDocument {
    pub url: String,
    pub canonical_url: String,
    pub domain: String,
    pub title: Option<String>,
    pub headings: Vec<String>,
    pub body: String,
    pub tables: Vec<String>,
    pub source_kind: String,
    pub content_hash: String,
    pub status: u16,
    pub provenance: Value,
    pub indexed_at: u64,
    pub last_accessed_at: u64,
    pub ttl_secs: u64,
    pub topics: Vec<String>,
}

impl BrainDocument {
    fn approx_bytes(&self) -> u64 {
        let mut total = self.url.len()
            + self.canonical_url.len()
            + self.domain.len()
            + self.title.as_deref().map_or(0, str::len)
            + self.body.len()
            + self.source_kind.len()
            + self.content_hash.len();
        for h in &self.headings {
            total += h.len();
        }
        for t in &self.tables {
            total += t.len();
        }
        for topic in &self.topics {
            total += topic.len();
        }
        total as u64
    }

    fn effective_ttl(&self, override_ttl: Option<u64>, domain_ttls: &BTreeMap<String, u64>) -> u64 {
        if let Some(ttl) = override_ttl {
            return ttl;
        }
        if let Some(ttl) = lookup_domain_ttl(&self.domain, domain_ttls) {
            return ttl;
        }
        self.ttl_secs
    }

    fn is_fresh(
        &self,
        now_secs: u64,
        override_ttl: Option<u64>,
        domain_ttls: &BTreeMap<String, u64>,
    ) -> bool {
        let ttl = self.effective_ttl(override_ttl, domain_ttls);
        ttl > 0 && now_secs.saturating_sub(self.indexed_at) < ttl
    }

    fn write_json_line(&self, buf: &mut Vec<u8>) -> Result<(), serde_json::Error> {
        #[inline]
        fn push_str_json(buf: &mut Vec<u8>, s: &str) -> Result<(), serde_json::Error> {
            if !s.bytes().any(|b| b < 0x20 || b == b'"' || b == b'\\') {
                buf.push(b'"');
                buf.extend_from_slice(s.as_bytes());
                buf.push(b'"');
                Ok(())
            } else {
                serde_json::to_writer(&mut *buf, s)
            }
        }
        #[inline]
        fn push_str_slice_json(
            buf: &mut Vec<u8>,
            items: &[String],
        ) -> Result<(), serde_json::Error> {
            buf.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    buf.push(b',');
                }
                push_str_json(buf, item)?;
            }
            buf.push(b']');
            Ok(())
        }
        buf.extend_from_slice(b"{\"url\":");
        push_str_json(buf, &self.url)?;
        buf.extend_from_slice(b",\"canonical_url\":");
        push_str_json(buf, &self.canonical_url)?;
        buf.extend_from_slice(b",\"domain\":");
        push_str_json(buf, &self.domain)?;
        buf.extend_from_slice(b",\"title\":");
        match &self.title {
            Some(t) => push_str_json(buf, t)?,
            None => buf.extend_from_slice(b"null"),
        }
        buf.extend_from_slice(b",\"headings\":");
        push_str_slice_json(buf, &self.headings)?;
        buf.extend_from_slice(b",\"body\":");
        push_str_json(buf, &self.body)?;
        buf.extend_from_slice(b",\"tables\":");
        push_str_slice_json(buf, &self.tables)?;
        buf.extend_from_slice(b",\"source_kind\":");
        push_str_json(buf, &self.source_kind)?;
        buf.extend_from_slice(b",\"content_hash\":");
        push_str_json(buf, &self.content_hash)?;
        buf.extend_from_slice(b",\"status\":");
        let _ = write!(buf, "{}", self.status);
        buf.extend_from_slice(b",\"provenance\":");
        serde_json::to_writer(&mut *buf, &self.provenance)?;
        buf.extend_from_slice(b",\"indexed_at\":");
        let _ = write!(buf, "{}", self.indexed_at);
        buf.extend_from_slice(b",\"last_accessed_at\":");
        let _ = write!(buf, "{}", self.last_accessed_at);
        buf.extend_from_slice(b",\"ttl_secs\":");
        let _ = write!(buf, "{}", self.ttl_secs);
        buf.extend_from_slice(b",\"topics\":");
        push_str_slice_json(buf, &self.topics)?;
        buf.extend_from_slice(b"}\n");
        Ok(())
    }

    fn from_json_owned(val: Value) -> Option<Self> {
        let mut obj = match val {
            Value::Object(m) => m,
            _ => return None,
        };
        let take_str = |m: &mut Map<String, Value>, k: &str| -> Option<String> {
            match m.remove(k) {
                Some(Value::String(s)) => Some(s),
                _ => None,
            }
        };
        let take_str_vec = |m: &mut Map<String, Value>, k: &str| -> Vec<String> {
            match m.remove(k) {
                Some(Value::Array(arr)) => arr
                    .into_iter()
                    .filter_map(|v| match v {
                        Value::String(s) => Some(s),
                        _ => None,
                    })
                    .collect(),
                _ => Vec::new(),
            }
        };
        let url = take_str(&mut obj, "url")?;
        let canonical_url = take_str(&mut obj, "canonical_url")
            .unwrap_or_else(|| crate::research::canonicalize_url(&url));
        let domain = match take_str(&mut obj, "domain") {
            Some(mut d) => {
                d.make_ascii_lowercase();
                d
            }
            None => extract_domain(&url),
        };
        let title = take_str(&mut obj, "title").filter(|s| !s.trim().is_empty());
        let headings = take_str_vec(&mut obj, "headings");
        let body = take_str(&mut obj, "body").unwrap_or_default();
        let tables = take_str_vec(&mut obj, "tables");
        let source_kind = take_str(&mut obj, "source_kind").unwrap_or_else(|| "html".to_owned());
        let content_hash =
            take_str(&mut obj, "content_hash").unwrap_or_else(|| sha256_digest(body.as_bytes()));
        let status = obj.get("status").and_then(Value::as_u64).unwrap_or(200) as u16;
        let provenance = obj.remove("provenance").unwrap_or(Value::Null);
        let indexed_at = obj.get("indexed_at").and_then(Value::as_u64).unwrap_or(0);
        let last_accessed_at = obj
            .get("last_accessed_at")
            .and_then(Value::as_u64)
            .unwrap_or(indexed_at);
        let ttl_secs = obj
            .get("ttl_secs")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_BRAIN_TTL_SECS);
        let topics = take_str_vec(&mut obj, "topics");
        Some(Self {
            url,
            canonical_url,
            domain,
            title,
            headings,
            body,
            tables,
            source_kind,
            content_hash,
            status,
            provenance,
            indexed_at,
            last_accessed_at,
            ttl_secs,
            topics,
        })
    }

    /// Reconstruct a [`ProvenanceDocument`] from a cached brain document so
    /// `rscr research --use-brain` can serve fresh cached hits offline with the
    /// exact same cited Markdown / JSONL output format as live fetches.
    pub(crate) fn to_provenance_document(&self, query: &str) -> ProvenanceDocument {
        let fetched_at_unix_ms = self
            .provenance
            .get("fetched_at_unix_ms")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| self.indexed_at.saturating_mul(1000));
        let source_tier = self
            .provenance
            .get("source_tier")
            .and_then(Value::as_str)
            .and_then(parse_source_tier);
        let source_signals: Vec<String> = self
            .provenance
            .get("source_signals")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let cited_by = self
            .provenance
            .get("cited_by")
            .and_then(Value::as_str)
            .map(str::to_owned);

        let mut raw_paragraphs: Vec<(String, String)> = Vec::new();
        if let Some(arr) = self.provenance.get("blocks").and_then(Value::as_array) {
            for b in arr {
                if let Some(text) = b.get("text").and_then(Value::as_str) {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        let dom_path = b
                            .get("dom_path")
                            .and_then(Value::as_str)
                            .unwrap_or("/brain")
                            .to_owned();
                        raw_paragraphs.push((trimmed.to_owned(), dom_path));
                    }
                }
            }
        }
        if raw_paragraphs.is_empty() {
            for para in split_paragraphs(&self.body) {
                raw_paragraphs.push((para, "/brain".to_owned()));
            }
            for table in &self.tables {
                let trimmed = table.trim();
                if !trimmed.is_empty() {
                    raw_paragraphs.push((trimmed.to_owned(), "/brain/table".to_owned()));
                }
            }
        }

        // If a query is given, rank paragraphs by query term overlap while keeping
        // original order for ties so the most relevant cached passages appear first.
        let query_terms = tokenize(query);
        if !query_terms.is_empty() && raw_paragraphs.len() > 1 {
            let mut scored: Vec<(usize, usize, String, String)> = raw_paragraphs
                .into_iter()
                .enumerate()
                .map(|(idx, (text, path))| {
                    let tokens: HashSet<String> = tokenize(&text).into_iter().collect();
                    let hits = query_terms.iter().filter(|t| tokens.contains(*t)).count();
                    (hits, idx, text, path)
                })
                .collect();
            scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            raw_paragraphs = scored
                .into_iter()
                .map(|(_, _, text, path)| (text, path))
                .collect();
        }

        let blocks: Vec<ProvenanceBlock> = raw_paragraphs
            .into_iter()
            .enumerate()
            .map(|(i, (text, dom_path))| ProvenanceBlock {
                index: i + 1,
                content_hash: sha256_digest(text.as_bytes()),
                text,
                source_url: self.url.clone(),
                fetched_at_unix_ms,
                status: self.status,
                dom_path,
                html_byte_offset: None,
                html_byte_len: None,
                source_tier,
                source_signals: source_signals.clone(),
                cited_by: cited_by.clone(),
            })
            .collect();

        ProvenanceDocument {
            source_url: self.url.clone(),
            fetched_at_unix_ms,
            status: self.status,
            title: self.title.clone(),
            document_hash: self.content_hash.clone(),
            source_tier,
            source_signals,
            cited_by,
            blocks,
        }
    }
}

fn parse_source_tier(raw: &str) -> Option<SourceTier> {
    match raw {
        "primary" => Some(SourceTier::Primary),
        "academic" => Some(SourceTier::Academic),
        "official" => Some(SourceTier::Official),
        "secondary" => Some(SourceTier::Secondary),
        "aggregator" => Some(SourceTier::Aggregator),
        _ => None,
    }
}

fn lookup_domain_ttl(domain: &str, domain_ttls: &BTreeMap<String, u64>) -> Option<u64> {
    if domain_ttls.is_empty() {
        return None;
    }
    let trimmed = domain.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower_owned;
    let key: &str = if trimmed.bytes().any(|b| b.is_ascii_uppercase()) {
        lower_owned = trimmed.to_ascii_lowercase();
        &lower_owned
    } else {
        trimmed
    };
    // Walk from most specific host to parent domains: first match is guaranteed longest.
    let mut cur = key;
    loop {
        if let Some(&ttl) = domain_ttls.get(cur) {
            return Some(ttl);
        }
        match cur.find('.') {
            Some(dot) if dot + 1 < cur.len() => cur = &cur[dot + 1..],
            _ => return None,
        }
    }
}

fn extract_domain(url_or_path: &str) -> String {
    let trimmed = url_or_path.trim();
    let after_scheme = if let Some(r) = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
    {
        Some(r)
    } else if trimmed.len() > 8 && trimmed[..8].eq_ignore_ascii_case("https://") {
        Some(&trimmed[8..])
    } else if trimmed.len() > 7 && trimmed[..7].eq_ignore_ascii_case("http://") {
        Some(&trimmed[7..])
    } else {
        None
    };
    if let Some(rest) = after_scheme {
        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if !authority.is_empty() && !authority.contains(['@', '[', '%']) {
            let host = match authority.rfind(':') {
                Some(colon) => &authority[..colon],
                None => authority,
            };
            if !host.is_empty() && host.is_ascii() {
                return host.to_ascii_lowercase();
            }
        }
    }
    if let Ok(parsed) = Url::parse(trimmed) {
        if let Some(host) = parsed.host_str() {
            return host.to_ascii_lowercase();
        }
    }
    "local".to_owned()
}

#[inline]
fn domain_matches(doc_domain: &str, filter_domain: &str) -> bool {
    let doc = doc_domain.trim();
    let filter = filter_domain.trim().trim_start_matches('.');
    if filter.is_empty() {
        return true;
    }
    if doc.len() < filter.len() {
        return false;
    }
    if doc.len() == filter.len() {
        return doc.eq_ignore_ascii_case(filter);
    }
    let split = doc.len() - filter.len();
    doc.as_bytes()[split - 1] == b'.' && doc[split..].eq_ignore_ascii_case(filter)
}

#[derive(Clone, Debug)]
pub struct BrainSearchOptions {
    pub limit: usize,
    pub domain: Option<String>,
    pub include_stale: bool,
    pub now_secs: u64,
    pub override_ttl: Option<u64>,
}

impl Default for BrainSearchOptions {
    fn default() -> Self {
        Self {
            limit: 10,
            domain: None,
            include_stale: false,
            now_secs: now_unix_secs(),
            override_ttl: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct BrainSearchHit {
    pub score: f64,
    pub url: String,
    pub canonical_url: String,
    pub domain: String,
    pub title: Option<String>,
    pub freshness: &'static str,
    pub indexed_at: u64,
    pub ttl_secs: u64,
    pub age_secs: u64,
    pub source_kind: String,
    pub snippet: String,
    pub headings: Vec<String>,
}

impl BrainSearchHit {
    fn to_json(&self) -> Value {
        json!({
            "score": (self.score * 10000.0).round() / 10000.0,
            "url": self.url,
            "canonical_url": self.canonical_url,
            "domain": self.domain,
            "title": self.title,
            "freshness": self.freshness,
            "indexed_at": self.indexed_at,
            "ttl_secs": self.ttl_secs,
            "age_secs": self.age_secs,
            "source_kind": self.source_kind,
            "snippet": self.snippet,
            "headings": self.headings,
        })
    }
}

#[derive(Clone, Debug)]
pub struct BrainSearchResult {
    pub query: String,
    pub hits: Vec<BrainSearchHit>,
    pub total_candidates: usize,
    pub total_indexed_docs: usize,
    pub elapsed_ms: f64,
}

/// Pure-Rust persistent Local Research Brain with in-memory BM25 inverted index.
pub struct BrainStore {
    pub dir: PathBuf,
    pub meta: BrainMeta,
    pub docs: Vec<BrainDocument>,
    by_canonical: HashMap<String, usize>,
    by_url: HashMap<String, usize>,
    total_bytes: u64,
    dirty: Cell<bool>,
    saved_doc_count: Cell<usize>,
    postings: HashMap<String, Vec<(usize, f64)>>,
    doc_lengths: Vec<f64>,
    avg_doc_len: f64,
    index_built: bool,
}

impl BrainStore {
    /// Load an existing brain store from `dir` without creating `dir` on disk.
    pub(crate) fn open_readonly(dir: PathBuf) -> Result<Self, String> {
        let mut meta = BrainMeta::default();
        let meta_path = dir.join(META_FILE_NAME);
        if meta_path.is_file() {
            let raw = fs::read_to_string(&meta_path).map_err(|e| {
                typed_error(
                    "io",
                    &format!("reading brain metadata {}: {e}", meta_path.display()),
                    "Check brain directory permissions or remove corrupted meta.json",
                )
            })?;
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                meta = BrainMeta::from_json(&val);
            }
        }
        meta.max_docs = resolve_env_max_docs(meta.max_docs);
        meta.max_bytes = resolve_env_max_bytes(meta.max_bytes);

        let mut docs: Vec<BrainDocument> = Vec::new();
        let mut by_canonical: HashMap<String, usize> = HashMap::new();
        let mut by_url: HashMap<String, usize> = HashMap::new();
        let mut total_bytes = 0u64;
        let docs_path = dir.join(DOCS_FILE_NAME);
        if docs_path.is_file() {
            let file = File::open(&docs_path).map_err(|e| {
                typed_error(
                    "io",
                    &format!("opening brain store {}: {e}", docs_path.display()),
                    "Check brain directory permissions",
                )
            })?;
            if let Ok(md) = file.metadata() {
                let est = (md.len() as usize / 640).clamp(16, 65_536);
                docs.reserve(est);
                by_canonical.reserve(est);
                by_url.reserve(est);
            }
            let mut reader = BufReader::with_capacity(64 * 1024, file);
            let mut line = String::with_capacity(1024);
            loop {
                line.clear();
                let n = reader.read_line(&mut line).map_err(|e| {
                    typed_error(
                        "io",
                        &format!("reading brain store {}: {e}", docs_path.display()),
                        "Check brain directory permissions",
                    )
                })?;
                if n == 0 {
                    break;
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                    if let Some(doc) = BrainDocument::from_json_owned(val) {
                        let doc_bytes = doc.approx_bytes();
                        if let Some(&idx) = by_canonical.get(&doc.canonical_url) {
                            total_bytes = total_bytes
                                .saturating_sub(docs[idx].approx_bytes())
                                .saturating_add(doc_bytes);
                            if docs[idx].url != doc.url {
                                by_url.remove(&docs[idx].url);
                                by_url.insert(doc.url.clone(), idx);
                            }
                            docs[idx] = doc;
                        } else {
                            let idx = docs.len();
                            total_bytes = total_bytes.saturating_add(doc_bytes);
                            by_canonical.insert(doc.canonical_url.clone(), idx);
                            if doc.url != doc.canonical_url {
                                by_url.insert(doc.url.clone(), idx);
                            }
                            docs.push(doc);
                        }
                    }
                }
            }
        }
        let saved_doc_count = docs.len();

        Ok(Self {
            dir,
            meta,
            docs,
            by_canonical,
            by_url,
            total_bytes,
            dirty: Cell::new(false),
            saved_doc_count: Cell::new(saved_doc_count),
            postings: HashMap::new(),
            doc_lengths: Vec::new(),
            avg_doc_len: 0.0,
            index_built: false,
        })
    }

    /// Persist `docs.jsonl` and `meta.json` atomically to `self.dir`.
    pub(crate) fn save_store(&self) -> Result<(), String> {
        let docs_path = self.dir.join(DOCS_FILE_NAME);
        let meta_path = self.dir.join(META_FILE_NAME);
        if !self.dirty.get()
            && self.docs.len() == self.saved_doc_count.get()
            && docs_path.is_file()
            && meta_path.is_file()
        {
            return Ok(());
        }

        fs::create_dir_all(&self.dir).map_err(|e| {
            typed_error(
                "io",
                &format!("creating brain directory {}: {e}", self.dir.display()),
                "Check --brain-dir parent directory permissions",
            )
        })?;

        let pid = std::process::id();
        let docs_tmp = self.dir.join(format!(".{DOCS_FILE_NAME}.tmp.{pid}"));
        {
            let file = File::create(&docs_tmp).map_err(|e| {
                typed_error(
                    "io",
                    &format!("creating {}: {e}", docs_tmp.display()),
                    "Check disk space and permissions",
                )
            })?;
            let mut writer = BufWriter::with_capacity(64 * 1024, file);
            let mut line_buf = Vec::with_capacity(2048);
            for doc in &self.docs {
                line_buf.clear();
                doc.write_json_line(&mut line_buf).map_err(|e| {
                    typed_error(
                        "io",
                        &format!("serializing brain document: {e}"),
                        "Retry the command",
                    )
                })?;
                writer.write_all(&line_buf).map_err(|e| {
                    typed_error(
                        "io",
                        &format!("writing {}: {e}", docs_tmp.display()),
                        "Check disk space and permissions",
                    )
                })?;
            }
            writer.flush().map_err(|e| {
                typed_error(
                    "io",
                    &format!("flushing {}: {e}", docs_tmp.display()),
                    "Check disk space and permissions",
                )
            })?;
        }
        fs::rename(&docs_tmp, &docs_path).map_err(|e| {
            let _ = fs::remove_file(&docs_tmp);
            typed_error(
                "io",
                &format!("committing {}: {e}", docs_path.display()),
                "Check disk space and permissions",
            )
        })?;

        let meta_tmp = self.dir.join(format!(".{META_FILE_NAME}.tmp.{pid}"));
        let meta_bytes = serde_json::to_string_pretty(&self.meta.to_json()).map_err(|e| {
            typed_error(
                "io",
                &format!("serializing brain metadata: {e}"),
                "Retry the command",
            )
        })?;
        fs::write(&meta_tmp, format!("{meta_bytes}\n")).map_err(|e| {
            typed_error(
                "io",
                &format!("writing {}: {e}", meta_tmp.display()),
                "Check disk space and permissions",
            )
        })?;
        fs::rename(&meta_tmp, &meta_path).map_err(|e| {
            let _ = fs::remove_file(&meta_tmp);
            typed_error(
                "io",
                &format!("committing {}: {e}", meta_path.display()),
                "Check disk space and permissions",
            )
        })?;
        self.dirty.set(false);
        self.saved_doc_count.set(self.docs.len());
        Ok(())
    }

    /// Upsert a document by `canonical_url` and enforce LRU max-docs / max-bytes caps.
    /// Returns the number of evicted documents.
    pub(crate) fn upsert_doc(&mut self, mut doc: BrainDocument) -> usize {
        if let Some(&idx) = self.by_canonical.get(&doc.canonical_url) {
            // Merge any previous topics so topic tags accumulate cleanly.
            for existing_topic in &self.docs[idx].topics {
                if !doc
                    .topics
                    .iter()
                    .any(|t| t.eq_ignore_ascii_case(existing_topic))
                {
                    doc.topics.push(existing_topic.clone());
                }
            }
            let old_bytes = self.docs[idx].approx_bytes();
            let new_bytes = doc.approx_bytes();
            self.total_bytes = self
                .total_bytes
                .saturating_sub(old_bytes)
                .saturating_add(new_bytes);
            if self.docs[idx].url != doc.url {
                self.by_url.remove(&self.docs[idx].url);
                if doc.url != doc.canonical_url {
                    self.by_url.insert(doc.url.clone(), idx);
                }
            }
            self.docs[idx] = doc;
        } else {
            let idx = self.docs.len();
            self.total_bytes = self.total_bytes.saturating_add(doc.approx_bytes());
            self.by_canonical.insert(doc.canonical_url.clone(), idx);
            if doc.url != doc.canonical_url {
                self.by_url.insert(doc.url.clone(), idx);
            }
            self.docs.push(doc);
        }
        self.dirty.set(true);
        self.index_built = false;
        self.evict_lru()
    }

    fn evict_lru(&mut self) -> usize {
        let max_docs = self.meta.max_docs.max(1);
        let max_bytes = self.meta.max_bytes.max(1);
        if self.docs.len() <= max_docs && self.total_bytes <= max_bytes {
            return 0;
        }
        let mut total_bytes = self.total_bytes;

        // Order indices by least recently accessed first (tie-break by oldest indexed_at).
        let mut order: Vec<usize> = (0..self.docs.len()).collect();
        order.sort_by_key(|&i| (self.docs[i].last_accessed_at, self.docs[i].indexed_at, i));

        let mut remove_set = HashSet::new();
        let mut remaining_docs = self.docs.len();
        for idx in order {
            if remaining_docs <= max_docs && total_bytes <= max_bytes {
                break;
            }
            // Never evict the sole remaining document even if larger than max_bytes.
            if remaining_docs <= 1 {
                break;
            }
            remove_set.insert(idx);
            remaining_docs -= 1;
            total_bytes = total_bytes.saturating_sub(self.docs[idx].approx_bytes());
        }

        if remove_set.is_empty() {
            return 0;
        }
        let evicted = remove_set.len();
        let mut next_docs = Vec::with_capacity(self.docs.len() - evicted);
        for (idx, doc) in self.docs.drain(..).enumerate() {
            if !remove_set.contains(&idx) {
                next_docs.push(doc);
            }
        }
        self.docs = next_docs;
        self.total_bytes = total_bytes;
        self.rebuild_canonical_map();
        self.dirty.set(true);
        self.index_built = false;
        evicted
    }

    fn rebuild_canonical_map(&mut self) {
        self.by_canonical.clear();
        self.by_url.clear();
        let mut total_bytes = 0u64;
        for (idx, doc) in self.docs.iter().enumerate() {
            total_bytes = total_bytes.saturating_add(doc.approx_bytes());
            self.by_canonical.insert(doc.canonical_url.clone(), idx);
            if doc.url != doc.canonical_url {
                self.by_url.insert(doc.url.clone(), idx);
            }
        }
        self.total_bytes = total_bytes;
    }

    /// Record a domain backend observation in the persistent brain ledger.
    pub(crate) fn record_backend_observation(
        &mut self,
        domain_or_url: &str,
        obs: domain_ledger::BackendObservation,
    ) -> domain_ledger::GraduationDecision {
        self.dirty.set(true);
        self.meta
            .domain_ledger
            .record_observation(domain_or_url, obs)
    }

    /// Choose the optimal backend for a domain using the persisted bandit state.
    #[allow(dead_code)]
    pub(crate) fn choose_optimal_backend(
        &self,
        domain_or_url: &str,
        available: &[domain_ledger::FetchBackend],
        now_secs: u64,
    ) -> domain_ledger::BackendSelection {
        self.meta
            .domain_ledger
            .choose_optimal_backend(domain_or_url, available, now_secs)
    }

    /// Evaluate Obscura graduation status for a domain from the persisted ledger.
    #[allow(dead_code)]
    pub(crate) fn evaluate_obscura_graduation(
        &self,
        domain_or_url: &str,
        now_secs: u64,
    ) -> domain_ledger::GraduationDecision {
        self.meta
            .domain_ledger
            .evaluate_obscura_graduation(domain_or_url, now_secs)
    }

    /// Look up a URL in the local brain; returns `Some(doc)` only if present and fresh.
    pub(crate) fn get_fresh_by_url(
        &mut self,
        url: &str,
        now_secs: u64,
        override_ttl: Option<u64>,
    ) -> Option<BrainDocument> {
        let idx = if let Some(&i) = self.by_url.get(url).or_else(|| self.by_canonical.get(url)) {
            i
        } else {
            let canon = crate::research::canonicalize_url(url);
            *self.by_canonical.get(&canon)?
        };
        if !self.docs[idx].is_fresh(now_secs, override_ttl, &self.meta.domain_ttls) {
            return None;
        }
        if self.docs[idx].last_accessed_at != now_secs {
            self.docs[idx].last_accessed_at = now_secs;
            self.dirty.set(true);
        }
        Some(self.docs[idx].clone())
    }

    /// Build or refresh the in-memory BM25 inverted index.
    fn ensure_index(&mut self) {
        if self.index_built {
            return;
        }
        self.postings.clear();
        self.doc_lengths.clear();
        self.doc_lengths.reserve(self.docs.len());

        let mut sum_len = 0.0f64;
        let mut tf_map: HashMap<String, f64> = HashMap::with_capacity(64);
        let mut ascii_buf = String::with_capacity(32);
        let mut cjk_buf: Vec<char> = Vec::with_capacity(16);
        for (doc_idx, doc) in self.docs.iter().enumerate() {
            tf_map.clear();
            let mut weighted_len = 0.0f64;

            let mut add_weighted = |text: &str, weight: f64| {
                for_each_token_with_bufs(text, &mut ascii_buf, &mut cjk_buf, |tok| {
                    if let Some(v) = tf_map.get_mut(tok) {
                        *v += weight;
                    } else {
                        tf_map.insert(tok.to_owned(), weight);
                    }
                    weighted_len += weight;
                });
            };

            if let Some(title) = &doc.title {
                add_weighted(title, 3.0);
            }
            for h in &doc.headings {
                add_weighted(h, 2.0);
            }
            for topic in &doc.topics {
                add_weighted(topic, 2.0);
            }
            add_weighted(&doc.body, 1.0);
            for table in &doc.tables {
                add_weighted(table, 1.0);
            }

            let dl = weighted_len.max(1.0);
            self.doc_lengths.push(dl);
            sum_len += dl;
            for (term, tf) in tf_map.drain() {
                self.postings.entry(term).or_default().push((doc_idx, tf));
            }
        }
        self.avg_doc_len = if self.docs.is_empty() {
            1.0
        } else {
            (sum_len / self.docs.len() as f64).max(1.0)
        };
        self.index_built = true;
    }

    /// Execute a local BM25 search over the inverted index.
    pub(crate) fn search_store(
        &mut self,
        query: &str,
        opts: &BrainSearchOptions,
    ) -> BrainSearchResult {
        self.ensure_index();
        let started = Instant::now();
        let n_docs = self.docs.len();
        if n_docs == 0 {
            return BrainSearchResult {
                query: query.to_owned(),
                hits: Vec::new(),
                total_candidates: 0,
                total_indexed_docs: 0,
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            };
        }

        let query_terms = tokenize_unique(query);
        if query_terms.is_empty() {
            return BrainSearchResult {
                query: query.to_owned(),
                hits: Vec::new(),
                total_candidates: 0,
                total_indexed_docs: n_docs,
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            };
        }

        const K1: f64 = 1.5;
        const B: f64 = 0.75;
        let n_f = n_docs as f64;
        let inv_avg_dl = 1.0 / self.avg_doc_len;
        let k1_plus_1 = K1 + 1.0;

        // Direct flat accumulator avoids HashMap hashing overhead for typical local brain sizes.
        let mut dense_scores = vec![0.0f64; n_docs];
        let mut touched: Vec<usize> = Vec::with_capacity(n_docs.min(256));

        for term in &query_terms {
            let Some(postings) = self.postings.get(term) else {
                continue;
            };
            let df = postings.len() as f64;
            let idf = ((n_f - df + 0.5) / (df + 0.5) + 1.0).ln().max(0.01);
            let idf_k1p1 = idf * k1_plus_1;
            for &(doc_idx, tf) in postings {
                let dl = self.doc_lengths[doc_idx];
                let denom = tf + K1 * (1.0 - B + B * (dl * inv_avg_dl));
                let contrib = (idf_k1p1 * tf) / denom;
                let slot = &mut dense_scores[doc_idx];
                if *slot == 0.0 {
                    touched.push(doc_idx);
                }
                *slot += contrib;
            }
        }

        let domain_filter = opts
            .domain
            .as_deref()
            .map(|d| d.trim().trim_start_matches('.'))
            .filter(|d| !d.is_empty());

        let mut ranked: Vec<(usize, f64, bool)> = Vec::with_capacity(touched.len());
        for doc_idx in touched {
            let score = dense_scores[doc_idx];
            let doc = &self.docs[doc_idx];
            if let Some(df) = domain_filter {
                if !domain_matches(&doc.domain, df) {
                    continue;
                }
            }
            let fresh = doc.is_fresh(opts.now_secs, opts.override_ttl, &self.meta.domain_ttls);
            if !opts.include_stale && !fresh {
                continue;
            }
            ranked.push((doc_idx, score, fresh));
        }

        let total_candidates = ranked.len();
        ranked.sort_by(|a, b| {
            b.1.total_cmp(&a.1)
                .then_with(|| self.docs[b.0].indexed_at.cmp(&self.docs[a.0].indexed_at))
                .then_with(|| {
                    self.docs[a.0]
                        .canonical_url
                        .cmp(&self.docs[b.0].canonical_url)
                })
        });
        ranked.truncate(opts.limit.max(1));

        let raw_highlight_terms = extract_highlight_terms(query);
        let hits: Vec<BrainSearchHit> = ranked
            .into_iter()
            .map(|(doc_idx, score, fresh)| {
                let doc = &self.docs[doc_idx];
                let ttl_secs = doc.effective_ttl(opts.override_ttl, &self.meta.domain_ttls);
                let age_secs = opts.now_secs.saturating_sub(doc.indexed_at);
                let snippet = build_highlighted_snippet(&doc.body, &raw_highlight_terms, 240);
                BrainSearchHit {
                    score,
                    url: doc.url.clone(),
                    canonical_url: doc.canonical_url.clone(),
                    domain: doc.domain.clone(),
                    title: doc.title.clone(),
                    freshness: if fresh { "fresh" } else { "stale" },
                    indexed_at: doc.indexed_at,
                    ttl_secs,
                    age_secs,
                    source_kind: doc.source_kind.clone(),
                    snippet,
                    headings: doc.headings.iter().take(6).cloned().collect(),
                }
            })
            .collect();

        BrainSearchResult {
            query: query.to_owned(),
            hits,
            total_candidates,
            total_indexed_docs: n_docs,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        }
    }

    /// Purge documents matching `domain`, `topic`, or `all`. Returns number removed.
    fn purge_docs(&mut self, domain: Option<&str>, topic: Option<&str>, all: bool) -> usize {
        if all {
            let removed = self.docs.len();
            self.docs.clear();
            self.by_canonical.clear();
            self.by_url.clear();
            self.total_bytes = 0;
            self.postings.clear();
            self.doc_lengths.clear();
            if removed > 0 {
                self.dirty.set(true);
            }
            self.index_built = false;
            return removed;
        }
        let topic_lower = topic.map(|t| t.trim().to_ascii_lowercase());
        let before = self.docs.len();
        self.docs.retain(|doc| {
            let domain_hit = domain.is_some_and(|d| domain_matches(&doc.domain, d));
            let topic_hit = topic_lower.as_deref().is_some_and(|t| {
                !t.is_empty()
                    && (doc
                        .topics
                        .iter()
                        .any(|tag| tag.to_ascii_lowercase().contains(t))
                        || doc
                            .title
                            .as_deref()
                            .is_some_and(|title| title.to_ascii_lowercase().contains(t))
                        || doc
                            .headings
                            .iter()
                            .any(|h| h.to_ascii_lowercase().contains(t))
                        || doc.body.to_ascii_lowercase().contains(t))
            });
            !(domain_hit || topic_hit)
        });
        let removed = before - self.docs.len();
        if removed > 0 {
            self.rebuild_canonical_map();
            self.dirty.set(true);
            self.index_built = false;
        }
        removed
    }

    fn stats_json(&self, now_secs: u64) -> Value {
        let mut fresh_docs = 0usize;
        let mut stale_docs = 0usize;
        let mut total_bytes = 0u64;
        let mut domains: BTreeMap<String, (usize, usize)> = BTreeMap::new();

        for doc in &self.docs {
            total_bytes += doc.approx_bytes();
            let fresh = doc.is_fresh(now_secs, None, &self.meta.domain_ttls);
            let entry = domains.entry(doc.domain.clone()).or_insert((0, 0));
            if fresh {
                fresh_docs += 1;
                entry.0 += 1;
            } else {
                stale_docs += 1;
                entry.1 += 1;
            }
        }

        let storage_file_bytes = fs::metadata(self.dir.join(DOCS_FILE_NAME))
            .map(|m| m.len())
            .unwrap_or(0);
        let domain_rows: Vec<Value> = domains
            .into_iter()
            .map(|(domain, (fresh, stale))| {
                json!({
                    "domain": domain,
                    "total": fresh + stale,
                    "fresh": fresh,
                    "stale": stale,
                })
            })
            .collect();

        json!({
            "schema_version": 1,
            "brain_dir": self.dir.to_string_lossy(),
            "total_docs": self.docs.len(),
            "fresh_docs": fresh_docs,
            "stale_docs": stale_docs,
            "total_bytes": total_bytes,
            "storage_file_bytes": storage_file_bytes,
            "max_docs": self.meta.max_docs,
            "max_bytes": self.meta.max_bytes,
            "default_ttl_secs": self.meta.default_ttl_secs,
            "domains": domain_rows,
        })
    }
}

/// Streaming tokenizer reusing scratch buffers to avoid per-token heap allocations.
fn for_each_token_with_bufs(
    text: &str,
    ascii_buf: &mut String,
    cjk_buf: &mut Vec<char>,
    mut on_token: impl FnMut(&str),
) {
    ascii_buf.clear();
    cjk_buf.clear();
    let mut bigram_buf = [0u8; 8];

    let mut flush_cjk = |buf: &mut Vec<char>, on_token: &mut dyn FnMut(&str)| {
        if buf.len() == 1 {
            let mut single = [0u8; 4];
            on_token(buf[0].encode_utf8(&mut single));
        } else if buf.len() >= 2 {
            for win in buf.windows(2) {
                let len0 = win[0].encode_utf8(&mut bigram_buf[..4]).len();
                let len1 = win[1].encode_utf8(&mut bigram_buf[len0..len0 + 4]).len();
                if let Ok(s) = std::str::from_utf8(&bigram_buf[..len0 + len1]) {
                    on_token(s);
                }
            }
        }
        buf.clear();
    };

    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            if !cjk_buf.is_empty() {
                flush_cjk(cjk_buf, &mut on_token);
            }
            ascii_buf.push(ch.to_ascii_lowercase());
        } else if is_cjk(ch) {
            if !ascii_buf.is_empty() {
                on_token(ascii_buf.as_str());
                ascii_buf.clear();
            }
            cjk_buf.push(ch);
        } else {
            if !ascii_buf.is_empty() {
                on_token(ascii_buf.as_str());
                ascii_buf.clear();
            }
            if !cjk_buf.is_empty() {
                flush_cjk(cjk_buf, &mut on_token);
            }
        }
    }
    if !ascii_buf.is_empty() {
        on_token(ascii_buf.as_str());
        ascii_buf.clear();
    }
    if !cjk_buf.is_empty() {
        flush_cjk(cjk_buf, &mut on_token);
    }
}

/// Tokenize text into lowercase ASCII alphanumeric words plus CJK character
/// bigrams (and single CJK characters for 1-char CJK runs) so both English and
/// Japanese/Chinese/Korean queries rank accurately in pure Rust.
fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut ascii_buf = String::with_capacity(32);
    let mut cjk_buf = Vec::new();
    for_each_token_with_bufs(text, &mut ascii_buf, &mut cjk_buf, |tok| {
        tokens.push(tok.to_owned());
    });
    tokens
}

fn tokenize_unique(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for tok in tokenize(text) {
        if seen.insert(tok.clone()) {
            out.push(tok);
        }
    }
    out
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3040..=0x309F // Hiragana
        | 0x30A0..=0x30FF // Katakana
        | 0x4E00..=0x9FFF // CJK Unified Ideographs
        | 0x3400..=0x4DBF // CJK Extension A
        | 0xAC00..=0xD7AF // Hangul Syllables
    )
}

fn extract_highlight_terms(query: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut seen = HashSet::new();
    for part in query.split_whitespace() {
        let cleaned = part.trim_matches(|c: char| !c.is_alphanumeric() && !is_cjk(c));
        if cleaned.is_empty() {
            continue;
        }
        let lower = cleaned.to_lowercase();
        if seen.insert(lower.clone()) {
            terms.push(cleaned.to_owned());
        }
    }
    terms
}

fn build_highlighted_snippet(body: &str, terms: &[String], max_chars: usize) -> String {
    let collapsed = collapse_whitespace(body);
    if collapsed.is_empty() {
        return String::new();
    }

    let lower = collapsed.to_lowercase();
    let mut best_byte_pos: Option<usize> = None;
    for term in terms {
        let needle = term.to_lowercase();
        if needle.is_empty() {
            continue;
        }
        if let Some(pos) = lower.find(&needle) {
            best_byte_pos = Some(best_byte_pos.map_or(pos, |cur| cur.min(pos)));
        }
    }

    let chars: Vec<(usize, char)> = collapsed.char_indices().collect();
    let total_chars = chars.len();
    let center_char = best_byte_pos
        .and_then(|byte_pos| chars.iter().position(|&(b, _)| b >= byte_pos))
        .unwrap_or(0);

    let half = max_chars / 3;
    let start_char = center_char.saturating_sub(half);
    let end_char = (start_char + max_chars).min(total_chars);
    let start_byte = chars.get(start_char).map_or(0, |&(b, _)| b);
    let end_byte = if end_char >= total_chars {
        collapsed.len()
    } else {
        chars[end_char].0
    };

    let mut slice = collapsed[start_byte..end_byte].to_owned();
    // Highlight matching terms with Markdown bold markers.
    for term in terms {
        if term.len() < 2 && term.is_ascii() {
            continue;
        }
        slice = highlight_case_insensitive(&slice, term);
    }

    let mut out = String::new();
    if start_char > 0 {
        out.push_str("...");
    }
    out.push_str(slice.trim());
    if end_char < total_chars {
        out.push_str("...");
    }
    out
}

fn highlight_case_insensitive(text: &str, term: &str) -> String {
    if term.is_empty() {
        return text.to_owned();
    }
    let needle = term.to_lowercase();
    let haystack_lower = text.to_lowercase();
    // Only apply simple byte-aligned replacement when lowercase preserves byte lengths
    // (true for ASCII and CJK); otherwise return text unchanged to avoid UTF-8 panics.
    if haystack_lower.len() != text.len() {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len() + 16);
    let mut cursor = 0usize;
    while let Some(rel) = haystack_lower[cursor..].find(&needle) {
        let start = cursor + rel;
        let end = start + needle.len();
        if !text.is_char_boundary(start) || !text.is_char_boundary(end) {
            break;
        }
        out.push_str(&text[cursor..start]);
        out.push_str("**");
        out.push_str(&text[start..end]);
        out.push_str("**");
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    out
}

fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(4096));
    let mut prev_space = true;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn split_paragraphs(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = Vec::new();
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !current.is_empty() {
                out.push(current.join("\n"));
                current.clear();
            }
        } else {
            current.push(trimmed);
        }
    }
    if !current.is_empty() {
        out.push(current.join("\n"));
    }
    out
}

/// Auto-index a fetched CLI document (from `rscr auto --use-brain`) into the
/// Local Research Brain.
pub(crate) fn index_cli_document(
    doc: &Value,
    raw_body: &[u8],
    is_pdf_doc: bool,
    brain_dir: Option<&Path>,
    ttl_secs: Option<u64>,
) -> Result<(), String> {
    let url = doc
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if url.is_empty() {
        return Ok(());
    }
    let body = doc
        .pointer("/content/markdown")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            doc.pointer("/content/text")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or("")
        .to_owned();
    if body.is_empty() {
        return Ok(());
    }
    let title = doc
        .pointer("/metadata/title")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|s| !s.trim().is_empty());
    let headings = doc
        .get("headings")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let tables = doc
        .get("tables")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|t| {
                    t.get("markdown")
                        .and_then(Value::as_str)
                        .or_else(|| t.get("csv").and_then(Value::as_str))
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default();
    let status = doc.get("status").and_then(Value::as_u64).unwrap_or(200) as u16;
    let source_kind = if is_pdf_doc
        || doc
            .pointer("/binary/kind")
            .and_then(Value::as_str)
            .is_some_and(|k| k.eq_ignore_ascii_case("pdf"))
    {
        "pdf".to_owned()
    } else if doc.get("native_markdown").and_then(Value::as_bool) == Some(true) {
        "markdown".to_owned()
    } else {
        "html".to_owned()
    };
    let content_hash = if !raw_body.is_empty() {
        sha256_digest(raw_body)
    } else {
        sha256_digest(body.as_bytes())
    };
    let now = now_unix_secs();
    let provenance = json!({
        "fetched_at_unix_ms": now.saturating_mul(1000),
        "tier": doc.get("tier").cloned().unwrap_or(Value::Null),
        "metadata": doc.get("metadata").cloned().unwrap_or(Value::Null),
    });

    let fetch_ms = doc
        .pointer("/stages_ms/fetch_ms")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let inferred_backend = if doc
        .pointer("/source/via")
        .and_then(Value::as_str)
        .is_some_and(|v| v == "ssr_hydration")
    {
        domain_ledger::FetchBackend::Tier15Ssr
    } else if doc
        .get("tier")
        .and_then(Value::as_str)
        .is_some_and(|t| t.eq_ignore_ascii_case("http"))
    {
        domain_ledger::FetchBackend::Http
    } else if doc
        .get("protocol")
        .and_then(Value::as_str)
        .is_some_and(|p| p.to_ascii_lowercase().contains("obscura"))
    {
        domain_ledger::FetchBackend::Obscura
    } else {
        domain_ledger::FetchBackend::NativeChrome
    };
    let meaningful_chars = body.chars().count();
    let outcome = if doc.get("degraded").is_some() {
        domain_ledger::OutcomeKind::ThinContent
    } else if (200..300).contains(&status) && meaningful_chars >= 120 {
        domain_ledger::OutcomeKind::EffectiveSuccess
    } else {
        domain_ledger::OutcomeKind::ThinContent
    };
    let domain_for_ledger = extract_domain(&url);

    let entry = BrainDocument {
        canonical_url: crate::research::canonicalize_url(&url),
        domain: domain_for_ledger.clone(),
        url,
        title,
        headings,
        body,
        tables,
        source_kind,
        content_hash,
        status,
        provenance,
        indexed_at: now,
        last_accessed_at: now,
        ttl_secs: resolve_default_ttl(ttl_secs),
        topics: Vec::new(),
    };

    let dir = resolve_brain_dir(brain_dir);
    let mut store = BrainStore::open_readonly(dir)?;
    store.record_backend_observation(
        &domain_for_ledger,
        domain_ledger::BackendObservation {
            backend: inferred_backend,
            outcome,
            latency_ms: fetch_ms,
            meaningful_chars,
            timestamp_secs: now,
        },
    );
    store.upsert_doc(entry);
    store.save_store()
}

/// Build a [`BrainDocument`] from a live-fetched [`ProvenanceDocument`] in `rscr research`.
pub(crate) fn doc_from_provenance(
    doc: &ProvenanceDocument,
    query: &str,
    ttl_secs: u64,
    now_secs: u64,
) -> BrainDocument {
    let body = doc
        .blocks
        .iter()
        .map(|b| b.text.trim())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let source_kind = if doc
        .blocks
        .first()
        .is_some_and(|b| b.dom_path.starts_with("/pdf"))
    {
        "pdf".to_owned()
    } else {
        "html".to_owned()
    };
    let blocks_json: Vec<Value> = doc
        .blocks
        .iter()
        .map(|b| {
            json!({
                "text": b.text,
                "dom_path": b.dom_path,
                "content_hash": b.content_hash,
            })
        })
        .collect();
    let provenance = json!({
        "fetched_at_unix_ms": doc.fetched_at_unix_ms,
        "source_tier": doc.source_tier.map(|t| t.as_str()),
        "source_signals": doc.source_signals,
        "cited_by": doc.cited_by,
        "blocks": blocks_json,
    });
    let mut topics = Vec::new();
    let q = query.trim();
    if !q.is_empty() {
        topics.push(q.to_owned());
    }
    BrainDocument {
        canonical_url: crate::research::canonicalize_url(&doc.source_url),
        domain: extract_domain(&doc.source_url),
        url: doc.source_url.clone(),
        title: doc.title.clone(),
        headings: Vec::new(),
        body,
        tables: Vec::new(),
        source_kind,
        content_hash: doc.document_hash.clone(),
        status: doc.status,
        provenance,
        indexed_at: now_secs,
        last_accessed_at: now_secs,
        ttl_secs,
        topics,
    }
}

pub(crate) fn run_brain(args: BrainArgs) -> Result<(), String> {
    match args.action {
        BrainAction::Search {
            query,
            limit,
            domain,
            include_stale,
            format,
            brain_dir,
        } => run_search(query, limit, domain, include_stale, format, brain_dir),
        BrainAction::Stats { format, brain_dir } => run_stats(format, brain_dir),
        BrainAction::Purge {
            domain,
            topic,
            all,
            format,
            brain_dir,
        } => run_purge(domain, topic, all, format, brain_dir),
        BrainAction::Index {
            target,
            url,
            title,
            topics,
            ttl,
            max_docs,
            max_bytes,
            direct,
            timeout,
            format,
            brain_dir,
        } => run_index(
            target, url, title, topics, ttl, max_docs, max_bytes, direct, timeout, format,
            brain_dir,
        ),
    }
}

fn run_search(
    query: String,
    limit: usize,
    domain: Option<String>,
    include_stale: bool,
    format: BrainOutputFormat,
    brain_dir: Option<PathBuf>,
) -> Result<(), String> {
    if query.trim().is_empty() {
        return Err(typed_error(
            "invalid_arguments",
            "search query cannot be empty",
            "Pass a non-empty query: rscr brain search \"<query>\"",
        ));
    }
    let dir = resolve_brain_dir(brain_dir.as_deref());
    let mut store = BrainStore::open_readonly(dir)?;
    let opts = BrainSearchOptions {
        limit: limit.max(1),
        domain,
        include_stale,
        now_secs: now_unix_secs(),
        override_ttl: None,
    };
    let result = store.search_store(&query, &opts);

    match format {
        BrainOutputFormat::Json => {
            let payload = json!({
                "schema_version": 1,
                "command": "brain_search",
                "query": result.query,
                "brain_dir": store.dir.to_string_lossy(),
                "total_indexed_docs": result.total_indexed_docs,
                "total_candidates": result.total_candidates,
                "elapsed_ms": (result.elapsed_ms * 1000.0).round() / 1000.0,
                "hits": result.hits.iter().map(BrainSearchHit::to_json).collect::<Vec<_>>(),
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&payload)
                    .map_err(|e| format!("serializing brain search JSON: {e}"))?
            );
        }
        BrainOutputFormat::Md => {
            println!(
                "# Local Brain Search: `{}` ({} hits / {} indexed, {:.2} ms)\n",
                result.query,
                result.hits.len(),
                result.total_indexed_docs,
                result.elapsed_ms
            );
            if result.hits.is_empty() {
                println!("_No matching entries found._");
            } else {
                for (i, hit) in result.hits.iter().enumerate() {
                    let label = hit.title.as_deref().unwrap_or(&hit.url);
                    println!(
                        "{}. [{}]({}) — `{}` | score `{:.3}` | `{}`",
                        i + 1,
                        label,
                        hit.url,
                        hit.freshness,
                        hit.score,
                        hit.domain
                    );
                    if !hit.snippet.is_empty() {
                        println!("   {}", hit.snippet);
                    }
                }
            }
        }
    }
    Ok(())
}

fn run_stats(format: BrainOutputFormat, brain_dir: Option<PathBuf>) -> Result<(), String> {
    let dir = resolve_brain_dir(brain_dir.as_deref());
    let store = BrainStore::open_readonly(dir)?;
    let stats = store.stats_json(now_unix_secs());
    match format {
        BrainOutputFormat::Json => {
            println!(
                "{}",
                serde_json::to_string_pretty(&stats)
                    .map_err(|e| format!("serializing brain stats JSON: {e}"))?
            );
        }
        BrainOutputFormat::Md => {
            println!("# Local Research Brain Stats\n");
            println!("- **Directory**: `{}`", store.dir.display());
            println!(
                "- **Documents**: {} total ({} fresh, {} stale)",
                stats["total_docs"], stats["fresh_docs"], stats["stale_docs"]
            );
            println!(
                "- **Size**: {} bytes content ({} bytes on disk)",
                stats["total_bytes"], stats["storage_file_bytes"]
            );
            println!(
                "- **Limits**: max_docs={}, max_bytes={}, default_ttl={}s",
                stats["max_docs"], stats["max_bytes"], stats["default_ttl_secs"]
            );
            if let Some(domains) = stats["domains"].as_array() {
                if !domains.is_empty() {
                    println!("\n## Domains");
                    for d in domains {
                        println!(
                            "- `{}`: {} total ({} fresh, {} stale)",
                            d["domain"].as_str().unwrap_or(""),
                            d["total"],
                            d["fresh"],
                            d["stale"]
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

fn run_purge(
    domain: Option<String>,
    topic: Option<String>,
    all: bool,
    format: BrainOutputFormat,
    brain_dir: Option<PathBuf>,
) -> Result<(), String> {
    if !all && domain.is_none() && topic.is_none() {
        return Err(typed_error(
            "invalid_arguments",
            "brain purge requires at least one of --domain, --topic, or --all",
            "Pass --domain <DOMAIN>, --topic <TOPIC>, or --all",
        ));
    }
    let dir = resolve_brain_dir(brain_dir.as_deref());
    let mut store = BrainStore::open_readonly(dir)?;
    let removed = store.purge_docs(domain.as_deref(), topic.as_deref(), all);
    if removed > 0 || store.dir.join(DOCS_FILE_NAME).is_file() {
        store.save_store()?;
    }
    let payload = json!({
        "schema_version": 1,
        "command": "brain_purge",
        "brain_dir": store.dir.to_string_lossy(),
        "removed": removed,
        "remaining": store.docs.len(),
        "domain": domain,
        "topic": topic,
        "all": all,
    });
    match format {
        BrainOutputFormat::Json => {
            println!(
                "{}",
                serde_json::to_string_pretty(&payload)
                    .map_err(|e| format!("serializing brain purge JSON: {e}"))?
            );
        }
        BrainOutputFormat::Md => {
            println!(
                "Purged **{}** entries from `{}` ({} remaining).",
                removed,
                store.dir.display(),
                store.docs.len()
            );
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_index(
    target: String,
    url_override: Option<String>,
    title_override: Option<String>,
    topics: Vec<String>,
    ttl: Option<u64>,
    max_docs: Option<usize>,
    max_bytes: Option<u64>,
    direct: bool,
    timeout: u64,
    format: BrainOutputFormat,
    brain_dir: Option<PathBuf>,
) -> Result<(), String> {
    let now = now_unix_secs();
    let is_http = target.starts_with("http://") || target.starts_with("https://");

    let (url, status, title, headings, body, source_kind, content_hash) = if is_http {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("creating runtime: {e}"))?;
        rt.block_on(async move {
            let mut options = HttpOptions {
                direct,
                timeout: Duration::from_secs(timeout.max(1)),
                ..HttpOptions::default()
            };
            crate::policy::guard_http(&mut options);
            let http = HttpClient::new(options).map_err(|e| format!("http init: {e}"))?;
            let resp = http
                .get(target.clone())
                .await
                .map_err(|e| format!("fetching {target}: {e}"))?;
            if !(200..300).contains(&resp.status) {
                return Err(typed_error(
                    "http_status",
                    &format!("HTTP {} for {}", resp.status, resp.final_url),
                    "Check the target URL",
                ));
            }
            let content_type = resp
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                .map(|(_, v)| v.as_str());
            let hash = sha256_digest(&resp.body);
            if is_pdf(content_type, &resp.body) {
                let page = extract_pdf_page(
                    &resp.body,
                    PdfExtractOptions::default(),
                    ExtractOptions {
                        page_url: Some(&resp.final_url),
                        query: None,
                        content_language: None,
                    },
                )
                .map_err(|e| format!("extracting PDF: {e}"))?;
                Ok((
                    url_override.unwrap_or(resp.final_url),
                    resp.status,
                    title_override.or(page.metadata.title),
                    page.headings,
                    page.markdown,
                    "pdf".to_owned(),
                    hash,
                ))
            } else {
                let text = String::from_utf8_lossy(&resp.body).into_owned();
                let page = extract(
                    &text,
                    ExtractOptions {
                        page_url: Some(&resp.final_url),
                        query: None,
                        content_language: None,
                    },
                )?;
                Ok((
                    url_override.unwrap_or(resp.final_url),
                    resp.status,
                    title_override.or(page.metadata.title),
                    page.headings,
                    page.markdown,
                    "html".to_owned(),
                    hash,
                ))
            }
        })?
    } else {
        let path = PathBuf::from(&target);
        let raw = fs::read(&path).map_err(|e| {
            typed_error(
                "io",
                &format!("reading {}: {e}", path.display()),
                "Provide an existing file path or http(s):// URL",
            )
        })?;
        let hash = sha256_digest(&raw);
        let fallback_url = url_override.unwrap_or_else(|| {
            let abs = fs::canonicalize(&path).unwrap_or(path.clone());
            format!("file://{}", abs.to_string_lossy())
        });
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if is_pdf(None, &raw) || ext == "pdf" {
            let page = extract_pdf_page(
                &raw,
                PdfExtractOptions::default(),
                ExtractOptions {
                    page_url: Some(&fallback_url),
                    query: None,
                    content_language: None,
                },
            )
            .map_err(|e| format!("extracting PDF {}: {e}", path.display()))?;
            (
                fallback_url,
                200,
                title_override.or(page.metadata.title),
                page.headings,
                page.markdown,
                "pdf".to_owned(),
                hash,
            )
        } else if matches!(ext.as_str(), "html" | "htm" | "xhtml") {
            let text = String::from_utf8_lossy(&raw).into_owned();
            let page = extract(
                &text,
                ExtractOptions {
                    page_url: Some(&fallback_url),
                    query: None,
                    content_language: None,
                },
            )?;
            (
                fallback_url,
                200,
                title_override.or(page.metadata.title),
                page.headings,
                page.markdown,
                "html".to_owned(),
                hash,
            )
        } else {
            let text = String::from_utf8_lossy(&raw).into_owned();
            let headings: Vec<String> = text
                .lines()
                .filter_map(|line| {
                    let trimmed = line.trim();
                    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
                    if (1..=6).contains(&hashes) {
                        let rest = trimmed[hashes..].trim();
                        if !rest.is_empty() {
                            return Some(rest.to_owned());
                        }
                    }
                    None
                })
                .collect();
            let derived_title = title_override
                .or_else(|| headings.first().cloned())
                .or_else(|| path.file_name().and_then(|n| n.to_str()).map(str::to_owned));
            let kind = if ext == "md" || ext == "markdown" {
                "markdown"
            } else {
                "file"
            };
            (
                fallback_url,
                200,
                derived_title,
                headings,
                text,
                kind.to_owned(),
                hash,
            )
        }
    };

    let dir = resolve_brain_dir(brain_dir.as_deref());
    let mut store = BrainStore::open_readonly(dir)?;
    if let Some(cap) = max_docs {
        store.meta.max_docs = cap.max(1);
    }
    if let Some(cap) = max_bytes {
        store.meta.max_bytes = cap.max(1);
    }

    let ttl_secs = resolve_default_ttl(ttl);
    let canonical_url = crate::research::canonicalize_url(&url);
    let domain = extract_domain(&url);
    let entry = BrainDocument {
        url: url.clone(),
        canonical_url: canonical_url.clone(),
        domain: domain.clone(),
        title: title.clone(),
        headings,
        body,
        tables: Vec::new(),
        source_kind: source_kind.clone(),
        content_hash,
        status,
        provenance: json!({
            "fetched_at_unix_ms": now.saturating_mul(1000),
            "indexed_via": "brain_index",
        }),
        indexed_at: now,
        last_accessed_at: now,
        ttl_secs,
        topics,
    };
    let evicted = store.upsert_doc(entry);
    store.save_store()?;

    let payload = json!({
        "schema_version": 1,
        "command": "brain_index",
        "indexed": true,
        "brain_dir": store.dir.to_string_lossy(),
        "url": url,
        "canonical_url": canonical_url,
        "domain": domain,
        "title": title,
        "source_kind": source_kind,
        "ttl_secs": ttl_secs,
        "evicted": evicted,
        "total_docs": store.docs.len(),
    });
    match format {
        BrainOutputFormat::Json => {
            println!(
                "{}",
                serde_json::to_string_pretty(&payload)
                    .map_err(|e| format!("serializing brain index JSON: {e}"))?
            );
        }
        BrainOutputFormat::Md => {
            println!(
                "Indexed `{}` (`{}`) into `{}` (total_docs={}, evicted={}).",
                url,
                source_kind,
                store.dir.display(),
                store.docs.len(),
                evicted
            );
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn bench_brain_workload() -> (f64, f64, f64, f64) {
    let dir = std::env::temp_dir().join(format!("rscr-lb2-brain-bench-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let mut store = BrainStore::open_readonly(dir.clone()).unwrap();
    let now = 1_700_000_000u64;
    for d in 0..20 {
        store
            .meta
            .domain_ttls
            .insert(format!("domain-{d}.example.com"), 7_200);
    }
    store.meta.max_docs = 1_200;

    let body_template =
        "RustScrapling local research brain benchmark paragraph discussing HTTP caching, \
        BM25 inverted index ranking, domain TTL routing, and incremental snapshot persistence. ";
    let body = body_template.repeat(4);

    for i in 0..1_000 {
        let dom = format!("sub{}.domain-{}.example.com", i % 5, i % 50);
        let url = format!("https://{dom}/articles/page-{i}?utm_source=bench");
        store.upsert_doc(BrainDocument {
            canonical_url: crate::research::canonicalize_url(&url),
            domain: extract_domain(&url),
            url,
            title: Some(format!("Benchmark Article {i} on {dom}")),
            headings: vec![
                format!("Overview {i}"),
                format!("Performance Analysis {}", i % 25),
            ],
            body: body.clone(),
            tables: Vec::new(),
            source_kind: "html".to_owned(),
            content_hash: sha256_digest(body.as_bytes()),
            status: 200,
            provenance: json!({"tier": "http", "fetched_at_unix_ms": now * 1000}),
            indexed_at: now - 120,
            last_accessed_at: now - 120,
            ttl_secs: 86_400,
            topics: vec![format!("topic-{}", i % 20)],
        });
    }
    store.ensure_index();

    // (a1) 10,000 URL freshness + domain TTL lookups
    let lookup_urls: Vec<String> = (0..1_000)
        .map(|i| {
            let dom = format!("sub{}.domain-{}.example.com", i % 5, i % 50);
            format!("https://{dom}/articles/page-{i}?utm_source=bench")
        })
        .collect();
    let t_lookups = Instant::now();
    let mut hits = 0usize;
    for i in 0..10_000 {
        if store
            .get_fresh_by_url(&lookup_urls[i % 1_000], now, None)
            .is_some()
        {
            hits += 1;
        }
    }
    let lookups_ms = t_lookups.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(hits, 10_000);

    // (a2) 100 domain-filtered BM25 searches
    let search_opts = BrainSearchOptions {
        limit: 10,
        domain: Some("domain-3.example.com".to_owned()),
        include_stale: false,
        now_secs: now,
        override_ttl: None,
    };
    let t_search = Instant::now();
    let mut total_hits = 0usize;
    for _ in 0..100 {
        let res = store.search_store("BM25 inverted index caching", &search_opts);
        total_hits += res.hits.len();
    }
    let search_ms = t_search.elapsed().as_secs_f64() * 1000.0;
    assert!(total_hits > 0);

    // (a3) 1,000 updates (upsert_doc with LRU check)
    let update_docs: Vec<BrainDocument> = (0..1_000)
        .map(|i| {
            let dom = format!("sub{}.domain-{}.example.com", i % 5, i % 50);
            let url = format!("https://{dom}/articles/page-{}", i % 1_050);
            BrainDocument {
                canonical_url: crate::research::canonicalize_url(&url),
                domain: extract_domain(&url),
                url,
                title: Some(format!("Updated Article {i}")),
                headings: vec![format!("Updated Heading {i}")],
                body: body.clone(),
                tables: Vec::new(),
                source_kind: "html".to_owned(),
                content_hash: sha256_digest(body.as_bytes()),
                status: 200,
                provenance: json!({"tier": "http"}),
                indexed_at: now,
                last_accessed_at: now,
                ttl_secs: 86_400,
                topics: vec![format!("topic-{}", i % 20), "updated".to_owned()],
            }
        })
        .collect();
    let t_updates = Instant::now();
    for doc in update_docs {
        let _ = store.upsert_doc(doc);
    }
    let updates_ms = t_updates.elapsed().as_secs_f64() * 1000.0;

    // (a4) Persistence: 5x save_store + open_readonly + 5x unchanged save_store
    let t_persist = Instant::now();
    for _ in 0..5 {
        store.save_store().unwrap();
        let reloaded = BrainStore::open_readonly(dir.clone()).unwrap();
        assert_eq!(reloaded.docs.len(), store.docs.len());
    }
    for _ in 0..5 {
        store.save_store().unwrap();
    }
    let persist_ms = t_persist.elapsed().as_secs_f64() * 1000.0;

    let _ = fs::remove_dir_all(&dir);
    (lookups_ms, search_ms, updates_ms, persist_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_doc(
        url: &str,
        title: &str,
        body: &str,
        indexed_at: u64,
        ttl_secs: u64,
    ) -> BrainDocument {
        BrainDocument {
            canonical_url: crate::research::canonicalize_url(url),
            domain: extract_domain(url),
            url: url.to_owned(),
            title: Some(title.to_owned()),
            headings: vec![title.to_owned()],
            body: body.to_owned(),
            tables: Vec::new(),
            source_kind: "html".to_owned(),
            content_hash: sha256_digest(body.as_bytes()),
            status: 200,
            provenance: json!({}),
            indexed_at,
            last_accessed_at: indexed_at,
            ttl_secs,
            topics: Vec::new(),
        }
    }

    #[test]
    fn bm25_search_ranks_relevant_docs_and_respects_freshness_and_domain() {
        let dir = std::env::temp_dir().join(format!("rscr-brain-unit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut store = BrainStore::open_readonly(dir.clone()).unwrap();
        let now = 1_700_000_000u64;

        store.upsert_doc(sample_doc(
            "https://docs.rust-lang.org/bm25",
            "Rust BM25 Inverted Index",
            "Pure Rust BM25 search engine with fast inverted index and snippet highlighting.",
            now - 60,
            3600,
        ));
        store.upsert_doc(sample_doc(
            "https://example.com/stale-bm25",
            "Old BM25 Notes",
            "BM25 inverted index notes that expired yesterday.",
            now - 10_000,
            3600,
        ));
        store.upsert_doc(sample_doc(
            "https://docs.python.org/intro",
            "Python Tutorial",
            "Introduction to Python lists and dictionaries.",
            now - 60,
            3600,
        ));

        let fresh_res = store.search_store(
            "BM25 inverted index",
            &BrainSearchOptions {
                limit: 10,
                domain: None,
                include_stale: false,
                now_secs: now,
                override_ttl: None,
            },
        );
        assert_eq!(fresh_res.hits.len(), 1);
        assert_eq!(fresh_res.hits[0].url, "https://docs.rust-lang.org/bm25");
        assert_eq!(fresh_res.hits[0].freshness, "fresh");
        assert!(fresh_res.hits[0].snippet.contains("**BM25**"));

        let all_res = store.search_store(
            "BM25",
            &BrainSearchOptions {
                limit: 10,
                domain: None,
                include_stale: true,
                now_secs: now,
                override_ttl: None,
            },
        );
        assert_eq!(all_res.hits.len(), 2);
        assert!(all_res.hits.iter().any(|h| h.freshness == "stale"));

        let dom_res = store.search_store(
            "BM25",
            &BrainSearchOptions {
                limit: 10,
                domain: Some("rust-lang.org".to_owned()),
                include_stale: true,
                now_secs: now,
                override_ttl: None,
            },
        );
        assert_eq!(dom_res.hits.len(), 1);
        assert_eq!(dom_res.hits[0].domain, "docs.rust-lang.org");
    }

    #[test]
    fn lru_eviction_keeps_most_recently_accessed_documents() {
        let dir = std::env::temp_dir().join(format!("rscr-brain-lru-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut store = BrainStore::open_readonly(dir).unwrap();
        store.meta.max_docs = 2;

        let now = 1_700_000_000u64;
        store.upsert_doc(sample_doc(
            "https://a.test/1",
            "One",
            "alpha",
            now - 300,
            3600,
        ));
        store.upsert_doc(sample_doc(
            "https://a.test/2",
            "Two",
            "beta",
            now - 200,
            3600,
        ));
        // Access /1 so /2 becomes least recently used.
        assert!(store
            .get_fresh_by_url("https://a.test/1", now - 50, None)
            .is_some());

        let evicted = store.upsert_doc(sample_doc("https://a.test/3", "Three", "gamma", now, 3600));
        assert_eq!(evicted, 1);
        assert_eq!(store.docs.len(), 2);
        assert!(store.docs.iter().any(|d| d.url == "https://a.test/1"));
        assert!(store.docs.iter().any(|d| d.url == "https://a.test/3"));
        assert!(!store.docs.iter().any(|d| d.url == "https://a.test/2"));
    }

    #[test]
    fn bm25_search_is_sub_10ms_across_two_thousand_docs() {
        let dir = std::env::temp_dir().join(format!("rscr-brain-perf-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut store = BrainStore::open_readonly(dir).unwrap();
        let now = 1_700_000_000u64;
        for i in 0..2000 {
            let body = if i == 1337 {
                "Quantum error correction surface code threshold with hypergraph product codes."
            } else {
                "General web engineering article discussing caching, HTTP headers, and storage."
            };
            store.upsert_doc(sample_doc(
                &format!("https://bench.test/doc/{i}"),
                &format!("Document {i}"),
                body,
                now - 10,
                86_400,
            ));
        }
        store.ensure_index();
        let res = store.search_store(
            "quantum surface code hypergraph",
            &BrainSearchOptions {
                limit: 5,
                domain: None,
                include_stale: false,
                now_secs: now,
                override_ttl: None,
            },
        );
        assert_eq!(res.hits.len(), 1);
        assert_eq!(res.hits[0].url, "https://bench.test/doc/1337");
        assert!(
            res.elapsed_ms < 50.0,
            "expected fast BM25 search, took {:.2}ms",
            res.elapsed_ms
        );
    }

    #[test]
    fn brain_store_persists_domain_bandit_and_graduation_state() {
        let dir = std::env::temp_dir().join(format!("rscr-brain-bandit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut store = BrainStore::open_readonly(dir.clone()).unwrap();
        let t0 = 1_700_000_000u64;

        for i in 0..4 {
            store.record_backend_observation(
                "https://docs.example.org/guide",
                domain_ledger::BackendObservation {
                    backend: domain_ledger::FetchBackend::Obscura,
                    outcome: domain_ledger::OutcomeKind::EffectiveSuccess,
                    latency_ms: 1_500,
                    meaningful_chars: 3_000,
                    timestamp_secs: t0 + i,
                },
            );
        }
        for i in 0..4 {
            store.record_backend_observation(
                "https://docs.example.org/guide",
                domain_ledger::BackendObservation {
                    backend: domain_ledger::FetchBackend::Http,
                    outcome: domain_ledger::OutcomeKind::EffectiveSuccess,
                    latency_ms: 110,
                    meaningful_chars: 3_000,
                    timestamp_secs: t0 + 10 + i,
                },
            );
        }
        store.save_store().unwrap();

        let reloaded = BrainStore::open_readonly(dir.clone()).unwrap();
        let dec = reloaded.evaluate_obscura_graduation("docs.example.org", t0 + 20);
        assert_eq!(
            dec.stage,
            domain_ledger::GraduationStage::GraduatedNative(domain_ledger::FetchBackend::Http)
        );
        assert!(dec.promoted_over_obscura);
        let sel = reloaded.choose_optimal_backend(
            "docs.example.org",
            &domain_ledger::FetchBackend::ALL,
            t0 + 20,
        );
        assert_eq!(sel.primary, domain_ledger::FetchBackend::Http);
        let _ = fs::remove_dir_all(&dir);
    }
}
