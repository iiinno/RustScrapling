//! Snapshot diffing for persistent research missions (`rscr mission diff`).
//!
//! Computes new sources, content hash changes on re-ingested URLs (with SimHash
//! Hamming distance), newly created question-tree nodes, newly discovered
//! citation leads, and saturation deltas across timestamps.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use super::graph::{compute_saturation, hamming_distance, normalize_lead_url};
use super::store::{days_from_civil, format_unix_ms_iso, round3, MissionState, SourceRecord};

#[derive(Clone, Debug)]
pub struct NewSourceSummary {
    pub id: String,
    pub url: String,
    pub title: String,
    pub sha256: String,
    pub primary_score: f64,
    pub dedup_kind: String,
    pub ingested_at_ms: u64,
}

impl NewSourceSummary {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "url": self.url,
            "title": self.title,
            "sha256": self.sha256,
            "primary_score": round3(self.primary_score),
            "dedup_kind": self.dedup_kind,
            "ingested_at_ms": self.ingested_at_ms,
            "ingested_at": format_unix_ms_iso(self.ingested_at_ms),
        })
    }
}

#[derive(Clone, Debug)]
pub struct SourceHashChange {
    pub url: String,
    pub old_source_id: String,
    pub new_source_id: String,
    pub old_sha256: String,
    pub new_sha256: String,
    pub hamming_distance: u32,
    pub changed_at_ms: u64,
}

impl SourceHashChange {
    pub fn to_json(&self) -> Value {
        json!({
            "url": self.url,
            "old_source_id": self.old_source_id,
            "new_source_id": self.new_source_id,
            "old_sha256": self.old_sha256,
            "new_sha256": self.new_sha256,
            "hamming_distance": self.hamming_distance,
            "changed_at_ms": self.changed_at_ms,
            "changed_at": format_unix_ms_iso(self.changed_at_ms),
        })
    }
}

#[derive(Clone, Debug)]
pub struct NewNodeSummary {
    pub id: String,
    pub question: String,
    pub kind: String,
    pub created_at_ms: u64,
}

impl NewNodeSummary {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "question": self.question,
            "kind": self.kind,
            "created_at_ms": self.created_at_ms,
            "created_at": format_unix_ms_iso(self.created_at_ms),
        })
    }
}

#[derive(Clone, Debug)]
pub struct DiscoveredLead {
    pub url: String,
    pub kind: String,
    pub discovered_from: Vec<String>,
    pub first_discovered_at_ms: u64,
}

impl DiscoveredLead {
    pub fn to_json(&self) -> Value {
        json!({
            "url": self.url,
            "kind": self.kind,
            "discovered_from": self.discovered_from,
            "first_discovered_at_ms": self.first_discovered_at_ms,
            "first_discovered_at": format_unix_ms_iso(self.first_discovered_at_ms),
        })
    }
}

#[derive(Clone, Debug)]
pub struct SaturationDelta {
    pub sources_delta: i64,
    pub covered_nodes_delta: i64,
    pub primary_ratio_delta: f64,
    pub saturation_score_delta: f64,
}

impl SaturationDelta {
    pub fn to_json(&self) -> Value {
        json!({
            "sources_delta": self.sources_delta,
            "covered_nodes_delta": self.covered_nodes_delta,
            "primary_ratio_delta": round3(self.primary_ratio_delta),
            "saturation_score_delta": round3(self.saturation_score_delta),
        })
    }
}

#[derive(Clone, Debug)]
pub struct MissionDiffReport {
    pub slug: String,
    pub since_ms: u64,
    pub until_ms: u64,
    pub new_sources: Vec<NewSourceSummary>,
    pub changed_sources: Vec<SourceHashChange>,
    pub new_nodes: Vec<NewNodeSummary>,
    pub new_leads: Vec<DiscoveredLead>,
    pub saturation_delta: SaturationDelta,
}

impl MissionDiffReport {
    pub fn to_json(&self) -> Value {
        json!({
            "schema_version": 1,
            "slug": self.slug,
            "since_ms": self.since_ms,
            "since": format_unix_ms_iso(self.since_ms),
            "until_ms": self.until_ms,
            "until": format_unix_ms_iso(self.until_ms),
            "counts": {
                "new_sources": self.new_sources.len(),
                "changed_sources": self.changed_sources.len(),
                "new_nodes": self.new_nodes.len(),
                "new_leads": self.new_leads.len(),
            },
            "new_sources": self.new_sources.iter().map(NewSourceSummary::to_json).collect::<Vec<_>>(),
            "changed_sources": self.changed_sources.iter().map(SourceHashChange::to_json).collect::<Vec<_>>(),
            "new_nodes": self.new_nodes.iter().map(NewNodeSummary::to_json).collect::<Vec<_>>(),
            "new_leads": self.new_leads.iter().map(DiscoveredLead::to_json).collect::<Vec<_>>(),
            "saturation_delta": self.saturation_delta.to_json(),
        })
    }
}

