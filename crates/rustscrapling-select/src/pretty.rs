//! lxml's HTML pretty printer: `tostring(element, encoding="utf-8",
//! pretty_print=True, method="html", with_tail=False)`.
//!
//! Scrapling reaches this through `Selector.prettify` and every inherited
//! `Response.prettify` (`scrapling/parser.py`). The printer is a transcript of
//! libxml2's `htmlNodeDumpFormatOutput` with `format = 1`, the copy lxml 6.2
//! bundles (libxml2 2.14.6), because upstream output is whatever that libxml2
//! prints.
//!
//! Three libxml2 details decide the output and none of them are guesses:
//!
//! * The HTML dumper only inserts **newlines**, never indentation. A newline
//!   goes after an opening tag and before a closing tag of a non-inline
//!   element whose children are not text and number more than one, and after
//!   an element whose next sibling is another element. Tags starting with
//!   `p` (`p`, `pre`, `param`, `plaintext`) are exempt from the open/close
//!   newline, exactly like libxml2's `cur->name[0] != 'p'` check. Tags that
//!   are not in libxml2's HTML4 tag table carry no information, so they never
//!   get newlines of their own.
//! * Attribute values are escaped with libxml2's `XML_ESCAPE_HTML |
//!   XML_ESCAPE_ATTR`, which keeps `<!-- ... -->` and `&{...}` sequences
//!   verbatim, leaves `"` alone and then picks the quote character per
//!   `xmlOutputBufferWriteQuotedString` (single quotes when the value holds a
//!   double quote but no single quote). `href`, `action`, `src` and `a@name`
//!   additionally go through `xmlURIEscapeStr`, which percent-encodes bytes
//!   outside unreserved ASCII.
//! * Empty attributes print as a bare name, boolean attributes always do, and
//!   non-boolean attributes with an empty value print as `name=""`.
//!
//! `Selector.prettify` strips the result (upstream `content.strip()`), which
//! only ever removes the trailing newline lxml appends after the serialised
//! node; [`pretty_html`] returns the node without it.

use rustscrapling_dom::{Dom, NodeId, NodeKind};

/// `html40ElementTable` flags from libxml2 2.14.6 `HTMLparser.c`, sorted by
/// tag: `(tag, isinline, empty, saveEndTag)`. `isinline` suppresses the
/// formatting newlines, `empty` marks void elements, `saveEndTag` marks
/// elements whose empty form is written without an end tag.
const TAGS: [(&str, bool, bool, bool); 95] = [
    ("a", true, false, false),
    ("abbr", true, false, false),
    ("acronym", true, false, false),
    ("address", false, false, false),
    ("applet", true, false, false),
    ("area", false, true, true),
    ("b", true, false, false),
    ("base", false, true, true),
    ("basefont", true, true, true),
    ("bdo", true, false, false),
    ("big", true, false, false),
    ("blockquote", false, false, false),
    ("body", false, false, false),
    ("br", true, true, true),
    ("button", true, false, false),
    ("caption", false, false, false),
    ("center", false, false, false),
    ("cite", true, false, false),
    ("code", true, false, false),
    ("col", false, true, true),
    ("colgroup", false, false, false),
    ("dd", false, false, false),
    ("del", true, false, false),
    ("dfn", true, false, false),
    ("dir", false, false, false),
    ("div", false, false, false),
    ("dl", false, false, false),
    ("dt", false, false, false),
    ("em", true, false, false),
    ("embed", true, false, false),
    ("fieldset", false, false, false),
    ("font", true, false, false),
    ("form", false, false, false),
    ("frame", false, true, true),
    ("frameset", false, false, false),
    ("h1", false, false, false),
    ("h2", false, false, false),
    ("h3", false, false, false),
    ("h4", false, false, false),
    ("h5", false, false, false),
    ("h6", false, false, false),
    ("head", false, false, false),
    ("hr", false, true, true),
    ("html", false, false, false),
    ("i", true, false, false),
    ("iframe", true, false, false),
    ("img", true, true, true),
    ("input", true, true, true),
    ("ins", true, false, false),
    ("isindex", false, true, true),
    ("kbd", true, false, false),
    ("label", true, false, false),
    ("legend", false, false, false),
    ("li", false, false, true),
    ("link", false, true, true),
    ("map", true, false, false),
    ("menu", false, false, false),
    ("meta", false, true, true),
    ("noembed", false, false, false),
    ("noframes", false, false, false),
    ("noscript", false, false, false),
    ("object", true, false, false),
    ("ol", false, false, false),
    ("optgroup", false, false, false),
    ("option", false, false, false),
    ("p", false, false, false),
    ("param", false, true, true),
    ("plaintext", false, false, false),
    ("pre", false, false, false),
    ("q", true, false, false),
    ("s", true, false, false),
    ("samp", true, false, false),
    ("script", true, false, false),
    ("select", true, false, false),
    ("small", true, false, false),
    ("span", true, false, false),
    ("strike", true, false, false),
    ("strong", true, false, false),
    ("style", false, false, false),
    ("sub", true, false, false),
    ("sup", true, false, false),
    ("table", false, false, false),
    ("tbody", false, false, false),
    ("td", false, false, false),
    ("textarea", true, false, false),
    ("tfoot", false, false, false),
    ("th", false, false, false),
    ("thead", false, false, false),
    ("title", false, false, false),
    ("tr", false, false, false),
    ("tt", true, false, false),
    ("u", true, false, false),
    ("ul", false, false, false),
    ("var", true, false, false),
    ("xmp", true, false, false),
];

