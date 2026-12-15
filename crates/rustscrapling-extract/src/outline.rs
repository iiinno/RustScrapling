//! Shared Markdown heading outline and section extraction (#246, #264).
//!
//! Designed for progressive retrieval by AI agents: fetch a lightweight heading
//! outline (with slug `id`, `chars`, `estimated_tokens`, and a short `preview`)
//! first, then retrieve only the targeted section by 1-based index, slug `id`,
//! or case-insensitive heading substring.

use std::collections::HashMap;

use serde::Serialize;

const DEFAULT_PREVIEW_CHARS: usize = 60;

/// A parsed Markdown section including its full slice and byte range.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarkdownSection {
    pub index: usize,
    pub level: u8,
    pub id: String,
    pub title: String,
    pub chars: usize,
    pub estimated_tokens: usize,
    pub preview: String,
    pub content: String,
    pub start_byte: usize,
    pub end_byte: usize,
}

/// Lightweight outline entry serialized for `--outline` / MCP `outline` mode.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct OutlineSection {
    pub index: usize,
    pub level: u8,
    pub id: String,
    pub title: String,
    pub chars: usize,
    pub estimated_tokens: usize,
    pub preview: String,
}

/// Summary outline for an entire Markdown document.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct DocumentOutline {
    pub total_chars: usize,
    pub total_estimated_tokens: usize,
    pub section_count: usize,
    pub sections: Vec<OutlineSection>,
}

/// Error returned when a section selector cannot be resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SectionSelectError {
    EmptyQuery,
    IndexOutOfRange {
        query: String,
        available: usize,
        available_ids: Vec<String>,
    },
    NotFound {
        query: String,
        available: usize,
        available_ids: Vec<String>,
    },
}

#[derive(Clone, Debug)]
struct HeadingAnchor {
    level: u8,
    title: String,
    start_byte: usize,
}

#[derive(Clone, Copy, Debug)]
struct Fence {
    marker: u8,
    len: usize,
}

/// Deterministic lightweight token count heuristic (ASCII ~4 chars/tok,
/// non-ASCII ~1.5 chars/tok).
#[inline]
pub fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    if text.is_ascii() {
        return text.len().div_ceil(4).max(1);
    }
    let mut ascii_chars = 0usize;
    let mut non_ascii_chars = 0usize;
    for &b in text.as_bytes() {
        if b < 0x80 {
            ascii_chars += 1;
        } else if b >= 0xC0 {
            non_ascii_chars += 1;
        }
    }
    let ascii_tokens = ascii_chars.div_ceil(4);
    let non_ascii_tokens = (non_ascii_chars * 2).div_ceil(3);
    (ascii_tokens + non_ascii_tokens).max(1)
}

/// Strip Markdown link wrappers (`[Label](https://...)` -> `Label`) commonly
/// emitted by documentation generators (mdBook, Sphinx, Docusaurus, GitHub)
/// inside headings so outlines and `--section` slugs stay clean and short.
pub fn strip_heading_links(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    let bytes = title.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            if let Some(rel_close) = title[i + 1..].find("](") {
                let label_start = i + 1;
                let label_end = label_start + rel_close;
                let url_start = label_end + 2;
                if let Some(rel_paren) = title[url_start..].find(')') {
                    out.push_str(&title[label_start..label_end]);
                    i = url_start + rel_paren + 1;
                    continue;
                }
            }
        }
        let ch = title[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out.trim().to_owned()
}

/// Normalize a heading title into a URL/CLI-friendly slug preserving Unicode
/// alphanumerics (including CJK).
pub fn slugify_heading(title: &str) -> String {
    let cleaned = strip_heading_links(title);
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in cleaned.chars() {
        if ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                slug.push(lower);
            }
            prev_dash = false;
        } else if !slug.is_empty() && !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        "section".to_owned()
    } else {
        slug
    }
}