/// Builds a compact JSON snapshot entry for `snapshots.jsonl`.
pub fn build_snapshot_entry(state: &MissionState, event: &str, now_ms: u64) -> Value {
    let sat = compute_saturation(state);
    json!({
        "timestamp_ms": now_ms,
        "timestamp": format_unix_ms_iso(now_ms),
        "event": event,
        "total_sources": sat.total_sources,
        "unique_sources": sat.unique_sources,
        "primary_ratio": round3(sat.primary_source_ratio),
        "covered_nodes": sat.covered_nodes,
        "total_nodes": sat.total_nodes,
        "total_leads": sat.total_leads,
        "saturation_score": round3(sat.saturation_score),
    })
}

/// Resolves `--since` into a Unix millisecond timestamp using snapshot log fallback.
pub fn resolve_since_ms(
    since_arg: Option<&str>,
    snapshots: &[Value],
    state: &MissionState,
) -> Result<u64, String> {
    let Some(raw) = since_arg else {
        if snapshots.len() >= 2 {
            if let Some(ts) = snapshots[snapshots.len() - 2]
                .get("timestamp_ms")
                .and_then(Value::as_u64)
            {
                return Ok(ts);
            }
        }
        return Ok(state.created_at_ms);
    };

    let trimmed = raw.trim();
    // Small non-negative integer -> snapshot index.
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(n) = trimmed.parse::<u64>() {
            if n < 1_000_000_000 {
                let idx = n as usize;
                if let Some(snap) = snapshots.get(idx) {
                    if let Some(ts) = snap.get("timestamp_ms").and_then(Value::as_u64) {
                        return Ok(ts);
                    }
                }
                return Err(format!(
                    "snapshot index {idx} not found (available: 0..{})",
                    snapshots.len()
                ));
            }
        }
    }

    parse_timestamp_ms(trimmed).ok_or_else(|| {
        format!(
            "invalid --since value '{trimmed}': expected YYYY-MM-DD, YYYY-MM-DDTHH:MM:SSZ, Unix seconds/ms, or snapshot index"
        )
    })
}

