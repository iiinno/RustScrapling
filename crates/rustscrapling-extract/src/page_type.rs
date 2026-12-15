//! WCXB 7-Type lightweight page classifier and adaptive extraction routing.
//!
//! Classifies HTML documents in a single linear pass over the DOM into one of
//! seven structural page archetypes (`Article`, `Documentation`, `Service`,
//! `Forum`, `Collection`, `Listing`, `Product`) using DOM structural features
//! and embedded JSON-LD `@type` metadata.
//!
//! Adaptive routing uses the classification to:
//! - Preserve `comment`/`reply`/`thread` containers on `Forum` pages.
//! - Merge structured JSON-LD product specs, pricing, and ratings on `Product` pages.
//! - Combine multiple high-density `<section>` or repeated card blocks on
//!   `Service`, `Listing`, and `Collection` pages.
//! - Apply a dual-strategy Union fallback comparing density-based vs block-based
//!   extraction when primary extraction is unexpectedly thin.

use std::collections::HashMap;

use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use rustscrapling_dom::{Dom, NodeId, NodeKind};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::sanitize;
use crate::structured::non_whitespace_chars;

/// Maximum JSON-LD script size inspected during lightweight classification (512 KiB).
const MAX_CLASSIFY_JSON_LD_BYTES: usize = 512 * 1024;

/// Seven WCXB web page archetypes for adaptive extraction routing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageType {
    Article,
    Documentation,
    Service,
    Forum,
    Collection,
    Listing,
    Product,
}

impl PageType {
    /// Human-readable canonical lowercase label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Article => "article",
            Self::Documentation => "documentation",
            Self::Service => "service",
            Self::Forum => "forum",
            Self::Collection => "collection",
            Self::Listing => "listing",
            Self::Product => "product",
        }
    }
}

/// DOM structural and schema features collected in a single pass.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PageTypeFeatures {
    pub article_count: usize,
    pub section_count: usize,
    pub code_block_count: usize,
    pub inline_code_count: usize,
    pub code_char_ratio: f64,
    pub comment_container_count: usize,
    pub repeated_card_groups: usize,
    pub max_card_group_size: usize,
    pub link_text_ratio: f64,
    pub total_visible_chars: usize,
    pub paragraph_count: usize,
    pub heading_count: usize,
    pub table_count: usize,
    pub dl_count: usize,
    pub figure_count: usize,
    pub has_price_signal: bool,
    pub has_doc_signal: bool,
    pub has_service_signal: bool,
    pub json_ld_types: Vec<String>,
}

/// Classification outcome with confidence score in `[0.0, 1.0]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageClassification {
    pub page_type: PageType,
    pub confidence: f64,
    pub features: PageTypeFeatures,
}

/// Strategy chosen by the adaptive extractor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtractionStrategy {
    PrimaryDensity,
    ForumPreserveComments,
    ProductJsonLdMerged,
    MultiSectionCombined,
    UnionBlockFallback,
}

/// Adaptive extraction output pairing the standard [`crate::ExtractedPage`]
/// with WCXB page classification and chosen strategy.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AdaptiveExtractedPage {
    pub page: crate::ExtractedPage,
    pub classification: PageClassification,
    pub strategy: ExtractionStrategy,
}

/// Structured product facts extracted from JSON-LD `Product` entities.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProductStructuredSummary {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub brand: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sku: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub availability: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rating_value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_count: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub specs: Vec<(String, String)>,
}

impl ProductStructuredSummary {
    pub fn has_facts(&self) -> bool {
        self.name.is_some()
            || self.brand.is_some()
            || self.sku.is_some()
            || self.price.is_some()
            || self.rating_value.is_some()
            || !self.specs.is_empty()
            || self.description.is_some()
    }
}

/// Classify raw HTML into one of the 7 WCXB [`PageType`] categories.
pub fn classify_page_html(html: &str) -> Result<PageClassification, String> {
    let dom = parse_html(html, &Html5Options::default())?;
    Ok(classify_page_dom(&dom))
}

