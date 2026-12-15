//! Extract readable article content, metadata and relevant paragraphs from HTML.
//!
//! The DOM and HTML sanitization are shared by the Markdown and plain-text
//! outputs. Inputs from the network remain *untrusted source material*: HTML
//! filtering can remove invisible instructions and active content, but cannot
//! determine whether visible article prose is an instruction to an LLM.

pub mod binary;
pub mod charts;
pub mod compat;
pub mod corpus;
pub mod dossier;
pub mod dual_path;
pub mod fit_markdown;
mod markdownify;
pub mod media;
mod metadata;
pub mod outline;
pub mod page_type;
pub mod pdf;
pub mod provenance;
mod rank;
mod sanitize;
pub mod source_tier;
pub mod structured;
pub mod tables;
pub mod warc;

pub use binary::{detect_binary_info, is_non_text_binary, sniff_binary_media_type, BinaryInfo};
pub use charts::{
    chart_to_table_rows, extract_charts_from_dom, extract_charts_from_html, infer_unit_from_text,
    parse_cdp_charts_payload, parse_numeric_value, render_charts_csv, render_charts_html,
    render_charts_jsonl, render_charts_markdown, ChartAxis, ChartBounds, ChartExtractionResult,
    ChartPoint, ChartSeries, ChartSource, ChartType, ExtractedChart, RasterChartFallback,
    CDP_CHARTS_SCRIPT_ATTR,
};
pub use corpus::{
    build_corpus_map, classify_primary_source_tier, compress_corpus, compute_simhash64,
    extract_bare_domain, read_section, simhash_hamming_distance, CompressedCorpus,
    CorpusCompressOptions, CorpusCompressionStats, CorpusDocument, CorpusIndex, CorpusMap,
    CorpusSection, DocumentIndexEntry, DomainCount, EvidenceCard, EvidenceKind, PrimarySourceTier,
    TermFrequency, DEFAULT_L0_MAX_BYTES, DEFAULT_L1_MAX_TOKENS, DEFAULT_MAX_CARDS_PER_DOC,
    DEFAULT_SIMHASH_HAMMING_THRESHOLD,
};
pub use dossier::{
    build_dossier, classify_source_tier, Dossier, DossierDuplicate, DossierFact, DossierInput,
    DossierOptions, DossierSource, DossierStats, DEFAULT_MAX_TOKENS as DEFAULT_DOSSIER_MAX_TOKENS,
    DEFAULT_SENTENCE_DEDUP_THRESHOLD, DEFAULT_SIMILARITY_THRESHOLD,
};
pub use dual_path::{
    extract_dual_path_text, extract_feed_items, CapturedJson, DualPathResult, FeedItem,
};
pub use fit_markdown::{
    fit_markdown, fit_markdown_detailed, pack_to_token_budget, FitMarkdownResult,
};
pub use metadata::Metadata;
pub use outline::{
    estimate_tokens, extract_outline, filter_markdown_by_query, parse_markdown_sections,
    parse_query_terms, select_section, select_sections, slugify_heading, DocumentOutline,
    MarkdownSection, OutlineSection, QueryFilterResult, SectionSelectError, SectionSelection,
};
pub use page_type::{
    classify_page_dom, classify_page_html, extract_product_json_ld,
    render_product_summary_markdown, AdaptiveExtractedPage, ExtractionStrategy, PageClassification,
    PageType, PageTypeFeatures, ProductStructuredSummary,
};
pub use pdf::{
    extract_pdf, extract_pdf_page, extract_tables_from_pdf, is_pdf, ExtractedPdf, PdfError,
    PdfExtractOptions, PdfMetadata, DEFAULT_MAX_DECOMPRESSED_BYTES, DEFAULT_MAX_PAGES,
    DEFAULT_MAX_PDF_BYTES,
};
pub use provenance::{
    deterministic_hash, extract_with_provenance, provenance_from_extracted_page, sha256_digest,
    ProvenanceBlock, ProvenanceDocument, ProvenanceMeta,
};
pub use rank::{rank_paragraphs, RankedParagraph};
pub use source_tier::{
    classify_source, classify_url_tier, extract_primary_links, extract_primary_links_from_dom,
    format_md_tier_tag, PrimaryLinkCandidate, SourceClassificationInput, SourceSignal, SourceTier,
};
pub use structured::{extract_structured, extract_structured_from_raw, StructuredData};
pub use tables::{
    build_extracted_table, extract_tables_from_dom, extract_tables_from_html, infer_cell_type,
    infer_column_meta, normalize_jp_ascii, render_tables_csv, render_tables_html,
    render_tables_jsonl, render_tables_markdown, ColumnMeta, ColumnType, ExtractedTable,
    TableExtractionResult, TableKind,
};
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

