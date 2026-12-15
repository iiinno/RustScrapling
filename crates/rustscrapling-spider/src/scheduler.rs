//! Priority queue with URL deduplication, mirroring upstream
//! `scrapling.spiders.scheduler`.
//!
//! Higher priorities are dequeued first. For equal priorities the crawl
//! strategy decides: `bfs` returns the oldest queued request, `dfs` the newest.
//! Duplicate URLs are filtered unless `dont_filter` is set. Dequeued requests
//! stay tracked until [`Scheduler::complete`], so a checkpoint never loses an
//! in-flight request.

use super::cache::{compute_simhash, hamming_distance};
use super::SpiderRequest;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

/// Fast zero-overhead hasher for pre-hashed 32-byte Blake3 digests.
/// Because Blake3 output is already cryptographically uniformly distributed,
/// reading its leading 8 bytes directly avoids redundant SipHash work.
#[derive(Default)]
struct Blake3PrefixHasher(u64);

impl Hasher for Blake3PrefixHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        if bytes.len() >= 8 {
            self.0 = u64::from_ne_bytes(bytes[..8].try_into().unwrap());
        } else {
            let mut acc = 0u64;
            for &b in bytes {
                acc = (acc << 8) | u64::from(b);
            }
            self.0 = acc;
        }
    }
}

/// Fast multiplicative mixer for monotonic `u64` ticket keys.
#[derive(Default)]
struct TicketHasher(u64);

impl Hasher for TicketHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self
                .0
                .wrapping_mul(0x517c_c1b7_2722_0a95)
                .wrapping_add(u64::from(b));
        }
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = i.wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

#[inline]
fn decode_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Decode a lowercase 64-character hex Blake3 fingerprint into compact 32 bytes
/// without heap allocation. Returns `None` for non-hex or non-64-byte legacy keys.
#[inline]
fn decode_hex_32(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = decode_hex_nibble(bytes[i * 2])?;
        let lo = decode_hex_nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

/// Upstream `crawl_strategy`; an unknown strategy is unrepresentable here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CrawlStrategy {
    #[default]
    Bfs,
    Dfs,
}

/// Upstream `Request.update_fingerprint` options, also used by the scheduler.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FingerprintOptions {
    pub include_kwargs: bool,
    pub include_headers: bool,
    pub keep_fragments: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SchedulerConfig {
    pub fingerprint: FingerprintOptions,
    pub crawl_strategy: CrawlStrategy,
}

/// Primary-source domains receiving an information-gain boost.
const PRIMARY_SOURCE_DOMAINS: &[&str] = &[
    "arxiv.org",
    "doi.org",
    "dx.doi.org",
    "github.com",
    "raw.githubusercontent.com",
    "rfc-editor.org",
    "datatracker.ietf.org",
    "w3.org",
    "openreview.net",
    "aclanthology.org",
    "aclweb.org",
    "ieee.org",
    "acm.org",
    "nature.com",
    "science.org",
    "zenodo.org",
    "huggingface.co",
];

/// Primary-source institutional / government / academic TLD suffixes.
const PRIMARY_SOURCE_TLDS: &[&str] = &[
    ".gov", ".edu", ".ac.jp", ".go.jp", ".ac.uk", ".gov.uk", ".edu.au",
];

/// Primary-source technical documentation / specification host prefixes.
const PRIMARY_SOURCE_PREFIXES: &[&str] = &[
    "docs.",
    "developer.",
    "developers.",
    "spec.",
    "specs.",
    "standards.",
    "research.",
];

/// Known SEO content-farm / low-signal aggregator domains receiving a penalty.
const SEO_FARM_DOMAINS: &[&str] = &[
    "pinterest.com",
    "quora.com",
    "ehow.com",
    "ezinearticles.com",
    "answers.com",
    "ask.com",
    "buzzfeed.com",
    "hubpages.com",
    "buzzle.com",
    "softonic.com",
    "top10best.com",
    "bestreviews.com",
    "scribd.com",
    "coursehero.com",
    "chegg.com",
];

/// Low-signal aggregator / navigation path segments.
const LOW_SIGNAL_PATH_SEGMENTS: &[&str] = &[
    "/tag/",
    "/tags/",
    "/category/",
    "/categories/",
    "/author/",
    "/share",
    "/login",
    "/signup",
    "/cart",
    "/checkout",
];

fn default_bm25_k1() -> f64 {
    1.2
}
fn default_bm25_b() -> f64 {
    0.75
}
fn default_avg_doc_len() -> f64 {
    12.0
}
fn default_anchor_weight() -> f64 {
    2.0
}
fn default_url_path_weight() -> f64 {
    1.0
}
fn default_primary_source_boost() -> f64 {
    2.5
}
fn default_pdf_format_boost() -> f64 {
    1.5
}
fn default_seo_farm_penalty() -> f64 {
    3.0
}
fn default_domain_decay_rate() -> f64 {
    0.35
}
fn default_priority_scale() -> f64 {
    100.0
}

/// Optional pre-fetch frontier scoring configuration that turns the scheduler
/// into an information-gain research frontier.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct InformationGainConfig {
    /// Target query terms used for pure-Rust BM25 / token-overlap relevance.
    pub query_terms: Vec<String>,
    #[serde(default = "default_bm25_k1")]
    pub bm25_k1: f64,
    #[serde(default = "default_bm25_b")]
    pub bm25_b: f64,
    #[serde(default = "default_avg_doc_len")]
    pub avg_doc_len: f64,
    #[serde(default = "default_anchor_weight")]
    pub anchor_weight: f64,
    #[serde(default = "default_url_path_weight")]
    pub url_path_weight: f64,
    #[serde(default = "default_primary_source_boost")]
    pub primary_source_boost: f64,
    #[serde(default = "default_pdf_format_boost")]
    pub pdf_format_boost: f64,
    #[serde(default = "default_seo_farm_penalty")]
    pub seo_farm_penalty: f64,
    #[serde(default = "default_domain_decay_rate")]
    pub domain_decay_rate: f64,
    #[serde(default = "default_priority_scale")]
    pub priority_scale: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_primary_domains: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_penalized_domains: Vec<String>,
}

