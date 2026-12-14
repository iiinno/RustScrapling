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
    xmlAttr, xmlElementType, xmlElementType_XML_CDATA_SECTION_NODE,
    xmlElementType_XML_COMMENT_NODE, xmlElementType_XML_DOCUMENT_TYPE_NODE,
    xmlElementType_XML_DTD_NODE, xmlElementType_XML_ELEMENT_NODE, xmlElementType_XML_TEXT_NODE,
    xmlNode,
};
use libxml::parser::{Parser, ParserOptions};
use std::ffi::CStr;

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

fn parse_bytes(body: &[u8], opts: &CompatOptions) -> Result<Dom, String> {
    let parser = Parser::default_html();
    let options = ParserOptions {
        recover: true,
        no_error: true,
        no_warning: true,
        no_blanks: true,
        huge: opts.huge_tree,
        compact: true,
        encoding: opts.encoding.as_deref(),
        ..Default::default()
    };
    let doc = parser
        .parse_string_with_options(body, options)
        .map_err(|e| format!("libxml2 parse failed: {e:?}"))?;
    let mut dom = Dom::with_capacity((body.len() / 20).max(16));
    unsafe {
        let doc_ptr = doc.doc_ptr() as *mut xmlNode;
        if !doc_ptr.is_null() {
            let mut child = (*doc_ptr).children;
            while !child.is_null() {
                convert(child, dom.root, &mut dom, opts.keep_comments);
                child = (*child).next;
            }
        }
    }
    Ok(dom)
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

unsafe fn convert(node_ptr: *mut xmlNode, parent: NodeId, dom: &mut Dom, keep_comments: bool) {
    let node_type: xmlElementType = (*node_ptr).type_;
    if node_type == xmlElementType_XML_ELEMENT_NODE {
        let tag_cow = cstr_to_cow((*node_ptr).name as *const i8);
        let tag = intern_tag(&tag_cow);
        let (attrs, valueless) = ordered_attrs(node_ptr);
        let id = dom.add_element_owned(parent, tag, attrs, valueless);
        let mut child = (*node_ptr).children;
        while !child.is_null() {
            convert(child, id, dom, keep_comments);
            child = (*child).next;
        }
    } else if node_type == xmlElementType_XML_TEXT_NODE
        || node_type == xmlElementType_XML_CDATA_SECTION_NODE
    {
        let ptr = (*node_ptr).content as *const i8;
        if !ptr.is_null() && *ptr != 0 {
            let content = cstr_to_cow(ptr);
            dom.add_text_cow(parent, content);
        }
    } else if node_type == xmlElementType_XML_COMMENT_NODE {
        if keep_comments {
            let content = cstr_to_cow((*node_ptr).content as *const i8);
            dom.add_comment(parent, &content);
        }
    } else if node_type == xmlElementType_XML_DOCUMENT_TYPE_NODE
        || node_type == xmlElementType_XML_DTD_NODE
    {
        let name = cstr_to_cow((*node_ptr).name as *const i8);
        dom.add_doctype(parent, &name);
    }
    // Other node kinds (processing instructions, entity refs) do not
    // survive into the arena; Scrapling cannot select them either.
}

/// Attributes in document order, read from the libxml2 `xmlAttr` chain.
/// The safe wrapper only exposes attributes as a hash map, which would
/// lose the order that adaptive fingerprints depend on (Plan section 9.2).
#[inline]
unsafe fn ordered_attrs(node_ptr: *mut xmlNode) -> (AttrList, u64) {
    let first_attr: *mut xmlAttr = (*node_ptr).properties;
    if first_attr.is_null() {
        return (AttrList::new(), 0);
    }
    if (*first_attr).next.is_null() {
        let (name, value, is_valueless) = read_xml_attr(first_attr);
        return (vec![(name, value)], u64::from(is_valueless));
    }
    let mut count = 2usize;
    let mut scan = (*(*first_attr).next).next;
    while !scan.is_null() {
        count += 1;
        scan = (*scan).next;
    }
    let mut out = AttrList::with_capacity(count);
    let mut valueless = 0u64;
    let mut attr = first_attr;
    while !attr.is_null() {
        let (name, value, is_valueless) = read_xml_attr(attr);
        if is_valueless && out.len() < 64 {
            valueless |= 1 << out.len();
        }
        out.push((name, value));
        attr = (*attr).next;
    }
    (out, valueless)
}

#[inline]
unsafe fn read_xml_attr(attr: *mut xmlAttr) -> (std::borrow::Cow<'static, str>, DomStr, bool) {
    let name = intern_attr(&cstr_to_cow((*attr).name as *const i8));
    let child = (*attr).children;
    if child.is_null() {
        (name, DomStr::new(), true)
    } else if (*child).next.is_null() {
        (
            name,
            DomStr::from(cstr_to_cow((*child).content as *const i8)),
            false,
        )
    } else {
        let mut v = String::new();
        let mut c = child;
        while !c.is_null() {
            if !(*c).content.is_null() {
                v.push_str(&cstr_to_cow((*c).content as *const i8));
            }
            c = (*c).next;
        }
        (name, DomStr::from_owned(v), false)
    }
}

#[inline]
unsafe fn cstr_to_cow<'a>(ptr: *const i8) -> std::borrow::Cow<'a, str> {
    if ptr.is_null() {
        return std::borrow::Cow::Borrowed("");
    }
    // `c_char` is unsigned (`u8`) on Linux aarch64 and signed (`i8`) on x86_64.
    CStr::from_ptr(ptr.cast::<std::ffi::c_char>()).to_string_lossy()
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
}
