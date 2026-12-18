//! Compat-mode parser: libxml2 (the same engine and version as the
//! lxml copy bundled with the oracle) building the arena DOM.
//!
//! Parser options mirror Scrapling's `parser.py` `Selector.__init__`:
//! `recover=True, remove_blank_text=True, remove_comments=(not keep_comments),
//! encoding=encoding, huge_tree=huge_tree, compact=True, default_doctype=True`,
//! with the upstream signature defaults (`keep_comments=False`,
//! `huge_tree=True`, `encoding="utf-8"`). `parse_selector_content` reproduces
//! the constructor-level content handling on top: NUL bytes are removed, a
//! `str` content is stripped and always parsed as UTF-8, and a `bytes`
//! content is handed to libxml2 with the encoding label unchanged.
//!
//! The tree walk uses the raw libxml2 structures through the `libxml`
//! crate's public bindings. The safe wrapper allocates a vector and
//! strings for every node, which roughly doubled the parse time on the
//! Appendix-A page; the raw walk keeps the whole parse inside the
//! stage-1 budget.

use crate::{intern_attr, intern_tag, AttrList, Dom, DomStr, NodeId};
use libxml::bindings::{
    htmlCreateMemoryParserCtxt, htmlCtxtUseOptions, htmlFreeParserCtxt, htmlParseDocument,
    htmlParserOption_HTML_PARSE_COMPACT, htmlParserOption_HTML_PARSE_IGNORE_ENC,
    htmlParserOption_HTML_PARSE_NOBLANKS, htmlParserOption_HTML_PARSE_NOERROR,
    htmlParserOption_HTML_PARSE_NOWARNING, htmlParserOption_HTML_PARSE_RECOVER, xmlChar,
    xmlCharEncoding_XML_CHAR_ENCODING_UTF8, xmlFindCharEncodingHandler, xmlInitParser,
    xmlParserOption_XML_PARSE_HUGE, xmlSAXHandler, xmlSwitchEncoding, xmlSwitchToEncoding,
};
use std::borrow::Cow;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::sync::Once;

/// HTML4 named entity lookup, also used by Python's `html.entities.name2codepoint`.
pub fn html_entity_codepoint(name: &str) -> Option<u32> {
    // Python's HTML4 name2codepoint table omits the XML-only apostrophe entity.
    if name == "apos" {
        return None;
    }
    let bytes = name.as_bytes();
    if bytes.contains(&0) {
        return None;
    }
    if bytes.len() < 64 {
        let mut buf = [0u8; 64];
        buf[..bytes.len()].copy_from_slice(bytes);
        // libxml2 owns the immutable entity table; the returned pointer is never freed here.
        unsafe {
            let entity = libxml::bindings::htmlEntityLookup(buf.as_ptr());
            if entity.is_null() {
                None
            } else {
                Some((*entity).value as u32)
            }
        }
    } else {
        let cname = std::ffi::CString::new(name).ok()?;
        unsafe {
            let entity = libxml::bindings::htmlEntityLookup(cname.as_ptr().cast());
            if entity.is_null() {
                None
            } else {
                Some((*entity).value as u32)
            }
        }
    }
}

/// The parser options of upstream `Selector.__init__` (`parser.py`).
///
/// The defaults mirror the upstream signature: comments dropped,
/// `huge_tree=True`, encoding `"utf-8"`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompatOptions {
    pub keep_comments: bool,
    /// Upstream `huge_tree=True` by default, which lifts libxml2's resource
    /// limits (parse depth, text node length) "to protect from possible
    /// memory exhaustion". `huge_tree=False` re-enables them, so a recovered
    /// parse of a document beyond the limits comes back truncated.
    pub huge_tree: bool,
    /// The encoding label upstream hands to `lxml.etree.HTMLParser` for
    /// `bytes` content, `"utf-8"` by default. libxml2 applies its own rules
    /// to the label (BOM detection, meta charset, iconv). `None` is upstream
    /// `encoding=None`: libxml2 auto-detects.
    pub encoding: Option<String>,
}

impl Default for CompatOptions {
    fn default() -> Self {
        Self {
            keep_comments: false,
            huge_tree: true,
            encoding: Some("utf-8".to_owned()),
        }
    }
}

impl CompatOptions {
    /// Override the encoding label, keeping the other options.
    pub fn with_encoding(mut self, encoding: Option<String>) -> Self {
        self.encoding = encoding;
        self
    }