/// Extracted article content, metadata, and optional Tier 0 structured data.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct ExtractedPage {
    pub metadata: Metadata,
    pub html: String,
    pub markdown: String,
    pub text: String,
    pub headings: Vec<String>,
    pub paragraphs: Vec<RankedParagraph>,
    pub stats: ExtractionStats,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub structured: Option<StructuredData>,
}

/// Extract from raw HTML using the default HTML5 parser.
pub fn extract(html: &str, options: ExtractOptions<'_>) -> Result<ExtractedPage, String> {
    let dom = parse_html(html, &Html5Options::default())?;
    extract_dom(&dom, options)
}

/// Extract from raw HTML with WCXB 7-type classification and adaptive routing
/// metadata included in the result.
pub fn extract_adaptive(
    html: &str,
    options: ExtractOptions<'_>,
) -> Result<AdaptiveExtractedPage, String> {
    let dom = parse_html(html, &Html5Options::default())?;
    extract_dom_adaptive(&dom, options)
}

/// Extract from a previously parsed DOM, without changing the arena.
pub fn extract_dom(dom: &Dom, options: ExtractOptions<'_>) -> Result<ExtractedPage, String> {
    extract_dom_adaptive(dom, options).map(|res| res.page)
}

/// Extract from a previously parsed DOM with WCXB 7-type adaptive routing
/// (Forum comment preservation, Product JSON-LD spec merging, Service/Listing
/// multi-section combination, and Union dual-strategy fallback).
pub fn extract_dom_adaptive(
    dom: &Dom,
    options: ExtractOptions<'_>,
) -> Result<AdaptiveExtractedPage, String> {
    let (mut excluded, mut scan) = sanitize::Exclusions::new_with_scan(dom);
    let classification = page_type::classify_page_dom_with_scan(dom, &scan);
    let mut strategy = ExtractionStrategy::PrimaryDensity;

    // Forum routing: preserve comment/reply/thread containers instead of stripping them.
    if classification.page_type == PageType::Forum {
        let (forum_excl, forum_scan) = sanitize::Exclusions::new_with_scan_opts(dom, false);
        excluded = forum_excl;
        scan = forum_scan;
        strategy = ExtractionStrategy::ForumPreserveComments;
    }

    let metadata = metadata::extract_metadata_with_scan(
        dom,
        &excluded,
        &scan,
        options.page_url,
        options.content_language,
    );
    let selection = select_content_node(dom, &excluded, &scan);
    let (mut root, mut stats, node_stats) = (
        selection.root.unwrap_or(dom.root),
        selection.stats,
        selection.node_stats,
    );

    // Service / Listing / Collection routing: combine multiple high-density sections
    // or repeated card blocks instead of keeping only a single highest-scoring node.
    if !stats.used_full_page_fallback {
        if let Some(promoted) = page_type::promote_multi_section_root(
            dom,
            &scan,
            &node_stats,
            root,
            classification.page_type,
        ) {
            root = promoted;
            let promoted_chars = node_stats[promoted as usize].chars;
            stats = build_stats(stats.page_chars.max(promoted_chars), promoted_chars, false);
            strategy = ExtractionStrategy::MultiSectionCombined;
        }
    }

    let removed_chrome = excluded.filter_unmarked_chrome_with_scan(dom, root, &scan, &node_stats);
    stats.removed_chrome_blocks = removed_chrome.removed_blocks;
    stats.removed_chrome_reasons = removed_chrome.reasons;
    let mut text = if removed_chrome.remaining_visible_chars == 0 {
        String::new()
    } else {
        sanitize::plain_text_with_capacity(
            dom,
            &excluded,
            root,
            removed_chrome.remaining_visible_chars.saturating_mul(2),
        )
    };
    if removed_chrome.remaining_visible_chars == 0 || structured::non_whitespace_chars(&text) == 0 {
        if let Some(toc_root) = excluded.recover_standalone_toc(dom) {
            root = toc_root;
            text = sanitize::plain_text(dom, &excluded, root);
            let recovered_chars = structured::non_whitespace_chars(&text);
            stats = build_stats(recovered_chars, recovered_chars, true);
        }
    }
    let parsed_base = sanitize::parse_base_url(options.page_url);
    let base_ref = parsed_base.as_ref();
    let html = sanitize::sanitized_html_with_base(dom, &excluded, root, base_ref);
    let mut markdown = sanitize::dom_to_markdown_with_base(dom, &excluded, root, base_ref);
    let (headings, raw_paragraphs) = collect_headings_and_paragraphs(dom, &excluded, root, &text);
    let mut paragraphs =
        rank::rank_paragraphs_owned(raw_paragraphs, options.query.unwrap_or_default());

    // Union dual-strategy fallback: when primary density-based extraction is
    // unexpectedly thin, compare against block-based extraction and pick the
    // higher information-density result.
    if let Some((block_md, block_text, block_chars)) =
        page_type::union_block_fallback(dom, &excluded, &scan, &node_stats, &text, base_ref)
    {
        markdown = block_md;
        text = block_text;
        let blocks: Vec<String> = text
            .split("\n\n")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        paragraphs = rank::rank_paragraphs_owned(blocks, options.query.unwrap_or_default());
        let page_chars = stats.page_chars.max(block_chars);
        let retained = round4((block_chars as f64 / page_chars.max(1) as f64).clamp(0.0, 1.0));
        stats.page_chars = page_chars;
        stats.extracted_chars = block_chars;
        stats.retained_ratio = retained;
        stats.discarded_ratio = round4((1.0 - retained).clamp(0.0, 1.0));
        strategy = ExtractionStrategy::UnionBlockFallback;
    }

    // Product routing: merge structured JSON-LD product specs/price/rating with DOM body.
    if classification.page_type == PageType::Product && !scan.script_ids.is_empty() {
        if let Some(prod_summary) = page_type::extract_product_json_ld(dom, &scan.script_ids) {
            if let Some(prod_md) = page_type::render_product_summary_markdown(&prod_summary, &text)
            {
                if markdown.is_empty() {
                    markdown = prod_md.clone();
                } else {
                    markdown.push_str("\n\n");
                    markdown.push_str(&prod_md);
                }
                if text.is_empty() {
                    text = prod_md.clone();
                } else {
                    text.push_str("\n\n");
                    text.push_str(&prod_md);
                }
                let extra_chars = structured::non_whitespace_chars(&prod_md);
                stats.extracted_chars = stats.extracted_chars.saturating_add(extra_chars);
                stats.page_chars = stats.page_chars.max(stats.extracted_chars);
                let mut combined_paras: Vec<String> =
                    paragraphs.into_iter().map(|p| p.text).collect();
                for line in prod_md.lines().map(str::trim).filter(|l| !l.is_empty()) {
                    combined_paras.push(line.to_owned());
                }
                paragraphs =
                    rank::rank_paragraphs_owned(combined_paras, options.query.unwrap_or_default());
                strategy = ExtractionStrategy::ProductJsonLdMerged;
            }
        }
    }

    // GitHub blob pages embed the source lines inside `react-app.embeddedData`
    // (`rawLines`) rather than in static HTML, leaving only a thin header/meta
    // shell without the file contents (#213).
    if !scan.script_ids.is_empty() {
        if let Some((code, lang)) = structured::extract_github_blob_code_with_scripts(
            dom,
            &scan.script_ids,
            options.page_url,
        ) {
            let first_line = code.lines().map(str::trim).find(|l| l.len() >= 8);
            let already_rendered = first_line.is_some_and(|line| text.contains(line));
            let dom_chars = structured::non_whitespace_chars(&text);
            let code_chars = structured::non_whitespace_chars(&code);
            if !already_rendered && code_chars > dom_chars {
                markdown = structured::fenced_code_markdown(&code, &lang);
                let blocks: Vec<String> = code
                    .split("\n\n")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
                paragraphs = rank::rank_paragraphs_owned(blocks, options.query.unwrap_or_default());
                text = code;
                stats.extracted_chars = code_chars;
                stats.page_chars = stats.page_chars.max(code_chars);
                stats.retained_ratio = 1.0;
                stats.discarded_ratio = 0.0;
            }
        }
    }
    Ok(AdaptiveExtractedPage {
        page: ExtractedPage {
            metadata,
            html,
            markdown,
            text,
            headings,
            paragraphs,
            stats,
            structured: None,
        },
        classification,
        strategy,
    })
}

