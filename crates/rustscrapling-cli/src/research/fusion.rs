//! Query-Adaptive Evidence Fusion (TMM-normalized convex combination avoiding
//! the "Weakest Link" pitfall) and $O(kN)$ Maximal Marginal Relevance (MMR)
//! diversity selection for `rustscrapling research`.
//!
//! - [`classify_query`]: microsecond zero-regex query profiler measuring token
//!   count, identifier/code/number ratio, and CJK vs ASCII composition to select
//!   a query-adaptive lexical weight `alpha`.
//! - [`select_query_adaptive_mmr_urls`]: fuses search-engine reciprocal rank
//!   score with local multi-field BM25F (`title`, `snippet`, `url_path`) using
//!   Theoretical Min-Max (TMM) normalization (`alpha * lex_tmm + (1 - alpha) * rank_tmm`),
//!   preserves primary-source authority and SEO/mirror suppression, and applies
//!   incremental $O(kN)$ MMR (`lambda = 0.7`, char-trigram + 64-bit SimHash
//!   similarity) with per-host caps.

use std::collections::{HashMap, HashSet};

use rustscrapling_extract::{classify_primary_source_tier, classify_url_tier, PrimarySourceTier};
use rustscrapling_spider::{compute_simhash, hamming_distance};

use super::url_select::{
    canonical_authority_boost, canonicalize_url, extract_canonical_work_key, host_from_canonical,
    host_of_url, is_mirror_or_aggregator_host, is_seo_farm_host, looks_like_seo_listicle_title,
    AuthorityUrlInput, RankedUrlSelection,
};

/// Coarse query regime inferred in microseconds from surface features.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueryKind {
    /// Short keyword or identifier/code/version query (`alpha ~ 0.70`).
    ShortIdentifier,
    /// Intermediate length or mixed query (`0.35 < alpha < 0.70`).
    Balanced,
    /// Long natural-language question (`alpha ~ 0.35`).
    LongNaturalLanguage,
}

/// Surface profile of a research query used to adapt lexical vs rank fusion.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QueryProfile {
    pub token_count: usize,
    pub identifier_ratio: f64,
    pub cjk_ratio: f64,
    pub is_cjk: bool,
    pub kind: QueryKind,
    /// Convex combination weight on lexical BM25F (`alpha * lex + (1 - alpha) * rank`).
    pub alpha: f64,
}

/// Configuration for [`select_query_adaptive_mmr_urls`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FusionMmrConfig {
    pub limit: usize,
    pub max_per_host: usize,
    /// MMR relevance/diversity trade-off (`lambda * rel - (1 - lambda) * max_sim`).
    pub mmr_lambda: f64,
    /// Weight on primary-source authority prior relative to fused relevance.
    pub authority_weight: f64,
    /// Progressive penalty per already-selected URL from the same host.
    pub host_repeat_penalty: f64,
    /// Penalize SEO farms, mirrors, and listicle titles.
    pub enable_seo_penalty: bool,
    /// Optional explicit override for `alpha` (if `None`, uses query-adaptive `alpha`).
    pub alpha_override: Option<f64>,
}

impl Default for FusionMmrConfig {
    fn default() -> Self {
        Self {
            limit: 8,
            max_per_host: 2,
            mmr_lambda: 0.70,
            authority_weight: 0.25,
            host_repeat_penalty: 0.14,
            enable_seo_penalty: true,
            alpha_override: None,
        }
    }
}