    /// Override `huge_tree`, keeping the other options.
    pub fn with_huge_tree(mut self, huge_tree: bool) -> Self {
        self.huge_tree = huge_tree;
        self
    }
}

/// The `content` argument of upstream `Selector.__init__`: `str | bytes`.
///
/// The two kinds differ upstream in how they reach the parser, so they stay
/// distinct instead of collapsing into one byte string:
///
/// * a `str` is stripped and always parsed as UTF-8; the `encoding` label
///   does not apply (verified against the pinned oracle: a `str` content
///   with `encoding="ascii"`, `"cp1252"` or `"utf-16"` still parses its
///   non-ASCII text correctly);
/// * `bytes` go to libxml2 unchanged (except NUL removal) with the encoding
///   label, which decides BOM handling, meta charset and decoding.
#[derive(Clone, Copy, Debug)]
pub enum SelectorContent<'a> {
    Text(&'a str),
    Bytes(&'a [u8]),
}

impl<'a> From<&'a str> for SelectorContent<'a> {
    fn from(value: &'a str) -> Self {
        Self::Text(value)
    }
}

impl<'a> From<&'a [u8]> for SelectorContent<'a> {
    fn from(value: &'a [u8]) -> Self {
        Self::Bytes(value)
    }
}

/// The failures of the upstream `Selector.__init__` content path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SelectorInitError {
    /// Upstream raises `LookupError` before parsing when the encoding label
    /// is not a known codec (`unknown encoding: '...'`).
    UnknownEncoding(String),
    /// libxml2 could not produce a document even with recovery on.
    Parse(String),
}

impl std::fmt::Display for SelectorInitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownEncoding(label) => write!(f, "unknown encoding: '{label}'"),
            Self::Parse(message) => write!(f, "libxml2 parse failed: {message}"),
        }
    }
}

impl std::error::Error for SelectorInitError {}

/// Parse content the way upstream `Selector(content, encoding=..., huge_tree=...)`
/// does, including the constructor-level preprocessing (`parser.py`):
///
/// * a `str` content is stripped, its NUL bytes removed, and an empty result
///   parses `<html/>`; the encoding label is ignored and the text is parsed
///   as UTF-8;
/// * a `bytes` content has its NUL bytes removed, and an empty result parses
///   `<html/>`; the encoding label goes to libxml2, and an unknown label is
///   the `SelectorInitError::UnknownEncoding` analog of upstream
///   `LookupError` instead of a silent fallback;
/// * `huge_tree` selects between the upstream default (limits lifted) and
///   libxml2's resource limits, as `HTMLParser(huge_tree=False)` does.
///
/// The `root=None and content=None` upstream `ValueError` has no Rust
/// representation: [`SelectorContent`] makes an absent content
/// unrepresentable.
pub fn parse_selector_content(
    content: SelectorContent<'_>,
    opts: &CompatOptions,
) -> Result<Dom, SelectorInitError> {
    match content {
        SelectorContent::Text(text) => {
            // `content.strip().replace("\x00", "") or "<html/>"`, then lxml
            // always parses a `str` as UTF-8 whatever the `encoding` label is.
            let stripped = py_strip(text);
            let cleaned = remove_nul_bytes(stripped.as_bytes());
            let body: &[u8] = if cleaned.is_empty() {
                b"<html/>"
            } else {
                &cleaned
            };
            if opts.encoding.as_deref() == Some("utf-8") {
                parse_bytes(body, opts).map_err(SelectorInitError::Parse)
            } else {
                let options = opts.clone().with_encoding(Some("utf-8".to_owned()));
                parse_bytes(body, &options).map_err(SelectorInitError::Parse)
            }
        }
        SelectorContent::Bytes(bytes) => {
            // An empty label is falsy upstream: `HTMLParser(encoding="")`
            // parses like `encoding=None`, so it is not a lookup error.
            let label = opts
                .encoding
                .as_deref()
                .filter(|label| !label.trim().is_empty());
            if let Some(label) = label {
                validate_encoding_label(label)?;
            }
            if label == opts.encoding.as_deref() {
                parse_html_bytes(bytes, opts).map_err(SelectorInitError::Parse)
            } else {
                parse_html_bytes(bytes, &opts.clone().with_encoding(label.map(str::to_owned)))
                    .map_err(SelectorInitError::Parse)
            }
        }
    }
}