/// Parses `YYYY-MM-DD`, `YYYY-MM-DDTHH:MM:SSZ`, Unix seconds, or Unix ms into Unix milliseconds.
pub fn parse_timestamp_ms(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if s.bytes().all(|b| b.is_ascii_digit()) {
        let n = s.parse::<u64>().ok()?;
        if n >= 1_000_000_000_000 {
            return Some(n);
        }
        if n >= 1_000_000_000 {
            return Some(n.saturating_mul(1000));
        }
        return None;
    }
    let (date_part, time_part) = match s.split_once('T').or_else(|| s.split_once(' ')) {
        Some((d, t)) => (d, Some(t.trim_end_matches('Z'))),
        None => (s, None),
    };
    let mut date_parts = date_part.split('-');
    let year = date_parts.next()?.parse::<i64>().ok()?;
    let month = date_parts.next()?.parse::<u64>().ok()?;
    let day = date_parts.next()?.parse::<u64>().ok()?;
    if date_parts.next().is_some() {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    let mut secs = days.checked_mul(86_400)?;
    if let Some(tp) = time_part {
        let tp_main = tp.split('.').next().unwrap_or(tp);
        let mut t_parts = tp_main.split(':');
        let h = t_parts.next()?.parse::<i64>().ok()?;
        let m = t_parts.next().unwrap_or("0").parse::<i64>().ok()?;
        let sec = t_parts.next().unwrap_or("0").parse::<i64>().ok()?;
        if !(0..=23).contains(&h) || !(0..=59).contains(&m) || !(0..=60).contains(&sec) {
            return None;
        }
        secs = secs.checked_add(h * 3600 + m * 60 + sec)?;
    }
    if secs < 0 {
        return None;
    }
    Some((secs as u64).saturating_mul(1000))
}

/// Computes what changed in the mission since `since_ms` (inclusive of events at `>= since_ms`).
pub fn compute_diff(state: &MissionState, since_ms: u64) -> MissionDiffReport {
    // Baseline sources before `since_ms`, keyed by normalized URL (latest prior record).
    let mut prior_by_url: HashMap<String, &SourceRecord> = HashMap::new();
    let mut prior_sources = Vec::new();
    let mut new_sources = Vec::new();
    let mut changed_sources = Vec::new();

    for src in &state.sources {
        let norm_url = normalize_lead_url(&src.url);
        let key = if norm_url.is_empty() {
            src.url.clone()
        } else {
            norm_url
        };
        if src.ingested_at_ms < since_ms {
            prior_by_url.insert(key, src);
            prior_sources.push(src.clone());
        } else if let Some(prev) = prior_by_url.get(&key) {
            if prev.sha256 != src.sha256 {
                changed_sources.push(SourceHashChange {
                    url: src.url.clone(),
                    old_source_id: prev.id.clone(),
                    new_source_id: src.id.clone(),
                    old_sha256: prev.sha256.clone(),
                    new_sha256: src.sha256.clone(),
                    hamming_distance: hamming_distance(prev.simhash, src.simhash),
                    changed_at_ms: src.ingested_at_ms,
                });
            }
            // Update latest seen for this URL in case of multiple updates.
            prior_by_url.insert(key, src);
        } else {
            new_sources.push(NewSourceSummary {
                id: src.id.clone(),
                url: src.url.clone(),
                title: src.title.clone(),
                sha256: src.sha256.clone(),
                primary_score: src.primary_score,
                dedup_kind: src.dedup_kind.as_str().to_string(),
                ingested_at_ms: src.ingested_at_ms,
            });
            prior_by_url.insert(key, src);
        }
    }

    let mut prior_nodes = Vec::new();
    let mut new_nodes = Vec::new();
    for node in &state.nodes {
        if node.created_at_ms < since_ms {
            let mut trimmed = node.clone();
            let prior_ids: HashSet<&str> = prior_sources.iter().map(|s| s.id.as_str()).collect();
            trimmed
                .evidence_source_ids
                .retain(|id| prior_ids.contains(id.as_str()));
            prior_nodes.push(trimmed);
        } else {
            new_nodes.push(NewNodeSummary {
                id: node.id.clone(),
                question: node.question.clone(),
                kind: node.kind.as_str().to_string(),
                created_at_ms: node.created_at_ms,
            });
        }
    }

    let mut prior_lead_urls: HashSet<String> = HashSet::new();
    let mut prior_edges = Vec::new();
    let mut newly_discovered: HashMap<String, DiscoveredLead> = HashMap::new();

    for edge in &state.edges {
        let norm = normalize_lead_url(&edge.target_url);
        if norm.is_empty() {
            continue;
        }
        if edge.discovered_at_ms < since_ms {
            prior_lead_urls.insert(norm);
            prior_edges.push(edge.clone());
        } else if !prior_lead_urls.contains(&norm) {
            let entry = newly_discovered
                .entry(norm.clone())
                .or_insert_with(|| DiscoveredLead {
                    url: norm,
                    kind: edge.kind.clone(),
                    discovered_from: Vec::new(),
                    first_discovered_at_ms: edge.discovered_at_ms,
                });
            if !entry.discovered_from.contains(&edge.from_source_id) {
                entry.discovered_from.push(edge.from_source_id.clone());
            }
            if edge.discovered_at_ms < entry.first_discovered_at_ms {
                entry.first_discovered_at_ms = edge.discovered_at_ms;
            }
        }
    }

    let mut new_leads: Vec<DiscoveredLead> = newly_discovered.into_values().collect();
    new_leads.sort_by(|a, b| {
        b.discovered_from
            .len()
            .cmp(&a.discovered_from.len())
            .then_with(|| a.url.cmp(&b.url))
    });

    // Compute saturation delta between reconstructed baseline and current state.
    let baseline_state = MissionState {
        schema_version: state.schema_version,
        slug: state.slug.clone(),
        question: state.question.clone(),
        created_at_ms: state.created_at_ms,
        updated_at_ms: since_ms,
        next_node_seq: prior_nodes.len() as u64 + 1,
        next_source_seq: prior_sources.len() as u64 + 1,
        terms: state.terms.clone(),
        people: state.people.clone(),
        venues: state.venues.clone(),
        nodes: prior_nodes,
        sources: prior_sources,
        edges: prior_edges,
    };
    let before = compute_saturation(&baseline_state);
    let after = compute_saturation(state);
    let saturation_delta = SaturationDelta {
        sources_delta: after.total_sources as i64 - before.total_sources as i64,
        covered_nodes_delta: after.covered_nodes as i64 - before.covered_nodes as i64,
        primary_ratio_delta: after.primary_source_ratio - before.primary_source_ratio,
        saturation_score_delta: after.saturation_score - before.saturation_score,
    };

    MissionDiffReport {
        slug: state.slug.clone(),
        since_ms,
        until_ms: state.updated_at_ms,
        new_sources,
        changed_sources,
        new_nodes,
        new_leads,
        saturation_delta,
    }
}