impl Default for InformationGainConfig {
    fn default() -> Self {
        Self {
            query_terms: Vec::new(),
            bm25_k1: default_bm25_k1(),
            bm25_b: default_bm25_b(),
            avg_doc_len: default_avg_doc_len(),
            anchor_weight: default_anchor_weight(),
            url_path_weight: default_url_path_weight(),
            primary_source_boost: default_primary_source_boost(),
            pdf_format_boost: default_pdf_format_boost(),
            seo_farm_penalty: default_seo_farm_penalty(),
            domain_decay_rate: default_domain_decay_rate(),
            priority_scale: default_priority_scale(),
            extra_primary_domains: Vec::new(),
            extra_penalized_domains: Vec::new(),
        }
    }
}

impl InformationGainConfig {
    /// Build a default configuration from a free-text research query string.
    pub fn from_query(query: &str) -> Self {
        let mut terms = Vec::new();
        for part in query.split(|c: char| !c.is_alphanumeric()) {
            if !part.is_empty() {
                terms.push(part.to_owned());
            }
        }
        Self {
            query_terms: terms,
            ..Self::default()
        }
    }
}

/// Breakdown of a candidate link's pre-fetch information-gain score.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InformationGainScore {
    pub total: f64,
    pub bm25_relevance: f64,
    pub primary_source_boost: f64,
    pub penalty: f64,
    pub domain_decay: f64,
    pub priority: i32,
}

#[inline]
fn mix64(mut x: u64) -> u64 {
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x = x.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    x ^= x >> 33;
    x
}

#[inline]
fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3040..=0x30FF // Hiragana & Katakana
            | 0x3400..=0x4DBF // CJK Unified Ideographs Ext A
            | 0x4E00..=0x9FFF // CJK Unified Ideographs
            | 0xF900..=0xFAFF // CJK Compatibility Ideographs
            | 0xAC00..=0xD7AF // Hangul Syllables
    )
}

#[inline]
fn hash_cjk_pair(a: char, b: char) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    h = (h ^ (a as u64)).wrapping_mul(0x0000_0100_0000_01b3);
    h = (h ^ (b as u64)).wrapping_mul(0x0000_0100_0000_01b3);
    mix64(h ^ 0x517c_c1b7_2722_0a95)
}

#[inline]
fn hash_single_char(ch: char) -> u64 {
    mix64((0xcbf2_9ce4_8422_2325u64 ^ (ch as u64)).wrapping_mul(0x0000_0100_0000_01b3))
}

/// Zero-allocation ASCII + Unicode tokenizer emitting 64-bit hashes and byte
/// lengths for each token. CJK runs emit overlapping 2-char bigrams (or single
/// char when length 1) so multi-character CJK queries match inside compound
/// phrases without requiring a morphological dictionary.
fn for_each_token_hash(text: &str, mut emit: impl FnMut(u64, usize)) {
    if text.is_ascii() {
        let bytes = text.as_bytes();
        let mut i = 0;
        let len = bytes.len();
        while i < len {
            while i < len && !bytes[i].is_ascii_alphanumeric() {
                i += 1;
            }
            if i >= len {
                break;
            }
            let start = i;
            let mut h: u64 = 0xcbf2_9ce4_8422_2325;
            while i < len && bytes[i].is_ascii_alphanumeric() {
                h = (h ^ u64::from(bytes[i].to_ascii_lowercase()))
                    .wrapping_mul(0x0000_0100_0000_01b3);
                i += 1;
            }
            emit(mix64(h), i - start);
        }
        return;
    }

    let mut in_word = false;
    let mut word_hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut word_len = 0usize;
    let mut prev_cjk: Option<char> = None;
    let mut cjk_run_len = 0usize;

    for ch in text.chars() {
        if is_cjk_char(ch) {
            if in_word {
                emit(mix64(word_hash), word_len);
                in_word = false;
                word_hash = 0xcbf2_9ce4_8422_2325;
                word_len = 0;
            }
            if let Some(prev) = prev_cjk {
                emit(hash_cjk_pair(prev, ch), 2);
            }
            prev_cjk = Some(ch);
            cjk_run_len += 1;
        } else if ch.is_alphanumeric() {
            if let Some(prev) = prev_cjk.take() {
                if cjk_run_len == 1 {
                    emit(hash_single_char(prev), 1);
                }
                cjk_run_len = 0;
            }
            in_word = true;
            if ch.is_ascii() {
                word_hash = (word_hash ^ u64::from((ch as u8).to_ascii_lowercase()))
                    .wrapping_mul(0x0000_0100_0000_01b3);
                word_len += 1;
            } else {
                let mut buf = [0u8; 4];
                for lc in ch.to_lowercase() {
                    let encoded = lc.encode_utf8(&mut buf);
                    for &b in encoded.as_bytes() {
                        word_hash = (word_hash ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
                    }
                    word_len += 1;
                }
            }
        } else {
            if in_word {
                emit(mix64(word_hash), word_len);
                in_word = false;
                word_hash = 0xcbf2_9ce4_8422_2325;
                word_len = 0;
            }
            if let Some(prev) = prev_cjk.take() {
                if cjk_run_len == 1 {
                    emit(hash_single_char(prev), 1);
                }
                cjk_run_len = 0;
            }
        }
    }
    if in_word {
        emit(mix64(word_hash), word_len);
    }
    if let Some(prev) = prev_cjk {
        if cjk_run_len == 1 {
            emit(hash_single_char(prev), 1);
        }
    }
}

/// Zero-allocation extraction of `(host, path)` from an HTTP(S) URL.
#[inline]
fn extract_host_and_path(url: &str) -> (&str, &str) {
    let rest = if let Some(pos) = url.find("://") {
        &url[pos + 3..]
    } else {
        url
    };
    let bytes = rest.as_bytes();
    let mut auth_end = bytes.len();
    for (i, &b) in bytes.iter().enumerate() {
        if matches!(b, b'/' | b'?' | b'#') {
            auth_end = i;
            break;
        }
    }
    let authority = &rest[..auth_end];
    let after_at = match authority.rfind('@') {
        Some(at) => &authority[at + 1..],
        None => authority,
    };
    let host = if after_at.starts_with('[') {
        match after_at.find(']') {
            Some(end) => &after_at[..=end],
            None => after_at,
        }
    } else {
        match after_at.find(':') {
            Some(colon) => &after_at[..colon],
            None => after_at,
        }
    };
    let tail = &rest[auth_end..];
    let path = if tail.starts_with('/') {
        let end = tail.find(['?', '#']).unwrap_or(tail.len());
        &tail[..end]
    } else {
        ""
    };
    (host, path)
}

#[inline]
fn hash_host_icase(host: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in host.as_bytes() {
        h = (h ^ u64::from(b.to_ascii_lowercase())).wrapping_mul(0x0000_0100_0000_01b3);
    }
    mix64(h)
}

#[inline]
fn host_matches_icase(host: &str, domain: &str) -> bool {
    if host.eq_ignore_ascii_case(domain) {
        return true;
    }
    host.len() > domain.len()
        && host.as_bytes()[host.len() - domain.len() - 1] == b'.'
        && host[host.len() - domain.len()..].eq_ignore_ascii_case(domain)
}

#[inline]
fn has_prefix_icase(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix)
}