/// Convert the main article content to Markdown, omitting page chrome.
pub fn markdown(html: &str) -> Result<String, String> {
    let dom = parse_html(html, &Html5Options::default())?;
    let (mut excluded, scan) = sanitize::Exclusions::new_with_scan(&dom);
    let selection = select_content_node(&dom, &excluded, &scan);
    let mut root = selection.root.unwrap_or(dom.root);
    let removed_chrome =
        excluded.filter_unmarked_chrome_with_scan(&dom, root, &scan, &selection.node_stats);
    let mut text_if_needed: Option<String> = None;
    if removed_chrome.remaining_visible_chars == 0 {
        if let Some(toc_root) = excluded.recover_standalone_toc(&dom) {
            root = toc_root;
        }
    }
    let mut md = sanitize::dom_to_markdown_with_base(&dom, &excluded, root, None);
    if !scan.script_ids.is_empty() {
        if let Some((code, lang)) =
            structured::extract_github_blob_code_with_scripts(&dom, &scan.script_ids, None)
        {
            let text =
                text_if_needed.get_or_insert_with(|| sanitize::plain_text(&dom, &excluded, root));
            let first_line = code.lines().map(str::trim).find(|l| l.len() >= 8);
            let already_rendered = first_line.is_some_and(|line| text.contains(line));
            let dom_chars = structured::non_whitespace_chars(text);
            let code_chars = structured::non_whitespace_chars(&code);
            if !already_rendered && code_chars > dom_chars {
                md = structured::fenced_code_markdown(&code, &lang);
            }
        }
    }
    Ok(md)
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

/// Opt-in extraction that also collects Tier 0 structured payloads
/// (`__NEXT_DATA__`, `__NUXT__`, `__remixContext`, JSON-LD, RSS/Atom) into
/// [`ExtractedPage::structured`] (#67). When the DOM body is thin or empty,
/// falls back exclusively to a JSON-LD `Article`-family `articleBody` (never
/// `Organization`/`WebSite` descriptions or raw framework JSON).
pub fn extract_with_structured(
    html: &str,
    options: ExtractOptions<'_>,
) -> Result<ExtractedPage, String> {
    let dom = parse_html(html, &Html5Options::default())?;
    let mut page = extract_dom_with_structured(&dom, options)?;
    let feed_items = dual_path::extract_feed_items(html);
    if !feed_items.is_empty() {
        let structured = page.structured.get_or_insert_with(StructuredData::default);
        structured.feed_items = feed_items;
    }
    Ok(page)
}

/// Opt-in Dual-Path extraction complementing thin rendered DOM text with prose
/// from captured browser XHR/fetch JSON responses (#67).
pub fn extract_with_dual_path(
    html: &str,
    options: ExtractOptions<'_>,
    captured: &[CapturedJson],
) -> Result<(ExtractedPage, Option<DualPathResult>), String> {
    let mut page = extract_with_structured(html, options)?;
    let complement = dual_path::extract_dual_path_text(&page.text, captured);
    if let Some(ref found) = complement {
        let raw_paragraphs: Vec<String> = found
            .text
            .split("\n\n")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        let chars = structured::non_whitespace_chars(&found.text);
        page.text = found.text.clone();
        page.markdown = found.text.clone();
        page.paragraphs = rank::rank_paragraphs(&raw_paragraphs, options.query.unwrap_or_default());
        page.stats.extracted_chars = chars;
        page.stats.page_chars = page.stats.page_chars.max(chars);
    }
    Ok((page, complement))
}

/// Opt-in [`extract_dom`] variant that populates [`ExtractedPage::structured`]
/// and applies the strict JSON-LD `Article.articleBody` fallback when needed.
pub fn extract_dom_with_structured(
    dom: &Dom,
    options: ExtractOptions<'_>,
) -> Result<ExtractedPage, String> {
    let mut page = extract_dom(dom, options)?;
    let data = structured::extract_structured(dom);
    if structured::non_whitespace_chars(&page.text) < structured::ARTICLE_BODY_MIN_CHARS {
        if let Some(body) = data.article_body.as_ref() {
            if structured::non_whitespace_chars(body) >= structured::ARTICLE_BODY_MIN_CHARS {
                let raw_paragraphs: Vec<String> = body
                    .split("\n\n")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
                page.text = body.clone();
                page.markdown = body.clone();
                page.paragraphs =
                    rank::rank_paragraphs(&raw_paragraphs, options.query.unwrap_or_default());
            }
        }
    }
    if data.has_data() {
        page.structured = Some(data);
    }
    Ok(page)
}

/// Coverage statistics comparing the selected extraction root against the
/// whole non-chrome page body, so callers can tell when content was discarded
/// or when the full-page fallback kicked in.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct ExtractionStats {
    pub page_chars: usize,
    pub extracted_chars: usize,
    pub retained_ratio: f64,
    pub discarded_ratio: f64,
    pub used_full_page_fallback: bool,
    #[serde(skip_serializing_if = "is_zero")]
    pub removed_chrome_blocks: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub removed_chrome_reasons: Vec<String>,
}

