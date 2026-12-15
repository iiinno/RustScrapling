//! Two-pass zero-LLM `fit_markdown` and token-budget packing.
//!
//! - **Pass 1 (Density / Boilerplate Pruning)**: Fast single-pass structural
//!   pruning that removes boilerplate chrome blocks (cookie notices, share bars,
//!   newsletter signups, navigation-only link clusters) while keeping headings,
//!   fenced code blocks, Markdown tables, math blocks, and substantive prose.
//! - **Pass 2 (Field-Weighted BM25F Selection)**: Scores Markdown blocks using
//!   field-weighted BM25F (**headings 2.5×**, **code & tables 1.5×**,
//!   **body prose 1.0×**) with zero external dependencies, supporting both ASCII
//!   identifiers and CJK overlapping bi-grams, then packs the highest-scoring
//!   blocks (preserving parent headings and original document order) into
//!   `max_tokens`.

use std::collections::{HashMap, HashSet};

use serde::Serialize;

use crate::outline::estimate_tokens;

const WEIGHT_HEADING: f64 = 2.5;
const WEIGHT_CODE_TABLE: f64 = 1.5;
const WEIGHT_BODY: f64 = 1.0;
const BM25F_K1: f64 = 1.2;
const BM25F_B: f64 = 0.75;

/// Detailed result returned by [`fit_markdown_detailed`].
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FitMarkdownResult {
    pub markdown: String,
    pub input_tokens: usize,
    pub output_tokens: usize,
    pub total_blocks: usize,
    pub pruned_blocks: usize,
    pub selected_blocks: usize,
    pub used_bm25f: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlockKind {
    Heading,
    Code,
    Table,
    Body,
}

#[derive(Clone, Debug)]
struct MdBlock {
    index: usize,
    kind: BlockKind,
    text: String,
    tokens: usize,
    parent_heading_idx: Option<usize>,
}

/// Two-pass zero-LLM `fit_markdown`:
/// 1. Pass 1 prunes low-density boilerplate blocks.
/// 2. Pass 2 ranks surviving blocks with field-weighted BM25F (headings 2.5x,
///    code/tables 1.5x, body 1.0x; ASCII identifiers + CJK bi-grams) against
///    `query` and packs the best blocks into `max_tokens` in document order.
///
/// When `query` is empty (or matches no blocks), falls back cleanly to
/// [`pack_to_token_budget`] over the Pass-1 pruned Markdown.
pub fn fit_markdown(markdown: &str, query: &str, max_tokens: usize) -> String {
    fit_markdown_detailed(markdown, query, max_tokens).markdown
}

/// Detailed variant of [`fit_markdown`] returning compression and selection stats.
pub fn fit_markdown_detailed(markdown: &str, query: &str, max_tokens: usize) -> FitMarkdownResult {
    let input_tokens = estimate_tokens(markdown);
    if max_tokens == 0 || markdown.trim().is_empty() {
        return FitMarkdownResult {
            markdown: String::new(),
            input_tokens,
            output_tokens: 0,
            total_blocks: 0,
            pruned_blocks: 0,
            selected_blocks: 0,
            used_bm25f: false,
        };
    }

    let raw_blocks = parse_markdown_blocks(markdown);
    let total_blocks = raw_blocks.len();

    // Pass 1: density / boilerplate pruning.
    let mut surviving: Vec<MdBlock> = Vec::with_capacity(raw_blocks.len());
    let mut pruned_blocks = 0usize;
    let mut last_heading_pos: Option<usize> = None;

    for mut blk in raw_blocks {
        if blk.kind == BlockKind::Body && is_boilerplate_block(&blk.text) {
            pruned_blocks += 1;
            continue;
        }
        if blk.kind == BlockKind::Heading {
            blk.parent_heading_idx = None;
            last_heading_pos = Some(surviving.len());
        } else {
            blk.parent_heading_idx = last_heading_pos;
        }
        blk.index = surviving.len();
        surviving.push(blk);
    }

    if surviving.is_empty() {
        return FitMarkdownResult {
            markdown: String::new(),
            input_tokens,
            output_tokens: 0,
            total_blocks,
            pruned_blocks,
            selected_blocks: 0,
            used_bm25f: false,
        };
    }

    // Pass 2: field-weighted BM25F if query is non-empty.
    let query_terms = unique_tokens(query);
    if !query_terms.is_empty() {
        let scores = score_blocks_bm25f(&surviving, &query_terms);
        let any_positive = scores.iter().any(|&s| s > 0.0);

        if any_positive {
            let mut ranked: Vec<(usize, f64)> = scores
                .iter()
                .copied()
                .enumerate()
                .filter(|&(_, sc)| sc > 0.0)
                .collect();
            ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));

            let mut selected = vec![false; surviving.len()];
            let mut used_tokens = 0usize;

            for (idx, _score) in ranked {
                if selected[idx] {
                    continue;
                }
                let blk_tokens = surviving[idx].tokens;
                let parent_h = surviving[idx].parent_heading_idx.filter(|&h| !selected[h]);
                let parent_tokens = parent_h.map_or(0, |h| surviving[h].tokens);
                let needed = blk_tokens + parent_tokens;

                if used_tokens + needed <= max_tokens {
                    if let Some(h) = parent_h {
                        selected[h] = true;
                        used_tokens += parent_tokens;
                    }
                    selected[idx] = true;
                    used_tokens += blk_tokens;
                } else if used_tokens + blk_tokens <= max_tokens {
                    selected[idx] = true;
                    used_tokens += blk_tokens;
                }
            }

            let mut chosen_parts: Vec<&str> = Vec::new();
            for (idx, &is_sel) in selected.iter().enumerate() {
                if is_sel {
                    chosen_parts.push(&surviving[idx].text);
                }
            }

            // If even the top-scoring single block exceeded max_tokens, truncate it cleanly.
            if chosen_parts.is_empty() {
                if let Some((top_idx, _)) = scores
                    .iter()
                    .copied()
                    .enumerate()
                    .max_by(|a, b| a.1.total_cmp(&b.1))
                {
                    let truncated = truncate_block_to_tokens(&surviving[top_idx].text, max_tokens);
                    let out_tokens = estimate_tokens(&truncated);
                    return FitMarkdownResult {
                        markdown: truncated,
                        input_tokens,
                        output_tokens: out_tokens,
                        total_blocks,
                        pruned_blocks,
                        selected_blocks: usize::from(out_tokens > 0),
                        used_bm25f: true,
                    };
                }
            }

            let selected_blocks = chosen_parts.len();
            let joined = chosen_parts.join("\n\n");
            let output_tokens = estimate_tokens(&joined);
            return FitMarkdownResult {
                markdown: joined,
                input_tokens,
                output_tokens,
                total_blocks,
                pruned_blocks,
                selected_blocks,
                used_bm25f: true,
            };
        }
    }

    // Fallback: pack Pass-1 pruned blocks in order up to max_tokens.
    let (packed, selected_blocks) = pack_blocks_to_budget(&surviving, max_tokens);
    let output_tokens = estimate_tokens(&packed);
    FitMarkdownResult {
        markdown: packed,
        input_tokens,
        output_tokens,
        total_blocks,
        pruned_blocks,
        selected_blocks,
        used_bm25f: false,
    }
}