#[inline]
fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3040..=0x30FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0xAC00..=0xD7AF
    )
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
fn is_identifier_like_token(tok: &str) -> bool {
    if tok.is_empty() {
        return false;
    }
    let bytes = tok.as_bytes();
    let has_digit = bytes.iter().any(u8::is_ascii_digit);
    let has_alpha = bytes.iter().any(u8::is_ascii_alphabetic);
    let has_upper = bytes.iter().any(u8::is_ascii_uppercase);
    let has_lower = bytes.iter().any(u8::is_ascii_lowercase);
    let has_code_punct = bytes
        .iter()
        .any(|&b| matches!(b, b'_' | b':' | b'.' | b'/' | b'-'));

    // Pure numeric / year / port / error number or alphanumeric code (e.g. RFC9114, E0382, v1.82, CVE-2024-1234)
    if has_digit && (has_alpha || has_code_punct || bytes.len() >= 3) {
        return true;
    }
    // snake_case, Rust path `foo::bar`, dotted symbol `tokio.rs`, kebab-identifier with code punct
    if has_alpha && bytes.iter().any(|&b| matches!(b, b'_' | b':')) {
        return true;
    }
    // camelCase / PascalCase internal transition (e.g. `RustScrapling`, `SimHash`, `fetchOne`)
    if has_upper && has_lower {
        for w in bytes.windows(2) {
            if w[0].is_ascii_lowercase() && w[1].is_ascii_uppercase() {
                return true;
            }
        }
    }
    // All-uppercase acronym >= 2 chars (e.g. `MMR`, `HTTP`, `API`, `BM25`)
    bytes.len() >= 2
        && has_upper
        && !has_lower
        && bytes
            .iter()
            .all(|&b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// Classify query characteristics in microseconds to choose an optimal convex
/// fusion weight `alpha` (`alpha * lex_tmm + (1 - alpha) * rank_tmm`).
pub fn classify_query(query: &str) -> QueryProfile {
    let mut non_ws_chars = 0usize;
    let mut cjk_chars = 0usize;
    for ch in query.chars() {
        if !ch.is_whitespace() {
            non_ws_chars += 1;
            if is_cjk_char(ch) {
                cjk_chars += 1;
            }
        }
    }
    let cjk_ratio = if non_ws_chars == 0 {
        0.0
    } else {
        cjk_chars as f64 / non_ws_chars as f64
    };
    let is_cjk = cjk_ratio >= 0.25;

    let mut token_count = 0usize;
    let mut identifier_tokens = 0usize;

    for raw_piece in query.split_whitespace() {
        let trimmed = raw_piece
            .trim_matches(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | ':' | '-' | '.'));
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.is_ascii() {
            token_count += 1;
            if is_identifier_like_token(trimmed) {
                identifier_tokens += 1;
            }
        } else {
            // Segment mixed CJK / ASCII pieces into approximate word units so
            // unspaced Japanese queries estimate token length accurately.
            let mut ascii_start: Option<usize> = None;
            let mut cjk_run = 0usize;
            for (idx, ch) in trimmed.char_indices() {
                if is_cjk_char(ch) {
                    if let Some(start) = ascii_start.take() {
                        let seg = &trimmed[start..idx];
                        if !seg.is_empty() {
                            token_count += 1;
                            if is_identifier_like_token(seg) {
                                identifier_tokens += 1;
                            }
                        }
                    }
                    cjk_run += 1;
                } else if ch.is_ascii_alphanumeric() || matches!(ch, '_' | ':' | '-' | '.') {
                    if cjk_run > 0 {
                        token_count += cjk_run.div_ceil(3);
                        cjk_run = 0;
                    }
                    if ascii_start.is_none() {
                        ascii_start = Some(idx);
                    }
                } else {
                    if let Some(start) = ascii_start.take() {
                        let seg = &trimmed[start..idx];
                        if !seg.is_empty() {
                            token_count += 1;
                            if is_identifier_like_token(seg) {
                                identifier_tokens += 1;
                            }
                        }
                    }
                    if cjk_run > 0 {
                        token_count += cjk_run.div_ceil(3);
                        cjk_run = 0;
                    }
                }
            }
            if let Some(start) = ascii_start {
                let seg = &trimmed[start..];
                if !seg.is_empty() {
                    token_count += 1;
                    if is_identifier_like_token(seg) {
                        identifier_tokens += 1;
                    }
                }
            }
            if cjk_run > 0 {
                token_count += cjk_run.div_ceil(3);
            }
        }
    }

    let identifier_ratio = if token_count == 0 {
        0.0
    } else {
        identifier_tokens as f64 / token_count as f64
    };

    // Short or identifier-heavy queries strongly favor lexical BM25F (`alpha ~ 0.70`),
    // while long natural-language queries rely more on search-engine rank (`alpha ~ 0.35`).
    let (kind, alpha) = if token_count == 0 {
        (QueryKind::Balanced, 0.50)
    } else if token_count <= 3 || identifier_ratio >= 0.40 {
        let bonus = (identifier_ratio * 0.08).min(0.05);
        (QueryKind::ShortIdentifier, (0.68 + bonus).clamp(0.65, 0.75))
    } else if token_count >= 7 && identifier_ratio < 0.20 {
        let length_decay = ((token_count.saturating_sub(7)) as f64 * 0.01).min(0.05);
        (
            QueryKind::LongNaturalLanguage,
            (0.36 - length_decay).clamp(0.30, 0.40),
        )
    } else {
        // Smooth linear interpolation between short (0.70) and long (0.35),
        // nudged upward by identifier ratio.
        let t = ((token_count.saturating_sub(3)) as f64 / 4.0).clamp(0.0, 1.0);
        let base = 0.70 - t * 0.35;
        let nudged = (base + identifier_ratio * 0.20).clamp(0.35, 0.72);
        (QueryKind::Balanced, nudged)
    };

    QueryProfile {
        token_count,
        identifier_ratio,
        cjk_ratio,
        is_cjk,
        kind,
        alpha,
    }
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

const fn fnv1a_ascii_bytes(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut i = 0;
    while i < bytes.len() {
        h = (h ^ (bytes[i] as u64)).wrapping_mul(0x0000_0100_0000_01b3);
        i += 1;
    }
    h
}

/// Ultra-common English function words excluded from BM25F matching so
/// off-topic pages like "How does the Internet work?" do not score matches
/// on "how" / "does" / "the" / "in".
#[inline]
fn is_en_stopword_hash(raw_fnv: u64) -> bool {
    const STOPWORDS: &[u64] = &[
        fnv1a_ascii_bytes(b"the"),
        fnv1a_ascii_bytes(b"and"),
        fnv1a_ascii_bytes(b"for"),
        fnv1a_ascii_bytes(b"how"),
        fnv1a_ascii_bytes(b"does"),
        fnv1a_ascii_bytes(b"did"),
        fnv1a_ascii_bytes(b"in"),
        fnv1a_ascii_bytes(b"of"),
        fnv1a_ascii_bytes(b"to"),
        fnv1a_ascii_bytes(b"is"),
        fnv1a_ascii_bytes(b"it"),
        fnv1a_ascii_bytes(b"on"),
        fnv1a_ascii_bytes(b"at"),
        fnv1a_ascii_bytes(b"by"),
        fnv1a_ascii_bytes(b"or"),
        fnv1a_ascii_bytes(b"as"),
        fnv1a_ascii_bytes(b"be"),
        fnv1a_ascii_bytes(b"an"),
        fnv1a_ascii_bytes(b"with"),
        fnv1a_ascii_bytes(b"from"),
        fnv1a_ascii_bytes(b"are"),
        fnv1a_ascii_bytes(b"was"),
        fnv1a_ascii_bytes(b"were"),
        fnv1a_ascii_bytes(b"that"),
        fnv1a_ascii_bytes(b"this"),
        fnv1a_ascii_bytes(b"what"),
        fnv1a_ascii_bytes(b"when"),
        fnv1a_ascii_bytes(b"where"),
        fnv1a_ascii_bytes(b"why"),
        fnv1a_ascii_bytes(b"who"),
        fnv1a_ascii_bytes(b"can"),
        fnv1a_ascii_bytes(b"not"),
        fnv1a_ascii_bytes(b"but"),
        fnv1a_ascii_bytes(b"you"),
        fnv1a_ascii_bytes(b"your"),
        fnv1a_ascii_bytes(b"about"),
    ];
    STOPWORDS.contains(&raw_fnv)
}

/// Zero-allocation ASCII + CJK bigram tokenizer for BM25F.
fn for_each_bm25_token(text: &str, mut emit: impl FnMut(u64)) {
    if text.is_ascii() {
        let bytes = text.as_bytes();
        let len = bytes.len();
        let mut i = 0usize;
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
            if i - start >= 2 && !is_en_stopword_hash(h) {
                emit(mix64(h));
            }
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
                if word_len >= 2 && !is_en_stopword_hash(word_hash) {
                    emit(mix64(word_hash));
                }
                in_word = false;
                word_hash = 0xcbf2_9ce4_8422_2325;
                word_len = 0;
            }
            if let Some(prev) = prev_cjk {
                emit(hash_cjk_pair(prev, ch));
            }
            prev_cjk = Some(ch);
            cjk_run_len += 1;
        } else if ch.is_alphanumeric() {
            if let Some(prev) = prev_cjk.take() {
                if cjk_run_len == 1 {
                    emit(hash_single_char(prev));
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
                    for &b in lc.encode_utf8(&mut buf).as_bytes() {
                        word_hash = (word_hash ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
                    }
                    word_len += 1;
                }
            }
        } else {
            if in_word {
                if word_len >= 2 && !is_en_stopword_hash(word_hash) {
                    emit(mix64(word_hash));
                }
                in_word = false;
                word_hash = 0xcbf2_9ce4_8422_2325;
                word_len = 0;
            }
            if let Some(prev) = prev_cjk.take() {
                if cjk_run_len == 1 {
                    emit(hash_single_char(prev));
                }
                cjk_run_len = 0;
            }
        }
    }
    if in_word && word_len >= 2 && !is_en_stopword_hash(word_hash) {
        emit(mix64(word_hash));
    }
    if let Some(prev) = prev_cjk {
        if cjk_run_len == 1 {
            emit(hash_single_char(prev));
        }
    }
}

/// Extract sorted, deduplicated 64-bit char-trigram hashes from `title + snippet`
/// (capped at `max_trigrams`) for fast MMR similarity.
fn char_trigram_hashes(title: &str, snippet: &str, max_trigrams: usize) -> Vec<u64> {
    if max_trigrams == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(max_trigrams.min(128));
    let mut ring = ['\0'; 3];
    let mut count = 0usize;
    let mut prev_ws = true;

    let mut push_ch = |raw: char| {
        if out.len() >= max_trigrams {
            return;
        }
        let ch = if raw.is_whitespace() {
            if prev_ws {
                return;
            }
            prev_ws = true;
            ' '
        } else {
            prev_ws = false;
            if raw.is_ascii() {
                raw.to_ascii_lowercase()
            } else {
                raw
            }
        };
        if count < 3 {
            ring[count] = ch;
            count += 1;
            if count == 3 {
                let mut h: u64 = 0xcbf2_9ce4_8422_2325;
                for c in ring {
                    h = (h ^ (c as u64)).wrapping_mul(0x0000_0100_0000_01b3);
                }
                out.push(mix64(h));
            }
        } else {
            ring[0] = ring[1];
            ring[1] = ring[2];
            ring[2] = ch;
            let mut h: u64 = 0xcbf2_9ce4_8422_2325;
            for c in ring {
                h = (h ^ (c as u64)).wrapping_mul(0x0000_0100_0000_01b3);
            }
            out.push(mix64(h));
        }
    };

    for ch in title.chars() {
        push_ch(ch);
    }
    push_ch(' ');
    for ch in snippet.chars() {
        push_ch(ch);
    }

    out.sort_unstable();
    out.dedup();
    out
}

#[inline]
fn sorted_hash_jaccard(a: &[u64], b: &[u64]) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let (mut i, mut j, mut inter) = (0usize, 0usize, 0usize);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                inter += 1;
                i += 1;
                j += 1;
            }
        }
    }
    let union = a.len() + b.len() - inter;
    if union == 0 {
        0.0
    } else {
        inter as f64 / union as f64
    }
}