struct ContentSelection {
    root: Option<NodeId>,
    stats: ExtractionStats,
    node_stats: Vec<sanitize::NodeTextStats>,
}

fn round4(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

fn build_stats(
    page_chars: usize,
    extracted_chars: usize,
    used_full_page_fallback: bool,
) -> ExtractionStats {
    let retained = if page_chars == 0 {
        1.0
    } else {
        (extracted_chars as f64 / page_chars as f64).clamp(0.0, 1.0)
    };
    let retained_ratio = round4(retained);
    let discarded_ratio = round4((1.0 - retained_ratio).clamp(0.0, 1.0));
    ExtractionStats {
        page_chars,
        extracted_chars,
        retained_ratio,
        discarded_ratio,
        used_full_page_fallback,
        removed_chrome_blocks: 0,
        removed_chrome_reasons: Vec::new(),
    }
}

/// Minimum visible characters in the page region before a low-retention
/// extraction falls back to `<main>` or `<body>`.
const LOW_RETENTION_MIN_REGION_CHARS: usize = 600;
/// When the best single candidate keeps less than 15% of the page's visible
/// non-chrome characters (common on listing/feed/app pages where each card is
/// an `<article>`), fall back to the full `<main>` or `<body>` region.
const LOW_RETENTION_THRESHOLD: f64 = 0.15;

fn select_content_node(
    dom: &Dom,
    excluded: &sanitize::Exclusions,
    scan: &sanitize::DomScan,
) -> ContentSelection {
    // Compute text, hyperlink, paragraph and subtree-end statistics once.
    // Rewalking every candidate would grow quadratically on large pages.
    let n_nodes = dom.nodes.len();
    let mut stats = vec![sanitize::NodeTextStats::default(); n_nodes];
    for &id in scan.order.iter().rev() {
        let u = id as usize;
        let mut subtree_end = scan.order_index[u];
        let is_excluded = excluded.contains(id);
        let node = dom.node(id);
        let mut current = sanitize::NodeTextStats::default();
        if !is_excluded && node.kind == NodeKind::Text {
            current.chars = crate::structured::non_whitespace_chars(&node.data);
        }
        for &child in dom.children(id) {
            let cs = stats[child as usize];
            subtree_end = subtree_end.max(cs.subtree_end);
            if !is_excluded {
                current.chars += cs.chars;
                current.link_chars += cs.link_chars;
                current.paragraphs += cs.paragraphs;
            }
        }
        current.subtree_end = subtree_end;
        if !is_excluded && node.kind == NodeKind::Element {
            let tag = node.tag.as_ref();
            if tag == "a" {
                current.link_chars = current.chars;
            } else if tag == "p" && current.chars >= 35 {
                current.paragraphs += 1;
            }
        }
        stats[u] = current;
    }

    let mut best: Option<(NodeId, f64)> = None;
    let mut body_id: Option<NodeId> = None;
    let mut main_candidates: Vec<NodeId> = Vec::with_capacity(4);

    for &id in &scan.order {
        let node = dom.node(id);
        if !node.is_element() {
            continue;
        }
        let tag = node.tag.as_ref();
        if body_id.is_none() && tag == "body" {
            body_id = Some(id);
        }
        if scan.eff_excluded[id as usize] {
            continue;
        }
        let is_main_role = !node.attrs.is_empty() && dom.attr(id, "role") == Some("main");
        if tag == "main" || is_main_role {
            main_candidates.push(id);
        }
        if !matches!(tag, "article" | "main" | "section" | "div" | "body") {
            continue;
        }
        let metrics = stats[id as usize];
        let len = metrics.chars;
        if len < 35 {
            continue;
        }
        let density = metrics.link_chars as f64 / len.max(1) as f64;
        let named_content = !node.attrs.is_empty()
            && node
                .attrs
                .iter()
                .any(|(k, v)| matches!(k.as_ref(), "id" | "class") && has_content_token(v));
        let structural_bonus = match tag {
            "article" => 440.0,
            "main" => 350.0,
            "body" => -450.0,
            "section" => 0.0,
            _ => 0.0,
        };
        let role_bonus = if is_main_role { 300.0 } else { 0.0 };
        let score = len as f64 * (1.0 - density.min(1.0) * 1.6)
            + metrics.paragraphs as f64 * 85.0
            + structural_bonus
            + role_bonus
            + if named_content { 260.0 } else { 0.0 };
        if best.is_none_or(|(_, prev)| score > prev) {
            best = Some((id, score));
        }
    }

    let page_chars = body_id
        .map(|id| stats[id as usize].chars)
        .unwrap_or_else(|| stats[dom.root as usize].chars);

    if let (Some((best_id, _)), Some(body_id)) = (best, body_id) {
        let body_stats = stats[body_id as usize];
        let region = main_candidates
            .into_iter()
            .filter(|&id| stats[id as usize].chars * 5 >= body_stats.chars * 2)
            .max_by_key(|&id| stats[id as usize].chars)
            .unwrap_or(body_id);
        let best_chars = stats[best_id as usize].chars;
        let region_chars = stats[region as usize].chars;

        // 1. Listing / feed / app-page low-retention guard: if the winning
        // candidate retains less than 15% of a substantial page (e.g. a single
        // `<article>` card out of a multi-card feed), fall back to `<main>` or
        // `<body>` so the page is not discarded.
        if region != best_id
            && region_chars >= LOW_RETENTION_MIN_REGION_CHARS
            && (best_chars as f64) < (region_chars as f64) * LOW_RETENTION_THRESHOLD
        {
            return ContentSelection {
                root: Some(region),
                stats: build_stats(page_chars, region_chars, true),
                node_stats: stats,
            };
        }

        // 2. Portal / directory guard (D-018): a page whose body is almost all
        // links and holds almost no prose paragraph keeps `<main>` or `<body>`.
        let density = body_stats.link_chars as f64 / body_stats.chars.max(1) as f64;
        if body_stats.paragraphs < 8 && density >= 0.40 {
            let explicit = matches!(dom.node(best_id).tag.as_ref(), "article" | "main");
            if !explicit && (best_chars as f64) < (region_chars as f64) * 0.85 {
                return ContentSelection {
                    root: Some(region),
                    stats: build_stats(page_chars, region_chars, true),
                    node_stats: stats,
                };
            }
        }
    }

    let chosen = best.map(|(id, _)| id).or(body_id);
    let extracted_chars = chosen
        .map(|id| stats[id as usize].chars)
        .unwrap_or(page_chars);
    ContentSelection {
        root: chosen,
        stats: build_stats(page_chars, extracted_chars, false),
        node_stats: stats,
    }
}

#[inline]
fn has_content_token(val: &str) -> bool {
    let bytes = val.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && !bytes[i].is_ascii_alphanumeric() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphanumeric() {
            i += 1;
        }
        let tok = &bytes[start..i];
        let matched = match (tok.len(), tok[0] | 0x20) {
            (4, b'p') => tok.eq_ignore_ascii_case(b"post"),
            (4, b'm') => tok.eq_ignore_ascii_case(b"main"),
            (4, b'b') => tok.eq_ignore_ascii_case(b"body"),
            (5, b'e') => tok.eq_ignore_ascii_case(b"entry"),
            (5, b's') => tok.eq_ignore_ascii_case(b"story"),
            (7, b'a') => tok.eq_ignore_ascii_case(b"article"),
            (7, b'c') => tok.eq_ignore_ascii_case(b"content"),
            _ => false,
        };
        if matched {
            return true;
        }
    }
    false
}