/// libxml2's `htmlBooleanAttrs`: always written without a value.
const BOOLEAN_ATTRS: [&str; 13] = [
    "checked", "compact", "declare", "defer", "disabled", "ismap", "multiple", "nohref",
    "noresize", "noshade", "nowrap", "readonly", "selected",
];

/// Characters `xmlURIEscapeStr` leaves alone in addition to unreserved ASCII.
/// `@` is also kept (the function special-cases it).
const URI_SAFE: &[u8] = b"\"#$%&+,/:;<=>?@[\\]^`{|}";

#[derive(Clone, Copy)]
struct TagInfo {
    inline: bool,
    empty: bool,
    save_end_tag: bool,
}

fn tag_info(tag: &str) -> Option<TagInfo> {
    let mut low = 0usize;
    let mut high = TAGS.len();
    while low < high {
        let middle = (low + high) / 2;
        match TAGS[middle].0.cmp(tag) {
            std::cmp::Ordering::Less => low = middle + 1,
            std::cmp::Ordering::Greater => high = middle,
            std::cmp::Ordering::Equal => {
                let (_, inline, empty, save_end_tag) = TAGS[middle];
                return Some(TagInfo {
                    inline,
                    empty,
                    save_end_tag,
                });
            }
        }
    }
    None
}

fn is_boolean_attr(name: &str) -> bool {
    BOOLEAN_ATTRS
        .iter()
        .any(|candidate| name.eq_ignore_ascii_case(candidate))
}

/// `tostring(element, encoding="utf-8", pretty_print=True, method="html",
/// with_tail=False)` for an element, comment, text or document node.
pub fn pretty_html(dom: &Dom, id: NodeId) -> String {
    let mut out = String::new();
    let parent = dom.parent(id);
    write_node(dom, id, parent, None, &mut out);
    out
}

fn write_node(
    dom: &Dom,
    id: NodeId,
    parent: Option<NodeId>,
    next: Option<NodeId>,
    out: &mut String,
) {
    let node = dom.node(id);
    match node.kind {
        NodeKind::Document => {
            for (index, &child) in node.children.iter().enumerate() {
                let next = node.children.get(index + 1).copied();
                write_node(dom, child, Some(id), next, out);
            }
        }
        NodeKind::Element => {
            let info = tag_info(&node.tag);
            let tag = node.tag.as_str();
            out.push('<');
            out.push_str(tag);
            write_attributes(dom, id, out);
            let children = node.children.as_slice();
            let last_is_text = children
                .last()
                .is_some_and(|&child| dom.node(child).kind == NodeKind::Text);
            let first_is_text = children
                .first()
                .is_some_and(|&child| dom.node(child).kind == NodeKind::Text);
            let kept_open = match info {
                Some(info) if info.empty => {
                    out.push('>');
                    false
                }
                _ if children.is_empty() => {
                    if info.is_some_and(|info| info.save_end_tag) && tag != "html" && tag != "body"
                    {
                        out.push('>');
                    } else {
                        out.push_str("></");
                        out.push_str(tag);
                        out.push('>');
                    }
                    false
                }
                _ => true,
            };
            if !kept_open {
                write_after_element(dom, info, parent, next, out);
                return;
            }
            out.push('>');
            if newline_around(info, tag) && !first_is_text && children.len() > 1 {
                out.push('\n');
            }
            for (index, &child) in children.iter().enumerate() {
                let next = children.get(index + 1).copied();
                write_node(dom, child, Some(id), next, out);
            }
            if newline_around(info, tag) && !last_is_text && children.len() > 1 {
                out.push('\n');
            }
            out.push_str("</");
            out.push_str(tag);
            out.push('>');
            write_after_element(dom, info, parent, next, out);
        }
        NodeKind::Text => {
            let raw = parent.is_some_and(|parent| {
                let tag = dom.node(parent).tag.as_str();
                tag == "script" || tag == "style"
            });
            if raw {
                out.push_str(&node.data);
            } else {
                escape(node.data.as_str(), false, out);
            }
        }
        NodeKind::Comment => {
            out.push_str("<!--");
            out.push_str(&node.data);
            out.push_str("-->");
        }
        NodeKind::Doctype => {
            out.push_str("<!DOCTYPE ");
            out.push_str(&node.data);
            out.push_str(">\n");
        }
    }
}

