//! Provenance-annotated extraction (§4.1): cryptographic SHA-256 digests,
//! DOM paths, raw HTML byte offsets, numbered Markdown footnotes, and JSONL.

use crate::{extract_dom, ExtractOptions};
use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use rustscrapling_dom::Dom;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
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
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProvenanceDocument {
    pub source_url: String,
    pub fetched_at_unix_ms: u64,
    pub status: u16,
    pub title: Option<String>,
    /// Cryptographic SHA-256 digest of the raw HTML source (`sha256:<hex>`).
    pub document_hash: String,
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

fn find_dom_path_for_text(dom: &Dom, needle: &str) -> String {
    let probe: String = needle.chars().take(48).collect();
    if probe.is_empty() {
        return "/html/body".to_string();
    }
    for id in dom.descendants_or_self(dom.root) {
        let node = dom.node(id);
        if node.is_element()
            && matches!(
                node.tag.as_ref(),
                "p" | "li"
                    | "blockquote"
                    | "pre"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "h5"
                    | "h6"
                    | "td"
                    | "div"
                    | "article"
                    | "section"
            )
        {
            let text = crate::sanitize::normalize(&crate::sanitize::visible_text(dom, id));
            if text.contains(&probe) {
                // Prefer the most specific (deepest) block element matching the probe.
                let has_more_specific_child = dom.children(id).iter().any(|&cid| {
                    dom.node(cid).is_element()
                        && crate::sanitize::normalize(&crate::sanitize::visible_text(dom, cid))
                            .contains(&probe)
                });
                if !has_more_specific_child {
                    return dom.element_path(id);
                }
            }
        }
    }
    "/html/body".to_string()
}

fn locate_in_raw_html(raw_html: &str, block_text: &str) -> (Option<usize>, Option<usize>) {
    if block_text.is_empty() {
        return (None, None);
    }
    if let Some(pos) = raw_html.find(block_text) {
        return (Some(pos), Some(block_text.len()));
    }
    // Try progressively shorter prefixes to handle inline tags/entities inside paragraphs.
    for take_chars in [48usize, 24, 12] {
        let prefix: String = block_text.chars().take(take_chars).collect();
        if prefix.chars().count() >= 6 {
            if let Some(pos) = raw_html.find(&prefix) {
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

    for (idx, text) in sources.into_iter().enumerate() {
        let content_hash = sha256_digest(text.as_bytes());
        let dom_path = find_dom_path_for_text(&dom, &text);
        let (html_byte_offset, html_byte_len) = locate_in_raw_html(raw_html, &text);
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
        });
    }

    Ok(ProvenanceDocument {
        source_url: meta.source_url.clone(),
        fetched_at_unix_ms: meta.fetched_at_unix_ms,
        status: meta.status,
        title: page.metadata.title,
        document_hash: sha256_digest(raw_html.as_bytes()),
        blocks,
    })
}

impl ProvenanceDocument {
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
}
