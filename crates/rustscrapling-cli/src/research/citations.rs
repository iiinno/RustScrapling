//! Verifiable inline citation preservation and canonical reference enrichment
//! for `rustscrapling research` (both `--format jsonl` and `--format md`).
//!
//! Extracted provenance paragraphs normally strip `<a href="...">` tags down to
//! plain anchor text. This module preserves real, first-party / outbound inline
//! Markdown links `[anchor](url)` inside extracted blocks and attaches a concise
//! canonical `References:` block (source URL, DOI / arXiv / RFC / PMID, and top
//! verified primary links) while keeping cryptographic `content_hash` values
//! consistent with each block's emitted text.

use std::collections::HashSet;

use rustscrapling_dom::{Dom, NodeId, NodeKind};
use rustscrapling_extract::{
    sha256_digest, PrimaryLinkCandidate, ProvenanceBlock, ProvenanceDocument,
};
use url::Url;

use super::url_select::{canonicalize_url, host_of_url};

/// A real `<a href="...">anchor</a>` link extracted from the document body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InlineCitationLink {
    pub(crate) anchor: String,
    pub(crate) url: String,
}

const MAX_EXTRACTED_INLINE_LINKS: usize = 48;
const MAX_INLINE_LINKS_PER_BLOCK: usize = 3;
const MAX_INLINE_LINKS_PER_DOC: usize = 12;
const MAX_REFERENCE_LINKS: usize = 5;

#[inline]
fn is_excluded_container_tag(tag: &str) -> bool {
    matches!(
        tag,
        "nav" | "header" | "footer" | "aside" | "script" | "style" | "noscript" | "svg" | "form"
    )
}

#[inline]
fn is_noise_citation_url(url: &str) -> bool {
    let low = url.to_ascii_lowercase();
    low.contains("/login")
        || low.contains("/signin")
        || low.contains("/signup")
        || low.contains("/register")
        || low.contains("twitter.com/intent/")
        || low.contains("x.com/intent/")
        || low.contains("facebook.com/sharer")
        || low.contains("linkedin.com/sharing")
        || low.contains("mailto:")
        || low.contains("javascript:")
}

fn collect_visible_anchor_text(dom: &Dom, id: NodeId) -> String {
    let mut out = String::with_capacity(48);
    let mut stack = vec![id];
    let mut prev_ws = true;
    while let Some(cur) = stack.pop() {
        let node = dom.node(cur);
        match node.kind {
            NodeKind::Text => {
                for ch in node.data.chars() {
                    if ch.is_whitespace() {
                        prev_ws = true;
                    } else {
                        if prev_ws && !out.is_empty() {
                            out.push(' ');
                        }
                        prev_ws = false;
                        out.push(ch);
                        if out.len() >= 120 {
                            return out;
                        }
                    }
                }
            }
            NodeKind::Element => {
                for &child in node.children.iter().rev() {
                    stack.push(child);
                }
            }
            _ => {}
        }
    }
    out
}