/// The open/close newline: a non-inline element of the HTML4 table whose tag
/// does not start with `p`.
fn newline_around(info: Option<TagInfo>, tag: &str) -> bool {
    info.is_some_and(|info| !info.inline) && !tag.starts_with('p')
}

/// libxml2 inserts a newline after an element whose next sibling is another
/// element, unless the element is inline, unknown to the HTML4 table or sits
/// inside a tag starting with `p`.
fn write_after_element(
    dom: &Dom,
    info: Option<TagInfo>,
    parent: Option<NodeId>,
    next: Option<NodeId>,
    out: &mut String,
) {
    let Some(info) = info else {
        return;
    };
    if info.inline {
        return;
    }
    let Some(next) = next else {
        return;
    };
    if dom.node(next).kind == NodeKind::Text {
        return;
    }
    let Some(parent) = parent else {
        return;
    };
    let parent_tag = dom.node(parent).tag.as_str();
    if parent_tag.is_empty() || parent_tag.starts_with('p') {
        return;
    }
    out.push('\n');
}

fn write_attributes(dom: &Dom, id: NodeId, out: &mut String) {
    let node = dom.node(id);
    for (index, (name, value)) in node.attrs.iter().enumerate() {
        out.push(' ');
        out.push_str(name);
        let valueless = index < 64 && node.valueless_attrs & (1 << index) != 0;
        if valueless || is_boolean_attr(name) {
            continue;
        }
        let mut escaped = String::with_capacity(value.len());
        escape(value, true, &mut escaped);
        if name.eq_ignore_ascii_case("href")
            || name.eq_ignore_ascii_case("action")
            || name.eq_ignore_ascii_case("src")
            || (name.eq_ignore_ascii_case("name") && node.tag == "a")
        {
            escaped = uri_escape(&escaped);
        }
        out.push('=');
        write_quoted(&escaped, out);
    }
}

/// libxml2's `xmlOutputBufferWriteQuotedString`: pick the quote character that
/// needs no escaping, otherwise escape only `"`.
fn write_quoted(value: &str, out: &mut String) {
    if value.contains('"') {
        if value.contains('\'') {
            out.push('"');
            for character in value.chars() {
                if character == '"' {
                    out.push_str("&quot;");
                } else {
                    out.push(character);
                }
            }
            out.push('"');
        } else {
            out.push('\'');
            out.push_str(value);
            out.push('\'');
        }
    } else {
        out.push('"');
        out.push_str(value);
        out.push('"');
    }
}

/// `xmlEscapeText` with libxml2's HTML flags. `attr` selects
/// `XML_ESCAPE_ATTR`, which keeps `<!-- ... -->` and `&{...}` verbatim and
/// leaves `"` for the quote logic; text escapes the same characters without
/// those exceptions. Neither mode escapes `\r` or other control characters.
fn escape(text: &str, attr: bool, out: &mut String) {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'<' => {
                if attr {
                    if let Some(end) = comment_end(text, index) {
                        out.push_str(&text[index..end]);
                        index = end;
                        continue;
                    }
                }
                out.push_str("&lt;");
                index += 1;
            }
            b'>' => {
                out.push_str("&gt;");
                index += 1;
            }
            b'&' => {
                if attr && bytes.get(index + 1) == Some(&b'{') {
                    if let Some(offset) = text[index + 1..].find('}') {
                        let end = index + 1 + offset + 1;
                        out.push_str(&text[index..end]);
                        index = end;
                        continue;
                    }
                }
                out.push_str("&amp;");
                index += 1;
            }
            _ => {
                let start = index;
                while index < bytes.len() && !matches!(bytes[index], b'<' | b'>' | b'&') {
                    index += 1;
                }
                out.push_str(&text[start..index]);
            }
        }
    }
}

/// The end offset of a `<!-- ... -->` sequence starting at `start`, as
/// libxml2's HTML-attribute exception expects it.
fn comment_end(text: &str, start: usize) -> Option<usize> {
    if !text[start..].starts_with("<!--") {
        return None;
    }
    text[start + 2..]
        .find("-->")
        .map(|offset| start + 2 + offset + 3)
}

/// libxml2's `xmlURIEscapeStr` call for URL attributes, after the leading
/// blanks are skipped: unreserved ASCII, `@` and `URI_SAFE` stay, every other
/// byte is percent-encoded (UTF-8 bytes one by one, uppercase hex).
fn uri_escape(value: &str) -> String {
    let trimmed = value.trim_start_matches(|c| matches!(c, ' ' | '\t' | '\n' | '\r'));
    let mut out = String::with_capacity(trimmed.len());
    for &byte in trimmed.as_bytes() {
        let keep = byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' | b'@'
            )
            || URI_SAFE.contains(&byte);
        if keep {
            out.push(byte as char);
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}