/// Deterministically pack a Markdown document into `max_tokens`, preserving
/// headings, fenced code blocks, and Markdown tables intact whenever possible.
pub fn pack_to_token_budget(markdown: &str, max_tokens: usize) -> String {
    if max_tokens == 0 || markdown.trim().is_empty() {
        return String::new();
    }
    if estimate_tokens(markdown) <= max_tokens {
        return markdown.trim().to_owned();
    }
    let blocks = parse_markdown_blocks(markdown);
    let (packed, _) = pack_blocks_to_budget(&blocks, max_tokens);
    packed
}

fn pack_blocks_to_budget(blocks: &[MdBlock], max_tokens: usize) -> (String, usize) {
    let mut parts: Vec<String> = Vec::new();
    let mut used = 0usize;

    for blk in blocks {
        if used + blk.tokens <= max_tokens {
            parts.push(blk.text.clone());
            used += blk.tokens;
        } else if parts.is_empty() {
            let truncated = truncate_block_to_tokens(&blk.text, max_tokens);
            if !truncated.is_empty() {
                parts.push(truncated);
            }
            break;
        } else {
            let remaining = max_tokens.saturating_sub(used);
            if remaining >= 16 && blk.kind == BlockKind::Body {
                let truncated = truncate_block_to_tokens(&blk.text, remaining);
                if !truncated.is_empty() {
                    parts.push(truncated);
                }
            }
            break;
        }
    }

    let count = parts.len();
    (parts.join("\n\n"), count)
}

