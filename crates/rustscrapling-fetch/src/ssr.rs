//! Pure-Rust Tier 1.5 embedded SSR hydration payload extraction.
//!
//! Many modern SPA / SSR frameworks (Next.js, Nuxt, Redux/Apollo initial state,
//! and rich Schema.org JSON-LD pages) ship a thin HTML shell whose visible body
//! is empty or minimal while embedding the full structured page content inside
//! `<script>` tags. Extracting substantive prose directly from these payloads
//! avoids unnecessary headless-browser launches on static-data shells.

use crate::content::{effective_text_score, useful_text_threshold};
use crate::util::{contains_ascii_ci, escape_html, find_ascii_ci, starts_with_ascii_ci};
use base64::Engine as _;
use regex::bytes::Regex as BytesRegex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::OnceLock;

/// Maximum size of a single `<script>` payload inspected for SSR hydration (4 MiB).
pub const MAX_SSR_SCRIPT_BYTES: usize = 4 * 1024 * 1024;
/// Maximum JSON recursion depth when walking an SSR payload (DoS / stack guard).
pub const MAX_SSR_JSON_DEPTH: usize = 32;
/// Maximum number of distinct content blocks extracted from one payload.
pub const MAX_SSR_TEXT_BLOCKS: usize = 256;
/// Maximum raw JSON bytes retained in `FetchResponse::captured_json`.
pub const MAX_SSR_CAPTURED_JSON_BYTES: usize = 512 * 1024;
/// Weighted length a list entry's title needs to be kept as a heading.
const MIN_ENTRY_TITLE_SCORE: usize = 12;
/// Entry titles without text kept per page, so that a long list cannot use up
/// [`MAX_SSR_TEXT_BLOCKS`] before the article.
const MAX_BARE_TITLES: usize = MAX_SSR_TEXT_BLOCKS / 2;
/// Maximum number of `self.__next_f.push([1, "..."])` calls accumulated per page.
pub const MAX_RSC_PUSH_CALLS: usize = 512;
/// Maximum total unescaped bytes accumulated across RSC flight payloads (2 MiB).
pub const MAX_RSC_FLIGHT_BYTES: usize = 2 * 1024 * 1024;
/// Maximum number of flight stream records processed per page.
pub const MAX_RSC_LINES: usize = 2048;
/// Maximum number of entries in a Nuxt 3 `__NUXT_DATA__` flat devalue array (DoS guard).
pub const MAX_NUXT_TABLE_LEN: usize = 65_536;
/// Maximum dereference steps walked in a Nuxt 3 `__NUXT_DATA__` graph (cycle/DAG guard).
pub const MAX_NUXT_STEPS: usize = 16_384;
/// Maximum `<head>` byte window scanned for academic primary-source metadata (128 KiB).
pub const MAX_PRIMARY_META_HEAD_BYTES: usize = 128 * 1024;

/// Embedded SSR hydration payload format detected on the HTTP tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SsrPayloadKind {
    NextData,
    NextFlight,
    NuxtData,
    RemixContext,
    SvelteKitData,
    VitePressData,
    InitialState,
    JsonLd,
}

impl SsrPayloadKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NextData => "next_data",
            Self::NextFlight => "next_flight",
            Self::NuxtData => "nuxt_data",
            Self::RemixContext => "remix_context",
            Self::SvelteKitData => "sveltekit_data",
            Self::VitePressData => "vitepress_data",
            Self::InitialState => "initial_state",
            Self::JsonLd => "json_ld",
        }
    }

    fn priority(self) -> u8 {
        match self {
            Self::NextData => 5,
            Self::NextFlight => 5,
            Self::RemixContext => 4,
            Self::SvelteKitData => 4,
            Self::VitePressData => 4,
            Self::NuxtData => 3,
            Self::InitialState => 2,
            Self::JsonLd => 1,
        }
    }
}

/// Structured editorial / scholarly article metadata and primary body extracted
/// directly from `<script type="application/ld+json">` (`Article`, `NewsArticle`,
/// `ScholarlyArticle`, `BlogPosting`, `TechArticle`) without building a DOM.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonLdArticle {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub authors: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_published: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_modified: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doi: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub citation_links: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub article_body: Option<String>,
}

/// Alternate machine-readable link discovered in the HTML `<head>`
/// (e.g. `text/markdown`, `application/rss+xml`, `application/atom+xml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlternateLink {
    pub href: String,
    pub media_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// Structured academic and researcher primary-source metadata extracted from
/// HTML `<head>` `<meta>` citation / Dublin Core tags and `<link>` canonical /
/// alternate elements in a single zero-DOM head-window pass.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrimarySourceMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub authors: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arxiv_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pdf_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journal_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dc_title: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dc_identifiers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub markdown_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alternate_links: Vec<AlternateLink>,
}

impl PrimarySourceMeta {
    /// Returns `true` when no primary-source metadata fields were discovered.
    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.authors.is_empty()
            && self.doi.is_none()
            && self.arxiv_id.is_none()
            && self.publication_date.is_none()
            && self.pdf_url.is_none()
            && self.journal_title.is_none()
            && self.dc_title.is_none()
            && self.dc_identifiers.is_empty()
            && self.canonical_url.is_none()
            && self.markdown_url.is_none()
            && self.alternate_links.is_empty()
    }

    /// Best available title (`citation_title` preferred over `DC.title`).
    pub fn effective_title(&self) -> Option<&str> {
        self.title.as_deref().or(self.dc_title.as_deref())
    }

    /// Returns `true` when structured academic / scholarly citation metadata
    /// (DOI, arXiv ID, PDF link, journal, or citation title + authors) is present.
    pub fn has_academic_citation(&self) -> bool {
        self.doi.is_some()
            || self.arxiv_id.is_some()
            || self.pdf_url.is_some()
            || self.journal_title.is_some()
            || (self.title.is_some() && !self.authors.is_empty())
            || (self.dc_title.is_some() && !self.dc_identifiers.is_empty())
    }
}

/// Synthesized HTML document and structured payload extracted from an embedded
/// SSR hydration block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SsrHydrationResult {
    pub kind: SsrPayloadKind,
    pub title: Option<String>,
    pub html: String,
    pub raw_json: String,
    pub text_score: usize,
    pub blocks: usize,
}

impl SsrHydrationResult {
    /// Every paragraph is one of `summaries` (sorted, without duplicates).
    fn only_repeats(&self, summaries: &[String]) -> bool {
        let repeated = summaries
            .iter()
            .filter(|text| self.html.contains(&format!("<p>{}</p>", escape_html(text))))
            .count();
        repeated > 0 && repeated >= self.html.matches("<p>").count()
    }
}

/// Fast zero-allocation single-pass SIMD pre-filter checking whether `bytes`
/// contains any known SSR hydration marker (`__NEXT_DATA__`, `__next_f`,
/// `__NUXT*`, `__remixContext`, `__sveltekit_`, `data-sveltekit-fetched`,
/// `__VP_*` / `__VITEPRESS*` / `__VUEPRESS*`, `__DOCUSAURUS*`,
/// `__INITIAL_STATE__`, `__PRELOADED_STATE__`, `__APOLLO_STATE__`,
/// `<astro-island`, `ld+json`).
///
/// Backed by a compiled ASCII-only (`(?i-u)`) multi-literal `regex::bytes::Regex`
/// (Teddy/memmem SIMD) so non-matching HTML skips in tens of microseconds with
/// zero per-call allocations.
#[inline]
pub fn has_ssr_markers(bytes: &[u8]) -> bool {
    static SSR_MARKER_RE: OnceLock<BytesRegex> = OnceLock::new();
    SSR_MARKER_RE
        .get_or_init(|| {
            BytesRegex::new(
                r"(?i-u)__next_data__|__next_f|__nuxt|__remixcontext|__sveltekit_|__vp_|__vitepress|__vuepress|__docusaurus|__initial_state__|__preloaded_state__|__apollo_state__|ld\+json|<astro-island|data-sveltekit-fetched",
            )
            .expect("valid static SSR marker regex")
        })
        .is_match(bytes)
}

/// Fast zero-allocation SIMD pre-filter specifically for Schema.org
/// `<script type="application/ld+json">` blocks (`ld+json`).
#[inline]
pub fn has_json_ld_markers(bytes: &[u8]) -> bool {
    static JSON_LD_RE: OnceLock<BytesRegex> = OnceLock::new();
    JSON_LD_RE
        .get_or_init(|| BytesRegex::new(r"(?i-u)ld\+json").expect("valid static JSON-LD regex"))
        .is_match(bytes)
}

/// Fast zero-allocation rare-byte pre-filter specifically for Next.js App Router
/// React Server Components streaming flight payloads (`__next_f`).
#[inline]
pub fn has_rsc_flight_markers(bytes: &[u8]) -> bool {
    let mut pos = 0usize;
    while pos < bytes.len() {
        let Some(rel) = bytes[pos..].iter().position(|&b| b == b'_') else {
            return false;
        };
        let i = pos + rel;
        if bytes.get(i + 1) == Some(&b'_') && starts_with_ascii_ci(&bytes[i..], b"__next_f") {
            return true;
        }
        pos = i + 1;
    }
    false
}

/// Extract substantive page content from Next.js App Router React Server
/// Components streaming flight payloads (`self.__next_f.push([1,"..."])`).
///
/// Uses a zero-allocation rare-byte pre-filter (`__next_f`) and strict DoS
/// bounds (`MAX_RSC_PUSH_CALLS`, `MAX_RSC_FLIGHT_BYTES`, `MAX_RSC_LINES`,
/// `MAX_SSR_JSON_DEPTH`, `MAX_SSR_TEXT_BLOCKS`).
pub fn extract_rsc_flight(html: &str, page_url: &str) -> Option<SsrHydrationResult> {
    if !has_rsc_flight_markers(html.as_bytes()) {
        return None;
    }
    let mut stream = String::new();
    let mut push_count = 0usize;
    for script in iter_script_elements(html) {
        if script.body.is_empty()
            || script.body.len() > MAX_SSR_SCRIPT_BYTES
            || script.has_src
            || !is_js_script_type(script.script_type.unwrap_or("").trim())
        {
            continue;
        }
        if has_rsc_flight_markers(script.body.as_bytes()) {
            collect_rsc_flight_chunks(script.body, &mut stream, &mut push_count);
            if push_count >= MAX_RSC_PUSH_CALLS || stream.len() >= MAX_RSC_FLIGHT_BYTES {
                break;
            }
        }
    }
    if stream.is_empty() {
        return None;
    }
    build_rsc_hydration_result(&stream, page_url)
}

/// Extract substantive page content from embedded SSR hydration payloads
/// (`__NEXT_DATA__`, Next.js App Router `self.__next_f.push([1,"..."])`,
/// `__NUXT__` / `__NUXT_DATA__`, Remix `window.__remixContext`, SvelteKit
/// `__sveltekit_*` / `data-sveltekit-fetched`, VitePress / VuePress
/// (`__VP_PAGE_DATA__`, `__VP_SITE_DATA__`, `__VUEPRESS*`),
/// `window.__INITIAL_STATE__`, `window.__PRELOADED_STATE__`,
/// `window.__APOLLO_STATE__`, and `application/ld+json`).
///
/// Returns `None` when no SSR marker is present, JSON parsing fails, or the
/// extracted prose does not meet the calibrated usefulness threshold (ensuring
/// tiny metadata-only scripts still fall back to the browser tier).
pub fn extract_ssr_hydration(html: &str, page_url: &str) -> Option<SsrHydrationResult> {
    let bytes = html.as_bytes();
    if !has_ssr_markers(bytes) {
        return None;
    }

    let head_summary = head_summary_texts(html);
    let mut best: Option<SsrHydrationResult> = None;
    let mut json_ld_values: Vec<(Value, &str)> = Vec::new();
    let mut sveltekit_fetched_values: Vec<(Value, String)> = Vec::new();
    let mut rsc_stream = String::new();
    let mut rsc_push_count = 0usize;

    for script in iter_script_elements(html) {
        if script.body.is_empty() || script.body.len() > MAX_SSR_SCRIPT_BYTES {
            continue;
        }
        let id = script.id.unwrap_or("").trim();
        let ty = script.script_type.unwrap_or("").trim();

        // 1. Next.js `<script id="__NEXT_DATA__" type="application/json">`
        if id.eq_ignore_ascii_case("__NEXT_DATA__") {
            let trimmed = script.body.trim();
            if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
                if let Some(candidate) =
                    build_hydration_result(SsrPayloadKind::NextData, &value, trimmed, page_url)
                {
                    maybe_replace_best(&mut best, candidate);
                }
            }
            continue;
        }

        // 2. Nuxt 3 `<script id="__NUXT_DATA__" type="application/json">`
        if id.eq_ignore_ascii_case("__NUXT_DATA__") {
            let trimmed = script.body.trim();
            if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
                if let Some(candidate) =
                    build_hydration_result(SsrPayloadKind::NuxtData, &value, trimmed, page_url)
                {
                    maybe_replace_best(&mut best, candidate);
                }
            }
            continue;
        }

        // 2b. Docusaurus `<script id="__DOCUSAURUS_DATA__" type="application/json">`
        if id.eq_ignore_ascii_case("__DOCUSAURUS_DATA__") {
            let trimmed = script.body.trim();
            if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
                if let Some(candidate) =
                    build_hydration_result(SsrPayloadKind::InitialState, &value, trimmed, page_url)
                {
                    maybe_replace_best(&mut best, candidate);
                }
            }
            continue;
        }

        // 2c. VitePress / VuePress JSON `<script id="__VP_PAGE_DATA__" ...>` etc.
        if is_vitepress_or_vuepress_script_id(id) {
            let trimmed = script.body.trim();
            if let Ok(value) = parse_json_lenient_js(trimmed) {
                if let Some(candidate) =
                    build_hydration_result(SsrPayloadKind::VitePressData, &value, trimmed, page_url)
                {
                    maybe_replace_best(&mut best, candidate);
                }
            }
            continue;
        }

        // 2d. SvelteKit `<script type="application/json" data-sveltekit-fetched data-url="...">`
        if script.is_sveltekit_fetched && sveltekit_fetched_values.len() < 32 {
            let trimmed = script.body.trim();
            if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
                let unwrapped = unwrap_sveltekit_fetched_envelope(value);
                sveltekit_fetched_values.push((unwrapped, trimmed.to_owned()));
            }
            continue;
        }

        // 3. Schema.org `<script type="application/ld+json">`
        if contains_ascii_ci(ty.as_bytes(), b"ld+json") {
            let trimmed = script.body.trim();
            if let Ok(value) = parse_json_ld_block(trimmed) {
                json_ld_values.push((value, trimmed));
            }
            continue;
        }

        // 4. Inline JS state assignments (`self.__next_f.push`, `window.__remixContext`,
        //    `__sveltekit_*`, `window.__VP_*`, `window.__VUEPRESS*`, `window.__NUXT__`,
        //    `window.__INITIAL_STATE__`, `window.__PRELOADED_STATE__`,
        //    `window.__APOLLO_STATE__`)
        if !script.has_src && is_js_script_type(ty) {
            if rsc_push_count < MAX_RSC_PUSH_CALLS
                && rsc_stream.len() < MAX_RSC_FLIGHT_BYTES
                && has_rsc_flight_markers(script.body.as_bytes())
            {
                collect_rsc_flight_chunks(script.body, &mut rsc_stream, &mut rsc_push_count);
            }
            if let Some((kind, raw_json, value)) = extract_inline_state_json(script.body) {
                if kind == SsrPayloadKind::SvelteKitData && sveltekit_fetched_values.len() < 32 {
                    sveltekit_fetched_values.push((value.clone(), raw_json.clone()));
                }
                if let Some(candidate) = build_hydration_result(kind, &value, &raw_json, page_url) {
                    maybe_replace_best(&mut best, candidate);
                }
            }
        }
    }

    // Evaluate accumulated SvelteKit `data-sveltekit-fetched` script payloads.
    if !sveltekit_fetched_values.is_empty() {
        let combined_value = if sveltekit_fetched_values.len() == 1 {
            sveltekit_fetched_values[0].0.clone()
        } else {
            Value::Array(
                sveltekit_fetched_values
                    .iter()
                    .map(|(v, _)| v.clone())
                    .collect(),
            )
        };
        let raw_json = if sveltekit_fetched_values.len() == 1 {
            sveltekit_fetched_values[0].1.clone()
        } else {
            serde_json::to_string(&combined_value).unwrap_or_default()
        };
        if let Some(candidate) = build_hydration_result(
            SsrPayloadKind::SvelteKitData,
            &combined_value,
            &raw_json,
            page_url,
        ) {
            maybe_replace_best(&mut best, candidate);
        }
    }

    // Evaluate accumulated Next.js App Router RSC flight stream.
    if !rsc_stream.is_empty() {
        if let Some(candidate) = build_rsc_hydration_result(&rsc_stream, page_url) {
            maybe_replace_best(&mut best, candidate);
        }
    }

    // Evaluate Astro `<astro-island props="...">` hydration payloads when no
    // higher-priority framework payload already won.
    if best
        .as_ref()
        .is_none_or(|b| b.kind.priority() <= SsrPayloadKind::InitialState.priority())
        && contains_ascii_ci(bytes, b"<astro-island")
    {
        if let Some(candidate) = extract_astro_island_hydration(html, page_url) {
            maybe_replace_best(&mut best, candidate);
        }
    }

    // Evaluate combined JSON-LD blocks when no richer framework payload already won.
    if !json_ld_values.is_empty()
        && best
            .as_ref()
            .is_none_or(|b| b.kind.priority() <= SsrPayloadKind::JsonLd.priority())
    {
        let value_refs: Vec<&Value> = json_ld_values.iter().map(|(v, _)| v).collect();
        let raw_json = if json_ld_values.len() == 1 {
            json_ld_values[0].1.to_owned()
        } else {
            serde_json::to_string(&value_refs).unwrap_or_default()
        };
        if let Some(article) = extract_json_ld_article_from_values(&value_refs, page_url) {
            if let Some(candidate) = build_json_ld_hydration_result(&article, &raw_json, page_url) {
                maybe_replace_best(&mut best, candidate);
            }
        }
        if best.is_none() {
            let combined_value = if json_ld_values.len() == 1 {
                json_ld_values[0].0.clone()
            } else {
                Value::Array(json_ld_values.iter().map(|(v, _)| v.clone()).collect())
            };
            if let Some(candidate) =
                build_hydration_result(SsrPayloadKind::JsonLd, &combined_value, &raw_json, page_url)
            {
                maybe_replace_best(&mut best, candidate);
            }
        }
    }

    // A payload that only repeats the `<head>` description says what the site
    // is, not what the page shows (nhk.or.jp: a `WebSite` node over an empty
    // `<div id="app">`). The page still has to be rendered.
    best.filter(|result| !result.only_repeats(&head_summary))
}

