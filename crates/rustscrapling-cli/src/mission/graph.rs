//! Evidence graph, 64-bit SimHash deduplication, automatic citation/DOI/arXiv/URL
//! lead extraction, primary-source scoring, and `imozuru` saturation metrics.

use std::collections::{BTreeMap, HashMap, HashSet};

use rustscrapling_extract::{classify_url_tier, SourceTier};
use serde_json::{json, Value};
use url::Url;

use super::store::{domain_histogram, round3, DedupKind, MissionState, NodeKind, SourceRecord};

/// Default Hamming distance threshold for 64-bit SimHash near-duplicate detection.
pub const SIMHASH_NEAR_DUP_THRESHOLD: u32 = 3;

/// Primary-source score threshold for counting a source as primary evidence.
pub const PRIMARY_SCORE_THRESHOLD: f64 = 0.65;

/// Extracted outbound lead from a verbatim primary source.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ExtractedLead {
    pub url: String,
    pub kind: &'static str, // "doi" | "arxiv" | "rfc" | "url"
}

/// Extracted metadata signals for `map.md`.
#[derive(Clone, Debug, Default)]
pub struct ExtractedSignals {
    pub leads: Vec<ExtractedLead>,
    pub terms: Vec<String>,
    pub people: Vec<String>,
    pub venues: Vec<String>,
}

/// 4-band (4 x 16-bit) SimHash index for O(1) candidate lookup at Hamming distance <= 3.
/// By the pigeonhole principle, any two 64-bit hashes within Hamming distance 3
/// MUST share at least one identical 16-bit band.
#[derive(Default)]
pub struct SimHashIndex {
    bands: [HashMap<u16, Vec<usize>>; 4],
    hashes: Vec<(String, u64)>,
}

impl SimHashIndex {
    pub fn from_sources(sources: &[SourceRecord]) -> Self {
        let mut idx = Self::default();
        for s in sources {
            if s.dedup_kind != DedupKind::ExactDuplicate {
                idx.insert(s.id.clone(), s.simhash);
            }
        }
        idx
    }

    pub fn insert(&mut self, source_id: String, hash: u64) {
        let pos = self.hashes.len();
        self.hashes.push((source_id, hash));
        for (band, table) in self.bands.iter_mut().enumerate() {
            let key = ((hash >> (band * 16)) & 0xFFFF) as u16;
            table.entry(key).or_default().push(pos);
        }
    }

    /// Finds the closest existing source within `max_hamming` (<= 3 guaranteed exact).
    pub fn find_nearest(&self, hash: u64, max_hamming: u32) -> Option<(String, u32)> {
        let mut best: Option<(usize, u32)> = None;
        let mut seen = HashSet::new();
        for (band, table) in self.bands.iter().enumerate() {
            let key = ((hash >> (band * 16)) & 0xFFFF) as u16;
            if let Some(bucket) = table.get(&key) {
                for &pos in bucket {
                    if !seen.insert(pos) {
                        continue;
                    }
                    let dist = hamming_distance(hash, self.hashes[pos].1);
                    if dist <= max_hamming && best.is_none_or(|(_, best_d)| dist < best_d) {
                        best = Some((pos, dist));
                        if dist == 0 {
                            return Some((self.hashes[pos].0.clone(), 0));
                        }
                    }
                }
            }
        }
        best.map(|(pos, d)| (self.hashes[pos].0.clone(), d))
    }
}

