use std::collections::{HashMap, HashSet};

use serde::Serialize;

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct RankedParagraph {
    /// Original zero-based paragraph position (stable when scores tie).
    pub index: usize,
    pub text: String,
    /// BM25 with k1=1.2, b=0.75. Zero when no query is supplied.
    pub score: f64,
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

/// Rank paragraphs with Okapi BM25. Japanese, Chinese and Korean text uses
/// overlapping character bigrams so a query works without word boundaries.
/// Other alphabetic words are case-folded and split at punctuation.
pub fn rank_paragraphs(paragraphs: &[String], query: &str) -> Vec<RankedParagraph> {
    let mut result: Vec<_> = paragraphs
        .iter()
        .enumerate()
        .map(|(index, text)| RankedParagraph {
            index,
            text: text.clone(),
            score: 0.0,
        })
        .collect();
    if paragraphs.is_empty() || query.trim().is_empty() {
        return result;
    }

    let query_raw = tokenize(query);
    if query_raw.is_empty() {
        return result;
    }
    let mut query_terms: Vec<String> = Vec::with_capacity(query_raw.len());
    let mut query_seen: HashSet<String> = HashSet::with_capacity(query_raw.len());
    for t in query_raw {
        if query_seen.insert(t.clone()) {
            query_terms.push(t);
        }
    }
    let q_len = query_terms.len();
    let mut query_map: HashMap<&str, usize> = HashMap::with_capacity(q_len);
    for (i, t) in query_terms.iter().enumerate() {
        query_map.insert(t.as_str(), i);
    }

    let n_docs = paragraphs.len();
    let mut doc_lengths = Vec::<usize>::with_capacity(n_docs);
    let mut total_tokens = 0usize;
    let mut df = vec![0usize; q_len];
    // Sparse (q_idx, tf) entries per document.
    let mut doc_tf_ranges = Vec::<(usize, usize)>::with_capacity(n_docs);
    let mut sparse_tfs = Vec::<(usize, usize)>::with_capacity(n_docs * 2);

    let mut word_buf = String::with_capacity(64);
    let mut cur_tf = vec![0usize; q_len];

    for p in paragraphs {
        cur_tf.fill(0);
        let doc_len = stream_tokenize_counts(p, &query_map, &mut word_buf, &mut cur_tf);
        doc_lengths.push(doc_len);
        total_tokens += doc_len;

        let start = sparse_tfs.len();
        for (q_idx, &freq) in cur_tf.iter().enumerate() {
            if freq > 0 {
                df[q_idx] += 1;
                sparse_tfs.push((q_idx, freq));
            }
        }
        doc_tf_ranges.push((start, sparse_tfs.len()));
    }

    if total_tokens == 0 {
        return result;
    }
    let avg_length = total_tokens as f64 / n_docs as f64;
    let count = n_docs as f64;

    let mut idfs = vec![0.0f64; q_len];
    for (q_idx, &doc_freq) in df.iter().enumerate() {
        let df_f = doc_freq as f64;
        idfs[q_idx] = (1.0 + (count - df_f + 0.5) / (df_f + 0.5)).ln();
    }

    // Check if any document has positive BM25 score before computing dedup norms.
    let mut any_positive = false;
    for (idx, (&(start, end), &doc_len)) in doc_tf_ranges.iter().zip(&doc_lengths).enumerate() {
        if start == end {
            continue;
        }
        let length = doc_len as f64;
        let norm_factor = 1.2 * (0.25 + 0.75 * length / avg_length);
        let mut score = 0.0f64;
        for &(q_idx, freq) in &sparse_tfs[start..end] {
            let f = freq as f64;
            score += idfs[q_idx] * (f * 2.2) / (f + norm_factor);
        }
        result[idx].score = score;
        if score > 0.0 {
            any_positive = true;
        }
    }

    if any_positive {
        let mut norm_texts = Vec::<String>::with_capacity(n_docs);
        let mut non_ws_lens = Vec::<usize>::with_capacity(n_docs);
        let mut norm_counts = HashMap::<String, usize>::with_capacity(n_docs);
        let mut max_non_ws_chars = 0usize;

        for p in paragraphs {
            let (norm, non_ws) = normalize_for_dedup_and_len(p);
            if non_ws > max_non_ws_chars {
                max_non_ws_chars = non_ws;
            }
            non_ws_lens.push(non_ws);
            if !norm.is_empty() {
                *norm_counts.entry(norm.clone()).or_default() += 1;
            }
            norm_texts.push(norm);
        }

        let mut seen_norms = HashSet::<&str>::with_capacity(n_docs);
        for (idx, paragraph) in result.iter_mut().enumerate() {
            if paragraph.score > 0.0 {
                if looks_like_citation(&paragraph.text) {
                    paragraph.score *= 0.15;
                }
                let non_ws = non_ws_lens[idx];
                let norm = norm_texts[idx].as_str();
                let dup_count = *norm_counts.get(norm).unwrap_or(&0);
                // Repeated short lines (>=3x, <=80 chars) are typically PDF running headers/footers.
                if non_ws <= 80 && dup_count >= 3 {
                    paragraph.score *= 0.05;
                } else if !norm.is_empty() && !seen_norms.insert(norm) {
                    // Keep exact duplicates from crowding unique paragraphs out of top-K.
                    paragraph.score *= 0.08;
                }
                // Downweight lone 1-2 token fragments (e.g., standalone year "2023" or label)
                // when the document has substantive prose paragraphs.
                if doc_lengths[idx] <= 2 && non_ws < 18 && max_non_ws_chars >= 30 {
                    paragraph.score *= 0.25;
                }
            }
        }
    }

    result.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.index.cmp(&b.index)));
    result
}