/// `<meta>` descriptions of the page, normalized like extracted blocks.
fn head_summary_texts(html: &str) -> Vec<String> {
    let mut texts = Vec::new();
    let mut rest = html;
    while let Some(start) = find_ascii_ci(rest.as_bytes(), b"<meta") {
        rest = &rest[start + 5..];
        let Some(end) = find_tag_close(rest.as_bytes()) else {
            break;
        };
        let (name, content) = parse_meta_attrs(&rest[..end]);
        let is_description = name.is_some_and(|name| {
            let name = name.rsplit(':').next().unwrap_or(name);
            name.trim().eq_ignore_ascii_case("description")
        });
        if let (true, Some(content)) = (is_description, content) {
            texts.push(normalize_prose(&decode_html_entities_basic(content)));
        }
        rest = &rest[end..];
    }
    texts.sort();
    texts.dedup();
    texts
}

fn maybe_replace_best(best: &mut Option<SsrHydrationResult>, candidate: SsrHydrationResult) {
    let replace = match best {
        None => true,
        Some(existing) => {
            candidate.kind.priority() > existing.kind.priority()
                || (candidate.kind.priority() == existing.kind.priority()
                    && candidate.text_score > existing.text_score)
        }
    };
    if replace {
        *best = Some(candidate);
    }
}

struct ScriptElement<'a> {
    id: Option<&'a str>,
    script_type: Option<&'a str>,
    has_src: bool,
    is_sveltekit_fetched: bool,
    body: &'a str,
}

/// Zero-DOM single-pass scanner yielding `<script ...>...</script>` elements
/// while skipping HTML comments `<!-- ... -->`.
fn iter_script_elements(html: &str) -> Vec<ScriptElement<'_>> {
    let bytes = html.as_bytes();
    let mut out = Vec::new();
    let mut pos = 0usize;

    while pos < bytes.len() {
        let Some(rel) = bytes[pos..].iter().position(|&b| b == b'<') else {
            break;
        };
        pos += rel;
        let rest = &bytes[pos..];

        // Skip HTML comments.
        if rest.starts_with(b"<!--") {
            if let Some(end_rel) = find_subslice(&rest[4..], b"-->") {
                pos += 4 + end_rel + 3;
                continue;
            }
            break;
        }

        if starts_with_ascii_ci(rest, b"<script")
            && rest
                .get(7)
                .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
        {
            let Some(tag_end_rel) = find_tag_close(&rest[7..]) else {
                break;
            };
            let attrs_str = &html[pos + 7..pos + 7 + tag_end_rel];
            let content_start = pos + 7 + tag_end_rel + 1;
            let self_closing = attrs_str.trim_end().ends_with('/');
            if self_closing {
                pos = content_start;
                continue;
            }
            let Some(close_rel) = find_ascii_ci(&bytes[content_start..], b"</script") else {
                break;
            };
            let body = &html[content_start..content_start + close_rel];
            let (id, script_type, has_src, is_sveltekit_fetched) = parse_script_attrs(attrs_str);
            out.push(ScriptElement {
                id,
                script_type,
                has_src,
                is_sveltekit_fetched,
                body,
            });
            let after_close = content_start + close_rel + 8;
            if let Some(gt_rel) = bytes[after_close..].iter().position(|&b| b == b'>') {
                pos = after_close + gt_rel + 1;
            } else {
                pos = after_close;
            }
            continue;
        }

        pos += 1;
    }

    out
}

#[inline]
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Find the closing `>` of an HTML start tag, respecting single/double quotes.
fn find_tag_close(bytes: &[u8]) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (i, &b) in bytes.iter().enumerate() {
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            return Some(i);
        }
    }
    None
}

/// Extract `id`, `type`, presence of non-empty `src`, and `data-sveltekit-fetched`
/// from `<script ...>` attributes.
fn parse_script_attrs(attrs: &str) -> (Option<&str>, Option<&str>, bool, bool) {
    let bytes = attrs.as_bytes();
    let mut i = 0usize;
    let mut id = None;
    let mut script_type = None;
    let mut has_src = false;
    let mut is_sveltekit_fetched = false;

    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
            && bytes[i] != b'>'
        {
            i += 1;
        }
        let name = &attrs[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let value = if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let val_start = i;
                while i < bytes.len() && bytes[i] != q {
                    i += 1;
                }
                let val = &attrs[val_start..i];
                if i < bytes.len() {
                    i += 1;
                }
                Some(val)
            } else {
                let val_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                Some(&attrs[val_start..i])
            }
        } else {
            None
        };

        if name.eq_ignore_ascii_case("id") {
            id = value;
        } else if name.eq_ignore_ascii_case("type") {
            script_type = value;
        } else if name.eq_ignore_ascii_case("src") && value.is_some_and(|v| !v.trim().is_empty()) {
            has_src = true;
        } else if name.eq_ignore_ascii_case("data-sveltekit-fetched") {
            is_sveltekit_fetched = true;
        }
    }

    (id, script_type, has_src, is_sveltekit_fetched)
}

fn is_vitepress_or_vuepress_script_id(id: &str) -> bool {
    id.eq_ignore_ascii_case("__VP_PAGE_DATA__")
        || id.eq_ignore_ascii_case("__VP_SITE_DATA__")
        || id.eq_ignore_ascii_case("__VP_DATA__")
        || id.eq_ignore_ascii_case("__VITEPRESS_DATA__")
        || id.eq_ignore_ascii_case("__VUEPRESS_DATA__")
        || id.eq_ignore_ascii_case("__VUEPRESS_SSR_CONTEXT__")
}

/// Unwrap SvelteKit `data-sveltekit-fetched` envelopes of the form
/// `{"status":200,"headers":{},"body":"{\"title\":...}"}` so nested JSON
/// API responses are walked directly as structured values.
fn unwrap_sveltekit_fetched_envelope(value: Value) -> Value {
    if let Value::Object(ref map) = value {
        if let Some(Value::String(body)) = map.get("body") {
            let trimmed = body.trim();
            if (trimmed.starts_with('{') || trimmed.starts_with('['))
                && trimmed.len() <= MAX_SSR_SCRIPT_BYTES
            {
                if let Ok(inner) = serde_json::from_str::<Value>(trimmed) {
                    return inner;
                }
            }
        }
    }
    value
}

fn is_js_script_type(ty: &str) -> bool {
    ty.is_empty()
        || ty.eq_ignore_ascii_case("text/javascript")
        || ty.eq_ignore_ascii_case("application/javascript")
        || ty.eq_ignore_ascii_case("module")
}

/// Decode a `JSON.parse(...)` RHS expression, supporting direct JS string
/// literals (`JSON.parse("...")`, `JSON.parse('...')`) as well as base64
/// wrappers (`JSON.parse(atob("..."))` and
/// `JSON.parse(decodeURIComponent(escape(atob("..."))))`).
fn extract_json_parse_rhs(rhs: &str) -> Option<(String, Value)> {
    let after_parse = rhs.strip_prefix("JSON.parse")?.trim_start();
    let inner = after_parse.strip_prefix('(')?.trim_start();

    // Check `atob("...")` or `decodeURIComponent(escape(atob("...")))`
    let b64_arg = if let Some(after_atob) = inner.strip_prefix("atob") {
        after_atob
            .trim_start()
            .strip_prefix('(')
            .map(str::trim_start)
    } else if let Some(after_dec) = inner.strip_prefix("decodeURIComponent") {
        let s = after_dec.trim_start().strip_prefix('(')?.trim_start();
        let s = s
            .strip_prefix("escape")
            .and_then(|r| r.trim_start().strip_prefix('('))
            .map(str::trim_start)
            .unwrap_or(s);
        s.strip_prefix("atob")
            .and_then(|r| r.trim_start().strip_prefix('('))
            .map(str::trim_start)
    } else {
        None
    };

    if let Some(arg) = b64_arg {
        let (encoded, _) = extract_js_string_literal_bounded(arg, MAX_SSR_SCRIPT_BYTES)?;
        let decoded_bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded.trim())
            .ok()?;
        let decoded_str = String::from_utf8(decoded_bytes).ok()?;
        let value = serde_json::from_str::<Value>(&decoded_str).ok()?;
        return Some((decoded_str, value));
    }

    let (unescaped, _) = extract_js_string_literal_bounded(inner, MAX_SSR_SCRIPT_BYTES)?;
    let value = parse_json_lenient_js(&unescaped).ok()?;
    Some((unescaped, value))
}

/// Extract a JSON object/array assigned to `window.__remixContext`,
/// `__sveltekit_*`, VitePress/VuePress globals (`window.__VP_PAGE_DATA__`,
/// `window.__VP_SITE_DATA__`, `window.__VUEPRESS_SSR_CONTEXT__`, etc.),
/// `window.__NUXT__`, `window.__INITIAL_STATE__`,
/// `window.__PRELOADED_STATE__`, or `window.__APOLLO_STATE__`.
fn extract_inline_state_json(script: &str) -> Option<(SsrPayloadKind, String, Value)> {
    const MARKERS: &[(&[u8], SsrPayloadKind)] = &[
        (b"__remixcontext", SsrPayloadKind::RemixContext),
        (b"__vp_page_data__", SsrPayloadKind::VitePressData),
        (b"__vp_site_data__", SsrPayloadKind::VitePressData),
        (b"__vp_data__", SsrPayloadKind::VitePressData),
        (b"__vitepress__", SsrPayloadKind::VitePressData),
        (b"__vuepress_ssr_context__", SsrPayloadKind::VitePressData),
        (b"__vuepress_data__", SsrPayloadKind::VitePressData),
        (b"__vuepress__", SsrPayloadKind::VitePressData),
        (b"__nuxt__", SsrPayloadKind::NuxtData),
        (b"__docusaurus__", SsrPayloadKind::InitialState),
        (b"__initial_state__", SsrPayloadKind::InitialState),
        (b"__preloaded_state__", SsrPayloadKind::InitialState),
        (b"__apollo_state__", SsrPayloadKind::InitialState),
    ];

    let bytes = script.as_bytes();
    for &(marker, kind) in MARKERS {
        let mut search_pos = 0usize;
        while search_pos < bytes.len() {
            let Some(rel) = find_ascii_ci(&bytes[search_pos..], marker) else {
                break;
            };
            let idx = search_pos + rel;
            search_pos = idx + marker.len();
            let after_marker = &script[search_pos..];
            let trimmed = after_marker.trim_start();
            let Some(after_eq) = trimmed.strip_prefix('=').filter(|r| !r.starts_with('=')) else {
                continue;
            };
            let rhs = after_eq.trim_start();

            // Support `JSON.parse("...")`, `JSON.parse('...')`, and `JSON.parse(atob("..."))`.
            if rhs.starts_with("JSON.parse") {
                if let Some((unescaped, value)) = extract_json_parse_rhs(rhs) {
                    return Some((kind, unescaped, value));
                }
                continue;
            }

            // Direct JSON / JS object or array literal: `{...}` or `[...]`.
            if rhs.starts_with('{') || rhs.starts_with('[') {
                if let Some(slice) = slice_balanced_json(rhs) {
                    if let Ok(value) = parse_json_lenient_js(slice) {
                        return Some((kind, slice.to_owned(), value));
                    }
                }
            }
        }
    }

    // SvelteKit inline hydration (`__sveltekit_<hash>` + `const data = [...]` or direct JSON).
    if contains_ascii_ci(bytes, b"__sveltekit_") {
        if let Some((raw_json, value)) = extract_sveltekit_json(script) {
            return Some((SsrPayloadKind::SvelteKitData, raw_json, value));
        }
    }

    None
}

/// Extract embedded hydration JSON from a SvelteKit inline bootstrap script
/// containing `__sveltekit_`.
fn extract_sveltekit_json(script: &str) -> Option<(String, Value)> {
    let bytes = script.as_bytes();
    // 1. Look for `const data = [...]`, `let data = [...]`, `var data = [...]`,
    //    or `data: [...]` inside SvelteKit's bootstrap block.
    let mut search_pos = 0usize;
    while search_pos < bytes.len() {
        let Some(rel) = find_ascii_ci(&bytes[search_pos..], b"data") else {
            break;
        };
        let idx = search_pos + rel;
        let prev_ok = idx == 0
            || !bytes[idx - 1].is_ascii_alphanumeric()
                && bytes[idx - 1] != b'_'
                && bytes[idx - 1] != b'$';
        let after = &script[idx + 4..];
        let trimmed = after.trim_start();
        if prev_ok {
            let rhs_opt = trimmed
                .strip_prefix('=')
                .filter(|r| !r.starts_with('='))
                .or_else(|| trimmed.strip_prefix(':'));
            if let Some(rhs_raw) = rhs_opt {
                let rhs = rhs_raw.trim_start();
                if rhs.starts_with("JSON.parse") {
                    if let Some((unescaped, value)) = extract_json_parse_rhs(rhs) {
                        return Some((unescaped, value));
                    }
                } else if rhs.starts_with('[') || rhs.starts_with('{') {
                    if let Some(slice) = slice_balanced_json(rhs) {
                        if let Ok(value) = parse_json_lenient_js(slice) {
                            return Some((slice.to_owned(), value));
                        }
                    }
                }
            }
        }
        search_pos = idx + 4;
    }

    // 2. Fallback: direct assignment `__sveltekit_<ident> = {...}` or `JSON.parse(...)`.
    if let Some(idx) = find_ascii_ci(bytes, b"__sveltekit_") {
        let mut i = idx + b"__sveltekit_".len();
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        if let Some(after_eq) = script[i..]
            .trim_start()
            .strip_prefix('=')
            .filter(|r| !r.starts_with('='))
        {
            let rhs = after_eq.trim_start();
            if rhs.starts_with("JSON.parse") {
                if let Some((unescaped, value)) = extract_json_parse_rhs(rhs) {
                    return Some((unescaped, value));
                }
            } else if rhs.starts_with('{') || rhs.starts_with('[') {
                if let Some(slice) = slice_balanced_json(rhs) {
                    if let Ok(value) = parse_json_lenient_js(slice) {
                        return Some((slice.to_owned(), value));
                    }
                }
            }
        }
    }

    None
}

/// Parse JSON, tolerating JS object literal syntax emitted by SvelteKit
/// (`devalue.uneval`), Remix, and VitePress serializers: unquoted object keys,
/// single-quoted strings, `void 0` / `undefined` / `NaN` / `Infinity`,
/// `new Date("...")` / `new URL("...")`, and trailing commas outside strings.
fn parse_json_lenient_js(slice: &str) -> Result<Value, serde_json::Error> {
    match serde_json::from_str::<Value>(slice) {
        Ok(v) => Ok(v),
        Err(_) => {
            let normalized = normalize_js_object_literal_to_json(slice);
            serde_json::from_str::<Value>(&normalized)
        }
    }
}

