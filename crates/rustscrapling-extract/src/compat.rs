//! Upstream-compatible content conversion for the pinned Scrapling v0.5
//! `Convertor._extract_content` contract (used by its MCP fetch tools and
//! `extract` CLI commands).
//!
//! With `main_content_only`, upstream does **not** extract an article: it
//! keeps `<body>`, drops `script`/`style`/`noscript`/`svg`, drops elements
//! hidden by `aria-hidden="true"`, `<template>`, `<slot hidden>` or inline
//! `display:none`/`visibility:hidden`/zero size or opacity, and removes
//! zero-width and control characters from text. `css_selector` then selects
//! inside that sanitised tree and every match becomes one output chunk.
//!
//! The document is parsed with the libxml2 compat backend (the same parser
//! and options as Scrapling's lxml `Selector`); Markdown uses the ported
//! `markdownify` converter (`crate::markdownify`).

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::OnceLock;

use rustscrapling_dom::libxml_backend::{parse_html, CompatOptions};
use rustscrapling_dom::{Dom, NodeId, NodeKind};
use rustscrapling_select::{css::css, Selection};

/// Output format of [`convert_content`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContentFormat {
    Markdown,
    Html,
    Text,
}

impl ContentFormat {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "markdown" => Some(Self::Markdown),
            "html" => Some(Self::Html),
            "text" => Some(Self::Text),
            _ => None,
        }
    }
}

const NOISE_TAGS: [&str; 4] = ["script", "style", "noscript", "svg"];
const TEXT_IGNORED_TAGS: [&str; 5] = ["script", "style", "noscript", "svg", "iframe"];
const VOID_TAGS: [&str; 18] = [
    "area", "base", "basefont", "br", "col", "embed", "frame", "hr", "img", "input", "isindex",
    "keygen", "link", "meta", "param", "source", "track", "wbr",
];
/// libxml2 `htmlIsBooleanAttr`: always serialized without a value.
const BOOLEAN_ATTRS: [&str; 13] = [
    "checked", "compact", "declare", "defer", "disabled", "ismap", "multiple", "nohref",
    "noresize", "noshade", "nowrap", "readonly", "selected",
];

static EMPTY_DOM: OnceLock<Dom> = OnceLock::new();

fn empty_dom() -> &'static Dom {
    EMPTY_DOM.get_or_init(|| {
        parse_html("<html><body></body></html>", &CompatOptions::default())
            .expect("empty HTML document parses")
    })
}

#[inline]
fn identity_cow(s: &str) -> Cow<'_, str> {
    Cow::Borrowed(s)
}

/// Convert `html` like upstream `Convertor._extract_content`, returning one
/// chunk per selected element (without upstream's trailing empty chunk).
pub fn convert_content(
    html: &str,
    format: ContentFormat,
    css_selector: Option<&str>,
    main_content_only: bool,
) -> Result<Vec<String>, String> {
    let trimmed = html.trim();
    let dom = parse_html(
        if trimmed.is_empty() {
            "<html/>"
        } else {
            trimmed
        },
        &CompatOptions::default(),
    )?;
    let Some(mut root) = dom.document_element() else {
        return Ok(Vec::new());
    };
    let mut dropped = HashSet::new();
    if main_content_only {
        if let Some(body) = first_descendant(&dom, root, "body") {
            root = body;
        }
        dropped = hidden_or_noise(&dom, root);
    }
    let renderer = Renderer {
        dom: &dom,
        root,
        dropped: &dropped,
        clean_text: main_content_only,
    };
    let mut targets = Vec::new();
    let text_base = css_selector.and_then(text_base_selector);
    match (css_selector, text_base) {
        (None, _) => targets.push(Target::Node(root)),
        // `::text` yields the direct text nodes of each selected element, as
        // they stand after hidden and noise elements were dropped.
        (Some(_), Some(base)) if main_content_only => {
            for selection in css(&dom, root, &base).map_err(|error| format!("{error:?}"))? {
                if let Selection::Element(id) = selection {
                    if !renderer.is_dropped(id) {
                        targets
                            .extend(renderer.text_runs(id, |_| {}).into_iter().map(Target::Text));
                    }
                }
            }
        }
        (Some(selector), _) => {
            for selection in css(&dom, root, selector).map_err(|error| format!("{error:?}"))? {
                match selection {
                    Selection::Element(id) if !renderer.is_dropped(id) => {
                        targets.push(Target::Node(id))
                    }
                    Selection::Element(_) => {}
                    Selection::Text(text) => targets.push(Target::Text(text)),
                }
            }
        }
    }
    targets
        .into_iter()
        .map(|target| match target {
            Target::Text(text) => match format {
                ContentFormat::Markdown => {
                    let clean: &dyn Fn(&str) -> Cow<'_, str> = if renderer.clean_text {
                        &clean_text_cow
                    } else {
                        &identity_cow
                    };
                    markdown_from_text(&text, clean)
                }
                ContentFormat::Html | ContentFormat::Text => Ok(text),
            },
            Target::Node(id) => match format {
                ContentFormat::Html => Ok(renderer.html(id)),
                ContentFormat::Markdown => Ok(renderer.markdownify().convert_root(id)),
                ContentFormat::Text => Ok(renderer.text(id)),
            },
        })
        .collect()
}