fn truncate_block_to_tokens(text: &str, max_tokens: usize) -> String {
    if max_tokens == 0 {
        return String::new();
    }
    if estimate_tokens(text) <= max_tokens {
        return text.to_owned();
    }
    // Try line-by-line packing first (keeps code/table lines intact).
    let mut out = String::new();
    for line in text.lines() {
        let candidate = if out.is_empty() {
            line.to_owned()
        } else {
            format!("{out}\n{line}")
        };
        if estimate_tokens(&candidate) <= max_tokens {
            out = candidate;
        } else {
            break;
        }
    }
    if !out.is_empty() {
        return out;
    }
    // Single very long line: binary search char boundary to fit max_tokens.
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let byte_end = if mid == chars.len() {
            text.len()
        } else {
            chars[mid].0
        };
        if estimate_tokens(&text[..byte_end]) <= max_tokens {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let byte_end = if lo == chars.len() {
        text.len()
    } else {
        chars[lo].0
    };
    text[..byte_end].trim_end().to_owned()
}

/// Parse Markdown into coherent structural blocks (never splitting fenced code
/// blocks or pipe tables).
fn parse_markdown_blocks(markdown: &str) -> Vec<MdBlock> {
    let mut blocks = Vec::new();
    let mut cur_lines: Vec<&str> = Vec::new();
    let mut cur_kind: Option<BlockKind> = None;
    let mut in_fence: Option<(u8, usize)> = None;

    let flush = |lines: &mut Vec<&str>, kind: &mut Option<BlockKind>, out: &mut Vec<MdBlock>| {
        if lines.is_empty() {
            *kind = None;
            return;
        }
        let text = lines.join("\n").trim().to_owned();
        lines.clear();
        let k = kind.take().unwrap_or(BlockKind::Body);
        if !text.is_empty() {
            let tokens = estimate_tokens(&text);
            out.push(MdBlock {
                index: out.len(),
                kind: k,
                text,
                tokens,
                parent_heading_idx: None,
            });
        }
    };

    for raw_line in markdown.lines() {
        let trimmed = raw_line.trim();

        // Inside fenced code block
        if let Some((marker, len)) = in_fence {
            cur_lines.push(raw_line);
            let run = trimmed.bytes().take_while(|&b| b == marker).count();
            if run >= len && trimmed[run..].trim().is_empty() {
                in_fence = None;
                flush(&mut cur_lines, &mut cur_kind, &mut blocks);
            }
            continue;
        }

        // Opening code fence
        if let Some(fence) = detect_fence(trimmed) {
            flush(&mut cur_lines, &mut cur_kind, &mut blocks);
            in_fence = Some(fence);
            cur_kind = Some(BlockKind::Code);
            cur_lines.push(raw_line);
            continue;
        }

        // Blank line flushes current block
        if trimmed.is_empty() {
            flush(&mut cur_lines, &mut cur_kind, &mut blocks);
            continue;
        }

        // ATX Heading
        if is_atx_heading(trimmed) {
            flush(&mut cur_lines, &mut cur_kind, &mut blocks);
            cur_kind = Some(BlockKind::Heading);
            cur_lines.push(raw_line);
            flush(&mut cur_lines, &mut cur_kind, &mut blocks);
            continue;
        }

        // Pipe table row
        if trimmed.starts_with('|') && trimmed.ends_with('|') && trimmed.len() >= 2 {
            if cur_kind != Some(BlockKind::Table) {
                flush(&mut cur_lines, &mut cur_kind, &mut blocks);
                cur_kind = Some(BlockKind::Table);
            }
            cur_lines.push(raw_line);
            continue;
        }

        if cur_kind == Some(BlockKind::Table) {
            flush(&mut cur_lines, &mut cur_kind, &mut blocks);
        }
        if cur_kind.is_none() {
            cur_kind = Some(BlockKind::Body);
        }
        cur_lines.push(raw_line);
    }

    flush(&mut cur_lines, &mut cur_kind, &mut blocks);
    blocks
}

fn detect_fence(trimmed: &str) -> Option<(u8, usize)> {
    let first = *trimmed.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let len = trimmed.bytes().take_while(|&b| b == first).count();
    if len >= 3 {
        Some((first, len))
    } else {
        None
    }
}

fn is_atx_heading(trimmed: &str) -> bool {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    (1..=6).contains(&hashes)
        && trimmed
            .as_bytes()
            .get(hashes)
            .is_some_and(|&b| b == b' ' || b == b'\t')
}

/// Pass 1 boilerplate / low-density block detector.
fn is_boilerplate_block(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_lowercase();
    let char_count = trimmed.chars().count();

    // Short boilerplate notices (cookie, newsletter, share, copyright).
    if char_count <= 220 {
        const NOISE_PHRASES: &[&str] = &[
            "accept all cookies",
            "cookie preferences",
            "cookie settings",
            "we use cookies",
            "subscribe to our newsletter",
            "sign up for our newsletter",
            "share this article",
            "all rights reserved",
            "privacy policy",
            "terms of service",
            "skip to main content",
            "クッキーを使用",
            "ニュースレターに登録",
            "この記事をシェア",
        ];
        if NOISE_PHRASES.iter().any(|p| lower.contains(p)) {
            return true;
        }
    }

    // Pure navigation link cluster: >= 4 markdown links and almost no prose outside links.
    let link_count = trimmed.matches("](").count();
    if link_count >= 4 {
        let non_link_chars = estimate_non_link_chars(trimmed);
        if non_link_chars * 5 < char_count {
            return true;
        }
    }

    false
}

fn estimate_non_link_chars(text: &str) -> usize {
    let mut non_link = 0usize;
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            if let Some(close_bracket) = text[i + 1..].find("](") {
                let after = i + 1 + close_bracket + 2;
                if let Some(close_paren) = text[after..].find(')') {
                    i = after + close_paren + 1;
                    continue;
                }
            }
        }
        let ch = text[i..].chars().next().unwrap();
        if ch.is_alphanumeric() {
            non_link += 1;
        }
        i += ch.len_utf8();
    }
    non_link
}