fn collect_headings_and_paragraphs(
    dom: &Dom,
    excluded: &sanitize::Exclusions,
    root: NodeId,
    plain_text: &str,
) -> (Vec<String>, Vec<String>) {
    enum Frame {
        Enter(NodeId, bool),
    }
    let mut headings = Vec::new();
    let mut paragraphs = Vec::new();
    let mut scratch_text = String::with_capacity(256);
    let mut scratch_stack = Vec::with_capacity(32);
    let mut stack = Vec::with_capacity(64);
    stack.push(Frame::Enter(root, false));

    while let Some(Frame::Enter(id, in_para)) = stack.pop() {
        if excluded.contains(id) {
            continue;
        }
        let node = dom.node(id);
        if node.kind != NodeKind::Element {
            continue;
        }
        let tag = node.tag.as_ref();
        let is_heading = matches!(tag, "h1" | "h2" | "h3" | "h4" | "h5" | "h6");
        let is_para = matches!(tag, "p" | "li" | "blockquote");

        if is_heading {
            sanitize::visible_text_into(dom, excluded, id, &mut scratch_text, &mut scratch_stack);
            if !scratch_text.is_empty() {
                headings.push(scratch_text.clone());
            }
            continue;
        }
        if is_para && !in_para {
            sanitize::visible_text_into(dom, excluded, id, &mut scratch_text, &mut scratch_stack);
            if !scratch_text.is_empty() {
                paragraphs.push(scratch_text.clone());
            }
            if tag == "p" {
                continue;
            }
        }

        let child_in_para = in_para || (id != root && is_para);
        for &child in dom.children(id).iter().rev() {
            stack.push(Frame::Enter(child, child_in_para));
        }
    }

    if paragraphs.is_empty() {
        paragraphs = plain_text
            .split('\n')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
    }
    (headings, paragraphs)
}