/// Serialize elements of an already parsed `dom` (outer HTML, Markdown or
/// text) without upstream's main-content sanitizing; used by the interactive
/// shell to show selection results the way `Selector` would print them.
pub fn render_elements(dom: &Dom, ids: &[NodeId], format: ContentFormat) -> Vec<String> {
    let dropped = HashSet::new();
    ids.iter()
        .map(|&id| {
            let renderer = Renderer {
                dom,
                root: id,
                dropped: &dropped,
                clean_text: false,
            };
            match format {
                ContentFormat::Html => renderer.html(id),
                ContentFormat::Markdown => renderer.markdownify().convert_root(id),
                ContentFormat::Text => renderer.text(id),
            }
        })
        .collect()
}

enum Target {
    Node(NodeId),
    Text(String),
}

/// Port of `Response.markdown` (upstream `scrapling/engines/toolbelt/custom.py`).
///
/// Upstream always runs `Convertor._strip_noise_tags` and
/// `Convertor._sanitize_for_ai` on a copy of the page (in both modes), then
/// converts `element.html_content` of the page or of every `css_selector` match
/// with markdownify and joins the chunks with a blank line. With
/// `main_content_only`, the `<body>` element replaces the page before the
/// cleaning, as `self.css("body").first or self` does.
///
/// Unlike [`convert_content`] with `main_content_only`, no element carrying the
/// HTML `hidden` attribute is dropped here: this is the upstream pipeline
/// itself, not the MCP extraction that deliberately extends it (D-013).
pub fn response_markdown(
    dom: &Dom,
    root: NodeId,
    css_selector: Option<&str>,
    main_content_only: bool,
) -> Result<String, String> {
    let page = if main_content_only {
        select_body(dom, root)
    } else {
        root
    };
    let dropped = sanitized_dropped(dom, page);
    let renderer = Renderer {
        dom,
        root: page,
        dropped: &dropped,
        clean_text: true,
    };
    let mut chunks: Vec<String> = Vec::new();
    let text_base = css_selector.and_then(text_base_selector);
    match (css_selector, text_base) {
        (None, _) => chunks.push(markdown_of_node(dom, &dropped, page)),
        (Some(_), Some(base)) => {
            let selections = css(dom, page, &base).map_err(|error| format!("{error:?}"))?;
            for selection in selections {
                if let Selection::Element(id) = selection {
                    if renderer.is_dropped(id) {
                        continue;
                    }
                    for text in renderer.text_runs(id, |_| {}) {
                        chunks.push(markdown_from_text(&text, &identity_cow)?);
                    }
                }
            }
        }
        (Some(selector), None) => {
            let selections = css(dom, page, selector).map_err(|error| format!("{error:?}"))?;
            for selection in selections {
                match selection {
                    Selection::Element(id) => {
                        if !renderer.is_dropped(id) {
                            chunks.push(markdown_of_node(dom, &dropped, id));
                        }
                    }
                    Selection::Text(text) => {
                        let cleaned = clean_text_cow(&text);
                        chunks.push(markdown_from_text(&cleaned, &identity_cow)?)
                    }
                }
            }
        }
    }
    Ok(chunks.join("\n\n"))
}

/// `self.css("body").first or self`: the `<body>` element of the page, or the
/// page itself when it has none (a Selector rooted at `<body>` matches itself).
fn select_body(dom: &Dom, root: NodeId) -> NodeId {
    if dom.node(root).tag == "body" {
        return root;
    }
    first_descendant(dom, root, "body").unwrap_or(root)
}