#[inline]
fn has_suffix_icase(s: &str, suffix: &str) -> bool {
    s.len() >= suffix.len() && s[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}

#[inline]
fn contains_ascii_icase(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || h.len() < n.len() {
        return false;
    }
    let first_lo = n[0].to_ascii_lowercase();
    let first_hi = n[0].to_ascii_uppercase();
    let limit = h.len() - n.len();
    for i in 0..=limit {
        let b = h[i];
        if (b == first_lo || b == first_hi) && h[i + 1..i + n.len()].eq_ignore_ascii_case(&n[1..]) {
            return true;
        }
    }
    false
}

/// Pre-fetch information-gain frontier scorer combining pure-Rust BM25 over
/// anchor text and URL path tokens, primary-source/format boosts, SEO
/// content-farm penalties, and per-domain diversity decay.
#[derive(Clone, Debug)]
pub struct InformationGainScorer {
    config: InformationGainConfig,
    /// Deduplicated 64-bit hashes of query tokens paired with their IDF weight.
    query_terms: Vec<(u64, f64)>,
    extra_primary_domains: Vec<String>,
    extra_penalized_domains: Vec<String>,
    /// Per-host candidate/enqueue counter keyed by ASCII-lowercase host hash.
    domain_counts: HashMap<u64, u32, BuildHasherDefault<TicketHasher>>,
}

impl InformationGainScorer {
    pub fn new(config: InformationGainConfig) -> Self {
        let mut query_terms: Vec<(u64, f64)> = Vec::new();
        for raw_term in &config.query_terms {
            for_each_token_hash(raw_term, |hash, tok_len| {
                if !query_terms.iter().any(|(h, _)| *h == hash) {
                    // Mild specificity weight: longer/rarer tokens carry slightly higher IDF.
                    let idf = 1.0 + (tok_len.min(12) as f64) * 0.08;
                    query_terms.push((hash, idf));
                }
            });
        }
        let extra_primary_domains = config
            .extra_primary_domains
            .iter()
            .map(|d| d.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|d| !d.is_empty())
            .collect();
        let extra_penalized_domains = config
            .extra_penalized_domains
            .iter()
            .map(|d| d.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|d| !d.is_empty())
            .collect();
        Self {
            config,
            query_terms,
            extra_primary_domains,
            extra_penalized_domains,
            domain_counts: HashMap::with_hasher(BuildHasherDefault::default()),
        }
    }

    pub fn config(&self) -> &InformationGainConfig {
        &self.config
    }

    /// Number of candidates already recorded for `url`'s host.
    pub fn domain_count(&self, url: &str) -> u32 {
        let (host, _) = extract_host_and_path(url);
        if host.is_empty() {
            return 0;
        }
        self.domain_counts
            .get(&hash_host_icase(host))
            .copied()
            .unwrap_or(0)
    }

    /// Increment the domain diversity counter for `url`'s host.
    #[inline]
    pub fn record_domain(&mut self, url: &str) {
        let (host, _) = extract_host_and_path(url);
        if !host.is_empty() {
            let entry = self.domain_counts.entry(hash_host_icase(host)).or_insert(0);
            *entry = entry.saturating_add(1);
        }
    }

    /// Reset all domain diversity counters.
    pub fn reset_domain_counts(&mut self) {
        self.domain_counts.clear();
    }

    #[inline]
    fn is_primary_source_host(&self, host: &str) -> bool {
        if PRIMARY_SOURCE_DOMAINS
            .iter()
            .any(|d| host_matches_icase(host, d))
        {
            return true;
        }
        if PRIMARY_SOURCE_TLDS
            .iter()
            .any(|tld| has_suffix_icase(host, tld))
        {
            return true;
        }
        if PRIMARY_SOURCE_PREFIXES
            .iter()
            .any(|prefix| has_prefix_icase(host, prefix))
        {
            return true;
        }
        self.extra_primary_domains
            .iter()
            .any(|d| host_matches_icase(host, d))
    }

    #[inline]
    fn is_seo_farm_host(&self, host: &str) -> bool {
        SEO_FARM_DOMAINS.iter().any(|d| host_matches_icase(host, d))
            || self
                .extra_penalized_domains
                .iter()
                .any(|d| host_matches_icase(host, d))
    }

    #[inline]
    fn compute_bm25(&self, path: &str, anchor_text: &str) -> f64 {
        let n_terms = self.query_terms.len();
        if n_terms == 0 {
            return 0.0;
        }
        let mut stack_tf = [0.0f64; 64];
        let mut heap_tf: Vec<f64> = if n_terms > 64 {
            vec![0.0; n_terms]
        } else {
            Vec::new()
        };
        let tf_slice: &mut [f64] = if n_terms <= 64 {
            &mut stack_tf[..n_terms]
        } else {
            &mut heap_tf[..]
        };

        let mut doc_len = 0.0f64;
        let anchor_w = self.config.anchor_weight;
        let path_w = self.config.url_path_weight;

        if !anchor_text.is_empty() && anchor_w > 0.0 {
            for_each_token_hash(anchor_text, |h, _| {
                doc_len += anchor_w;
                for (idx, &(qh, _)) in self.query_terms.iter().enumerate() {
                    if qh == h {
                        tf_slice[idx] += anchor_w;
                    }
                }
            });
        }
        if !path.is_empty() && path_w > 0.0 {
            for_each_token_hash(path, |h, _| {
                doc_len += path_w;
                for (idx, &(qh, _)) in self.query_terms.iter().enumerate() {
                    if qh == h {
                        tf_slice[idx] += path_w;
                    }
                }
            });
        }

        if doc_len == 0.0 {
            return 0.0;
        }
        let avg_dl = self.config.avg_doc_len.max(1.0);
        let k1 = self.config.bm25_k1.max(0.0);
        let b = self.config.bm25_b.clamp(0.0, 1.0);
        let norm = 1.0 - b + b * (doc_len / avg_dl);

        let mut score = 0.0f64;
        for (idx, &(_, idf)) in self.query_terms.iter().enumerate() {
            let tf = tf_slice[idx];
            if tf > 0.0 {
                score += idf * (tf * (k1 + 1.0)) / (tf + k1 * norm);
            }
        }
        score
    }

    /// Score a candidate `(url, anchor_text)` without mutating domain counts.
    pub fn score_candidate(&self, url: &str, anchor_text: &str) -> InformationGainScore {
        let (host, path) = extract_host_and_path(url);
        let bm25_relevance = self.compute_bm25(path, anchor_text);

        let is_primary = !host.is_empty() && self.is_primary_source_host(host);
        let is_pdf = has_suffix_icase(path, ".pdf") || contains_ascii_icase(path, "/pdf/");
        let mut primary_source_boost = 0.0;
        if is_primary {
            primary_source_boost += self.config.primary_source_boost;
        }
        if is_pdf {
            primary_source_boost += self.config.pdf_format_boost;
        }

        let mut penalty = 0.0;
        if !host.is_empty() && self.is_seo_farm_host(host) {
            penalty += self.config.seo_farm_penalty;
        }
        if !is_primary
            && !path.is_empty()
            && LOW_SIGNAL_PATH_SEGMENTS
                .iter()
                .any(|seg| contains_ascii_icase(path, seg))
        {
            penalty += self.config.seo_farm_penalty * 0.35;
        }

        let count = if host.is_empty() {
            0
        } else {
            self.domain_counts
                .get(&hash_host_icase(host))
                .copied()
                .unwrap_or(0)
        };
        let decay_rate = self.config.domain_decay_rate.max(0.0);
        let domain_decay = 1.0 / (1.0 + decay_rate * f64::from(count));
        let novelty_penalty = if count > 0 && decay_rate > 0.0 {
            decay_rate * (1.0 + f64::from(count)).ln()
        } else {
            0.0
        };

        let raw = bm25_relevance + primary_source_boost - penalty;
        let total = if raw > 0.0 {
            raw * domain_decay - novelty_penalty
        } else {
            raw - novelty_penalty
        };
        let scaled = (total * self.config.priority_scale).round();
        let priority = scaled.clamp(f64::from(i32::MIN / 2), f64::from(i32::MAX / 2)) as i32;

        InformationGainScore {
            total,
            bm25_relevance,
            primary_source_boost,
            penalty,
            domain_decay,
            priority,
        }
    }

    /// Score a candidate `(url, anchor_text)` and record its host for domain
    /// diversity decay on subsequent candidates.
    pub fn score_and_record(&mut self, url: &str, anchor_text: &str) -> InformationGainScore {
        let score = self.score_candidate(url, anchor_text);
        self.record_domain(url);
        score
    }
}

fn default_coverage_threshold() -> f64 {
    0.80
}

fn default_min_marginal_novelty() -> f64 {
    0.15
}

fn default_consecutive_saturated_steps() -> usize {
    2
}

fn default_min_docs_before_stop() -> usize {
    2
}

/// Configuration for information-theoretic adaptive stopping during research
/// crawling and primary-hop expansion.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct AdaptiveStoppingConfig {
    /// Query terms tracked for coverage and unresolved `gap_items`.
    pub query_terms: Vec<String>,
    /// Critical query terms that MUST be covered before adaptive stopping may
    /// trigger, even if overall `coverage >= coverage_threshold`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub critical_terms: Vec<String>,
    /// Minimum fraction of tracked query terms that must be covered (`0.0..=1.0`).
    #[serde(default = "default_coverage_threshold")]
    pub coverage_threshold: f64,
    /// Minimum normalized 64-bit SimHash Hamming distance (`min_hamming / 64.0`)
    /// required to consider a newly fetched document novel.
    #[serde(default = "default_min_marginal_novelty")]
    pub min_marginal_novelty: f64,
    /// Number of consecutive low-novelty steps required once coverage is met.
    #[serde(default = "default_consecutive_saturated_steps")]
    pub consecutive_saturated_steps: usize,
    /// Minimum documents observed before early stopping can trigger.
    #[serde(default = "default_min_docs_before_stop")]
    pub min_docs: usize,
}