/// Computes a 64-bit Charikar SimHash over normalized alphanumeric tokens and bigrams.
pub fn compute_simhash(text: &str) -> u64 {
    let mut weights = [0i64; 64];
    let mut prev_token: Option<u64> = None;
    let mut token_count = 0usize;

    for raw in text.split(|c: char| !c.is_alphanumeric()) {
        if raw.len() < 2 {
            continue;
        }
        let h = fnv1a_64_lower(raw);
        accumulate_simhash_bits(&mut weights, h, 2);
        if let Some(prev) = prev_token {
            // Mix bigram for phrase-order sensitivity.
            let bigram = mix64(prev.rotate_left(17) ^ h);
            accumulate_simhash_bits(&mut weights, bigram, 1);
        }
        prev_token = Some(h);
        token_count += 1;
    }

    if token_count == 0 {
        return fnv1a_64_lower(text.trim());
    }

    let mut fingerprint = 0u64;
    for (bit, &w) in weights.iter().enumerate() {
        if w > 0 {
            fingerprint |= 1u64 << bit;
        }
    }
    fingerprint
}

pub fn hamming_distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

fn accumulate_simhash_bits(weights: &mut [i64; 64], hash: u64, weight: i64) {
    for (bit, slot) in weights.iter_mut().enumerate() {
        if ((hash >> bit) & 1) != 0 {
            *slot += weight;
        } else {
            *slot -= weight;
        }
    }
}