/// Parse raw `bytes` the way upstream hands `bytes` content to the parser:
/// NUL bytes removed, empty input replaced by `<html/>`, encoding label and
/// `huge_tree` passed through to libxml2.
pub fn parse_html_bytes(input: &[u8], opts: &CompatOptions) -> Result<Dom, String> {
    let cleaned = remove_nul_bytes(input);
    let body: &[u8] = if cleaned.is_empty() {
        b"<html/>"
    } else {
        &cleaned
    };
    parse_bytes(body, opts)
}

/// Byte-level NUL removal, shared by the `str` and `bytes` paths. The common
/// case (no NUL present) avoids copying the input entirely.
fn remove_nul_bytes(input: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    if input.contains(&0) {
        std::borrow::Cow::Owned(input.iter().copied().filter(|byte| *byte != 0).collect())
    } else {
        std::borrow::Cow::Borrowed(input)
    }
}

static LIBXML_INIT: Once = Once::new();

struct SaxState {
    dom: Dom,
    /// `(node_id, self_drops_blanks, last_child_drops_blanks)` mirroring
    /// libxml2's `areBlanks()` under `HTML_PARSE_NOBLANKS`.
    stack: Vec<(NodeId, bool, bool)>,
    max_depth: usize,
    skipped_depth: usize,
}

#[inline]
fn tag_drops_blanks(tag: &str) -> bool {
    // Exact set of HTML4 elements for which libxml2's `areBlanks()` keeps
    // whitespace-only text nodes under `HTML_PARSE_NOBLANKS`. All other tags
    // (void elements, containers, `sub`/`sup`/`fieldset`/`textarea`/`title`/
    // `option`, and HTML5 elements absent from libxml2's HTML4 table) drop them.
    !matches!(
        tag,
        "a" | "abbr"
            | "acronym"
            | "address"
            | "applet"
            | "b"
            | "bdo"
            | "big"
            | "blockquote"
            | "body"
            | "button"
            | "caption"
            | "center"
            | "cite"
            | "code"
            | "dd"
            | "del"
            | "dfn"
            | "div"
            | "dt"
            | "em"
            | "font"
            | "form"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "i"
            | "iframe"
            | "ins"
            | "kbd"
            | "label"
            | "legend"
            | "li"
            | "noframes"
            | "noscript"
            | "object"
            | "p"
            | "pre"
            | "q"
            | "s"
            | "samp"
            | "small"
            | "span"
            | "strike"
            | "strong"
            | "td"
            | "th"
            | "tt"
            | "u"
            | "var"
    )
}

#[inline]
fn is_xml_blank(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .all(|&b| b == b' ' || b == b'\t' || b == b'\n' || b == b'\r')
}

unsafe extern "C" fn sax_internal_subset(
    ctx: *mut c_void,
    name: *const xmlChar,
    _external_id: *const xmlChar,
    _system_id: *const xmlChar,
) {
    if name.is_null() {
        return;
    }
    let state = &mut *(ctx as *mut SaxState);
    let name_str = cstr_to_cow(name.cast::<c_char>());
    state.dom.add_doctype(state.dom.root, &name_str);
}

unsafe extern "C" fn sax_start_element(
    ctx: *mut c_void,
    name: *const xmlChar,
    atts: *mut *const xmlChar,
) {
    let state = &mut *(ctx as *mut SaxState);
    if state.skipped_depth > 0 || state.stack.len() >= state.max_depth {
        state.skipped_depth += 1;
        return;
    }
    let parent = state.stack.last().map_or(state.dom.root, |&(id, _, _)| id);
    let tag_cow = cstr_to_cow(name.cast::<c_char>());
    let tag = intern_tag(&tag_cow);
    let self_drops = tag_drops_blanks(tag.as_ref());
    let (attrs, valueless) = parse_sax_attrs(atts);
    let id = state.dom.add_element_owned(parent, tag, attrs, valueless);
    state.stack.push((id, self_drops, self_drops));
}

unsafe extern "C" fn sax_end_element(ctx: *mut c_void, _name: *const xmlChar) {
    let state = &mut *(ctx as *mut SaxState);
    if state.skipped_depth > 0 {
        state.skipped_depth -= 1;
        return;
    }
    if state.stack.len() > 1 {
        let (_, child_drops, _) = state.stack.pop().unwrap();
        if let Some(parent_entry) = state.stack.last_mut() {
            parent_entry.2 = child_drops;
        }
    }
}