impl Default for AdaptiveStoppingConfig {
    fn default() -> Self {
        Self {
            query_terms: Vec::new(),
            critical_terms: Vec::new(),
            coverage_threshold: default_coverage_threshold(),
            min_marginal_novelty: default_min_marginal_novelty(),
            consecutive_saturated_steps: default_consecutive_saturated_steps(),
            min_docs: default_min_docs_before_stop(),
        }
    }
}

#[inline]
fn is_stopping_stopword(term_lower: &str) -> bool {
    matches!(
        term_lower,
        "a" | "an"
            | "the"
            | "and"
            | "or"
            | "of"
            | "to"
            | "in"
            | "on"
            | "for"
            | "with"
            | "by"
            | "at"
            | "from"
            | "as"
            | "is"
            | "are"
            | "was"
            | "were"
            | "be"
            | "what"
            | "how"
            | "why"
            | "when"
            | "where"
            | "which"
            | "who"
            | "vs"
            | "versus"
            | "about"
            | "into"
            | "over"
            | "after"
            | "の"
            | "に"
            | "は"
            | "を"
            | "が"
            | "と"
            | "で"
            | "て"
            | "た"
            | "も"
            | "や"
            | "から"
            | "まで"
            | "について"
            | "とは"
    )
}

impl AdaptiveStoppingConfig {
    /// Build a default adaptive stopping configuration from a free-text query.
    pub fn from_query(query: &str) -> Self {
        let mut raw_terms = Vec::new();
        for part in query.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-') {
            let trimmed = part.trim_matches(|c| c == '_' || c == '-');
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.is_ascii() && trimmed.len() < 2 {
                continue;
            }
            raw_terms.push(trimmed.to_owned());
        }
        let filtered: Vec<String> = raw_terms
            .iter()
            .filter(|t| !is_stopping_stopword(&t.to_ascii_lowercase()))
            .cloned()
            .collect();
        let query_terms = if filtered.is_empty() {
            raw_terms
        } else {
            filtered
        };
        Self {
            query_terms,
            ..Self::default()
        }
    }
}

