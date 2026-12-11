use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct RankedParagraph {
    /// Original zero-based paragraph position (stable when scores tie).
    pub index: usize,
    pub text: String,
    /// BM25 with k1=1.2, b=0.75. Zero when no query is supplied.
    pub score: f64,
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
    let query_terms: BTreeSet<String> = tokenize(query).into_iter().collect();
    if paragraphs.is_empty() || query_terms.is_empty() {
        return result;
    }
    let doc_terms: Vec<Vec<String>> = paragraphs.iter().map(|p| tokenize(p)).collect();
    let doc_lengths: Vec<f64> = doc_terms.iter().map(|p| p.len() as f64).collect();
    let avg_length = doc_lengths.iter().sum::<f64>() / doc_lengths.len() as f64;
    if avg_length == 0.0 {
        return result;
    }
    let mut df = BTreeMap::<String, usize>::new();
    for document in &doc_terms {
        for term in document.iter().cloned().collect::<BTreeSet<_>>() {
            *df.entry(term).or_default() += 1;
        }
    }
    let count = paragraphs.len() as f64;
    let norm_texts: Vec<String> = paragraphs.iter().map(|p| normalize_for_dedup(p)).collect();
    let mut norm_counts = BTreeMap::<&str, usize>::new();
    let mut max_non_ws_chars = 0usize;
    let non_ws_lens: Vec<usize> = paragraphs
        .iter()
        .map(|p| {
            let len = p.chars().filter(|c| !c.is_whitespace()).count();
            if len > max_non_ws_chars {
                max_non_ws_chars = len;
            }
            len
        })
        .collect();
    for norm in &norm_texts {
        if !norm.is_empty() {
            *norm_counts.entry(norm.as_str()).or_default() += 1;
        }
    }
    let mut seen_norms = BTreeSet::<&str>::new();
    for (idx, ((doc, length), paragraph)) in doc_terms
        .iter()
        .zip(doc_lengths)
        .zip(&mut result)
        .enumerate()
    {
        let mut tf = BTreeMap::<&str, usize>::new();
        for term in doc {
            *tf.entry(term).or_default() += 1;
        }
        for query_term in &query_terms {
            let freq = *tf.get(query_term.as_str()).unwrap_or(&0) as f64;
            if freq == 0.0 {
                continue;
            }
            let doc_freq = *df.get(query_term).unwrap_or(&0) as f64;
            let idf = (1.0 + (count - doc_freq + 0.5) / (doc_freq + 0.5)).ln();
            paragraph.score +=
                idf * (freq * 2.2) / (freq + 1.2 * (0.25 + 0.75 * length / avg_length));
        }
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
            if doc.len() <= 2 && non_ws < 18 && max_non_ws_chars >= 30 {
                paragraph.score *= 0.25;
            }
        }
    }
    result.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.index.cmp(&b.index)));
    result
}

fn normalize_for_dedup(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(128));
    let mut prev_space = true;
    for ch in text.chars().flat_map(char::to_lowercase) {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_string()
}

/// Detect academic bibliography / reference list lines that pack query keywords
/// into short paper titles (e.g. `Bu FL et al. ... BMC Women's Health. June 16, 2020.`)
/// so BM25 ranks explanatory prose above citation lists.
pub(crate) fn looks_like_citation(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 360 {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains(" et al.")
        || lower.contains("doi:")
        || lower.contains("doi.org/")
        || lower.contains("pmid:")
        || lower.contains("pmcid:")
        || lower.contains("isbn ")
        || lower.contains("archived from the original")
        || lower.contains("retrieved on ")
        || lower.contains(". retrieved ")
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
    let lower = prefix.to_ascii_lowercase();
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
    let last_chunk = lower.rsplit(". ").next().unwrap_or(&lower);
    MONTHS.iter().any(|m| {
        last_chunk
            .split(|c: char| !c.is_ascii_alphabetic())
            .any(|w| w == *m)
    })
}

fn tokenize(input: &str) -> Vec<String> {
    fn cjk(c: char) -> bool {
        matches!(c as u32,
            0x3040..=0x30ff | 0x3400..=0x9fff | 0xf900..=0xfaff |
            0xac00..=0xd7af | 0x31f0..=0x31ff | 0xff66..=0xff9f)
    }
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
        if cjk(c) {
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