fn strip_line_ending(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

fn parse_fence_open(line: &str) -> Option<Fence> {
    let leading_spaces = line.bytes().take_while(|&b| b == b' ').count();
    if leading_spaces > 3 {
        return None;
    }
    let rest = &line[leading_spaces..];
    let first = *rest.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let len = rest.bytes().take_while(|&b| b == first).count();
    if len < 3 {
        return None;
    }
    let info = &rest[len..];
    if first == b'`' && info.as_bytes().contains(&b'`') {
        return None;
    }
    Some(Fence { marker: first, len })
}

fn is_fence_close(line: &str, fence: Fence) -> bool {
    let leading_spaces = line.bytes().take_while(|&b| b == b' ').count();
    if leading_spaces > 3 {
        return false;
    }
    let rest = &line[leading_spaces..];
    let len = rest.bytes().take_while(|&b| b == fence.marker).count();
    if len < fence.len {
        return false;
    }
    rest[len..].bytes().all(|b| b == b' ' || b == b'\t')
}

fn parse_atx_heading(line: &str) -> Option<(u8, String)> {
    let leading_spaces = line.bytes().take_while(|&b| b == b' ').count();
    if leading_spaces > 3 {
        return None;
    }
    let rest = &line[leading_spaces..];
    let hashes = rest.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let after = &rest[hashes..];
    if !after.is_empty() && !after.starts_with(' ') && !after.starts_with('\t') {
        return None;
    }
    let mut title = after.trim_matches([' ', '\t']);
    let without_closing = title.trim_end_matches('#');
    if without_closing.len() < title.len() {
        if without_closing.is_empty() {
            title = "";
        } else if without_closing.ends_with(' ') || without_closing.ends_with('\t') {
            title = without_closing.trim_end_matches([' ', '\t']);
        }
    }
    if title.is_empty() {
        return None;
    }
    let cleaned = strip_heading_links(title);
    if cleaned.is_empty() {
        return None;
    }
    Some((hashes as u8, cleaned))
}

fn parse_setext_underline(line: &str) -> Option<u8> {
    let leading_spaces = line.bytes().take_while(|&b| b == b' ').count();
    if leading_spaces > 3 {
        return None;
    }
    let trimmed = line[leading_spaces..].trim_end_matches([' ', '\t']);
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.bytes().all(|b| b == b'=') {
        Some(1)
    } else if trimmed.bytes().all(|b| b == b'-') {
        Some(2)
    } else {
        None
    }
}

fn is_setext_candidate(line: &str) -> bool {
    let leading_spaces = line.bytes().take_while(|&b| b == b' ').count();
    if leading_spaces > 3 {
        return false;
    }
    let trimmed = line[leading_spaces..].trim_matches([' ', '\t']);
    if trimmed.is_empty() {
        return false;
    }
    !trimmed.starts_with('>')
        && !trimmed.starts_with("- ")
        && !trimmed.starts_with("* ")
        && !trimmed.starts_with("+ ")
        && !trimmed.starts_with('|')
        && !trimmed.starts_with('<')
        && parse_setext_underline(line).is_none()
}

fn build_preview(section_slice: &str, max_chars: usize) -> String {
    let mut lines = section_slice.lines();
    // Skip the heading line itself (and optional setext underline).
    if let Some(first) = lines.next() {
        let is_atx = parse_atx_heading(first).is_some();
        let mut body_parts: Vec<&str> = Vec::new();
        let mut skipped_underline = is_atx;
        for line in lines {
            let trimmed = line.trim();
            if !skipped_underline {
                skipped_underline = true;
                if parse_setext_underline(trimmed).is_some() {
                    continue;
                }
            }
            if !trimmed.is_empty() {
                body_parts.push(trimmed);
                if body_parts.iter().map(|s| s.len()).sum::<usize>() > max_chars * 4 {
                    break;
                }
            }
        }
        let joined = body_parts.join(" ");
        let normalized: String = joined.split_whitespace().collect::<Vec<_>>().join(" ");
        let char_count = normalized.chars().count();
        if char_count <= max_chars {
            normalized
        } else {
            let mut truncated: String = normalized
                .chars()
                .take(max_chars.saturating_sub(1))
                .collect();
            truncated.push('…');
            truncated
        }
    } else {
        String::new()
    }
}

/// Parse ordered Markdown sections while ignoring `#` lines inside fenced
/// code blocks (`` ``` `` / `~~~`) and YAML frontmatter.
pub fn parse_markdown_sections(markdown: &str) -> Vec<MarkdownSection> {
    let mut anchors: Vec<HeadingAnchor> = Vec::new();
    let mut fence: Option<Fence> = None;
    let mut prev_candidate: Option<(usize, String)> = None;
    let mut in_yaml_frontmatter = false;
    let mut offset = 0usize;

    for (line_idx, raw_line) in markdown.split_inclusive('\n').enumerate() {
        let line = strip_line_ending(raw_line);
        let line_start = offset;
        offset += raw_line.len();

        if line_idx == 0 && line.trim_end_matches([' ', '\t']) == "---" {
            in_yaml_frontmatter = true;
            prev_candidate = None;
            continue;
        }
        if in_yaml_frontmatter {
            let trimmed = line.trim_end_matches([' ', '\t']);
            if trimmed == "---" || trimmed == "..." {
                in_yaml_frontmatter = false;
            }
            continue;
        }

        if let Some(active) = fence {
            if is_fence_close(line, active) {
                fence = None;
            }
            prev_candidate = None;
            continue;
        }

        if let Some(opened) = parse_fence_open(line) {
            fence = Some(opened);
            prev_candidate = None;
            continue;
        }

        if let Some((level, title)) = parse_atx_heading(line) {
            anchors.push(HeadingAnchor {
                level,
                title,
                start_byte: line_start,
            });
            prev_candidate = None;
            continue;
        }

        if let Some((prev_start, prev_title)) = prev_candidate.take() {
            if let Some(level) = parse_setext_underline(line) {
                anchors.push(HeadingAnchor {
                    level,
                    title: prev_title,
                    start_byte: prev_start,
                });
                continue;
            }
        }

        if is_setext_candidate(line) {
            let title = line.trim_matches([' ', '\t']).to_owned();
            prev_candidate = Some((line_start, title));
        }
    }

    let mut slug_counts: HashMap<String, usize> = HashMap::new();
    anchors
        .iter()
        .enumerate()
        .map(|(idx, anchor)| {
            let end_byte = anchors[idx + 1..]
                .iter()
                .find(|next| next.level <= anchor.level)
                .map_or(markdown.len(), |next| next.start_byte);
            let slice = markdown[anchor.start_byte..end_byte].trim_end();
            let base_slug = slugify_heading(&anchor.title);
            let count = slug_counts.entry(base_slug.clone()).or_insert(0);
            *count += 1;
            let id = if *count == 1 {
                base_slug
            } else {
                format!("{base_slug}-{}", *count)
            };
            MarkdownSection {
                index: idx + 1,
                level: anchor.level,
                id,
                title: anchor.title.clone(),
                chars: slice.chars().count(),
                estimated_tokens: estimate_tokens(slice),
                preview: build_preview(slice, DEFAULT_PREVIEW_CHARS),
                content: slice.to_owned(),
                start_byte: anchor.start_byte,
                end_byte,
            }
        })
        .collect()
}

/// Build a lightweight [`DocumentOutline`] from Markdown text.
pub fn extract_outline(markdown: &str) -> DocumentOutline {
    let sections: Vec<OutlineSection> = parse_markdown_sections(markdown)
        .into_iter()
        .map(|s| OutlineSection {
            index: s.index,
            level: s.level,
            id: s.id,
            title: s.title,
            chars: s.chars,
            estimated_tokens: s.estimated_tokens,
            preview: s.preview,
        })
        .collect();
    DocumentOutline {
        total_chars: markdown.chars().count(),
        total_estimated_tokens: estimate_tokens(markdown),
        section_count: sections.len(),
        sections,
    }
}

/// Result of filtering a Markdown document to passages matching a search query.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct QueryFilterResult {
    pub query: String,
    pub terms: Vec<String>,
    pub total_matches: usize,
    pub shown_matches: usize,
    pub total_blocks: usize,
    pub markdown: String,
}

const MAX_QUERY_SHOWN_MATCHES: usize = 15;
const LARGE_BLOCK_SPLIT_CHARS: usize = 1_500;

fn strip_section_prefix(needle: &str) -> &str {
    let s = needle.trim_start_matches('#').trim();
    for prefix in [
        "section-",
        "section ",
        "section.",
        "sec-",
        "sec ",
        "sec.",
        "chapter-",
        "chapter ",
        "appendix-",
        "appendix ",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                return trimmed;
            }
        }
    }
    s
}

fn compact_alnum(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Result of resolving a single or comma-separated `--section` selector (#318).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectionSelection<'a> {
    /// Resolved sections in caller order, with duplicate and nested child sections removed.
    pub sections: Vec<&'a MarkdownSection>,
    /// 1-based indices of child sections omitted because a selected ancestor already includes them.
    pub omitted_nested_indices: Vec<usize>,
    /// Human-readable notes when a partial match hit multiple headings or nested sections were folded.
    pub notes: Vec<String>,
}

/// Returns the digit slice if `token` is a bare 1-based index (`"1"`) or `#`-prefixed index (`"#1"`).
fn parse_index_token(token: &str) -> Option<&str> {
    let trimmed = token.trim();
    let digits = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
        Some(digits)
    } else {
        None
    }
}