/// Decision and telemetry returned after observing a fetched document.
#[derive(Clone, Debug, PartialEq)]
pub struct AdaptiveStoppingDecision {
    pub docs_observed: usize,
    pub coverage: f64,
    pub saturation: f64,
    pub marginal_novelty: f64,
    pub min_hamming_distance: u32,
    pub newly_covered_terms: usize,
    pub consecutive_saturated: usize,
    pub should_stop: bool,
    pub gap_items: Vec<String>,
    pub critical_gap_items: Vec<String>,
}

#[derive(Clone, Debug)]
struct TrackedQueryTerm {
    display: String,
    hashes: Vec<u64>,
    covered: bool,
    critical: bool,
}

/// Information-theoretic adaptive stopping tracker.
///
/// Tracks query-term `Coverage`, 64-bit SimHash `Saturation` (via minimum
/// Hamming distance against the existing evidence pool), and unresolved
/// `gap_items`. Recommends stopping once `coverage >= threshold` and
/// `marginal_novelty < min_marginal_novelty` for `consecutive_saturated_steps`
/// consecutive steps, while never stopping prematurely while critical
/// `gap_items` remain uncovered.
#[derive(Clone, Debug)]
pub struct AdaptiveStoppingTracker {
    config: AdaptiveStoppingConfig,
    terms: Vec<TrackedQueryTerm>,
    simhashes: Vec<u64>,
    docs_observed: usize,
    consecutive_saturated: usize,
    last_marginal_novelty: f64,
    stopped: bool,
}