/// The elements `_strip_noise_tags` and `_sanitize_for_ai` drop: noise tags at
/// or below the page root, and every hidden element below it.
fn sanitized_dropped(dom: &Dom, page: NodeId) -> HashSet<NodeId> {
    let mut dropped = HashSet::new();
    fn walk(dom: &Dom, page: NodeId, id: NodeId, dropped: &mut HashSet<NodeId>) {
        let node = dom.node(id);
        if node.is_element()
            && (NOISE_TAGS.contains(&node.tag.as_ref())
                || (id != page && is_hidden_element(dom, id)))
        {
            dropped.insert(id);
            return;
        }
        for &child in dom.children(id) {
            walk(dom, page, child, dropped);
        }
    }
    walk(dom, page, page, &mut dropped);
    dropped
}

fn markdown_of_node(dom: &Dom, dropped: &HashSet<NodeId>, id: NodeId) -> String {
    crate::markdownify::Converter {
        dom,
        dropped,
        clean: &clean_text_cow,
        fragment_root: std::cell::Cell::new(None),
    }
    .convert_root(id)
}

/// markdownify of one text result. Upstream converts
/// `element.html_content`, so markup inside the string becomes elements again.
fn markdown_from_text(text: &str, clean: &dyn Fn(&str) -> Cow<'_, str>) -> Result<String, String> {
    let empty = HashSet::new();
    if text.contains('<') {
        let fragment = parse_html(
            &format!("<html><body>{text}</body></html>"),
            &CompatOptions::default(),
        )?;
        if let Some(body) = fragment
            .document_element()
            .and_then(|html| first_descendant(&fragment, html, "body"))
        {
            return Ok(crate::markdownify::Converter {
                dom: &fragment,
                dropped: &empty,
                clean: &identity_cow,
                fragment_root: std::cell::Cell::new(None),
            }
            .convert_children(body));
        }
    }
    Ok(crate::markdownify::Converter {
        dom: empty_dom(),
        dropped: &empty,
        clean,
        fragment_root: std::cell::Cell::new(None),
    }
    .convert_text(text))
}

/// `p::text` (or a comma-separated list of such selectors) selects text nodes;
/// `None` when the selector also selects elements.
fn text_base_selector(selector: &str) -> Option<String> {
    let parts: Vec<&str> = selector.split(',').map(str::trim).collect();
    parts.iter().all(|part| part.ends_with("::text")).then(|| {
        parts
            .iter()
            .map(|part| part.trim_end_matches("::text"))
            .collect::<Vec<_>>()
            .join(", ")
    })
}

fn first_descendant(dom: &Dom, root: NodeId, tag: &str) -> Option<NodeId> {
    fn walk(dom: &Dom, root: NodeId, id: NodeId, tag: &str) -> Option<NodeId> {
        if id != root && dom.node(id).is_element() && dom.node(id).tag == tag {
            return Some(id);
        }
        for &child in dom.children(id) {
            if let Some(found) = walk(dom, root, child, tag) {
                return Some(found);
            }
        }
        None
    }
    walk(dom, root, root, tag)
}

/// Subtree roots removed by upstream `_strip_noise_tags` (including `root`
/// itself) and `_sanitize_for_ai` (descendants only, like `.//`).
fn hidden_or_noise(dom: &Dom, root: NodeId) -> HashSet<NodeId> {
    let mut dropped = HashSet::new();
    fn walk(dom: &Dom, root: NodeId, id: NodeId, dropped: &mut HashSet<NodeId>) {
        let node = dom.node(id);
        if node.is_element() {
            // Beyond upstream (D-013): elements with the HTML `hidden` attribute
            // are not rendered either, so their text (e.g. hidden prompt
            // injection) is dropped too. Upstream only drops hidden <slot>s.
            let hidden_attribute = id != root && dom.attr(id, "hidden").is_some();
            if NOISE_TAGS.contains(&node.tag.as_ref())
                || (id != root && is_hidden_element(dom, id))
                || hidden_attribute
            {
                dropped.insert(id);
                return;
            }
        }
        for &child in dom.children(id) {
            walk(dom, root, child, dropped);
        }
    }
    walk(dom, root, root, &mut dropped);
    dropped
}

