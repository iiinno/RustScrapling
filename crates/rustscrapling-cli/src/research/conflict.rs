//! Deterministic, zero-LLM numeric, unit, and date `[CONFLICT]` detector for
//! `rustscrapling research`.
//!
//! Scans extracted text from each fetched source to extract structured
//! `(anchor_terms, normalized_value, unit)` claims in English and Japanese.
//! When two or more distinct sources share an anchor subject but report
//! conflicting numbers, percentages, durations, currencies, sizes, or years
//! beyond tolerance, emits compact `[CONFLICT]` diagnostics for downstream LLMs.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use super::url_select::{canonicalize_url, host_of_url};

/// Canonical comparable measurement dimension for numeric/date fact extraction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FactUnit {
    Year,
    Percent,
    CurrencyUsd,
    CurrencyJpy,
    CurrencyEur,
    DurationSec,
    BytesMb,
    LengthM,
    Count,
}

impl FactUnit {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Year => "year",
            Self::Percent => "percent",
            Self::CurrencyUsd => "usd",
            Self::CurrencyJpy => "jpy",
            Self::CurrencyEur => "eur",
            Self::DurationSec => "duration",
            Self::BytesMb => "size",
            Self::LengthM => "length",
            Self::Count => "number",
        }
    }
}

/// Input document slice supplied to [`detect_numeric_conflicts`].
#[derive(Clone, Debug)]
pub struct ConflictSourceInput<'a> {
    pub url: &'a str,
    pub title: Option<&'a str>,
    pub text: &'a str,
}

/// One extracted numeric/unit/year fact anchored to a sentence's subject tokens.
#[derive(Clone, Debug, PartialEq)]
pub struct ExtractedFact {
    pub source_index: usize,
    pub url: String,
    pub host: String,
    pub unit: FactUnit,
    pub normalized_value: f64,
    pub raw_value: String,
    pub anchors: Vec<String>,
}

/// One side of a detected cross-source conflict.
#[derive(Clone, Debug, PartialEq)]
pub struct ConflictClaim {
    pub url: String,
    pub host: String,
    pub raw_value: String,
    pub normalized_value: f64,
}

/// Structured cross-source disagreement emitted as a `[CONFLICT]` diagnostic.
#[derive(Clone, Debug, PartialEq)]
pub struct DetectedConflict {
    pub subject: String,
    pub unit: FactUnit,
    pub source_a: ConflictClaim,
    pub source_b: ConflictClaim,
}

/// Configuration for [`detect_numeric_conflicts`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ConflictDetectorConfig {
    /// Minimum relative difference `|a - b| / max(|a|, |b|)` for numeric values.
    pub relative_tolerance: f64,
    /// Minimum absolute difference in percentage points for `Percent` facts.
    pub percent_abs_tolerance: f64,
    /// Maximum number of conflicts to return (keeps output compact).
    pub max_conflicts: usize,
}