/// Classify a parsed DOM in a single pass into a WCXB [`PageType`].
pub fn classify_page_dom(dom: &Dom) -> PageClassification {
    let order = dom.descendants_or_self(dom.root);
    let mut script_ids = Vec::new();
    for &id in &order {
        let node = dom.node(id);
        if node.kind == NodeKind::Element && node.tag.as_ref() == "script" {
            script_ids.push(id);
        }
    }
    classify_page_dom_internal(dom, &order, &script_ids)
}

/// Fast-path classification reusing an already computed [`sanitize::DomScan`].
pub(crate) fn classify_page_dom_with_scan(
    dom: &Dom,
    scan: &sanitize::DomScan,
) -> PageClassification {
    classify_page_dom_internal(dom, &scan.order, &scan.script_ids)
}

fn classify_page_dom_internal(
    dom: &Dom,
    order: &[NodeId],
    script_ids: &[NodeId],
) -> PageClassification {
    let mut features = PageTypeFeatures::default();

    // 1. Collect JSON-LD @type values from script tags.
    for &sid in script_ids {
        let script_type = dom
            .attr(sid, "type")
            .unwrap_or_default()
            .split(';')
            .next()
            .unwrap_or_default()
            .trim();
        if !script_type.eq_ignore_ascii_case("application/ld+json") {
            continue;
        }
        let raw = dom.text_content(sid);
        if raw.len() > MAX_CLASSIFY_JSON_LD_BYTES {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(raw.trim()) {
            collect_json_ld_types(&val, 0, &mut features.json_ld_types);
        }
    }

    // 2. Single linear pass over DOM nodes to gather structural signals.
    let n = dom.nodes.len();
    let mut in_ignored = vec![false; n];
    let mut in_body = vec![false; n];
    let mut in_code = vec![false; n];
    let mut in_link = vec![false; n];

    let mut total_visible_chars = 0usize;
    let mut code_chars = 0usize;
    let mut link_chars = 0usize;
    let mut price_hits = 0usize;
    let mut doc_hits = 0usize;
    let mut service_hits = 0usize;
    let mut forum_schema_dom_hits = 0usize;
    let mut product_schema_dom_hits = 0usize;
    let mut body_id: Option<NodeId> = None;

    for &id in order {
        let u = id as usize;
        let parent = dom.parent(id);
        let p_ignored = parent.is_some_and(|p| in_ignored[p as usize]);
        let p_body = parent.is_some_and(|p| in_body[p as usize]);
        let p_code = parent.is_some_and(|p| in_code[p as usize]);
        let p_link = parent.is_some_and(|p| in_link[p as usize]);

        let node = dom.node(id);
        if node.kind == NodeKind::Element {
            let tag = node.tag.as_ref();
            let ignored_tag = matches!(
                tag,
                "head" | "script" | "style" | "noscript" | "template" | "svg"
            );
            let cur_ignored = p_ignored || ignored_tag;
            in_ignored[u] = cur_ignored;
            let cur_body = p_body || tag == "body";
            in_body[u] = cur_body;
            if body_id.is_none() && tag == "body" {
                body_id = Some(id);
            }
            if cur_ignored || !cur_body {
                continue;
            }
            let cur_code = p_code || matches!(tag, "pre" | "code");
            let cur_link = p_link || tag == "a";
            in_code[u] = cur_code;
            in_link[u] = cur_link;

            match tag {
                "article" => features.article_count += 1,
                "section" => features.section_count += 1,
                "pre" => features.code_block_count += 1,
                "code" if !p_code => features.inline_code_count += 1,
                "p" => features.paragraph_count += 1,
                "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => features.heading_count += 1,
                "table" => features.table_count += 1,
                "dl" => features.dl_count += 1,
                "figure" => features.figure_count += 1,
                _ => {}
            }

            if !node.attrs.is_empty() {
                for (k, v) in &node.attrs {
                    match k.as_ref() {
                        "class" | "id" => {
                            if has_forum_token(v) {
                                features.comment_container_count += 1;
                            }
                            if has_price_or_product_token(v) {
                                price_hits += 1;
                            }
                            if has_doc_token(v) {
                                doc_hits += 1;
                            }
                            if has_service_token(v) {
                                service_hits += 1;
                            }
                        }
                        "itemtype" => {
                            if contains_ascii_ci(v, "product") || contains_ascii_ci(v, "offer") {
                                product_schema_dom_hits += 1;
                            }
                            if contains_ascii_ci(v, "comment")
                                || contains_ascii_ci(v, "discussionforumposting")
                                || contains_ascii_ci(v, "qapage")
                            {
                                forum_schema_dom_hits += 1;
                            }
                        }
                        "itemprop" => {
                            if v.eq_ignore_ascii_case("price")
                                || v.eq_ignore_ascii_case("offers")
                                || v.eq_ignore_ascii_case("sku")
                            {
                                price_hits += 2;
                            }
                        }
                        "data-comment-id" | "data-post-id" | "data-thread-id" => {
                            features.comment_container_count += 1;
                        }
                        "data-product-id" | "data-sku" | "data-price" => {
                            price_hits += 2;
                        }
                        _ => {}
                    }
                }
            }

            // Detect repeated card structures among direct children of container tags.
            if matches!(tag, "div" | "section" | "main" | "ul" | "ol") {
                let children = dom.children(id);
                if children.len() >= 3 {
                    let mut sig_counts: HashMap<(&str, &str), usize> = HashMap::new();
                    let mut article_children = 0usize;
                    for &ch in children {
                        let cn = dom.node(ch);
                        if cn.kind != NodeKind::Element {
                            continue;
                        }
                        let ctag = cn.tag.as_ref();
                        if ctag == "article" {
                            article_children += 1;
                        }
                        if matches!(ctag, "div" | "article" | "li" | "section") {
                            if let Some(cls) = dom.attr(ch, "class") {
                                if let Some(first_cls) = cls.split_whitespace().next() {
                                    if !first_cls.is_empty() {
                                        *sig_counts.entry((ctag, first_cls)).or_insert(0) += 1;
                                    }
                                }
                            }
                        }
                    }
                    let mut local_max = article_children;
                    for &cnt in sig_counts.values() {
                        if cnt > local_max {
                            local_max = cnt;
                        }
                    }
                    if local_max >= 3 {
                        features.repeated_card_groups += 1;
                        if local_max > features.max_card_group_size {
                            features.max_card_group_size = local_max;
                        }
                    }
                }
            }
        } else if node.kind == NodeKind::Text && p_body && !p_ignored {
            let chars = non_whitespace_chars(&node.data);
            total_visible_chars += chars;
            if p_code {
                code_chars += chars;
            }
            if p_link {
                link_chars += chars;
            }
        }
    }

    features.total_visible_chars = total_visible_chars;
    features.code_char_ratio = if total_visible_chars == 0 {
        0.0
    } else {
        (code_chars as f64 / total_visible_chars as f64).clamp(0.0, 1.0)
    };
    features.link_text_ratio = if total_visible_chars == 0 {
        0.0
    } else {
        (link_chars as f64 / total_visible_chars as f64).clamp(0.0, 1.0)
    };
    features.has_price_signal = price_hits >= 2 || product_schema_dom_hits > 0;
    features.has_doc_signal = doc_hits >= 2;
    features.has_service_signal = service_hits >= 2;

    // 3. Score all 7 WCXB archetypes deterministically.
    let mut scores = [0.0f64; 7];
    // Index order:
    // 0: Article, 1: Documentation, 2: Service, 3: Forum, 4: Collection, 5: Listing, 6: Product

    // JSON-LD schema signals (high precision)
    for raw_t in &features.json_ld_types {
        let t = strip_schema_prefix(raw_t);
        match t {
            "Product" | "IndividualProduct" | "ProductModel" | "ProductGroup" => {
                scores[6] += 8.0;
            }
            "Offer" | "AggregateOffer" => {
                scores[6] += 3.0;
            }
            "DiscussionForumPosting" | "QAPage" | "Question" | "SocialMediaPosting" => {
                scores[3] += 8.0;
            }
            "Comment" | "Answer" => {
                scores[3] += 2.5;
            }
            "TechArticle" | "APIReference" | "SoftwareSourceCode" | "HowTo" => {
                scores[1] += 6.5;
            }
            "Article" | "NewsArticle" | "BlogPosting" | "ScholarlyArticle" | "Report" => {
                scores[0] += 6.0;
            }
            "CollectionPage" | "ImageGallery" => {
                scores[4] += 7.0;
            }
            "SearchResultsPage" | "ItemList" => {
                scores[5] += 6.5;
            }
            "Service"
            | "WebApplication"
            | "SoftwareApplication"
            | "ProfessionalService"
            | "FAQPage" => {
                scores[2] += 6.5;
            }
            _ => {}
        }
    }

    // Product DOM signals
    if product_schema_dom_hits > 0 {
        scores[6] += 5.0;
    }
    if price_hits >= 2 {
        scores[6] += 3.5 + (price_hits.min(6) as f64 * 0.5);
    }

    // Forum DOM signals
    if forum_schema_dom_hits > 0 {
        scores[3] += 5.0;
    }
    if features.comment_container_count >= 3 {
        scores[3] += 4.5 + (features.comment_container_count.min(12) as f64 * 0.6);
    } else if features.comment_container_count == 2 {
        scores[3] += 2.0;
    }

    // Documentation DOM signals
    if features.code_block_count >= 2 || features.code_char_ratio >= 0.14 {
        scores[1] += 4.0
            + (features.code_block_count.min(8) as f64 * 0.6)
            + (features.code_char_ratio * 8.0);
    }
    if features.has_doc_signal {
        scores[1] += 3.0;
    }
    if features.inline_code_count >= 4 && features.heading_count >= 3 {
        scores[1] += 2.0;
    }

    // Service / Landing page DOM signals
    if features.has_service_signal {
        scores[2] += 4.0;
    }
    if features.section_count >= 3 && features.article_count == 0 && features.code_block_count == 0
    {
        scores[2] += 3.0 + (features.section_count.min(8) as f64 * 0.4);
    }

    // Listing vs Collection DOM signals
    if features.max_card_group_size >= 4 && features.link_text_ratio >= 0.35 {
        scores[5] += 5.0 + (features.max_card_group_size.min(15) as f64 * 0.25);
    } else if features.link_text_ratio >= 0.45 && features.paragraph_count < 8 {
        scores[5] += 4.5;
    }

    if features.max_card_group_size >= 3 && features.link_text_ratio < 0.35 {
        scores[4] += 4.0 + (features.figure_count.min(8) as f64 * 0.4);
    }
    if features.article_count >= 3 && features.link_text_ratio < 0.45 {
        scores[4] += 3.5;
    }

    // Article DOM signals (baseline prose structure)
    if features.article_count == 1 {
        scores[0] += 3.0;
    }
    if features.paragraph_count >= 3 && features.link_text_ratio < 0.30 {
        scores[0] += 2.5 + (features.paragraph_count.min(10) as f64 * 0.2);
    }
    if scores.iter().all(|&s| s == 0.0) {
        scores[0] = 1.0;
    }

    const TYPES: [PageType; 7] = [
        PageType::Article,
        PageType::Documentation,
        PageType::Service,
        PageType::Forum,
        PageType::Collection,
        PageType::Listing,
        PageType::Product,
    ];

    let mut best_idx = 0usize;
    let mut best_score = scores[0];
    let mut second_score = 0.0f64;
    for (idx, &sc) in scores.iter().enumerate().skip(1) {
        if sc > best_score {
            second_score = best_score;
            best_score = sc;
            best_idx = idx;
        } else if sc > second_score {
            second_score = sc;
        }
    }

    let margin = (best_score - second_score).max(0.0);
    let confidence = if best_score <= 0.0 {
        0.5
    } else {
        ((0.5 + 0.5 * (margin / (best_score + 1.0))).clamp(0.5, 0.99) * 1000.0).round() / 1000.0
    };

    PageClassification {
        page_type: TYPES[best_idx],
        confidence,
        features,
    }
}

/// Extract structured JSON-LD `Product` facts (name, brand, price, currency,
/// availability, rating, SKU, description, additionalProperty specs).
pub fn extract_product_json_ld(
    dom: &Dom,
    script_ids: &[NodeId],
) -> Option<ProductStructuredSummary> {
    let mut summary = ProductStructuredSummary::default();
    for &sid in script_ids {
        let script_type = dom
            .attr(sid, "type")
            .unwrap_or_default()
            .split(';')
            .next()
            .unwrap_or_default()
            .trim();
        if !script_type.eq_ignore_ascii_case("application/ld+json") {
            continue;
        }
        let raw = dom.text_content(sid);
        if raw.len() > MAX_CLASSIFY_JSON_LD_BYTES {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(raw.trim()) else {
            continue;
        };
        extract_product_from_value(&val, 0, &mut summary);
    }
    if summary.has_facts() {
        Some(summary)
    } else {
        None
    }
}

/// Render structured JSON-LD product facts into Markdown lines, omitting fields
/// whose values are already present verbatim in `existing_text`.
pub fn render_product_summary_markdown(
    summary: &ProductStructuredSummary,
    existing_text: &str,
) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    let already_has = |val: &str| !val.is_empty() && existing_text.contains(val);

    if let Some(ref name) = summary.name {
        if !already_has(name) {
            lines.push(format!("- **Product**: {name}"));
        }
    }
    if let Some(ref brand) = summary.brand {
        if !already_has(brand) {
            lines.push(format!("- **Brand**: {brand}"));
        }
    }
    if let Some(ref price) = summary.price {
        let formatted = match summary.currency.as_deref() {
            Some(cur) if !cur.is_empty() => format!("{price} {cur}"),
            _ => price.clone(),
        };
        if !already_has(price) {
            lines.push(format!("- **Price**: {formatted}"));
        }
    }
    if let Some(ref avail) = summary.availability {
        if !already_has(avail) {
            lines.push(format!("- **Availability**: {avail}"));
        }
    }
    if let Some(ref rating) = summary.rating_value {
        let formatted = match summary.review_count.as_deref() {
            Some(cnt) if !cnt.is_empty() => format!("{rating}/5 ({cnt} reviews)"),
            _ => format!("{rating}/5"),
        };
        if !already_has(rating) {
            lines.push(format!("- **Rating**: {formatted}"));
        }
    }
    if let Some(ref sku) = summary.sku {
        if !already_has(sku) {
            lines.push(format!("- **SKU**: {sku}"));
        }
    }
    for (k, v) in &summary.specs {
        if !v.is_empty() && !already_has(v) {
            lines.push(format!("- **{k}**: {v}"));
        }
    }
    if let Some(ref desc) = summary.description {
        if !desc.is_empty() && !already_has(desc) {
            lines.push(String::new());
            lines.push(desc.clone());
        }
    }

    if lines.is_empty() {
        None
    } else {
        let mut out = String::from("## Product Specifications\n\n");
        out.push_str(&lines.join("\n"));
        Some(out)
    }
}

fn extract_product_from_value(val: &Value, depth: usize, out: &mut ProductStructuredSummary) {
    if depth > 12 {
        return;
    }
    match val {
        Value::Object(map) => {
            if is_product_json_ld_object(map) {
                if out.name.is_none() {
                    out.name = json_str(map.get("name"));
                }
                if out.sku.is_none() {
                    out.sku = json_str(map.get("sku")).or_else(|| json_str(map.get("mpn")));
                }
                if out.description.is_none() {
                    out.description = json_str(map.get("description"));
                }
                if out.brand.is_none() {
                    out.brand = match map.get("brand") {
                        Some(Value::String(s)) => non_empty_trimmed(s),
                        Some(Value::Object(b)) => json_str(b.get("name")),
                        _ => None,
                    };
                }
                if let Some(offers) = map.get("offers") {
                    extract_offer_fields(offers, out);
                }
                if let Some(Value::Object(rating)) = map.get("aggregateRating") {
                    if out.rating_value.is_none() {
                        out.rating_value = json_scalar(rating.get("ratingValue"));
                    }
                    if out.review_count.is_none() {
                        out.review_count = json_scalar(rating.get("reviewCount"))
                            .or_else(|| json_scalar(rating.get("ratingCount")));
                    }
                }
                if let Some(Value::Array(props)) = map.get("additionalProperty") {
                    for prop in props.iter().take(24) {
                        if let Value::Object(pm) = prop {
                            if let (Some(k), Some(v)) =
                                (json_str(pm.get("name")), json_scalar(pm.get("value")))
                            {
                                if !out.specs.iter().any(|(ek, _)| ek == &k) {
                                    out.specs.push((k, v));
                                }
                            }
                        }
                    }
                }
            }
            if let Some(graph) = map.get("@graph") {
                extract_product_from_value(graph, depth + 1, out);
            }
            if let Some(main_entity) = map.get("mainEntity") {
                extract_product_from_value(main_entity, depth + 1, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                extract_product_from_value(item, depth + 1, out);
            }
        }
        _ => {}
    }
}

fn extract_offer_fields(offers: &Value, out: &mut ProductStructuredSummary) {
    match offers {
        Value::Object(map) => {
            if out.price.is_none() {
                out.price =
                    json_scalar(map.get("price")).or_else(|| json_scalar(map.get("lowPrice")));
            }
            if out.currency.is_none() {
                out.currency = json_str(map.get("priceCurrency"));
            }
            if out.availability.is_none() {
                out.availability =
                    json_str(map.get("availability")).map(|s| strip_schema_prefix(&s).to_owned());
            }
        }
        Value::Array(items) => {
            for item in items {
                extract_offer_fields(item, out);
            }
        }
        _ => {}
    }
}

fn is_product_json_ld_object(map: &serde_json::Map<String, Value>) -> bool {
    map.get("@type").is_some_and(|kind| {
        kind.as_str()
            .is_some_and(|s| is_product_type_name(strip_schema_prefix(s)))
            || kind.as_array().is_some_and(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .any(|s| is_product_type_name(strip_schema_prefix(s)))
            })
    })
}

fn is_product_type_name(name: &str) -> bool {
    matches!(
        name,
        "Product" | "IndividualProduct" | "ProductModel" | "ProductGroup"
    )
}

fn non_empty_trimmed(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_owned())
    }
}

