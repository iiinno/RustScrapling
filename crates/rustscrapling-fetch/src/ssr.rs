//! Pure-Rust Tier 1.5 embedded SSR hydration payload extraction.
//!
//! Many modern SPA / SSR frameworks (Next.js, Nuxt, Redux/Apollo initial state,
//! and rich Schema.org JSON-LD pages) ship a thin HTML shell whose visible body
//! is empty or minimal while embedding the full structured page content inside
//! `<script>` tags. Extracting substantive prose directly from these payloads
//! avoids unnecessary headless-browser launches on static-data shells.

use crate::content::{effective_text_score, useful_text_threshold};
use crate::util::{contains_ascii_ci, escape_html, find_ascii_ci, starts_with_ascii_ci};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::fmt::Write as _;

/// Maximum size of a single `<script>` payload inspected for SSR hydration (4 MiB).
pub const MAX_SSR_SCRIPT_BYTES: usize = 4 * 1024 * 1024;
/// Maximum JSON recursion depth when walking an SSR payload (DoS / stack guard).
pub const MAX_SSR_JSON_DEPTH: usize = 32;
/// Maximum number of distinct content blocks extracted from one payload.
pub const MAX_SSR_TEXT_BLOCKS: usize = 256;
/// Maximum raw JSON bytes retained in `FetchResponse::captured_json`.
pub const MAX_SSR_CAPTURED_JSON_BYTES: usize = 512 * 1024;

/// Embedded SSR hydration payload format detected on the HTTP tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SsrPayloadKind {
    NextData,
    NuxtData,
    InitialState,
    JsonLd,
}

impl SsrPayloadKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NextData => "next_data",
            Self::NuxtData => "nuxt_data",
            Self::InitialState => "initial_state",
            Self::JsonLd => "json_ld",
        }
    }

    fn priority(self) -> u8 {
        match self {
            Self::NextData => 4,
            Self::NuxtData => 3,
            Self::InitialState => 2,
            Self::JsonLd => 1,
        }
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

/// Fast zero-allocation single-pass pre-filter checking whether `bytes`
/// contains any known SSR hydration marker (`__NEXT_DATA__`, `__NUXT*`,
/// `__INITIAL_STATE__`, `__PRELOADED_STATE__`, `__APOLLO_STATE__`, `ld+json`).
///
/// Anchors on rare delimiter bytes (`_` and `+`) so clean HTML prose skips at
/// multi-GB/s without scanning common letters.
#[inline]
pub fn has_ssr_markers(bytes: &[u8]) -> bool {
    let mut pos = 0usize;
    while pos < bytes.len() {
        let Some(rel) = bytes[pos..].iter().position(|&b| b == b'_' || b == b'+') else {
            return false;
        };
        let i = pos + rel;
        let b = bytes[i];
        if b == b'_' {
            if bytes.get(i + 1) == Some(&b'_') {
                let rest = &bytes[i..];
                if starts_with_ascii_ci(rest, b"__next_data__")
                    || starts_with_ascii_ci(rest, b"__nuxt")
                    || starts_with_ascii_ci(rest, b"__initial_state__")
                    || starts_with_ascii_ci(rest, b"__preloaded_state__")
                    || starts_with_ascii_ci(rest, b"__apollo_state__")
                {
                    return true;
                }
            }
        } else if i >= 2
            && i + 5 <= bytes.len()
            && bytes[i - 2..i + 5].eq_ignore_ascii_case(b"ld+json")
        {
            return true;
        }
        pos = i + 1;
    }
    false
}

/// Extract substantive page content from embedded SSR hydration payloads
/// (`__NEXT_DATA__`, `__NUXT__` / `__NUXT_DATA__`, `window.__INITIAL_STATE__`,
/// `window.__PRELOADED_STATE__`, `window.__APOLLO_STATE__`, and `application/ld+json`).
///
/// Returns `None` when no SSR marker is present, JSON parsing fails, or the
/// extracted prose does not meet the calibrated usefulness threshold (ensuring
/// tiny metadata-only scripts still fall back to the browser tier).
pub fn extract_ssr_hydration(html: &str, page_url: &str) -> Option<SsrHydrationResult> {
    let bytes = html.as_bytes();
    if !has_ssr_markers(bytes) {
        return None;
    }

    let mut best: Option<SsrHydrationResult> = None;
    let mut json_ld_values: Vec<(Value, &str)> = Vec::new();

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

        // 3. Schema.org `<script type="application/ld+json">`
        if contains_ascii_ci(ty.as_bytes(), b"ld+json") {
            let trimmed = script.body.trim();
            if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
                json_ld_values.push((value, trimmed));
            }
            continue;
        }

        // 4. Inline JS state assignments (`window.__NUXT__`, `window.__INITIAL_STATE__`,
        //    `window.__PRELOADED_STATE__`, `window.__APOLLO_STATE__`)
        if !script.has_src && is_js_script_type(ty) {
            if let Some((kind, raw_json, value)) = extract_inline_state_json(script.body) {
                if let Some(candidate) = build_hydration_result(kind, &value, &raw_json, page_url) {
                    maybe_replace_best(&mut best, candidate);
                }
            }
        }
    }

    // Evaluate combined JSON-LD blocks when no richer framework payload already won.
    if !json_ld_values.is_empty() {
        let combined_value = if json_ld_values.len() == 1 {
            json_ld_values[0].0.clone()
        } else {
            Value::Array(json_ld_values.iter().map(|(v, _)| v.clone()).collect())
        };
        let raw_json = if json_ld_values.len() == 1 {
            json_ld_values[0].1.to_owned()
        } else {
            serde_json::to_string(&combined_value).unwrap_or_default()
        };
        if let Some(candidate) =
            build_hydration_result(SsrPayloadKind::JsonLd, &combined_value, &raw_json, page_url)
        {
            maybe_replace_best(&mut best, candidate);
        }
    }

    best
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
            let (id, script_type, has_src) = parse_script_attrs(attrs_str);
            out.push(ScriptElement {
                id,
                script_type,
                has_src,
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

/// Extract `id`, `type`, and presence of non-empty `src` from `<script ...>` attributes.
fn parse_script_attrs(attrs: &str) -> (Option<&str>, Option<&str>, bool) {
    let bytes = attrs.as_bytes();
    let mut i = 0usize;
    let mut id = None;
    let mut script_type = None;
    let mut has_src = false;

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
        }
    }

    (id, script_type, has_src)
}