/// Zero-allocation streaming tokenizer that counts total tokens and updates
/// term frequencies only for terms present in `query_map`.
fn stream_tokenize_counts(
    input: &str,
    query_map: &HashMap<&str, usize>,
    word_buf: &mut String,
    cur_tf: &mut [usize],
) -> usize {
    let mut total_tokens = 0usize;
    let mut prev_cjk: Option<char> = None;
    let mut cjk_run_len = 0usize;
    let mut cjk_buf = [0u8; 8];

    let flush_word = |word: &mut String, total: &mut usize, tf: &mut [usize]| {
        if !word.is_empty() {
            *total += 1;
            if let Some(&q_idx) = query_map.get(word.as_str()) {
                tf[q_idx] += 1;
            }
            word.clear();
        }
    };

    let flush_single_cjk = |c: char, total: &mut usize, tf: &mut [usize], buf: &mut [u8; 8]| {
        *total += 1;
        let s = c.encode_utf8(buf);
        if let Some(&q_idx) = query_map.get(&*s) {
            tf[q_idx] += 1;
        }
    };

    word_buf.clear();
    for raw_c in input.chars() {
        if raw_c.is_ascii() {
            let c = raw_c.to_ascii_lowercase();
            if cjk_run_len == 1 {
                flush_single_cjk(prev_cjk.unwrap(), &mut total_tokens, cur_tf, &mut cjk_buf);
            }
            cjk_run_len = 0;
            prev_cjk = None;
            if c.is_ascii_alphanumeric() {
                word_buf.push(c);
            } else {
                flush_word(word_buf, &mut total_tokens, cur_tf);
            }
        } else if is_cjk(raw_c) {
            flush_word(word_buf, &mut total_tokens, cur_tf);
            if let Some(prev) = prev_cjk {
                total_tokens += 1;
                let n1 = prev.encode_utf8(&mut cjk_buf[..4]).len();
                let n2 = raw_c.encode_utf8(&mut cjk_buf[n1..n1 + 4]).len();
                if let Ok(bigram) = std::str::from_utf8(&cjk_buf[..n1 + n2]) {
                    if let Some(&q_idx) = query_map.get(bigram) {
                        cur_tf[q_idx] += 1;
                    }
                }
            }
            prev_cjk = Some(raw_c);
            cjk_run_len += 1;
        } else {
            for c in raw_c.to_lowercase() {
                if is_cjk(c) {
                    flush_word(word_buf, &mut total_tokens, cur_tf);
                    if let Some(prev) = prev_cjk {
                        total_tokens += 1;
                        let n1 = prev.encode_utf8(&mut cjk_buf[..4]).len();
                        let n2 = c.encode_utf8(&mut cjk_buf[n1..n1 + 4]).len();
                        if let Ok(bigram) = std::str::from_utf8(&cjk_buf[..n1 + n2]) {
                            if let Some(&q_idx) = query_map.get(bigram) {
                                cur_tf[q_idx] += 1;
                            }
                        }
                    }
                    prev_cjk = Some(c);
                    cjk_run_len += 1;
                } else if c.is_alphanumeric() {
                    if cjk_run_len == 1 {
                        flush_single_cjk(
                            prev_cjk.unwrap(),
                            &mut total_tokens,
                            cur_tf,
                            &mut cjk_buf,
                        );
                    }
                    cjk_run_len = 0;
                    prev_cjk = None;
                    word_buf.push(c);
                } else {
                    if cjk_run_len == 1 {
                        flush_single_cjk(
                            prev_cjk.unwrap(),
                            &mut total_tokens,
                            cur_tf,
                            &mut cjk_buf,
                        );
                    }
                    cjk_run_len = 0;
                    prev_cjk = None;
                    flush_word(word_buf, &mut total_tokens, cur_tf);
                }
            }
        }
    }
    if cjk_run_len == 1 {
        flush_single_cjk(prev_cjk.unwrap(), &mut total_tokens, cur_tf, &mut cjk_buf);
    }
    flush_word(word_buf, &mut total_tokens, cur_tf);
    total_tokens
}