/// Port of upstream `_is_hidden_element` for `_HIDDEN_XPATH` candidates.
pub fn is_hidden_element(dom: &Dom, id: NodeId) -> bool {
    let node = dom.node(id);
    if node.tag == "template" || dom.attr(id, "aria-hidden") == Some("true") {
        return true;
    }
    if node.tag == "slot" && dom.attr(id, "hidden").is_some() {
        return true;
    }
    let Some(style) = dom.attr(id, "style") else {
        return false;
    };
    style_hides(style)
}

/// Whether an inline style declares `display:none`, `visibility:hidden` or a
/// zero opacity/font-size/(max-)width/(max-)height, compared declaration by
/// declaration after blanking CSS comments, strings and `url()` tokens.
pub fn style_hides(style: &str) -> bool {
    // Zero-allocation fast path when there are no CSS escapes, strings,
    // comments, CR/FF newlines, or unquoted `url(` tokens.
    let needs_blanking = style
        .as_bytes()
        .iter()
        .any(|&b| matches!(b, b'\\' | b'"' | b'\'' | b'/' | b'\r' | b'\x0c'))
        || contains_ascii_ci(style.as_bytes(), b"url(");

    if !needs_blanking {
        return style_declarations_hide(style);
    }

    let blanked = blank_style_tokens(style);
    style_declarations_hide(&blanked)
}

#[inline]
fn contains_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() || haystack.len() < needle_lower.len() {
        return false;
    }
    haystack
        .windows(needle_lower.len())
        .any(|w| w.eq_ignore_ascii_case(needle_lower))
}

#[inline]
fn style_declarations_hide(style: &str) -> bool {
    for declaration in style.split(';') {
        let (property, value) = declaration.split_once(':').unwrap_or((declaration, ""));
        let property = property.trim_matches([' ', '\t', '\n']);
        if property.is_empty() {
            continue;
        }
        let value = strip_important(value.trim_matches([' ', '\t', '\n']));
        if property.eq_ignore_ascii_case("display") && value.eq_ignore_ascii_case("none") {
            return true;
        }
        if property.eq_ignore_ascii_case("visibility") && value.eq_ignore_ascii_case("hidden") {
            return true;
        }
        if (property.eq_ignore_ascii_case("opacity")
            || property.eq_ignore_ascii_case("font-size")
            || property.eq_ignore_ascii_case("height")
            || property.eq_ignore_ascii_case("width")
            || property.eq_ignore_ascii_case("max-height")
            || property.eq_ignore_ascii_case("max-width"))
            && is_css_zero(value)
        {
            return true;
        }
    }
    false
}

/// Zero-allocation equivalent of `Regex::new(r"![ \t\n]*important$")` followed
/// by `trim_end_matches([' ', '\t', '\n'])` (ASCII case-insensitive).
#[inline]
fn strip_important(value: &str) -> &str {
    let bytes = value.as_bytes();
    if bytes.len() >= 10 && bytes[bytes.len() - 9..].eq_ignore_ascii_case(b"important") {
        let prefix = value[..bytes.len() - 9].trim_end_matches([' ', '\t', '\n']);
        if let Some(before_bang) = prefix.strip_suffix('!') {
            return before_bang.trim_end_matches([' ', '\t', '\n']);
        }
    }
    value
}

/// Zero-allocation equivalent of
/// `Regex::new(r"^[+-]?(?:0+(?:\.0+)?|\.0+)(?:e[+-]?[0-9]+)?[a-z%]*$")`
/// (ASCII case-insensitive).
#[inline]
fn is_css_zero(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut i = 0;
    if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
        i += 1;
    }
    let start_zeros = i;
    while i < bytes.len() && bytes[i] == b'0' {
        i += 1;
    }
    let had_leading_zero = i > start_zeros;
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        let frac_start = i;
        while i < bytes.len() && bytes[i] == b'0' {
            i += 1;
        }
        if i == frac_start {
            // Trailing '.' with no fractional zeros is not matched by either
            // `0+(?:\.0+)?` or `\.0+`.
            return false;
        }
    } else if !had_leading_zero {
        return false;
    }
    if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
        let save = i;
        i += 1;
        if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
            i += 1;
        }
        let exp_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == exp_start {
            // `e` might be the start of a unit such as `em` or `ex`.
            i = save;
        }
    }
    while i < bytes.len() && (bytes[i].is_ascii_alphabetic() || bytes[i] == b'%') {
        i += 1;
    }
    i == bytes.len()
}

