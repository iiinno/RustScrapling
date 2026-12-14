//! Text-based search: ports of Scrapling's `find_by_text` and
//! `find_by_regex`, plus the `clean_spaces` / `TextHandler.clean` text
//! normalization they (and the adaptive scorer) rely on.

use crate::cache::get_or_compile_regex;
use rustscrapling_dom::{Dom, Node, NodeId, NodeKind};
use std::borrow::Cow;

/// Python `str.strip()` character set: Unicode whitespace plus the C0
/// separators \x1c-\x1f that Python also treats as whitespace.
fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

pub fn py_strip(s: &str) -> &str {
    s.trim_matches(is_py_space)
}

/// Port of Scrapling's `clean_spaces`: tabs become spaces, newlines and
/// carriage returns are deleted, runs of spaces collapse to one.
pub fn clean_spaces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_was_space = false;
    for c in s.chars() {
        match c {
            '\n' | '\r' => {}
            '\t' | ' ' => {
                if !last_was_space {
                    out.push(' ');
                }
                last_was_space = true;
            }
            _ => {
                out.push(c);
                last_was_space = false;
            }
        }
    }
    out
}

/// Port of `TextHandler.clean()`: `clean_spaces` plus stripping.
pub fn clean_text(s: &str) -> String {
    py_strip(&clean_spaces(s)).to_string()
}