/// Compute combined char-trigram + 64-bit SimHash similarity in `[0.0, 1.0]`.
#[inline]
fn candidate_similarity(
    trigrams_a: &[u64],
    simhash_a: u64,
    trigrams_b: &[u64],
    simhash_b: u64,
) -> f64 {
    let tri_sim = sorted_hash_jaccard(trigrams_a, trigrams_b);
    let sh_sim = if simhash_a == 0 || simhash_b == 0 {
        0.0
    } else {
        1.0 - (hamming_distance(simhash_a, simhash_b) as f64 / 64.0)
    };
    if simhash_a == 0 || simhash_b == 0 {
        tri_sim
    } else if trigrams_a.is_empty() || trigrams_b.is_empty() {
        sh_sim
    } else {
        (0.65 * tri_sim + 0.35 * sh_sim).clamp(0.0, 1.0)
    }
}

#[inline]
fn url_path_slice(url: &str) -> &str {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    match rest.find('/') {
        Some(pos) => {
            let tail = &rest[pos..];
            tail.split(['?', '#']).next().unwrap_or(tail)
        }
        None => "",
    }
}

/// Compute TMM-normalized search-engine reciprocal rank score in `(0.0, 1.0]`.
#[inline]
pub fn tmm_rank_score(original_rank: usize) -> f64 {
    1.0 / (1.0 + 0.15 * (original_rank as f64))
}

