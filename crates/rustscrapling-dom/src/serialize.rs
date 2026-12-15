//! HTML serialisation matching lxml
//! `tostring(element, encoding="utf-8", method="html", with_tail=False)`.
//!
//! Scrapling's `Selector.html_content`, `Selector.get` and `Selector.getall`
//! return this string. libxml2's HTML dumper writes attributes in document
//! order, prints HTML4 void elements without a closing tag, leaves the
//! content of `script`/`style` unescaped and keeps the tail out of the
//! result.

use crate::{Dom, NodeId, NodeKind};

#[inline]
fn is_void(tag: &str) -> bool {
    let b = tag.as_bytes();
    if b.len() < 2 || b.len() > 8 {
        return false;
    }
    match (b.len(), b[0]) {
        (2, b'b') => b == b"br",
        (2, b'h') => b == b"hr",
        (3, b'c') => b == b"col",
        (3, b'i') => b == b"img",
        (4, b'a') => b == b"area",
        (4, b'b') => b == b"base",
        (4, b'l') => b == b"link",
        (4, b'm') => b == b"meta",
        (5, b'f') => b == b"frame",
        (5, b'i') => b == b"input",
        (5, b'p') => b == b"param",
        (7, b'i') => b == b"isindex",
        (8, b'b') => b == b"basefont",
        _ => false,
    }
}

/// Serialise node `id` as lxml's HTML method does, without its tail.
pub fn outer_html(dom: &Dom, id: NodeId) -> String {
    let cap = if id == dom.root {
        dom.nodes.len().saturating_mul(24)
    } else {
        let node = dom.node(id);
        match node.kind {
            NodeKind::Text | NodeKind::Comment | NodeKind::Doctype => node.data.len() + 16,
            NodeKind::Element => 64 + node.children.len().saturating_mul(32),
            NodeKind::Document => dom.nodes.len().saturating_mul(24),
        }
    };
    let mut out = String::with_capacity(cap);
    write_node(dom, id, &mut out);
    out
}

fn write_node(dom: &Dom, id: NodeId, out: &mut String) {
    let node = dom.node(id);
    match node.kind {
        NodeKind::Document => {
            for &child in &node.children {
                write_node(dom, child, out);
            }
        }
        NodeKind::Element => {
            out.push('<');
            out.push_str(&node.tag);
            for (index, (name, value)) in node.attrs.iter().enumerate() {
                out.push(' ');
                out.push_str(name);
                let minimized = index < 64 && node.valueless_attrs & (1 << index) != 0;
                if !minimized {
                    out.push_str("=\"");
                    escape_attr(value, out);
                    out.push('"');
                }
            }
            out.push('>');
            let raw = node.tag.len() >= 5 && (node.tag == "script" || node.tag == "style");
            if raw {
                for &child in &node.children {
                    write_raw(dom, child, out);
                }
            } else {
                for &child in &node.children {
                    write_node(dom, child, out);
                }
            }
            if !node.children.is_empty() || !is_void(&node.tag) {
                out.push_str("</");
                out.push_str(&node.tag);
                out.push('>');
            }
        }
        NodeKind::Text => escape_text(&node.data, out),
        NodeKind::Comment => {
            out.push_str("<!--");
            out.push_str(&node.data);
            out.push_str("-->");
        }
        NodeKind::Doctype => {
            out.push_str("<!DOCTYPE ");
            out.push_str(&node.data);
            out.push('>');
        }
    }
}

fn write_raw(dom: &Dom, id: NodeId, out: &mut String) {
    let node = dom.node(id);
    match node.kind {
        NodeKind::Text => out.push_str(&node.data),
        _ => write_node(dom, id, out),
    }
}

/// Lookup table for bytes requiring HTML text escaping (`&`, `<`, `>`).
const ESCAPE_TEXT_LUT: [u8; 256] = {
    let mut t = [0u8; 256];
    t[b'&' as usize] = 1;
    t[b'<' as usize] = 2;
    t[b'>' as usize] = 3;
    t
};

/// Lookup table for bytes requiring HTML attribute escaping (`&`, `<`, `>`, `"`).
const ESCAPE_ATTR_LUT: [u8; 256] = {
    let mut t = [0u8; 256];
    t[b'&' as usize] = 1;
    t[b'<' as usize] = 2;
    t[b'>' as usize] = 3;
    t[b'"' as usize] = 4;
    t
};

#[inline]
fn escape_text(text: &str, out: &mut String) {
    let bytes = text.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let kind = ESCAPE_TEXT_LUT[bytes[i] as usize];
        if kind != 0 {
            if start < i {
                out.push_str(&text[start..i]);
            }
            let replacement = match kind {
                1 => "&amp;",
                2 => "&lt;",
                _ => "&gt;",
            };
            out.push_str(replacement);
            start = i + 1;
        }
        i += 1;
    }
    if start < bytes.len() {
        out.push_str(&text[start..]);
    }
}

#[inline]
fn escape_attr(value: &str, out: &mut String) {
    let bytes = value.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let kind = ESCAPE_ATTR_LUT[bytes[i] as usize];
        if kind != 0 {
            if start < i {
                out.push_str(&value[start..i]);
            }
            let replacement = match kind {
                1 => "&amp;",
                2 => "&lt;",
                3 => "&gt;",
                _ => "&quot;",
            };
            out.push_str(replacement);
            start = i + 1;
        }
        i += 1;
    }
    if start < bytes.len() {
        out.push_str(&value[start..]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::libxml_backend::{parse_html, CompatOptions};

    #[test]
    fn outer_html_escapes_text_attrs_utf8_and_void_elements() {
        let html = "<html><body><div data-q=\"a&quot;b&lt;c&gt;&amp;\" hidden>日本語 &amp; &lt;tag&gt;<br><script>if (a < b && c > d) {}</script></div></body></html>";
        let dom = parse_html(html, &CompatOptions::default()).unwrap();
        let div = dom
            .descendants_or_self(dom.root)
            .into_iter()
            .find(|&n| dom.node(n).tag == "div")
            .unwrap();
        assert_eq!(
            outer_html(&dom, div),
            "<div data-q=\"a&quot;b&lt;c&gt;&amp;\" hidden>日本語 &amp; &lt;tag&gt;<br><script>if (a < b && c > d) {}</script></div>"
        );
    }
}
