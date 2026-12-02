//! Append-only JSONL audit log for adaptive relocation decisions (§4.2).

use crate::scoring::{RelocateCandidate, RelocateDecision};
use serde::{Deserialize, Serialize};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RelocateAuditEntry {
    pub timestamp_unix_ms: u64,
    pub target_id: String,
    pub url: Option<String>,
    pub decision: RelocateDecision,
    pub threshold_percentage: i64,
    pub min_confidence: f64,
    pub abstain_reason: Option<String>,
    pub selected_paths: Vec<String>,
    pub top_k: Vec<RelocateCandidate>,
}

impl RelocateAuditEntry {
    pub fn now_unix_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
}

pub fn append_audit_log(path: &Path, entry: &RelocateAuditEntry) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("creating audit log directory: {e}"))?;
        }
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("opening audit log {}: {e}", path.display()))?;
    let line = serde_json::to_string(entry)
        .map_err(|e| format!("serializing audit log entry: {e}"))?;
    writeln!(file, "{line}")
        .map_err(|e| format!("writing audit log {}: {e}", path.display()))
}

pub fn read_audit_log(path: &Path) -> Result<Vec<RelocateAuditEntry>, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("reading audit log {}: {e}", path.display()))?;
    let mut entries = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed: RelocateAuditEntry = serde_json::from_str(trimmed)
            .map_err(|e| format!("parsing audit log line {}: {e}", idx + 1))?;
        entries.push(parsed);
    }
    Ok(entries)
}