/// Extract clean, deduplicated body `<a href="...">` links from a parsed DOM.
pub(crate) fn extract_inline_links_from_dom(dom: &Dom, base_url: &str) -> Vec<InlineCitationLink> {
    let Ok(base) = Url::parse(base_url) else {
        return Vec::new();
    };
    let base_canon = canonicalize_url(base_url);
    let mut seen: HashSet<String> = HashSet::with_capacity(32);
    seen.insert(base_canon);

    let mut out = Vec::with_capacity(16);
    let mut stack = vec![dom.root];

    while let Some(id) = stack.pop() {
        let node = dom.node(id);
        if node.kind == NodeKind::Document {
            for &child in node.children.iter().rev() {
                if dom.node(child).is_element() {
                    stack.push(child);
                }
            }
            continue;
        }
        if !node.is_element() {
            continue;
        }
        let tag: &str = &node.tag;
        if is_excluded_container_tag(tag) {
            continue;
        }
        if tag == "a" {
            if let Some(raw_href) = dom.attr(id, "href").map(str::trim) {
                if !raw_href.is_empty()
                    && !raw_href.starts_with('#')
                    && !raw_href.starts_with("javascript:")
                    && !raw_href.starts_with("mailto:")
                    && !raw_href.starts_with("tel:")
                    && !raw_href.starts_with("data:")
                {
                    if let Ok(resolved) = base.join(raw_href) {
                        if matches!(resolved.scheme(), "http" | "https") {
                            let url_str = resolved.to_string();
                            if !is_noise_citation_url(&url_str) {
                                let anchor = collect_visible_anchor_text(dom, id);
                                let anchor_trimmed = anchor.trim();
                                if anchor_trimmed.chars().count() >= 4
                                    && anchor_trimmed.len() <= 100
                                    && !anchor_trimmed.bytes().all(|b| b.is_ascii_digit())
                                {
                                    let canon = canonicalize_url(&url_str);
                                    if seen.insert(canon) {
                                        out.push(InlineCitationLink {
                                            anchor: anchor_trimmed.to_owned(),
                                            url: url_str,
                                        });
                                        if out.len() >= MAX_EXTRACTED_INLINE_LINKS {
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            continue;
        }
        for &child in node.children.iter().rev() {
            if dom.node(child).is_element() {
                stack.push(child);
            }
        }
    }

    out
}

#[inline]
fn is_doi_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'/' | b':' | b'(' | b')' | b';')
}

/// Extract canonical scholarly/technical identifiers (`arXiv:...`, `RFC ...`,
/// `DOI`, `PMID:...`) directly from the source URL and optional HTML/text.
pub(crate) fn extract_canonical_identifiers(url: &str, text_or_html: &str) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push_unique = |id: String| {
        let key = id.to_ascii_lowercase();
        if seen.insert(key) {
            ids.push(id);
        }
    };

    let low_url = url.to_ascii_lowercase();

    // 1. arXiv ID from URL (`arxiv.org/abs/2303.08774`, `/pdf/2303.08774v2`, `/html/...`)
    if let Some(pos) = low_url.find("arxiv.org/") {
        let rest = &url[pos + "arxiv.org/".len()..];
        let after_kind = rest
            .strip_prefix("abs/")
            .or_else(|| rest.strip_prefix("pdf/"))
            .or_else(|| rest.strip_prefix("html/"));
        if let Some(tail) = after_kind {
            let raw_id = tail
                .split(['?', '#', '/'])
                .next()
                .unwrap_or("")
                .trim_end_matches(".pdf");
            let base_id = raw_id.split('v').next().unwrap_or(raw_id);
            if base_id.len() >= 9
                && base_id.as_bytes()[4] == b'.'
                && base_id.bytes().all(|b| b.is_ascii_digit() || b == b'.')
            {
                push_unique(format!("arXiv:{base_id}"));
            }
        }
    }

    // 2. RFC number from URL (`rfc9110`, `rfc-editor.org/rfc/rfc9114`)
    if low_url.contains("ietf.org/") || low_url.contains("rfc-editor.org/") {
        if let Some(pos) = low_url.rfind("rfc") {
            let digits: String = low_url[pos + 3..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if (3..=5).contains(&digits.len()) {
                push_unique(format!("RFC {digits}"));
            }
        }
    }

    // 3. DOI from URL (`doi.org/10.xxxx/...`)
    if let Some(pos) = low_url.find("doi.org/10.") {
        let tail = &url[pos + "doi.org/".len()..];
        let doi: String = tail
            .bytes()
            .take_while(|&b| is_doi_char(b))
            .map(|b| b as char)
            .collect();
        let clean = doi.trim_end_matches(['.', ';', ')', ',']);
        if clean.len() >= 8 && clean.contains('/') {
            push_unique(clean.to_owned());
        }
    }

    // 4. PMID from PubMed URL (`pubmed.ncbi.nlm.nih.gov/12345678`)
    if let Some(pos) = low_url.find("pubmed.ncbi.nlm.nih.gov/") {
        let digits: String = low_url[pos + "pubmed.ncbi.nlm.nih.gov/".len()..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if digits.len() >= 5 {
            push_unique(format!("PMID:{digits}"));
        }
    }

    // 5. DOI from `<meta name="citation_doi" content="...">` in HTML head
    let mut head_end = text_or_html.len().min(16_384);
    while head_end > 0 && !text_or_html.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let head = &text_or_html[..head_end];
    if let Some(pos) = head.find("citation_doi") {
        let mut win_end = head.len().min(pos + 256);
        while win_end > pos && !head.is_char_boundary(win_end) {
            win_end -= 1;
        }
        let window = &head[pos..win_end];
        if let Some(cpos) = window.find("content=") {
            let after = window[cpos + "content=".len()..].trim_start();
            if let Some(quote) = after.bytes().next().filter(|&b| b == b'"' || b == b'\'') {
                let rest = &after[1..];
                if let Some(end) = rest.find(quote as char) {
                    let candidate = rest[..end]
                        .trim()
                        .trim_start_matches("https://doi.org/")
                        .trim_start_matches("http://doi.org/")
                        .trim_start_matches("doi:");
                    if candidate.starts_with("10.")
                        && candidate.len() >= 8
                        && candidate.contains('/')
                        && candidate.bytes().all(is_doi_char)
                    {
                        push_unique(candidate.to_owned());
                    }
                }
            }
        }
    }

    ids
}

#[inline]
fn is_word_boundary_char(ch: char) -> bool {
    !ch.is_ascii_alphanumeric() && ch != '_'
}

/// Find the first safe occurrence of `anchor` in `text` that sits on a clean
/// boundary and is not already inside a Markdown link `[...](...)`.
fn find_linkable_anchor_span(text: &str, anchor: &str) -> Option<(usize, usize)> {
    let mut search_from = 0usize;
    while let Some(rel) = text[search_from..].find(anchor) {
        let start = search_from + rel;
        let end = start + anchor.len();
        search_from = end;

        let before = &text[..start];
        let after = &text[end..];

        // Skip if immediately preceded by `[` or `(` (already inside a markdown link)
        if before.ends_with('[') || before.ends_with('(') || after.starts_with("](") {
            continue;
        }
        // Skip if inside an unclosed `[...]` bracket
        if let Some(open_br) = before.rfind('[') {
            if !before[open_br..].contains(']') {
                continue;
            }
        }
        // Ensure clean ASCII word boundaries (non-ASCII / CJK naturally allows inline links).
        let left_ok = before
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii() || is_word_boundary_char(c));
        let right_ok = after
            .chars()
            .next()
            .is_none_or(|c| !c.is_ascii() || is_word_boundary_char(c));
        if left_ok && right_ok {
            return Some((start, end));
        }
    }
    None
}

fn sanitize_md_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(64));
    for ch in raw.trim().chars() {
        if out.len() >= 60 {
            break;
        }
        match ch {
            '[' | ']' | '\n' | '\r' => out.push(' '),
            _ => out.push(ch),
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Enrich a [`ProvenanceDocument`]'s blocks with verifiable inline Markdown links
/// `[anchor](url)` and a concise canonical `References:` provenance block so
/// both `--format jsonl` and `--format md` preserve source citations.
///
/// Returns the total number of verifiable citations preserved or attached.
pub(crate) fn enrich_provenance_citations(
    doc: &mut ProvenanceDocument,
    inline_links: &[InlineCitationLink],
    primary_links: &[PrimaryLinkCandidate],
    canonical_ids: &[String],
) -> usize {
    if doc.blocks.is_empty() {
        return 0;
    }

    let mut inlined_canons: HashSet<String> = HashSet::with_capacity(16);
    let mut total_inlined = 0usize;

    // 1. Preserve real inline `<a href>` links inside extracted paragraph blocks.
    if !inline_links.is_empty() {
        for block in &mut doc.blocks {
            if total_inlined >= MAX_INLINE_LINKS_PER_DOC {
                break;
            }
            let mut block_inlined = 0usize;
            for link in inline_links {
                if block_inlined >= MAX_INLINE_LINKS_PER_BLOCK
                    || total_inlined >= MAX_INLINE_LINKS_PER_DOC
                {
                    break;
                }
                let canon = canonicalize_url(&link.url);
                if inlined_canons.contains(&canon) || block.text.contains(&link.url) {
                    continue;
                }
                if let Some((start, end)) = find_linkable_anchor_span(&block.text, &link.anchor) {
                    let label = sanitize_md_label(&link.anchor);
                    if label.is_empty() {
                        continue;
                    }
                    let mut updated = String::with_capacity(block.text.len() + link.url.len() + 4);
                    updated.push_str(&block.text[..start]);
                    updated.push('[');
                    updated.push_str(&label);
                    updated.push_str("](");
                    updated.push_str(&link.url);
                    updated.push(')');
                    updated.push_str(&block.text[end..]);
                    block.text = updated;
                    inlined_canons.insert(canon);
                    block_inlined += 1;
                    total_inlined += 1;
                }
            }
            if block_inlined > 0 {
                block.content_hash = sha256_digest(block.text.as_bytes());
            }
        }
    }

    // 2. Build a concise canonical `References:` provenance block with the
    //    source URL, canonical identifiers (DOI/arXiv/RFC/PMID), and top
    //    verified primary/outbound citations not already inlined.
    let mut ref_entries: Vec<String> = Vec::with_capacity(8);
    let mut ref_canons: HashSet<String> = inlined_canons;

    let source_canon = canonicalize_url(&doc.source_url);
    if ref_canons.insert(source_canon) {
        let source_label = doc
            .title
            .as_deref()
            .map(sanitize_md_label)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                let h = host_of_url(&doc.source_url);
                if h.is_empty() {
                    "Source".to_owned()
                } else {
                    h
                }
            });
        ref_entries.push(format!("[{source_label}]({})", doc.source_url));
    }

    for cid in canonical_ids {
        let already_present = doc.blocks.iter().any(|b| b.text.contains(cid.as_str()));
        if !already_present {
            ref_entries.push(cid.clone());
        }
    }

    if let Some(parent) = doc.cited_by.as_deref().filter(|s| !s.is_empty()) {
        if ref_canons.insert(canonicalize_url(parent)) {
            let host = host_of_url(parent);
            let label = if host.is_empty() {
                "Cited by".to_owned()
            } else {
                format!("Cited by {host}")
            };
            ref_entries.push(format!("[{label}]({parent})"));
        }
    }

    let mut added_outbound = 0usize;
    for cand in primary_links {
        if added_outbound >= MAX_REFERENCE_LINKS {
            break;
        }
        let canon = canonicalize_url(&cand.url);
        if !ref_canons.insert(canon) {
            continue;
        }
        let label = sanitize_md_label(&cand.anchor_text);
        let display = if label.len() >= 3 {
            label
        } else {
            let h = host_of_url(&cand.url);
            if h.is_empty() {
                "Reference".to_owned()
            } else {
                h
            }
        };
        ref_entries.push(format!("[{display}]({})", cand.url));
        added_outbound += 1;
    }

    // Backfill with substantive body inline links if primary_links was sparse.
    if added_outbound < 3 {
        for link in inline_links {
            if added_outbound >= 3 {
                break;
            }
            let canon = canonicalize_url(&link.url);
            if !ref_canons.insert(canon) {
                continue;
            }
            let label = sanitize_md_label(&link.anchor);
            if label.len() >= 4 {
                ref_entries.push(format!("[{label}]({})", link.url));
                added_outbound += 1;
            }
        }
    }

    let total_refs = ref_entries.len();
    if !ref_entries.is_empty() {
        let ref_text = format!("References: {}", ref_entries.join(" | "));
        let content_hash = sha256_digest(ref_text.as_bytes());
        let next_index = doc.blocks.len() + 1;
        doc.blocks.push(ProvenanceBlock {
            index: next_index,
            text: ref_text,
            source_url: doc.source_url.clone(),
            fetched_at_unix_ms: doc.fetched_at_unix_ms,
            status: doc.status,
            content_hash,
            dom_path: "/provenance/citations".to_owned(),
            html_byte_offset: None,
            html_byte_len: None,
            source_tier: doc.source_tier,
            source_signals: doc.source_signals.clone(),
            cited_by: doc.cited_by.clone(),
        });
    }

    total_inlined + total_refs
}

/// Ensure compact Markdown output retains the canonical `References:` line even
/// when `to_compact_markdown_capped` truncated earlier blocks.
pub(crate) fn ensure_markdown_references(rendered: &mut String, doc: &ProvenanceDocument) {
    if rendered.contains("References: ") {
        return;
    }
    if let Some(ref_block) = doc
        .blocks
        .iter()
        .rev()
        .find(|b| b.dom_path == "/provenance/citations" && b.text.starts_with("References: "))
    {
        if !rendered.ends_with('\n') {
            rendered.push('\n');
        }
        rendered.push_str(&ref_block.text);
        rendered.push('\n');
    }
}