/// Compute TMM-normalized convex fusion `alpha * lex_tmm + (1 - alpha) * rank_tmm`.
#[inline]
pub fn tmm_convex_fuse(lex_tmm: f64, rank_tmm: f64, alpha: f64) -> f64 {
    let a = alpha.clamp(0.0, 1.0);
    a * lex_tmm.clamp(0.0, 1.0) + (1.0 - a) * rank_tmm.clamp(0.0, 1.0)
}

/// Rank and select URLs via Query-Adaptive TMM-normalized BM25F + Rank fusion
/// followed by $O(kN)$ Maximal Marginal Relevance (MMR) diversity selection
/// with per-host caps.
pub fn select_query_adaptive_mmr_urls(
    query: &str,
    candidates: Vec<AuthorityUrlInput>,
    config: &FusionMmrConfig,
) -> Vec<RankedUrlSelection> {
    if config.limit == 0 || candidates.is_empty() {
        return Vec::new();
    }

    let profile = classify_query(query);
    let alpha = config
        .alpha_override
        .unwrap_or(profile.alpha)
        .clamp(0.0, 1.0);

    // Extract unique query token hashes.
    let mut query_hashes: Vec<u64> = Vec::new();
    for_each_bm25_token(query, |h| {
        if !query_hashes.contains(&h) {
            query_hashes.push(h);
        }
    });

    struct CandData {
        url: String,
        canonical_url: String,
        host: String,
        host_id: usize,
        tier: PrimarySourceTier,
        is_mirror: bool,
        work_key: Option<String>,
        original_rank: usize,
        authority_prior: f64,
        bm25_tf: Vec<f64>,
        doc_len: f64,
        trigrams: Vec<u64>,
        simhash: u64,
        signals: Vec<&'static str>,
        relevance: f64,
        picked: bool,
    }

    const TITLE_W: f64 = 3.0;
    const SNIPPET_W: f64 = 1.5;
    const PATH_W: f64 = 1.0;

    let mut seen_canon = HashSet::with_capacity(candidates.len());
    let mut host_ids: HashMap<String, usize> = HashMap::with_capacity(candidates.len().min(64));
    let mut docs: Vec<CandData> = Vec::with_capacity(candidates.len());
    let mut df: Vec<usize> = vec![0; query_hashes.len()];
    let mut total_doc_len = 0.0f64;

    for cand in candidates {
        let trimmed = cand.url.trim();
        if trimmed.is_empty() {
            continue;
        }
        let canon = canonicalize_url(trimmed);
        if !seen_canon.insert(canon.clone()) {
            continue;
        }
        let host = host_from_canonical(&canon)
            .map(str::to_owned)
            .unwrap_or_else(|| host_of_url(trimmed));
        let bare = host.strip_prefix("www.").unwrap_or(&host);
        let is_mirror = is_mirror_or_aggregator_host(bare);

        let host_id = if let Some(&id) = host_ids.get(&host) {
            id
        } else {
            let next_id = host_ids.len();
            host_ids.insert(host.clone(), next_id);
            next_id
        };

        let tier = classify_primary_source_tier(trimmed, Some(&cand.title), Some(&cand.snippet));
        let (_, url_signals) = classify_url_tier(trimmed);

        let mut authority_prior: f64 = match tier {
            PrimarySourceTier::Academic => 0.85,
            PrimarySourceTier::OfficialDocs => 0.80,
            PrimarySourceTier::CodeRepo => 0.65,
            PrimarySourceTier::News => 0.35,
            PrimarySourceTier::Community => 0.20,
            PrimarySourceTier::Other => 0.10,
        };
        let mut signals: Vec<&'static str> = Vec::with_capacity(6);
        signals.push(match tier {
            PrimarySourceTier::Academic => "tier:academic",
            PrimarySourceTier::OfficialDocs => "tier:official_docs",
            PrimarySourceTier::CodeRepo => "tier:code_repo",
            PrimarySourceTier::News => "tier:news",
            PrimarySourceTier::Community => "tier:community",
            PrimarySourceTier::Other => "tier:other",
        });

        for sig in &url_signals {
            match sig.as_str() {
                "pdf" => {
                    authority_prior += 0.12;
                    signals.push("pdf");
                }
                "doi" => {
                    authority_prior += 0.12;
                    signals.push("doi");
                }
                "gov" => {
                    authority_prior += 0.15;
                    signals.push("gov");
                }
                "spec" => {
                    authority_prior += 0.12;
                    signals.push("spec");
                }
                "release" => {
                    authority_prior += 0.08;
                    signals.push("release");
                }
                _ => {}
            }
        }
        let (canon_boost, canon_sig) = canonical_authority_boost(bare);
        if let Some(sig) = canon_sig {
            authority_prior += (canon_boost / 50.0).min(0.20);
            signals.push(sig);
        }
        if config.enable_seo_penalty {
            if is_mirror {
                authority_prior -= 0.45;
                signals.push("mirror_aggregator_penalty");
            }
            if is_seo_farm_host(bare) {
                authority_prior -= 0.35;
                signals.push("seo_farm_penalty");
            }
            if looks_like_seo_listicle_title(&cand.title) {
                authority_prior -= 0.40;
                signals.push("seo_listicle_penalty");
            }
        }
        authority_prior = authority_prior.clamp(-0.5, 1.0);

        // Accumulate multi-field BM25F term frequencies.
        let mut tf = vec![0.0f64; query_hashes.len()];
        let mut doc_len = 0.0f64;
        if !query_hashes.is_empty() {
            for_each_bm25_token(&cand.title, |h| {
                doc_len += TITLE_W;
                for (i, &qh) in query_hashes.iter().enumerate() {
                    if qh == h {
                        tf[i] += TITLE_W;
                    }
                }
            });
            for_each_bm25_token(&cand.snippet, |h| {
                doc_len += SNIPPET_W;
                for (i, &qh) in query_hashes.iter().enumerate() {
                    if qh == h {
                        tf[i] += SNIPPET_W;
                    }
                }
            });
            let path = url_path_slice(trimmed);
            for_each_bm25_token(path, |h| {
                doc_len += PATH_W;
                for (i, &qh) in query_hashes.iter().enumerate() {
                    if qh == h {
                        tf[i] += PATH_W;
                    }
                }
            });
            for (i, &t) in tf.iter().enumerate() {
                if t > 0.0 {
                    df[i] += 1;
                }
            }
        }
        total_doc_len += doc_len;

        let mut combined_text = String::with_capacity(cand.title.len() + cand.snippet.len() + 1);
        combined_text.push_str(&cand.title);
        if !cand.title.is_empty() && !cand.snippet.is_empty() {
            combined_text.push(' ');
        }
        combined_text.push_str(&cand.snippet);
        let simhash = compute_simhash(&combined_text);
        let trigrams = char_trigram_hashes(&cand.title, &cand.snippet, 128);
        let work_key = extract_canonical_work_key(trimmed, bare);

        docs.push(CandData {
            url: trimmed.to_owned(),
            canonical_url: canon,
            host,
            host_id,
            tier,
            is_mirror,
            work_key,
            original_rank: cand.original_rank,
            authority_prior,
            bm25_tf: tf,
            doc_len,
            trigrams,
            simhash,
            signals,
            relevance: 0.0,
            picked: false,
        });
    }

    if docs.is_empty() {
        return Vec::new();
    }

    // Compute BM25F with Theoretical Min-Max (TMM) upper bound so a weak or
    // noisy lexical signal can never be stretched to 1.0 ("Weakest Link" fix).
    let n_docs = docs.len() as f64;
    let avg_dl = (total_doc_len / n_docs).max(1.0);
    const K1: f64 = 1.2;
    const B: f64 = 0.75;

    let idfs: Vec<f64> = df
        .iter()
        .map(|&d| {
            let df_f = d as f64;
            (((n_docs - df_f + 0.5) / (df_f + 0.5)) + 1.0).ln().max(0.1)
        })
        .collect();
    let bm25_theoretical_max: f64 = idfs.iter().map(|&idf| idf * (K1 + 1.0)).sum();

    let auth_w = config.authority_weight.clamp(0.0, 0.5);
    let mut lex_scores: Vec<(f64, usize)> = Vec::with_capacity(docs.len());
    let mut max_lex_tmm = 0.0f64;
    let mut max_matched_terms = 0usize;
    for doc in &docs {
        let mut matched_terms = 0usize;
        let lex_tmm = if bm25_theoretical_max > 0.0 && doc.doc_len > 0.0 {
            let norm = 1.0 - B + B * (doc.doc_len / avg_dl);
            let mut raw = 0.0f64;
            for (i, &idf) in idfs.iter().enumerate() {
                let tf = doc.bm25_tf[i];
                if tf > 0.0 {
                    matched_terms += 1;
                    raw += idf * (tf * (K1 + 1.0)) / (tf + K1 * norm);
                }
            }
            (raw / bm25_theoretical_max).clamp(0.0, 1.0)
        } else {
            0.0
        };
        if lex_tmm > max_lex_tmm {
            max_lex_tmm = lex_tmm;
        }
        if matched_terms > max_matched_terms {
            max_matched_terms = matched_terms;
        }
        lex_scores.push((lex_tmm, matched_terms));
    }

    let has_lexical_pool = !query_hashes.is_empty() && max_lex_tmm > 0.0;
    let multi_term_pool = query_hashes.len() >= 4 && max_matched_terms >= 2;

    for (doc, (lex_tmm, matched_terms)) in docs.iter_mut().zip(lex_scores) {
        let mut rank_tmm = tmm_rank_score(doc.original_rank);
        let mut effective_authority = doc.authority_prior;

        if has_lexical_pool {
            let rel_lex = (lex_tmm / max_lex_tmm).clamp(0.0, 1.0);
            let coverage = matched_terms as f64 / query_hashes.len() as f64;
            let is_off_topic_outlier = multi_term_pool
                && (matched_terms == 0
                    || (rel_lex < 0.25
                        && (matched_terms == 1 || (query_hashes.len() >= 8 && coverage < 0.15))));
            if is_off_topic_outlier {
                // Metasearch engines (e.g. MDN matching a single generic word like "課題"
                // or "Launch") can surface high-authority off-topic pages near rank 1.
                // Suppress both their rank and final relevance so MMR diversity cannot
                // pick an off-topic outlier over genuinely on-topic sources.
                rank_tmm *= 0.10;
                if effective_authority > 0.0 {
                    effective_authority = 0.0;
                }
                doc.signals.push("off_topic_dampened");
                let fused = tmm_convex_fuse(lex_tmm, rank_tmm, alpha);
                doc.relevance = (((1.0 - auth_w) * fused + auth_w * effective_authority) * 0.25)
                    .clamp(0.0, 1.0);
                continue;
            } else if effective_authority > 0.0 {
                // Relevance-gate positive authority priors so high-authority domains only
                // receive their full boost when they actually match the query topic.
                effective_authority *= rel_lex.sqrt();
            }
        }

        let fused = tmm_convex_fuse(lex_tmm, rank_tmm, alpha);
        doc.relevance = ((1.0 - auth_w) * fused + auth_w * effective_authority).clamp(0.0, 1.0);
    }

    // Deduplicate canonical work keys (arxiv:<id>, rfc:<num>, doi:<id>), keeping
    // the non-mirror / highest-relevance canonical URL.
    let mut best_by_work: HashMap<String, usize> = HashMap::new();
    for i in 0..docs.len() {
        let Some(key) = docs[i].work_key.clone() else {
            continue;
        };
        if let Some(&prev_idx) = best_by_work.get(&key) {
            let cur = &docs[i];
            let prev = &docs[prev_idx];
            let cur_wins = (prev.is_mirror && !cur.is_mirror)
                || (prev.is_mirror == cur.is_mirror
                    && (cur.relevance > prev.relevance
                        || (cur.relevance == prev.relevance
                            && cur.original_rank < prev.original_rank)));
            if cur_wins {
                docs[prev_idx].picked = true;
                best_by_work.insert(key, i);
            } else {
                docs[i].picked = true;
            }
        } else {
            best_by_work.insert(key, i);
        }
    }

    // Incremental O(kN) Maximal Marginal Relevance (MMR) selection:
    // Maintain `max_sim[i] = max_{j in selected} sim(i, j)` in O(N) per step.
    let lambda = config.mmr_lambda.clamp(0.0, 1.0);
    let mut max_sim: Vec<f64> = vec![0.0; docs.len()];
    let mut host_counts: Vec<usize> = vec![0; host_ids.len()];
    let mut selected: Vec<RankedUrlSelection> = Vec::with_capacity(config.limit.min(docs.len()));

    for pass in 0..2 {
        while selected.len() < config.limit {
            let mut best_idx: Option<usize> = None;
            let mut best_mmr = f64::NEG_INFINITY;

            for (i, doc) in docs.iter().enumerate() {
                if doc.picked {
                    continue;
                }
                let h_count = host_counts[doc.host_id];
                if pass == 0 && config.max_per_host > 0 && h_count >= config.max_per_host {
                    continue;
                }
                // Defer near-identical syndicated mirrors (`max_sim >= 0.82`)
                // during pass 0 so distinct complementary evidence is selected first.
                if pass == 0 && max_sim[i] >= 0.82 {
                    continue;
                }
                let mmr_score = lambda * doc.relevance
                    - (1.0 - lambda) * max_sim[i]
                    - config.host_repeat_penalty * (h_count as f64);

                let better = match best_idx {
                    None => true,
                    Some(prev_i) => {
                        mmr_score > best_mmr
                            || (mmr_score == best_mmr
                                && doc.original_rank < docs[prev_i].original_rank)
                    }
                };
                if better {
                    best_idx = Some(i);
                    best_mmr = mmr_score;
                }
            }

            let Some(pick_i) = best_idx else {
                break;
            };
            docs[pick_i].picked = true;
            host_counts[docs[pick_i].host_id] += 1;

            // Incremental O(N) similarity update against the newly picked item.
            for j in 0..docs.len() {
                if docs[j].picked {
                    continue;
                }
                let sim = candidate_similarity(
                    &docs[j].trigrams,
                    docs[j].simhash,
                    &docs[pick_i].trigrams,
                    docs[pick_i].simhash,
                );
                if sim > max_sim[j] {
                    max_sim[j] = sim;
                }
            }

            let picked = &docs[pick_i];
            let mut sigs = picked.signals.clone();
            sigs.push(match profile.kind {
                QueryKind::ShortIdentifier => "fusion:short_id",
                QueryKind::Balanced => "fusion:balanced",
                QueryKind::LongNaturalLanguage => "fusion:long_nl",
            });
            selected.push(RankedUrlSelection {
                url: picked.url.clone(),
                canonical_url: picked.canonical_url.clone(),
                host: picked.host.clone(),
                tier: picked.tier,
                score: (best_mmr * 1000.0).round() / 1000.0,
                signals: sigs,
            });
        }
    }

    selected
}

