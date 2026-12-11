//! URL canonicalization, deduplication, host-diverse selection, and primary-hop selection.

use std::collections::{HashMap, HashSet};

use url::Url;

use super::fetch::Fetched;

/// Canonicalize URL by removing fragments, common tracking params (`utm_*`, `fbclid`, `gclid`),
/// and trailing slashes for accurate deduplication.
pub fn canonicalize_url(raw: &str) -> String {
    let trimmed = raw.trim();
    let Ok(mut parsed) = Url::parse(trimmed) else {
        return trimmed.trim_end_matches('/').to_string();
    };
    parsed.set_fragment(None);
    let kept: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| {
            let low = k.to_ascii_lowercase();
            // `ref` is not stripped: on sites such as GitHub it selects
            // different content (`?ref=<branch>`).
            !low.starts_with("utm_") && low != "fbclid" && low != "gclid"
        })
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept.is_empty() {
        parsed.set_query(None);
    } else {
        let mut ser = parsed.query_pairs_mut();
        ser.clear();
        for (k, v) in kept {
            ser.append_pair(&k, &v);
        }
    }
    let s = parsed.to_string();
    s.trim_end_matches('/').to_string()
}

pub fn deduplicate_urls(urls: impl IntoIterator<Item = String>, limit: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for u in urls {
        let trimmed = u.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = canonicalize_url(trimmed);
        if seen.insert(key) {
            out.push(trimmed.to_string());
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

/// Deduplicate URLs while preferring domain diversity (at most `max_per_host`
/// URLs per host in the primary pass, backfilling from overflow if fewer than
/// `limit` unique URLs were selected).
pub fn select_diverse_urls(
    urls: impl IntoIterator<Item = String>,
    limit: usize,
    max_per_host: usize,
) -> Vec<String> {
    if limit == 0 {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    let mut host_counts = std::collections::HashMap::<String, usize>::new();
    let mut primary = Vec::new();
    let mut overflow = Vec::new();
    for u in urls {
        let trimmed = u.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = canonicalize_url(trimmed);
        if !seen.insert(key) {
            continue;
        }
        let host = Url::parse(trimmed)
            .ok()
            .and_then(|p| p.host_str().map(|h| h.to_ascii_lowercase()))
            .unwrap_or_default();
        let count = host_counts.entry(host).or_insert(0);
        if max_per_host == 0 || *count < max_per_host {
            *count += 1;
            primary.push(trimmed.to_string());
            if primary.len() >= limit {
                return primary;
            }
        } else {
            overflow.push(trimmed.to_string());
        }
    }
    for u in overflow {
        if primary.len() >= limit {
            break;
        }
        primary.push(u);
    }
    primary
}

/// A 1-hop primary source candidate selected for follow-up fetching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PrimaryHopTarget {
    pub(super) url: String,
    pub(super) cited_by: String,
    pub(super) score: u32,
}

pub(crate) fn host_of_url(raw: &str) -> String {
    Url::parse(raw.trim())
        .ok()
        .and_then(|p| p.host_str().map(|h| h.to_ascii_lowercase()))
        .unwrap_or_default()
}

/// Select up to `remaining_budget` 1-hop primary source targets from fetched secondary
/// articles while strictly respecting deduplication (`fetched_url_set`) and `max_per_host`.
pub(super) fn select_primary_hop_urls(
    fetched: &[Fetched],
    fetched_url_set: &HashSet<String>,
    host_counts: &HashMap<String, usize>,
    remaining_budget: usize,
    max_per_host: usize,
) -> Vec<PrimaryHopTarget> {
    if remaining_budget == 0 {
        return Vec::new();
    }
    let mut ranked: Vec<(u32, usize, PrimaryHopTarget)> = Vec::new();
    for item in fetched {
        if item.signal.tier.is_primary_like() {
            continue;
        }
        for cand in &item.primary_links {
            ranked.push((
                cand.score,
                item.order,
                PrimaryHopTarget {
                    url: cand.url.clone(),
                    cited_by: item.doc.source_url.clone(),
                    score: cand.score,
                },
            ));
        }
    }
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let mut seen = fetched_url_set.clone();
    let mut counts = host_counts.clone();
    let mut selected = Vec::new();
    for (_, _, target) in ranked {
        if selected.len() >= remaining_budget {
            break;
        }
        let canon = canonicalize_url(&target.url);
        if !seen.insert(canon) {
            continue;
        }
        let host = host_of_url(&target.url);
        let count = counts.entry(host).or_insert(0);
        if max_per_host > 0 && *count >= max_per_host {
            continue;
        }
        *count += 1;
        selected.push(target);
    }
    selected
}
