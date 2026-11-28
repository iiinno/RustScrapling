//! HTML serialisation matching lxml
//! `tostring(element, encoding="utf-8", method="html", with_tail=False)`.
//!
//! Scrapling's `Selector.html_content`, `Selector.get` and `Selector.getall`
//! return this string. libxml2's HTML dumper writes attributes in document
//! order, prints HTML4 void elements without a closing tag, leaves the
//! content of `script`/`style` unescaped and keeps the tail out of the
//! result.

use crate::{Dom, NodeId, NodeKind};

/// HTML4 void elements, the list libxml2's HTML dumper prints without an end
/// tag.
const VOID_ELEMENTS: [&str; 13] = [
    "area", "base", "basefont", "br", "col", "frame", "hr", "img", "input", "isindex", "link",
    "meta", "param",
];

fn is_void(tag: &str) -> bool {
    VOID_ELEMENTS.contains(&tag)
}

/// Serialise node `id` as lxml's HTML method does, without its tail.
pub fn outer_html(dom: &Dom, id: NodeId) -> String {
    let mut out = String::new();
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
            let raw = node.tag == "script" || node.tag == "style";
            for &child in &node.children {
                if raw {
                    write_raw(dom, child, out);
                } else {
                    write_node(dom, child, out);
                }
            }
            if !is_void(&node.tag) {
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

fn escape_text(text: &str, out: &mut String) {
    for character in text.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(character),
        }
    }
}

fn escape_attr(value: &str, out: &mut String) {
    for character in value.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(character),
        }
    }
}