/// Resolve a section by (1) 1-based numeric index (`1` or `#1`), (2) exact slug `id`,
/// (3) exact case-insensitive heading title, (4) normalized RFC/numeric slug
/// or prefix match (e.g. `section-3.1`, `3.1`, `3-1`, `#section-3.1`),
/// (5) case-insensitive substring of title or slug `id`, or (6) all-token
/// fuzzy match across heading slug tokens.
pub fn select_section<'a>(
    sections: &'a [MarkdownSection],
    query: &str,
) -> Result<&'a MarkdownSection, SectionSelectError> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err(SectionSelectError::EmptyQuery);
    }

    let available_ids =
        || -> Vec<String> { sections.iter().take(10).map(|s| s.id.clone()).collect() };

    if let Some(digits) = parse_index_token(trimmed) {
        let index = digits.parse::<usize>().ok().unwrap_or(0);
        if index >= 1 && index <= sections.len() {
            return Ok(&sections[index - 1]);
        }
        return Err(SectionSelectError::IndexOutOfRange {
            query: trimmed.to_owned(),
            available: sections.len(),
            available_ids: available_ids(),
        });
    }

    let needle = trimmed.to_lowercase();
    if let Some(exact_id) = sections.iter().find(|s| s.id == needle) {
        return Ok(exact_id);
    }
    if let Some(exact_title) = sections.iter().find(|s| s.title.to_lowercase() == needle) {
        return Ok(exact_title);
    }

    // Normalized slug / RFC section-number prefix match (e.g. `section-3.1`,
    // `3.1`, `3-1`, `#section-3.1` -> `3-1-discovering-an-http-3-endpoint`).
    let stripped = strip_section_prefix(&needle);
    let has_alnum = stripped.chars().any(char::is_alphanumeric);
    let query_slug = if has_alnum {
        slugify_heading(stripped)
    } else {
        String::new()
    };
    if !query_slug.is_empty() {
        if let Some(exact_slug) = sections.iter().find(|s| s.id == query_slug) {
            return Ok(exact_slug);
        }
        if stripped != needle {
            if let Some(exact_stripped_title) =
                sections.iter().find(|s| s.title.to_lowercase() == stripped)
            {
                return Ok(exact_stripped_title);
            }
        }
        let slug_prefix = format!("{query_slug}-");
        if let Some(prefix_match) = sections.iter().find(|s| s.id.starts_with(&slug_prefix)) {
            return Ok(prefix_match);
        }
    }

    // Literal substring match on title or slug id.
    if let Some(partial) = sections
        .iter()
        .find(|s| s.title.to_lowercase().contains(&needle) || s.id.contains(&needle))
    {
        return Ok(partial);
    }
    if !query_slug.is_empty() && (stripped != needle || query_slug != needle) {
        if let Some(partial_slug) = sections
            .iter()
            .find(|s| s.title.to_lowercase().contains(stripped) || s.id.contains(&query_slug))
        {
            return Ok(partial_slug);
        }
    }

    // All-token fuzzy match across heading slug tokens (including compact
    // alphanumeric fallback for forms like `http3` <-> `http-3`).
    if !query_slug.is_empty() {
        let tokens: Vec<&str> = query_slug.split('-').filter(|t| !t.is_empty()).collect();
        if !tokens.is_empty() {
            let mut best: Option<(&MarkdownSection, usize)> = None;
            for sec in sections {
                let sec_tokens: Vec<&str> = sec.id.split('-').filter(|t| !t.is_empty()).collect();
                let sec_compact = compact_alnum(&sec.id);
                let all_match = tokens.iter().all(|tok| {
                    sec_tokens.iter().any(|st| st == tok)
                        || (tok.chars().count() >= 3
                            && (sec_tokens
                                .iter()
                                .any(|st| st.starts_with(tok) || st.contains(tok))
                                || sec_compact.contains(tok)))
                });
                if all_match {
                    let extra = sec_tokens.len().saturating_sub(tokens.len());
                    if best.is_none_or(|(_, prev_extra)| extra < prev_extra) {
                        best = Some((sec, extra));
                    }
                }
            }
            if let Some((matched, _)) = best {
                return Ok(matched);
            }
        }
    }

    Err(SectionSelectError::NotFound {
        query: trimmed.to_owned(),
        available: sections.len(),
        available_ids: available_ids(),
    })
}

/// Detect whether a single non-exact selector matched more than one heading by
/// prefix or substring so callers can record an ambiguity note (#318).
fn ambiguous_match_note(
    sections: &[MarkdownSection],
    raw_part: &str,
    picked: &MarkdownSection,
) -> Option<String> {
    let trimmed = raw_part.trim();
    if parse_index_token(trimmed).is_some() {
        return None;
    }
    let needle = trimmed.to_lowercase();
    if sections
        .iter()
        .any(|s| s.id == needle || s.title.to_lowercase() == needle)
    {
        return None;
    }
    let stripped = strip_section_prefix(&needle);
    let query_slug = if stripped.chars().any(char::is_alphanumeric) {
        slugify_heading(stripped)
    } else {
        String::new()
    };
    if !query_slug.is_empty()
        && sections.iter().any(|s| {
            s.id == query_slug || (stripped != needle && s.title.to_lowercase() == stripped)
        })
    {
        return None;
    }
    let count = sections
        .iter()
        .filter(|s| {
            s.title.to_lowercase().contains(&needle)
                || s.id.contains(&needle)
                || (!query_slug.is_empty()
                    && (s.id.starts_with(&format!("{query_slug}-"))
                        || s.id.contains(&query_slug)
                        || s.title.to_lowercase().contains(stripped)))
        })
        .count();
    if count > 1 {
        Some(format!(
            "selector '{trimmed}' partially matched {count} headings; picked [{}] '{}' (id={})",
            picked.index, picked.title, picked.id
        ))
    } else {
        None
    }
}

/// Resolve one or more comma-separated `--section` selectors with:
/// - comma-separated numeric index lists (`1,2`, `1, 2`, `#1,#2`) always parsed
///   as indices rather than partial heading/slug matches (e.g. `1-2` or `4,500`),
/// - ancestor/descendant deduplication so selecting a parent and its child
///   never duplicates the child body, and
/// - notes for omitted nested sections and ambiguous partial matches (#318).
pub fn select_sections<'a>(
    sections: &'a [MarkdownSection],
    query: &str,
) -> Result<SectionSelection<'a>, SectionSelectError> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err(SectionSelectError::EmptyQuery);
    }

    let mut raw_picks: Vec<(&str, &'a MarkdownSection)> = Vec::new();
    if trimmed.contains(',') {
        let parts: Vec<&str> = trimmed
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .collect();
        let all_indices = !parts.is_empty() && parts.iter().all(|p| parse_index_token(p).is_some());
        if all_indices {
            for part in parts {
                let sec = select_section(sections, part)?;
                raw_picks.push((part, sec));
            }
        } else {
            let needle = trimmed.to_lowercase();
            let exact_single = sections
                .iter()
                .find(|s| s.id == needle || s.title.to_lowercase() == needle);
            if let Some(sec) = exact_single {
                raw_picks.push((trimmed, sec));
            } else if parts.len() >= 2 {
                let mut multi = Vec::with_capacity(parts.len());
                let mut all_ok = true;
                for &part in &parts {
                    match select_section(sections, part) {
                        Ok(sec) => multi.push((part, sec)),
                        Err(_) => {
                            all_ok = false;
                            break;
                        }
                    }
                }
                if all_ok {
                    raw_picks = multi;
                } else {
                    let sec = select_section(sections, trimmed)?;
                    raw_picks.push((trimmed, sec));
                }
            } else {
                let sec = select_section(sections, trimmed)?;
                raw_picks.push((trimmed, sec));
            }
        }
    } else {
        let sec = select_section(sections, trimmed)?;
        raw_picks.push((trimmed, sec));
    }

    let mut notes = Vec::new();
    let mut unique: Vec<&'a MarkdownSection> = Vec::with_capacity(raw_picks.len());
    let mut seen = std::collections::HashSet::new();
    for (part, sec) in raw_picks {
        if let Some(note) = ambiguous_match_note(sections, part, sec) {
            notes.push(note);
        }
        if seen.insert(sec.index) {
            unique.push(sec);
        }
    }

    // Drop any section whose byte span is strictly enclosed by another selected
    // ancestor section so the child body is never emitted twice.
    let mut deduped: Vec<&'a MarkdownSection> = Vec::with_capacity(unique.len());
    let mut omitted_nested_indices = Vec::new();
    for &sec in &unique {
        if let Some(&ancestor) = unique.iter().find(|&&other| {
            other.index != sec.index
                && other.start_byte <= sec.start_byte
                && sec.end_byte <= other.end_byte
        }) {
            omitted_nested_indices.push(sec.index);
            notes.push(format!(
                "omitted nested section [{}] '{}' (already included in ancestor [{}] '{}')",
                sec.index, sec.title, ancestor.index, ancestor.title
            ));
        } else {
            deduped.push(sec);
        }
    }

    Ok(SectionSelection {
        sections: deduped,
        omitted_nested_indices,
        notes,
    })
}

