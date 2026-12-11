//! Cross-Document Research Dossier engine (#292).
//!
//! Zero-LLM, 100% deterministic multi-document compression pipeline:
//! 1. Normalize and segment extracted documents into sentences.
//! 2. Cluster duplicate, reprinted, and syndicated pages via exact body hash,
//!    token/character-shingle Jaccard similarity, 64-bit SimHash, and sentence
//!    fingerprint containment, electing the highest-tier / most detailed source
//!    as each cluster's representative (`[S1]`, `[S2]`, ...).
//! 3. Score candidate sentences with corpus-wide IDF plus factual density
//!    signals (numbers/units, dates, proper nouns/entities, quotes, and optional
//!    query terms), deduplicating near-identical sentences across clusters while
//!    preserving corroborating `[S#]` citations.
//! 4. Pack the highest-value, cluster-balanced facts into a strict token budget
//!    and render a single cited Markdown or JSON dossier.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use url::Url;

use crate::outline::{estimate_tokens, parse_query_terms};

/// Default token budget for a compressed dossier.
pub const DEFAULT_MAX_TOKENS: usize = 4_000;
/// Default shingle Jaccard similarity threshold for document clustering.
pub const DEFAULT_SIMILARITY_THRESHOLD: f64 = 0.45;
/// Default sentence-level Jaccard threshold for cross-document sentence dedup.
pub const DEFAULT_SENTENCE_DEDUP_THRESHOLD: f64 = 0.70;

const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x100000001b3;

/// One extracted source document fed into [`build_dossier`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DossierInput {
    pub url: String,
    pub title: Option<String>,
    pub text: String,
    /// Optional explicit source tier (`"primary"`, `"secondary"`, `"aggregator"`).
    /// When `None`, inferred deterministically from the URL host.
    pub source_tier: Option<String>,
}

/// Configuration knobs for [`build_dossier`].
#[derive(Clone, Debug, PartialEq)]
pub struct DossierOptions {
    /// Maximum estimated token budget for the rendered dossier.
    pub max_tokens: usize,
    /// Optional topic/query string to boost matching sentences.
    pub query: Option<String>,
    /// Shingle Jaccard similarity threshold in `[0.0, 1.0]` for document clustering.
    pub similarity_threshold: f64,
    /// Sentence-level Jaccard similarity threshold in `[0.0, 1.0]`.
    pub sentence_dedup_threshold: f64,
}

impl Default for DossierOptions {
    fn default() -> Self {
        Self {
            max_tokens: DEFAULT_MAX_TOKENS,
            query: None,
            similarity_threshold: DEFAULT_SIMILARITY_THRESHOLD,
            sentence_dedup_threshold: DEFAULT_SENTENCE_DEDUP_THRESHOLD,
        }
    }
}

/// A duplicate or syndicated document collapsed into a cluster representative.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct DossierDuplicate {
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub similarity: f64,
    pub reason: String,
}

/// One unique source cluster represented in the dossier (`[S1]`, `[S2]`, ...).
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct DossierSource {
    pub id: String,
    pub url: String,
    pub title: String,
    pub source_tier: String,
    pub cluster_size: usize,
    pub raw_tokens: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub duplicates: Vec<DossierDuplicate>,
}

/// One compressed factual statement with mechanical `[S#]` attribution.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct DossierFact {
    pub text: String,
    pub sources: Vec<String>,
    pub score: f64,
    pub signals: Vec<String>,
    pub tokens: usize,
}

/// Deduplication and compression metrics for the dossier.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct DossierStats {
    pub input_documents: usize,
    pub unique_clusters: usize,
    pub duplicate_documents: usize,
    pub dedup_ratio: f64,
    pub total_sentences: usize,
    pub selected_facts: usize,
    pub deduplicated_sentences: usize,
    pub raw_tokens: usize,
    pub dossier_tokens: usize,
    pub token_savings_ratio: f64,
}

/// Complete Cross-Document Research Dossier output.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Dossier {
    pub schema_version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    pub max_tokens: usize,
    pub stats: DossierStats,
    pub sources: Vec<DossierSource>,
    pub facts: Vec<DossierFact>,
}

impl Dossier {
    /// Render the dossier as a single compact, cited Markdown document.
    pub fn to_markdown(&self) -> String {
        render_markdown(
            self.query.as_deref(),
            &self.stats,
            &self.sources,
            &self.facts,
        )
    }
}

/// Deterministically classify a URL's authority tier (`"primary"`, `"secondary"`,
/// or `"aggregator"`).
pub fn classify_source_tier(raw_url: &str) -> &'static str {
    let Ok(parsed) = Url::parse(raw_url.trim()) else {
        return "secondary";
    };
    let Some(host) = parsed.host_str() else {
        return "secondary";
    };
    let host = host.to_ascii_lowercase();

    if host.ends_with(".gov")
        || host.contains(".gov.")
        || host.ends_with(".go.jp")
        || host.ends_with(".edu")
        || host.contains(".ac.")
        || host.ends_with(".mil")
        || host.starts_with("docs.")
        || host.starts_with("developer.")
        || host.starts_with("spec.")
        || matches!(
            host.as_str(),
            "rfc-editor.org"
                | "www.rfc-editor.org"
                | "ietf.org"
                | "www.ietf.org"
                | "datatracker.ietf.org"
                | "w3.org"
                | "www.w3.org"
                | "arxiv.org"
                | "doi.org"
                | "github.com"
                | "gitlab.com"
                | "crates.io"
                | "docs.rs"
                | "rust-lang.org"
                | "www.rust-lang.org"
                | "doc.rust-lang.org"
                | "python.org"
                | "www.python.org"
                | "who.int"
                | "www.who.int"
                | "nih.gov"
                | "pubmed.ncbi.nlm.nih.gov"
                | "nature.com"
                | "www.nature.com"
                | "science.org"
                | "www.science.org"
                | "acm.org"
                | "dl.acm.org"
                | "ieee.org"
                | "ieeexplore.ieee.org"
                | "unicode.org"
                | "www.unicode.org"
        )
    {
        return "primary";
    }

    if host.starts_with("reprint.")
        || host.starts_with("mirror.")
        || host.starts_with("syndicate.")
        || host.starts_with("digest.")
        || matches!(
            host.as_str(),
            "news.ycombinator.com"
                | "reddit.com"
                | "www.reddit.com"
                | "old.reddit.com"
                | "medium.com"
                | "dev.to"
                | "qiita.com"
                | "zenn.dev"
                | "yahoo.com"
                | "news.yahoo.com"
                | "news.yahoo.co.jp"
                | "msn.com"
                | "www.msn.com"
                | "flipboard.com"
                | "smartnews.com"
                | "feedly.com"
                | "digg.com"
                | "slashdot.org"
                | "prnewswire.com"
                | "www.prnewswire.com"
                | "businesswire.com"
                | "www.businesswire.com"
                | "globenewswire.com"
                | "www.globenewswire.com"
                | "prtimes.jp"
        )
    {
        return "aggregator";
    }

    "secondary"
}