/// Field-weighted BM25F scoring across Markdown blocks:
/// - Heading text: `2.5x`
/// - Code & Table blocks (plus inline code spans): `1.5x`
/// - Body prose: `1.0x`
///
/// Each child block also inherits a damped contribution (`0.4x`) from its active
/// parent heading's tokens so paragraphs under a matching heading rank higher.
fn score_blocks_bm25f(blocks: &[MdBlock], query_terms: &[String]) -> Vec<f64> {
    let n_docs = blocks.len();
    if n_docs == 0 || query_terms.is_empty() {
        return vec![0.0; n_docs];
    }

    let term_to_idx: HashMap<&str, usize> = query_terms
        .iter()
        .enumerate()
        .map(|(i, t)| (t.as_str(), i))
        .collect();
    let q_len = query_terms.len();

    let mut weighted_tfs: Vec<Vec<f64>> = Vec::with_capacity(n_docs);
    let mut doc_lengths: Vec<f64> = Vec::with_capacity(n_docs);
    let mut df = vec![0usize; q_len];

    // Pre-tokenize headings so child blocks can inherit heading context cleanly.
    let mut heading_tokens: HashMap<usize, Vec<String>> = HashMap::new();
    for (idx, blk) in blocks.iter().enumerate() {
        if blk.kind == BlockKind::Heading {
            heading_tokens.insert(idx, tokenize_bm25f(&blk.text));
        }
    }

    let mut total_weighted_len = 0.0f64;

    for blk in blocks {
        let mut tf = vec![0.0f64; q_len];
        let base_weight = match blk.kind {
            BlockKind::Heading => WEIGHT_HEADING,
            BlockKind::Code | BlockKind::Table => WEIGHT_CODE_TABLE,
            BlockKind::Body => WEIGHT_BODY,
        };

        let toks = tokenize_bm25f(&blk.text);
        let mut dl = toks.len() as f64 * base_weight;
        for tok in &toks {
            if let Some(&qi) = term_to_idx.get(tok.as_str()) {
                tf[qi] += base_weight;
            }
        }

        // Boost inline `code` spans inside Body blocks to 1.5x (+0.5x delta).
        if blk.kind == BlockKind::Body && blk.text.contains('`') {
            for span in extract_inline_code_spans(&blk.text) {
                for tok in tokenize_bm25f(span) {
                    if let Some(&qi) = term_to_idx.get(tok.as_str()) {
                        tf[qi] += WEIGHT_CODE_TABLE - WEIGHT_BODY;
                    }
                }
            }
        }

        // Child blocks inherit a damped heading match (0.4 * 2.5 = 1.0x) from their
        // parent heading so relevant sections stay coherent.
        if let Some(h_idx) = blk.parent_heading_idx {
            if let Some(h_toks) = heading_tokens.get(&h_idx) {
                for tok in h_toks {
                    if let Some(&qi) = term_to_idx.get(tok.as_str()) {
                        tf[qi] += WEIGHT_HEADING * 0.4;
                    }
                }
            }
        }

        for (qi, &v) in tf.iter().enumerate() {
            if v > 0.0 {
                df[qi] += 1;
            }
        }
        if dl < 1.0 {
            dl = 1.0;
        }
        total_weighted_len += dl;
        doc_lengths.push(dl);
        weighted_tfs.push(tf);
    }

    let avg_dl = (total_weighted_len / n_docs as f64).max(1.0);
    let n_f = n_docs as f64;
    let idfs: Vec<f64> = df
        .iter()
        .map(|&d| (1.0 + (n_f - d as f64 + 0.5) / (d as f64 + 0.5)).ln())
        .collect();

    let mut scores = vec![0.0f64; n_docs];
    for (idx, (tf, &dl)) in weighted_tfs.iter().zip(&doc_lengths).enumerate() {
        let norm = BM25F_K1 * (1.0 - BM25F_B + BM25F_B * (dl / avg_dl));
        let mut s = 0.0f64;
        for (qi, &f) in tf.iter().enumerate() {
            if f > 0.0 {
                s += idfs[qi] * (f * (BM25F_K1 + 1.0)) / (f + norm);
            }
        }
        scores[idx] = s;
    }

    scores
}