unsafe extern "C" fn sax_characters(ctx: *mut c_void, ch: *const xmlChar, len: c_int) {
    if ch.is_null() || len <= 0 {
        return;
    }
    let state = &mut *(ctx as *mut SaxState);
    if state.skipped_depth > 0 {
        return;
    }
    let (parent, drop_blanks) = state
        .stack
        .last()
        .map_or((state.dom.root, true), |&(id, _, last_drops)| {
            (id, last_drops)
        });
    let bytes = std::slice::from_raw_parts(ch, len as usize);
    if drop_blanks && is_xml_blank(bytes) {
        return;
    }
    if let Some(top) = state.stack.last_mut() {
        top.2 = false;
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => {
            state.dom.add_text(parent, s);
        }
        Err(_) => {
            let s = String::from_utf8_lossy(bytes);
            state.dom.add_text_cow(parent, s);
        }
    }
}

unsafe extern "C" fn sax_comment(ctx: *mut c_void, value: *const xmlChar) {
    if value.is_null() {
        return;
    }
    let state = &mut *(ctx as *mut SaxState);
    if state.skipped_depth > 0 {
        return;
    }
    let parent = state.stack.last().map_or(state.dom.root, |&(id, _, _)| id);
    if let Some(top) = state.stack.last_mut() {
        top.2 = false;
    }
    let content = cstr_to_cow(value.cast::<c_char>());
    state.dom.add_comment(parent, &content);
}

#[inline]
unsafe fn parse_sax_attrs(atts: *mut *const xmlChar) -> (AttrList, u64) {
    if atts.is_null() || (*atts).is_null() {
        return (AttrList::new(), 0);
    }
    // Single-attribute fast path (very common in HTML).
    let second_key = *atts.add(2);
    if second_key.is_null() {
        let k = intern_attr(&cstr_to_cow((*atts).cast::<c_char>()));
        let v_ptr = *atts.add(1);
        if v_ptr.is_null() {
            return (vec![(k, DomStr::new())], 1);
        }
        return (
            vec![(k, DomStr::from(cstr_to_cow(v_ptr.cast::<c_char>())))],
            0,
        );
    }
    let mut count = 2usize;
    let mut scan = atts.add(4);
    while !(*scan).is_null() {
        count += 1;
        scan = scan.add(2);
    }
    let mut out = AttrList::with_capacity(count);
    let mut valueless = 0u64;
    let mut cur = atts;
    while !(*cur).is_null() {
        let k = intern_attr(&cstr_to_cow((*cur).cast::<c_char>()));
        let v_ptr = *cur.add(1);
        cur = cur.add(2);
        // libxml2 DOM keeps the first attribute when duplicates occur.
        if out.iter().any(|(ek, _)| *ek == k) {
            continue;
        }
        let v = if v_ptr.is_null() {
            if out.len() < 64 {
                valueless |= 1 << out.len();
            }
            DomStr::new()
        } else {
            DomStr::from(cstr_to_cow(v_ptr.cast::<c_char>()))
        };
        out.push((k, v));
    }
    (out, valueless)
}