fn json_str(val: Option<&Value>) -> Option<String> {
    val.and_then(Value::as_str).and_then(non_empty_trimmed)
}

fn json_scalar(val: Option<&Value>) -> Option<String> {
    match val? {
        Value::String(s) => non_empty_trimmed(s),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn strip_schema_prefix(raw: &str) -> &str {
    raw.strip_prefix("https://schema.org/")
        .or_else(|| raw.strip_prefix("http://schema.org/"))
        .unwrap_or(raw)
}

fn collect_json_ld_types(val: &Value, depth: usize, out: &mut Vec<String>) {
    if depth > 12 || out.len() >= 32 {
        return;
    }
    match val {
        Value::Object(map) => {
            if let Some(kind) = map.get("@type") {
                match kind {
                    Value::String(s) => {
                        let t = strip_schema_prefix(s.trim());
                        if !t.is_empty() && !out.iter().any(|x| x == t) {
                            out.push(t.to_owned());
                        }
                    }
                    Value::Array(items) => {
                        for item in items {
                            if let Some(s) = item.as_str() {
                                let t = strip_schema_prefix(s.trim());
                                if !t.is_empty() && !out.iter().any(|x| x == t) {
                                    out.push(t.to_owned());
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            if let Some(graph) = map.get("@graph") {
                collect_json_ld_types(graph, depth + 1, out);
            }
            if let Some(main_entity) = map.get("mainEntity") {
                collect_json_ld_types(main_entity, depth + 1, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_json_ld_types(item, depth + 1, out);
            }
        }
        _ => {}
    }
}

#[inline]
fn contains_ascii_ci(haystack: &str, needle_lower: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() || h.len() < n.len() {
        return false;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

fn has_token_matching(val: &str, pred: impl Fn(&[u8]) -> bool) -> bool {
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
        if pred(&bytes[start..i]) {
            return true;
        }
    }
    false
}

fn has_forum_token(val: &str) -> bool {
    has_token_matching(val, |tok| {
        tok.eq_ignore_ascii_case(b"comment")
            || tok.eq_ignore_ascii_case(b"comments")
            || tok.eq_ignore_ascii_case(b"reply")
            || tok.eq_ignore_ascii_case(b"replies")
            || tok.eq_ignore_ascii_case(b"thread")
            || tok.eq_ignore_ascii_case(b"threads")
            || tok.eq_ignore_ascii_case(b"discussion")
            || tok.eq_ignore_ascii_case(b"forum")
            || tok.eq_ignore_ascii_case(b"answer")
            || tok.eq_ignore_ascii_case(b"answers")
    })
}

fn has_price_or_product_token(val: &str) -> bool {
    has_token_matching(val, |tok| {
        tok.eq_ignore_ascii_case(b"price")
            || tok.eq_ignore_ascii_case(b"product")
            || tok.eq_ignore_ascii_case(b"sku")
            || tok.eq_ignore_ascii_case(b"cart")
            || tok.eq_ignore_ascii_case(b"checkout")
            || tok.eq_ignore_ascii_case(b"buy")
            || tok.eq_ignore_ascii_case(b"addtocart")
            || tok.eq_ignore_ascii_case(b"pricing")
    })
}

fn has_doc_token(val: &str) -> bool {
    has_token_matching(val, |tok| {
        tok.eq_ignore_ascii_case(b"docs")
            || tok.eq_ignore_ascii_case(b"documentation")
            || tok.eq_ignore_ascii_case(b"apidoc")
            || tok.eq_ignore_ascii_case(b"rustdoc")
            || tok.eq_ignore_ascii_case(b"docusaurus")
            || tok.eq_ignore_ascii_case(b"sphinx")
            || tok.eq_ignore_ascii_case(b"mdbook")
            || tok.eq_ignore_ascii_case(b"docstring")
            || tok.eq_ignore_ascii_case(b"reference")
    })
}

fn has_service_token(val: &str) -> bool {
    has_token_matching(val, |tok| {
        tok.eq_ignore_ascii_case(b"hero")
            || tok.eq_ignore_ascii_case(b"features")
            || tok.eq_ignore_ascii_case(b"service")
            || tok.eq_ignore_ascii_case(b"services")
            || tok.eq_ignore_ascii_case(b"solutions")
            || tok.eq_ignore_ascii_case(b"benefits")
            || tok.eq_ignore_ascii_case(b"testimonials")
            || tok.eq_ignore_ascii_case(b"plans")
    })
}

/// For `Service`, `Listing`, and `Collection` pages, check if multiple
/// high-density `<section>` or repeated card blocks exist under `<main>` or
/// `<body>` that would be lost if only a single winning node were extracted.
/// Returns the promoted container node (`<main>` or `<body>`) when combining
/// multiple blocks yields substantially higher coverage.
pub(crate) fn promote_multi_section_root(
    dom: &Dom,
    scan: &sanitize::DomScan,
    node_stats: &[sanitize::NodeTextStats],
    chosen_root: NodeId,
    page_type: PageType,
) -> Option<NodeId> {
    if !matches!(
        page_type,
        PageType::Service | PageType::Listing | PageType::Collection
    ) {
        return None;
    }

    let chosen_chars = node_stats[chosen_root as usize].chars;

    // Locate <main> (or role="main") or <body>.
    let mut body_id: Option<NodeId> = None;
    let mut main_id: Option<NodeId> = None;
    let mut high_density_sections = 0usize;

    for &id in &scan.order {
        let node = dom.node(id);
        if !node.is_element() || scan.eff_excluded[id as usize] {
            continue;
        }
        let tag = node.tag.as_ref();
        if body_id.is_none() && tag == "body" {
            body_id = Some(id);
        }
        if main_id.is_none() && (tag == "main" || dom.attr(id, "role") == Some("main")) {
            main_id = Some(id);
        }
        if tag == "section" || tag == "article" {
            let st = node_stats[id as usize];
            if st.chars >= 60 {
                let link_ratio = st.link_chars as f64 / st.chars.max(1) as f64;
                if link_ratio <= 0.75 {
                    high_density_sections += 1;
                }
            }
        }
    }

    let container = main_id.or(body_id)?;
    if container == chosen_root {
        return None;
    }
    let container_chars = node_stats[container as usize].chars;
    // Promote when multiple high-density sections/cards exist and the single
    // chosen node captured less than 65% of the container's visible content.
    if (high_density_sections >= 2 || page_type == PageType::Listing)
        && container_chars >= chosen_chars.saturating_add(120)
        && (chosen_chars as f64) < (container_chars as f64) * 0.65
    {
        Some(container)
    } else {
        None
    }
}

/// Union-principle dual-strategy fallback: when primary density-based
/// extraction is unexpectedly thin relative to the page body, run a block-based
/// extraction collecting all non-excluded content blocks under `<body>` and
/// return `(markdown, text)` if the block-based result has strictly higher
/// information density.
pub(crate) fn union_block_fallback(
    dom: &Dom,
    excluded: &sanitize::Exclusions,
    scan: &sanitize::DomScan,
    node_stats: &[sanitize::NodeTextStats],
    primary_text: &str,
    base_url: Option<&sanitize::ParsedBaseUrl>,
) -> Option<(String, String, usize)> {
    let body_id = scan
        .order
        .iter()
        .copied()
        .find(|&id| dom.node(id).is_element() && dom.node(id).tag.as_ref() == "body")?;

    let primary_chars = non_whitespace_chars(primary_text);
    let body_chars = node_stats[body_id as usize].chars;

    // Trigger only when primary extraction is unexpectedly thin compared to body.
    let is_thin = primary_chars < 180 && body_chars >= 240;
    let is_low_coverage = body_chars >= 400 && (primary_chars as f64) < (body_chars as f64) * 0.30;
    if !is_thin && !is_low_coverage {
        return None;
    }

    // Collect top-level non-excluded content blocks inside <body> with good
    // information density.
    let mut blocks: Vec<NodeId> = Vec::new();
    let mut covered_until: Option<usize> = None;
    for (idx, &id) in scan.order.iter().enumerate() {
        if id == body_id || scan.eff_excluded[id as usize] || excluded.contains(id) {
            continue;
        }
        if covered_until.is_some_and(|end| idx <= end) {
            continue;
        }
        let node = dom.node(id);
        if !node.is_element() {
            continue;
        }
        let tag = node.tag.as_ref();
        if !matches!(
            tag,
            "section"
                | "article"
                | "main"
                | "p"
                | "table"
                | "pre"
                | "blockquote"
                | "dl"
                | "ul"
                | "ol"
                | "div"
        ) {
            continue;
        }
        let st = node_stats[id as usize];
        if st.chars < 40 {
            continue;
        }
        // Skip generic wrapper <div>s that cover almost the entire body; descend
        // into their more specific content blocks instead.
        if tag == "div" && st.chars * 10 >= body_chars * 8 {
            continue;
        }
        let link_ratio = st.link_chars as f64 / st.chars.max(1) as f64;
        if link_ratio <= 0.65 || matches!(tag, "table" | "pre" | "dl") {
            blocks.push(id);
            covered_until = Some(st.subtree_end);
        }
    }

    if blocks.is_empty() {
        return None;
    }

    let mut md_parts = Vec::with_capacity(blocks.len());
    let mut text_parts = Vec::with_capacity(blocks.len());
    for blk in blocks {
        let m = sanitize::dom_to_markdown_with_base(dom, excluded, blk, base_url);
        let t = sanitize::plain_text(dom, excluded, blk);
        if non_whitespace_chars(&t) >= 20 {
            md_parts.push(m);
            text_parts.push(t);
        }
    }
    if md_parts.is_empty() {
        return None;
    }

    let block_md = md_parts.join("\n\n");
    let block_text = text_parts.join("\n\n");
    let block_chars = non_whitespace_chars(&block_text);

    // Pick the higher information-density result (must meaningfully improve on primary).
    if block_chars > primary_chars.saturating_add(80) {
        Some((block_md, block_text, block_chars))
    } else {
        None
    }
}
