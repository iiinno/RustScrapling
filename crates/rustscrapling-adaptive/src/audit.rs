use crate::scoring::{RelocateCandidate, RelocateDecision};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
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
        .map_err(|e| format!("opening audit log: {e}"))?;
    let line = serde_json::to_string(entry)
        .map_err(|e| format!("serializing audit log entry: {e}"))?;
    writeln!(file, "{line}").map_err(|e| format!("writing audit log: {e}"))?;
    Ok(())
}

pub fn read_audit_log(path: &Path) -> Result<Vec<RelocateAuditEntry>, String> {
    let file = File::open(path).map_err(|e| format!("reading audit log: {e}"))?;
    let reader = BufReader::new(file);
    let mut entries = Vec::new();
    for (idx, line) in reader.lines().enumerate() {
        let line = line.map_err(|e| format!("reading audit log line {}: {e}", idx + 1))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let entry: RelocateAuditEntry = serde_json::from_str(trimmed)
            .map_err(|e| format!("parsing audit log line {}: {e}", idx + 1))?;
        entries.push(entry);
    }
    Ok(entries)
}