/// Detect whether extracted article text ends with a login/registration wall
/// that truncated the body (e.g. a short teaser followed by "Sign in or create
/// a free account to keep reading") (#317).
///
/// Returns the matched wall phrase when detected, or `None` for normal pages.
pub fn detect_truncated_login_wall(text: &str) -> Option<&'static str> {
    const STRONG_PHRASES: &[&str] = &[
        "sign in or create a free account to keep reading",
        "sign in to keep reading",
        "sign in to continue reading",
        "sign in to read the full",
        "log in to keep reading",
        "log in to continue reading",
        "log in to read the full",
        "create a free account to keep reading",
        "create a free account to continue reading",
        "create a free account to read",
        "create an account to keep reading",
        "create an account to continue reading",
        "create an account to read",
        "sign up to keep reading",
        "sign up to continue reading",
        "sign up to read the full",
        "subscribe to keep reading",
        "subscribe to continue reading",
        "subscribe to read the full",
        "unlock this article",
        "members-only story",
        "member-only story",
        "続きを読むにはログイン",
        "続きを読むには会員登録",
        "続きは会員限定",
        "ログインして続きを読む",
        "会員登録して続きを読む",
        "無料会員登録で続きを読む",
        "この記事は会員限定です",
        "ここから先は会員限定",
        "ここから先は有料会員限定",
    ];
    const SUPPORT_PHRASES: &[&str] = &[
        "already have an account",
        "terms and privacy policy",
        "free with an account",
        "create a free account",
        "needs no card",
        "無料会員登録",
        "会員限定",
        "ログイン",
    ];

    // Collect only the trailing window (up to the last 10 non-empty lines)
    // in reverse to avoid allocating a Vec over the entire document.
    let mut tail_rev: Vec<&str> = text
        .lines()
        .rev()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(10)
        .collect();
    if tail_rev.is_empty() {
        return None;
    }
    tail_rev.reverse();
    let tail_lines = tail_rev;
    let tail_lower = tail_lines.join("\n").to_lowercase();

    let mut matched_strong: Vec<&'static str> = Vec::new();
    for &phrase in STRONG_PHRASES {
        if tail_lower.contains(phrase) {
            matched_strong.push(phrase);
        }
    }
    let first_strong = *matched_strong.first()?;

    let total_chars = text.chars().count();
    let support_hits = SUPPORT_PHRASES
        .iter()
        .filter(|&&p| tail_lower.contains(p))
        .count();

    // Strong signal at the end of a long (> 5,000 char) full article requires
    // multiple distinct wall phrases to avoid flagging a stray promo box.
    if total_chars > 5_000 && matched_strong.len() < 2 {
        return None;
    }

    let in_last_three = tail_lines[tail_lines.len().saturating_sub(3)..]
        .join("\n")
        .to_lowercase()
        .contains(first_strong);

    if matched_strong.len() >= 2 || support_hits >= 1 || (total_chars < 2_500 && in_last_three) {
        Some(first_strong)
    } else {
        None
    }
}