impl Default for ConflictDetectorConfig {
    fn default() -> Self {
        Self {
            relative_tolerance: 0.10,
            percent_abs_tolerance: 1.0,
            max_conflicts: 8,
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
fn is_cjk_content_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x30A0..=0x30FF // Katakana
            | 0x3400..=0x4DBF // CJK Ext A
            | 0x4E00..=0x9FFF // Kanji
            | 0xF900..=0xFAFF // CJK Compat
            | 0xAC00..=0xD7AF // Hangul
    )
}

#[inline]
fn is_anchor_stopword(w: &str) -> bool {
    matches!(
        w,
        "the"
            | "and"
            | "for"
            | "with"
            | "that"
            | "this"
            | "from"
            | "were"
            | "have"
            | "has"
            | "had"
            | "been"
            | "are"
            | "was"
            | "will"
            | "would"
            | "could"
            | "should"
            | "about"
            | "into"
            | "over"
            | "under"
            | "after"
            | "before"
            | "between"
            | "through"
            | "during"
            | "according"
            | "report"
            | "reported"
            | "reports"
            | "source"
            | "sources"
            | "million"
            | "billion"
            | "trillion"
            | "thousand"
            | "percent"
            | "usd"
            | "jpy"
            | "eur"
            | "year"
            | "years"
            | "month"
            | "months"
            | "days"
            | "second"
            | "seconds"
            | "approx"
            | "approximately"
            | "around"
            | "nearly"
            | "total"
            | "reach"
            | "reached"
            | "reaches"
            | "estimated"
            | "estimate"
    )
}

/// Extract normalized anchor subject tokens from a sentence/clause (EN + JP).
fn extract_sentence_anchors(sentence: &str) -> Vec<String> {
    let mut anchors: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push = |tok: String| {
        if !tok.is_empty() && seen.insert(tok.clone()) {
            anchors.push(tok);
        }
    };

    let mut ascii_buf = String::new();
    let mut cjk_buf = String::new();

    let flush_ascii = |buf: &mut String, push: &mut dyn FnMut(String)| {
        if buf.len() >= 3 && !buf.bytes().all(|b| b.is_ascii_digit()) {
            let lower = buf.to_ascii_lowercase();
            if !is_anchor_stopword(&lower) {
                push(lower);
            }
        }
        buf.clear();
    };

    let flush_cjk = |buf: &mut String, push: &mut dyn FnMut(String)| {
        let char_count = buf.chars().count();
        if char_count >= 2 {
            // Skip pure Japanese unit/multiplier suffixes.
            if !matches!(
                buf.as_str(),
                "パーセント"
                    | "メートル"
                    | "キロメートル"
                    | "ミリ秒"
                    | "億円"
                    | "万円"
                    | "兆円"
            ) {
                push(buf.clone());
            }
        }
        buf.clear();
    };

    for ch in sentence.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            if !cjk_buf.is_empty() {
                flush_cjk(&mut cjk_buf, &mut push);
            }
            if ch != '-' || !ascii_buf.is_empty() {
                ascii_buf.push(ch);
            }
        } else if is_cjk_content_char(ch) {
            if !ascii_buf.is_empty() {
                flush_ascii(&mut ascii_buf, &mut push);
            }
            cjk_buf.push(ch);
        } else {
            if !ascii_buf.is_empty() {
                flush_ascii(&mut ascii_buf, &mut push);
            }
            if !cjk_buf.is_empty() {
                flush_cjk(&mut cjk_buf, &mut push);
            }
        }
    }
    if !ascii_buf.is_empty() {
        flush_ascii(&mut ascii_buf, &mut push);
    }
    if !cjk_buf.is_empty() {
        flush_cjk(&mut cjk_buf, &mut push);
    }
    anchors
}

/// Split text into sentences/clauses suitable for localized numeric fact extraction.
fn split_sentences(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < text.len() {
        let ch = text[i..].chars().next().unwrap();
        let next_i = i + ch.len_utf8();
        let is_break = match ch {
            '\n' | '。' | '！' | '？' | ';' => true,
            '!' | '?' => true,
            '.' => {
                // Do not split on decimal points like `3.14` or `v1.8`.
                let prev_digit = i > 0 && bytes[i - 1].is_ascii_digit();
                let next_digit = next_i < bytes.len() && bytes[next_i].is_ascii_digit();
                !(prev_digit && next_digit)
                    && (next_i >= bytes.len() || bytes[next_i].is_ascii_whitespace())
            }
            _ => false,
        };
        if is_break {
            let seg = text[start..next_i].trim();
            if !seg.is_empty() {
                out.push(seg);
            }
            start = next_i;
        }
        i = next_i;
    }
    if start < text.len() {
        let seg = text[start..].trim();
        if !seg.is_empty() {
            out.push(seg);
        }
    }
    out
}

fn parse_number_prefix(s: &str) -> Option<(f64, usize, bool)> {
    let bytes = s.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_digit() {
        return None;
    }
    let mut i = 0usize;
    let mut has_dot = false;
    let mut cleaned = String::with_capacity(16);
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_digit() {
            cleaned.push(b as char);
            i += 1;
        } else if b == b','
            && i + 3 < bytes.len()
            && bytes[i + 1..i + 4].iter().all(u8::is_ascii_digit)
        {
            i += 1;
        } else if b == b'.' && !has_dot && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
            has_dot = true;
            cleaned.push('.');
            i += 1;
        } else {
            break;
        }
    }
    let val = cleaned.parse::<f64>().ok()?;
    Some((val, i, has_dot))
}

