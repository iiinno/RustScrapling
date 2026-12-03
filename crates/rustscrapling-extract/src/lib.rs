//! Extract readable article content, metadata and relevant paragraphs from HTML.
//!
//! The DOM and HTML sanitization are shared by the Markdown and plain-text
//! outputs. Inputs from the network remain *untrusted source material*: HTML
//! filtering can remove invisible instructions and active content, but cannot
//! determine whether visible article prose is an instruction to an LLM.

pub mod compat;
mod markdownify;
mod metadata;
pub mod provenance;
mod rank;
mod sanitize;
pub mod warc;

pub use metadata::Metadata;
pub use provenance::{
    deterministic_hash, extract_with_provenance, sha256_digest, ProvenanceBlock,
    ProvenanceDocument, ProvenanceMeta,
};
pub use rank::{rank_paragraphs, RankedParagraph};
pub use warc::{
    append_warc_response, read_warc_responses, replay_warc_provenance, warc_date_from_unix_ms,
    WarcRecord, WarcWriter,
};

use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use rustscrapling_dom::{Dom, NodeId, NodeKind};
use serde::Serialize;

#[derive(Clone, Copy, Debug, Default)]
pub struct ExtractOptions<'a> {
    /// Original page URL, used to resolve canonical links and body hyperlinks.
    pub page_url: Option<&'a str>,
    /// Optional search query. If set, paragraphs are ordered by BM25 score.
    pub query: Option<&'a str>,
    /// The HTTP `Content-Language` header value, the last-resort source of
    /// [`Metadata::language`] after `<html lang>` and `og:locale`.
    pub content_language: Option<&'a str>,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct ExtractedPage {
    pub metadata: Metadata,
    /// Article HTML after active elements, hidden content and unsafe URLs are removed.
    pub html: String,
    pub markdown: String,
    pub text: String,
    pub headings: Vec<String>,
    /// In document order without a query, decreasing relevance with one.
    pub paragraphs: Vec<RankedParagraph>,
}

/// Extract from raw HTML using the default HTML5 parser.
pub fn extract(html: &str, options: ExtractOptions<'_>) -> Result<ExtractedPage, String> {
    let dom = parse_html(html, &Html5Options::default())?;
    extract_dom(&dom, options)
}

/// Extract from a previously parsed DOM, without changing the arena.
pub fn extract_dom(dom: &Dom, options: ExtractOptions<'_>) -> Result<ExtractedPage, String> {
    let excluded = sanitize::Exclusions::new(dom);
    let metadata =
        metadata::extract_metadata(dom, &excluded, options.page_url, options.content_language);
    let root = best_content_node(dom, &excluded).unwrap_or(dom.root);
    let html = sanitize::sanitized_html(dom, &excluded, root, options.page_url);
    let markdown = htmd::convert(&html).map_err(|err| format!("Markdown conversion: {err}"))?;
    let text = sanitize::plain_text(dom, &excluded, root);
    let headings = dom
        .descendants_or_self(root)
        .into_iter()
        .filter(|&id| {
            matches!(
                dom.node(id).tag.as_ref(),
                "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
            ) && !sanitize::has_excluded_ancestor(dom, &excluded, id, root)
        })
        .map(|id| sanitize::normalize(&sanitize::visible_text(dom, &excluded, id)))
        .filter(|s| !s.is_empty())
        .collect();
    let paragraphs = rank::rank_paragraphs(
        &collect_paragraphs(dom, &excluded, root),
        options.query.unwrap_or_default(),
    );
    Ok(ExtractedPage {
        metadata,
        html,
        markdown,
        text,
        headings,
        paragraphs,
    })
}

/// Convert the main article content to Markdown, with the same exclusions as
/// [`extract`]. Unlike converting a whole page, this omits page chrome.
pub fn markdown(html: &str) -> Result<String, String> {
    Ok(extract(html, ExtractOptions::default())?.markdown)
}