impl AdaptiveStoppingTracker {
    pub fn new(config: AdaptiveStoppingConfig) -> Self {
        let mut critical_set: HashSet<String> = HashSet::new();
        for term in &config.critical_terms {
            let trimmed = term.trim();
            if !trimmed.is_empty() {
                critical_set.insert(trimmed.to_ascii_lowercase());
            }
        }

        let mut seen_display: HashSet<String> = HashSet::new();
        let mut terms: Vec<TrackedQueryTerm> = Vec::new();

        let mut push_term = |raw: &str, force_critical: bool| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return;
            }
            let key = trimmed.to_ascii_lowercase();
            let is_crit = force_critical || critical_set.contains(&key);
            if let Some(existing) = terms
                .iter_mut()
                .find(|t| t.display.eq_ignore_ascii_case(trimmed))
            {
                existing.critical |= is_crit;
                return;
            }
            if !seen_display.insert(key) {
                return;
            }
            let mut hashes = Vec::new();
            for_each_token_hash(trimmed, |h, _| {
                if !hashes.contains(&h) {
                    hashes.push(h);
                }
            });
            if !hashes.is_empty() {
                terms.push(TrackedQueryTerm {
                    display: trimmed.to_owned(),
                    hashes,
                    covered: false,
                    critical: is_crit,
                });
            }
        };

        for t in &config.query_terms {
            push_term(t, false);
        }
        for t in &config.critical_terms {
            push_term(t, true);
        }

        Self {
            config,
            terms,
            simhashes: Vec::with_capacity(16),
            docs_observed: 0,
            consecutive_saturated: 0,
            last_marginal_novelty: 1.0,
            stopped: false,
        }
    }

    pub fn from_query(query: &str) -> Self {
        Self::new(AdaptiveStoppingConfig::from_query(query))
    }

    pub fn config(&self) -> &AdaptiveStoppingConfig {
        &self.config
    }

    pub fn docs_observed(&self) -> usize {
        self.docs_observed
    }

    pub fn consecutive_saturated(&self) -> usize {
        self.consecutive_saturated
    }

    pub fn should_stop(&self) -> bool {
        self.stopped
    }

    pub fn coverage(&self) -> f64 {
        if self.terms.is_empty() {
            return 1.0;
        }
        let covered = self.terms.iter().filter(|t| t.covered).count();
        covered as f64 / self.terms.len() as f64
    }

    pub fn saturation(&self) -> f64 {
        (1.0 - self.last_marginal_novelty).clamp(0.0, 1.0)
    }

    pub fn gap_items(&self) -> Vec<String> {
        self.terms
            .iter()
            .filter(|t| !t.covered)
            .map(|t| t.display.clone())
            .collect()
    }

    pub fn critical_gap_items(&self) -> Vec<String> {
        self.terms
            .iter()
            .filter(|t| t.critical && !t.covered)
            .map(|t| t.display.clone())
            .collect()
    }

    /// Observe a newly fetched document (HTML or plain text), updating query
    /// term coverage, 64-bit SimHash saturation, and unresolved `gap_items`.
    pub fn observe_document(&mut self, text: &str) -> AdaptiveStoppingDecision {
        self.docs_observed += 1;

        let fp = compute_simhash(text);
        let (min_hamming, marginal_novelty) = if self.simhashes.is_empty() {
            (64u32, if fp == 0 { 0.0 } else { 1.0 })
        } else if fp == 0 {
            (0u32, 0.0)
        } else {
            let min_d = self
                .simhashes
                .iter()
                .map(|&prev| hamming_distance(fp, prev))
                .min()
                .unwrap_or(64);
            (min_d, (min_d as f64) / 64.0)
        };
        if fp != 0 {
            self.simhashes.push(fp);
        }
        self.last_marginal_novelty = marginal_novelty;

        let mut newly_covered = 0usize;
        if self.terms.iter().any(|t| !t.covered) {
            let mut matched_bits: Vec<u64> = vec![0u64; self.terms.len()];
            for_each_token_hash(text, |h, _| {
                for (t_idx, term) in self.terms.iter().enumerate() {
                    if term.covered {
                        continue;
                    }
                    for (h_idx, &qh) in term.hashes.iter().enumerate() {
                        if qh == h && h_idx < 64 {
                            matched_bits[t_idx] |= 1u64 << h_idx;
                        }
                    }
                }
            });
            for (t_idx, term) in self.terms.iter_mut().enumerate() {
                if term.covered {
                    continue;
                }
                let total_h = term.hashes.len().min(64);
                let hits = matched_bits[t_idx].count_ones() as usize;
                // Single-token ASCII terms require exact hit; multi-bigram CJK
                // or compound terms require at least half of their constituent hashes.
                let required = if total_h <= 2 {
                    total_h
                } else {
                    total_h.div_ceil(2)
                };
                if hits >= required {
                    term.covered = true;
                    newly_covered += 1;
                }
            }
        }

        let coverage = self.coverage();
        let has_critical_gaps = self.terms.iter().any(|t| t.critical && !t.covered);
        let required_steps = self.config.consecutive_saturated_steps.max(1);
        let step_saturated = self.docs_observed >= self.config.min_docs
            && coverage >= self.config.coverage_threshold
            && !has_critical_gaps
            && newly_covered == 0
            && marginal_novelty < self.config.min_marginal_novelty;

        if step_saturated {
            self.consecutive_saturated += 1;
        } else {
            self.consecutive_saturated = 0;
        }

        if self.consecutive_saturated >= required_steps {
            self.stopped = true;
        }

        AdaptiveStoppingDecision {
            docs_observed: self.docs_observed,
            coverage,
            saturation: self.saturation(),
            marginal_novelty,
            min_hamming_distance: min_hamming,
            newly_covered_terms: newly_covered,
            consecutive_saturated: self.consecutive_saturated,
            should_stop: self.stopped,
            gap_items: self.gap_items(),
            critical_gap_items: self.critical_gap_items(),
        }
    }
}

/// A request waiting to be dispatched, with the crawl depth Rust tracks in
/// addition to the upstream request identity.
#[derive(Clone, Debug)]
pub struct QueuedEntry {
    pub request: SpiderRequest,
    pub depth: usize,
}

/// A request handed out by [`Scheduler::dequeue`]; pass its ticket back to
/// [`Scheduler::complete`] once processing finishes.
#[derive(Clone, Debug)]
pub struct ScheduledRequest {
    pub ticket: u64,
    pub request: SpiderRequest,
    pub depth: usize,
}

/// Checkpoint payload of the scheduler: pending and in-flight requests in
/// dequeue order, plus every fingerprint seen so far.
#[derive(Clone, Debug, Default)]
pub struct SchedulerSnapshot {
    pub entries: Vec<QueuedEntry>,
    pub seen: Vec<String>,
}