#[cfg(test)]
mod relevance_gate_tests {
    use super::*;

    #[test]
    fn off_topic_high_authority_mdn_outlier_is_suppressed_on_ja_query() {
        let query =
            "全固体電池 量産化 課題 界面抵抗 硫化物 電解質 ドライルーム 製造プロセス 技術課題";
        let candidates = vec![
            AuthorityUrlInput {
                url: "https://neware-japan.com/neware_news/97.html".into(),
                title: "全固体電池の量産化における技術的課題と工学的ブレークスルー".into(),
                snippet: "硫化物固体電解質と界面抵抗、ドライルーム製造プロセスの課題".into(),
                original_rank: 0,
            },
            AuthorityUrlInput {
                url: "https://developer.mozilla.org/ja/docs/Learn_web_development/Core/Structuring_content/Forms_challenge".into(),
                title: "課題: フィードバックフォームの構造化 - ウェブ開発の学習 | MDN".into(),
                snippet: "HTMLフォームの構造化を学ぶ課題ページです。".into(),
                original_rank: 1,
            },
            AuthorityUrlInput {
                url: "https://educ.titech.ac.jp/cap/news/2022_07/062931.html".into(),
                title: "全固体リチウム電池の界面抵抗が発生する起源を解明".into(),
                snippet: "全固体電池の電極と固体電解質の界面抵抗を解明した研究成果".into(),
                original_rank: 5,
            },
        ];
        let cfg = FusionMmrConfig {
            limit: 2,
            ..FusionMmrConfig::default()
        };
        let picked = select_query_adaptive_mmr_urls(query, candidates, &cfg);
        let urls: Vec<&str> = picked.iter().map(|p| p.url.as_str()).collect();
        assert!(
            !urls.iter().any(|u| u.contains("developer.mozilla.org")),
            "off-topic MDN should not beat on-topic battery sources: {urls:?}"
        );
        assert!(urls.contains(&"https://neware-japan.com/neware_news/97.html"));
        assert!(urls.contains(&"https://educ.titech.ac.jp/cap/news/2022_07/062931.html"));
    }