#[cfg(test)]
mod extraction_coverage_tests {
    use super::*;

    #[test]
    fn listing_page_with_many_article_cards_falls_back_to_main_and_reports_stats() {
        // Real portal/feed pages (e.g. nikkei/zenn/rakuten) are mostly linked
        // headlines plus a small non-link announcement `<article>` card: without
        // the low-retention fallback, the single card beats `<main>` and drops
        // >90% of the page.
        let mut cards = String::from(
            "<article class='notice'><p>Welcome to the daily engineering digest covering systems programming and web tooling.</p></article>",
        );
        for i in 1..=20 {
            cards.push_str(&format!(
                "<div class='item'><a href='/post/{i}'>Rust async pattern #{i}: deep dive into Tokio scheduling, zero-copy HTML parsing, and benchmark methodology</a></div>"
            ));
        }
        let html = format!("<html><body><main>{cards}</main></body></html>");
        let page = extract(&html, ExtractOptions::default()).expect("extract");
        assert!(
            page.stats.used_full_page_fallback,
            "expected full-page fallback on multi-card listing, stats={:?}",
            page.stats
        );
        assert!(
            page.stats.retained_ratio >= 0.90,
            "expected >=90% retention, stats={:?}",
            page.stats
        );
        assert!(
            page.stats.discarded_ratio <= 0.10,
            "expected <=10% discarded, stats={:?}",
            page.stats
        );
        assert!(page.markdown.contains("Rust async pattern #1"));
        assert!(page.markdown.contains("Rust async pattern #20"));
    }

