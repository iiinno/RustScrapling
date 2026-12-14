//! Persistent mission store: atomic `mission.json`, content-addressed verbatim
//! `sources/<sha256>.txt`, and append-only `queries.jsonl`, `fetch-log.jsonl`,
//! and `snapshots.jsonl`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::ValueEnum;
use serde_json::{json, Map, Value};

pub const MISSIONS_DIR_ENV: &str = "RUSTSCRAPLING_MISSIONS_DIR";

const STATE_FILE_NAME: &str = "mission.json";
const SOURCES_DIR_NAME: &str = "sources";
const QUERIES_LOG_NAME: &str = "queries.jsonl";
const FETCH_LOG_NAME: &str = "fetch-log.jsonl";
const SNAPSHOTS_LOG_NAME: &str = "snapshots.jsonl";
const MAP_FILE_NAME: &str = "map.md";

/// Hypothesis-splitting node kind from `grove-insight`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, ValueEnum)]
pub enum NodeKind {
    Direct,
    Adjacent,
    Remote,
    Falsify,
    Framework,
}

impl NodeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Adjacent => "adjacent",
            Self::Remote => "remote",
            Self::Falsify => "falsify",
            Self::Framework => "framework",
        }
    }

    pub(crate) fn parse_kind(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "direct" => Some(Self::Direct),
            "adjacent" => Some(Self::Adjacent),
            "remote" => Some(Self::Remote),
            "falsify" => Some(Self::Falsify),
            "framework" => Some(Self::Framework),
            _ => None,
        }
    }
}

/// Deduplication outcome on source ingest.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DedupKind {
    Unique,
    ExactDuplicate,
    NearDuplicate,
}