#[inline]
fn next_ascii_word(s: &str) -> (&str, usize) {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && bytes[i] == b' ' {
        i += 1;
    }
    let start = i;
    while i < bytes.len() && (bytes[i].is_ascii_alphabetic() || bytes[i] == b'/') {
        i += 1;
    }
    (&s[start..i], i)
}

/// Extract numeric, unit, and year facts from a single source text.
pub fn extract_source_facts(
    source_index: usize,
    url: &str,
    title: Option<&str>,
    text: &str,
) -> Vec<ExtractedFact> {
    let host = host_of_url(url);
    let mut facts: Vec<ExtractedFact> = Vec::new();
    let title_anchors = title.map(extract_sentence_anchors).unwrap_or_default();

    for sentence in split_sentences(text) {
        if sentence.len() < 6 {
            continue;
        }
        let mut anchors = extract_sentence_anchors(sentence);
        // Only fall back to title anchors when the sentence itself lacks
        // sufficient local subject terms (e.g. short table rows or captions),
        // so unrelated sentences in same-titled articles do not falsely match.
        if anchors.len() < 2 {
            for ta in &title_anchors {
                if !anchors.contains(ta) {
                    anchors.push(ta.clone());
                }
            }
        }
        if anchors.is_empty() {
            continue;
        }

        let bytes = sentence.as_bytes();
        let mut i = 0usize;
        while i < sentence.len() {
            let ch = sentence[i..].chars().next().unwrap();
            let prefix_currency: Option<FactUnit> = match ch {
                '$' => Some(FactUnit::CurrencyUsd),
                '¥' | '￥' => Some(FactUnit::CurrencyJpy),
                '€' => Some(FactUnit::CurrencyEur),
                _ => None,
            };

            let num_start = if prefix_currency.is_some() {
                let after = i + ch.len_utf8();
                if after < sentence.len() && bytes[after].is_ascii_digit() {
                    after
                } else {
                    i += ch.len_utf8();
                    continue;
                }
            } else if ch.is_ascii_digit() {
                // Avoid mid-identifier digits (e.g. `http2`, `v3`, `sha256`, `rfc9114`).
                if i > 0
                    && (bytes[i - 1].is_ascii_alphanumeric()
                        || bytes[i - 1] == b'_'
                        || bytes[i - 1] == b'-')
                {
                    i += 1;
                    continue;
                }
                i
            } else {
                i += ch.len_utf8();
                continue;
            };

            let Some((base_val, num_len, has_dot)) = parse_number_prefix(&sentence[num_start..])
            else {
                i += ch.len_utf8();
                continue;
            };
            let after_num = num_start + num_len;
            let rest = &sentence[after_num..];

            // Skip numbers immediately followed by a hyphen+digit or slash+digit
            // (e.g. ISO dates `2025-04-12` still yield `2025` as Year if 4 digits!).
            let is_iso_year = !has_dot
                && num_len == 4
                && (1900.0..=2100.0).contains(&base_val)
                && rest.starts_with('-')
                && rest.len() >= 3
                && rest.as_bytes()[1].is_ascii_digit();

            let mut unit: Option<FactUnit> = prefix_currency;
            let mut multiplier = 1.0f64;
            let mut raw_end = after_num;

            if rest.starts_with('%') || rest.starts_with('％') {
                let pct_len = rest.chars().next().unwrap().len_utf8();
                unit = Some(FactUnit::Percent);
                raw_end = after_num + pct_len;
            } else if rest.starts_with('年')
                && !has_dot
                && num_len == 4
                && (1900.0..=2100.0).contains(&base_val)
            {
                unit = Some(FactUnit::Year);
                raw_end = after_num + '年'.len_utf8();
            } else if is_iso_year {
                unit = Some(FactUnit::Year);
                raw_end = after_num;
            } else if rest.starts_with("兆円") {
                unit = Some(FactUnit::CurrencyJpy);
                multiplier = 1e12;
                raw_end = after_num + "兆円".len();
            } else if rest.starts_with("億円") {
                unit = Some(FactUnit::CurrencyJpy);
                multiplier = 1e8;
                raw_end = after_num + "億円".len();
            } else if rest.starts_with("万円") {
                unit = Some(FactUnit::CurrencyJpy);
                multiplier = 1e4;
                raw_end = after_num + "万円".len();
            } else if rest.starts_with('円') {
                unit = Some(FactUnit::CurrencyJpy);
                raw_end = after_num + '円'.len_utf8();
            } else if rest.starts_with("ドル") {
                unit = Some(FactUnit::CurrencyUsd);
                raw_end = after_num + "ドル".len();
            } else if rest.starts_with("パーセント") {
                unit = Some(FactUnit::Percent);
                raw_end = after_num + "パーセント".len();
            } else if rest.starts_with("ミリ秒") {
                unit = Some(FactUnit::DurationSec);
                multiplier = 1e-3;
                raw_end = after_num + "ミリ秒".len();
            } else if rest.starts_with('秒') {
                unit = Some(FactUnit::DurationSec);
                raw_end = after_num + '秒'.len_utf8();
            } else if rest.starts_with("キロメートル") {
                unit = Some(FactUnit::LengthM);
                multiplier = 1000.0;
                raw_end = after_num + "キロメートル".len();
            } else if rest.starts_with("メートル") {
                unit = Some(FactUnit::LengthM);
                raw_end = after_num + "メートル".len();
            } else if rest.starts_with('兆') {
                unit = Some(unit.unwrap_or(FactUnit::Count));
                multiplier = 1e12;
                raw_end = after_num + '兆'.len_utf8();
            } else if rest.starts_with('億') {
                unit = Some(unit.unwrap_or(FactUnit::Count));
                multiplier = 1e8;
                raw_end = after_num + '億'.len_utf8();
            } else if rest.starts_with('万') {
                unit = Some(unit.unwrap_or(FactUnit::Count));
                multiplier = 1e4;
                raw_end = after_num + '万'.len_utf8();
            } else {
                let (word, word_end) = next_ascii_word(rest);
                if !word.is_empty() {
                    let wl = word.to_ascii_lowercase();
                    match wl.as_str() {
                        "percent" | "pct" => {
                            unit = Some(FactUnit::Percent);
                            raw_end = after_num + word_end;
                        }
                        "k" | "thousand" => {
                            unit = Some(unit.unwrap_or(FactUnit::Count));
                            multiplier = 1e3;
                            raw_end = after_num + word_end;
                        }
                        "m" if unit.is_none() && rest.starts_with('m') => {
                            // `634m` -> meters
                            unit = Some(FactUnit::LengthM);
                            raw_end = after_num + word_end;
                        }
                        "m" | "million" => {
                            unit = Some(unit.unwrap_or(FactUnit::Count));
                            multiplier = 1e6;
                            raw_end = after_num + word_end;
                        }
                        "b" | "bn" | "billion" => {
                            unit = Some(unit.unwrap_or(FactUnit::Count));
                            multiplier = 1e9;
                            raw_end = after_num + word_end;
                        }
                        "t" | "trillion" => {
                            unit = Some(unit.unwrap_or(FactUnit::Count));
                            multiplier = 1e12;
                            raw_end = after_num + word_end;
                        }
                        "usd" | "dollars" | "dollar" => {
                            unit = Some(FactUnit::CurrencyUsd);
                            raw_end = after_num + word_end;
                        }
                        "jpy" | "yen" => {
                            unit = Some(FactUnit::CurrencyJpy);
                            raw_end = after_num + word_end;
                        }
                        "eur" | "euros" | "euro" => {
                            unit = Some(FactUnit::CurrencyEur);
                            raw_end = after_num + word_end;
                        }
                        "ms" | "msec" | "milliseconds" | "millisecond" => {
                            unit = Some(FactUnit::DurationSec);
                            multiplier = 1e-3;
                            raw_end = after_num + word_end;
                        }
                        "s" | "sec" | "secs" | "seconds" | "second" => {
                            unit = Some(FactUnit::DurationSec);
                            raw_end = after_num + word_end;
                        }
                        "mb" | "mib" => {
                            unit = Some(FactUnit::BytesMb);
                            raw_end = after_num + word_end;
                        }
                        "gb" | "gib" => {
                            unit = Some(FactUnit::BytesMb);
                            multiplier = 1024.0;
                            raw_end = after_num + word_end;
                        }
                        "tb" | "tib" => {
                            unit = Some(FactUnit::BytesMb);
                            multiplier = 1024.0 * 1024.0;
                            raw_end = after_num + word_end;
                        }
                        "km" | "kilometers" | "kilometres" => {
                            unit = Some(FactUnit::LengthM);
                            multiplier = 1000.0;
                            raw_end = after_num + word_end;
                        }
                        "meters" | "metres" | "meter" | "metre" => {
                            unit = Some(FactUnit::LengthM);
                            raw_end = after_num + word_end;
                        }
                        _ => {}
                    }
                    // Check trailing currency word after a scale word (e.g. `1.2 billion USD`).
                    if matches!(wl.as_str(), "million" | "billion" | "trillion" | "thousand")
                        && unit == Some(FactUnit::Count)
                    {
                        let (w2, w2_end) = next_ascii_word(&rest[word_end..]);
                        match w2.to_ascii_lowercase().as_str() {
                            "usd" | "dollars" | "dollar" => {
                                unit = Some(FactUnit::CurrencyUsd);
                                raw_end = after_num + word_end + w2_end;
                            }
                            "jpy" | "yen" => {
                                unit = Some(FactUnit::CurrencyJpy);
                                raw_end = after_num + word_end + w2_end;
                            }
                            "eur" | "euros" | "euro" => {
                                unit = Some(FactUnit::CurrencyEur);
                                raw_end = after_num + word_end + w2_end;
                            }
                            _ => {}
                        }
                    }
                }
            }

            // Bare 4-digit year in range `1900..=2100` (e.g. "released in 2024").
            if unit.is_none()
                && !has_dot
                && num_len == 4
                && (1900.0..=2100.0).contains(&base_val)
                && !sentence[num_start..after_num].contains(',')
            {
                let next_ok = rest.is_empty()
                    || rest
                        .chars()
                        .next()
                        .is_some_and(|c| !c.is_alphanumeric() || is_cjk_char(c));
                if next_ok {
                    unit = Some(FactUnit::Year);
                }
            }

            if let Some(resolved_unit) = unit {
                let raw_slice = sentence[i..raw_end].trim();
                let normalized_value = base_val * multiplier;
                if normalized_value.is_finite() {
                    facts.push(ExtractedFact {
                        source_index,
                        url: url.to_owned(),
                        host: host.clone(),
                        unit: resolved_unit,
                        normalized_value,
                        raw_value: raw_slice.to_owned(),
                        anchors: anchors.clone(),
                    });
                }
            }

            i = raw_end.max(i + 1);
        }
    }

    facts
}