    #[test]
    fn single_article_page_keeps_article_root_without_full_page_fallback() {
        let body_text =
            "Detailed technical analysis of Rust memory layout and ownership guarantees. "
                .repeat(15);
        let html = format!(
            "<html><body><header>Site Title</header><article><h1>Deep Dive</h1><p>{body_text}</p></article><footer>Copyright</footer></body></html>"
        );
        let page = extract(&html, ExtractOptions::default()).expect("extract");
        assert!(!page.stats.used_full_page_fallback);
        assert!(page.stats.retained_ratio > 0.90, "stats={:?}", page.stats);
        assert!(page.stats.page_chars > 500);
        assert_eq!(page.stats.extracted_chars, page.stats.page_chars);
    }

    #[test]
    fn standalone_toc_class_page_is_recovered_without_header_chrome() {
        // Regression for #224 (WHATWG HTML Standard multipage index shape):
        // `<header>` + `<h2 class="no-num no-toc">` + `<ol class="toc">` with
        // `<li id="toc-...">` items.
        let items: String = (1..=30)
            .map(|i| {
                format!(
                    "<li id=\"toc-sec-{i}\"><a href=\"sec-{i}.html\">{i} Specification chapter detailing syntax and semantics</a></li>"
                )
            })
            .collect();
        let html = format!(
            "<html><body><header><h1>HTML Living Standard</h1><nav><a href=\"/issues\">Issues</a></nav></header>\
             <h2 id=\"table-of-contents\" class=\"no-num no-toc\">Table of contents</h2>\
             <ol class=\"toc\">{items}</ol><script>ignoredScript()</script></body></html>"
        );
        let page = extract(&html, ExtractOptions::default()).expect("extract");
        assert!(page.stats.used_full_page_fallback, "stats={:?}", page.stats);
        assert!(
            page.stats.extracted_chars >= 1_000,
            "stats={:?}",
            page.stats
        );
        assert!(page.text.contains("Table of contents"));
        assert!(page.text.contains("Specification chapter detailing syntax"));
        assert!(!page.text.contains("ignoredScript"));
        assert!(!page.text.contains("Issues"));
    }

    #[test]
    fn standalone_large_nav_toc_is_recovered_while_small_nav_shell_stays_empty() {
        // Large standalone `<nav>` outside `<header>`/`<footer>` (W3C TOC shape).
        let items: String = (1..=50)
            .map(|i| {
                format!(
                    "<li id=\"toc-{i}\"><a href=\"#s{i}\">Section {i}: Complete normative grammar and processing rules</a></li>"
                )
            })
            .collect();
        let big = format!(
            "<html><body><header>Banner</header><nav id=\"toc\"><ol class=\"toc\">{items}</ol><script>skip()</script></nav></body></html>"
        );
        let big_page = extract(&big, ExtractOptions::default()).expect("extract big nav");
        assert!(big_page.stats.used_full_page_fallback);
        assert!(big_page.stats.extracted_chars >= 1_500);
        assert!(big_page.text.contains("Section 1:"));
        assert!(!big_page.text.contains("skip()"));
        assert!(!big_page.text.contains("Banner"));

        // Small `<nav>` JS app shell must still produce 0 extracted chars (#123).
        let small = "<html><body><header><nav><a href=\"/\">Home</a> <a href=\"/login\">Login</a></nav></header><div id=\"app\"></div><footer>Copyright</footer></body></html>";
        let small_page = extract(small, ExtractOptions::default()).expect("extract small nav");
        assert_eq!(small_page.stats.extracted_chars, 0);
        assert!(small_page.text.trim().is_empty());
    }

    #[test]
    fn detect_truncated_login_wall_flags_alphasignal_and_japanese_walls_without_false_positives() {
        let alphasignal = "\
RustXNG rewrites Python's SearXNG in Rust and cuts query time 10x.
A short summary of the repository and benchmark claims.
Sign in or create a free account to keep reading.
By continuing, you agree to our Terms and Privacy Policy.
Every news story is free with an account. It takes a minute and needs no card.
Already have an account?
Create a free account to read every news story in full.
";
        assert!(
            detect_truncated_login_wall(alphasignal).is_some(),
            "expected AlphaSignal login wall to be detected"
        );

        let jp_wall = "\
国内半導体メーカーが新工場の稼働計画を発表した。
投資額は総額500億円規模となる見込み。
この記事は会員限定です。続きを読むにはログインまたは無料会員登録が必要です。
";
        assert!(
            detect_truncated_login_wall(jp_wall).is_some(),
            "expected Japanese login wall to be detected"
        );

        // Normal full article with a generic footer link must NOT be flagged.
        let normal_article = format!(
            "# Full Technical Article\n\n{}\n\nSign in | Terms and Privacy Policy\n",
            "Detailed explanation of HTTP/3 framing, QUIC streams, and congestion control. "
                .repeat(30)
        );
        assert_eq!(detect_truncated_login_wall(&normal_article), None);
    }
}