/// 24-byte heap key carrying `slot` directly into the `Scheduler::slab`,
/// eliminating per-item heap allocations and the secondary `pending` HashMap.
#[derive(Clone, Copy, Debug)]
struct HeapKey {
    priority: i32,
    slot: u32,
    counter: i64,
    ticket: u64,
}

impl PartialEq for HeapKey {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for HeapKey {}

impl PartialOrd for HeapKey {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapKey {
    /// Greater means "dequeued first": higher priority, then the lowest
    /// counter (oldest for bfs, newest for dfs), then the ticket.
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.priority
            .cmp(&other.priority)
            .then_with(|| other.counter.cmp(&self.counter))
            .then_with(|| other.ticket.cmp(&self.ticket))
    }
}

#[derive(Clone, Debug)]
struct SlotEntry {
    key: HeapKey,
    queued: QueuedEntry,
}

#[derive(Clone, Debug, Default)]
pub struct Scheduler {
    config: SchedulerConfig,
    /// Optional pre-fetch information-gain scorer for research frontier ordering.
    information_gain: Option<InformationGainScorer>,
    /// Optional information-theoretic adaptive stopping tracker.
    adaptive_stopping: Option<AdaptiveStoppingTracker>,
    /// Compact 32-byte Blake3 fingerprints (zero heap allocation per URL).
    seen: HashSet<[u8; 32], BuildHasherDefault<Blake3PrefixHasher>>,
    /// Fallback set for any non-64-hex legacy fingerprints loaded via `restore`.
    legacy_seen: HashSet<String>,
    heap: BinaryHeap<HeapKey>,
    /// Contiguous arena holding both pending and in-flight entries with zero
    /// per-request Box allocations.
    slab: Vec<Option<SlotEntry>>,
    free_slots: Vec<u32>,
    /// Compact `ticket -> slab slot` index for in-flight requests.
    inflight: HashMap<u64, u32, BuildHasherDefault<TicketHasher>>,
    next_ticket: u64,
    counter: i64,
}

impl Scheduler {
    pub fn new(config: SchedulerConfig) -> Self {
        Self {
            config,
            next_ticket: 1,
            ..Self::default()
        }
    }

    /// Construct a scheduler with pre-fetch information-gain frontier scoring enabled.
    pub fn with_information_gain(config: SchedulerConfig, ig: InformationGainConfig) -> Self {
        Self {
            config,
            information_gain: Some(InformationGainScorer::new(ig)),
            next_ticket: 1,
            ..Self::default()
        }
    }

    /// Enable, replace, or disable information-gain frontier scoring.
    pub fn set_information_gain(&mut self, ig: Option<InformationGainConfig>) {
        self.information_gain = ig.map(InformationGainScorer::new);
    }

    /// Inspect the active information-gain scorer, if configured.
    pub fn information_gain(&self) -> Option<&InformationGainScorer> {
        self.information_gain.as_ref()
    }

    /// Enable, replace, or disable information-theoretic adaptive stopping.
    pub fn set_adaptive_stopping(&mut self, cfg: Option<AdaptiveStoppingConfig>) {
        self.adaptive_stopping = cfg.map(AdaptiveStoppingTracker::new);
    }

    /// Inspect the active adaptive stopping tracker, if configured.
    pub fn adaptive_stopping(&self) -> Option<&AdaptiveStoppingTracker> {
        self.adaptive_stopping.as_ref()
    }

    /// Feed a newly fetched document body into the adaptive stopping tracker
    /// (when configured) and return the updated stopping decision.
    pub fn record_fetched_document(&mut self, text: &str) -> Option<AdaptiveStoppingDecision> {
        self.adaptive_stopping
            .as_mut()
            .map(|tracker| tracker.observe_document(text))
    }

    /// Returns `true` when adaptive stopping is enabled and has determined that
    /// the evidence pool is saturated with all critical `gap_items` covered.
    pub fn should_stop_early(&self) -> bool {
        self.adaptive_stopping
            .as_ref()
            .is_some_and(AdaptiveStoppingTracker::should_stop)
    }

    pub fn config(&self) -> SchedulerConfig {
        self.config
    }

    /// Request identity under this scheduler's fingerprint options.
    pub fn fingerprint(&self, request: &SpiderRequest) -> String {
        request.update_fingerprint(self.config.fingerprint)
    }

    /// Whether this fingerprint was ever queued.
    pub fn has_seen(&self, fingerprint: &str) -> bool {
        if let Some(bytes) = decode_hex_32(fingerprint) {
            self.seen.contains(&bytes)
        } else {
            self.legacy_seen.contains(fingerprint)
        }
    }

    /// Fast internal membership check using raw 32-byte Blake3 digest.
    #[inline]
    pub(crate) fn has_seen_bytes(&self, digest: &[u8; 32]) -> bool {
        self.seen.contains(digest)
    }

    #[inline]
    fn alloc_slot(&mut self, entry: SlotEntry) -> u32 {
        if let Some(slot) = self.free_slots.pop() {
            self.slab[slot as usize] = Some(entry);
            slot
        } else {
            let slot = self.slab.len() as u32;
            self.slab.push(Some(entry));
            slot
        }
    }

    /// Add a request to the queue. Returns `false` when the fingerprint was
    /// already queued and the request did not opt out of filtering.
    /// When information-gain scoring is enabled, uses `meta["anchor_text"]`
    /// (if present) plus the URL path and domain signals to adjust priority.
    pub fn enqueue(&mut self, entry: QueuedEntry) -> bool {
        if self.information_gain.is_none() {
            return self.enqueue_inner(entry, None);
        }
        let anchor = entry
            .request
            .meta
            .get("anchor_text")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        self.enqueue_inner(entry, Some(anchor.as_deref().unwrap_or("")))
    }