fn shared_anchors(a: &[String], b: &[String]) -> Vec<String> {
    let mut shared = Vec::new();
    for tok in a {
        if b.contains(tok) && !shared.contains(tok) {
            shared.push(tok.clone());
        }
    }
    shared
}

fn values_conflict(unit: FactUnit, a: f64, b: f64, cfg: &ConflictDetectorConfig) -> bool {
    let diff = (a - b).abs();
    match unit {
        FactUnit::Year => diff >= 1.0,
        FactUnit::Percent => {
            let denom = a.abs().max(b.abs()).max(1e-9);
            diff >= cfg.percent_abs_tolerance && (diff / denom >= 0.05 || diff >= 2.0)
        }
        _ => {
            let denom = a.abs().max(b.abs()).max(1e-9);
            diff / denom >= cfg.relative_tolerance
        }
    }
}

/// Detect cross-source numeric, unit, and date/year conflicts across 2+ sources.
pub fn detect_numeric_conflicts(
    sources: &[ConflictSourceInput<'_>],
    config: &ConflictDetectorConfig,
) -> Vec<DetectedConflict> {
    if sources.len() < 2 || config.max_conflicts == 0 {
        return Vec::new();
    }

    let mut by_unit: HashMap<FactUnit, Vec<ExtractedFact>> = HashMap::new();
    let canon_urls: Vec<String> = sources.iter().map(|s| canonicalize_url(s.url)).collect();

    for (idx, src) in sources.iter().enumerate() {
        for fact in extract_source_facts(idx, src.url, src.title, src.text) {
            by_unit.entry(fact.unit).or_default().push(fact);
        }
    }

    let mut conflicts: Vec<DetectedConflict> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();

    for (unit, unit_facts) in by_unit {
        if unit_facts.len() < 2 {
            continue;
        }
        for i in 0..unit_facts.len() {
            for j in (i + 1)..unit_facts.len() {
                let fa = &unit_facts[i];
                let fb = &unit_facts[j];
                if fa.source_index == fb.source_index
                    || canon_urls[fa.source_index] == canon_urls[fb.source_index]
                {
                    continue;
                }
                if !values_conflict(unit, fa.normalized_value, fb.normalized_value, config) {
                    continue;
                }
                let shared = shared_anchors(&fa.anchors, &fb.anchors);
                if shared.is_empty() {
                    continue;
                }
                let union_len = fa.anchors.len() + fb.anchors.len() - shared.len();
                let jaccard = if union_len == 0 {
                    0.0
                } else {
                    shared.len() as f64 / union_len as f64
                };
                let strong_single = shared.iter().any(|s| {
                    if s.is_ascii() {
                        s.len() >= 4
                    } else {
                        s.chars().count() >= 2
                    }
                });
                if shared.len() < 2 && !(jaccard >= 0.35 && strong_single) {
                    continue;
                }

                let subject_terms: Vec<&str> = shared.iter().take(3).map(String::as_str).collect();
                let subject = subject_terms.join(" / ");
                let mut key_terms = subject_terms;
                key_terms.sort_unstable();
                let dedup_key = format!("{}:{}", unit.as_str(), key_terms.join("|"));
                if !seen_keys.insert(dedup_key) {
                    continue;
                }

                conflicts.push(DetectedConflict {
                    subject,
                    unit,
                    source_a: ConflictClaim {
                        url: fa.url.clone(),
                        host: fa.host.clone(),
                        raw_value: fa.raw_value.clone(),
                        normalized_value: fa.normalized_value,
                    },
                    source_b: ConflictClaim {
                        url: fb.url.clone(),
                        host: fb.host.clone(),
                        raw_value: fb.raw_value.clone(),
                        normalized_value: fb.normalized_value,
                    },
                });
                if conflicts.len() >= config.max_conflicts {
                    return conflicts;
                }
            }
        }
    }

    conflicts
}

/// Format detected conflicts as a compact Markdown `[CONFLICT]` diagnostic block
/// appended to `rustscrapling research --format md` output.
pub fn format_conflicts_markdown(conflicts: &[DetectedConflict]) -> Option<String> {
    if conflicts.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(conflicts.len() * 128 + 64);
    out.push_str("## [CONFLICT] Cross-source numeric/date disagreements\n");
    for c in conflicts {
        let host_a = if c.source_a.host.is_empty() {
            c.source_a.url.as_str()
        } else {
            c.source_a.host.as_str()
        };
        let host_b = if c.source_b.host.is_empty() {
            c.source_b.url.as_str()
        } else {
            c.source_b.host.as_str()
        };
        out.push_str(&format!(
            "- **[CONFLICT]** `{}` ({}): **{}** ({}) vs **{}** ({})\n",
            c.subject,
            c.unit.as_str(),
            c.source_a.raw_value,
            host_a,
            c.source_b.raw_value,
            host_b,
        ));
    }
    Some(out)
}

/// Serialize detected conflicts for `research_summary` JSON telemetry.
pub fn conflicts_to_json(conflicts: &[DetectedConflict]) -> Value {
    json!(conflicts
        .iter()
        .map(|c| {
            json!({
                "tag": "[CONFLICT]",
                "subject": c.subject,
                "unit": c.unit.as_str(),
                "source_a": {
                    "url": c.source_a.url,
                    "host": c.source_a.host,
                    "value": c.source_a.raw_value,
                    "normalized": c.source_a.normalized_value,
                },
                "source_b": {
                    "url": c.source_b.url,
                    "host": c.source_b.host,
                    "value": c.source_b.raw_value,
                    "normalized": c.source_b.normalized_value,
                },
            })
        })
        .collect::<Vec<_>>())
}