/// Parse a `--query` string into deduplicated, lowercased search terms and
/// quoted phrases (supporting `"exact phrase"`, whitespace, and comma separators).
pub fn parse_query_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    let mut chars = query.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() || ch == ',' || ch == ';' {
            chars.next();
            continue;
        }
        let raw = if ch == '"' || ch == '\'' {
            let quote = ch;
            chars.next();
            let mut buf = String::new();
            for c in chars.by_ref() {
                if c == quote {
                    break;
                }
                buf.push(c);
            }
            buf
        } else {
            let mut buf = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() || c == ',' || c == ';' {
                    break;
                }
                buf.push(c);
                chars.next();
            }
            buf
        };
        let norm = raw.trim().to_lowercase();
        if !norm.is_empty() && !terms.contains(&norm) {
            terms.push(norm);
        }
    }
    terms
}

#[derive(Clone, Debug)]
struct MarkdownBlock {
    order: usize,
    heading: Option<String>,
    text: String,
    is_first_in_section: bool,
}

fn push_block_with_splitting(
    blocks: &mut Vec<MarkdownBlock>,
    heading: &Option<String>,
    raw_block: &str,
    is_code_fence: bool,
    section_has_block: &mut bool,
) {
    let trimmed = raw_block.trim();
    if trimmed.is_empty() {
        return;
    }
    if trimmed.chars().count() <= LARGE_BLOCK_SPLIT_CHARS {
        let order = blocks.len();
        blocks.push(MarkdownBlock {
            order,
            heading: heading.clone(),
            text: trimmed.to_owned(),
            is_first_in_section: !*section_has_block,
        });
        *section_has_block = true;
        return;
    }

    // Giant `<pre>` / fenced code blocks (common on plain-text HTML RFCs like
    // RFC 8446) are split by blank lines into paragraph chunks so `--query`
    // returns only matching passages instead of the top copyright header.
    if is_code_fence {
        let lines: Vec<&str> = trimmed.lines().collect();
        let inner = if lines.len() >= 2
            && parse_fence_open(lines[0]).is_some()
            && lines.last().is_some_and(|l| {
                l.trim_start().starts_with("```") || l.trim_start().starts_with("~~~")
            }) {
            &lines[1..lines.len() - 1]
        } else {
            &lines[..]
        };
        let mut para: Vec<&str> = Vec::new();
        let mut flush_para = |p: &mut Vec<&str>| {
            if p.is_empty() {
                return;
            }
            for chunk in p.chunks(12) {
                let piece = chunk.join("\n");
                let piece_trimmed = piece.trim();
                if piece_trimmed.is_empty() {
                    continue;
                }
                let order = blocks.len();
                blocks.push(MarkdownBlock {
                    order,
                    heading: heading.clone(),
                    text: piece_trimmed.to_owned(),
                    is_first_in_section: !*section_has_block,
                });
                *section_has_block = true;
            }
            p.clear();
        };
        for &line in inner {
            if line.trim().is_empty() {
                flush_para(&mut para);
            } else {
                para.push(line);
            }
        }
        flush_para(&mut para);
        return;
    }

    let lines: Vec<&str> = trimmed.lines().collect();
    if lines.len() <= 5 {
        let order = blocks.len();
        blocks.push(MarkdownBlock {
            order,
            heading: heading.clone(),
            text: trimmed.to_owned(),
            is_first_in_section: !*section_has_block,
        });
        *section_has_block = true;
        return;
    }

    // Markdown table: keep header + separator attached to each row chunk.
    let is_table = lines.len() >= 3
        && lines[0].trim().starts_with('|')
        && lines[1].trim().starts_with('|')
        && lines[1].contains("---");
    if is_table {
        let header = format!("{}\n{}", lines[0], lines[1]);
        for chunk in lines[2..].chunks(4) {
            let order = blocks.len();
            blocks.push(MarkdownBlock {
                order,
                heading: heading.clone(),
                text: format!("{header}\n{}", chunk.join("\n")),
                is_first_in_section: !*section_has_block,
            });
            *section_has_block = true;
        }
        return;
    }

    // Large non-table block (e.g. long bullet list): split into 5-line windows.
    for chunk in lines.chunks(5) {
        let piece = chunk.join("\n");
        if piece.trim().is_empty() {
            continue;
        }
        let order = blocks.len();
        blocks.push(MarkdownBlock {
            order,
            heading: heading.clone(),
            text: piece,
            is_first_in_section: !*section_has_block,
        });
        *section_has_block = true;
    }
}

fn segment_markdown_blocks(markdown: &str) -> Vec<MarkdownBlock> {
    let mut blocks: Vec<MarkdownBlock> = Vec::new();
    let mut current_heading: Option<String> = None;
    let mut section_has_block = false;
    let mut in_yaml_frontmatter = false;
    let mut fence: Option<Fence> = None;
    let mut current_lines: Vec<String> = Vec::new();
    let mut prev_setext_candidate: Option<String> = None;

    let flush_current = |lines: &mut Vec<String>,
                         blocks: &mut Vec<MarkdownBlock>,
                         heading: &Option<String>,
                         is_code: bool,
                         has_block: &mut bool| {
        if !lines.is_empty() {
            let joined = lines.join("\n");
            lines.clear();
            push_block_with_splitting(blocks, heading, &joined, is_code, has_block);
        }
    };

    for (line_idx, raw_line) in markdown.split_inclusive('\n').enumerate() {
        let line = strip_line_ending(raw_line);

        if line_idx == 0 && line.trim_end_matches([' ', '\t']) == "---" {
            in_yaml_frontmatter = true;
            continue;
        }
        if in_yaml_frontmatter {
            let trimmed = line.trim_end_matches([' ', '\t']);
            if trimmed == "---" || trimmed == "..." {
                in_yaml_frontmatter = false;
            }
            continue;
        }

        if let Some(active) = fence {
            current_lines.push(line.to_owned());
            if is_fence_close(line, active) {
                fence = None;
                flush_current(
                    &mut current_lines,
                    &mut blocks,
                    &current_heading,
                    true,
                    &mut section_has_block,
                );
            }
            prev_setext_candidate = None;
            continue;
        }

        if let Some(opened) = parse_fence_open(line) {
            flush_current(
                &mut current_lines,
                &mut blocks,
                &current_heading,
                false,
                &mut section_has_block,
            );
            fence = Some(opened);
            current_lines.push(line.to_owned());
            prev_setext_candidate = None;
            continue;
        }

        if let Some((level, title)) = parse_atx_heading(line) {
            flush_current(
                &mut current_lines,
                &mut blocks,
                &current_heading,
                false,
                &mut section_has_block,
            );
            current_heading = Some(format!("{} {title}", "#".repeat(usize::from(level))));
            section_has_block = false;
            prev_setext_candidate = None;
            continue;
        }

        if let Some(prev_title) = prev_setext_candidate.take() {
            if let Some(level) = parse_setext_underline(line) {
                // Remove the candidate line that was pushed to current_lines.
                current_lines.pop();
                flush_current(
                    &mut current_lines,
                    &mut blocks,
                    &current_heading,
                    false,
                    &mut section_has_block,
                );
                let cleaned = strip_heading_links(&prev_title);
                current_heading = Some(format!("{} {cleaned}", "#".repeat(usize::from(level))));
                section_has_block = false;
                continue;
            }
        }

        if line.trim().is_empty() {
            flush_current(
                &mut current_lines,
                &mut blocks,
                &current_heading,
                false,
                &mut section_has_block,
            );
            prev_setext_candidate = None;
            continue;
        }

        if is_setext_candidate(line) {
            prev_setext_candidate = Some(line.trim_matches([' ', '\t']).to_owned());
        }
        current_lines.push(line.to_owned());
    }

    flush_current(
        &mut current_lines,
        &mut blocks,
        &current_heading,
        fence.is_some(),
        &mut section_has_block,
    );

    blocks
}

