//! Provenance-annotated extraction (§4.1): cryptographic SHA-256 digests,
//! DOM paths, raw HTML byte offsets, numbered Markdown footnotes, and JSONL.

use crate::{extract_dom, ExtractOptions};
use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use rustscrapling_dom::{Dom, NodeId};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt::Write as _;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProvenanceMeta {
    pub source_url: String,
    pub fetched_at_unix_ms: u64,
    pub status: u16,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProvenanceBlock {
    pub index: usize,
    pub text: String,
    pub source_url: String,
    pub fetched_at_unix_ms: u64,
    pub status: u16,
    /// Cryptographic SHA-256 digest of the normalized block text (`sha256:<hex>`).
    pub content_hash: String,
    /// Structural DOM path of the element containing this block.
    pub dom_path: String,
    /// Byte offset of the matched text snippet inside the raw HTML source, if located.
    pub html_byte_offset: Option<usize>,
    /// Byte length of the matched text snippet inside the raw HTML source, if located.
    pub html_byte_len: Option<usize>,
    /// Advisory source credibility tier (`primary`, `academic`, `official`, `secondary`, `aggregator`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_tier: Option<crate::source_tier::SourceTier>,
    /// Concise evidence signal tags supporting `source_tier`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_signals: Vec<String>,
    /// Parent secondary article URL when this source was reached via `--follow-primary` 1-hop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cited_by: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProvenanceDocument {
    pub source_url: String,
    pub fetched_at_unix_ms: u64,
    pub status: u16,
    pub title: Option<String>,
    /// Cryptographic SHA-256 digest of the raw HTML source (`sha256:<hex>`).
    pub document_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_tier: Option<crate::source_tier::SourceTier>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_signals: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cited_by: Option<String>,
    pub blocks: Vec<ProvenanceBlock>,
}

/// Deterministic cryptographic SHA-256 digest formatted as `sha256:<64 hex chars>`.
pub fn sha256_digest(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(7 + 64);
    out.push_str("sha256:");
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Backward-compatible alias for `sha256_digest`.
pub fn deterministic_hash(bytes: &[u8]) -> String {
    sha256_digest(bytes)
}

const BLOCK_TAGS: &[&str] = &[
    "p",
    "li",
    "blockquote",
    "pre",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "td",
    "div",
    "article",
    "section",
];

/// Finds the DOM path of the block element that holds a paragraph. Each
/// element's normalized visible text is computed once and reused across
/// paragraphs; recomputing it per paragraph made long pages quadratic in the
/// subtree size.
struct BlockIndex<'d> {
    dom: &'d Dom,
    excluded: crate::sanitize::Exclusions,
    /// Block elements in document order.
    blocks: Vec<NodeId>,
    texts: HashMap<NodeId, String>,
}

impl<'d> BlockIndex<'d> {
    fn new(dom: &'d Dom) -> Self {
        let blocks = dom
            .descendants_or_self(dom.root)
            .into_iter()
            .filter(|&id| {
                let node = dom.node(id);
                node.is_element() && BLOCK_TAGS.contains(&node.tag.as_ref())
            })
            .collect();
        Self {
            dom,
            blocks,
            excluded: crate::sanitize::Exclusions::new(dom),
            texts: HashMap::new(),
        }
    }

    fn text(&mut self, id: NodeId) -> &str {
        let (dom, excluded) = (self.dom, &self.excluded);
        self.texts.entry(id).or_insert_with(|| {
            crate::sanitize::normalize(&crate::sanitize::visible_text(dom, excluded, id))
        })
    }

    /// The first block (in document order) whose text contains the paragraph's
    /// first 48 characters and has no element child that also contains them.
    fn path_for(&mut self, needle: &str) -> String {
        let probe: String = needle.chars().take(48).collect();
        if probe.is_empty() {
            return "/html/body".to_string();
        }
        for i in 0..self.blocks.len() {
            let id = self.blocks[i];
            if !self.text(id).contains(&probe) {
                continue;
            }
            let children: Vec<NodeId> = self
                .dom
                .children(id)
                .iter()
                .copied()
                .filter(|&c| self.dom.node(c).is_element())
                .collect();
            if !children.into_iter().any(|c| self.text(c).contains(&probe)) {
                return self.dom.element_path(id);
            }
        }
        "/html/body".to_string()
    }
}

/// Byte span of `block_text` (or, when inline markup splits it, its longest
/// literal prefix of 48/24/12 characters) in the raw HTML. The search starts
/// at `from`, the previous block's position, because paragraphs appear in
/// document order; it falls back to the whole source.
fn locate_in_raw_html(
    raw_html: &str,
    block_text: &str,
    from: usize,
) -> (Option<usize>, Option<usize>) {
    if block_text.is_empty() {
        return (None, None);
    }
    let find = |needle: &str| {
        raw_html
            .get(from..)
            .and_then(|tail| tail.find(needle))
            .map(|pos| pos + from)
            .or_else(|| raw_html.find(needle))
    };
    if let Some(pos) = find(block_text) {
        return (Some(pos), Some(block_text.len()));
    }
    for take_chars in [48usize, 24, 12] {
        let prefix: String = block_text.chars().take(take_chars).collect();
        if prefix.chars().count() >= 6 {
            if let Some(pos) = find(&prefix) {
                return (Some(pos), Some(prefix.len()));
            }
        }
    }
    (None, None)
}

/// Extract main content blocks with full provenance metadata from raw HTML.
pub fn extract_with_provenance(
    raw_html: &str,
    meta: &ProvenanceMeta,
    query: Option<&str>,
) -> Result<ProvenanceDocument, String> {
    let dom = parse_html(raw_html, &Html5Options::default())?;
    let page = extract_dom(
        &dom,
        ExtractOptions {
            page_url: Some(&meta.source_url),
            query,
            ..Default::default()
        },
    )?;

    let mut blocks = Vec::new();
    let sources: Vec<String> = if !page.paragraphs.is_empty() {
        page.paragraphs.iter().map(|p| p.text.clone()).collect()
    } else {
        page.text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect()
    };

    let mut index = BlockIndex::new(&dom);
    // Extracted paragraphs come from the body, so start looking there; the
    // title or a meta description often repeats the first sentence.
    let mut cursor = raw_html
        .as_bytes()
        .windows(5)
        .position(|w| w.eq_ignore_ascii_case(b"<body"))
        .unwrap_or(0);
    for (idx, text) in sources.into_iter().enumerate() {
        let content_hash = sha256_digest(text.as_bytes());
        let dom_path = index.path_for(&text);
        let (html_byte_offset, html_byte_len) = locate_in_raw_html(raw_html, &text, cursor);
        if let (Some(offset), Some(len)) = (html_byte_offset, html_byte_len) {
            cursor = offset + len;
        }
        blocks.push(ProvenanceBlock {
            index: idx + 1,
            text,
            source_url: meta.source_url.clone(),
            fetched_at_unix_ms: meta.fetched_at_unix_ms,
            status: meta.status,
            content_hash,
            dom_path,
            html_byte_offset,
            html_byte_len,
            source_tier: None,
            source_signals: Vec::new(),
            cited_by: None,
        });
    }

    Ok(ProvenanceDocument {
        source_url: meta.source_url.clone(),
        fetched_at_unix_ms: meta.fetched_at_unix_ms,
        status: meta.status,
        title: page.metadata.title,
        document_hash: sha256_digest(raw_html.as_bytes()),
        source_tier: None,
        source_signals: Vec::new(),
        cited_by: None,
        blocks,
    })
}

/// Build a [`ProvenanceDocument`] from an already-extracted [`crate::ExtractedPage`]
/// (such as a PDF extracted via [`crate::extract_pdf_page`]).
pub fn provenance_from_extracted_page(
    page: &crate::ExtractedPage,
    raw_bytes: &[u8],
    meta: &ProvenanceMeta,
    dom_path_label: &str,
) -> ProvenanceDocument {
    let sources: Vec<String> = if !page.paragraphs.is_empty() {
        page.paragraphs.iter().map(|p| p.text.clone()).collect()
    } else {
        page.text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect()
    };
    let blocks = sources
        .into_iter()
        .enumerate()
        .map(|(idx, text)| {
            let content_hash = sha256_digest(text.as_bytes());
            ProvenanceBlock {
                index: idx + 1,
                text,
                source_url: meta.source_url.clone(),
                fetched_at_unix_ms: meta.fetched_at_unix_ms,
                status: meta.status,
                content_hash,
                dom_path: dom_path_label.to_string(),
                html_byte_offset: None,
                html_byte_len: None,
                source_tier: None,
                source_signals: Vec::new(),
                cited_by: None,
            }
        })
        .collect();
    ProvenanceDocument {
        source_url: meta.source_url.clone(),
        fetched_at_unix_ms: meta.fetched_at_unix_ms,
        status: meta.status,
        title: page.metadata.title.clone(),
        document_hash: sha256_digest(raw_bytes),
        source_tier: None,
        source_signals: Vec::new(),
        cited_by: None,
        blocks,
    }
}

impl ProvenanceDocument {
    /// Attach source credibility tier and signal tags to the document and every block.
    pub fn apply_source_signal(&mut self, signal: &crate::source_tier::SourceSignal) {
        self.source_tier = Some(signal.tier);
        self.source_signals = signal.signals.clone();
        for b in &mut self.blocks {
            b.source_tier = Some(signal.tier);
            b.source_signals = signal.signals.clone();
        }
    }

    /// Record the parent secondary article URL that cited this 1-hop primary source.
    pub fn apply_cited_by(&mut self, parent_url: String) {
        self.cited_by = Some(parent_url.clone());
        for b in &mut self.blocks {
            b.cited_by = Some(parent_url.clone());
        }
    }
    /// Render as compact cited Markdown (single source header per document
    /// instead of repeating full cryptographic provenance on every paragraph).
    /// Use `--format jsonl` or `to_footnote_markdown()` when per-block byte
    /// offsets and SHA-256 hashes are required.
    pub fn to_compact_markdown(&self) -> String {
        self.to_compact_markdown_capped(0)
    }

    /// Render as compact cited Markdown with an optional character budget
    /// (`max_chars == 0` means unlimited). Skips title-duplicate blocks and
    /// bibliography citation entries once substantive prose has been emitted.
    pub fn to_compact_markdown_capped(&self, max_chars: usize) -> String {
        let mut out = String::new();
        let norm_title = self
            .title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty());
        if let Some(title) = norm_title {
            let _ = writeln!(out, "# {title}");
        }
        let mut meta_line = format!("Source: {} (HTTP {})", self.source_url, self.status);
        if let Some(tier) = self.source_tier {
            meta_line.push(' ');
            meta_line.push_str(&crate::source_tier::format_md_tier_tag(
                tier,
                &self.source_signals,
            ));
        }
        if let Some(parent) = self.cited_by.as_deref().filter(|s| !s.is_empty()) {
            let _ = write!(meta_line, " (cited_by: {parent})");
        }
        let _ = writeln!(out, "{meta_line}\n");

        let has_prose = self
            .blocks
            .iter()
            .any(|b| !crate::rank::looks_like_citation(&b.text));
        let has_long_prose = self.blocks.iter().any(|b| {
            b.text.trim().chars().count() >= 60 && !crate::rank::looks_like_citation(&b.text)
        });
        let mut body_chars = 0usize;
        let mut emitted_blocks = 0usize;
        let mut truncated = false;

        for b in &self.blocks {
            let text = b.text.trim();
            if text.is_empty() {
                continue;
            }
            if let Some(title) = norm_title {
                if text.eq_ignore_ascii_case(title) && self.blocks.len() > 1 {
                    continue;
                }
            }
            if has_prose && crate::rank::looks_like_citation(text) {
                continue;
            }
            // Skip stray nav/link-stub fragments (e.g. "Health effects of tea") when
            // substantive prose exists on the page.
            let block_chars = text.chars().count();
            if has_long_prose
                && block_chars < 40
                && !text.ends_with(['.', '!', '?', '。', '！', '？'])
                && !text.chars().any(|c| c.is_ascii_digit())
            {
                continue;
            }
            // Token-aware budget: non-ASCII/CJK characters carry ~2x token density
            // compared to ASCII Latin characters, so weight them 2:1 to keep
            // per-source token cost uniform across English and Japanese/CJK pages.
            let block_units: usize = text.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum();
            if max_chars > 0 && emitted_blocks > 0 && body_chars + block_units > max_chars {
                truncated = true;
                break;
            }
            if max_chars > 0 && emitted_blocks == 0 && block_units > max_chars {
                let mut used = 0usize;
                let mut clipped = String::new();
                for c in text.chars() {
                    let w = if c.is_ascii() { 1 } else { 2 };
                    if used + w > max_chars {
                        break;
                    }
                    clipped.push(c);
                    used += w;
                }
                let cut = clipped
                    .rfind(|c: char| c.is_whitespace() || matches!(c, '。' | '、' | '.'))
                    .filter(|&i| i * 2 >= clipped.len())
                    .map(|i| &clipped[..i])
                    .unwrap_or(&clipped);
                let _ = writeln!(out, "{cut}...\n");
                truncated = true;
                break;
            }
            let _ = writeln!(out, "{text}\n");
            body_chars += block_units + 2;
            emitted_blocks += 1;
        }
        if truncated {
            let _ = writeln!(
                out,
                "[... truncated; drill down: rscr auto \"{}\" --query \"<terms>\" --md]\n",
                self.source_url
            );
        }
        out
    }

    /// Render as Markdown with mechanically generated numbered footnotes (`[^1]`).
    pub fn to_footnote_markdown(&self) -> String {
        let mut out = String::new();
        if let Some(title) = &self.title {
            let _ = writeln!(out, "# {title}\n");
        }
        for b in &self.blocks {
            let _ = writeln!(out, "{} [^{}]\n", b.text, b.index);
        }
        for b in &self.blocks {
            let span = match (b.html_byte_offset, b.html_byte_len) {
                (Some(off), Some(len)) => format!("bytes={off}..{}", off + len),
                _ => "bytes=unknown".to_string(),
            };
            let _ = writeln!(
                out,
                "[^{}]: {} | status={} | fetched_ms={} | dom=`{}` | {} | hash=`{}`",
                b.index,
                b.source_url,
                b.status,
                b.fetched_at_unix_ms,
                b.dom_path,
                span,
                b.content_hash
            );
        }
        out
    }

    /// Render one JSON object per provenance block (JSONL).
    pub fn to_jsonl(&self) -> Result<String, String> {
        let mut out = String::new();
        for b in &self.blocks {
            let line = serde_json::to_string(b)
                .map_err(|e| format!("serializing provenance block: {e}"))?;
            out.push_str(&line);
            out.push('\n');
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provenance_produces_sha256_dom_path_and_byte_offsets() {
        let html = "<html><head><title>Spec</title></head><body><article>\
            <p>RustScrapling records cryptographic provenance for every extracted paragraph in detail.</p>\
            <p>Deterministic replay guarantees identical output from archived WARC payloads across runs.</p>\
            </article></body></html>";
        let meta = ProvenanceMeta {
            source_url: "https://example.com/spec".into(),
            fetched_at_unix_ms: 1_764_700_000_000,
            status: 200,
        };
        let doc = extract_with_provenance(html, &meta, None).unwrap();
        assert!(doc.document_hash.starts_with("sha256:"));
        assert_eq!(doc.document_hash.len(), 71);
        assert_eq!(doc.blocks.len(), 2);
        assert!(doc.blocks[0].dom_path.contains("/article/p"));
        assert!(doc.blocks[0].html_byte_offset.is_some());
        let off = doc.blocks[0].html_byte_offset.unwrap();
        let len = doc.blocks[0].html_byte_len.unwrap();
        assert_eq!(&html[off..off + len], doc.blocks[0].text);

        let md = doc.to_footnote_markdown();
        assert!(md.contains("[^1]"));
        assert!(md.contains("sha256:"));
        let jsonl = doc.to_jsonl().unwrap();
        assert_eq!(jsonl.lines().count(), 2);
    }

    #[test]
    fn a_repeated_sentence_is_located_after_the_previous_paragraph() {
        // The title repeats the first paragraph; its span must be the body copy.
        let html = "<html><head><title>Rust parses every page quickly and safely today.</title></head>\
            <body><article><p>Rust parses every page quickly and safely today.</p>\
            <p>A second paragraph follows the first one in document order here.</p></article></body></html>";
        let meta = ProvenanceMeta {
            source_url: "https://example.com/".into(),
            fetched_at_unix_ms: 0,
            status: 200,
        };
        let doc = extract_with_provenance(html, &meta, None).unwrap();
        let body_start = html.find("<body>").unwrap();
        for block in &doc.blocks {
            let offset = block.html_byte_offset.unwrap();
            assert!(offset > body_start, "{block:?}");
            assert_eq!(
                &html[offset..offset + block.html_byte_len.unwrap()],
                block.text
            );
        }
    }
}