fn normalize_for_dedup_and_len(text: &str) -> (String, usize) {
    let mut out = String::with_capacity(text.len().min(128));
    let mut prev_space = true;
    let mut non_ws = 0usize;
    for raw_ch in text.chars() {
        if raw_ch.is_ascii() {
            let ch = raw_ch.to_ascii_lowercase();
            if ch.is_ascii_whitespace() {
                if !prev_space {
                    out.push(' ');
                    prev_space = true;
                }
            } else {
                out.push(ch);
                prev_space = false;
                non_ws += 1;
            }
        } else if raw_ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else if is_cjk(raw_ch) {
            non_ws += 1;
            out.push(raw_ch);
            prev_space = false;
        } else {
            non_ws += 1;
            for ch in raw_ch.to_lowercase() {
                out.push(ch);
            }
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    (out, non_ws)
}

#[inline]
fn contains_ascii_icase(haystack: &str, needle_lower: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle_lower.as_bytes();
    if nb.is_empty() {
        return true;
    }
    if hb.len() < nb.len() {
        return false;
    }
    hb.windows(nb.len()).any(|w| w.eq_ignore_ascii_case(nb))
}

/// Detect academic bibliography / reference list lines that pack query keywords
/// into short paper titles (e.g. `Bu FL et al. ... BMC Women's Health. June 16, 2020.`)
/// so BM25 ranks explanatory prose above citation lists.
pub(crate) fn looks_like_citation(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > 360 * 4 || trimmed.chars().take(361).count() > 360 {
        return false;
    }
    if contains_ascii_icase(trimmed, " et al.")
        || contains_ascii_icase(trimmed, "doi:")
        || contains_ascii_icase(trimmed, "doi.org/")
        || contains_ascii_icase(trimmed, "pmid:")
        || contains_ascii_icase(trimmed, "pmcid:")
        || contains_ascii_icase(trimmed, "isbn ")
        || contains_ascii_icase(trimmed, "archived from the original")
        || contains_ascii_icase(trimmed, "retrieved on ")
        || contains_ascii_icase(trimmed, ". retrieved ")
    {
        return true;
    }
    // Short structured bibliography entry: "Title. Publisher/Journal. Month DD, YYYY."
    if trimmed.chars().count() <= 260 && ends_with_citation_date(trimmed) {
        let dot_segments = trimmed.split(". ").count();
        if dot_segments >= 3 {
            return true;
        }
    }
    false
}

fn ends_with_citation_date(text: &str) -> bool {
    let s = text.trim_end_matches('.');
    // Matches "... 2023" or "... (2023)" preceded by a month name or comma
    let tail = s.trim_end_matches(')');
    let bytes = tail.as_bytes();
    if bytes.len() < 4 || !bytes[bytes.len() - 4..].iter().all(u8::is_ascii_digit) {
        return false;
    }
    let year_str = &tail[tail.len() - 4..];
    let year: u32 = year_str.parse().unwrap_or(0);
    if !(1900..=2099).contains(&year) {
        return false;
    }
    let prefix = tail[..tail.len() - 4].trim_end();
    if prefix.ends_with('(') {
        return true;
    }
    const MONTHS: &[&str] = &[
        "january",
        "february",
        "march",
        "april",
        "may",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
        "jan",
        "feb",
        "mar",
        "apr",
        "jun",
        "jul",
        "aug",
        "sep",
        "sept",
        "oct",
        "nov",
        "dec",
    ];
    let last_chunk = prefix.rsplit(". ").next().unwrap_or(prefix);
    MONTHS.iter().any(|m| {
        last_chunk
            .split(|c: char| !c.is_ascii_alphabetic())
            .any(|w| w.eq_ignore_ascii_case(m))
    })
}

fn tokenize(input: &str) -> Vec<String> {
    let mut output = Vec::new();
    let mut word = String::new();
    let mut asian = Vec::<char>::new();
    let flush_word = |word: &mut String, out: &mut Vec<String>| {
        if !word.is_empty() {
            out.push(std::mem::take(word));
        }
    };
    let flush_asian = |asian: &mut Vec<char>, out: &mut Vec<String>| {
        if asian.len() == 1 {
            out.push(asian[0].to_string());
        }
        for pair in asian.windows(2) {
            out.push(pair.iter().collect());
        }
        asian.clear();
    };
    for c in input.chars().flat_map(char::to_lowercase) {
        if is_cjk(c) {
            flush_word(&mut word, &mut output);
            asian.push(c);
        } else if c.is_alphanumeric() {
            flush_asian(&mut asian, &mut output);
            word.push(c);
        } else {
            flush_asian(&mut asian, &mut output);
            flush_word(&mut word, &mut output);
        }
    }
    flush_asian(&mut asian, &mut output);
    flush_word(&mut word, &mut output);
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranks_without_reordering_ties() {
        let docs = [
            "Rust supports memory safety".into(),
            "Memory management in C".into(),
            "Rust Rust memory safety".into(),
        ];
        let result = rank_paragraphs(&docs, "rust memory safety");
        assert_eq!(result[0].index, 2);
        assert!(result[0].score > result[1].score);
        assert_eq!(
            rank_paragraphs(&docs, "")
                .iter()
                .map(|p| p.index)
                .collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn japanese_substrings_match_without_spaces() {
        let docs = [
            "写真と猫の話です".into(),
            "日本語の音声認識を研究する".into(),
            "今日は良い天気".into(),
        ];
        assert_eq!(rank_paragraphs(&docs, "音声認識")[0].index, 1);
    }

    #[test]
    fn downweights_bibliography_citations_below_explanatory_prose() {
        let docs = [
            "Bu FL et al. Relationship Between Caffeine Intake and Coffee Health Effects. BMC Women's Health. June 16, 2020.".into(),
            "Restricting Caffeine Intake During Pregnancy. World Health Organization. August 9, 2023.".into(),
            "Moderate coffee intake of up to 400 mg of caffeine per day is linked to lower cardiovascular risk and better health outcomes in adults.".into(),
        ];
        let ranked = rank_paragraphs(&docs, "coffee health effects caffeine intake");
        assert_eq!(
            ranked[0].index, 2,
            "prose should outrank bibliography citations: {ranked:?}"
        );
    }

    #[test]
    fn downweights_repeated_pdf_running_headers_and_short_year_fragments() {
        let mut docs = vec![
            "2023".to_string(),
            "2023".to_string(),
            "2023".to_string(),
            "2023".to_string(),
            "健康づくりのための睡眠ガイド2023".to_string(),
            "健康づくりのための睡眠ガイド2023".to_string(),
            "健康づくりのための睡眠ガイド2023".to_string(),
        ];
        let substantive_idx = docs.len();
        docs.push(
            "健康づくりのための睡眠ガイド2023では、成人は6時間以上の睡眠時間を確保し、高齢者は床上時間が8時間以上にならないことを目安としている。"
                .to_string(),
        );
        let ranked = rank_paragraphs(&docs, "健康づくりのための睡眠ガイド2023 成人 6時間");
        assert_eq!(ranked.len(), docs.len());
        assert_eq!(
            ranked[0].index, substantive_idx,
            "substantive prose must outrank repeated PDF running headers: {ranked:?}"
        );
    }
}