/// Filter a Markdown document to only the passages matching `query` terms,
/// preserving each passage's section heading context and ranking highest
/// multi-term overlap first so `--max-chars` never clips the best hits.
/// Strip Markdown link/image URL targets (`[label](url)` -> `label`) for query
/// scoring so URLs like `https://crates.io/crates/reqwest` do not cause false
/// keyword matches.
fn strip_markdown_link_urls(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            // Find matching closing `]` followed immediately by `(`.
            if let Some(close_bracket_rel) = text[i + 1..].find(']') {
                let close_bracket = i + 1 + close_bracket_rel;
                if bytes.get(close_bracket + 1) == Some(&b'(') {
                    // Find matching `)` (simple balanced depth for nested parens in URLs).
                    let mut depth = 1usize;
                    let mut j = close_bracket + 2;
                    while j < bytes.len() && depth > 0 {
                        match bytes[j] {
                            b'(' => depth += 1,
                            b')' => depth -= 1,
                            b'\n' => break,
                            _ => {}
                        }
                        j += 1;
                    }
                    if depth == 0 {
                        out.push_str(&text[i + 1..close_bracket]);
                        i = j;
                        continue;
                    }
                }
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_query_stopword(term: &str) -> bool {
    matches!(
        term,
        "the"
            | "and"
            | "for"
            | "with"
            | "from"
            | "into"
            | "out"
            | "are"
            | "was"
            | "not"
            | "no"
            | "new"
            | "has"
            | "have"
            | "this"
            | "that"
            | "its"
            | "can"
            | "use"
            | "all"
            | "one"
            | "more"
            | "also"
            | "when"
            | "what"
            | "how"
            | "why"
            | "who"
            | "where"
    )
}

fn is_high_signal_identifier(term: &str) -> bool {
    term.bytes()
        .any(|b| b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.' | b'/'))
}

/// Count occurrences of `term` in lowercase `haystack`. Short terms (`<= 3` chars
/// without spaces) require alphanumeric word boundaries so `"out"` does not match
/// `"about"`/`"without"` and `"no"` does not match `"known"`.
fn count_term_matches(haystack: &str, term: &str) -> usize {
    if term.is_empty() {
        return 0;
    }
    let require_boundary = term.len() <= 3 && !term.contains(char::is_whitespace);
    if !require_boundary {
        return haystack.matches(term).count();
    }
    let mut count = 0usize;
    let mut search_from = 0usize;
    while let Some(rel) = haystack[search_from..].find(term) {
        let start = search_from + rel;
        let end = start + term.len();
        let before_ok = haystack[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric());
        let after_ok = haystack[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric());
        if before_ok && after_ok {
            count += 1;
        }
        search_from = end;
    }
    count
}

fn first_match_byte_offset(haystack_lower: &str, term: &str) -> Option<usize> {
    if term.is_empty() {
        return None;
    }
    let require_boundary = term.len() <= 3 && !term.contains(char::is_whitespace);
    let mut search_from = 0usize;
    while let Some(rel) = haystack_lower[search_from..].find(term) {
        let start = search_from + rel;
        let end = start + term.len();
        if !require_boundary {
            return Some(start);
        }
        let before_ok = haystack_lower[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric());
        let after_ok = haystack_lower[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric());
        if before_ok && after_ok {
            return Some(start);
        }
        search_from = end;
    }
    None
}

/// For long prose blocks (`> 700` chars, excluding Markdown tables and fenced
/// code blocks), extract a clean word-bounded snippet window centered on the
/// highest-weight matched term so giant paragraphs don't starve `--max-chars`.
fn excerpt_long_matched_block(text: &str, weighted_terms: &[(String, f64)]) -> String {
    const LONG_BLOCK_THRESHOLD: usize = 700;
    const WINDOW_CHARS: usize = 560;

    let trimmed = text.trim();
    if trimmed.chars().count() <= LONG_BLOCK_THRESHOLD
        || trimmed.starts_with("```")
        || trimmed.starts_with("~~~")
        || trimmed.starts_with('|')
    {
        return text.to_owned();
    }

    let lower = trimmed.to_lowercase();
    // Pick the highest-weight term that appears in the block (using character
    // index so multi-byte UTF-8 case folding never misaligns byte slices).
    let mut best_char_pos: Option<usize> = None;
    let mut best_weight = -1.0f64;
    for (term, weight) in weighted_terms {
        if *weight > best_weight {
            if let Some(byte_off) = first_match_byte_offset(&lower, term) {
                best_weight = *weight;
                best_char_pos = Some(lower[..byte_off].chars().count());
            }
        }
    }

    let Some(center_char) = best_char_pos else {
        return text.to_owned();
    };

    let chars: Vec<char> = trimmed.chars().collect();
    let total = chars.len();
    let half = WINDOW_CHARS / 2;
    let mut start = center_char.saturating_sub(half);
    let mut end = (start + WINDOW_CHARS).min(total);
    if end == total {
        start = total.saturating_sub(WINDOW_CHARS);
    }

    // Snap start forward to whitespace boundary if we trimmed the prefix.
    if start > 0 {
        while start < center_char && !chars[start].is_whitespace() {
            start += 1;
        }
        while start < center_char && chars[start].is_whitespace() {
            start += 1;
        }
    }
    // Snap end backward to whitespace boundary if we trimmed the suffix.
    if end < total {
        while end > center_char && !chars[end - 1].is_whitespace() {
            end -= 1;
        }
        while end > center_char && chars[end - 1].is_whitespace() {
            end -= 1;
        }
    }

    let slice: String = chars[start..end].iter().collect();
    let mut out = String::with_capacity(slice.len() + 8);
    if start > 0 {
        out.push_str("... ");
    }
    out.push_str(slice.trim());
    if end < total {
        out.push_str(" ...");
    }
    out
}

fn is_boilerplate_section_heading(heading: Option<&str>) -> bool {
    let Some(raw) = heading else {
        return false;
    };
    let lower = raw.trim_start_matches('#').trim().to_ascii_lowercase();
    let stripped = lower
        .trim_start_matches(|c: char| c.is_ascii_digit() || matches!(c, '.' | ' ' | '-' | ':'));
    matches!(
        stripped,
        "references"
            | "key references"
            | "selected references"
            | "external links"
            | "see also"
            | "bibliography"
            | "further reading"
            | "recommended reading"
            | "footnotes"
            | "notes"
            | "citations"
            | "iana considerations"
            | "new registries"
            | "acknowledgments"
            | "acknowledgements"
            | "contributors"
            | "authors' addresses"
            | "author's address"
            | "table of contents"
            | "changelog"
            | "release notes"
            | "参考文献"
            | "引用文献"
            | "参考資料"
            | "脚注"
            | "注釈"
            | "関連リンク"
    ) || stripped.starts_with("references ")
        || stripped.ends_with(" references")
        || stripped.ends_with(" bibliography")
        || stripped.starts_with("iana ")
        || stripped.contains("new registries")
        || stripped.contains("external links")
        || stripped.contains("参考文献")
        || stripped.contains("引用文献")
}

fn is_lead_or_summary_heading(heading: Option<&str>) -> bool {
    let Some(raw) = heading else {
        return true;
    };
    let lower = raw.trim_start_matches('#').trim().to_ascii_lowercase();
    let stripped = lower
        .trim_start_matches(|c: char| c.is_ascii_digit() || matches!(c, '.' | ' ' | '-' | ':'));
    matches!(
        stripped,
        "abstract"
            | "summary"
            | "overview"
            | "introduction"
            | "about"
            | "motivation"
            | "highlights"
    ) || stripped.starts_with("about ")
        || stripped.starts_with("introduction ")
        || stripped.starts_with("overview ")
}

fn block_structural_multiplier(block: &MarkdownBlock) -> f64 {
    let section_mult = if is_boilerplate_section_heading(block.heading.as_deref()) {
        0.25
    } else if is_lead_or_summary_heading(block.heading.as_deref()) {
        1.3
    } else {
        1.0
    };
    let trimmed = block.text.trim_start();
    let code_mult = if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
        0.55
    } else {
        1.0
    };
    section_mult * code_mult
}

pub fn filter_markdown_by_query(markdown: &str, query: &str) -> QueryFilterResult {
    let trimmed_query = query.trim().to_owned();
    let terms = parse_query_terms(&trimmed_query);
    let blocks = segment_markdown_blocks(markdown);
    let total_blocks = blocks.len();

    if terms.is_empty() {
        return QueryFilterResult {
            query: trimmed_query,
            terms,
            total_matches: 0,
            shown_matches: 0,
            total_blocks,
            markdown: markdown.to_owned(),
        };
    }

    // Precompute URL-stripped lowercase text and heading per block, plus
    // per-term document frequency for in-document IDF weighting.
    let prepared: Vec<(String, String)> = blocks
        .iter()
        .map(|b| {
            let body = strip_markdown_link_urls(&b.text).to_lowercase();
            let heading = b
                .heading
                .as_deref()
                .map(|h| strip_markdown_link_urls(h).to_lowercase())
                .unwrap_or_default();
            (body, heading)
        })
        .collect();

    let mut doc_freq = vec![0usize; terms.len()];
    for (body_lower, heading_lower) in &prepared {
        for (idx, term) in terms.iter().enumerate() {
            if count_term_matches(body_lower, term) > 0
                || (!heading_lower.is_empty() && count_term_matches(heading_lower, term) > 0)
            {
                doc_freq[idx] += 1;
            }
        }
    }

    let n_docs = total_blocks.max(1) as f64;
    let term_weights: Vec<f64> = terms
        .iter()
        .enumerate()
        .map(|(idx, term)| {
            let idf = ((n_docs + 1.0) / (doc_freq[idx] as f64 + 1.0)).ln() + 1.0;
            let mult = if is_query_stopword(term) {
                0.25
            } else if is_high_signal_identifier(term) {
                1.5
            } else {
                1.0
            };
            idf * mult
        })
        .collect();

    #[derive(Clone)]
    struct ScoredBlock<'a> {
        block: &'a MarkdownBlock,
        combined_distinct: usize,
        low_priority: bool,
        score: usize,
    }

    let mut matched: Vec<ScoredBlock<'_>> = Vec::new();
    for (block, (body_lower, heading_lower)) in blocks.iter().zip(prepared.iter()) {
        let mut body_distinct = 0usize;
        let mut heading_distinct = 0usize;
        let mut combined_distinct = 0usize;
        let mut weighted_score = 0.0f64;

        for (idx, term) in terms.iter().enumerate() {
            let w = term_weights[idx];
            let body_hits = count_term_matches(body_lower, term);
            let heading_hits = if heading_lower.is_empty() {
                0
            } else {
                count_term_matches(heading_lower, term)
            };
            if body_hits > 0 {
                body_distinct += 1;
                weighted_score += w * (1.0 + 0.15 * (body_hits.min(5) as f64 - 1.0));
            }
            if heading_hits > 0 {
                heading_distinct += 1;
                weighted_score += w * 0.65;
            }
            if body_hits > 0 || heading_hits > 0 {
                combined_distinct += 1;
            }
        }

        if body_distinct > 0 || (heading_distinct > 0 && block.is_first_in_section) {
            let trimmed_block = block.text.trim_start();
            let is_code_fence =
                trimmed_block.starts_with("```") || trimmed_block.starts_with("~~~");
            let low_priority =
                is_boilerplate_section_heading(block.heading.as_deref()) || is_code_fence;
            if combined_distinct == terms.len() && !low_priority {
                weighted_score += 2.5;
            }
            weighted_score *= block_structural_multiplier(block);
            let score = (weighted_score * 100.0).round() as usize;
            matched.push(ScoredBlock {
                block,
                combined_distinct,
                low_priority,
                score,
            });
        }
    }

    if matched.is_empty() {
        return QueryFilterResult {
            query: trimmed_query.clone(),
            terms,
            total_matches: 0,
            shown_matches: 0,
            total_blocks,
            markdown: format!(
                "No passages matched query \"{trimmed_query}\" ({total_blocks} blocks scanned)."
            ),
        };
    }

    matched.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.combined_distinct.cmp(&a.combined_distinct))
            .then_with(|| a.block.order.cmp(&b.block.order))
    });

    let max_score = matched.first().map(|m| m.score).unwrap_or(0);
    let has_primary_all_terms = matched
        .iter()
        .any(|m| !m.low_priority && m.combined_distinct == terms.len());
    let min_keep_score = (max_score * 55) / 100;

    // If any non-boilerplate block matched ALL query terms, keep only
    // non-boilerplate all-term matches so exact prose hits are never diluted
    // by References/IANA registries or single-term noise. Otherwise keep
    // passages within the top weighted IDF band (at least 3 if available).
    let mut selected: Vec<ScoredBlock<'_>> = if terms.len() > 1 && has_primary_all_terms {
        matched
            .iter()
            .filter(|m| !m.low_priority && m.combined_distinct == terms.len())
            .cloned()
            .collect()
    } else if terms.len() > 1 && max_score > 0 {
        let mut top: Vec<ScoredBlock<'_>> = matched
            .iter()
            .filter(|m| m.score >= min_keep_score)
            .cloned()
            .collect();
        if top.len() < 3 && matched.len() > top.len() {
            top = matched.iter().take(3).cloned().collect();
        }
        top
    } else {
        matched
    };

    let total_matches = selected.len();
    selected.truncate(MAX_QUERY_SHOWN_MATCHES);
    let shown_matches = selected.len();

    let weighted_terms: Vec<(String, f64)> = terms
        .iter()
        .cloned()
        .zip(term_weights.iter().copied())
        .collect();

    // Group shown passages by heading, ordered by each group's top score
    // descending (preserving document order inside each heading group).
    let mut group_order: Vec<Option<String>> = Vec::new();
    let mut groups: HashMap<Option<String>, Vec<&MarkdownBlock>> = HashMap::new();
    for item in selected {
        let key = item.block.heading.clone();
        if !groups.contains_key(&key) {
            group_order.push(key.clone());
        }
        groups.entry(key).or_default().push(item.block);
    }

    let mut rendered_groups: Vec<String> = Vec::with_capacity(group_order.len());
    for key in group_order {
        let mut items = groups.remove(&key).unwrap_or_default();
        items.sort_by_key(|b| b.order);
        let mut parts: Vec<String> = Vec::with_capacity(items.len() + 1);
        if let Some(heading) = key {
            parts.push(heading);
        }
        for b in items {
            parts.push(excerpt_long_matched_block(&b.text, &weighted_terms));
        }
        rendered_groups.push(parts.join("\n\n"));
    }

    let mut rendered = rendered_groups.join("\n\n");
    if total_matches > shown_matches {
        rendered.push_str(&format!(
            "\n\n_(showing {shown_matches} of {total_matches} matching passages)_"
        ));
    }

    QueryFilterResult {
        query: trimmed_query,
        terms,
        total_matches,
        shown_matches,
        total_blocks,
        markdown: rendered,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_headings_ignores_fences_and_generates_unique_slugs() {
        let md = "\
---
title: Demo
---
# Overview
Intro paragraph for overview.

```python
# not a heading
```

## Setup
Install steps here.

## Setup
Second setup section.

### 日本語セクション
これは日本語の本文です。
";
        let outline = extract_outline(md);
        assert_eq!(outline.section_count, 4);
        let ids: Vec<&str> = outline.sections.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["overview", "setup", "setup-2", "日本語セクション"]
        );
        assert!(outline.total_estimated_tokens > 0);
        assert!(outline.sections[0].preview.contains("Intro paragraph"));
        assert!(outline.sections[3].estimated_tokens >= 8);
    }

    #[test]
    fn resolves_by_index_slug_and_substring_including_subsections() {
        let md = "\
# Guide
Welcome.

## Rate Limiting & Backoff
Max 60 req/min.

### Burst Window
Up to 10 requests.

## Auth
Use bearer token.
";
        let sections = parse_markdown_sections(md);
        let by_slug = select_section(&sections, "rate-limiting-backoff").unwrap();
        assert_eq!(by_slug.index, 2);
        assert!(by_slug.content.contains("Burst Window"));
        assert!(!by_slug.content.contains("bearer token"));

        let by_idx = select_section(&sections, "4").unwrap();
        assert_eq!(by_idx.id, "auth");

        let by_sub = select_section(&sections, "backoff").unwrap();
        assert_eq!(by_sub.index, 2);

        let err = select_section(&sections, "nonexistent").unwrap_err();
        match err {
            SectionSelectError::NotFound { available_ids, .. } => {
                assert!(available_ids.contains(&"rate-limiting-backoff".to_owned()));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn resolves_rfc_numeric_sections_and_fuzzy_tokens() {
        let md = "\
# RFC 9114: HTTP/3

## 1. Introduction
Intro text.

## 3. Connection Setup
Setup overview.

### 3.10. Future Extensions
Extensions text.

### 3.1. Discovering an HTTP/3 Endpoint
Servers advertise HTTP/3 via Alt-Svc h3=\"\":443.

### 13.1. Appendix Notes
Appendix text.
";
        let sections = parse_markdown_sections(md);
        for q in [
            "section-3.1",
            "Section 3.1",
            "Section 3.1.",
            "#section-3.1",
            "sec-3.1",
            "3.1",
            "3-1",
            "discovering http/3 endpoint",
            "discovering http3 endpoint",
            "discovering endpoint",
        ] {
            let matched = select_section(&sections, q)
                .unwrap_or_else(|e| panic!("expected query '{q}' to match 3.1, got {e:?}"));
            assert_eq!(
                matched.id, "3-1-discovering-an-http-3-endpoint",
                "query '{q}' matched wrong section: {}",
                matched.id
            );
        }

        // Pure numeric index still resolves 1-based section index.
        let by_idx = select_section(&sections, "3").unwrap();
        assert_eq!(by_idx.id, "3-connection-setup");

        // `section-3` resolves heading 3.* rather than 1-based index.
        let by_sec3 = select_section(&sections, "section-3").unwrap();
        assert_eq!(by_sec3.id, "3-connection-setup");

        // Unrelated query still fails cleanly.
        assert!(matches!(
            select_section(&sections, "section-9.9"),
            Err(SectionSelectError::NotFound { .. })
        ));
    }

    #[test]
    fn filter_markdown_by_query_prioritizes_multi_term_matches_with_headings() {
        let md = "\
# RFC 9114: HTTP/3

## 1. Introduction
HTTP/3 is the third major version of the Hypertext Transfer Protocol.

HTTP/3 runs over QUIC instead of TCP.

## 3.1. Discovering an HTTP/3 Endpoint
An HTTP origin can advertise support for HTTP/3 using the Alt-Svc header field with the h3 ALPN token.

Clients may also use HTTPS DNS records to discover HTTP/3 endpoints.

## 5. Connection Closure
Immediate close uses CONNECTION_CLOSE frames.
";
        let res = filter_markdown_by_query(md, "Alt-Svc HTTP/3");
        assert_eq!(res.terms, vec!["alt-svc", "http/3"]);
        assert_eq!(res.total_matches, 1);
        assert_eq!(res.shown_matches, 1);
        assert!(res
            .markdown
            .contains("## 3.1. Discovering an HTTP/3 Endpoint"));
        assert!(res.markdown.contains("Alt-Svc header field"));
        assert!(
            !res.markdown.contains("runs over QUIC"),
            "generic single-term intro should be filtered out when multi-term match exists: {}",
            res.markdown
        );

        let phrase = filter_markdown_by_query(md, "\"HTTPS DNS\"");
        assert_eq!(phrase.terms, vec!["https dns"]);
        assert_eq!(phrase.total_matches, 1);
        assert!(phrase.markdown.contains("HTTPS DNS records"));

        let none = filter_markdown_by_query(md, "nonexistent_xyz_token");
        assert_eq!(none.total_matches, 0);
        assert!(none.markdown.contains("No passages matched query"));
    }

    #[test]
    fn filter_markdown_by_query_splits_giant_pre_code_blocks_like_plain_rfcs() {
        let filler = "Internet Engineering Task Force boilerplate header line.\n".repeat(40);
        let md = format!(
            "```\n{filler}\n2. Protocol Overview\n\nTLS 1.3 supports 0-RTT early_data resumption.\n\n3. Appendix\n\nUnrelated footer.\n```\n"
        );
        let res = filter_markdown_by_query(&md, "0-RTT early_data");
        assert_eq!(res.total_matches, 1);
        assert!(res.markdown.contains("TLS 1.3 supports 0-RTT early_data"));
        assert!(
            !res.markdown.contains("boilerplate header line"),
            "giant <pre> header should be skipped: {}",
            res.markdown
        );
    }

    #[test]
    fn query_ignores_markdown_link_urls() {
        let md = "\
## Ecosystem

Check out [reqwest](https://crates.io/crates/reqwest) and [axum](https://crates.io/crates/axum).

## Utilities

The `hyper-util` crate provides client and server utilities moved out of core hyper.
";
        let res = filter_markdown_by_query(md, "crate");
        assert_eq!(res.shown_matches, 1);
        assert!(res.markdown.contains("hyper-util"));
        assert!(!res.markdown.contains("reqwest"));
    }

    #[test]
    fn query_short_term_respects_word_boundaries() {
        let md = "\
## About Routing

We know about routing without timeouts.

## Protocol

HTTP/3 uses \"h3\" ALPN and has no C code dependency.
";
        let res = filter_markdown_by_query(md, "no h3");
        assert_eq!(res.shown_matches, 1);
        assert!(res.markdown.contains("HTTP/3"));
        assert!(!res.markdown.contains("About Routing"));
    }

    #[test]
    fn query_idf_prioritizes_rare_identifier_over_generic_words() {
        let md = "\
## Intro

This crate is a client and server crate moved out for 1.0.

## Another

Another client and server crate moved out in the ecosystem.

## Companion

The `hyper-util` companion crate holds legacy Client utilities.
";
        let res = filter_markdown_by_query(md, "hyper-util companion crate utilities moved out");
        assert!(res.markdown.contains("## Companion"));
        assert!(
            res.markdown.find("## Companion").unwrap()
                < res.markdown.find("## Intro").unwrap_or(usize::MAX),
            "rare identifier hyper-util should rank first:\n{}",
            res.markdown
        );
    }

    #[test]
    fn query_downweights_references_and_code_fences_in_favor_of_prose() {
        let md = "# HTTP/3

HTTP/3 is the third major version of HTTP and runs over QUIC on top of UDP.

## Server example

```bash
$ echo hello | openssl s_client -connect localhost:8443 # HTTP/3 QUIC UDP RFC
```

## References

1. RFC 9114 HTTP/3 over QUIC UDP specification.
2. RFC 9000 QUIC UDP transport protocol.
";
        let res = filter_markdown_by_query(md, "HTTP/3 QUIC UDP RFC");
        assert!(res.shown_matches >= 1);
        let first_block = res
            .markdown
            .split(
                "

",
            )
            .next()
            .unwrap_or("");
        assert!(
            res.markdown.starts_with("# HTTP/3")
                || first_block.contains("runs over QUIC on top of UDP"),
            "lead prose should outrank References and code fence, got:
{}",
            res.markdown
        );
    }

    #[test]
    fn query_boosts_abstract_over_iana_registries() {
        let md = "# RFC 9114

## Abstract

This document defines Hypertext Transfer Protocol Version 3 (HTTP/3) over QUIC.

## 11.2. New Registries

New registries are collected under the Hypertext Transfer Protocol Version 3 (HTTP/3) heading.
";
        let res = filter_markdown_by_query(md, "Hypertext Transfer Protocol Version 3 HTTP/3");
        assert!(res.shown_matches >= 1);
        assert!(
            res.markdown.contains("## Abstract"),
            "Abstract should beat 11.2. New Registries, got:
{}",
            res.markdown
        );
        assert!(
            !res.markdown.contains("New Registries"),
            "boilerplate New Registries should be excluded when Abstract matches all terms, got:
{}",
            res.markdown
        );
    }

    #[test]
    fn query_windows_long_prose_block_around_match() {
        let prefix = "Generic background sentence about networking and systems. ".repeat(18);
        let target = "The secret token is ALPHA-9942 for verification. ";
        let suffix = "More trailing commentary about unrelated benchmarks. ".repeat(10);
        let md = format!("## Long Section\n\n{prefix}{target}{suffix}\n");
        let res = filter_markdown_by_query(&md, "ALPHA-9942");
        assert_eq!(res.shown_matches, 1);
        assert!(res.markdown.contains("ALPHA-9942"));
        assert!(
            res.markdown.len() < 750,
            "expected compact window, got {}B",
            res.markdown.len()
        );
    }

    #[test]
    fn select_sections_parses_comma_indices_without_partial_heading_collision_and_dedups_nested() {
        let md = "\
# Chronostate Overview

Overview intro body.

## Benchmarks

Benchmarks intro body.

### Python 4,500-token strict turn recall

Recall benchmark details.

## Architecture

Architecture details.

## Storage Engine

Storage details.

## LoCoMo Reader F1-2

LoCoMo benchmark details.
";
        let sections = parse_markdown_sections(md);
        // [1] H1 Chronostate Overview (contains all H2/H3)
        // [2] H2 Benchmarks (contains [3])
        // [3] H3 Python 4,500-token strict turn recall
        // [4] H2 Architecture
        // [5] H2 Storage Engine
        // [6] H2 LoCoMo Reader F1-2 (slug: locomo-reader-f1-2)

        // 1. `4,5` must select sections 4 and 5, NOT partially match "Python 4,500-token".
        let s45 = select_sections(&sections, "4,5").unwrap();
        assert_eq!(
            s45.sections.iter().map(|s| s.index).collect::<Vec<_>>(),
            vec![4, 5]
        );
        assert!(s45.omitted_nested_indices.is_empty());

        // 2. `1,2` and `1, 2` and `#1,#2` must NOT match `locomo-reader-f1-2` (section 6).
        //    Because section 2 is nested inside section 1 (H1), only section 1 is returned.
        for q in ["1,2", "1, 2", "#1,#2", "2,1"] {
            let sel = select_sections(&sections, q).unwrap();
            assert_eq!(
                sel.sections.iter().map(|s| s.index).collect::<Vec<_>>(),
                vec![1],
                "query={q}"
            );
            assert_eq!(sel.omitted_nested_indices, vec![2], "query={q}");
            assert!(
                sel.notes
                    .iter()
                    .any(|n| n.contains("omitted nested section [2]")),
                "query={q} notes={:?}",
                sel.notes
            );
        }

        // 3. `2,3` selects parent [2] and child [3] -> omits [3] so its body is not duplicated.
        let s23 = select_sections(&sections, "2,3").unwrap();
        assert_eq!(
            s23.sections.iter().map(|s| s.index).collect::<Vec<_>>(),
            vec![2]
        );
        assert_eq!(s23.omitted_nested_indices, vec![3]);

        // 4. `2,4` selects two sibling H2 sections -> both returned without omission.
        let s24 = select_sections(&sections, "2,4").unwrap();
        assert_eq!(
            s24.sections.iter().map(|s| s.index).collect::<Vec<_>>(),
            vec![2, 4]
        );
        assert!(s24.omitted_nested_indices.is_empty());

        // 5. A single heading title containing a comma still matches when not an index list.
        let comma_title = select_sections(&sections, "Python 4,500-token").unwrap();
        assert_eq!(
            comma_title
                .sections
                .iter()
                .map(|s| s.index)
                .collect::<Vec<_>>(),
            vec![3]
        );
    }

    #[test]
    fn select_sections_records_note_on_ambiguous_partial_match() {
        let md = "\
## API Overview

Overview body.

## API Reference

Reference body.
";
        let sections = parse_markdown_sections(md);
        let sel = select_sections(&sections, "api").unwrap();
        assert_eq!(sel.sections.len(), 1);
        assert_eq!(sel.sections[0].index, 1);
        assert!(
            sel.notes
                .iter()
                .any(|n| n.contains("partially matched 2 headings")),
            "expected ambiguity note, got {:?}",
            sel.notes
        );
    }
}