    /// Add a request to the queue with an explicit anchor text for pre-fetch
    /// information-gain scoring (zero `meta` allocation).
    pub fn enqueue_with_anchor(&mut self, entry: QueuedEntry, anchor_text: &str) -> bool {
        self.enqueue_inner(entry, Some(anchor_text))
    }

    fn enqueue_inner(&mut self, mut entry: QueuedEntry, anchor_text: Option<&str>) -> bool {
        let digest = entry.request.fingerprint_bytes(self.config.fingerprint);
        if !entry.request.dont_filter && self.seen.contains(&digest) {
            return false;
        }
        self.seen.insert(digest);
        if let Some(scorer) = self.information_gain.as_mut() {
            let score = scorer.score_and_record(&entry.request.url, anchor_text.unwrap_or(""));
            entry.request.priority = entry.request.priority.saturating_add(score.priority);
        }
        let step = match self.config.crawl_strategy {
            CrawlStrategy::Bfs => 1,
            CrawlStrategy::Dfs => -1,
        };
        self.counter += step;
        let ticket = self.next_ticket;
        self.next_ticket += 1;
        let slot = self
            .free_slots
            .last()
            .copied()
            .unwrap_or(self.slab.len() as u32);
        let key = HeapKey {
            priority: entry.request.priority,
            slot,
            counter: self.counter,
            ticket,
        };
        let actual_slot = self.alloc_slot(SlotEntry { key, queued: entry });
        debug_assert_eq!(actual_slot, slot);
        self.heap.push(key);
        true
    }

    /// Take the next request. It stays tracked until [`Self::complete`].
    pub fn dequeue(&mut self) -> Option<ScheduledRequest> {
        let key = self.heap.pop()?;
        let slot_entry = self.slab.get(key.slot as usize)?.as_ref()?;
        let depth = slot_entry.queued.depth;
        // Keep the entry in the slab for snapshotting until `complete`.
        let request = slot_entry.queued.request.clone();
        self.inflight.insert(key.ticket, key.slot);
        Some(ScheduledRequest {
            ticket: key.ticket,
            request,
            depth,
        })
    }

    /// Mark a request as finished so it stops being tracked for checkpoints.
    /// Completing an unknown or already completed ticket is a no-op.
    #[inline]
    pub fn complete(&mut self, ticket: u64) {
        if let Some(slot) = self.inflight.remove(&ticket) {
            if let Some(cell) = self.slab.get_mut(slot as usize) {
                *cell = None;
                self.free_slots.push(slot);
            }
            if self.heap.is_empty() && self.inflight.is_empty() {
                self.slab.clear();
                self.free_slots.clear();
                if self.slab.capacity() > 1024 {
                    self.slab.shrink_to_fit();
                    self.free_slots.shrink_to_fit();
                }
            }
        }
    }

    /// Number of queued (not yet dequeued) requests, as upstream `__len__`.
    #[inline]
    pub fn len(&self) -> usize {
        self.heap.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.heap.is_empty()
    }

    /// Snapshot in dequeue order, including in-flight requests. The result is a
    /// copy: mutating it cannot change the scheduler.
    pub fn snapshot(&self) -> SchedulerSnapshot {
        let total = self.heap.len() + self.inflight.len();
        let mut ordered: Vec<&SlotEntry> = Vec::with_capacity(total);
        for entry in self.slab.iter().flatten() {
            ordered.push(entry);
        }
        ordered.sort_unstable_by_key(|entry| std::cmp::Reverse(entry.key));
        let mut entries = Vec::with_capacity(ordered.len());
        for entry in ordered {
            entries.push(entry.queued.clone());
        }
        let mut seen: Vec<String> = Vec::with_capacity(self.seen.len() + self.legacy_seen.len());
        for digest in &self.seen {
            seen.push(blake3::Hash::from_bytes(*digest).to_hex().to_string());
        }
        for legacy in &self.legacy_seen {
            seen.push(legacy.clone());
        }
        seen.sort_unstable();
        SchedulerSnapshot { entries, seen }
    }

    /// Restore a snapshot. The seen set is replaced by the snapshot's, and new
    /// fingerprints are assigned so the saved dequeue order is preserved.
    pub fn restore(&mut self, snapshot: &SchedulerSnapshot) {
        self.seen.clear();
        self.legacy_seen.clear();
        self.seen
            .reserve(snapshot.seen.len() + snapshot.entries.len());
        for fingerprint in &snapshot.seen {
            if let Some(bytes) = decode_hex_32(fingerprint) {
                self.seen.insert(bytes);
            } else {
                self.legacy_seen.insert(fingerprint.clone());
            }
        }
        self.heap.reserve(snapshot.entries.len());
        self.slab.reserve(snapshot.entries.len());
        let step = match self.config.crawl_strategy {
            CrawlStrategy::Bfs => 1,
            CrawlStrategy::Dfs => -1,
        };
        let mut ordered: Vec<&QueuedEntry> = snapshot.entries.iter().collect();
        if matches!(self.config.crawl_strategy, CrawlStrategy::Dfs) {
            ordered.reverse();
        }
        for queued in ordered {
            let digest = queued.request.fingerprint_bytes(self.config.fingerprint);
            self.seen.insert(digest);
            self.counter += step;
            let ticket = self.next_ticket;
            self.next_ticket += 1;
            let slot = self
                .free_slots
                .last()
                .copied()
                .unwrap_or(self.slab.len() as u32);
            let key = HeapKey {
                priority: queued.request.priority,
                slot,
                counter: self.counter,
                ticket,
            };
            let actual_slot = self.alloc_slot(SlotEntry {
                key,
                queued: queued.clone(),
            });
            debug_assert_eq!(actual_slot, slot);
            self.heap.push(key);
        }
    }
}