    #[test]
    fn off_topic_mdn_launch_params_suppressed_while_on_topic_official_docs_win() {
        let query = "Bytecode Alliance WASI 0.2 launch announcement Wasmtime";
        let candidates = vec![
            AuthorityUrlInput {
                url: "https://developer.mozilla.org/en-US/docs/Web/API/LaunchParams".into(),
                title: "LaunchParams - Web APIs | MDN".into(),
                snippet: "The LaunchParams interface of the Launch Handler API".into(),
                original_rank: 0,
            },
            AuthorityUrlInput {
                url: "https://wasi.dev/releases/wasi-p2".into(),
                title: "WASI 0.2 Preview 2 Release - Bytecode Alliance".into(),
                snippet: "WASI 0.2 launch announcement with Wasmtime and Component Model support"
                    .into(),
                original_rank: 2,
            },
            AuthorityUrlInput {
                url: "https://docs.wasmtime.dev/api/wasmtime_wasi/".into(),
                title: "Wasmtime WASI 0.2 documentation".into(),
                snippet: "Bytecode Alliance Wasmtime runtime implementation of WASI 0.2".into(),
                original_rank: 3,
            },
        ];
        let cfg = FusionMmrConfig {
            limit: 2,
            ..FusionMmrConfig::default()
        };
        let picked = select_query_adaptive_mmr_urls(query, candidates, &cfg);
        let urls: Vec<&str> = picked.iter().map(|p| p.url.as_str()).collect();
        assert!(
            !urls.iter().any(|u| u.contains("developer.mozilla.org")),
            "off-topic MDN LaunchParams should be excluded: {urls:?}"
        );
        assert_eq!(urls.len(), 2);
    }