fn best_content_node(dom: &Dom, excluded: &sanitize::Exclusions) -> Option<NodeId> {
    // Compute text, hyperlink and paragraph statistics once. Rewalking every
    // candidate would grow quadratically on large category/listing pages.
    #[derive(Clone, Copy, Default)]
    struct Stats {
        chars: usize,
        link_chars: usize,
        paragraphs: usize,
    }
    let order = dom.descendants_or_self(dom.root);
    let mut stats = vec![Stats::default(); dom.nodes.len()];
    for &id in order.iter().rev() {
        if excluded.contains(id) {
            continue;
        }
        let node = dom.node(id);
        let mut current = Stats::default();
        if node.kind == NodeKind::Text {
            current.chars = node.data.chars().filter(|c| !c.is_whitespace()).count();
        }
        for &child in dom.children(id) {
            current.chars += stats[child as usize].chars;
            current.link_chars += stats[child as usize].link_chars;
            current.paragraphs += stats[child as usize].paragraphs;
        }
        if node.tag == "a" {
            current.link_chars = current.chars;
        }
        if node.tag == "p" && current.chars >= 35 {
            current.paragraphs += 1;
        }
        stats[id as usize] = current;
    }
    let mut best: Option<(NodeId, f64)> = None;
    for &id in &order {
        let node = dom.node(id);
        if !node.is_element() || sanitize::has_excluded_ancestor(dom, excluded, id, dom.root) {
            continue;
        }
        if !matches!(
            node.tag.as_ref(),
            "article" | "main" | "section" | "div" | "body"
        ) {
            continue;
        }
        let metrics = stats[id as usize];
        let len = metrics.chars;
        if len < 35 {
            continue;
        }
        let density = metrics.link_chars as f64 / len.max(1) as f64;
        let identifiers = format!(
            "{} {}",
            dom.attr(id, "id").unwrap_or_default(),
            dom.attr(id, "class").unwrap_or_default()
        );
        let named_content = identifiers
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|token| {
                matches!(
                    token.to_ascii_lowercase().as_str(),
                    "article" | "content" | "entry" | "story" | "post" | "main" | "body"
                )
            });
        let structural_bonus = match node.tag.as_ref() {
            "article" => 440.0,
            "main" => 350.0,
            "body" => -450.0,
            "section" => 0.0,
            _ => 0.0,
        };
        let role_bonus = if dom.attr(id, "role") == Some("main") {
            300.0
        } else {
            0.0
        };
        let score = len as f64 * (1.0 - density.min(1.0) * 1.6)
            + metrics.paragraphs as f64 * 85.0
            + structural_bonus
            + role_bonus
            + if named_content { 260.0 } else { 0.0 };
        if best.is_none_or(|(_, prev)| score > prev) {
            best = Some((id, score));
        }
    }
    // A page whose body is almost all links and holds almost no prose paragraph
    // is a directory or a portal: the best-scoring prose block is a footer or a
    // single sidebar item, and narrowing to it throws the page away. Keep the
    // largest <main>, or <body> when the page has none (docs/DECISIONS.md D-018).
    if let (Some((best_id, _)), Some(body_id)) = (
        best,
        order.iter().copied().find(|&id| dom.node(id).tag == "body"),
    ) {
        let body_stats = stats[body_id as usize];
        let density = body_stats.link_chars as f64 / body_stats.chars.max(1) as f64;
        if body_stats.paragraphs < 8 && density >= 0.40 {
            let region = order
                .iter()
                .copied()
                .filter(|&id| {
                    let node = dom.node(id);
                    stats[id as usize].chars * 2 >= body_stats.chars
                        && (node.tag == "main" || dom.attr(id, "role") == Some("main"))
                        && !sanitize::has_excluded_ancestor(dom, excluded, id, dom.root)
                })
                .max_by_key(|&id| stats[id as usize].chars)
                .unwrap_or(body_id);
            // An <article> or <main> block is an explicit article signal; keep it
            // even when it is smaller than the main region.
            let explicit = matches!(dom.node(best_id).tag.as_ref(), "article" | "main");
            let best_chars = stats[best_id as usize].chars as f64;
            let region_chars = stats[region as usize].chars as f64;
            if !explicit && best_chars < region_chars * 0.85 {
                return Some(region);
            }
        }
    }
    best.map(|(id, _)| id).or_else(|| {
        dom.descendants_or_self(dom.root)
            .into_iter()
            .find(|&id| dom.node(id).tag == "body")
    })
}

fn collect_paragraphs(dom: &Dom, excluded: &sanitize::Exclusions, root: NodeId) -> Vec<String> {
    let paragraphs: Vec<_> = dom
        .descendants_or_self(root)
        .into_iter()
        .filter(|&id| {
            matches!(dom.node(id).tag.as_ref(), "p" | "li" | "blockquote")
                && !sanitize::has_excluded_ancestor(dom, excluded, id, root)
                // Don't duplicate nested list items and quoted paragraphs.
                && !dom.ancestors(id).iter().take_while(|&&a| a != root)
                    .any(|&a| matches!(dom.node(a).tag.as_ref(), "p" | "li" | "blockquote"))
        })
        .map(|id| sanitize::normalize(&sanitize::visible_text(dom, excluded, id)))
        .filter(|value| !value.is_empty())
        .collect();
    if !paragraphs.is_empty() {
        return paragraphs;
    }
    let text = sanitize::plain_text(dom, excluded, root);
    text.split('\n')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

pub mod structured;
pub use structured::{DualPathExtraction, StructuredPayload, StructuredSource};