fn source_tier_rank(tier: &str) -> u8 {
    match tier {
        "primary" => 3,
        "secondary" => 2,
        "aggregator" => 1,
        _ => 2,
    }
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = FNV_OFFSET_BASIS;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3040..=0x309F // Hiragana
            | 0x30A0..=0x30FF // Katakana
            | 0x3400..=0x4DBF // CJK Ext A
            | 0x4E00..=0x9FFF // CJK Unified
            | 0xF900..=0xFAFF // CJK Compatibility
            | 0xAC00..=0xD7AF // Hangul
    )
}

fn is_katakana_char(ch: char) -> bool {
    matches!(ch as u32, 0x30A0..=0x30FF)
}

fn is_stopword(token: &str) -> bool {
    matches!(
        token,
        "the"
            | "and"
            | "for"
            | "that"
            | "with"
            | "from"
            | "this"
            | "are"
            | "was"
            | "were"
            | "have"
            | "has"
            | "had"
            | "been"
            | "will"
            | "would"
            | "could"
            | "should"
            | "into"
            | "over"
            | "about"
            | "after"
            | "before"
            | "their"
            | "there"
            | "these"
            | "those"
            | "which"
            | "while"
            | "where"
            | "when"
            | "what"
            | "also"
            | "more"
            | "than"
            | "then"
            | "they"
            | "them"
            | "your"
            | "ours"
            | "such"
            | "only"
            | "some"
            | "most"
            | "very"
            | "just"
            | "like"
            | "even"
            | "much"
            | "many"
            | "each"
            | "other"
            | "both"
            | "being"
            | "between"
            | "through"
            | "during"
            | "without"
            | "under"
            | "again"
            | "further"
            | "する"
            | "した"
            | "して"
            | "いる"
            | "ある"
            | "ない"
            | "なる"
            | "れる"
            | "られ"
            | "こと"
            | "もの"
            | "ため"
            | "よう"
            | "これ"
            | "それ"
            | "あれ"
            | "この"
            | "その"
            | "あの"
            | "から"
            | "まで"
            | "より"
            | "など"
            | "また"
            | "および"
            | "について"
    )
}

/// Extract deterministic normalized tokens supporting both Latin/space-separated
/// languages and CJK (character bigrams).
fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut latin_buf = String::new();
    let mut cjk_buf: Vec<char> = Vec::new();

    let flush_latin = |buf: &mut String, out: &mut Vec<String>| {
        if !buf.is_empty() {
            if buf.len() >= 2 || buf.chars().all(|c| c.is_ascii_digit()) {
                out.push(std::mem::take(buf));
            } else {
                buf.clear();
            }
        }
    };
    let flush_cjk = |buf: &mut Vec<char>, out: &mut Vec<String>| {
        if buf.len() >= 2 {
            for w in buf.windows(2) {
                let mut s = String::with_capacity(6);
                s.push(w[0]);
                s.push(w[1]);
                out.push(s);
            }
        } else if buf.len() == 1 {
            out.push(buf[0].to_string());
        }
        buf.clear();
    };

    for ch in text.chars() {
        if is_cjk_char(ch) {
            flush_latin(&mut latin_buf, &mut tokens);
            cjk_buf.push(ch);
        } else if ch.is_alphanumeric() {
            flush_cjk(&mut cjk_buf, &mut tokens);
            for lc in ch.to_lowercase() {
                latin_buf.push(lc);
            }
        } else {
            flush_latin(&mut latin_buf, &mut tokens);
            flush_cjk(&mut cjk_buf, &mut tokens);
        }
    }
    flush_latin(&mut latin_buf, &mut tokens);
    flush_cjk(&mut cjk_buf, &mut tokens);
    tokens
}

fn normalize_for_fingerprint(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_space = true;
    for ch in text.chars() {
        if ch.is_alphanumeric() || is_cjk_char(ch) {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            last_space = false;
        } else if !last_space {
            out.push(' ');
            last_space = true;
        }
    }
    out.trim().to_string()
}

fn build_shingles(tokens: &[String], k: usize) -> Vec<u64> {
    if tokens.is_empty() {
        return Vec::new();
    }
    let width = k.min(tokens.len()).max(1);
    let mut set = BTreeSet::new();
    for window in tokens.windows(width) {
        let mut buf = String::new();
        for (i, t) in window.iter().enumerate() {
            if i > 0 {
                buf.push('\x1f');
            }
            buf.push_str(t);
        }
        set.insert(fnv1a64(buf.as_bytes()));
    }
    set.into_iter().collect()
}

fn jaccard_sorted(a: &[u64], b: &[u64]) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 0.0;
    }
    let (mut i, mut j) = (0usize, 0usize);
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