fn parse_bytes(body: &[u8], opts: &CompatOptions) -> Result<Dom, String> {
    LIBXML_INIT.call_once(|| unsafe {
        xmlInitParser();
    });
    let is_utf8 = opts
        .encoding
        .as_deref()
        .is_some_and(|enc| enc.eq_ignore_ascii_case("utf-8") || enc.eq_ignore_ascii_case("utf8"));
    // libxml2 2.9 reads undecodable bytes as Latin-1 where newer versions emit
    // U+FFFD, so replace them before parsing.
    let body: Cow<'_, [u8]> = match is_utf8.then(|| String::from_utf8_lossy(body)) {
        Some(Cow::Owned(replaced)) => Cow::Owned(replaced.into_bytes()),
        _ => Cow::Borrowed(body),
    };
    let len = c_int::try_from(body.len())
        .map_err(|_| "libxml2 parse failed: input exceeds c_int::MAX".to_owned())?;

    let mut sax: xmlSAXHandler = unsafe { std::mem::zeroed() };
    sax.initialized = 1;
    sax.internalSubset = Some(sax_internal_subset);
    sax.startElement = Some(sax_start_element);
    sax.endElement = Some(sax_end_element);
    sax.characters = Some(sax_characters);
    sax.cdataBlock = Some(sax_characters);
    if opts.keep_comments {
        sax.comment = Some(sax_comment);
    }

    let dom = Dom::with_capacity((body.len() / 24).max(16));
    let root = dom.root;
    let mut stack = Vec::with_capacity(64);
    stack.push((root, true, true));
    let mut state = SaxState {
        dom,
        stack,
        max_depth: if opts.huge_tree { usize::MAX } else { 256 },
        skipped_depth: 0,
    };

    let mut flags = (htmlParserOption_HTML_PARSE_RECOVER
        | htmlParserOption_HTML_PARSE_NOERROR
        | htmlParserOption_HTML_PARSE_NOWARNING
        | htmlParserOption_HTML_PARSE_NOBLANKS
        | htmlParserOption_HTML_PARSE_COMPACT) as c_int;
    if opts.huge_tree {
        flags |= xmlParserOption_XML_PARSE_HUGE as c_int;
    }
    if opts.encoding.is_some() {
        // libxml2 2.9 lets `<meta charset>` override the encoding switched to
        // below; newer versions already give the explicit one precedence.
        flags |= htmlParserOption_HTML_PARSE_IGNORE_ENC as c_int;
    }

    unsafe {
        let ctxt = htmlCreateMemoryParserCtxt(body.as_ptr().cast::<c_char>(), len);
        if ctxt.is_null() {
            return Err("libxml2 parse failed: failed to create parser context".to_owned());
        }
        let orig_sax = (*ctxt).sax;
        let orig_user_data = (*ctxt).userData;
        (*ctxt).sax = &mut sax;
        (*ctxt).userData = (&mut state as *mut SaxState).cast::<c_void>();

        htmlCtxtUseOptions(ctxt, flags);

        if let Some(enc) = opts.encoding.as_deref() {
            if is_utf8 {
                xmlSwitchEncoding(ctxt, xmlCharEncoding_XML_CHAR_ENCODING_UTF8);
            } else if let Ok(c_enc) = CString::new(enc) {
                let handler = xmlFindCharEncodingHandler(c_enc.as_ptr());
                if !handler.is_null() {
                    xmlSwitchToEncoding(ctxt, handler);
                }
            }
        }

        htmlParseDocument(ctxt);

        (*ctxt).sax = orig_sax;
        (*ctxt).userData = orig_user_data;
        htmlFreeParserCtxt(ctxt);
    }

    Ok(state.dom)
}

/// Python `str.strip()`: Unicode whitespace plus the C0 file/group/record/
/// unit separators, which Python's `str.isspace()` also counts as space.
fn py_strip(value: &str) -> &str {
    value.trim_matches(|character: char| {
        character.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&character)
    })
}

/// Validate an encoding label the way the pinned upstream does before
/// parsing: lxml looks the name up in Python's codec registry and raises
/// `LookupError` for unknown names, so an unparseable label is an error,
/// never a silent fallback. Labels are compared after Python-style
/// normalization (lowercase, underscores for hyphens); the WHATWG label set
/// (`encoding_rs`) approximates the codecs the oracle's libxml2 accepts.
/// A label Python accepts but WHATWG does not (e.g. `cp932`) is a known
/// divergence and surfaces as [`SelectorInitError::UnknownEncoding`].
fn validate_encoding_label(label: &str) -> Result<(), SelectorInitError> {
    let trimmed = label.trim().as_bytes();
    if trimmed.len() <= 64 {
        let mut buf = [0u8; 64];
        for (dst, &src) in buf.iter_mut().zip(trimmed) {
            *dst = if src == b'_' {
                b'-'
            } else {
                src.to_ascii_lowercase()
            };
        }
        if encoding_rs::Encoding::for_label(&buf[..trimmed.len()]).is_none() {
            return Err(SelectorInitError::UnknownEncoding(label.to_owned()));
        }
        return Ok(());
    }
    let normalized = label.trim().to_ascii_lowercase().replace('_', "-");
    if encoding_rs::Encoding::for_label(normalized.as_bytes()).is_none() {
        return Err(SelectorInitError::UnknownEncoding(label.to_owned()));
    }
    Ok(())
}

pub fn parse_html(input: &str, opts: &CompatOptions) -> Result<Dom, String> {
    parse_bytes(&remove_nul_bytes(input.as_bytes()), opts)
}