fn extract_inline_code_spans(text: &str) -> Vec<&str> {
    let mut spans = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let start = i + 1;
            if let Some(rel) = text[start..].find('`') {
                let span = &text[start..start + rel];
                if !span.is_empty() {
                    spans.push(span);
                }
                i = start + rel + 1;
                continue;
            }
        }
        i += 1;
    }
    spans
}

#[inline]
fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x3040..=0x30ff
            | 0x3400..=0x9fff
            | 0xf900..=0xfaff
            | 0xac00..=0xd7af
            | 0x31f0..=0x31ff
            | 0xff66..=0xff9f
    )
}

/// Zero-dependency tokenizer emitting:
/// - Lowercased ASCII identifiers (including `snake_case` full token + sub-parts)
/// - Overlapping CJK bi-grams (with unigram fallback for single CJK chars)
fn tokenize_bm25f(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut ident = String::new();
    let mut cjk_run: Vec<char> = Vec::new();

    let flush_ident = |ident: &mut String, out: &mut Vec<String>| {
        if ident.is_empty() {
            return;
        }
        let full = std::mem::take(ident);
        if full.contains('_') {
            for part in full.split('_') {
                if !part.is_empty() {
                    out.push(part.to_owned());
                }
            }
        }
        out.push(full);
    };

    let flush_cjk = |run: &mut Vec<char>, out: &mut Vec<String>| {
        if run.len() == 1 {
            out.push(run[0].to_string());
        } else {
            for pair in run.windows(2) {
                let mut bi = String::with_capacity(6);
                bi.push(pair[0]);
                bi.push(pair[1]);
                out.push(bi);
            }
        }
        run.clear();
    };

    for c in input.chars().flat_map(char::to_lowercase) {
        if is_cjk(c) {
            flush_ident(&mut ident, &mut out);
            cjk_run.push(c);
        } else if c.is_alphanumeric() || c == '_' {
            flush_cjk(&mut cjk_run, &mut out);
            ident.push(c);
        } else {
            flush_cjk(&mut cjk_run, &mut out);
            flush_ident(&mut ident, &mut out);
        }
    }
    flush_cjk(&mut cjk_run, &mut out);
    flush_ident(&mut ident, &mut out);
    out
}

fn unique_tokens(query: &str) -> Vec<String> {
    let raw = tokenize_bm25f(query);
    let mut seen = HashSet::with_capacity(raw.len());
    let mut uniq = Vec::with_capacity(raw.len());
    for tok in raw {
        if seen.insert(tok.clone()) {
            uniq.push(tok);
        }
    }
    uniq
}