impl DedupKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unique => "unique",
            Self::ExactDuplicate => "exact_duplicate",
            Self::NearDuplicate => "near_duplicate",
        }
    }

    pub(crate) fn parse_kind(raw: &str) -> Self {
        match raw.trim() {
            "exact_duplicate" => Self::ExactDuplicate,
            "near_duplicate" => Self::NearDuplicate,
            _ => Self::Unique,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuestionNode {
    pub id: String,
    pub parent_id: Option<String>,
    pub question: String,
    pub kind: NodeKind,
    pub why: Option<String>,
    pub where_to_look: Option<String>,
    pub entry: Option<String>,
    pub terms: Vec<String>,
    pub expect: Option<String>,
    pub evidence_source_ids: Vec<String>,
    pub created_at_ms: u64,
}

impl QuestionNode {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "parent_id": self.parent_id,
            "question": self.question,
            "kind": self.kind.as_str(),
            "why": self.why,
            "where": self.where_to_look,
            "entry": self.entry,
            "terms": self.terms,
            "expect": self.expect,
            "evidence_source_ids": self.evidence_source_ids,
            "created_at_ms": self.created_at_ms,
        })
    }

    pub fn from_json(val: &Value) -> Result<Self, String> {
        let obj = val
            .as_object()
            .ok_or_else(|| "invalid question node: expected JSON object".to_string())?;
        let id = req_str(obj, "id")?;
        let question = req_str(obj, "question")?;
        let kind_str = req_str(obj, "kind")?;
        let kind = NodeKind::parse_kind(&kind_str)
            .ok_or_else(|| format!("invalid question node kind '{kind_str}'"))?;
        Ok(Self {
            id,
            parent_id: opt_str(obj, "parent_id"),
            question,
            kind,
            why: opt_str(obj, "why"),
            where_to_look: opt_str(obj, "where"),
            entry: opt_str(obj, "entry"),
            terms: opt_str_vec(obj, "terms"),
            expect: opt_str(obj, "expect"),
            evidence_source_ids: opt_str_vec(obj, "evidence_source_ids"),
            created_at_ms: opt_u64(obj, "created_at_ms"),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SourceRecord {
    pub id: String,
    pub url: String,
    pub resolved_url: String,
    pub domain: String,
    pub title: String,
    pub via: Option<String>,
    pub status: u16,
    pub sha256: String,
    pub simhash: u64,
    pub bytes: usize,
    pub content_rel_path: String,
    pub primary_score: f64,
    pub source_tier: String,
    pub dedup_kind: DedupKind,
    pub duplicate_of: Option<String>,
    pub hamming_distance: Option<u32>,
    pub node_ids: Vec<String>,
    pub extracted_leads: Vec<String>,
    pub ingested_at_ms: u64,
}

impl SourceRecord {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "url": self.url,
            "resolved_url": self.resolved_url,
            "domain": self.domain,
            "title": self.title,
            "via": self.via,
            "status": self.status,
            "sha256": self.sha256,
            "simhash": format!("{:016x}", self.simhash),
            "bytes": self.bytes,
            "content_rel_path": self.content_rel_path,
            "primary_score": round3(self.primary_score),
            "source_tier": self.source_tier,
            "dedup_kind": self.dedup_kind.as_str(),
            "duplicate_of": self.duplicate_of,
            "hamming_distance": self.hamming_distance,
            "node_ids": self.node_ids,
            "extracted_leads": self.extracted_leads,
            "ingested_at_ms": self.ingested_at_ms,
        })
    }

    pub fn from_json(val: &Value) -> Result<Self, String> {
        let obj = val
            .as_object()
            .ok_or_else(|| "invalid source record: expected JSON object".to_string())?;
        let simhash = obj
            .get("simhash")
            .and_then(|v| {
                v.as_str()
                    .and_then(|s| u64::from_str_radix(s, 16).ok())
                    .or_else(|| v.as_u64())
            })
            .unwrap_or(0);
        Ok(Self {
            id: req_str(obj, "id")?,
            url: req_str(obj, "url")?,
            resolved_url: opt_str(obj, "resolved_url").unwrap_or_default(),
            domain: opt_str(obj, "domain").unwrap_or_default(),
            title: opt_str(obj, "title").unwrap_or_default(),
            via: opt_str(obj, "via"),
            status: opt_u64(obj, "status") as u16,
            sha256: req_str(obj, "sha256")?,
            simhash,
            bytes: opt_u64(obj, "bytes") as usize,
            content_rel_path: opt_str(obj, "content_rel_path").unwrap_or_default(),
            primary_score: obj
                .get("primary_score")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            source_tier: opt_str(obj, "source_tier").unwrap_or_else(|| "secondary".to_string()),
            dedup_kind: DedupKind::parse_kind(
                &opt_str(obj, "dedup_kind").unwrap_or_else(|| "unique".to_string()),
            ),
            duplicate_of: opt_str(obj, "duplicate_of"),
            hamming_distance: obj
                .get("hamming_distance")
                .and_then(Value::as_u64)
                .map(|v| v as u32),
            node_ids: opt_str_vec(obj, "node_ids"),
            extracted_leads: opt_str_vec(obj, "extracted_leads"),
            ingested_at_ms: opt_u64(obj, "ingested_at_ms"),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CitationEdge {
    pub from_source_id: String,
    pub target_url: String,
    pub kind: String, // "doi" | "arxiv" | "rfc" | "url"
    pub discovered_at_ms: u64,
}

impl CitationEdge {
    pub fn to_json(&self) -> Value {
        json!({
            "from_source_id": self.from_source_id,
            "target_url": self.target_url,
            "kind": self.kind,
            "discovered_at_ms": self.discovered_at_ms,
        })
    }

    pub fn from_json(val: &Value) -> Result<Self, String> {
        let obj = val
            .as_object()
            .ok_or_else(|| "invalid citation edge: expected JSON object".to_string())?;
        Ok(Self {
            from_source_id: req_str(obj, "from_source_id")?,
            target_url: req_str(obj, "target_url")?,
            kind: opt_str(obj, "kind").unwrap_or_else(|| "url".to_string()),
            discovered_at_ms: opt_u64(obj, "discovered_at_ms"),
        })
    }
}

#[derive(Clone, Debug)]
pub struct MissionState {
    pub schema_version: u32,
    pub slug: String,
    pub question: String,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub next_node_seq: u64,
    pub next_source_seq: u64,
    pub terms: BTreeSet<String>,
    pub people: BTreeSet<String>,
    pub venues: BTreeSet<String>,
    pub nodes: Vec<QuestionNode>,
    pub sources: Vec<SourceRecord>,
    pub edges: Vec<CitationEdge>,
}

impl MissionState {
    pub fn new(slug: String, question: String, now_ms: u64) -> Self {
        Self {
            schema_version: 1,
            slug,
            question,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            next_node_seq: 1,
            next_source_seq: 1,
            terms: BTreeSet::new(),
            people: BTreeSet::new(),
            venues: BTreeSet::new(),
            nodes: Vec::new(),
            sources: Vec::new(),
            edges: Vec::new(),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "schema_version": self.schema_version,
            "slug": self.slug,
            "question": self.question,
            "created_at_ms": self.created_at_ms,
            "updated_at_ms": self.updated_at_ms,
            "next_node_seq": self.next_node_seq,
            "next_source_seq": self.next_source_seq,
            "terms": self.terms.iter().cloned().collect::<Vec<_>>(),
            "people": self.people.iter().cloned().collect::<Vec<_>>(),
            "venues": self.venues.iter().cloned().collect::<Vec<_>>(),
            "nodes": self.nodes.iter().map(QuestionNode::to_json).collect::<Vec<_>>(),
            "sources": self.sources.iter().map(SourceRecord::to_json).collect::<Vec<_>>(),
            "edges": self.edges.iter().map(CitationEdge::to_json).collect::<Vec<_>>(),
        })
    }

    pub fn from_json(val: &Value) -> Result<Self, String> {
        let obj = val
            .as_object()
            .ok_or_else(|| "invalid mission state: expected JSON object".to_string())?;
        let nodes = obj
            .get("nodes")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(QuestionNode::from_json)
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?
            .unwrap_or_default();
        let sources = obj
            .get("sources")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(SourceRecord::from_json)
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?
            .unwrap_or_default();
        let edges = obj
            .get("edges")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(CitationEdge::from_json)
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            schema_version: opt_u64(obj, "schema_version").max(1) as u32,
            slug: req_str(obj, "slug")?,
            question: req_str(obj, "question")?,
            created_at_ms: opt_u64(obj, "created_at_ms"),
            updated_at_ms: opt_u64(obj, "updated_at_ms"),
            next_node_seq: opt_u64(obj, "next_node_seq").max(nodes.len() as u64 + 1),
            next_source_seq: opt_u64(obj, "next_source_seq").max(sources.len() as u64 + 1),
            terms: opt_str_vec(obj, "terms").into_iter().collect(),
            people: opt_str_vec(obj, "people").into_iter().collect(),
            venues: opt_str_vec(obj, "venues").into_iter().collect(),
            nodes,
            sources,
            edges,
        })
    }
}

/// Validates a mission slug: ASCII alphanumeric, `-`, or `_` (1..=80 chars).
pub fn validate_slug(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 80 {
        return Err(format!(
            "invalid mission slug '{trimmed}': must be 1..=80 ASCII letters, digits, '-', or '_'"
        ));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!(
            "invalid mission slug '{trimmed}': use only ASCII letters, digits, '-', or '_'"
        ));
    }
    Ok(trimmed.to_string())
}