/// 64-bit deterministic SimHash over token frequencies.
fn compute_simhash(tokens: &[String]) -> u64 {
    if tokens.is_empty() {
        return 0;
    }
    let mut weights = [0i64; 64];
    for token in tokens {
        let h = fnv1a64(token.as_bytes());
        let w = if is_stopword(token) { 1i64 } else { 3i64 };
        for (bit, slot) in weights.iter_mut().enumerate() {
            if ((h >> bit) & 1) == 1 {
                *slot += w;
            } else {
                *slot -= w;
            }
        }
    }
    let mut fp = 0u64;
    for (bit, &val) in weights.iter().enumerate() {
        if val >= 0 {
            fp |= 1u64 << bit;
        }
    }
    fp
}

fn simhash_similarity(a: u64, b: u64) -> (u32, f64) {
    let dist = (a ^ b).count_ones();
    (dist, 1.0 - (dist as f64 / 64.0))
}

fn sentence_containment(a: &BTreeSet<u64>, b: &BTreeSet<u64>) -> f64 {
    let denom = a.len().min(b.len());
    if denom < 2 {
        return 0.0;
    }
    let inter = a.intersection(b).count();
    inter as f64 / denom as f64
}

/// Segment extracted text into clean, self-contained sentences.
fn segment_sentences(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        // Strip leading markdown bullet / heading prefixes while keeping the prose.
        let cleaned = line
            .trim_start_matches('#')
            .trim_start_matches(['-', '*', '•', '>'])
            .trim();
        if cleaned.is_empty() {
            continue;
        }
        let chars: Vec<char> = cleaned.chars().collect();
        let mut start = 0usize;
        let mut i = 0usize;
        while i < chars.len() {
            let ch = chars[i];
            let is_jp_end = matches!(ch, '。' | '！' | '？');
            let is_en_end = matches!(ch, '.' | '!' | '?')
                && (i + 1 == chars.len()
                    || chars[i + 1].is_whitespace()
                    || matches!(chars[i + 1], '"' | '\'' | ')' | ']'))
                && !is_decimal_or_abbrev(&chars, i);
            if is_jp_end || is_en_end {
                let mut end = i + 1;
                while end < chars.len()
                    && matches!(chars[end], '"' | '\'' | ')' | ']' | '」' | '』')
                {
                    end += 1;
                }
                let slice: String = chars[start..end].iter().collect();
                push_clean_sentence(&mut out, &slice);
                start = end;
                while start < chars.len() && chars[start].is_whitespace() {
                    start += 1;
                }
                i = start;
                continue;
            }
            i += 1;
        }
        if start < chars.len() {
            let tail: String = chars[start..].iter().collect();
            push_clean_sentence(&mut out, &tail);
        }
    }
    out
}

fn is_decimal_or_abbrev(chars: &[char], idx: usize) -> bool {
    if chars[idx] != '.' {
        return false;
    }
    // Decimal number like `3.14` or version `v0.1.4`
    if idx > 0
        && idx + 1 < chars.len()
        && chars[idx - 1].is_ascii_digit()
        && chars[idx + 1].is_ascii_digit()
    {
        return true;
    }
    // Single-letter abbreviation like `U.S.` or `e.g.`
    if idx > 0 && chars[idx - 1].is_ascii_alphabetic() {
        let prev_is_boundary = idx == 1 || !chars[idx - 2].is_ascii_alphabetic();
        if prev_is_boundary {
            return true;
        }
    }
    // Common short abbreviations (`Dr.`, `Mr.`, `Ms.`, `vs.`, `No.`, `Inc.`, `Ltd.`, `Fig.`, `Sec.`)
    let mut word_start = idx;
    while word_start > 0 && chars[word_start - 1].is_ascii_alphabetic() {
        word_start -= 1;
    }
    if word_start < idx {
        let word: String = chars[word_start..idx]
            .iter()
            .map(|c| c.to_ascii_lowercase())
            .collect();
        if matches!(
            word.as_str(),
            "dr" | "mr"
                | "mrs"
                | "ms"
                | "prof"
                | "vs"
                | "etc"
                | "inc"
                | "ltd"
                | "fig"
                | "sec"
                | "no"
                | "approx"
                | "jan"
                | "feb"
                | "mar"
                | "apr"
                | "aug"
                | "sep"
                | "sept"
                | "oct"
                | "nov"
                | "dec"
        ) {
            return true;
        }
    }
    false
}

fn push_clean_sentence(out: &mut Vec<String>, raw: &str) {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let non_ws = collapsed.chars().filter(|c| !c.is_whitespace()).count();
    if non_ws < 16 {
        return;
    }
    let alnum = collapsed
        .chars()
        .filter(|c| c.is_alphanumeric() || is_cjk_char(*c))
        .count();
    if alnum < 10 {
        return;
    }
    out.push(collapsed);
}

struct PreparedDoc {
    index: usize,
    url: String,
    title: String,
    source_tier: String,
    raw_tokens: usize,
    body_hash: u64,
    shingles: Vec<u64>,
    simhash: u64,
    sentences: Vec<PreparedSentence>,
    sentence_fps: BTreeSet<u64>,
}

struct PreparedSentence {
    text: String,
    fingerprint: u64,
    tokens: Vec<String>,
    shingles: Vec<u64>,
    est_tokens: usize,
}

struct UnionFind {
    parent: Vec<usize>,
}

impl UnionFind {
    fn new(n: usize) -> Self {
        Self {
            parent: (0..n).collect(),
        }
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            let p = self.parent[x];
            self.parent[x] = self.parent[p];
            x = p;
        }
        x
    }

    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra != rb {
            if ra < rb {
                self.parent[rb] = ra;
            } else {
                self.parent[ra] = rb;
            }
        }
    }
}