/// Port of upstream `_STYLE_TOKEN_PATTERN.sub(_blank_style_token, ...)`:
/// normalize CR/FF to LF, keep escapes, replace comments with a space and
/// strings / unquoted `url()` tokens with `""`.
fn blank_style_tokens(style: &str) -> String {
    let bytes = style.as_bytes();
    let mut out = String::with_capacity(style.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\r' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
            } else {
                i += 1;
            }
            out.push('\n');
        } else if b == b'\x0c' {
            out.push('\n');
            i += 1;
        } else if b == b'\\' && i + 1 < bytes.len() {
            out.push('\\');
            i += 1;
            // Copy one full UTF-8 char (normalizing \r\n / \r / \x0c if needed).
            if bytes[i] == b'\r' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    i += 2;
                } else {
                    i += 1;
                }
                out.push('\n');
            } else if bytes[i] == b'\x0c' {
                out.push('\n');
                i += 1;
            } else {
                let ch = style[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
        } else if b == b'"' || b == b'\'' {
            i += 1;
            while i < bytes.len() && bytes[i] != b && !matches!(bytes[i], b'\n' | b'\r' | b'\x0c') {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 1;
                    if bytes[i] == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                        i += 2;
                    } else {
                        let ch = style[i..].chars().next().unwrap();
                        i += ch.len_utf8();
                    }
                } else if bytes[i] == b'\\' {
                    break;
                } else {
                    i += 1;
                }
            }
            if i < bytes.len() && bytes[i] == b {
                i += 1;
            }
            out.push_str("\"\"");
        } else if is_url_token_bytes(style, i) {
            i += 4;
            while i < bytes.len() && bytes[i] != b')' {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 1;
                    let ch = style[i..].chars().next().unwrap();
                    i += ch.len_utf8();
                } else {
                    i += 1;
                }
            }
            i = (i + 1).min(bytes.len());
            out.push_str("\"\"");
        } else if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i < bytes.len() && !(bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/')) {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            out.push(' ');
        } else if b < 0x80 {
            out.push(b as char);
            i += 1;
        } else {
            let ch = style[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn is_url_token_bytes(style: &str, i: usize) -> bool {
    let bytes = style.as_bytes();
    if bytes.len() < i + 4 || !bytes[i..i + 3].eq_ignore_ascii_case(b"url") || bytes[i + 3] != b'('
    {
        return false;
    }
    if i > 0 {
        let prev = style[..i].chars().next_back().unwrap();
        if prev.is_alphanumeric() || prev == '_' || prev == '-' {
            return false;
        }
    }
    let next = bytes[i + 4..]
        .iter()
        .find(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'\x0c'));
    !matches!(next, Some(b'"') | Some(b'\''))
}

#[inline]
fn is_stripped_char(c: char) -> bool {
    matches!(
        c,
        '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{feff}' | '\u{2060}' | '\u{180e}'
    ) || matches!(c as u32, 0x00..=0x08 | 0x0b | 0x0c | 0x0e..=0x1f)
}

fn clean_text_cow(text: &str) -> Cow<'_, str> {
    if text.is_ascii() {
        let needs_clean = text
            .as_bytes()
            .iter()
            .any(|&b| matches!(b, 0x00..=0x08 | 0x0b | 0x0c | 0x0e..=0x1f));
        if !needs_clean {
            return Cow::Borrowed(text);
        }
    } else if !text.chars().any(is_stripped_char) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if !is_stripped_char(c) {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

fn push_escaped_text(text: &str, out: &mut String) {
    let mut last = 0;
    for (i, b) in text.bytes().enumerate() {
        let esc = match b {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            _ => continue,
        };
        out.push_str(&text[last..i]);
        out.push_str(esc);
        last = i + 1;
    }
    out.push_str(&text[last..]);
}

fn push_escaped_attr_single(value: &str, out: &mut String) {
    let mut last = 0;
    for (i, b) in value.bytes().enumerate() {
        if b == b'&' {
            out.push_str(&value[last..i]);
            out.push_str("&amp;");
            last = i + 1;
        }
    }
    out.push_str(&value[last..]);
}

fn push_escaped_attr_double(value: &str, out: &mut String) {
    let mut last = 0;
    for (i, b) in value.bytes().enumerate() {
        let esc = match b {
            b'&' => "&amp;",
            b'"' => "&quot;",
            _ => continue,
        };
        out.push_str(&value[last..i]);
        out.push_str(esc);
        last = i + 1;
    }
    out.push_str(&value[last..]);
}

struct Renderer<'a> {
    dom: &'a Dom,
    root: NodeId,
    dropped: &'a HashSet<NodeId>,
    clean_text: bool,
}

impl Renderer<'_> {
    fn markdownify(&self) -> crate::markdownify::Converter<'_> {
        crate::markdownify::Converter {
            dom: self.dom,
            dropped: self.dropped,
            clean: if self.clean_text {
                &clean_text_cow
            } else {
                &identity_cow
            },
            fragment_root: std::cell::Cell::new(None),
        }
    }

    fn is_dropped(&self, mut id: NodeId) -> bool {
        loop {
            if self.dropped.contains(&id) {
                return true;
            }
            if id == self.root {
                return false;
            }
            match self.dom.parent(id) {
                Some(parent) => id = parent,
                None => return false,
            }
        }
    }

    #[inline]
    fn text_of<'t>(&self, data: &'t str) -> Cow<'t, str> {
        if self.clean_text {
            clean_text_cow(data)
        } else {
            Cow::Borrowed(data)
        }
    }

    /// lxml `tostring(method="html", with_tail=False)` of a sanitised node.
    fn html(&self, id: NodeId) -> String {
        let mut out = String::with_capacity(256);
        self.write(id, &mut out, false);
        let trimmed = out.trim();
        if trimmed.len() == out.len() {
            out
        } else if trimmed.as_ptr() == out.as_ptr() {
            let new_len = trimmed.len();
            out.truncate(new_len);
            out
        } else {
            trimmed.to_owned()
        }
    }

    fn write(&self, id: NodeId, out: &mut String, raw_text: bool) {
        if self.dropped.contains(&id) {
            return;
        }
        let node = self.dom.node(id);
        match node.kind {
            NodeKind::Text => {
                let text = self.text_of(&node.data);
                if raw_text {
                    out.push_str(&text);
                } else {
                    push_escaped_text(&text, out);
                }
            }
            NodeKind::Element => {
                out.push('<');
                out.push_str(&node.tag);
                for (index, (name, value)) in node.attrs.iter().enumerate() {
                    out.push(' ');
                    out.push_str(name);
                    let valueless = index < 64 && node.valueless_attrs & (1 << index) != 0;
                    if valueless || BOOLEAN_ATTRS.iter().any(|b| b.eq_ignore_ascii_case(name)) {
                        continue;
                    }
                    // libxml2's HTML serializer quotes with ' when the value
                    // contains " (and no '), otherwise escapes " as &quot;.
                    if value.contains('"') && !value.contains('\'') {
                        out.push_str("='");
                        push_escaped_attr_single(value, out);
                        out.push('\'');
                    } else {
                        out.push_str("=\"");
                        push_escaped_attr_double(value, out);
                        out.push('"');
                    }
                }
                out.push('>');
                if VOID_TAGS.contains(&node.tag.as_ref()) {
                    return;
                }
                let raw = matches!(node.tag.as_ref(), "script" | "style");
                for &child in self.dom.children(id) {
                    self.write(child, out, raw);
                }
                out.push_str("</");
                out.push_str(&node.tag);
                out.push('>');
            }
            NodeKind::Document => {
                for &child in self.dom.children(id) {
                    self.write(child, out, false);
                }
            }
            NodeKind::Comment | NodeKind::Doctype => {}
        }
    }

    /// `get_all_text(strip=True, ignore_tags=(script, style, noscript, svg,
    /// iframe))` followed by upstream's per-character whitespace collapsing.
    fn text(&self, id: NodeId) -> String {
        let mut raw = String::with_capacity(256);
        self.collect_text(id, &mut raw);
        let mut collapsed = String::with_capacity(raw.len());
        let mut previous = None;
        for c in raw.chars() {
            if matches!(c, '\n' | '\r' | '\t' | ' ') && previous == Some(c) {
                continue;
            }
            collapsed.push(c);
            previous = Some(c);
        }
        collapsed
    }

    /// Text runs directly below `id`. Text nodes separated only by dropped
    /// elements form one run, as lxml merges a dropped element's tail into
    /// the preceding text.
    fn text_runs(&self, id: NodeId, mut visit: impl FnMut(NodeId)) -> Vec<String> {
        let mut runs = Vec::new();
        let mut pending: Option<String> = None;
        for &child in self.dom.children(id) {
            let node = self.dom.node(child);
            if node.kind == NodeKind::Text {
                pending
                    .get_or_insert_with(String::new)
                    .push_str(&self.text_of(&node.data));
            } else if self.dropped.contains(&child) || node.kind != NodeKind::Element {
                continue;
            } else {
                runs.extend(pending.take());
                visit(child);
            }
        }
        runs.extend(pending);
        runs
    }

    fn collect_text(&self, id: NodeId, out: &mut String) {
        let node = self.dom.node(id);
        if self.dropped.contains(&id)
            || (node.kind == NodeKind::Element && TEXT_IGNORED_TAGS.contains(&node.tag.as_ref()))
        {
            return;
        }
        let flush = |pending: &mut Option<Cow<'_, str>>, out: &mut String| {
            if let Some(text) = pending.take() {
                let stripped = text.trim();
                if !stripped.is_empty() {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(stripped);
                }
            }
        };
        let mut pending: Option<Cow<'_, str>> = None;
        for &child in self.dom.children(id) {
            let child_node = self.dom.node(child);
            match child_node.kind {
                NodeKind::Text => {
                    let cleaned = self.text_of(&child_node.data);
                    match &mut pending {
                        None => pending = Some(cleaned),
                        Some(existing) => existing.to_mut().push_str(&cleaned),
                    }
                }
                NodeKind::Element if !self.dropped.contains(&child) => {
                    flush(&mut pending, out);
                    self.collect_text(child, out);
                }
                _ => {}
            }
        }
        flush(&mut pending, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_style_hiding_matches_upstream_rules() {
        for hidden in [
            "display:none",
            "DISPLAY : NONE !important",
            "color:red; visibility:hidden",
            "opacity:0",
            "font-size:0px",
            "max-height: .0em",
            "height:0",
            "width:+0.00%",
        ] {
            assert!(style_hides(hidden), "{hidden}");
        }
        for visible in [
            "opacity:0.95",
            "line-height:0.9",
            "display:block",
            "content:'display:none'",
            "background:url(display:none)",
            "/* display:none */ color:red",
            "font-family:\"a;display:none\"",
            "no/**/ne",
        ] {
            assert!(!style_hides(visible), "{visible}");
        }
    }

    #[test]
    fn main_content_keeps_body_minus_noise_and_hidden_content() {
        let html = "<html><head><title>T</title></head><body><h1>Title</h1>\
            <script>alert(1)</script><p style=\"display:none\">secret</p>\
            <p aria-hidden=\"true\">aria</p><template><p>tpl</p></template>\
            <p>Vis\u{200b}ible<svg><text>x</text></svg> tail</p>\
            <select id=\"c\"><option>Red</option><option>Blue</option></select></body></html>";
        let html_out = convert_content(html, ContentFormat::Html, None, true).unwrap();
        assert_eq!(html_out.len(), 1);
        let out = &html_out[0];
        assert!(
            out.starts_with("<body>") && out.ends_with("</body>"),
            "{out}"
        );
        for gone in [
            "alert", "secret", "aria", "tpl", "\u{200b}", "<svg", "<title>",
        ] {
            assert!(!out.contains(gone), "{gone} in {out}");
        }
        assert!(out.contains("<p>Visible tail</p>"), "{out}");
        let text = convert_content(html, ContentFormat::Text, Some("#c"), true).unwrap();
        assert_eq!(text, vec!["Red\nBlue".to_owned()]);
        let selected = convert_content(html, ContentFormat::Html, Some("p"), true).unwrap();
        assert_eq!(selected, vec!["<p>Visible tail</p>".to_owned()]);
        let full = convert_content(html, ContentFormat::Html, None, false).unwrap();
        assert!(full[0].starts_with("<html>") && full[0].contains("alert(1)"));
        let markdown = convert_content(html, ContentFormat::Markdown, Some("h1"), true).unwrap();
        assert_eq!(markdown, vec!["Title\n=====".to_owned()]);
    }
}