/// Resolves the root directory for missions (`--dir` > `RUSTSCRAPLING_MISSIONS_DIR` > `~/.rustscrapling/missions`).
pub fn resolve_missions_root(override_dir: Option<&Path>) -> PathBuf {
    if let Some(dir) = override_dir {
        return dir.to_path_buf();
    }
    if let Ok(env_dir) = std::env::var(MISSIONS_DIR_ENV) {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed)
                .join(".rustscrapling")
                .join("missions");
        }
    }
    PathBuf::from(".rustscrapling_missions")
}

/// Resolves a specific mission directory `<root>/<slug>`.
pub fn resolve_mission_dir(slug: &str, override_dir: Option<&Path>) -> Result<PathBuf, String> {
    let clean_slug = validate_slug(slug)?;
    Ok(resolve_missions_root(override_dir).join(clean_slug))
}

/// Initializes the mission filesystem layout.
pub fn init_mission_files(mission_dir: &Path, state: &MissionState) -> Result<(), String> {
    let sources_dir = mission_dir.join(SOURCES_DIR_NAME);
    fs::create_dir_all(&sources_dir).map_err(|e| {
        format!(
            "failed to create mission dir {}: {e}",
            mission_dir.display()
        )
    })?;

    save_state(mission_dir, state)?;

    // Seed append-only logs if they do not exist.
    let initial_query = json!({
        "timestamp_ms": state.created_at_ms,
        "timestamp": format_unix_ms_iso(state.created_at_ms),
        "kind": "mission_init",
        "query": state.question,
    });
    append_jsonl(&mission_dir.join(QUERIES_LOG_NAME), &initial_query)?;
    ensure_file_exists(&mission_dir.join(FETCH_LOG_NAME))?;
    ensure_file_exists(&mission_dir.join(SNAPSHOTS_LOG_NAME))?;
    Ok(())
}

pub fn load_state(mission_dir: &Path) -> Result<MissionState, String> {
    let path = mission_dir.join(STATE_FILE_NAME);
    let raw = fs::read_to_string(&path).map_err(|e| {
        format!(
            "failed to read mission state at {} (run `rscr mission init` first): {e}",
            path.display()
        )
    })?;
    let val: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("corrupt mission state at {}: {e}", path.display()))?;
    MissionState::from_json(&val)
}

pub fn save_state(mission_dir: &Path, state: &MissionState) -> Result<(), String> {
    let path = mission_dir.join(STATE_FILE_NAME);
    let body = serde_json::to_string_pretty(&state.to_json())
        .map_err(|e| format!("failed to serialize mission state: {e}"))?;
    atomic_write(&path, body.as_bytes())
}