#[inline]
unsafe fn cstr_to_cow<'a>(ptr: *const c_char) -> Cow<'a, str> {
    if ptr.is_null() {
        return Cow::Borrowed("");
    }
    CStr::from_ptr(ptr).to_string_lossy()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NodeKind;

    #[test]
    fn parses_like_lxml() {
        let html = "<html><body><div id='a'>hi<span>there</span> tail</div></body></html>";
        let dom = parse_html(html, &CompatOptions::default()).unwrap();
        let root = dom.document_element().unwrap();
        assert_eq!(dom.node(root).tag, "html");
        let divs: Vec<NodeId> = dom
            .descendants_or_self(dom.root)
            .into_iter()
            .filter(|&n| dom.node(n).tag == "div")
            .collect();
        assert_eq!(divs.len(), 1);
        assert_eq!(dom.attr(divs[0], "id"), Some("a"));
        assert_eq!(dom.text(divs[0]), Some("hi"));
        let spans: Vec<NodeId> = dom
            .descendants_or_self(dom.root)
            .into_iter()
            .filter(|&n| dom.node(n).tag == "span")
            .collect();
        assert_eq!(dom.tail(spans[0]), Some(" tail"));
    }

    #[test]
    fn no_implied_tbody_in_compat_mode() {
        // Verified against the oracle (Scrapling/lxml) on 2026-11-02:
        // css('tbody') finds 0 elements for this input, css('tr') finds 1.
        // libxml2's HTML parser does not insert tbody; html5ever does.
        // This is a classified default-vs-compat difference (docs/COMPAT.md).
        let html = "<html><body><table><tr><td>1</td></tr></table></body></html>";
        let dom = parse_html(html, &CompatOptions::default()).unwrap();
        let tags: Vec<String> = dom
            .descendants_or_self(dom.root)
            .into_iter()
            .filter(|&n| dom.node(n).is_element())
            .map(|n| dom.node(n).tag.to_string())
            .collect();
        assert!(!tags.iter().any(|t| t == "tbody"), "tags: {:?}", tags);
        assert!(tags.iter().any(|t| t == "tr"), "tags: {:?}", tags);
    }

    #[test]
    fn whitespace_text_nodes_are_kept_like_lxml() {
        // Scrapling passes remove_blank_text=True to lxml, but libxml2's
        // HTML parser still keeps whitespace text nodes. Verified against
        // the oracle via fixtures/stage1.json (div.container::text returns
        // whitespace strings). The arena must keep them too.
        let html = "<html><body><div class=\"container\">\n  <p>First</p>\n  <p>Second</p>\n</div></body></html>";
        let dom = parse_html(html, &CompatOptions::default()).unwrap();
        let texts: Vec<String> = dom
            .nodes
            .iter()
            .filter(|n| n.kind == NodeKind::Text)
            .map(|n| n.data.to_string())
            .collect();
        assert_eq!(texts, vec!["\n  ", "First", "\n  ", "Second", "\n"]);
    }

    #[test]
    fn attribute_order_is_document_order() {
        let html = "<html><body><div z='1' a='2' m='3'>x</div></body></html>";
        let dom = parse_html(html, &CompatOptions::default()).unwrap();
        let div = dom
            .descendants_or_self(dom.root)
            .into_iter()
            .find(|&n| dom.node(n).tag == "div")
            .unwrap();
        let names: Vec<&str> = dom
            .node(div)
            .attrs
            .iter()
            .map(|(k, _)| k.as_ref())
            .collect();
        assert_eq!(names, vec!["z", "a", "m"]);
    }

    #[test]
    fn sax_preserves_valueless_dedups_attrs_and_respects_keep_comments() {
        let html = "<!DOCTYPE html><html><body><!-- c1 --><button class=\"a\" class=\"b\" disabled hidden>Go</button></body></html>";
        let dom = parse_html(html, &CompatOptions::default()).unwrap();
        assert!(!dom.nodes.iter().any(|n| n.kind == NodeKind::Comment));
        assert!(dom
            .nodes
            .iter()
            .any(|n| n.kind == NodeKind::Doctype && n.data == "html"));
        let btn = dom
            .descendants_or_self(dom.root)
            .into_iter()
            .find(|&n| dom.node(n).tag == "button")
            .unwrap();
        assert_eq!(dom.attr(btn, "class"), Some("a"));
        assert_eq!(dom.node(btn).attrs.len(), 3);
        assert_eq!(dom.node(btn).valueless_attrs, (1 << 1) | (1 << 2));

        let dom_comments = parse_html(
            html,
            &CompatOptions {
                keep_comments: true,
                ..CompatOptions::default()
            },
        )
        .unwrap();
        assert!(dom_comments
            .nodes
            .iter()
            .any(|n| n.kind == NodeKind::Comment && n.data == " c1 "));
    }
}