fn pair_similarity(
    a: &PreparedDoc,
    b: &PreparedDoc,
    sim_threshold: f64,
) -> Option<(f64, &'static str)> {
    if a.body_hash == b.body_hash && a.body_hash != 0 {
        return Some((1.0, "exact"));
    }
    let jac = jaccard_sorted(&a.shingles, &b.shingles);
    if jac >= sim_threshold {
        return Some((round4(jac), "shingle_jaccard"));
    }
    let (hamming, sim_s) = simhash_similarity(a.simhash, b.simhash);
    if hamming <= 10 && jac >= 0.25 {
        return Some((round4(jac.max(sim_s)), "simhash"));
    }
    let cont = sentence_containment(&a.sentence_fps, &b.sentence_fps);
    if cont >= 0.55 {
        return Some((round4(cont), "sentence_overlap"));
    }
    None
}

fn has_number_signal(text: &str) -> (bool, bool) {
    let mut has_digit = false;
    let mut has_unit_or_currency = false;
    for ch in text.chars() {
        if ch.is_ascii_digit() {
            has_digit = true;
        }
        if matches!(ch, '%' | '$' | '€' | '£' | '¥' | '円' | '億' | '万' | '兆') {
            has_unit_or_currency = true;
        }
    }
    if !has_digit {
        return (false, false);
    }
    let lower = text.to_ascii_lowercase();
    if !has_unit_or_currency {
        for unit in [
            "ms", "sec", "gb", "mb", "tb", "kb", "ghz", "mhz", "tok", "tokens", "bps", "fps",
            "usd", "eur", "jpy", "billion", "million", "percent", "ドル",
        ] {
            if lower.contains(unit) {
                has_unit_or_currency = true;
                break;
            }
        }
    }
    (has_digit, has_unit_or_currency)
}