/// Saves verbatim primary source content under `sources/<sha256>.txt` (never truncated or summarized).
pub fn write_verbatim_source(
    mission_dir: &Path,
    sha256: &str,
    content: &[u8],
) -> Result<String, String> {
    let hex = sha256.strip_prefix("sha256:").unwrap_or(sha256);
    let rel = format!("{SOURCES_DIR_NAME}/{hex}.txt");
    let full_path = mission_dir.join(&rel);
    if !full_path.exists() {
        if let Some(parent) = full_path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "failed to create sources directory {}: {e}",
                    parent.display()
                )
            })?;
        }
        atomic_write(&full_path, content)?;
    }
    Ok(rel)
}

pub fn write_map_md(mission_dir: &Path, markdown: &str) -> Result<PathBuf, String> {
    let path = mission_dir.join(MAP_FILE_NAME);
    atomic_write(&path, markdown.as_bytes())?;
    Ok(path)
}

pub fn append_fetch_log(mission_dir: &Path, record: &SourceRecord) -> Result<(), String> {
    let entry = json!({
        "timestamp_ms": record.ingested_at_ms,
        "timestamp": format_unix_ms_iso(record.ingested_at_ms),
        "source_id": record.id,
        "url": record.url,
        "resolved_url": record.resolved_url,
        "status": record.status,
        "via": record.via,
        "primary_score": round3(record.primary_score),
        "source_tier": record.source_tier,
        "sha256": record.sha256,
        "simhash": format!("{:016x}", record.simhash),
        "dedup_kind": record.dedup_kind.as_str(),
        "duplicate_of": record.duplicate_of,
        "bytes": record.bytes,
        "content_rel_path": record.content_rel_path,
    });
    append_jsonl(&mission_dir.join(FETCH_LOG_NAME), &entry)
}

pub fn append_query_log(
    mission_dir: &Path,
    now_ms: u64,
    kind: &str,
    query: &str,
    node_id: Option<&str>,
) -> Result<(), String> {
    let entry = json!({
        "timestamp_ms": now_ms,
        "timestamp": format_unix_ms_iso(now_ms),
        "kind": kind,
        "query": query,
        "node_id": node_id,
    });
    append_jsonl(&mission_dir.join(QUERIES_LOG_NAME), &entry)
}

pub fn append_snapshot_log(mission_dir: &Path, snapshot: &Value) -> Result<(), String> {
    append_jsonl(&mission_dir.join(SNAPSHOTS_LOG_NAME), snapshot)
}

pub fn read_snapshots_log(mission_dir: &Path) -> Result<Vec<Value>, String> {
    let path = mission_dir.join(SNAPSHOTS_LOG_NAME);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw =
        fs::read_to_string(&path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            out.push(val);
        }
    }
    Ok(out)
}

pub fn append_jsonl(path: &Path, entry: &Value) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("failed to open {} for append: {e}", path.display()))?;
    let line = serde_json::to_string(entry)
        .map_err(|e| format!("failed to serialize JSONL entry: {e}"))?;
    writeln!(file, "{line}").map_err(|e| format!("failed to append to {}: {e}", path.display()))
}

fn ensure_file_exists(path: &Path) -> Result<(), String> {
    if !path.exists() {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|e| format!("failed to create {}: {e}", path.display()))?;
    }
    Ok(())
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes).map_err(|e| format!("failed to write {}: {e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("failed to commit {}: {e}", path.display())
    })
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Format Unix milliseconds as UTC ISO-8601 (`YYYY-MM-DDTHH:MM:SSZ`) without extra crates.
pub fn format_unix_ms_iso(ms: u64) -> String {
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

pub fn days_from_civil(year: i64, month: u64, day: u64) -> Option<i64> {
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

pub fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

/// Counts occurrences of domains across unique sources.
pub fn domain_histogram(sources: &[SourceRecord]) -> BTreeMap<String, usize> {
    let mut hist = BTreeMap::new();
    for s in sources {
        if !s.domain.is_empty() {
            *hist.entry(s.domain.clone()).or_insert(0) += 1;
        }
    }
    hist
}

fn req_str(obj: &Map<String, Value>, key: &str) -> Result<String, String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("missing required string field '{key}'"))
}

fn opt_str(obj: &Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key).and_then(Value::as_str).map(str::to_string)
}

fn opt_u64(obj: &Map<String, Value>, key: &str) -> u64 {
    obj.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn opt_str_vec(obj: &Map<String, Value>, key: &str) -> Vec<String> {
    obj.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}