/// Elements below `scope` whose own text has non-whitespace content:
/// XPath `.//*[normalize-space(text())]`, the candidate set both
/// find_by_text and find_by_regex use. Implemented as a direct walk
/// (semantics: the element's first text-node child contains a character
/// other than space/tab/CR/LF, which is exactly what normalize-space
/// tests); the stage fixtures assert it agrees with the XPath form.
/// Returns true when `id` has a first text-node child containing at least
/// one non-ASCII-whitespace character (matching XPath `normalize-space(text())`).
/// Used by `walk_targets_with_text` for both `find_by_text` and `find_by_regex`.
/// Direct traversal avoids materializing an intermediate descendants Vec and
/// allows `first_match: true` to stop immediately upon the first hit.
/// Behavior matches the XPath form verified by the stage fixtures.
#[inline]
fn has_non_ws_first_text(nodes: &[Node], node: &Node) -> bool {
    for &c in &node.children {
        let cn = &nodes[c as usize];
        if cn.kind == NodeKind::Text {
            return cn
                .data
                .as_bytes()
                .iter()
                .any(|&b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r'));
        }
    }
    false
}

/// Keep common already-clean ASCII content borrowed rather than allocating
/// two intermediate strings per candidate. Non-ASCII and messy whitespace
/// always take the original Python-compatible normalization path.
#[inline]
fn match_text_view(raw: &str, clean: bool) -> Cow<'_, str> {
    if !clean {
        return Cow::Borrowed(raw);
    }
    let bytes = raw.as_bytes();
    if bytes.is_empty() {
        return Cow::Borrowed(raw);
    }
    if bytes[0].is_ascii_whitespace() || bytes[bytes.len() - 1].is_ascii_whitespace() {
        return Cow::Owned(clean_text(raw));
    }
    let mut prev_space = false;
    for &b in bytes {
        if b >= 0x80 || matches!(b, b'\t' | b'\r' | b'\n' | b'\x0b' | b'\x0c' | 0x1c..=0x1f) {
            return Cow::Owned(clean_text(raw));
        }
        if b == b' ' {
            if prev_space {
                return Cow::Owned(clean_text(raw));
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
    }
    Cow::Borrowed(raw)
}

#[inline]
fn contains_ignore_ascii_case(haystack: &[u8], needle_lower: &[u8]) -> bool {
    let nlen = needle_lower.len();
    if nlen == 0 {
        return true;
    }
    if haystack.len() < nlen {
        return false;
    }
    let first = needle_lower[0];
    let first_upper = first.to_ascii_uppercase();
    let end = haystack.len() - nlen;
    let mut i = 0;
    while i <= end {
        let b = haystack[i];
        if (b == first || b == first_upper)
            && haystack[i..i + nlen].eq_ignore_ascii_case(needle_lower)
        {
            return true;
        }
        i += 1;
    }
    false
}

#[derive(Debug, Clone, Copy)]
pub struct FindByTextOpts {
    pub first_match: bool,
    pub partial: bool,
    pub case_sensitive: bool,
    pub clean_match: bool,
}

impl Default for FindByTextOpts {
    fn default() -> Self {
        FindByTextOpts {
            first_match: true,
            partial: false,
            case_sensitive: false,
            clean_match: true,
        }
    }
}

/// Port of `Selector.find_by_text`. Returns all matches, or just the
/// first when `first_match` is set (Scrapling returns a single Selector
/// in that case; the Vec shape keeps one API for both).
pub fn find_by_text(dom: &Dom, scope: NodeId, text: &str, opts: FindByTextOpts) -> Vec<NodeId> {
    let query: Cow<'_, str> = if opts.case_sensitive {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(text.to_lowercase())
    };
    let mut results = Vec::new();
    let query_str = query.as_ref();
    let query_ascii = query_str.is_ascii();
    walk_targets_with_text(dom, scope, &mut |node| {
        let node_text = match_text_view(dom.text(node).unwrap_or(""), opts.clean_match);
        // Fast-path ASCII case-insensitive exact and partial match without
        // allocating a lowercased copy of `node_text`.
        let hit = if opts.case_sensitive {
            if opts.partial {
                node_text.contains(query_str)
            } else {
                node_text.as_ref() == query_str
            }
        } else if query_ascii && node_text.is_ascii() {
            if opts.partial {
                contains_ignore_ascii_case(node_text.as_bytes(), query_str.as_bytes())
            } else {
                node_text.eq_ignore_ascii_case(query_str)
            }
        } else {
            let lower = node_text.to_lowercase();
            if opts.partial {
                lower.contains(query_str)
            } else {
                lower == query_str
            }
        };
        if hit {
            results.push(node);
            if opts.first_match {
                return std::ops::ControlFlow::Break(());
            }
        }
        std::ops::ControlFlow::Continue(())
    });
    results
}

#[derive(Debug, Clone, Copy)]
pub struct FindByRegexOpts {
    pub first_match: bool,
    pub case_sensitive: bool,
    pub clean_match: bool,
}

impl Default for FindByRegexOpts {
    fn default() -> Self {
        FindByRegexOpts {
            first_match: true,
            case_sensitive: false,
            clean_match: true,
        }
    }
}

/// Port of `Selector.find_by_regex`. The pattern language differs from
/// Python's `re` (no look-around, `(?<name>..)` groups); see
/// docs/COMPAT.md.
pub fn find_by_regex(
    dom: &Dom,
    scope: NodeId,
    pattern: &str,
    opts: FindByRegexOpts,
) -> Result<Vec<NodeId>, regex::Error> {
    let re = get_or_compile_regex(pattern, opts.case_sensitive)?;
    let mut results = Vec::new();
    walk_targets_with_text(dom, scope, &mut |node| {
        let input = match_text_view(dom.text(node).unwrap_or(""), opts.clean_match);
        if re.is_match(&input) {
            results.push(node);
            if opts.first_match {
                return std::ops::ControlFlow::Break(());
            }
        }
        std::ops::ControlFlow::Continue(())
    });
    Ok(results)
}

fn walk_targets_with_text(
    dom: &Dom,
    scope: NodeId,
    visit: &mut impl FnMut(NodeId) -> std::ops::ControlFlow<()>,
) {
    let nodes = &dom.nodes;
    fn rec(
        nodes: &[Node],
        parent: &Node,
        visit: &mut impl FnMut(NodeId) -> std::ops::ControlFlow<()>,
    ) -> std::ops::ControlFlow<()> {
        for &child in &parent.children {
            let node = &nodes[child as usize];
            match node.kind {
                NodeKind::Element => {
                    if !node.children.is_empty() {
                        if has_non_ws_first_text(nodes, node) {
                            visit(child)?;
                        }
                        rec(nodes, node, visit)?;
                    }
                }
                NodeKind::Document if !node.children.is_empty() => {
                    rec(nodes, node, visit)?;
                }
                _ => {}
            }
        }
        std::ops::ControlFlow::Continue(())
    }
    let root = &nodes[scope as usize];
    if !root.children.is_empty() {
        let _ = rec(nodes, root, visit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_semantics() {
        assert_eq!(clean_spaces("a\t\tb\nc\r d  e"), "a bc d e");
        assert_eq!(clean_text("  a \n b  "), "a b");
        assert_eq!(clean_spaces("no change"), "no change");
        // clean_spaces does not strip
        assert_eq!(clean_spaces("  x  "), " x ");
    }

    #[test]
    fn borrowed_fast_path_preserves_python_space_behavior() {
        assert!(matches!(
            match_text_view("Product number 1500 name", true),
            Cow::Borrowed(_)
        ));
        assert_eq!(match_text_view("  a \t b  ", true).as_ref(), "a b");
        assert_eq!(match_text_view("\u{1c}a\u{1f}", true).as_ref(), "a");
        assert_eq!(match_text_view(" 日本語 ", true).as_ref(), "日本語");
    }
}