/// Single-pass normalizer converting JS object/array literals (as emitted by
/// SvelteKit `devalue.uneval` and inline hydration blocks) into strict JSON.
fn normalize_js_object_literal_to_json(input: &str) -> String {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len + len / 8);
    let mut i = 0usize;
    let mut expect_key_or_close = false;

    while i < len {
        let b = bytes[i];

        // Preserve double-quoted strings verbatim (including escapes & UTF-8).
        if b == b'"' {
            out.push('"');
            i += 1;
            let mut escaped = false;
            while i < len {
                let ch = input[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    break;
                }
            }
            expect_key_or_close = false;
            continue;
        }

        // Convert single-quoted JS string literals into valid JSON double-quoted strings.
        if b == b'\'' {
            out.push('"');
            i += 1;
            while i < len {
                let ch = input[i..].chars().next().unwrap();
                i += ch.len_utf8();
                if ch == '\\' {
                    if i < len {
                        let next_ch = input[i..].chars().next().unwrap();
                        i += next_ch.len_utf8();
                        match next_ch {
                            '\'' => out.push('\''),
                            '"' => out.push_str("\\\""),
                            'n' | 'r' | 't' | 'b' | 'f' | '\\' | '/' | 'u' => {
                                out.push('\\');
                                out.push(next_ch);
                            }
                            other => out.push(other),
                        }
                    }
                } else if ch == '\'' {
                    break;
                } else if ch == '"' {
                    out.push_str("\\\"");
                } else {
                    out.push(ch);
                }
            }
            out.push('"');
            expect_key_or_close = false;
            continue;
        }

        // Track object key position and strip trailing commas before `}` or `]`.
        if b == b'{' {
            out.push('{');
            i += 1;
            expect_key_or_close = true;
            continue;
        }
        if b == b',' {
            // Look ahead past whitespace for a trailing comma before `}` or `]`.
            let mut j = i + 1;
            while j < len && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < len && (bytes[j] == b'}' || bytes[j] == b']') {
                i += 1;
                continue;
            }
            out.push(',');
            i += 1;
            expect_key_or_close = true;
            continue;
        }
        if b == b'}' || b == b']' || b == b'[' || b == b':' {
            out.push(b as char);
            i += 1;
            expect_key_or_close = false;
            continue;
        }
        if b.is_ascii_whitespace() {
            out.push(b as char);
            i += 1;
            continue;
        }

        // Quote unquoted JS identifier keys when followed by `:`.
        if expect_key_or_close && (b.is_ascii_alphabetic() || b == b'_' || b == b'$') {
            let start = i;
            let mut j = i + 1;
            while j < len
                && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_' || bytes[j] == b'$')
            {
                j += 1;
            }
            let mut k = j;
            while k < len && bytes[k].is_ascii_whitespace() {
                k += 1;
            }
            if k < len && bytes[k] == b':' {
                out.push('"');
                out.push_str(&input[start..j]);
                out.push('"');
                i = j;
                expect_key_or_close = false;
                continue;
            }
        }
        expect_key_or_close = false;

        // Normalize JS non-JSON keywords/constructors outside strings.
        let prev_ident = i > 0
            && (bytes[i - 1].is_ascii_alphanumeric()
                || bytes[i - 1] == b'_'
                || bytes[i - 1] == b'$');
        if !prev_ident {
            if bytes[i..].starts_with(b"void 0")
                && bytes
                    .get(i + 6)
                    .is_none_or(|c| !c.is_ascii_alphanumeric() && *c != b'_')
            {
                out.push_str("null");
                i += 6;
                continue;
            }
            if bytes[i..].starts_with(b"undefined")
                && bytes
                    .get(i + 9)
                    .is_none_or(|c| !c.is_ascii_alphanumeric() && *c != b'_')
            {
                out.push_str("null");
                i += 9;
                continue;
            }
            if bytes[i..].starts_with(b"NaN")
                && bytes
                    .get(i + 3)
                    .is_none_or(|c| !c.is_ascii_alphanumeric() && *c != b'_')
            {
                out.push_str("null");
                i += 3;
                continue;
            }
            if bytes[i..].starts_with(b"-Infinity")
                && bytes
                    .get(i + 9)
                    .is_none_or(|c| !c.is_ascii_alphanumeric() && *c != b'_')
            {
                out.push_str("null");
                i += 9;
                continue;
            }
            if bytes[i..].starts_with(b"Infinity")
                && bytes
                    .get(i + 8)
                    .is_none_or(|c| !c.is_ascii_alphanumeric() && *c != b'_')
            {
                out.push_str("null");
                i += 8;
                continue;
            }
            // `new Date("...")` / `new URL("...")` -> JSON string or `null`.
            if bytes[i..].starts_with(b"new Date(") || bytes[i..].starts_with(b"new URL(") {
                let open_len = if bytes[i..].starts_with(b"new Date(") {
                    9
                } else {
                    8
                };
                let arg_start = i + open_len;
                if let Some(close_rel) = bytes[arg_start..].iter().position(|&c| c == b')') {
                    let arg = input[arg_start..arg_start + close_rel].trim();
                    if let Some((decoded, _)) = extract_js_string_literal_bounded(arg, 1024) {
                        if let Ok(quoted) = serde_json::to_string(&decoded) {
                            out.push_str(&quoted);
                        } else {
                            out.push_str("null");
                        }
                    } else {
                        out.push_str("null");
                    }
                    i = arg_start + close_rel + 1;
                    continue;
                }
            }
        }

        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Slice a balanced JSON / JS object `{...}` or array `[...]` starting at byte
/// 0 of `input`, respecting single/double-quoted string literals and backslash
/// escapes.
fn slice_balanced_json(input: &str) -> Option<&str> {
    let bytes = input.as_bytes();
    let first = *bytes.first()?;
    if first != b'{' && first != b'[' {
        return None;
    }
    let mut depth = 0usize;
    let mut quote: Option<u8> = None;
    let mut escaped = false;

    for (i, &b) in bytes.iter().enumerate() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == q {
                quote = None;
            }
            continue;
        }
        match b {
            b'"' | b'\'' => quote = Some(b),
            b'{' | b'[' => {
                depth += 1;
                if depth > MAX_SSR_JSON_DEPTH * 2 {
                    return None;
                }
            }
            b'}' | b']' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(&input[..=i]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Extract and unescape a single- or double-quoted JS string literal at the
/// start of `input`, stopping early if output exceeds `max_bytes` (DoS guard).
/// Returns `(decoded_string, bytes_consumed)`.
fn extract_js_string_literal_bounded(input: &str, max_bytes: usize) -> Option<(String, usize)> {
    let mut chars = input.char_indices();
    let (_, quote) = chars.next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let mut out = String::new();
    while let Some((idx, ch)) = chars.next() {
        if out.len() > max_bytes {
            return None;
        }
        if ch == '\\' {
            let (_, esc) = chars.next()?;
            match esc {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                '"' => out.push('"'),
                '\'' => out.push('\''),
                '\\' => out.push('\\'),
                '/' => out.push('/'),
                'u' => {
                    let mut hex = String::with_capacity(4);
                    for _ in 0..4 {
                        hex.push(chars.next()?.1);
                    }
                    if let Ok(code) = u32::from_str_radix(&hex, 16) {
                        if let Some(decoded) = char::from_u32(code) {
                            out.push(decoded);
                        }
                    }
                }
                other => out.push(other),
            }
        } else if ch == quote {
            return Some((out, idx + ch.len_utf8()));
        } else {
            out.push(ch);
        }
    }
    None
}

/// Collect unescaped React Server Components flight stream chunks from
/// `self.__next_f.push([1,"..."])` calls within `script_body`, enforcing strict
/// DoS bounds (`MAX_RSC_PUSH_CALLS`, `MAX_RSC_FLIGHT_BYTES`).
fn collect_rsc_flight_chunks(script_body: &str, out: &mut String, push_count: &mut usize) {
    let bytes = script_body.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() && *push_count < MAX_RSC_PUSH_CALLS && out.len() < MAX_RSC_FLIGHT_BYTES
    {
        let Some(rel) = find_ascii_ci(&bytes[pos..], b"__next_f") else {
            break;
        };
        let after_marker = pos + rel + b"__next_f".len();
        let search_end = (after_marker + 64).min(bytes.len());
        let Some(push_rel) = find_ascii_ci(&bytes[after_marker..search_end], b".push") else {
            pos = after_marker;
            continue;
        };
        let mut cursor = after_marker + push_rel + b".push".len();
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if bytes.get(cursor) != Some(&b'(') {
            pos = cursor;
            continue;
        }
        cursor += 1;
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if bytes.get(cursor) != Some(&b'[') {
            pos = cursor;
            continue;
        }
        cursor += 1;
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        // Only channel `1` carries RSC flight data chunks (`[1, "..."]`).
        if bytes.get(cursor) != Some(&b'1') {
            pos = cursor;
            continue;
        }
        cursor += 1;
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if bytes.get(cursor) != Some(&b',') {
            pos = cursor;
            continue;
        }
        cursor += 1;
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        let remaining_cap = MAX_RSC_FLIGHT_BYTES.saturating_sub(out.len());
        if let Some((chunk, consumed)) =
            extract_js_string_literal_bounded(&script_body[cursor..], remaining_cap)
        {
            out.push_str(&chunk);
            *push_count += 1;
            pos = cursor + consumed;
        } else {
            pos = cursor.saturating_add(1);
        }
    }
}

fn build_rsc_hydration_result(stream: &str, page_url: &str) -> Option<SsrHydrationResult> {
    let mut acc = ExtractedBlocks::new();
    let mut captured_values: Vec<Value> = Vec::new();
    parse_rsc_flight_stream(stream, &mut acc, &mut captured_values);

    let raw_json = if captured_values.is_empty() {
        let block_texts: Vec<&str> = acc.blocks.iter().map(|b| b.text.as_str()).collect();
        serde_json::json!({
            "kind": "next_flight",
            "title": acc.title,
            "blocks": block_texts,
        })
        .to_string()
    } else if captured_values.len() == 1 {
        serde_json::to_string(&captured_values[0]).unwrap_or_default()
    } else {
        serde_json::to_string(&captured_values).unwrap_or_default()
    };

    finalize_hydration_result(SsrPayloadKind::NextFlight, acc, &raw_json, page_url)
}

fn parse_rsc_flight_stream(
    stream: &str,
    acc: &mut ExtractedBlocks,
    captured_values: &mut Vec<Value>,
) {
    let bytes = stream.as_bytes();
    let mut pos = 0usize;
    let mut records = 0usize;

    while pos < bytes.len() && records < MAX_RSC_LINES && acc.blocks.len() < MAX_SSR_TEXT_BLOCKS {
        while pos < bytes.len() && matches!(bytes[pos], b'\n' | b'\r' | b' ' | b'\t') {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        records += 1;

        // Check for `<hex_id>:` prefix within the first 16 bytes of the record.
        let colon_limit = (pos + 16).min(bytes.len());
        let colon_pos = bytes[pos..colon_limit]
            .iter()
            .position(|&b| b == b':')
            .map(|rel| pos + rel);

        let payload_start = if let Some(cpos) = colon_pos {
            if cpos > pos && bytes[pos..cpos].iter().all(|b| b.is_ascii_hexdigit()) {
                cpos + 1
            } else {
                pos
            }
        } else {
            pos
        };

        if payload_start >= bytes.len() {
            break;
        }

        match bytes[payload_start] {
            // Raw UTF-8 text chunk: `<id>:T<hex_len>,<payload>`
            b'T' => {
                let len_start = payload_start + 1;
                let comma_limit = (len_start + 16).min(bytes.len());
                if let Some(comma_rel) = bytes[len_start..comma_limit]
                    .iter()
                    .position(|&b| b == b',')
                {
                    let hex_str = &stream[len_start..len_start + comma_rel];
                    let text_start = len_start + comma_rel + 1;
                    if let Ok(byte_len) = usize::from_str_radix(hex_str, 16) {
                        let mut text_end = text_start.saturating_add(byte_len).min(bytes.len());
                        while text_end > text_start && !stream.is_char_boundary(text_end) {
                            text_end -= 1;
                        }
                        if text_end > text_start {
                            acc.push_block(&stream[text_start..text_end], true);
                        }
                        pos = text_end;
                        continue;
                    }
                }
                pos = skip_to_next_newline(bytes, payload_start);
            }
            // Client module imports, preload hints, errors, debug rows -> skip.
            b'I' | b'H' | b'E' | b'D' | b'W' | b'S' | b'M' => {
                pos = skip_to_next_newline(bytes, payload_start);
            }
            // JSON payload (React element tree or serialized props/data).
            b'[' | b'{' | b'"' => {
                let line_end = bytes[payload_start..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map_or(bytes.len(), |rel| payload_start + rel);
                let line = stream[payload_start..line_end].trim_end_matches('\r');
                if let Ok(value) = serde_json::from_str::<Value>(line) {
                    walk_rsc_value(&value, None, 0, acc);
                    if captured_values.len() < 64 {
                        captured_values.push(value);
                    }
                }
                pos = (line_end + 1).min(bytes.len());
            }
            _ => {
                pos = skip_to_next_newline(bytes, payload_start);
            }
        }
    }
}

#[inline]
fn skip_to_next_newline(bytes: &[u8], start: usize) -> usize {
    match bytes[start..].iter().position(|&b| b == b'\n') {
        Some(rel) => start + rel + 1,
        None => bytes.len(),
    }
}

fn is_rsc_skip_tag(tag: &str) -> bool {
    matches!(
        tag.to_ascii_lowercase().as_str(),
        "script"
            | "style"
            | "svg"
            | "path"
            | "link"
            | "meta"
            | "noscript"
            | "template"
            | "iframe"
            | "head"
    )
}

fn is_rsc_reference_token(s: &str) -> bool {
    let trimmed = s.trim();
    if !trimmed.starts_with('$') {
        return false;
    }
    trimmed.len() <= 32 && !trimmed.contains(' ')
}

fn is_rsc_inline_tag(tag: &str) -> bool {
    matches!(
        tag.to_ascii_lowercase().as_str(),
        "span"
            | "strong"
            | "em"
            | "b"
            | "i"
            | "u"
            | "a"
            | "code"
            | "mark"
            | "small"
            | "sub"
            | "sup"
            | "abbr"
            | "time"
            | "kbd"
    )
}

fn heading_level_for_tag(tag: &str) -> Option<u8> {
    let bytes = tag.as_bytes();
    if bytes.len() == 2
        && (bytes[0] == b'h' || bytes[0] == b'H')
        && (b'1'..=b'6').contains(&bytes[1])
    {
        Some(bytes[1] - b'0')
    } else {
        None
    }
}

/// Assemble inline text from an RSC `children` value when it consists strictly
/// of text strings and inline formatting elements (e.g. `["Hello ", ["$", "strong", null, {"children": "world"}], "."]`).
/// Returns `false` if a nested block element is encountered so callers fall back
/// to recursive block walking.
fn collect_rsc_inline_text(value: &Value, depth: usize, out: &mut String) -> bool {
    if depth > 8 || out.len() > 8192 {
        return false;
    }
    match value {
        Value::String(s) => {
            if is_rsc_reference_token(s) {
                return true;
            }
            out.push_str(s);
            true
        }
        Value::Array(items) => {
            if items.len() == 4 && items[0].as_str() == Some("$") {
                let tag = items[1].as_str().unwrap_or("");
                if is_rsc_skip_tag(tag) {
                    return true;
                }
                if !is_rsc_inline_tag(tag) {
                    return false;
                }
                if let Value::Object(props) = &items[3] {
                    if let Some(children) = props.get("children") {
                        return collect_rsc_inline_text(children, depth + 1, out);
                    }
                }
                return true;
            }
            for item in items {
                if !collect_rsc_inline_text(item, depth + 1, out) {
                    return false;
                }
            }
            true
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => true,
        Value::Object(_) => false,
    }
}

fn walk_rsc_value(value: &Value, key: Option<&str>, depth: usize, acc: &mut ExtractedBlocks) {
    if depth > MAX_SSR_JSON_DEPTH || acc.blocks.len() >= MAX_SSR_TEXT_BLOCKS {
        return;
    }
    match value {
        Value::String(s) => {
            if is_rsc_reference_token(s) {
                return;
            }
            if let Some(k) = key {
                if is_noise_key(k) {
                    return;
                }
                if is_title_key(k) {
                    acc.consider_title(s);
                    return;
                }
                let preferred = k.eq_ignore_ascii_case("children")
                    || k.eq_ignore_ascii_case("__html")
                    || is_content_key(k);
                acc.push_block(s, preferred);
            } else {
                acc.push_block(s, false);
            }
        }
        Value::Array(items) => {
            // React Flight element tuple: `["$", tag, key, props]`
            if items.len() == 4 && items[0].as_str() == Some("$") {
                let tag = items[1].as_str().unwrap_or("");
                if is_rsc_skip_tag(tag) {
                    return;
                }
                if let Value::Object(props) = &items[3] {
                    if let Some(Value::Object(inner)) = props.get("dangerouslySetInnerHTML") {
                        if let Some(Value::String(raw_html)) = inner.get("__html") {
                            acc.push_block(raw_html, true);
                        }
                    }
                    if tag.eq_ignore_ascii_case("title") {
                        if let Some(children) = props.get("children") {
                            let mut text = String::new();
                            if collect_rsc_inline_text(children, 0, &mut text) && !text.is_empty() {
                                acc.consider_title(&text);
                                return;
                            }
                        }
                    }
                    if let Some(level) = heading_level_for_tag(tag) {
                        if let Some(children) = props.get("children") {
                            let mut text = String::new();
                            if collect_rsc_inline_text(children, 0, &mut text) && !text.is_empty() {
                                if level == 1 && acc.title.is_none() {
                                    acc.consider_title(&text);
                                } else {
                                    acc.push_heading(&text, level.max(2));
                                }
                                return;
                            }
                        }
                    }
                    if tag.eq_ignore_ascii_case("p")
                        || tag.eq_ignore_ascii_case("li")
                        || tag.eq_ignore_ascii_case("blockquote")
                    {
                        if let Some(children) = props.get("children") {
                            let mut text = String::new();
                            if collect_rsc_inline_text(children, 0, &mut text) && !text.is_empty() {
                                acc.push_block(&text, true);
                                return;
                            }
                        }
                    }
                }
                walk_rsc_value(&items[3], None, depth + 1, acc);
                return;
            }
            for item in items {
                acc.walk_entry(item, |acc| walk_rsc_value(item, key, depth + 1, acc));
                if acc.blocks.len() >= MAX_SSR_TEXT_BLOCKS {
                    break;
                }
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                if is_title_key(k) {
                    if let Value::String(s) = v {
                        if !is_rsc_reference_token(s) {
                            acc.consider_title(s);
                        }
                    }
                }
            }
            for (k, v) in map {
                if is_noise_key(k) || k.eq_ignore_ascii_case("dangerouslySetInnerHTML") {
                    continue;
                }
                walk_rsc_value(v, Some(k), depth + 1, acc);
                if acc.blocks.len() >= MAX_SSR_TEXT_BLOCKS {
                    break;
                }
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    Heading(u8),
    /// The title of a list entry that has no text of its own: an article in a
    /// feed or an item of a menu. Kept, but no evidence that the page was read.
    BareTitle,
    Paragraph,
}

struct ExtractedBlock {
    kind: BlockKind,
    text: String,
}

struct ExtractedBlocks {
    title: Option<String>,
    blocks: Vec<ExtractedBlock>,
    seen_hashes: HashSet<u64>,
}

impl ExtractedBlocks {
    fn new() -> Self {
        Self {
            title: None,
            blocks: Vec::new(),
            seen_hashes: HashSet::new(),
        }
    }

    fn consider_title(&mut self, raw: &str) {
        if self.title.is_some() {
            return;
        }
        let cleaned = normalize_prose(raw);
        let len = cleaned.chars().count();
        if (3..=240).contains(&len)
            && looks_like_human_text(&cleaned)
            && !looks_like_component_name(&cleaned)
        {
            self.title = Some(cleaned);
        }
    }

    /// Walk a list entry and keep its title as a heading above its text. Without
    /// it a feed keeps the summaries of its entries and loses what they are
    /// about (note.com).
    fn walk_entry(&mut self, entry: &Value, walk: impl FnOnce(&mut Self)) {
        let start = self.blocks.len();
        self.push_entry_title(entry);
        let titled = self.blocks.len() > start;
        walk(self);
        let has_text = || {
            self.blocks[start..]
                .iter()
                .any(|block| block.kind == BlockKind::Paragraph)
        };
        if titled && !has_text() {
            let bare = |block: &&ExtractedBlock| block.kind == BlockKind::BareTitle;
            if self.blocks.iter().filter(bare).count() < MAX_BARE_TITLES {
                self.blocks[start].kind = BlockKind::BareTitle;
            } else {
                self.blocks.remove(start);
            }
        }
    }

    /// Short labels (tags) stay out.
    fn push_entry_title(&mut self, entry: &Value) {
        let Value::Object(map) = entry else {
            return;
        };
        if self.title.is_none() {
            return;
        }
        let title = map.iter().find_map(|(key, value)| {
            // `{"name": "viewport", "content": ...}` is a `<meta>` tag.
            let is_title = is_title_key(key) && !(key == "name" && map.contains_key("content"));
            is_title.then(|| value.as_str()).flatten()
        });
        if let Some(title) = title {
            if effective_text_score(title) >= MIN_ENTRY_TITLE_SCORE
                && !looks_like_component_name(title)
            {
                self.push_heading(title, 3);
            }
        }
    }

    fn push_heading(&mut self, raw: &str, level: u8) {
        if self.blocks.len() >= MAX_SSR_TEXT_BLOCKS {
            return;
        }
        let cleaned = normalize_prose(raw);
        let char_count = cleaned.chars().count();
        if !(3..=240).contains(&char_count) || !looks_like_human_text(&cleaned) {
            return;
        }
        if self.title.as_deref() == Some(cleaned.as_str()) {
            return;
        }
        let hash = fnv1a_64(cleaned.as_bytes());
        if self.seen_hashes.insert(hash) {
            self.blocks.push(ExtractedBlock {
                kind: BlockKind::Heading(level.clamp(2, 6)),
                text: cleaned,
            });
        }
    }

    fn push_block(&mut self, raw: &str, preferred_key: bool) {
        if self.blocks.len() >= MAX_SSR_TEXT_BLOCKS {
            return;
        }
        let cleaned = normalize_prose(raw);
        let char_count = cleaned.chars().count();
        let min_chars = if preferred_key { 16 } else { 32 };
        if char_count < min_chars || !looks_like_human_text(&cleaned) {
            return;
        }
        if self.title.as_deref() == Some(cleaned.as_str()) {
            return;
        }
        let hash = fnv1a_64(cleaned.as_bytes());
        if self.seen_hashes.insert(hash) {
            self.blocks.push(ExtractedBlock {
                kind: BlockKind::Paragraph,
                text: cleaned,
            });
        }
    }
}

fn build_hydration_result(
    kind: SsrPayloadKind,
    value: &Value,
    raw_json: &str,
    page_url: &str,
) -> Option<SsrHydrationResult> {
    let mut acc = ExtractedBlocks::new();

    // Focus framework-specific content roots first so article prose appears
    // ahead of layout/config metadata.
    if kind == SsrPayloadKind::NextData {
        if let Some(page_props) = value.get("props").and_then(|p| p.get("pageProps")) {
            walk_value(page_props, None, 0, &mut acc);
        } else {
            walk_value(value, None, 0, &mut acc);
        }
    } else if kind == SsrPayloadKind::RemixContext {
        if let Some(state) = value.get("state") {
            let mut walked_state = false;
            if let Some(Value::Object(loader_map)) = state.get("loaderData") {
                walked_state = true;
                // Walk leaf/page routes before `"root"` layout so the page
                // title & body win over global navigation/footer metadata.
                for (route_id, route_val) in loader_map {
                    if !route_id.eq_ignore_ascii_case("root") {
                        walk_value(route_val, None, 0, &mut acc);
                    }
                }
                if let Some(root_val) = loader_map.get("root") {
                    walk_value(root_val, None, 0, &mut acc);
                }
            } else if let Some(loader_data) = state.get("loaderData") {
                walked_state = true;
                walk_value(loader_data, None, 0, &mut acc);
            }
            if let Some(action_data) = state.get("actionData") {
                if !action_data.is_null() {
                    walked_state = true;
                    walk_value(action_data, None, 0, &mut acc);
                }
            }
            if !walked_state {
                walk_value(value, None, 0, &mut acc);
            }
        } else {
            walk_value(value, None, 0, &mut acc);
        }
    } else if kind == SsrPayloadKind::SvelteKitData {
        walk_sveltekit_value(value, &mut acc);
    } else if kind == SsrPayloadKind::VitePressData {
        walk_vitepress_value(value, 0, &mut acc);
    } else if kind == SsrPayloadKind::NuxtData {
        if let Value::Array(table) = value {
            if looks_like_nuxt3_devalue_table(table) {
                walk_nuxt3_devalue_array(table, &mut acc);
            } else {
                walk_value(value, None, 0, &mut acc);
            }
        } else {
            walk_value(value, None, 0, &mut acc);
        }
    } else {
        walk_value(value, None, 0, &mut acc);
    }

    finalize_hydration_result(kind, acc, raw_json, page_url)
}

/// Walk SvelteKit bootstrap route node arrays (`[{"type":"data","data":{...}}, ...]`)
/// and `data-sveltekit-fetched` payloads, prioritizing leaf route nodes ahead of
/// root layouts so the page title and body take precedence.
fn walk_sveltekit_value(value: &Value, acc: &mut ExtractedBlocks) {
    if let Value::Array(items) = value {
        let looks_like_route_nodes = items.iter().any(|item| {
            item.as_object().is_some_and(|m| {
                m.get("type").and_then(Value::as_str) == Some("data") && m.contains_key("data")
            })
        });
        if looks_like_route_nodes {
            for item in items.iter().rev() {
                if let Some(data_val) = item.as_object().and_then(|m| m.get("data")) {
                    walk_value(data_val, None, 0, acc);
                }
            }
            return;
        }
    }
    walk_value(value, None, 0, acc);
}

/// Walk VitePress / VuePress hydration payloads (`__VP_PAGE_DATA__`,
/// `__VP_SITE_DATA__`, `__VUEPRESS_SSR_CONTEXT__`, etc.), extracting
/// `frontmatter`, `headers` (as semantic headings), and primary prose while
/// skipping navigation/sidebar config noise.
fn walk_vitepress_value(value: &Value, depth: usize, acc: &mut ExtractedBlocks) {
    if depth > MAX_SSR_JSON_DEPTH || acc.blocks.len() >= MAX_SSR_TEXT_BLOCKS {
        return;
    }
    let Value::Object(map) = value else {
        walk_value(value, None, depth, acc);
        return;
    };

    // Unwrap nested `pageData` / `page` containers first when present.
    for container_key in ["pageData", "page", "siteData"] {
        if let Some(nested) = map.get(container_key) {
            if nested.is_object() {
                walk_vitepress_value(nested, depth + 1, acc);
            }
        }
    }

    // 1. Page title & frontmatter title/description.
    if let Some(Value::String(t)) = map.get("title") {
        acc.consider_title(t);
    }
    if let Some(Value::Object(fm)) = map.get("frontmatter") {
        for k in ["title", "headline", "name"] {
            if let Some(Value::String(s)) = fm.get(k) {
                acc.consider_title(s);
            }
        }
        for k in ["description", "abstract", "summary", "excerpt", "lead"] {
            if let Some(Value::String(s)) = fm.get(k) {
                acc.push_block(s, true);
            }
        }
    }
    if let Some(Value::String(desc)) = map.get("description") {
        acc.push_block(desc, true);
    }

    // 2. Primary content fields before headers/auxiliary metadata.
    for content_key in [
        "content",
        "html",
        "body",
        "markdown",
        "excerpt",
        "articleBody",
    ] {
        if let Some(v) = map.get(content_key) {
            walk_value(v, Some(content_key), depth + 1, acc);
        }
    }

    // 3. Structured VitePress/VuePress `headers: [{ level, title, children }]`.
    if let Some(Value::Array(headers)) = map.get("headers") {
        walk_vitepress_headers(headers, 0, acc);
    }

    // 4. Remaining non-noise keys (skipping themeConfig/sidebar/nav/locales).
    for (k, v) in map {
        if matches!(
            k.as_str(),
            "pageData"
                | "page"
                | "siteData"
                | "title"
                | "frontmatter"
                | "description"
                | "content"
                | "html"
                | "body"
                | "markdown"
                | "excerpt"
                | "articleBody"
                | "headers"
                | "themeConfig"
                | "sidebar"
                | "nav"
                | "head"
                | "relativePath"
                | "filePath"
                | "lastUpdated"
                | "base"
                | "appearance"
                | "cleanUrls"
        ) || is_noise_key(k)
        {
            continue;
        }
        walk_value(v, Some(k), depth + 1, acc);
    }
}

fn walk_vitepress_headers(headers: &[Value], depth: usize, acc: &mut ExtractedBlocks) {
    if depth > 6 || acc.blocks.len() >= MAX_SSR_TEXT_BLOCKS {
        return;
    }
    for h in headers {
        let Some(obj) = h.as_object() else {
            continue;
        };
        let level = obj
            .get("level")
            .and_then(Value::as_u64)
            .map_or(2u8, |l| (l as u8).clamp(2, 6));
        if let Some(title) = obj.get("title").and_then(Value::as_str) {
            acc.push_heading(title, level);
        }
        if let Some(Value::Array(children)) = obj.get("children") {
            walk_vitepress_headers(children, depth + 1, acc);
        }
    }
}

/// Parse a `<script type="application/ld+json">` body, tolerating leading/trailing
/// CDATA or JS comment wrappers (`/* ... */`, `// ...`) and raw newlines inside
/// JSON string literals occasionally emitted by CMS templates.
fn parse_json_ld_block(trimmed: &str) -> Result<Value, serde_json::Error> {
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        return Ok(v);
    }
    let cleaned = trimmed
        .trim_start_matches("/*<![CDATA[*/")
        .trim_start_matches("//<![CDATA[")
        .trim_start_matches("<![CDATA[")
        .trim_end_matches("/*]]>*/")
        .trim_end_matches("//]]>")
        .trim_end_matches("]]>")
        .trim();
    if let Ok(v) = serde_json::from_str::<Value>(cleaned) {
        return Ok(v);
    }
    // Escape unescaped literal control chars (`\n`, `\r`, `\t`) inside strings.
    let mut escaped = String::with_capacity(cleaned.len() + 32);
    let mut in_string = false;
    let mut prev_bs = false;
    for ch in cleaned.chars() {
        if in_string {
            if prev_bs {
                escaped.push(ch);
                prev_bs = false;
            } else if ch == '\\' {
                escaped.push(ch);
                prev_bs = true;
            } else if ch == '"' {
                escaped.push(ch);
                in_string = false;
            } else if ch == '\n' {
                escaped.push_str("\\n");
            } else if ch == '\r' {
                escaped.push_str("\\r");
            } else if ch == '\t' {
                escaped.push_str("\\t");
            } else if (ch as u32) < 0x20 {
                escaped.push(' ');
            } else {
                escaped.push(ch);
            }
        } else {
            if ch == '"' {
                in_string = true;
            }
            escaped.push(ch);
        }
    }
    serde_json::from_str::<Value>(&escaped)
}

/// Fast zero-DOM extractor for Schema.org JSON-LD editorial & scholarly articles
/// (`Article`, `NewsArticle`, `ScholarlyArticle`, `BlogPosting`, `TechArticle`).
///
/// Extracts structured `title`, `authors`, `date_published`, `date_modified`,
/// `doi`, `citation_links`, `description`, and `article_body` in a single pass
/// over `<script type="application/ld+json">` tags, returning `None` immediately
/// via rare-byte `+` pre-filtering when no `ld+json` marker is present.
pub fn extract_json_ld_article(html: &str, page_url: &str) -> Option<JsonLdArticle> {
    if !has_json_ld_markers(html.as_bytes()) {
        return None;
    }
    let mut parsed: Vec<Value> = Vec::new();
    for script in iter_script_elements(html) {
        if script.body.is_empty() || script.body.len() > MAX_SSR_SCRIPT_BYTES {
            continue;
        }
        let ty = script.script_type.unwrap_or("").trim();
        if !contains_ascii_ci(ty.as_bytes(), b"ld+json") {
            continue;
        }
        if let Ok(value) = parse_json_ld_block(script.body.trim()) {
            parsed.push(value);
        }
    }
    if parsed.is_empty() {
        return None;
    }
    let refs: Vec<&Value> = parsed.iter().collect();
    extract_json_ld_article_from_values(&refs, page_url)
}

fn extract_json_ld_article_from_values(values: &[&Value], page_url: &str) -> Option<JsonLdArticle> {
    let mut best: Option<(usize, JsonLdArticle)> = None;
    let mut base_url_cache: Option<Option<url::Url>> = None;
    for value in values {
        collect_json_ld_article_candidates(value, 0, page_url, &mut base_url_cache, &mut best);
    }
    best.map(|(_, article)| article)
}

fn normalize_schema_type(raw: &str) -> &str {
    let s = raw.trim();
    for prefix in [
        "https://schema.org/",
        "http://schema.org/",
        "https://www.schema.org/",
        "http://www.schema.org/",
        "schema:",
    ] {
        if starts_with_ascii_ci(s.as_bytes(), prefix.as_bytes()) {
            return &s[prefix.len()..];
        }
    }
    s
}

fn match_json_ld_article_type(value: &Value) -> Option<&'static str> {
    let check_one = |s: &str| -> Option<&'static str> {
        match normalize_schema_type(s).to_ascii_lowercase().as_str() {
            "scholarlyarticle" | "medicalscholarlyarticle" => Some("ScholarlyArticle"),
            "newsarticle" | "analysisnewsarticle" | "opinionnewsarticle" | "reviewnewsarticle" => {
                Some("NewsArticle")
            }
            "techarticle" => Some("TechArticle"),
            "blogposting" | "liveblogposting" => Some("BlogPosting"),
            "article" | "report" => Some("Article"),
            _ => None,
        }
    };
    match value {
        Value::String(s) => check_one(s),
        Value::Array(items) => items.iter().filter_map(Value::as_str).find_map(check_one),
        _ => None,
    }
}

fn collect_json_ld_article_candidates(
    value: &Value,
    depth: usize,
    page_url: &str,
    base_url_cache: &mut Option<Option<url::Url>>,
    best: &mut Option<(usize, JsonLdArticle)>,
) {
    if depth > 8 {
        return;
    }
    match value {
        Value::Array(items) => {
            for item in items.iter().take(128) {
                collect_json_ld_article_candidates(item, depth + 1, page_url, base_url_cache, best);
            }
        }
        Value::Object(map) => {
            if let Some(schema_type) = map.get("@type").and_then(match_json_ld_article_type) {
                let candidate =
                    parse_json_ld_article_node(map, schema_type, page_url, base_url_cache);
                let body_score = candidate
                    .article_body
                    .as_deref()
                    .map(effective_text_score)
                    .unwrap_or(0);
                let desc_score = candidate
                    .description
                    .as_deref()
                    .map(effective_text_score)
                    .unwrap_or(0);
                let score = body_score.saturating_mul(2).saturating_add(desc_score)
                    + usize::from(candidate.title.is_some()) * 10
                    + usize::from(candidate.doi.is_some()) * 20;
                if score > 0
                    && best
                        .as_ref()
                        .is_none_or(|(best_score, _)| score > *best_score)
                {
                    *best = Some((score, candidate));
                }
            }
            if let Some(graph) = map.get("@graph") {
                collect_json_ld_article_candidates(
                    graph,
                    depth + 1,
                    page_url,
                    base_url_cache,
                    best,
                );
            }
            if let Some(main_entity) = map.get("mainEntity") {
                collect_json_ld_article_candidates(
                    main_entity,
                    depth + 1,
                    page_url,
                    base_url_cache,
                    best,
                );
            }
        }
        _ => {}
    }
}

fn parse_json_ld_article_node(
    map: &serde_json::Map<String, Value>,
    schema_type: &str,
    page_url: &str,
    base_url_cache: &mut Option<Option<url::Url>>,
) -> JsonLdArticle {
    let title = ["headline", "name", "alternativeHeadline"]
        .into_iter()
        .find_map(|k| map.get(k).and_then(Value::as_str))
        .map(|s| normalize_prose(&decode_html_entities_basic(s)))
        .filter(|s| !s.is_empty());

    let mut authors = Vec::new();
    for key in ["author", "creator"] {
        if let Some(v) = map.get(key) {
            extract_json_ld_authors(v, &mut authors);
        }
    }

    let date_published = map
        .get("datePublished")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let date_modified = map
        .get("dateModified")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let mut doi: Option<String> = None;
    let mut citation_links: Vec<String> = Vec::new();
    for key in ["identifier", "sameAs", "@id", "url"] {
        if let Some(v) = map.get(key) {
            extract_json_ld_doi(v, &mut doi);
        }
    }
    if let Some(ref d) = doi {
        let doi_url = format!("https://doi.org/{d}");
        if !citation_links.contains(&doi_url) {
            citation_links.push(doi_url);
        }
    }
    for key in ["citation", "sameAs", "isBasedOn", "mainEntityOfPage"] {
        if let Some(v) = map.get(key) {
            extract_json_ld_links(v, page_url, base_url_cache, &mut citation_links);
        }
    }

    let description = ["abstract", "description"]
        .into_iter()
        .find_map(|k| map.get(k).and_then(Value::as_str))
        .map(|s| normalize_prose(&decode_html_entities_basic(s)))
        .filter(|s| !s.is_empty());

    let article_body = ["articleBody", "text"]
        .into_iter()
        .find_map(|k| map.get(k).and_then(Value::as_str))
        .map(|s| decode_html_entities_basic(s.trim()))
        .filter(|s| !s.is_empty());

    JsonLdArticle {
        schema_type: Some(schema_type.to_owned()),
        title,
        authors,
        date_published,
        date_modified,
        doi,
        citation_links,
        description,
        article_body,
    }
}

fn extract_json_ld_authors(value: &Value, out: &mut Vec<String>) {
    if out.len() >= 64 {
        return;
    }
    match value {
        Value::String(s) => {
            let cleaned = normalize_prose(&decode_html_entities_basic(s));
            if !cleaned.is_empty() && !out.contains(&cleaned) {
                out.push(cleaned);
            }
        }
        Value::Array(items) => {
            for item in items {
                extract_json_ld_authors(item, out);
                if out.len() >= 64 {
                    break;
                }
            }
        }
        Value::Object(map) => {
            if let Some(name) = map.get("name").and_then(Value::as_str) {
                let cleaned = normalize_prose(&decode_html_entities_basic(name));
                if !cleaned.is_empty() && !out.contains(&cleaned) {
                    out.push(cleaned);
                }
            } else {
                let given = map
                    .get("givenName")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let family = map
                    .get("familyName")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if !given.is_empty() || !family.is_empty() {
                    let full = format!("{given} {family}").trim().to_owned();
                    let cleaned = normalize_prose(&decode_html_entities_basic(&full));
                    if !cleaned.is_empty() && !out.contains(&cleaned) {
                        out.push(cleaned);
                    }
                }
            }
        }
        _ => {}
    }
}

fn looks_like_doi_value(raw: &str) -> bool {
    let s = raw.trim();
    starts_with_ascii_ci(s.as_bytes(), b"10.")
        || starts_with_ascii_ci(s.as_bytes(), b"doi:")
        || starts_with_ascii_ci(s.as_bytes(), b"https://doi.org/")
        || starts_with_ascii_ci(s.as_bytes(), b"http://doi.org/")
        || starts_with_ascii_ci(s.as_bytes(), b"https://dx.doi.org/")
        || starts_with_ascii_ci(s.as_bytes(), b"http://dx.doi.org/")
}

fn extract_json_ld_doi(value: &Value, doi: &mut Option<String>) {
    if doi.is_some() {
        return;
    }
    match value {
        Value::String(s) => {
            if looks_like_doi_value(s) {
                let normalized = normalize_doi(s);
                if !normalized.is_empty() {
                    *doi = Some(normalized);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                extract_json_ld_doi(item, doi);
                if doi.is_some() {
                    break;
                }
            }
        }
        Value::Object(map) => {
            let is_doi_prop = map
                .get("propertyID")
                .and_then(Value::as_str)
                .is_some_and(|p| p.eq_ignore_ascii_case("doi"));
            if let Some(val) = map.get("value").and_then(Value::as_str) {
                if is_doi_prop || looks_like_doi_value(val) {
                    let normalized = normalize_doi(val);
                    if !normalized.is_empty() {
                        *doi = Some(normalized);
                        return;
                    }
                }
            }
            for k in ["@id", "url", "sameAs"] {
                if let Some(v) = map.get(k) {
                    extract_json_ld_doi(v, doi);
                    if doi.is_some() {
                        return;
                    }
                }
            }
        }
        _ => {}
    }
}

fn extract_json_ld_links(
    value: &Value,
    page_url: &str,
    base_url_cache: &mut Option<Option<url::Url>>,
    out: &mut Vec<String>,
) {
    if out.len() >= 32 {
        return;
    }
    let mut push_link = |raw: &str| {
        if out.len() >= 32 {
            return;
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let resolved = if looks_like_doi_value(trimmed)
            && !starts_with_ascii_ci(trimmed.as_bytes(), b"http")
        {
            format!("https://doi.org/{}", normalize_doi(trimmed))
        } else if starts_with_ascii_ci(trimmed.as_bytes(), b"http://")
            || starts_with_ascii_ci(trimmed.as_bytes(), b"https://")
        {
            trimmed.to_owned()
        } else if trimmed.starts_with('/') && !page_url.is_empty() {
            resolve_head_url(trimmed, page_url, base_url_cache)
        } else {
            return;
        };
        if !out.contains(&resolved) {
            out.push(resolved);
        }
    };

    match value {
        Value::String(s) => push_link(s),
        Value::Array(items) => {
            for item in items {
                extract_json_ld_links(item, page_url, base_url_cache, out);
                if out.len() >= 32 {
                    break;
                }
            }
        }
        Value::Object(map) => {
            for k in ["url", "@id", "sameAs", "identifier"] {
                if let Some(v) = map.get(k) {
                    extract_json_ld_links(v, page_url, base_url_cache, out);
                }
            }
        }
        _ => {}
    }
}

fn build_json_ld_hydration_result(
    article: &JsonLdArticle,
    raw_json: &str,
    page_url: &str,
) -> Option<SsrHydrationResult> {
    let mut acc = ExtractedBlocks::new();
    if let Some(ref title) = article.title {
        acc.consider_title(title);
    }
    if let Some(ref desc) = article.description {
        let redundant = article
            .article_body
            .as_deref()
            .is_some_and(|b| b.contains(desc.as_str()));
        if !redundant {
            acc.push_block(desc, true);
        }
    }
    if let Some(ref body) = article.article_body {
        let mut pushed_any = false;
        for para in body.split("\n\n") {
            let trimmed = para.trim();
            if !trimmed.is_empty() {
                let before = acc.blocks.len();
                acc.push_block(trimmed, true);
                if acc.blocks.len() > before {
                    pushed_any = true;
                }
            }
        }
        if !pushed_any {
            acc.push_block(body, true);
        }
    }

    if acc.blocks.is_empty() {
        return None;
    }

    let mut combined_text = String::new();
    if let Some(title) = &acc.title {
        combined_text.push_str(title);
        combined_text.push('\n');
    }
    for block in &acc.blocks {
        combined_text.push_str(&block.text);
        combined_text.push('\n');
    }

    let text_score = effective_text_score(&combined_text);
    let threshold = useful_text_threshold(&combined_text);
    if text_score < threshold {
        return None;
    }

    let mut html = String::with_capacity(combined_text.len() + 768);
    html.push_str("<!doctype html><html><head><meta charset=\"utf-8\">");
    if let Some(title) = &acc.title {
        let _ = write!(html, "<title>{}</title>", escape_html(title));
    }
    for author in &article.authors {
        let _ = write!(
            html,
            "<meta name=\"author\" content=\"{}\">",
            escape_html(author)
        );
    }
    if let Some(ref date) = article.date_published {
        let _ = write!(
            html,
            "<meta property=\"article:published_time\" content=\"{}\">",
            escape_html(date)
        );
    }
    if let Some(ref doi) = article.doi {
        let _ = write!(
            html,
            "<meta name=\"citation_doi\" content=\"{}\">",
            escape_html(doi)
        );
    }
    if !page_url.is_empty() {
        let _ = write!(
            html,
            "<link rel=\"canonical\" href=\"{}\">",
            escape_html(page_url)
        );
    }
    let schema_attr = article.schema_type.as_deref().unwrap_or("Article");
    let _ = write!(
        html,
        "</head><body><main><article data-ssr-source=\"json_ld\" data-schema-type=\"{}\">",
        escape_html(schema_attr)
    );
    if let Some(title) = &acc.title {
        let _ = write!(html, "<h1>{}</h1>", escape_html(title));
    }
    if !article.authors.is_empty() || article.date_published.is_some() || article.doi.is_some() {
        html.push_str("<header class=\"ssr-meta\">");
        if !article.authors.is_empty() {
            let joined = article.authors.join(", ");
            let _ = write!(
                html,
                "<span class=\"author\">{}</span>",
                escape_html(&joined)
            );
        }
        if let Some(ref date) = article.date_published {
            let _ = write!(
                html,
                " <time datetime=\"{}\">{}</time>",
                escape_html(date),
                escape_html(date)
            );
        }
        if let Some(ref doi) = article.doi {
            let _ = write!(
                html,
                " <a class=\"doi\" href=\"https://doi.org/{}\">DOI: {}</a>",
                escape_html(doi),
                escape_html(doi)
            );
        }
        html.push_str("</header>");
    }
    for block in &acc.blocks {
        match block.kind {
            BlockKind::Heading(level) => {
                let _ = write!(html, "<h{level}>{}</h{level}>", escape_html(&block.text));
            }
            BlockKind::BareTitle => {
                let _ = write!(html, "<h3>{}</h3>", escape_html(&block.text));
            }
            BlockKind::Paragraph => {
                let _ = write!(html, "<p>{}</p>", escape_html(&block.text));
            }
        }
    }
    if !article.citation_links.is_empty() {
        html.push_str("<section data-ssr-citations=\"true\"><ul>");
        for link in &article.citation_links {
            let escaped = escape_html(link);
            let _ = write!(html, "<li><a href=\"{escaped}\">{escaped}</a></li>");
        }
        html.push_str("</ul></section>");
    }
    html.push_str("</article></main></body></html>");

    let bounded_json = if raw_json.len() <= MAX_SSR_CAPTURED_JSON_BYTES {
        raw_json.to_owned()
    } else {
        let mut end = MAX_SSR_CAPTURED_JSON_BYTES;
        while end > 0 && !raw_json.is_char_boundary(end) {
            end -= 1;
        }
        raw_json[..end].to_owned()
    };

    Some(SsrHydrationResult {
        kind: SsrPayloadKind::JsonLd,
        title: acc.title,
        html,
        raw_json: bounded_json,
        text_score,
        blocks: acc.blocks.len(),
    })
}

/// Returns `true` when `table` resembles a Nuxt 3 `devalue`-serialized flat
/// indexed payload array (`[["ShallowReactive", 1], {"data": 2, ...}, ...]`).
fn looks_like_nuxt3_devalue_table(table: &[Value]) -> bool {
    let Some(first) = table.first() else {
        return false;
    };
    match first {
        Value::Array(items) => {
            items.len() >= 2
                && items[0].as_str().is_some_and(|tag| {
                    matches!(
                        tag,
                        "ShallowReactive"
                            | "Reactive"
                            | "Ref"
                            | "ShallowRef"
                            | "EmptyRef"
                            | "EmptyShallowRef"
                    )
                })
                && items[1]
                    .as_u64()
                    .is_some_and(|idx| (idx as usize) < table.len())
        }
        Value::Object(map) => map.values().any(|v| {
            v.as_u64()
                .is_some_and(|idx| idx > 0 && (idx as usize) < table.len())
        }),
        _ => false,
    }
}

fn is_nuxt3_devalue_skip_tag(tag: &str) -> bool {
    matches!(
        tag,
        "Date"
            | "RegExp"
            | "BigInt"
            | "URL"
            | "URLSearchParams"
            | "Undefined"
            | "Null"
            | "NaN"
            | "Infinity"
            | "-Infinity"
            | "NuxtError"
    )
}

#[inline]
fn resolve_nuxt3_str<'a>(table: &'a [Value], v: &'a Value) -> Option<&'a str> {
    match v {
        Value::String(s) => Some(s.as_str()),
        Value::Number(n) => {
            let idx = n.as_u64()? as usize;
            table.get(idx).and_then(Value::as_str)
        }
        _ => None,
    }
}

/// Dereference and walk a Nuxt 3 `<script id="__NUXT_DATA__">` `devalue` flat
/// index array cleanly with strict cycle, depth, and step DoS bounds.
fn walk_nuxt3_devalue_array(table: &[Value], acc: &mut ExtractedBlocks) {
    let capped_len = table.len().min(MAX_NUXT_TABLE_LEN);
    let table = &table[..capped_len];
    if table.is_empty() {
        return;
    }
    let mut visited_containers = vec![false; capped_len];
    let mut steps = 0usize;
    walk_nuxt3_index(
        table,
        0,
        None,
        false,
        0,
        &mut visited_containers,
        &mut steps,
        acc,
    );

    // Fallback bounded linear scan if a non-standard flat array had no root
    // object/reactive wrapper at index 0.
    if acc.blocks.is_empty() {
        for entry in table.iter().take(4096) {
            if acc.blocks.len() >= MAX_SSR_TEXT_BLOCKS {
                break;
            }
            if let Value::String(s) = entry {
                acc.push_block(s, false);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_nuxt3_index(
    table: &[Value],
    idx: usize,
    key: Option<&str>,
    preferred_key: bool,
    depth: usize,
    visited_containers: &mut [bool],
    steps: &mut usize,
    acc: &mut ExtractedBlocks,
) {
    if idx >= table.len()
        || depth > MAX_SSR_JSON_DEPTH
        || *steps >= MAX_NUXT_STEPS
        || acc.blocks.len() >= MAX_SSR_TEXT_BLOCKS
    {
        return;
    }
    *steps += 1;
    let node = &table[idx];
    if matches!(node, Value::Array(_) | Value::Object(_)) {
        if visited_containers[idx] {
            return;
        }
        visited_containers[idx] = true;
    }
    walk_nuxt3_value(
        table,
        node,
        key,
        preferred_key,
        depth,
        visited_containers,
        steps,
        acc,
    );
}

fn collect_nuxt3_inline_text(
    table: &[Value],
    value: &Value,
    depth: usize,
    steps: &mut usize,
    out: &mut String,
) -> bool {
    if depth > 8 || *steps >= MAX_NUXT_STEPS || out.len() > 8192 {
        return false;
    }
    *steps += 1;
    match value {
        Value::String(s) => {
            out.push_str(s);
            true
        }
        Value::Number(n) => {
            if let Some(idx) = n.as_u64().map(|u| u as usize) {
                if let Some(target) = table.get(idx) {
                    return collect_nuxt3_inline_text(table, target, depth + 1, steps, out);
                }
            }
            true
        }
        Value::Array(items) => {
            // Unwrap devalue reactive wrapper or compact minimark inline element.
            if let Some(first_str) = items.first().and_then(|v| resolve_nuxt3_str(table, v)) {
                if matches!(
                    first_str,
                    "ShallowReactive" | "Reactive" | "Ref" | "ShallowRef"
                ) && items.len() >= 2
                {
                    return collect_nuxt3_inline_text(table, &items[1], depth + 1, steps, out);
                }
                if is_rsc_skip_tag(first_str) {
                    return true;
                }
                if is_rsc_inline_tag(first_str) && items.len() >= 3 {
                    for child in &items[2..] {
                        if !collect_nuxt3_inline_text(table, child, depth + 1, steps, out) {
                            return false;
                        }
                    }
                    return true;
                }
            }
            for item in items {
                if !collect_nuxt3_inline_text(table, item, depth + 1, steps, out) {
                    return false;
                }
            }
            true
        }
        Value::Object(map) => {
            // Nuxt Content MDC text node: `{"type": "text", "value": ...}`
            if let Some(ty) = map.get("type").and_then(|v| resolve_nuxt3_str(table, v)) {
                if ty.eq_ignore_ascii_case("text") {
                    if let Some(val) = map.get("value").and_then(|v| resolve_nuxt3_str(table, v)) {
                        out.push_str(val);
                    }
                    return true;
                }
                if ty.eq_ignore_ascii_case("element") {
                    let tag = map
                        .get("tag")
                        .and_then(|v| resolve_nuxt3_str(table, v))
                        .unwrap_or("");
                    if is_rsc_skip_tag(tag) {
                        return true;
                    }
                    if !is_rsc_inline_tag(tag) {
                        return false;
                    }
                    if let Some(children) = map.get("children") {
                        return collect_nuxt3_inline_text(table, children, depth + 1, steps, out);
                    }
                    return true;
                }
            }
            false
        }
        Value::Null | Value::Bool(_) => true,
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_nuxt3_value(
    table: &[Value],
    value: &Value,
    key: Option<&str>,
    preferred_key: bool,
    depth: usize,
    visited_containers: &mut [bool],
    steps: &mut usize,
    acc: &mut ExtractedBlocks,
) {
    if depth > MAX_SSR_JSON_DEPTH
        || *steps >= MAX_NUXT_STEPS
        || acc.blocks.len() >= MAX_SSR_TEXT_BLOCKS
    {
        return;
    }
    match value {
        Value::Number(n) => {
            // In Nuxt 3 `devalue` arrays, non-negative integers inside objects
            // and arrays reference another slot in `table`.
            if let Some(idx) = n.as_u64().map(|u| u as usize) {
                if idx < table.len() {
                    walk_nuxt3_index(
                        table,
                        idx,
                        key,
                        preferred_key,
                        depth + 1,
                        visited_containers,
                        steps,
                        acc,
                    );
                }
            }
        }
        Value::String(s) => {
            if let Some(k) = key {
                if is_noise_key(k) {
                    return;
                }
                if is_title_key(k) {
                    acc.consider_title(s);
                    return;
                }
                acc.push_block(s, preferred_key || is_content_key(k));
            } else {
                acc.push_block(s, preferred_key);
            }
        }
        Value::Array(items) => {
            if let Some(tag) = items.first().and_then(|v| resolve_nuxt3_str(table, v)) {
                // Tagged `devalue` wrappers
                if matches!(
                    tag,
                    "ShallowReactive"
                        | "Reactive"
                        | "Ref"
                        | "ShallowRef"
                        | "EmptyRef"
                        | "EmptyShallowRef"
                ) {
                    if let Some(inner) = items.get(1) {
                        walk_nuxt3_value(
                            table,
                            inner,
                            key,
                            preferred_key,
                            depth + 1,
                            visited_containers,
                            steps,
                            acc,
                        );
                    }
                    return;
                }
                if is_nuxt3_devalue_skip_tag(tag) {
                    return;
                }
                if tag == "Set" {
                    for item in items.iter().skip(1) {
                        walk_nuxt3_value(
                            table,
                            item,
                            key,
                            preferred_key,
                            depth + 1,
                            visited_containers,
                            steps,
                            acc,
                        );
                    }
                    return;
                }
                if tag == "Map" {
                    let mut i = 1usize;
                    while i + 1 < items.len() {
                        let k_str = resolve_nuxt3_str(table, &items[i]);
                        if k_str.is_none_or(|k| !is_noise_key(k)) {
                            let pref = k_str.is_some_and(is_content_key);
                            walk_nuxt3_value(
                                table,
                                &items[i + 1],
                                k_str,
                                pref,
                                depth + 1,
                                visited_containers,
                                steps,
                                acc,
                            );
                        }
                        i += 2;
                    }
                    return;
                }
                // Compact Nuxt Content minimark AST: `["h2", {...props}, ...children]`
                if items.len() >= 3
                    && (is_rsc_skip_tag(tag)
                        || heading_level_for_tag(tag).is_some()
                        || tag.eq_ignore_ascii_case("p")
                        || tag.eq_ignore_ascii_case("li"))
                {
                    if is_rsc_skip_tag(tag) {
                        return;
                    }
                    if let Some(level) = heading_level_for_tag(tag) {
                        let mut text = String::new();
                        let mut all_inline = true;
                        for child in &items[2..] {
                            if !collect_nuxt3_inline_text(table, child, 0, steps, &mut text) {
                                all_inline = false;
                                break;
                            }
                        }
                        if all_inline && !text.is_empty() {
                            if level == 1 && acc.title.is_none() {
                                acc.consider_title(&text);
                            } else {
                                acc.push_heading(&text, level.max(2));
                            }
                            return;
                        }
                    }
                    if tag.eq_ignore_ascii_case("p") || tag.eq_ignore_ascii_case("li") {
                        let mut text = String::new();
                        let mut all_inline = true;
                        for child in &items[2..] {
                            if !collect_nuxt3_inline_text(table, child, 0, steps, &mut text) {
                                all_inline = false;
                                break;
                            }
                        }
                        if all_inline && !text.is_empty() {
                            acc.push_block(&text, true);
                            return;
                        }
                    }
                }
            }
            for item in items {
                walk_nuxt3_value(
                    table,
                    item,
                    key,
                    preferred_key,
                    depth + 1,
                    visited_containers,
                    steps,
                    acc,
                );
                if acc.blocks.len() >= MAX_SSR_TEXT_BLOCKS || *steps >= MAX_NUXT_STEPS {
                    break;
                }
            }
        }
        Value::Object(map) => {
            // Nuxt Content MDC element / text AST handling
            if let Some(tag) = map.get("tag").and_then(|v| resolve_nuxt3_str(table, v)) {
                if is_rsc_skip_tag(tag) {
                    return;
                }
                if let Some(level) = heading_level_for_tag(tag) {
                    if let Some(children) = map.get("children") {
                        let mut text = String::new();
                        if collect_nuxt3_inline_text(table, children, 0, steps, &mut text)
                            && !text.is_empty()
                        {
                            if level == 1 && acc.title.is_none() {
                                acc.consider_title(&text);
                            } else {
                                acc.push_heading(&text, level.max(2));
                            }
                            return;
                        }
                    }
                }
                if tag.eq_ignore_ascii_case("p")
                    || tag.eq_ignore_ascii_case("li")
                    || tag.eq_ignore_ascii_case("blockquote")
                {
                    if let Some(children) = map.get("children") {
                        let mut text = String::new();
                        if collect_nuxt3_inline_text(table, children, 0, steps, &mut text)
                            && !text.is_empty()
                        {
                            acc.push_block(&text, true);
                            return;
                        }
                    }
                }
            }
            if map
                .get("type")
                .and_then(|v| resolve_nuxt3_str(table, v))
                .is_some_and(|t| t.eq_ignore_ascii_case("text"))
            {
                if let Some(val) = map.get("value").and_then(|v| resolve_nuxt3_str(table, v)) {
                    acc.push_block(val, true);
                }
                return;
            }

            // 1. Resolve title keys first so `<h1>` is populated reliably.
            for (k, v) in map {
                if is_title_key(k) {
                    if let Some(s) = resolve_nuxt3_str(table, v) {
                        acc.consider_title(s);
                    }
                }
            }
            // 2. Walk `data` ahead of `state` / config metadata.
            if let Some(data_val) = map.get("data") {
                walk_nuxt3_value(
                    table,
                    data_val,
                    Some("data"),
                    false,
                    depth + 1,
                    visited_containers,
                    steps,
                    acc,
                );
            }
            // 3. Walk remaining non-noise keys.
            for (k, v) in map {
                if k == "data" || is_noise_key(k) {
                    continue;
                }
                let pref = is_content_key(k) || k.eq_ignore_ascii_case("children");
                walk_nuxt3_value(
                    table,
                    v,
                    Some(k),
                    pref,
                    depth + 1,
                    visited_containers,
                    steps,
                    acc,
                );
                if acc.blocks.len() >= MAX_SSR_TEXT_BLOCKS || *steps >= MAX_NUXT_STEPS {
                    break;
                }
            }
        }
        Value::Null | Value::Bool(_) => {}
    }
}

/// Extract prose from Astro `<astro-island ... props="{&quot;...&quot;:[0,&quot;...&quot;]}">`
/// hydration elements in a single zero-DOM scan.
fn extract_astro_island_hydration(html: &str, page_url: &str) -> Option<SsrHydrationResult> {
    let bytes = html.as_bytes();
    let mut acc = ExtractedBlocks::new();
    let mut captured: Vec<Value> = Vec::new();
    let mut pos = 0usize;
    let mut islands = 0usize;

    while pos < bytes.len() && islands < 32 && acc.blocks.len() < MAX_SSR_TEXT_BLOCKS {
        let Some(rel) = find_ascii_ci(&bytes[pos..], b"<astro-island") else {
            break;
        };
        pos += rel + b"<astro-island".len();
        let Some(tag_end_rel) = find_tag_close(&bytes[pos..]) else {
            break;
        };
        let attrs = &html[pos..pos + tag_end_rel];
        pos += tag_end_rel + 1;
        islands += 1;

        let mut props_raw: Option<&str> = None;
        for_each_html_attr(attrs, |k, v| {
            if k.eq_ignore_ascii_case("props") {
                props_raw = v;
            }
        });
        let Some(raw) = props_raw else {
            continue;
        };
        if raw.is_empty() || raw.len() > MAX_SSR_SCRIPT_BYTES {
            continue;
        }
        let decoded = decode_html_entities_basic(raw);
        if let Ok(value) = serde_json::from_str::<Value>(&decoded) {
            walk_astro_value(&value, None, 0, &mut acc);
            if captured.len() < 16 {
                captured.push(value);
            }
        }
    }

    if acc.blocks.is_empty() {
        return None;
    }
    let raw_json = if captured.len() == 1 {
        serde_json::to_string(&captured[0]).unwrap_or_default()
    } else {
        serde_json::to_string(&captured).unwrap_or_default()
    };
    finalize_hydration_result(SsrPayloadKind::InitialState, acc, &raw_json, page_url)
}

/// Walk Astro's encoded island props JSON (`[0, primitive/object]`, `[1, array]`).
fn walk_astro_value(value: &Value, key: Option<&str>, depth: usize, acc: &mut ExtractedBlocks) {
    if depth > MAX_SSR_JSON_DEPTH || acc.blocks.len() >= MAX_SSR_TEXT_BLOCKS {
        return;
    }
    match value {
        Value::Array(items) => {
            if items.len() == 2 && items[0].as_u64().is_some_and(|tag| tag <= 1) {
                walk_astro_value(&items[1], key, depth + 1, acc);
                return;
            }
            for item in items {
                walk_astro_value(item, key, depth + 1, acc);
                if acc.blocks.len() >= MAX_SSR_TEXT_BLOCKS {
                    break;
                }
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                if is_title_key(k) {
                    let s_opt = match v {
                        Value::String(s) => Some(s.as_str()),
                        Value::Array(pair) if pair.len() == 2 && pair[0].as_u64() == Some(0) => {
                            pair[1].as_str()
                        }
                        _ => None,
                    };
                    if let Some(s) = s_opt {
                        acc.consider_title(s);
                    }
                }
            }
            for (k, v) in map {
                if is_noise_key(k) {
                    continue;
                }
                walk_astro_value(v, Some(k), depth + 1, acc);
                if acc.blocks.len() >= MAX_SSR_TEXT_BLOCKS {
                    break;
                }
            }
        }
        Value::String(s) => {
            if let Some(k) = key {
                if is_noise_key(k) {
                    return;
                }
                if is_title_key(k) {
                    acc.consider_title(s);
                    return;
                }
                acc.push_block(s, is_content_key(k));
            } else {
                acc.push_block(s, false);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn finalize_hydration_result(
    kind: SsrPayloadKind,
    acc: ExtractedBlocks,
    raw_json: &str,
    page_url: &str,
) -> Option<SsrHydrationResult> {
    let mut combined_text = String::new();
    if let Some(title) = &acc.title {
        combined_text.push_str(title);
        combined_text.push('\n');
    }
    let mut read_text = false;
    for block in &acc.blocks {
        if block.kind != BlockKind::BareTitle {
            read_text = true;
            combined_text.push_str(&block.text);
            combined_text.push('\n');
        }
    }
    if !read_text {
        return None;
    }

    let text_score = effective_text_score(&combined_text);
    let threshold = useful_text_threshold(&combined_text);
    if text_score < threshold {
        return None;
    }

    let mut html = String::with_capacity(combined_text.len() + 512);
    html.push_str("<!doctype html><html><head><meta charset=\"utf-8\">");
    if let Some(title) = &acc.title {
        let _ = write!(html, "<title>{}</title>", escape_html(title));
    }
    if !page_url.is_empty() {
        let _ = write!(
            html,
            "<link rel=\"canonical\" href=\"{}\">",
            escape_html(page_url)
        );
    }
    let _ = write!(
        html,
        "</head><body><main><article data-ssr-source=\"{}\">",
        kind.as_str()
    );
    if let Some(title) = &acc.title {
        let _ = write!(html, "<h1>{}</h1>", escape_html(title));
    }
    for block in &acc.blocks {
        match block.kind {
            BlockKind::Heading(level) => {
                let _ = write!(html, "<h{level}>{}</h{level}>", escape_html(&block.text));
            }
            BlockKind::BareTitle => {
                let _ = write!(html, "<h3>{}</h3>", escape_html(&block.text));
            }
            BlockKind::Paragraph => {
                let _ = write!(html, "<p>{}</p>", escape_html(&block.text));
            }
        }
    }
    html.push_str("</article></main></body></html>");

    let bounded_json = if raw_json.len() <= MAX_SSR_CAPTURED_JSON_BYTES {
        raw_json.to_owned()
    } else {
        let mut end = MAX_SSR_CAPTURED_JSON_BYTES;
        while end > 0 && !raw_json.is_char_boundary(end) {
            end -= 1;
        }
        raw_json[..end].to_owned()
    };

    Some(SsrHydrationResult {
        kind,
        title: acc.title,
        html,
        raw_json: bounded_json,
        text_score,
        blocks: acc.blocks.len(),
    })
}

/// Fast zero-allocation head-window pre-filter checking whether an HTML byte
/// buffer contains academic citation or Dublin Core `<meta>` markers
/// (`citation_` or `dc.`).
#[inline]
pub fn has_academic_citation_markers(bytes: &[u8]) -> bool {
    let head = head_window_bytes(bytes);
    let mut pos = 0usize;
    while pos < head.len() {
        let Some(rel) = head[pos..].iter().position(|&b| b == b'_' || b == b'.') else {
            return false;
        };
        let i = pos + rel;
        if head[i] == b'_' {
            if i >= 8 && head[i - 8..=i].eq_ignore_ascii_case(b"citation_") {
                return true;
            }
        } else if i >= 2 && head[i - 2..=i].eq_ignore_ascii_case(b"dc.") {
            let prev_ok = i == 2
                || matches!(
                    head[i - 3],
                    b'"' | b'\'' | b'=' | b' ' | b'\t' | b'\n' | b'\r'
                );
            if prev_ok {
                return true;
            }
        }
        pos = i + 1;
    }
    false
}

/// Slice the bounded `<head>` window (up to `MAX_PRIMARY_META_HEAD_BYTES`,
/// stopping at `</head` when present).
#[inline]
fn head_window_bytes(bytes: &[u8]) -> &[u8] {
    let capped = &bytes[..bytes.len().min(MAX_PRIMARY_META_HEAD_BYTES)];
    if let Some(end) = find_ascii_ci(capped, b"</head") {
        &capped[..end]
    } else {
        capped
    }
}

/// Extract structured academic / researcher primary-source metadata from HTML
/// `<head>` `<meta>` citation & Dublin Core tags (`citation_title`,
/// `citation_author`, `citation_doi`, `citation_arxiv_id`,
/// `citation_publication_date`, `citation_pdf_url`, `citation_journal_title`,
/// `DC.title`, `DC.identifier`) and `<link>` canonical / alternate
/// (`text/markdown`, `application/rss+xml`, `application/atom+xml`) elements in
/// a single zero-DOM head-window pass.
pub fn extract_primary_source_meta(html: &str, page_url: &str) -> PrimarySourceMeta {
    let mut meta = PrimarySourceMeta::default();
    let bytes = html.as_bytes();
    let mut cap = bytes.len().min(MAX_PRIMARY_META_HEAD_BYTES);
    while cap > 0 && !html.is_char_boundary(cap) {
        cap -= 1;
    }
    let window = if let Some(head_end) = find_ascii_ci(&bytes[..cap], b"</head") {
        &html[..head_end]
    } else {
        &html[..cap]
    };
    let wbytes = window.as_bytes();

    let mut base_url_cache: Option<Option<url::Url>> = None;
    let mut has_exact_pub_date = false;
    let mut has_exact_journal = false;
    let mut pos = 0usize;

    while pos < wbytes.len() {
        let Some(rel) = wbytes[pos..].iter().position(|&b| b == b'<') else {
            break;
        };
        pos += rel;
        let rest = &wbytes[pos..];

        // Skip HTML comments.
        if rest.starts_with(b"<!--") {
            if let Some(end_rel) = find_subslice(&rest[4..], b"-->") {
                pos += 4 + end_rel + 3;
                continue;
            }
            break;
        }

        // Skip inline <script> / <style> blocks inside <head>.
        if starts_with_ascii_ci(rest, b"<script")
            && rest
                .get(7)
                .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
        {
            if let Some(close_rel) = find_ascii_ci(&rest[7..], b"</script") {
                pos += 7 + close_rel + 8;
                continue;
            }
            break;
        }
        if starts_with_ascii_ci(rest, b"<style")
            && rest
                .get(6)
                .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
        {
            if let Some(close_rel) = find_ascii_ci(&rest[6..], b"</style") {
                pos += 6 + close_rel + 7;
                continue;
            }
            break;
        }

        // Parse `<meta ...>` tags.
        if starts_with_ascii_ci(rest, b"<meta")
            && rest.get(5).is_some_and(|b| b.is_ascii_whitespace())
        {
            let Some(tag_end_rel) = find_tag_close(&rest[5..]) else {
                break;
            };
            let attrs = &window[pos + 5..pos + 5 + tag_end_rel];
            pos += 5 + tag_end_rel + 1;

            let (name_opt, content_opt) = parse_meta_attrs(attrs);
            let (Some(name_raw), Some(content_raw)) = (name_opt, content_opt) else {
                continue;
            };
            let name = name_raw.trim();
            let content = decode_html_entities_basic(content_raw.trim());
            let content = content.trim();
            if content.is_empty() {
                continue;
            }

            if name.eq_ignore_ascii_case("citation_title") {
                if meta.title.is_none() {
                    meta.title = Some(content.to_owned());
                }
            } else if name.eq_ignore_ascii_case("citation_author") {
                if meta.authors.len() < 64 && !meta.authors.iter().any(|a| a == content) {
                    meta.authors.push(content.to_owned());
                }
            } else if name.eq_ignore_ascii_case("citation_doi") {
                if meta.doi.is_none() {
                    meta.doi = Some(normalize_doi(content));
                }
            } else if name.eq_ignore_ascii_case("citation_arxiv_id") {
                if meta.arxiv_id.is_none() {
                    meta.arxiv_id = Some(normalize_arxiv_id(content));
                }
            } else if name.eq_ignore_ascii_case("citation_publication_date") {
                meta.publication_date = Some(content.to_owned());
                has_exact_pub_date = true;
            } else if (name.eq_ignore_ascii_case("citation_date")
                || name.eq_ignore_ascii_case("citation_online_date"))
                && !has_exact_pub_date
                && meta.publication_date.is_none()
            {
                meta.publication_date = Some(content.to_owned());
            } else if name.eq_ignore_ascii_case("citation_pdf_url") {
                if meta.pdf_url.is_none() {
                    meta.pdf_url = Some(resolve_head_url(content, page_url, &mut base_url_cache));
                }
            } else if name.eq_ignore_ascii_case("citation_journal_title") {
                meta.journal_title = Some(content.to_owned());
                has_exact_journal = true;
            } else if name.eq_ignore_ascii_case("citation_conference_title")
                && !has_exact_journal
                && meta.journal_title.is_none()
            {
                meta.journal_title = Some(content.to_owned());
            } else if name.eq_ignore_ascii_case("dc.title") {
                if meta.dc_title.is_none() {
                    meta.dc_title = Some(content.to_owned());
                }
            } else if name.eq_ignore_ascii_case("dc.identifier") {
                if meta.dc_identifiers.len() < 16
                    && !meta.dc_identifiers.iter().any(|id| id == content)
                {
                    meta.dc_identifiers.push(content.to_owned());
                }
                if meta.doi.is_none()
                    && (starts_with_ascii_ci(content.as_bytes(), b"doi:")
                        || starts_with_ascii_ci(content.as_bytes(), b"10.")
                        || starts_with_ascii_ci(content.as_bytes(), b"https://doi.org/")
                        || starts_with_ascii_ci(content.as_bytes(), b"http://dx.doi.org/"))
                {
                    meta.doi = Some(normalize_doi(content));
                } else if meta.arxiv_id.is_none()
                    && starts_with_ascii_ci(content.as_bytes(), b"arxiv:")
                {
                    meta.arxiv_id = Some(normalize_arxiv_id(content));
                }
            }
            continue;
        }

        // Parse `<link ...>` tags (canonical + alternate markdown/RSS/Atom).
        if starts_with_ascii_ci(rest, b"<link")
            && rest.get(5).is_some_and(|b| b.is_ascii_whitespace())
        {
            let Some(tag_end_rel) = find_tag_close(&rest[5..]) else {
                break;
            };
            let attrs = &window[pos + 5..pos + 5 + tag_end_rel];
            pos += 5 + tag_end_rel + 1;

            let (rel_opt, type_opt, href_opt, title_opt) = parse_link_attrs(attrs);
            let (Some(rel_raw), Some(href_raw)) = (rel_opt, href_opt) else {
                continue;
            };
            let href_decoded = decode_html_entities_basic(href_raw.trim());
            let href_trimmed = href_decoded.trim();
            if href_trimmed.is_empty() {
                continue;
            }

            let mut is_canonical = false;
            let mut is_alternate = false;
            for token in rel_raw.split_ascii_whitespace() {
                if token.eq_ignore_ascii_case("canonical") {
                    is_canonical = true;
                } else if token.eq_ignore_ascii_case("alternate") {
                    is_alternate = true;
                }
            }

            if is_canonical && meta.canonical_url.is_none() {
                meta.canonical_url = Some(resolve_head_url(
                    href_trimmed,
                    page_url,
                    &mut base_url_cache,
                ));
            }
            if is_alternate {
                let media_type = type_opt
                    .unwrap_or("")
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim();
                let is_md = media_type.eq_ignore_ascii_case("text/markdown")
                    || media_type.eq_ignore_ascii_case("text/x-markdown");
                let is_feed = media_type.eq_ignore_ascii_case("application/rss+xml")
                    || media_type.eq_ignore_ascii_case("application/atom+xml");
                if is_md || is_feed {
                    let resolved = resolve_head_url(href_trimmed, page_url, &mut base_url_cache);
                    if is_md && meta.markdown_url.is_none() {
                        meta.markdown_url = Some(resolved.clone());
                    }
                    if meta.alternate_links.len() < 16
                        && !meta.alternate_links.iter().any(|l| l.href == resolved)
                    {
                        let title = title_opt
                            .map(|t| decode_html_entities_basic(t.trim()))
                            .filter(|t| !t.is_empty());
                        meta.alternate_links.push(AlternateLink {
                            href: resolved,
                            media_type: media_type.to_ascii_lowercase(),
                            title,
                        });
                    }
                }
            }
            continue;
        }

        pos += 1;
    }

    meta
}

fn parse_meta_attrs(attrs: &str) -> (Option<&str>, Option<&str>) {
    let mut name = None;
    let mut content = None;
    for_each_html_attr(attrs, |k, v| {
        if k.eq_ignore_ascii_case("name") || (name.is_none() && k.eq_ignore_ascii_case("property"))
        {
            name = v;
        } else if k.eq_ignore_ascii_case("content") {
            content = v;
        }
    });
    (name, content)
}

fn parse_link_attrs(attrs: &str) -> (Option<&str>, Option<&str>, Option<&str>, Option<&str>) {
    let mut rel = None;
    let mut media_type = None;
    let mut href = None;
    let mut title = None;
    for_each_html_attr(attrs, |k, v| {
        if k.eq_ignore_ascii_case("rel") {
            rel = v;
        } else if k.eq_ignore_ascii_case("type") {
            media_type = v;
        } else if k.eq_ignore_ascii_case("href") {
            href = v;
        } else if k.eq_ignore_ascii_case("title") {
            title = v;
        }
    });
    (rel, media_type, href, title)
}

fn for_each_html_attr<'a>(attrs: &'a str, mut f: impl FnMut(&'a str, Option<&'a str>)) {
    let bytes = attrs.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
            && bytes[i] != b'>'
        {
            i += 1;
        }
        let name = &attrs[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let value = if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let val_start = i;
                while i < bytes.len() && bytes[i] != q {
                    i += 1;
                }
                let val = &attrs[val_start..i];
                if i < bytes.len() {
                    i += 1;
                }
                Some(val)
            } else {
                let val_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                Some(&attrs[val_start..i])
            }
        } else {
            None
        };
        f(name, value);
    }
}

fn normalize_doi(raw: &str) -> String {
    let s = raw.trim();
    for prefix in [
        "https://doi.org/",
        "http://doi.org/",
        "https://dx.doi.org/",
        "http://dx.doi.org/",
        "doi:",
        "DOI:",
    ] {
        if starts_with_ascii_ci(s.as_bytes(), prefix.as_bytes()) {
            return s[prefix.len()..].trim().to_owned();
        }
    }
    s.to_owned()
}

fn normalize_arxiv_id(raw: &str) -> String {
    let s = raw.trim();
    if starts_with_ascii_ci(s.as_bytes(), b"arxiv:") {
        s[6..].trim().to_owned()
    } else {
        s.to_owned()
    }
}

fn resolve_head_url(
    raw: &str,
    page_url: &str,
    base_url_cache: &mut Option<Option<url::Url>>,
) -> String {
    if starts_with_ascii_ci(raw.as_bytes(), b"http://")
        || starts_with_ascii_ci(raw.as_bytes(), b"https://")
    {
        return raw.to_owned();
    }
    if page_url.is_empty() {
        return raw.to_owned();
    }
    let base = base_url_cache.get_or_insert_with(|| url::Url::parse(page_url).ok());
    if let Some(parsed_base) = base {
        if let Ok(joined) = parsed_base.join(raw) {
            return joined.into();
        }
    }
    raw.to_owned()
}

fn decode_html_entities_basic(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(semi_rel) = bytes[i + 1..bytes.len().min(i + 12)]
                .iter()
                .position(|&b| b == b';')
            {
                let entity = &input[i + 1..i + 1 + semi_rel];
                let decoded = match entity {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" | "#39" | "#x27" | "#X27" => Some('\''),
                    "nbsp" => Some(' '),
                    _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                        u32::from_str_radix(&entity[2..], 16)
                            .ok()
                            .and_then(char::from_u32)
                    }
                    _ if entity.starts_with('#') => {
                        entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                    }
                    _ => None,
                };
                if let Some(ch) = decoded {
                    out.push(ch);
                    i += semi_rel + 2;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn walk_value(value: &Value, key: Option<&str>, depth: usize, acc: &mut ExtractedBlocks) {
    if depth > MAX_SSR_JSON_DEPTH || acc.blocks.len() >= MAX_SSR_TEXT_BLOCKS {
        return;
    }
    match value {
        Value::String(s) => {
            if let Some(k) = key {
                if is_noise_key(k) {
                    return;
                }
                if is_title_key(k) {
                    acc.consider_title(s);
                    return;
                }
                acc.push_block(s, is_content_key(k));
            } else {
                acc.push_block(s, false);
            }
        }
        Value::Array(items) => {
            for item in items {
                acc.walk_entry(item, |acc| walk_value(item, key, depth + 1, acc));
                if acc.blocks.len() >= MAX_SSR_TEXT_BLOCKS {
                    break;
                }
            }
        }
        Value::Object(map) => {
            // Prioritize title/headline keys first so `<h1>` is populated reliably.
            for (k, v) in map {
                if is_title_key(k) {
                    if let Value::String(s) = v {
                        acc.consider_title(s);
                    }
                }
            }
            for (k, v) in map {
                if is_noise_key(k) {
                    continue;
                }
                walk_value(v, Some(k), depth + 1, acc);
                if acc.blocks.len() >= MAX_SSR_TEXT_BLOCKS {
                    break;
                }
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn is_title_key(key: &str) -> bool {
    key.eq_ignore_ascii_case("title")
        || key.eq_ignore_ascii_case("headline")
        || key.eq_ignore_ascii_case("pagetitle")
        || key.eq_ignore_ascii_case("page_title")
        || key.eq_ignore_ascii_case("seotitle")
        || key.eq_ignore_ascii_case("seo_title")
        || key.eq_ignore_ascii_case("name")
}

fn is_content_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "articlebody"
            | "article_body"
            | "body"
            | "content"
            | "text"
            | "description"
            | "summary"
            | "excerpt"
            | "markdown"
            | "html"
            | "lead"
            | "abstract"
            | "paragraph"
            | "paragraphs"
            | "reviewbody"
            | "answer"
            | "question"
            | "acceptedanswer"
            | "subtitle"
            | "dek"
            | "bio"
            | "details"
            | "caption"
    )
}

fn is_noise_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "id" | "uid"
            | "uuid"
            | "guid"
            | "slug"
            | "path"
            | "url"
            | "href"
            | "src"
            | "uri"
            | "link"
            | "canonical"
            | "canonicalurl"
            | "image"
            | "images"
            | "img"
            | "icon"
            | "logo"
            | "avatar"
            | "thumbnail"
            | "poster"
            | "css"
            | "style"
            | "styles"
            | "class"
            | "classname"
            | "classnames"
            | "tw"
            | "sx"
            | "svg"
            | "token"
            | "csrf"
            | "xsrf"
            | "nonce"
            | "hash"
            | "digest"
            | "signature"
            | "buildid"
            | "assetprefix"
            | "scriptloader"
            | "webpack"
            | "chunks"
            | "buildmanifest"
            | "fontmanifest"
            | "_errors"
            | "serverrendered"
            | "prerenderedat"
            | "_path"
            | "_dir"
            | "_id"
            | "_file"
            | "_extension"
            | "_source"
            | "_type"
            | "locale"
            | "locales"
            | "lang"
            | "language"
            | "timezone"
            | "currency"
            | "status"
            | "code"
            | "type"
            | "__typename"
            | "@context"
            | "@type"
            | "@id"
            | "datepublished"
            | "datemodified"
            | "createdat"
            | "updatedat"
            | "timestamp"
            | "version"
            | "schema"
            | "cookies"
            | "headers"
            | "fonts"
            | "color"
            | "theme"
            | "width"
            | "height"
            | "encodingformat"
            | "contenturl"
            | "embedurl"
    )
}

/// Strip simple inline HTML tags and collapse whitespace.
fn normalize_prose(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(4096));
    let mut in_tag = false;
    let mut prev_ws = true;
    for ch in raw.chars() {
        if ch == '<' {
            in_tag = true;
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
            continue;
        }
        if ch == '>' {
            in_tag = false;
            continue;
        }
        if in_tag || (ch.is_control() && !ch.is_whitespace()) {
            continue;
        }
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Fast zero-allocation detector for minified CSS rules, Tailwind/utility class
/// dumps, and webpack/Next.js bundler chunk noise embedded in RSC/SSR payloads.
fn looks_like_code_or_css_noise(trimmed: &str) -> bool {
    let bytes = trimmed.as_bytes();
    if contains_ascii_ci(bytes, b"webpackchunk")
        || contains_ascii_ci(bytes, b"__webpack_require__")
        || contains_ascii_ci(bytes, b"/_next/static/")
        || contains_ascii_ci(bytes, b"static/chunks/")
        || contains_ascii_ci(bytes, b"node_modules/")
        || contains_ascii_ci(bytes, b"sourcemappingurl")
        || contains_ascii_ci(bytes, b"(app-pages-browser)")
        || contains_ascii_ci(bytes, b"self.__next_f.push([")
        || contains_ascii_ci(bytes, b"module.exports")
        || contains_ascii_ci(bytes, b"@media")
        || contains_ascii_ci(bytes, b"@keyframes")
        || contains_ascii_ci(bytes, b"@font-face")
        || contains_ascii_ci(bytes, b"@layer")
        || contains_ascii_ci(bytes, b":root{")
        || contains_ascii_ci(bytes, b"var(--")
        || contains_ascii_ci(bytes, b"!important")
    {
        return true;
    }
    // Minified CSS rule blocks: `{` + `}` + `:` + `;` in a single string.
    let mut open_brace = 0usize;
    let mut close_brace = 0usize;
    let mut colons = 0usize;
    let mut semicolons = 0usize;
    for &b in bytes {
        match b {
            b'{' => open_brace += 1,
            b'}' => close_brace += 1,
            b':' => colons += 1,
            b';' => semicolons += 1,
            _ => {}
        }
    }
    (open_brace >= 1 && close_brace >= 1 && colons >= 2 && semicolons >= 1)
        || (open_brace >= 2 && close_brace >= 2 && colons >= 2)
}

/// Heuristic filter rejecting URLs, paths, hashes, CSS/JS snippets, and
/// non-linguistic tokens while accepting natural Latin and CJK prose.
fn looks_like_human_text(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    if starts_with_ascii_ci(trimmed.as_bytes(), b"http://")
        || starts_with_ascii_ci(trimmed.as_bytes(), b"https://")
        || trimmed.starts_with("//")
        || trimmed.starts_with('/')
        || trimmed.starts_with("data:")
        || trimmed.starts_with('{')
        || trimmed.starts_with('[')
        || trimmed.starts_with("function(")
        || trimmed.starts_with("function ")
        || looks_like_code_or_css_noise(trimmed)
    {
        return false;
    }
    let mut alpha_or_cjk = 0usize;
    let mut spaces = 0usize;
    let mut cjk = 0usize;
    let mut total = 0usize;
    for ch in trimmed.chars() {
        total += 1;
        if ch.is_whitespace() {
            spaces += 1;
        } else if crate::content::is_cjk_char(ch) {
            cjk += 1;
            alpha_or_cjk += 1;
        } else if ch.is_alphabetic() {
            alpha_or_cjk += 1;
        }
    }
    if total == 0 || alpha_or_cjk * 2 < total {
        return false;
    }
    // Non-CJK long strings without any whitespace are usually tokens/slugs/base64.
    if cjk == 0 && total > 24 && spaces == 0 {
        return false;
    }
    true
}

/// `Next.MetadataOutlet`, `MobileSearchBoxContainer`: a name from the
/// framework's component tree. `GitHub`, `JavaScript` and `Node.js` are not.
fn looks_like_component_name(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'$'))
        && bytes
            .windows(2)
            .filter(|pair| {
                pair[1].is_ascii_uppercase() && (pair[0].is_ascii_lowercase() || pair[0] == b'.')
            })
            .count()
            >= 2
}

#[inline]
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_next_data_payload_into_semantic_html() {
        let html = r#"<!doctype html><html><head><title>App</title></head><body>
            <div id="__next"></div>
            <script id="__NEXT_DATA__" type="application/json">{
                "props": {
                    "pageProps": {
                        "article": {
                            "title": "Zero-Browser SSR Hydration in Rust",
                            "articleBody": "Modern Next.js sites frequently ship the full article body inside the embedded __NEXT_DATA__ script payload even when the initial DOM shell is minimal. Extracting this payload directly on the HTTP tier eliminates headless browser startup latency and cuts memory usage dramatically.",
                            "slug": "zero-browser-ssr-hydration",
                            "url": "https://example.test/articles/ssr"
                        }
                    }
                },
                "buildId": "abc123def456"
            }</script>
            <script src="/_next/static/chunks/main.js"></script>
        </body></html>"#;

        let res = extract_ssr_hydration(html, "https://example.test/articles/ssr")
            .expect("should extract Next.js SSR payload");
        assert_eq!(res.kind, SsrPayloadKind::NextData);
        assert_eq!(
            res.title.as_deref(),
            Some("Zero-Browser SSR Hydration in Rust")
        );
        assert!(res.html.contains("data-ssr-source=\"next_data\""));
        assert!(res
            .html
            .contains("eliminates headless browser startup latency"));
        assert!(!res.html.contains("abc123def456"));
    }

    #[test]
    fn extracts_nuxt_and_initial_state_and_json_ld() {
        let nuxt_html = r#"<!doctype html><html><body><div id="__nuxt"></div>
            <script>window.__NUXT__={"data":[{"title":"Nuxt Hydrated Report","body":"This Nuxt server-rendered payload carries the complete technical report inside window.__NUXT__ so the HTTP tier can hydrate it cleanly without launching Chrome or executing untrusted JavaScript bundles on the client."}]};</script>
        </body></html>"#;
        let nuxt = extract_ssr_hydration(nuxt_html, "https://example.test/nuxt")
            .expect("should extract Nuxt payload");
        assert_eq!(nuxt.kind, SsrPayloadKind::NuxtData);
        assert!(nuxt.html.contains("Nuxt Hydrated Report"));

        let state_html = r#"<!doctype html><html><body><div id="root"></div>
            <script>window.__INITIAL_STATE__ = JSON.parse("{\"headline\":\"Initial State Story\",\"content\":\"Embedded Redux and Apollo initial state payloads often wrap serialized JSON inside JSON.parse string literals. Unescaping and parsing the literal safely yields the full article prose directly on the HTTP tier.\"}");</script>
        </body></html>"#;
        let state = extract_ssr_hydration(state_html, "https://example.test/state")
            .expect("should extract window.__INITIAL_STATE__ JSON.parse payload");
        assert_eq!(state.kind, SsrPayloadKind::InitialState);
        assert!(state.html.contains("Initial State Story"));

        let ld_html = r#"<!doctype html><html><head>
            <script type="application/ld+json">{
                "@context": "https://schema.org",
                "@type": "NewsArticle",
                "headline": "Schema.org JSON-LD Article Extraction",
                "articleBody": "News publishers routinely embed the complete article text inside Schema.org JSON-LD structured data blocks. When the visible DOM is gated behind a client-side shell, extracting the JSON-LD articleBody recovers the full text cleanly."
            }</script>
        </head><body><div id="app"></div><script src="/bundle.js"></script></body></html>"#;
        let ld = extract_ssr_hydration(ld_html, "https://example.test/news")
            .expect("should extract rich JSON-LD payload");
        assert_eq!(ld.kind, SsrPayloadKind::JsonLd);
        assert!(ld.html.contains("Schema.org JSON-LD Article Extraction"));
    }

    #[test]
    fn rejects_tiny_metadata_only_json_ld_and_empty_next_data() {
        let tiny_ld = r#"<html><head><script type="application/ld+json">{"name":"metadata"}</script></head><body></body></html>"#;
        assert!(extract_ssr_hydration(tiny_ld, "https://example.test/").is_none());

        let empty_next = r#"<html><body><div id="__next"></div><script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{}},"buildId":"123"}</script></body></html>"#;
        assert!(extract_ssr_hydration(empty_next, "https://example.test/").is_none());
    }

    #[test]
    fn a_payload_that_only_repeats_the_head_description_is_not_the_page() {
        // nhk.or.jp: a `WebSite` node above an empty application root.
        let description = "公式ホームページ。ニュースのご紹介をはじめ、朝ドラ・大河ドラマ・紅白歌合戦など多彩な番組、イベント情報、受信契約や経営情報、オンラインサービスもご案内します。";
        let page = |body: &str| {
            format!(
                r#"<html><head><meta name="description" content="{description}">
                <meta property="og:description" content="{description}">
                <script type="application/ld+json">{{"@type":"Website","name":"日本放送協会","description":"{description}"{body}}}</script>
                </head><body><div id="app"></div></body></html>"#
            )
        };
        assert!(extract_ssr_hydration(&page(""), "https://example.jp/").is_none());
        // The names of other nodes are headings, not content.
        let publisher = r#","publisher":[{"@type":"Organization","name":"NHK放送センターの案内"}]"#;
        assert!(extract_ssr_hydration(&page(publisher), "https://example.jp/").is_none());
        let with_body = format!(r#","text":"{}""#, "本文はここに続きます。".repeat(10));
        let hydrated = extract_ssr_hydration(&page(&with_body), "https://example.jp/")
            .expect("text beyond the description is content");
        assert!(hydrated.html.contains("本文はここに続きます"));
    }

    #[test]
    fn a_menu_is_not_content() {
        let menu = (1..=20)
            .map(|n| format!(r#"{{"title":"会社概要とアクセスの案内{n}","url":"/{n}"}}"#))
            .collect::<Vec<_>>()
            .join(",");
        let html = format!(
            r#"<html><body><div id="__next"></div><script id="__NEXT_DATA__" type="application/json">{{"props":{{"pageProps":{{"title":"株式会社サンプル","menu":[{menu}]}}}}}}</script></body></html>"#
        );
        assert!(extract_ssr_hydration(&html, "https://example.jp/").is_none());
    }

    #[test]
    fn a_feed_keeps_the_titles_of_its_entries() {
        let summary =
            "毎日の暮らしの中で見つけた小さな工夫を、写真と一緒に丁寧に紹介している記事です。";
        let html = format!(
            r#"<html><body><div id="__next"></div><script id="__NEXT_DATA__" type="application/json">{{"props":{{"pageProps":{{
                "name":"Next.MetadataOutlet","heading":{{"title":"今日の注目記事"}},
                "menu":[{{"title":"Login"}}],
                "meta":[{{"name":"twitter:app:name:iphone","content":"x"}}],
                "ranking":[{{"name":"説明のない記事でも題名は残る","url":"/n/1"}}],
                "notes":[{{"name":"家のごはんが増える話","description":"{summary}その一"}},{{"name":"京都で過ごした特別な時間","description":"{summary}その二"}}]
            }}}}}}</script></body></html>"#
        );
        let hydrated = extract_ssr_hydration(&html, "https://example.jp/").unwrap();
        assert_eq!(hydrated.title.as_deref(), Some("今日の注目記事"));
        for title in [
            "説明のない記事でも題名は残る",
            "家のごはんが増える話",
            "京都で過ごした特別な時間",
        ] {
            assert!(
                hydrated.html.contains(&format!("<h3>{title}</h3>")),
                "{title}"
            );
        }
        for noise in ["MetadataOutlet", "Login", "twitter:app"] {
            assert!(!hydrated.html.contains(noise), "{noise}");
        }
        for real in ["GitHub", "JavaScript", "Node.js", "Claude Code"] {
            assert!(!looks_like_component_name(real), "{real}");
        }
    }

    #[test]
    fn extracts_cjk_ssr_payload_with_cjk_threshold() {
        let jp_html = r#"<!doctype html><html><body><div id="__next"></div>
            <script id="__NEXT_DATA__" type="application/json">{
                "props": {
                    "pageProps": {
                        "title": "日本語SSRハイドレーション検証",
                        "articleBody": "サーバーサイドレンダリングされた日本語記事の本文データが埋め込みJSONに含まれている場合、ヘッドレスブラウザを起動せずにHTTP層で高速に抽出できます。"
                    }
                }
            }</script>
        </body></html>"#;
        let res = extract_ssr_hydration(jp_html, "https://example.jp/article")
            .expect("should extract CJK SSR payload");
        assert_eq!(res.kind, SsrPayloadKind::NextData);
        assert!(res.html.contains("日本語SSRハイドレーション検証"));
    }

    #[test]
    fn extracts_sveltekit_unquoted_devalue_and_fetched_scripts() {
        // 1. SvelteKit 2.x `devalue.uneval` with unquoted keys, `void 0`, `new Date`,
        //    single-quoted strings with braces, and root vs leaf route priority.
        let uneval_html = r#"<!doctype html><html><head><title>App</title></head><body>
            <script>
            {
                __sveltekit_9f8e7d = { base: "" };
                const data = [
                    {type:"data",data:{siteTitle:"Global Layout Shell",meta:void 0},uses:{}},
                    {type:"data",data:{published:new Date("2026-12-15T00:00:00Z"),article:{title:'SvelteKit Devalue Zero-DOM {Fast} Extraction',body:"SvelteKit frequently serializes route data using unquoted JS object keys, single-quoted strings, and void 0 sentinels. Normalizing JS literals cleanly without a DOM parser recovers the full article on Tier 1.5 HTTP."}},uses:{params:["slug"]},}
                ];
            }
            </script>
        </body></html>"#;

        let res = extract_ssr_hydration(uneval_html, "https://example.test/svelte-uneval")
            .expect("should extract SvelteKit devalue.uneval payload");
        assert_eq!(res.kind, SsrPayloadKind::SvelteKitData);
        assert_eq!(
            res.title.as_deref(),
            Some("SvelteKit Devalue Zero-DOM {Fast} Extraction")
        );
        assert!(res.html.contains("Normalizing JS literals cleanly"));

        // 2. Standalone `<script type="application/json" data-sveltekit-fetched>`
        //    with double-encoded JSON `body` and no `__sveltekit_` marker.
        let fetched_html = r#"<!doctype html><html><body>
            <script type="application/json" data-sveltekit-fetched data-url="/api/posts/42">{"status":200,"statusText":"OK","headers":{"content-type":"application/json"},"body":"{\"title\":\"SvelteKit Fetched API Hydration\",\"articleBody\":\"Server-side load functions in SvelteKit serialize fetch() responses directly into data-sveltekit-fetched script tags. Unwrapping the nested JSON body string yields the primary article content in microseconds without launching a browser.\"}"}</script>
        </body></html>"#;

        assert!(has_ssr_markers(fetched_html.as_bytes()));
        let fetched = extract_ssr_hydration(fetched_html, "https://example.test/posts/42")
            .expect("should extract data-sveltekit-fetched payload");
        assert_eq!(fetched.kind, SsrPayloadKind::SvelteKitData);
        assert_eq!(
            fetched.title.as_deref(),
            Some("SvelteKit Fetched API Hydration")
        );
        assert!(fetched
            .html
            .contains("Unwrapping the nested JSON body string"));
    }

    #[test]
    fn extracts_remix_context_with_guard_and_leaf_route_priority() {
        let html = r#"<!doctype html><html><body>
            <script>
            if (!window.__remixContext) {
                window.__remixContext = {
                    "url": "/blog/remix-perf",
                    "state": {
                        "loaderData": {
                            "root": {
                                "title": "Global Site Brand Header",
                                "nav": ["Home", "Docs"]
                            },
                            "routes/blog.$slug": {
                                "title": "Remix Zero-DOM Leaf Route Extraction",
                                "content": "Remix applications embed both root layout loaderData and leaf route loaderData inside window.__remixContext. Prioritizing non-root routes ensures the actual article headline and prose win over global site chrome.",
                                "error": undefined
                            }
                        }
                    }
                };
            }
            </script>
        </body></html>"#;

        let res = extract_ssr_hydration(html, "https://example.test/blog/remix-perf")
            .expect("should extract guarded Remix context");
        assert_eq!(res.kind, SsrPayloadKind::RemixContext);
        assert_eq!(
            res.title.as_deref(),
            Some("Remix Zero-DOM Leaf Route Extraction")
        );
        assert!(res.html.contains("Prioritizing non-root routes"));
    }

    #[test]
    fn extracts_vitepress_and_vuepress_hydration_payloads() {
        // 1. VitePress `window.__VP_PAGE_DATA__ = JSON.parse("...")` with headers & themeConfig noise.
        let vp_html = r#"<!doctype html><html><body>
            <script>window.__VP_PAGE_DATA__ = JSON.parse("{\"title\":\"VitePress Zero-DOM Guide\",\"description\":\"Fast static documentation generator powered by Vite and Vue 3.\",\"frontmatter\":{\"title\":\"VitePress Zero-DOM Guide\"},\"headers\":[{\"level\":2,\"title\":\"Architecture Overview\",\"slug\":\"architecture-overview\"}],\"content\":\"VitePress embeds structured page data, frontmatter, and section headings in hydration scripts. Extracting pageData directly recovers clean documentation prose and headings without rendering the Vue SPA in Chrome.\",\"themeConfig\":{\"nav\":[{\"text\":\"Home\",\"link\":\"/\"}]}}");</script>
        </body></html>"#;

        let vp = extract_ssr_hydration(vp_html, "https://docs.example.test/guide")
            .expect("should extract VitePress __VP_PAGE_DATA__");
        assert_eq!(vp.kind, SsrPayloadKind::VitePressData);
        assert_eq!(vp.title.as_deref(), Some("VitePress Zero-DOM Guide"));
        assert!(vp.html.contains("<h2>Architecture Overview</h2>"));
        assert!(vp
            .html
            .contains("Extracting pageData directly recovers clean documentation prose"));

        // 2. VitePress base64 `JSON.parse(atob("..."))`
        let payload = r#"{"title":"VitePress Base64 Hydration","content":"Some VitePress and VuePress deployments encode site or page hydration payloads via base64 atob wrappers to avoid HTML script-tag escaping pitfalls during server-side rendering."}"#;
        let b64 = base64::engine::general_purpose::STANDARD.encode(payload);
        let vp_b64_html = format!(
            r#"<!doctype html><html><body><script>window.__VP_SITE_DATA__ = JSON.parse(atob("{b64}"));</script></body></html>"#
        );
        let vp_b64 = extract_ssr_hydration(&vp_b64_html, "https://docs.example.test/b64")
            .expect("should extract base64 VitePress payload");
        assert_eq!(vp_b64.kind, SsrPayloadKind::VitePressData);
        assert_eq!(vp_b64.title.as_deref(), Some("VitePress Base64 Hydration"));

        // 3. VuePress `window.__VUEPRESS_SSR_CONTEXT__` with CJK content.
        let vuepress_html = r#"<!doctype html><html><body>
            <script>window.__VUEPRESS_SSR_CONTEXT__ = {"page":{"title":"VuePress日本語ドキュメント抽出","frontmatter":{"description":"VuePressのSSRコンテキストから本文とメタデータを高速に抽出する検証テストです。"},"content":"VuePressやVitePressで構築された技術ドキュメントサイトは、ハイドレーション用のページデータをインラインスクリプトに埋め込むため、ゼロDOM抽出で高速に本文を取得できます。"}};</script>
        </body></html>"#;

        let vuepress = extract_ssr_hydration(vuepress_html, "https://vuepress.example.jp/guide")
            .expect("should extract VuePress CJK payload");
        assert_eq!(vuepress.kind, SsrPayloadKind::VitePressData);
        assert_eq!(
            vuepress.title.as_deref(),
            Some("VuePress日本語ドキュメント抽出")
        );
        assert!(vuepress.html.contains("ゼロDOM抽出で高速に本文を取得"));
    }

    #[test]
    fn extracts_json_ld_scholarly_and_editorial_articles_with_metadata() {
        let scholarly_html = r#"<!doctype html><html><head>
            <script type="application/ld+json">
            /*<![CDATA[*/
            {
                "@context": "https://schema.org",
                "@graph": [
                    {"@type": "WebSite", "name": "Academic Press"},
                    {
                        "@type": ["ScholarlyArticle", "Article"],
                        "headline": "Zero-DOM Structured Extraction for Web Agents",
                        "author": [
                            {"@type": "Person", "name": "Dr. Kenji Sato"},
                            {"@type": "Person", "givenName": "Elena", "familyName": "Vance"}
                        ],
                        "datePublished": "2026-11-20",
                        "dateModified": "2026-12-01",
                        "identifier": [
                            {"@type": "PropertyValue", "propertyID": "DOI", "value": "https://doi.org/10.1145/3600000.3600123"}
                        ],
                        "citation": [
                            "https://arxiv.org/abs/2501.01234",
                            {"@type": "CreativeWork", "url": "https://doi.org/10.1038/s41586-026-00001-x"}
                        ],
                        "abstract": "We present a single-pass byte-scanning extractor for embedded JSON-LD scholarly payloads.",
                        "articleBody": "Modern editorial and academic publishers embed rich Schema.org JSON-LD blocks directly in HTML head elements.\n\nBy parsing ScholarlyArticle, NewsArticle, BlogPosting, and TechArticle nodes directly without constructing a DOM tree, retrieval pipelines recover full prose, authors, publication dates, and DOI citation graphs in under two milliseconds."
                    }
                ]
            }
            /*]]>*/
            </script>
        </head><body><div id="app"></div></body></html>"#;

        let article = extract_json_ld_article(scholarly_html, "https://journal.example.org/p/123")
            .expect("should extract ScholarlyArticle from @graph");
        assert_eq!(article.schema_type.as_deref(), Some("ScholarlyArticle"));
        assert_eq!(
            article.title.as_deref(),
            Some("Zero-DOM Structured Extraction for Web Agents")
        );
        assert_eq!(article.authors, vec!["Dr. Kenji Sato", "Elena Vance"]);
        assert_eq!(article.date_published.as_deref(), Some("2026-11-20"));
        assert_eq!(article.date_modified.as_deref(), Some("2026-12-01"));
        assert_eq!(article.doi.as_deref(), Some("10.1145/3600000.3600123"));
        assert!(article
            .citation_links
            .contains(&"https://doi.org/10.1145/3600000.3600123".to_owned()));
        assert!(article
            .citation_links
            .contains(&"https://arxiv.org/abs/2501.01234".to_owned()));
        assert!(article
            .citation_links
            .contains(&"https://doi.org/10.1038/s41586-026-00001-x".to_owned()));

        let hydrated = extract_ssr_hydration(scholarly_html, "https://journal.example.org/p/123")
            .expect("should hydrate ScholarlyArticle via extract_ssr_hydration");
        assert_eq!(hydrated.kind, SsrPayloadKind::JsonLd);
        assert!(hydrated
            .html
            .contains("data-schema-type=\"ScholarlyArticle\""));
        assert!(hydrated
            .html
            .contains("<meta name=\"author\" content=\"Dr. Kenji Sato\">"));
        assert!(hydrated
            .html
            .contains("<meta property=\"article:published_time\" content=\"2026-11-20\">"));
        assert!(hydrated
            .html
            .contains("<meta name=\"citation_doi\" content=\"10.1145/3600000.3600123\">"));
        assert!(hydrated.html.contains("data-ssr-citations=\"true\""));

        // TechArticle & BlogPosting with unescaped newline in JSON string + CJK text.
        let tech_html = "<!doctype html><html><head><script type=\"application/ld+json\">{\n\
            \"@context\": \"https://schema.org\",\n\
            \"@type\": \"TechArticle\",\n\
            \"headline\": \"Rust高速パーサー設計とベンチマーク\",\n\
            \"author\": \"Masaki Inoue\",\n\
            \"datePublished\": \"2026-12-15\",\n\
            \"articleBody\": \"ゼロDOMバイトスキャンによる構造化データ抽出は、大規模HTML文書でもキャッシュ効率が高く、ヘッドレスブラウザを起動せずに主要な本文と引用情報を取得できます。\n改行文字が直接含まれるCMS出力のJSON-LDでも安全にパースされます。\"\n\
        }</script></head><body></body></html>";

        let tech = extract_json_ld_article(tech_html, "https://tech.example.jp/rust-parser")
            .expect("should extract TechArticle with raw newline & CJK");
        assert_eq!(tech.schema_type.as_deref(), Some("TechArticle"));
        assert_eq!(tech.authors, vec!["Masaki Inoue"]);
        assert_eq!(tech.date_published.as_deref(), Some("2026-12-15"));
        let tech_hydrated = extract_ssr_hydration(tech_html, "https://tech.example.jp/rust-parser")
            .expect("should hydrate TechArticle");
        assert_eq!(tech_hydrated.kind, SsrPayloadKind::JsonLd);
        assert!(tech_hydrated.html.contains("ゼロDOMバイトスキャン"));
    }

    #[test]
    fn handles_malformed_scripts_comments_and_non_spa_fast_miss() {
        let malformed = r#"<!doctype html><html><head>
            <!-- <script type="application/ld+json">{"@type":"Article","headline":"Commented Out","articleBody":"Should never be extracted because it is inside an HTML comment block."}</script> -->
            <script id="__VP_PAGE_DATA__" />
            <script type="application/ld+json">{"@type":"NewsArticle","headline":"Truncated"
            <script>window.__remixContext = { broken: [1, 2, };</script>
            <script type="application/json" data-sveltekit-fetched>not valid json</script>
        </head><body><p>Normal page body.</p></body></html>"#;

        assert!(extract_ssr_hydration(malformed, "https://example.test/bad").is_none());
        assert!(extract_json_ld_article(malformed, "https://example.test/bad").is_none());

        // Non-SPA HTML with lots of hyphens, underscores, and ordinary scripts must fast-miss.
        let mut clean_html = String::with_capacity(64 * 1024);
        clean_html
            .push_str("<!doctype html><html><head><title>Plain Static Site</title></head><body>");
        for i in 0..400 {
            let _ = write!(
                clean_html,
                "<section class=\"article-section-item\" data-row-index=\"{i}\"><p>Plain editorial paragraph_value with normal prose and 1 + 2 = 3 arithmetic.</p></section>"
            );
        }
        clean_html
            .push_str("<script>const my_var = 42; console.log(my_var);</script></body></html>");
        assert!(!has_ssr_markers(clean_html.as_bytes()));
        assert!(!has_json_ld_markers(clean_html.as_bytes()));
        assert!(extract_ssr_hydration(&clean_html, "https://example.test/plain").is_none());
        assert!(extract_json_ld_article(&clean_html, "https://example.test/plain").is_none());
    }

    #[test]
    #[ignore = "Run with --release -- --ignored --nocapture for Loop 6-06 micro-benchmarks"]
    fn bench_loop6_06_tier15_structured_coverage() {
        use std::hint::black_box;
        use std::time::Instant;

        // 1. 400 KB non-matching static HTML (with realistic hyphens, underscores, scripts).
        let mut clean_400k = String::with_capacity(420_000);
        clean_400k.push_str("<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Static Docs</title></head><body><main>");
        let mut i = 0usize;
        while clean_400k.len() < 400_000 {
            let _ = write!(
                clean_400k,
                "<article class=\"post-card-item\" data-item-id=\"row_{i}\"><h2>Section Heading {i}</h2><p>Ordinary server-rendered HTML prose with hyphenated-words, snake_case_identifiers, and a + b formulas but no SPA hydration markers.</p></article>"
            );
            i += 1;
        }
        clean_400k.push_str(
            "<script>const app_cfg = { debug_mode: false };</script></main></body></html>",
        );

        // 2. SvelteKit (`__sveltekit_*` devalue + `data-sveltekit-fetched`).
        let svelte_html = r#"<!doctype html><html><body>
            <script>{ __sveltekit_a1b2c3 = { base: "" }; const data = [{type:"data",data:{layout:void 0},uses:{}},{type:"data",data:{article:{title:"SvelteKit Benchmark Article",body:"SvelteKit zero-DOM extraction parses inline devalue object literals and fetched API envelopes cleanly in pure Rust without launching a headless browser, preserving structured prose and low latency across modern SPA deployments."}},uses:{}}]; }</script>
            <script type="application/json" data-sveltekit-fetched data-url="/api/article">{"status":200,"headers":{},"body":"{\"summary\":\"Additional fetched structured summary for the SvelteKit benchmark page.\"}"}</script>
        </body></html>"#;

        // 3. Remix (`window.__remixContext`).
        let remix_html = r#"<!doctype html><html><body>
            <script>window.__remixContext = {"url":"/articles/bench","state":{"loaderData":{"root":{"site":"Example"},"routes/articles.$slug":{"title":"Remix Benchmark Article","articleBody":"Remix embeds full loaderData inside window.__remixContext so Tier 1.5 zero-DOM extraction recovers the article body in microseconds without launching Chrome or evaluating untrusted JavaScript bundles on the client."}}}};</script>
        </body></html>"#;

        // 4. VitePress (`window.__VP_PAGE_DATA__`).
        let vitepress_html = r#"<!doctype html><html><body>
            <script>window.__VP_PAGE_DATA__ = JSON.parse("{\"title\":\"VitePress Benchmark Docs\",\"description\":\"Fast static site generator documentation payload with structured frontmatter and headings.\",\"headers\":[{\"level\":2,\"title\":\"Performance\"}],\"content\":\"VitePress embeds structured markdown metadata, headings, and page content inside hydration payloads that Tier 1.5 extracts directly on HTTP without launching a browser.\"}");</script>
        </body></html>"#;

        // 5. JSON-LD (`ScholarlyArticle` in `@graph`).
        let jsonld_html = r#"<!doctype html><html><head><script type="application/ld+json">{
            "@context":"https://schema.org",
            "@graph":[
                {"@type":"ScholarlyArticle","headline":"JSON-LD Zero-DOM Benchmark Paper","author":[{"@type":"Person","name":"Ada Lovelace"},{"@type":"Person","name":"Alan Turing"}],"datePublished":"2026-12-15","identifier":{"@type":"PropertyValue","propertyID":"DOI","value":"10.1145/9999999.1234567"},"citation":["https://arxiv.org/abs/2612.00001"],"articleBody":"Schema.org JSON-LD ScholarlyArticle blocks embed complete article prose alongside structured authorship, publication dates, and DOI citation metadata for fast zero-DOM extraction without building an HTML DOM tree or launching Chrome."}
            ]
        }</script></head><body><div id="root"></div></body></html>"#;

        let bench = |name: &str, iters: u32, bytes: usize, mut f: Box<dyn FnMut()>| -> f64 {
            for _ in 0..10 {
                f();
            }
            let start = Instant::now();
            for _ in 0..iters {
                f();
            }
            let elapsed = start.elapsed();
            let us_per_op = elapsed.as_secs_f64() * 1e6 / f64::from(iters);
            let mb_s = (bytes as f64 / (1024.0 * 1024.0)) / (us_per_op / 1e6);
            println!("{name:<52} | {us_per_op:>8.2} µs/op | {mb_s:>8.1} MiB/s ({bytes} B)");
            us_per_op
        };

        let miss_us = bench(
            "MISS  extract_ssr_hydration (400KB non-SPA HTML)",
            2_000,
            clean_400k.len(),
            Box::new(|| {
                let res = extract_ssr_hydration(&clean_400k, "https://example.test/static");
                assert!(res.is_none());
                black_box(res);
            }),
        );
        let svelte_us = bench(
            "HIT   extract_ssr_hydration (SvelteKit)",
            5_000,
            svelte_html.len(),
            Box::new(|| {
                let res = extract_ssr_hydration(svelte_html, "https://example.test/svelte");
                assert_eq!(
                    res.as_ref().map(|r| r.kind),
                    Some(SsrPayloadKind::SvelteKitData)
                );
                black_box(res);
            }),
        );
        let remix_us = bench(
            "HIT   extract_ssr_hydration (Remix)",
            5_000,
            remix_html.len(),
            Box::new(|| {
                let res = extract_ssr_hydration(remix_html, "https://example.test/remix");
                assert_eq!(
                    res.as_ref().map(|r| r.kind),
                    Some(SsrPayloadKind::RemixContext)
                );
                black_box(res);
            }),
        );
        let vp_us = bench(
            "HIT   extract_ssr_hydration (VitePress)",
            5_000,
            vitepress_html.len(),
            Box::new(|| {
                let res = extract_ssr_hydration(vitepress_html, "https://example.test/vp");
                assert_eq!(
                    res.as_ref().map(|r| r.kind),
                    Some(SsrPayloadKind::VitePressData)
                );
                black_box(res);
            }),
        );
        let jsonld_us = bench(
            "HIT   extract_ssr_hydration (JSON-LD Scholarly)",
            5_000,
            jsonld_html.len(),
            Box::new(|| {
                let res = extract_ssr_hydration(jsonld_html, "https://example.test/paper");
                assert_eq!(res.as_ref().map(|r| r.kind), Some(SsrPayloadKind::JsonLd));
                black_box(res);
            }),
        );
        let jsonld_meta_us = bench(
            "HIT   extract_json_ld_article (ScholarlyArticle)",
            5_000,
            jsonld_html.len(),
            Box::new(|| {
                let res = extract_json_ld_article(jsonld_html, "https://example.test/paper");
                assert!(res.is_some());
                black_box(res);
            }),
        );

        assert!(
            miss_us < 350.0,
            "400KB non-SPA miss path regressed: {miss_us:.2} µs >= 350 µs"
        );
        assert!(svelte_us < 2000.0);
        assert!(remix_us < 2000.0);
        assert!(vp_us < 2000.0);
        assert!(jsonld_us < 2000.0);
        assert!(jsonld_meta_us < 2000.0);
    }
}