fn is_js_script_type(ty: &str) -> bool {
    ty.is_empty()
        || ty.eq_ignore_ascii_case("text/javascript")
        || ty.eq_ignore_ascii_case("application/javascript")
        || ty.eq_ignore_ascii_case("module")
}

/// Extract a JSON object/array assigned to `window.__NUXT__`,
/// `window.__INITIAL_STATE__`, `window.__PRELOADED_STATE__`, or
/// `window.__APOLLO_STATE__`.
fn extract_inline_state_json(script: &str) -> Option<(SsrPayloadKind, String, Value)> {
    const MARKERS: &[(&[u8], SsrPayloadKind)] = &[
        (b"__nuxt__", SsrPayloadKind::NuxtData),
        (b"__initial_state__", SsrPayloadKind::InitialState),
        (b"__preloaded_state__", SsrPayloadKind::InitialState),
        (b"__apollo_state__", SsrPayloadKind::InitialState),
    ];

    let bytes = script.as_bytes();
    for &(marker, kind) in MARKERS {
        let Some(idx) = find_ascii_ci(bytes, marker) else {
            continue;
        };
        let after_marker = &script[idx + marker.len()..];
        let trimmed = after_marker.trim_start();
        let Some(after_eq) = trimmed.strip_prefix('=') else {
            continue;
        };
        let rhs = after_eq.trim_start();

        // Support `JSON.parse("...")` or `JSON.parse('...')` wrappers.
        if let Some(after_parse) = rhs.strip_prefix("JSON.parse") {
            let after_parse = after_parse.trim_start();
            if let Some(after_lparen) = after_parse.strip_prefix('(') {
                if let Some(unescaped) = extract_js_string_literal(after_lparen.trim_start()) {
                    if let Ok(value) = serde_json::from_str::<Value>(&unescaped) {
                        return Some((kind, unescaped, value));
                    }
                }
            }
            continue;
        }

        // Direct JSON object or array literal: `{...}` or `[...]`.
        if rhs.starts_with('{') || rhs.starts_with('[') {
            if let Some(slice) = slice_balanced_json(rhs) {
                if let Ok(value) = serde_json::from_str::<Value>(slice) {
                    return Some((kind, slice.to_owned(), value));
                }
            }
        }
    }

    None
}

/// Slice a balanced JSON object `{...}` or array `[...]` starting at byte 0 of `input`,
/// respecting JSON string literals and backslash escapes.
fn slice_balanced_json(input: &str) -> Option<&str> {
    let bytes = input.as_bytes();
    let first = *bytes.first()?;
    if first != b'{' && first != b'[' {
        return None;
    }
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    for (i, &b) in bytes.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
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

/// Extract and unescape a single- or double-quoted JS string literal at the start of `input`.
fn extract_js_string_literal(input: &str) -> Option<String> {
    let mut chars = input.chars();
    let quote = chars.next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let mut out = String::new();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next()? {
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
                        hex.push(chars.next()?);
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
            return Some(out);
        } else {
            out.push(ch);
        }
    }
    None
}

struct ExtractedBlocks {
    title: Option<String>,
    blocks: Vec<String>,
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
        if (3..=240).contains(&len) && looks_like_human_text(&cleaned) {
            self.title = Some(cleaned);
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
            self.blocks.push(cleaned);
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

    // For Next.js, focus on `props.pageProps` first if present so page content
    // appears ahead of layout/config metadata.
    if kind == SsrPayloadKind::NextData {
        if let Some(page_props) = value.get("props").and_then(|p| p.get("pageProps")) {
            walk_value(page_props, None, 0, &mut acc);
        } else {
            walk_value(value, None, 0, &mut acc);
        }
    } else {
        walk_value(value, None, 0, &mut acc);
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
        combined_text.push_str(block);
        combined_text.push('\n');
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
        let _ = write!(html, "<p>{}</p>", escape_html(block));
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
                walk_value(item, key, depth + 1, acc);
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
}