    #[test]
    fn stopword_only_mdn_page_suppressed_on_natural_language_query() {
        let query = "NHS caffeine pregnancy 200mg how long does it stay in body half-life";
        let candidates = vec![
            AuthorityUrlInput {
                url: "https://developer.mozilla.org/en-US/docs/Learn_web_development/Howto/Web_mechanics/How_does_the_Internet_work".into(),
                title: "How does the Internet work? - Learn web development | MDN".into(),
                snippet: "Learn how the Internet works in this introductory guide.".into(),
                original_rank: 0,
            },
            AuthorityUrlInput {
                url: "https://www.nhs.uk/pregnancy/keeping-well/foods-to-avoid/".into(),
                title: "Foods to avoid in pregnancy - NHS".into(),
                snippet: "Limit caffeine to 200mg a day during pregnancy.".into(),
                original_rank: 1,
            },
            AuthorityUrlInput {
                url: "https://www.fda.gov/consumers/consumer-updates/spilling-beans-how-much-caffeine-too-much".into(),
                title: "Spilling the Beans: How Much Caffeine is Too Much? | FDA".into(),
                snippet: "Caffeine half-life in the body and daily limits.".into(),
                original_rank: 2,
            },
        ];
        let cfg = FusionMmrConfig {
            limit: 2,
            ..FusionMmrConfig::default()
        };
        let picked = select_query_adaptive_mmr_urls(query, candidates, &cfg);
        let urls: Vec<&str> = picked.iter().map(|p| p.url.as_str()).collect();
        assert!(
            !urls.iter().any(|u| u.contains("developer.mozilla.org")),
            "stopword-only MDN page should be excluded: {urls:?}"
        );
        assert_eq!(urls.len(), 2);
    }
}