fn has_date_signal(text: &str) -> bool {
    let bytes = text.as_bytes();
    // 4-digit year 1900..=2099
    if bytes.len() >= 4 {
        for i in 0..=bytes.len() - 4 {
            if bytes[i..i + 4].iter().all(|b| b.is_ascii_digit()) {
                let left_ok = i == 0 || !bytes[i - 1].is_ascii_digit();
                let right_ok = i + 4 == bytes.len() || !bytes[i + 4].is_ascii_digit();
                if left_ok && right_ok {
                    if let Ok(year_str) = std::str::from_utf8(&bytes[i..i + 4]) {
                        if let Ok(year) = year_str.parse::<u16>() {
                            if (1970..=2099).contains(&year) {
                                return true;
                            }
                        }
                    }
                }
            }
        }
    }
    // Japanese date markers near digits (e.g. 2026年, 12月, 11日)
    if (text.contains('年') || text.contains('月') || text.contains('日'))
        && text.chars().any(|c| c.is_ascii_digit())
    {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    for marker in [
        "january",
        "february",
        "march",
        "april",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
        "q1 ",
        "q2 ",
        "q3 ",
        "q4 ",
    ] {
        if lower.contains(marker) {
            return true;
        }
    }
    false
}

fn has_entity_signal(text: &str) -> bool {
    let mut words = text.split_whitespace();
    let _first = words.next(); // skip sentence-initial capitalization
    for raw in words {
        let trimmed = raw.trim_matches(|c: char| !c.is_alphanumeric());
        if trimmed.len() >= 2 {
            let mut chars = trimmed.chars();
            if let Some(first_ch) = chars.next() {
                // Mid-sentence capitalized proper noun or ALL-CAPS acronym
                if first_ch.is_ascii_uppercase() && chars.clone().any(|c| c.is_ascii_alphabetic()) {
                    return true;
                }
                // Version string like v1.2 or v0.1.4
                if (first_ch == 'v' || first_ch == 'V')
                    && chars.next().is_some_and(|c| c.is_ascii_digit())
                {
                    return true;
                }
            }
        }
    }
    // Katakana sequence of length >= 3 (common Japanese proper nouns / technical terms)
    let mut kata_run = 0usize;
    for ch in text.chars() {
        if is_katakana_char(ch) {
            kata_run += 1;
            if kata_run >= 3 {
                return true;
            }
        } else {
            kata_run = 0;
        }
    }
    false
}

fn has_quote_signal(text: &str) -> bool {
    text.contains('"')
        || text.contains('「')
        || text.contains('『')
        || text.contains("announced")
        || text.contains("reported")
        || text.contains("measured")
        || text.contains("benchmark")
        || text.contains("発表")
        || text.contains("報告")
}

struct CandidateSentence {
    cluster_idx: usize,
    sent_idx: usize,
    text: String,
    fingerprint: u64,
    shingles: Vec<u64>,
    score: f64,
    signals: Vec<String>,
    tokens: usize,
}

fn render_markdown(
    query: Option<&str>,
    stats: &DossierStats,
    sources: &[DossierSource],
    facts: &[DossierFact],
) -> String {
    let mut out = String::new();
    match query.map(str::trim).filter(|q| !q.is_empty()) {
        Some(q) => out.push_str(&format!("# Research Dossier: {q}\n\n")),
        None => out.push_str("# Research Dossier\n\n"),
    }
    out.push_str(&format!(
        "Sources: {} unique ({} duplicate{} collapsed from {} docs) | Facts: {} ({} dup sentences merged) | Tokens: ~{} / {} raw ({:.1}% saved)\n\n",
        stats.unique_clusters,
        stats.duplicate_documents,
        if stats.duplicate_documents == 1 { "" } else { "s" },
        stats.input_documents,
        stats.selected_facts,
        stats.deduplicated_sentences,
        stats.dossier_tokens,
        stats.raw_tokens,
        stats.token_savings_ratio * 100.0
    ));

    out.push_str("## Key Findings\n\n");
    if facts.is_empty() {
        out.push_str("_No extractable facts within the configured token budget._\n\n");
    } else {
        for fact in facts {
            let cites: String = fact.sources.iter().map(|s| format!("[{s}]")).collect();
            out.push_str(&format!("- {} {}\n", fact.text, cites));
        }
        out.push('\n');
    }

    out.push_str("## Sources\n\n");
    for src in sources {
        let dup_note = if src.duplicates.is_empty() {
            String::new()
        } else {
            format!(
                "; +{} duplicate{}",
                src.duplicates.len(),
                if src.duplicates.len() == 1 { "" } else { "s" }
            )
        };
        out.push_str(&format!(
            "- [{}] {} — {} (tier: {}{})\n",
            src.id, src.title, src.url, src.source_tier, dup_note
        ));
    }
    out
}

/// Build a compressed, deduplicated, mechanically cited Cross-Document Dossier
/// from extracted pages without invoking any LLM.
pub fn build_dossier(inputs: &[DossierInput], options: &DossierOptions) -> Dossier {
    let sim_threshold = options.similarity_threshold.clamp(0.05, 1.0);
    let sent_dedup_threshold = options.sentence_dedup_threshold.clamp(0.1, 1.0);
    let max_tokens = options.max_tokens.max(64);
    let query_terms = options
        .query
        .as_deref()
        .map(parse_query_terms)
        .unwrap_or_default();

    // 1. Prepare documents deterministically.
    let prepared: Vec<PreparedDoc> = inputs
        .iter()
        .enumerate()
        .map(|(index, input)| {
            let raw_tokens = estimate_tokens(&input.text);
            let norm_body = normalize_for_fingerprint(&input.text);
            let body_hash = if norm_body.is_empty() {
                0
            } else {
                fnv1a64(norm_body.as_bytes())
            };
            let doc_tokens = tokenize(&input.text);
            let shingles = build_shingles(&doc_tokens, 3);
            let simhash = compute_simhash(&doc_tokens);
            let raw_sentences = segment_sentences(&input.text);
            let mut sentences = Vec::with_capacity(raw_sentences.len());
            let mut sentence_fps = BTreeSet::new();
            for s in raw_sentences {
                let norm = normalize_for_fingerprint(&s);
                let fp = fnv1a64(norm.as_bytes());
                // Deduplicate identical sentences within the same document.
                if !sentence_fps.insert(fp) {
                    continue;
                }
                let toks = tokenize(&s);
                let sh = build_shingles(&toks, 2);
                let est = estimate_tokens(&s) + 3; // bullet + citation overhead
                sentences.push(PreparedSentence {
                    text: s,
                    fingerprint: fp,
                    tokens: toks,
                    shingles: sh,
                    est_tokens: est,
                });
            }
            let source_tier = input
                .source_tier
                .clone()
                .unwrap_or_else(|| classify_source_tier(&input.url).to_string());
            let title = input
                .title
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| input.url.clone());
            PreparedDoc {
                index,
                url: input.url.clone(),
                title,
                source_tier,
                raw_tokens,
                body_hash,
                shingles,
                simhash,
                sentences,
                sentence_fps,
            }
        })
        .collect();

    let raw_tokens_total: usize = prepared.iter().map(|d| d.raw_tokens).sum();

    // 2. Cluster duplicate / reprinted documents via union-find.
    let n = prepared.len();
    let mut uf = UnionFind::new(n);
    let mut pair_matches: BTreeMap<(usize, usize), (f64, &'static str)> = BTreeMap::new();
    for i in 0..n {
        for j in (i + 1)..n {
            if let Some(m) = pair_similarity(&prepared[i], &prepared[j], sim_threshold) {
                uf.union(i, j);
                pair_matches.insert((i, j), m);
            }
        }
    }

    let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for i in 0..n {
        let root = uf.find(i);
        groups.entry(root).or_default().push(i);
    }

    // Order clusters by their earliest input index.
    let mut cluster_members: Vec<Vec<usize>> = groups.into_values().collect();
    cluster_members.sort_by_key(|m| m[0]);

    // Elect representative for each cluster and record collapsed duplicates.
    let mut sources: Vec<DossierSource> = Vec::with_capacity(cluster_members.len());
    let mut rep_doc_indices: Vec<usize> = Vec::with_capacity(cluster_members.len());

    for (cluster_idx, members) in cluster_members.iter().enumerate() {
        let rep_idx = *members
            .iter()
            .max_by(|&&a, &&b| {
                let da = &prepared[a];
                let db = &prepared[b];
                source_tier_rank(&da.source_tier)
                    .cmp(&source_tier_rank(&db.source_tier))
                    .then_with(|| da.sentences.len().cmp(&db.sentences.len()))
                    .then_with(|| da.raw_tokens.cmp(&db.raw_tokens))
                    // Earlier input index wins ties -> reverse order for max_by.
                    .then_with(|| db.index.cmp(&da.index))
            })
            .expect("cluster is non-empty");

        rep_doc_indices.push(rep_idx);
        let rep = &prepared[rep_idx];
        let mut duplicates = Vec::new();
        for &m_idx in members {
            if m_idx == rep_idx {
                continue;
            }
            let dup = &prepared[m_idx];
            let key = if rep_idx < m_idx {
                (rep_idx, m_idx)
            } else {
                (m_idx, rep_idx)
            };
            let (sim, reason) = pair_matches.get(&key).copied().unwrap_or_else(|| {
                let jac = round4(jaccard_sorted(&rep.shingles, &dup.shingles));
                (jac, "transitive_cluster")
            });
            duplicates.push(DossierDuplicate {
                url: dup.url.clone(),
                title: if dup.title != dup.url {
                    Some(dup.title.clone())
                } else {
                    None
                },
                similarity: sim,
                reason: reason.to_string(),
            });
        }

        sources.push(DossierSource {
            id: format!("S{}", cluster_idx + 1),
            url: rep.url.clone(),
            title: rep.title.clone(),
            source_tier: rep.source_tier.clone(),
            cluster_size: members.len(),
            raw_tokens: rep.raw_tokens,
            duplicates,
        });
    }

    // 3. Compute corpus-wide IDF across unique cluster representatives.
    let mut doc_freq: BTreeMap<String, usize> = BTreeMap::new();
    let num_clusters = rep_doc_indices.len();
    for &rep_idx in &rep_doc_indices {
        let mut seen = BTreeSet::new();
        for sent in &prepared[rep_idx].sentences {
            for tok in &sent.tokens {
                if !is_stopword(tok) {
                    seen.insert(tok.clone());
                }
            }
        }
        for tok in seen {
            *doc_freq.entry(tok).or_insert(0) += 1;
        }
    }

    let idf = |tok: &str| -> f64 {
        let df = *doc_freq.get(tok).unwrap_or(&0) as f64;
        ((num_clusters as f64 + 1.0) / (df + 1.0)).ln() + 1.0
    };

    // 4. Score every sentence from each cluster representative.
    let mut total_sentences = 0usize;
    let mut candidates: Vec<CandidateSentence> = Vec::new();
    for (cluster_idx, &rep_idx) in rep_doc_indices.iter().enumerate() {
        let rep = &prepared[rep_idx];
        total_sentences += rep.sentences.len();
        for (sent_idx, sent) in rep.sentences.iter().enumerate() {
            let mut uniq_idfs: Vec<f64> = sent
                .tokens
                .iter()
                .filter(|t| !is_stopword(t))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .map(|t| idf(t))
                .collect();
            uniq_idfs.sort_by(|a, b| b.total_cmp(a));
            let top_k = uniq_idfs.len().min(8);
            let idf_score = if top_k == 0 {
                0.0
            } else {
                uniq_idfs[..top_k].iter().sum::<f64>() / top_k as f64
            };

            let mut score = idf_score * 1.4;
            let mut signals = Vec::new();

            let (has_num, has_unit) = has_number_signal(&sent.text);
            if has_num {
                score += if has_unit { 2.8 } else { 2.1 };
                signals.push("number".to_string());
            }
            if has_date_signal(&sent.text) {
                score += 1.4;
                signals.push("date".to_string());
            }
            if has_entity_signal(&sent.text) {
                score += 1.2;
                signals.push("entity".to_string());
            }
            if has_quote_signal(&sent.text) {
                score += 0.8;
                signals.push("quote".to_string());
            }
            if !query_terms.is_empty() {
                let lower = sent.text.to_lowercase();
                let matched = query_terms
                    .iter()
                    .filter(|term| lower.contains(term.as_str()))
                    .count();
                if matched > 0 {
                    let coverage = matched as f64 / query_terms.len() as f64;
                    score += 3.5 * coverage;
                    signals.push("query".to_string());
                }
            }

            // Mild lead-position preference.
            score += 0.6 / (1.0 + sent_idx as f64 * 0.25);

            // Length sanity multiplier (prefer concise, dense sentences).
            let char_len = sent.text.chars().count();
            let len_mult = if (40..=320).contains(&char_len) {
                1.0
            } else if char_len < 40 {
                0.85
            } else {
                0.82
            };
            score = round4(score * len_mult);

            candidates.push(CandidateSentence {
                cluster_idx,
                sent_idx,
                text: sent.text.clone(),
                fingerprint: sent.fingerprint,
                shingles: sent.shingles.clone(),
                score,
                signals,
                tokens: sent.est_tokens,
            });
        }
    }

    // 5. Compute token budget available for facts (accounting for header + sources).
    let scaffold_tokens = estimate_tokens(&render_markdown(
        options.query.as_deref(),
        &DossierStats {
            input_documents: n,
            unique_clusters: sources.len(),
            duplicate_documents: n.saturating_sub(sources.len()),
            dedup_ratio: 0.0,
            total_sentences,
            selected_facts: 0,
            deduplicated_sentences: 0,
            raw_tokens: raw_tokens_total,
            dossier_tokens: 0,
            token_savings_ratio: 0.0,
        },
        &sources,
        &[],
    ));
    let fact_budget = max_tokens.saturating_sub(scaffold_tokens);

    // 6. Two-pass coverage-first greedy selection with cross-cluster sentence dedup.
    struct Selected {
        cluster_idx: usize,
        sent_idx: usize,
        text: String,
        fingerprint: u64,
        shingles: Vec<u64>,
        score: f64,
        signals: Vec<String>,
        tokens: usize,
        source_indices: BTreeSet<usize>,
    }

    let mut selected: Vec<Selected> = Vec::new();
    let mut used_fact_tokens = 0usize;
    let mut deduplicated_sentences = 0usize;
    let mut consumed = vec![false; candidates.len()];

    let try_add = |cand: &CandidateSentence,
                   selected: &mut Vec<Selected>,
                   used_fact_tokens: &mut usize,
                   deduplicated_sentences: &mut usize|
     -> bool {
        // Check against already-selected facts for cross-cluster near-duplicates.
        for existing in selected.iter_mut() {
            let is_dup = existing.fingerprint == cand.fingerprint
                || jaccard_sorted(&existing.shingles, &cand.shingles) >= sent_dedup_threshold;
            if is_dup {
                existing.source_indices.insert(cand.cluster_idx);
                *deduplicated_sentences += 1;
                return false;
            }
        }
        if *used_fact_tokens + cand.tokens > fact_budget {
            return false;
        }
        *used_fact_tokens += cand.tokens;
        let mut source_indices = BTreeSet::new();
        source_indices.insert(cand.cluster_idx);
        selected.push(Selected {
            cluster_idx: cand.cluster_idx,
            sent_idx: cand.sent_idx,
            text: cand.text.clone(),
            fingerprint: cand.fingerprint,
            shingles: cand.shingles.clone(),
            score: cand.score,
            signals: cand.signals.clone(),
            tokens: cand.tokens,
            source_indices,
        });
        true
    };

    // Pass 1: best single sentence per cluster, ordered by top score desc.
    let mut best_per_cluster: Vec<(usize, usize)> = Vec::new();
    for c_idx in 0..num_clusters {
        if let Some((cand_idx, _)) = candidates
            .iter()
            .enumerate()
            .filter(|(_, c)| c.cluster_idx == c_idx)
            .max_by(|(_, a), (_, b)| {
                a.score
                    .total_cmp(&b.score)
                    .then_with(|| b.sent_idx.cmp(&a.sent_idx))
            })
        {
            best_per_cluster.push((c_idx, cand_idx));
        }
    }
    best_per_cluster.sort_by(|&(ca, ia), &(cb, ib)| {
        candidates[ib]
            .score
            .total_cmp(&candidates[ia].score)
            .then_with(|| ca.cmp(&cb))
    });
    for (_, cand_idx) in best_per_cluster {
        consumed[cand_idx] = true;
        try_add(
            &candidates[cand_idx],
            &mut selected,
            &mut used_fact_tokens,
            &mut deduplicated_sentences,
        );
    }

    // Pass 2: fill remaining token budget greedily by global score.
    let mut remaining: Vec<usize> = (0..candidates.len()).filter(|&i| !consumed[i]).collect();
    remaining.sort_by(|&a, &b| {
        candidates[b]
            .score
            .total_cmp(&candidates[a].score)
            .then_with(|| candidates[a].cluster_idx.cmp(&candidates[b].cluster_idx))
            .then_with(|| candidates[a].sent_idx.cmp(&candidates[b].sent_idx))
    });
    for cand_idx in remaining {
        try_add(
            &candidates[cand_idx],
            &mut selected,
            &mut used_fact_tokens,
            &mut deduplicated_sentences,
        );
    }

    // Order selected facts cleanly by cluster and original sentence order.
    selected.sort_by_key(|s| (s.cluster_idx, s.sent_idx));

    let facts: Vec<DossierFact> = selected
        .into_iter()
        .map(|s| DossierFact {
            text: s.text,
            sources: s
                .source_indices
                .into_iter()
                .map(|idx| format!("S{}", idx + 1))
                .collect(),
            score: s.score,
            signals: s.signals,
            tokens: s.tokens,
        })
        .collect();

    let duplicate_documents = n.saturating_sub(sources.len());
    let dedup_ratio = if n == 0 {
        0.0
    } else {
        round4(duplicate_documents as f64 / n as f64)
    };

    let mut stats = DossierStats {
        input_documents: n,
        unique_clusters: sources.len(),
        duplicate_documents,
        dedup_ratio,
        total_sentences,
        selected_facts: facts.len(),
        deduplicated_sentences,
        raw_tokens: raw_tokens_total,
        dossier_tokens: 0,
        token_savings_ratio: 0.0,
    };

    let md = render_markdown(options.query.as_deref(), &stats, &sources, &facts);
    stats.dossier_tokens = estimate_tokens(&md);
    stats.token_savings_ratio = if raw_tokens_total == 0 {
        0.0
    } else {
        round4((1.0 - (stats.dossier_tokens as f64 / raw_tokens_total as f64)).clamp(0.0, 1.0))
    };

    Dossier {
        schema_version: 1,
        query: options.query.clone(),
        max_tokens,
        stats,
        sources,
        facts,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(url: &str, title: &str, text: &str) -> DossierInput {
        DossierInput {
            url: url.to_string(),
            title: Some(title.to_string()),
            text: text.to_string(),
            source_tier: None,
        }
    }

    #[test]
    fn clusters_exact_and_near_duplicate_reprints_and_elects_primary_source() {
        let base_body = "\
RustScrapling v0.1.4 reduced median fetch latency by 42% across 50 benchmark domains in December 2026. \
The new adaptive relocation engine achieved 96.8% recall with zero LLM calls during HTML parsing. \
Memory consumption stayed below 120 MB even when fetching 32 concurrent HTTP/2 streams on Linux.";

        let reprinted_body = "\
RustScrapling v0.1.4 reduced median fetch latency by 42% across 50 benchmark domains in December 2026. \
The new adaptive relocation engine achieved 96.8% recall with zero LLM calls during HTML parsing. \
Memory consumption stayed below 120 MB even when fetching 32 concurrent HTTP/2 streams on Linux. \
Subscribe to our daily newsletter for more curated developer digests.";

        let distinct_body = "\
QUIC transport adoption reached 38% of global web traffic according to the 2026 IETF telemetry report. \
Zero-RTT handshakes cut mobile connection setup times by 115 ms on high-latency cellular links.";

        let inputs = vec![
            // Aggregator appears first in input order, primary appears second.
            doc(
                "https://news.yahoo.com/reprint/rustscrapling-release",
                "Syndicated Release Digest",
                reprinted_body,
            ),
            doc(
                "https://github.com/iiinno/RustScrapling/releases/tag/v0.1.4",
                "RustScrapling v0.1.4 Release Notes",
                base_body,
            ),
            doc(
                "https://mirror.example.org/rustscrapling-copy",
                "Mirror Copy",
                base_body,
            ),
            doc(
                "https://datatracker.ietf.org/doc/quic-telemetry-2026",
                "IETF QUIC Telemetry 2026",
                distinct_body,
            ),
        ];

        let dossier = build_dossier(&inputs, &DossierOptions::default());
        assert_eq!(dossier.stats.input_documents, 4);
        assert_eq!(dossier.stats.unique_clusters, 2);
        assert_eq!(dossier.stats.duplicate_documents, 2);
        assert!(dossier.stats.dedup_ratio >= 0.49);

        // Cluster 1 must elect the primary GitHub source over the earlier Yahoo aggregator.
        assert_eq!(dossier.sources[0].id, "S1");
        assert_eq!(
            dossier.sources[0].url,
            "https://github.com/iiinno/RustScrapling/releases/tag/v0.1.4"
        );
        assert_eq!(dossier.sources[0].source_tier, "primary");
        assert_eq!(dossier.sources[0].cluster_size, 3);
        assert_eq!(dossier.sources[0].duplicates.len(), 2);

        // Cluster 2 is the distinct IETF report.
        assert_eq!(dossier.sources[1].id, "S2");
        assert_eq!(dossier.sources[1].source_tier, "primary");
        assert_eq!(dossier.sources[1].cluster_size, 1);

        let md = dossier.to_markdown();
        assert!(md.contains("[S1]"));
        assert!(md.contains("[S2]"));
        assert!(md.contains("42%"));
        assert!(md.contains("115 ms"));
    }

    #[test]
    fn prioritizes_numeric_date_and_entity_facts_within_strict_token_budget() {
        let domains = [
            "storage subsystem compaction and durability workflows",
            "distributed consensus state machine replication design",
            "browser rendering pipeline layout invalidation heuristics",
            "cryptographic handshake negotiation and cipher selection",
            "container image layering and filesystem overlay caching",
            "compiler register allocation and instruction scheduling",
            "telemetry ingestion pipelines and structured log indexing",
            "edge routing tables and regional failover coordination",
            "embedded firmware updates and flash wear leveling strategies",
            "graph query planning and materialized view maintenance",
        ];
        let mut inputs = Vec::new();
        for (i, topic_prose) in domains.iter().enumerate() {
            let filler = format!(
                "This introductory overview explores {topic_prose} in general qualitative terms without citing concrete measurements or timelines. \
                 Engineers often discuss tradeoffs around {topic_prose} during architecture reviews and long-term roadmap planning sessions. \
                 Teams studying {topic_prose} generally evaluate maintainability, operational clarity, and developer ergonomics over time."
            );
            let fact = format!(
                "Benchmark #{i} recorded throughput of {} req/s on 2026-11-{:02} using RustScrapling v0.1.4 with {}% lower CPU usage.",
                1_200 + i * 150,
                10 + i,
                30 + i
            );
            inputs.push(doc(
                &format!("https://docs.example{i}.org/bench-{i}"),
                &format!("Benchmark Report {i}"),
                &format!("{filler}\n{fact}"),
            ));
        }

        let opts = DossierOptions {
            max_tokens: 600,
            query: None,
            ..DossierOptions::default()
        };
        let dossier = build_dossier(&inputs, &opts);

        assert_eq!(dossier.stats.unique_clusters, 10);
        assert!(
            dossier.stats.dossier_tokens <= opts.max_tokens + 40,
            "dossier_tokens={} exceeded max_tokens={}",
            dossier.stats.dossier_tokens,
            opts.max_tokens
        );
        assert!(
            dossier.stats.token_savings_ratio > 0.50,
            "expected >50% token savings, got {:?}",
            dossier.stats
        );
        // Every selected fact should carry numeric/date/entity signals rather than pure filler.
        assert!(!dossier.facts.is_empty());
        assert!(
            dossier
                .facts
                .iter()
                .all(|f| f.signals.iter().any(|s| s == "number" || s == "date")),
            "expected factual sentences to outrank filler: {:?}",
            dossier.facts
        );
    }

    #[test]
    fn merges_corroborating_citations_for_shared_sentences_across_distinct_clusters() {
        let shared_quote = "The consortium confirmed a $2.4 billion investment on 2026-10-15 for 3nm wafer capacity in Kumamoto.";
        let doc_a = format!(
            "{shared_quote} Local power grid upgrades will add 450 MW of transmission headroom by Q3 2027."
        );
        let doc_b = format!(
            "Supply chain analysts expect equipment deliveries to begin in early 2027 across Kyushu. {shared_quote}"
        );

        let inputs = vec![
            doc("https://docs.alpha.org/press", "Alpha Press", &doc_a),
            doc(
                "https://beta-news.example.com/analysis",
                "Beta Analysis",
                &doc_b,
            ),
        ];

        let dossier = build_dossier(&inputs, &DossierOptions::default());
        assert_eq!(dossier.stats.unique_clusters, 2);
        assert!(dossier.stats.deduplicated_sentences >= 1);

        let shared_fact = dossier
            .facts
            .iter()
            .find(|f| f.text.contains("$2.4 billion"))
            .expect("shared fact present");
        assert_eq!(
            shared_fact.sources,
            vec!["S1".to_string(), "S2".to_string()]
        );
        assert!(dossier.to_markdown().contains("[S1][S2]"));
    }

    #[test]
    fn handles_japanese_articles_and_is_100_percent_deterministic() {
        let jp_original = "\
2026年12月10日、国内研究チームはRust製クローラーの並列取得性能を従来比3.4倍に高速化したと発表した。\
メモリ使用量は最大50ページ同時処理時でも180MB未満に抑えられ、トークン削減率は78%に達した。\
この手法はLLMを一切呼び出さず、決定論的なフィンガープリントとIDF重み付けのみで動作する。";
        let jp_reprint = "\
2026年12月10日、国内研究チームはRust製クローラーの並列取得性能を従来比3.4倍に高速化したと発表した。\
メモリ使用量は最大50ページ同時処理時でも180MB未満に抑えられ、トークン削減率は78%に達した。\
転載元まとめサイトの最新ニュースもあわせてご覧ください。";
        let jp_other = "\
総務省の2026年通信白書によると、国内のIPv6トラフィック比率は62%を超え、前年比で9ポイント上昇した。\
エッジキャッシュの普及により平均応答時間は48msまで短縮された。";

        let inputs = vec![
            doc("https://prtimes.jp/reprint/1", "転載ニュース", jp_reprint),
            doc(
                "https://www.nii.ac.jp/news/2026/crawler",
                "国立情報学研究所発表",
                jp_original,
            ),
            doc(
                "https://www.soumu.go.jp/whitepaper/2026",
                "総務省通信白書2026",
                jp_other,
            ),
        ];

        let opts = DossierOptions {
            max_tokens: 1_200,
            query: Some("並列取得 トークン".to_string()),
            ..DossierOptions::default()
        };
        let run1 = build_dossier(&inputs, &opts);
        let run2 = build_dossier(&inputs, &opts);
        assert_eq!(run1, run2, "dossier output must be strictly deterministic");
        assert_eq!(run1.stats.unique_clusters, 2);
        assert_eq!(run1.stats.duplicate_documents, 1);
        assert_eq!(run1.sources[0].source_tier, "primary");
        assert!(run1.sources[0].url.contains("nii.ac.jp"));
        assert!(run1.to_markdown().contains("3.4倍"));
        assert!(run1.to_markdown().contains("62%"));
    }
}
