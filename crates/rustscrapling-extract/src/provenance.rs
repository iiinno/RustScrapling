use crate::{extract_dom, ExtractOptions};
use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use serde::{Deserialize, Serialize};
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
    pub content_hash: String,
    pub dom_path: String,
    pub html_byte_offset: Option<usize>,
    pub html_byte_len: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProvenanceDocument {
    pub source_url: String,
    pub fetched_at_unix_ms: u64,
    pub status: u16,
    pub title: Option<String>,
    pub document_hash: String,
    pub blocks: Vec<ProvenanceBlock>,
}

/// Deterministic 64-bit FNV-1a hex digest (16 hex chars) so provenance hashes
/// stay reproducible across runs without extra dependencies.
pub fn deterministic_hash(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

fn find_html_span(html: &str, block_text: &str) -> (Option<usize>, Option<usize>) {
    let probe: String = block_text
        .split_whitespace()
        .take(5)
        .collect::<Vec<_>>()
        .join(" ");
    if probe.is_empty() {
        return (None, None);
    }
    if let Some(pos) = html.find(&probe) {
        return (Some(pos), Some(probe.len()));
    }
    // Fallback: first non-trivial word
    if let Some(word) = block_text.split_whitespace().find(|w| w.len() >= 5) {
        if let Some(pos) = html.find(word) {
            return (Some(pos), Some(word.len()));
        }
    }
    (None, None)
}

pub fn extract_with_provenance(
    html: &str,
    meta: &ProvenanceMeta,
    query: Option<&str>,
) -> Result<ProvenanceDocument, String> {
    let dom = parse_html(html, &Html5Options::default())?;
    let page = extract_dom(
        &dom,
        ExtractOptions {
            page_url: Some(&meta.source_url),
            query,
        },
    )?;

    // Collect candidate element paths in document order whose text matches blocks
    let mut elem_paths: Vec<(String, String)> = Vec::new();
    for id in dom.descendants_or_self(dom.root) {
        let node = dom.node(id);
        if node.is_element()
            && matches!(
                node.tag.as_ref(),
                "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "li" | "blockquote" | "pre"
            )
        {
            let t = dom.text_content(id).trim().to_string();
            if !t.is_empty() {
                elem_paths.push((t, dom.element_path(id)));
            }
        }
    }

    let mut blocks = Vec::new();
    for (idx, para) in page.paragraphs.iter().enumerate() {
        let text = para.text.trim();
        if text.is_empty() {
            continue;
        }
        let dom_path = elem_paths
            .iter()
            .find(|(t, _)| t == text || t.contains(text) || text.contains(t.as_str()))
            .map(|(_, p)| p.clone())
            .unwrap_or_else(|| format!("/html/body/block[{}]", idx + 1));
        let (html_byte_offset, html_byte_len) = find_html_span(html, text);
        blocks.push(ProvenanceBlock {
            index: blocks.len(),
            text: text.to_string(),
            source_url: meta.source_url.clone(),
            fetched_at_unix_ms: meta.fetched_at_unix_ms,
            status: meta.status,
            content_hash: deterministic_hash(text.as_bytes()),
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
        document_hash: deterministic_hash(html.as_bytes()),
        blocks,
    })
}

impl ProvenanceDocument {
    /// Format as Markdown with numbered footnotes per block (`[^1]`, ...).
    pub fn to_footnote_markdown(&self) -> String {
        let mut body = String::new();
        let mut notes = String::new();
        if let Some(title) = &self.title {
            let _ = writeln!(body, "# {title}\n");
        }
        for (i, b) in self.blocks.iter().enumerate() {
            let n = i + 1;
            let _ = writeln!(body, "{} [^{n}]\n", b.text);
            let off = b
                .html_byte_offset
                .map(|o| o.to_string())
                .unwrap_or_else(|| "none".into());
            let _ = writeln!(
                notes,
                "[^{n}]: url={} | status={} | fetched_at={} | hash={} | dom_path={} | html_offset={}",
                b.source_url, b.status, b.fetched_at_unix_ms, b.content_hash, b.dom_path, off
            );
        }
        if !notes.is_empty() {
            body.push_str(&notes);
        }
        body
    }

    /// Format as JSONL (one JSON object per extracted block).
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