fn fnv1a_64_lower(s: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for ch in s.chars() {
        for lc in ch.to_lowercase() {
            let mut buf = [0u8; 4];
            for &b in lc.encode_utf8(&mut buf).as_bytes() {
                hash ^= u64::from(b);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
    }
    mix64(hash)
}

fn mix64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Extracts the normalized host/domain from a URL string.
pub fn extract_domain(url: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .map(|h| h.strip_prefix("www.").unwrap_or(&h).to_string())
        .unwrap_or_default()
}

/// Computes a 0.0..=1.0 `imozuru` primary-source score combining URL tier classification
/// with verbatim content signals (DOI, arXiv, RFC, methodology/references/data/code).
pub fn score_primary_source(url: &str, title: &str, content: &str) -> (f64, SourceTier) {
    let (tier, _) = classify_url_tier(url);
    let mut score: f64 = match tier {
        SourceTier::Primary => 0.85,
        SourceTier::Academic => 0.88,
        SourceTier::Official => 0.82,
        SourceTier::Secondary => 0.42,
        SourceTier::Aggregator => 0.25,
    };

    let lower_url = url.to_ascii_lowercase();
    if lower_url.contains("doi.org/")
        || lower_url.contains("arxiv.org/")
        || lower_url.contains("rfc-editor.org/")
        || lower_url.contains("github.com/")
        || lower_url.contains("sec.gov/")
        || lower_url.contains(".gov/")
        || lower_url.contains(".edu/")
    {
        score += 0.08;
    }

    // Inspect up to first 16 KiB for primary-source structural cues.
    let sample = truncate_utf8(content, 16_384).to_ascii_lowercase();
    let mut content_boost = 0.0f64;
    if sample.contains("10.") && (sample.contains("doi:") || sample.contains("doi.org/")) {
        content_boost += 0.06;
    }
    if sample.contains("arxiv:") || sample.contains("abstract") && sample.contains("references") {
        content_boost += 0.06;
    }
    if sample.contains("methodology")
        || sample.contains("benchmark")
        || sample.contains("specification")
        || sample.contains("table 1")
    {
        content_boost += 0.04;
    }
    if content.len() >= 1_500 {
        content_boost += 0.03;
    } else if content.len() < 200 {
        content_boost -= 0.12;
    }
    if title.to_ascii_lowercase().contains("summary of")
        || title.to_ascii_lowercase().contains("top 10 ")
    {
        content_boost -= 0.15;
    }

    let final_score = (score + content_boost).clamp(0.0, 1.0);
    (round3(final_score), tier)
}

/// Automatically extracts DOIs, arXiv IDs, RFC references, outbound HTTP(S) URLs,
/// and lightweight people/venues/terms metadata from verbatim content.
pub fn extract_signals(source_url: &str, title: &str, content: &str) -> ExtractedSignals {
    let mut signals = ExtractedSignals::default();
    let mut seen_urls = HashSet::new();
    let normalized_self = normalize_lead_url(source_url);
    if !normalized_self.is_empty() {
        seen_urls.insert(normalized_self.clone());
        // Avoid treating a paper's own DOI embedded in its publisher URL as an unvisited lead.
        if let Some((_, doi_part)) = normalized_self.split_once("/doi/") {
            let clean_doi = doi_part
                .trim_start_matches("abs/")
                .trim_start_matches("full/");
            if clean_doi.starts_with("10.") {
                seen_urls.insert(format!("https://doi.org/{clean_doi}"));
            }
        }
    }

    // 1. Extract DOIs (`10.xxxx/...`)
    extract_dois(content, &mut seen_urls, &mut signals.leads);
    // 2. Extract arXiv IDs (`arXiv:YYMM.NNNNN`)
    extract_arxiv_ids(content, &mut seen_urls, &mut signals.leads);
    // 3. Extract RFC references (`RFC NNNN`)
    extract_rfcs(content, &mut seen_urls, &mut signals.leads);
    // 4. Extract outbound HTTP(S) URLs
    extract_http_urls(content, &mut seen_urls, &mut signals.leads);

    // 5. Extract venue from source domain / content
    let domain = extract_domain(source_url);
    if !domain.is_empty() {
        signals.venues.push(domain);
    }
    for line in content.lines().take(60) {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        if let Some(rest) = strip_prefix_ci(trimmed, "author:")
            .or_else(|| strip_prefix_ci(trimmed, "authors:"))
            .or_else(|| strip_prefix_ci(trimmed, "by "))
        {
            for person in rest.split([',', ';']).take(6) {
                let p = person
                    .trim()
                    .trim_matches(|c: char| !c.is_alphanumeric() && c != ' ' && c != '.');
                if (3..=50).contains(&p.len()) && p.contains(' ') {
                    signals.people.push(p.to_string());
                }
            }
        }
        if let Some(rest) = strip_prefix_ci(trimmed, "venue:")
            .or_else(|| strip_prefix_ci(trimmed, "journal:"))
            .or_else(|| strip_prefix_ci(trimmed, "published in:"))
        {
            let v = rest.trim();
            if (2..=60).contains(&v.len()) {
                signals.venues.push(v.to_string());
            }
        }
        if lower.starts_with("# ") || lower.starts_with("## ") {
            let heading = trimmed.trim_start_matches('#').trim();
            extract_key_terms(heading, &mut signals.terms, 4);
        }
    }
    extract_key_terms(title, &mut signals.terms, 6);

    signals
}

fn extract_dois(content: &str, seen: &mut HashSet<String>, out: &mut Vec<ExtractedLead>) {
    let bytes = content.as_bytes();
    let mut i = 0;
    while i + 7 < bytes.len() {
        if bytes[i] == b'1'
            && bytes[i + 1] == b'0'
            && bytes[i + 2] == b'.'
            && bytes[i + 3].is_ascii_digit()
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
        {
            let mut j = i + 3;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            let prefix_digits = j - (i + 3);
            if (4..=9).contains(&prefix_digits) && j < bytes.len() && bytes[j] == b'/' {
                let mut end = j + 1;
                while end < bytes.len() && is_doi_char(bytes[end]) {
                    end += 1;
                }
                let raw =
                    content[i..end].trim_end_matches(['.', ',', ';', ')', ']', '>', '"', '\'']);
                if raw.len() > (j - i + 2) {
                    let canonical = format!("https://doi.org/{raw}");
                    if seen.insert(canonical.clone()) {
                        out.push(ExtractedLead {
                            url: canonical,
                            kind: "doi",
                        });
                    }
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
}

fn is_doi_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b';' | b'(' | b')' | b'/' | b':')
}

fn extract_arxiv_ids(content: &str, seen: &mut HashSet<String>, out: &mut Vec<ExtractedLead>) {
    let lower = content.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let needle = b"arxiv:";
    let mut i = 0;
    while i + needle.len() + 9 <= bytes.len() {
        if &bytes[i..i + needle.len()] == needle {
            let start = i + needle.len();
            let mut end = start;
            while end < bytes.len()
                && (bytes[end].is_ascii_digit() || bytes[end] == b'.' || bytes[end] == b'v')
            {
                end += 1;
            }
            let id = &content[start..end];
            if is_valid_arxiv_id(id) {
                let canonical = format!("https://arxiv.org/abs/{id}");
                if seen.insert(canonical.clone()) {
                    out.push(ExtractedLead {
                        url: canonical,
                        kind: "arxiv",
                    });
                }
            }
            i = end;
        } else {
            i += 1;
        }
    }
}

fn is_valid_arxiv_id(id: &str) -> bool {
    let base = id.split('v').next().unwrap_or(id);
    let Some((yymm, num)) = base.split_once('.') else {
        return false;
    };
    yymm.len() == 4
        && yymm.bytes().all(|b| b.is_ascii_digit())
        && (4..=5).contains(&num.len())
        && num.bytes().all(|b| b.is_ascii_digit())
}

fn extract_rfcs(content: &str, seen: &mut HashSet<String>, out: &mut Vec<ExtractedLead>) {
    let bytes = content.as_bytes();
    let mut i = 0;
    while i + 6 < bytes.len() {
        if (bytes[i] == b'R' || bytes[i] == b'r')
            && (bytes[i + 1] == b'F' || bytes[i + 1] == b'f')
            && (bytes[i + 2] == b'C' || bytes[i + 2] == b'c')
            && (bytes[i + 3] == b' ' || bytes[i + 3] == b'-')
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
        {
            let mut start = i + 4;
            while start < bytes.len() && bytes[start] == b' ' {
                start += 1;
            }
            let mut end = start;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            let len = end - start;
            if (3..=5).contains(&len) {
                let num = &content[start..end];
                let canonical = format!("https://www.rfc-editor.org/rfc/rfc{num}");
                if seen.insert(canonical.clone()) {
                    out.push(ExtractedLead {
                        url: canonical,
                        kind: "rfc",
                    });
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
}

fn extract_http_urls(content: &str, seen: &mut HashSet<String>, out: &mut Vec<ExtractedLead>) {
    let bytes = content.as_bytes();
    let mut i = 0;
    while i + 10 < bytes.len() {
        let is_https = bytes[i..].starts_with(b"https://");
        let is_http = !is_https && bytes[i..].starts_with(b"http://");
        if is_https || is_http {
            let mut end = i;
            while end < bytes.len()
                && !bytes[end].is_ascii_whitespace()
                && !matches!(bytes[end], b'"' | b'\'' | b'<' | b'>' | b')' | b']' | b'}')
            {
                end += 1;
            }
            let raw = content[i..end].trim_end_matches(['.', ',', ';', ':']);
            let canonical = normalize_lead_url(raw);
            if !canonical.is_empty() && seen.insert(canonical.clone()) {
                let kind = if canonical.contains("doi.org/") {
                    "doi"
                } else if canonical.contains("arxiv.org/") {
                    "arxiv"
                } else if canonical.contains("rfc-editor.org/") {
                    "rfc"
                } else {
                    "url"
                };
                out.push(ExtractedLead {
                    url: canonical,
                    kind,
                });
            }
            i = end;
        } else {
            i += 1;
        }
    }
}

pub fn normalize_lead_url(raw: &str) -> String {
    let Ok(mut parsed) = Url::parse(raw.trim()) else {
        return String::new();
    };
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return String::new();
    }
    parsed.set_fragment(None);
    let s = parsed.to_string();
    s.trim_end_matches('/').to_string()
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn extract_key_terms(text: &str, out: &mut Vec<String>, max_terms: usize) {
    const STOPWORDS: &[&str] = &[
        "the",
        "and",
        "for",
        "with",
        "from",
        "that",
        "this",
        "into",
        "over",
        "under",
        "about",
        "using",
        "based",
        "study",
        "paper",
        "report",
        "guide",
        "overview",
        "introduction",
        "conclusion",
        "references",
        "how",
        "what",
        "when",
        "where",
        "why",
        "are",
        "was",
        "were",
    ];
    let mut added = 0usize;
    for raw in text.split(|c: char| !c.is_alphanumeric() && c != '-') {
        let lower = raw.to_ascii_lowercase();
        if lower.len() < 4 || lower.len() > 36 || STOPWORDS.contains(&lower.as_str()) {
            continue;
        }
        if !out.contains(&lower) {
            out.push(lower);
            added += 1;
            if added >= max_terms {
                break;
            }
        }
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

// ---------------------------------------------------------------------------
// Evidence Graph & imozuru Saturation Metrics
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct NodeCoverage {
    pub id: String,
    pub question: String,
    pub kind: NodeKind,
    pub attached_sources: usize,
    pub primary_sources: usize,
    pub unique_domains: usize,
    pub status: &'static str, // "uncovered" | "covered" | "saturated"
}

impl NodeCoverage {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "question": self.question,
            "kind": self.kind.as_str(),
            "attached_sources": self.attached_sources,
            "primary_sources": self.primary_sources,
            "unique_domains": self.unique_domains,
            "status": self.status,
        })
    }
}

#[derive(Clone, Debug)]
pub struct LeadPriority {
    pub url: String,
    pub kind: String,
    pub cited_by_count: usize,
    pub priority_score: f64,
    pub cited_by: Vec<String>,
}

impl LeadPriority {
    pub fn to_json(&self) -> Value {
        json!({
            "url": self.url,
            "kind": self.kind,
            "cited_by_count": self.cited_by_count,
            "priority_score": round3(self.priority_score),
            "cited_by": self.cited_by,
        })
    }
}

#[derive(Clone, Debug)]
pub struct SaturationReport {
    pub slug: String,
    pub question: String,
    pub total_sources: usize,
    pub unique_sources: usize,
    pub exact_duplicates: usize,
    pub near_duplicates: usize,
    pub primary_sources: usize,
    pub primary_source_ratio: f64,
    pub unique_domains: usize,
    pub domain_counts: BTreeMap<String, usize>,
    pub total_nodes: usize,
    pub covered_nodes: usize,
    pub uncovered_nodes: usize,
    pub saturated_nodes: usize,
    pub node_coverage_ratio: f64,
    pub nodes: Vec<NodeCoverage>,
    pub total_leads: usize,
    pub visited_leads: usize,
    pub unvisited_high_priority_leads: Vec<LeadPriority>,
    pub saturation_score: f64,
    pub stop_recommendation: &'static str, // "continue" | "near_saturated" | "saturated"
    pub stop_reasons: Vec<String>,
}

impl SaturationReport {
    pub fn to_json(&self) -> Value {
        json!({
            "schema_version": 1,
            "slug": self.slug,
            "question": self.question,
            "sources": {
                "total": self.total_sources,
                "unique": self.unique_sources,
                "exact_duplicates": self.exact_duplicates,
                "near_duplicates": self.near_duplicates,
                "primary": self.primary_sources,
                "primary_ratio": round3(self.primary_source_ratio),
                "unique_domains": self.unique_domains,
                "domains": self.domain_counts,
            },
            "question_tree": {
                "total_nodes": self.total_nodes,
                "covered_nodes": self.covered_nodes,
                "uncovered_nodes": self.uncovered_nodes,
                "saturated_nodes": self.saturated_nodes,
                "coverage_ratio": round3(self.node_coverage_ratio),
                "nodes": self.nodes.iter().map(NodeCoverage::to_json).collect::<Vec<_>>(),
            },
            "citation_graph": {
                "total_leads": self.total_leads,
                "visited_leads": self.visited_leads,
                "unvisited_leads": self.total_leads.saturating_sub(self.visited_leads),
                "unvisited_high_priority": self
                    .unvisited_high_priority_leads
                    .iter()
                    .map(LeadPriority::to_json)
                    .collect::<Vec<_>>(),
            },
            "saturation": {
                "score": round3(self.saturation_score),
                "stop_recommendation": self.stop_recommendation,
                "reasons": self.stop_reasons,
            },
        })
    }
}

/// Computes `imozuru` saturation metrics and `grove-insight` branch coverage across the evidence graph.
pub fn compute_saturation(state: &MissionState) -> SaturationReport {
    let total_sources = state.sources.len();
    let mut exact_duplicates = 0usize;
    let mut near_duplicates = 0usize;
    let mut unique_sources = 0usize;
    let mut primary_sources = 0usize;

    let mut source_by_id: HashMap<&str, &SourceRecord> = HashMap::with_capacity(total_sources);
    let mut visited_urls: HashSet<String> = HashSet::with_capacity(total_sources * 2);

    for s in &state.sources {
        source_by_id.insert(s.id.as_str(), s);
        let norm_url = normalize_lead_url(&s.url);
        if !norm_url.is_empty() {
            visited_urls.insert(norm_url);
        }
        let norm_resolved = normalize_lead_url(&s.resolved_url);
        if !norm_resolved.is_empty() {
            visited_urls.insert(norm_resolved);
        }

        match s.dedup_kind {
            DedupKind::Unique => {
                unique_sources += 1;
                if s.primary_score >= PRIMARY_SCORE_THRESHOLD {
                    primary_sources += 1;
                }
            }
            DedupKind::ExactDuplicate => exact_duplicates += 1,
            DedupKind::NearDuplicate => near_duplicates += 1,
        }
    }

    let primary_source_ratio = if unique_sources > 0 {
        primary_sources as f64 / unique_sources as f64
    } else {
        0.0
    };

    let domain_counts = domain_histogram(&state.sources);
    let unique_domains = domain_counts.len();

    // Per-node coverage analysis (grove-insight question tree).
    let mut nodes = Vec::with_capacity(state.nodes.len());
    let mut covered_nodes = 0usize;
    let mut saturated_nodes = 0usize;
    for node in &state.nodes {
        let mut attached = 0usize;
        let mut node_primary = 0usize;
        let mut node_domains = HashSet::new();
        for sid in &node.evidence_source_ids {
            if let Some(src) = source_by_id.get(sid.as_str()) {
                attached += 1;
                if src.primary_score >= PRIMARY_SCORE_THRESHOLD {
                    node_primary += 1;
                }
                if !src.domain.is_empty() {
                    node_domains.insert(src.domain.as_str());
                }
            }
        }
        let status = if attached == 0 {
            "uncovered"
        } else if node_primary >= 2 && node_domains.len() >= 2 {
            covered_nodes += 1;
            saturated_nodes += 1;
            "saturated"
        } else {
            covered_nodes += 1;
            "covered"
        };
        nodes.push(NodeCoverage {
            id: node.id.clone(),
            question: node.question.clone(),
            kind: node.kind,
            attached_sources: attached,
            primary_sources: node_primary,
            unique_domains: node_domains.len(),
            status,
        });
    }

    let total_nodes = state.nodes.len();
    let uncovered_nodes = total_nodes.saturating_sub(covered_nodes);
    let node_coverage_ratio = if total_nodes > 0 {
        covered_nodes as f64 / total_nodes as f64
    } else if unique_sources > 0 {
        1.0
    } else {
        0.0
    };

    // Citation graph lead prioritization.
    let mut lead_map: HashMap<String, (String, Vec<String>)> = HashMap::new();
    for edge in &state.edges {
        let norm = normalize_lead_url(&edge.target_url);
        if norm.is_empty() {
            continue;
        }
        let entry = lead_map
            .entry(norm)
            .or_insert_with(|| (edge.kind.clone(), Vec::new()));
        if !entry.1.contains(&edge.from_source_id) {
            entry.1.push(edge.from_source_id.clone());
        }
    }

    let total_leads = lead_map.len();
    let mut visited_leads = 0usize;
    let mut unvisited = Vec::new();
    for (url, (kind, cited_by)) in lead_map {
        if visited_urls.contains(&url) {
            visited_leads += 1;
            continue;
        }
        let kind_bonus = match kind.as_str() {
            "doi" | "arxiv" | "rfc" => 0.45,
            _ => match classify_url_tier(&url).0 {
                SourceTier::Primary | SourceTier::Academic | SourceTier::Official => 0.35,
                SourceTier::Secondary => 0.15,
                SourceTier::Aggregator => 0.05,
            },
        };
        let cite_boost = (cited_by.len() as f64).ln_1p() * 0.4;
        let priority_score = (kind_bonus + cite_boost).min(1.0);
        unvisited.push(LeadPriority {
            url,
            kind,
            cited_by_count: cited_by.len(),
            priority_score,
            cited_by,
        });
    }
    unvisited.sort_by(|a, b| {
        b.priority_score
            .partial_cmp(&a.priority_score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.cited_by_count.cmp(&a.cited_by_count))
            .then_with(|| a.url.cmp(&b.url))
    });
    let high_priority_count = unvisited.iter().filter(|l| l.priority_score >= 0.6).count();
    unvisited.truncate(15);

    // Composite imozuru saturation score (0.0..=1.0):
    // 35% question-node coverage + 25% primary-source ratio + 20% domain diversity + 20% lead/novelty saturation.
    let domain_score = (unique_domains as f64 / 5.0).min(1.0);
    let lead_score = if total_leads == 0 {
        if unique_sources >= 3 {
            0.75
        } else {
            0.25
        }
    } else {
        let visited_ratio = visited_leads as f64 / total_leads as f64;
        let dup_signal = (exact_duplicates + near_duplicates) as f64 / total_sources.max(1) as f64;
        (visited_ratio * 0.7 + dup_signal * 0.3).min(1.0)
    };
    let saturation_score = (node_coverage_ratio * 0.35
        + primary_source_ratio * 0.25
        + domain_score * 0.20
        + lead_score * 0.20)
        .clamp(0.0, 1.0);

    let mut stop_reasons = Vec::new();
    if uncovered_nodes > 0 {
        stop_reasons.push(format!(
            "{uncovered_nodes} of {total_nodes} question-tree node(s) still lack attached evidence"
        ));
    }
    if primary_source_ratio < 0.6 {
        stop_reasons.push(format!(
            "primary-source ratio is {:.0}% (target >= 60%)",
            primary_source_ratio * 100.0
        ));
    }
    if unique_domains < 3 {
        stop_reasons.push(format!(
            "only {unique_domains} unique domain(s) captured (target >= 3 independent domains)"
        ));
    }
    if high_priority_count > 0 {
        stop_reasons.push(format!(
            "{high_priority_count} high-priority unvisited citation lead(s) remain"
        ));
    }

    let stop_recommendation = if uncovered_nodes == 0
        && saturation_score >= 0.78
        && primary_source_ratio >= 0.6
    {
        if stop_reasons.is_empty() {
            stop_reasons.push(
                    "all question branches covered with independent primary sources and diminishing novelty"
                        .to_string(),
                );
        }
        "saturated"
    } else if saturation_score >= 0.55 && uncovered_nodes <= 1 {
        "near_saturated"
    } else {
        "continue"
    };

    SaturationReport {
        slug: state.slug.clone(),
        question: state.question.clone(),
        total_sources,
        unique_sources,
        exact_duplicates,
        near_duplicates,
        primary_sources,
        primary_source_ratio,
        unique_domains,
        domain_counts,
        total_nodes,
        covered_nodes,
        uncovered_nodes,
        saturated_nodes,
        node_coverage_ratio,
        nodes,
        total_leads,
        visited_leads,
        unvisited_high_priority_leads: unvisited,
        saturation_score,
        stop_recommendation,
        stop_reasons,
    }
}
