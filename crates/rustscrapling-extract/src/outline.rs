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
pub fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let mut ascii_chars = 0usize;
    let mut non_ascii_chars = 0usize;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii_chars += 1;
        } else {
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

/// Resolve a section by (1) 1-based numeric index, (2) exact slug `id`,
/// (3) exact case-insensitive heading title, or (4) case-insensitive substring
/// of title or slug `id`.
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

    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        let index = trimmed.parse::<usize>().ok().unwrap_or(0);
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
    if let Some(partial) = sections
        .iter()
        .find(|s| s.title.to_lowercase().contains(&needle) || s.id.contains(&needle))
    {
        return Ok(partial);
    }

    Err(SectionSelectError::NotFound {
        query: trimmed.to_owned(),
        available: sections.len(),
        available_ids: available_ids(),
    })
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
}
