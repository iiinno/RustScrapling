//! Rust port of python-markdownify 1.2.3 (`MarkdownConverter` with default
//! options), which pinned Scrapling v0.5 uses for every Markdown output.
//!
//! Original: https://github.com/matthewwithanm/python-markdownify
//! Copyright 2012-2018 Matthew Tretter, MIT License
//! (licenses/markdownify-MIT.txt). Ported to operate on RustScrapling's
//! arena DOM instead of a BeautifulSoup tree: text nodes separated only by
//! dropped elements are merged, exactly as re-parsing lxml's serialized
//! output would merge them.
//!
//! Defaults reproduced: autolinks, bullets `*+-`, underlined h1/h2,
//! `escape_asterisks`/`escape_underscores` without `escape_misc`,
//! two-space line breaks, `strip_document`/`strip_pre` = strip, `**`/`*`
//! emphasis, empty sub/sup markers, no table header inference, no wrap.

use std::borrow::Cow;
use std::collections::HashSet;

use rustscrapling_dom::{Dom, NodeId, NodeKind};

/// One child in the virtual (post-drop) tree.
#[derive(Clone, Debug)]
enum Item<'a> {
    Text(Cow<'a, str>),
    Element(NodeId),
}

/// Bitset of ancestor tag properties consulted during conversion, replacing
/// per-element `HashSet<String>` clones.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AncestorFlags(u8);

impl AncestorFlags {
    const IN_PRE: u8 = 1 << 0;
    const INLINE: u8 = 1 << 1;
    const NOFORMAT: u8 = 1 << 2;
    const IN_LI: u8 = 1 << 3;

    #[inline]
    fn in_pre(self) -> bool {
        self.0 & Self::IN_PRE != 0
    }

    #[inline]
    fn inline(self) -> bool {
        self.0 & Self::INLINE != 0
    }

    #[inline]
    fn noformat(self) -> bool {
        self.0 & Self::NOFORMAT != 0
    }

    #[inline]
    fn in_li(self) -> bool {
        self.0 & Self::IN_LI != 0
    }

    #[inline]
    fn with_tag(mut self, tag: &str) -> Self {
        if tag == "pre" {
            self.0 |= Self::IN_PRE;
        }
        if tag == "li" {
            self.0 |= Self::IN_LI;
        }
        if heading_level(tag).is_some() || tag == "td" || tag == "th" {
            self.0 |= Self::INLINE;
        }
        if matches!(tag, "pre" | "code" | "kbd" | "samp") {
            self.0 |= Self::NOFORMAT;
        }
        self
    }
}

pub(crate) struct Converter<'a> {
    pub dom: &'a Dom,
    pub dropped: &'a HashSet<NodeId>,
    /// Text cleaning applied to every text node (ZWC/control removal).
    pub clean: &'a dyn Fn(&str) -> Cow<'_, str>,
    /// The converted fragment's root: upstream re-parses the fragment, so
    /// nothing above it exists for parent/sibling lookups.
    pub fragment_root: std::cell::Cell<Option<NodeId>>,
}

const BLOCK_INSIDE: [&str; 17] = [
    "p",
    "blockquote",
    "article",
    "div",
    "section",
    "ol",
    "ul",
    "li",
    "dl",
    "dt",
    "dd",
    "table",
    "thead",
    "tbody",
    "tfoot",
    "tr",
    "td",
];

#[inline]
fn heading_level(tag: &str) -> Option<usize> {
    let digits = tag.strip_prefix('h')?;
    let end = digits
        .as_bytes()
        .iter()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(digits.len());
    if end == 0 {
        return None;
    }
    digits[..end].parse().ok()
}

#[inline]
fn remove_inside(tag: Option<&str>) -> bool {
    tag.is_some_and(|tag| {
        heading_level(tag).is_some() || BLOCK_INSIDE.contains(&tag) || tag == "th"
    })
}

#[inline]
fn remove_outside(tag: Option<&str>) -> bool {
    remove_inside(tag) || tag == Some("pre")
}

/// Python `str.strip()` without arguments.
#[inline]
fn py_strip(text: &str) -> &str {
    text.trim_matches(py_space)
}

#[inline]
fn py_space(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\x1c'..='\x1f')
}

#[inline]
fn strip_chars<'t>(text: &'t str, chars: &[char]) -> &'t str {
    text.trim_matches(|c| chars.contains(&c))
}

const WS: [char; 4] = [' ', '\t', '\r', '\n'];

#[inline]
fn chomp(text: &str) -> (&'static str, &'static str, &str) {
    let prefix = if text.starts_with(' ') { " " } else { "" };
    let suffix = if text.ends_with(' ') { " " } else { "" };
    (prefix, suffix, py_strip(text))
}

/// `^(.*)` with MULTILINE: transform every line, keeping empty lines empty.
fn indent_lines(text: &str, indent: &str) -> String {
    let line_count = text.bytes().filter(|&b| b == b'\n').count() + 1;
    let mut out = String::with_capacity(text.len() + line_count * indent.len());
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        if !line.is_empty() {
            out.push_str(indent);
            out.push_str(line);
        }
    }
    out
}

/// Single-pass collapse of `['\t', ' ', '\r', '\n']` runs to `" "`.
fn collapse_ws_to_space(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_ws = false;
    for c in text.chars() {
        if matches!(c, '\t' | ' ' | '\r' | '\n') {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            in_ws = false;
            out.push(c);
        }
    }
    out
}

/// Split into (leading newlines, content, trailing newlines).
#[inline]
fn extract_newlines(text: &str) -> (usize, &str, usize) {
    let lead = text.len() - text.trim_start_matches('\n').len();
    let rest = &text[lead..];
    let content = rest.trim_end_matches('\n');
    (lead, content, rest.len() - content.len())
}

impl<'a> Converter<'a> {
    /// Parent inside the fragment (None at the fragment root).
    #[inline]
    fn parent(&self, id: NodeId) -> Option<NodeId> {
        if self.fragment_root.get() == Some(id) {
            return None;
        }
        self.dom
            .parent(id)
            .filter(|parent| self.dom.node(*parent).is_element())
    }

    #[inline]
    fn tag(&self, id: NodeId) -> &'a str {
        &self.dom.node(id).tag
    }

    #[inline]
    fn attr(&self, id: NodeId, name: &str) -> Option<&'a str> {
        self.dom.attr(id, name)
    }

    /// Children after dropping, with adjacent text merged.
    fn children(&self, id: NodeId) -> Vec<Item<'a>> {
        let raw_children = self.dom.children(id);
        let mut items = Vec::with_capacity(raw_children.len());
        let mut pending: Option<Cow<'a, str>> = None;
        for &child in raw_children {
            let node = self.dom.node(child);
            match node.kind {
                NodeKind::Text => {
                    let cleaned = (self.clean)(&node.data);
                    match &mut pending {
                        None => pending = Some(cleaned),
                        Some(existing) => existing.to_mut().push_str(&cleaned),
                    }
                }
                NodeKind::Element if !self.dropped.contains(&child) => {
                    if let Some(text) = pending.take() {
                        items.push(Item::Text(text));
                    }
                    items.push(Item::Element(child));
                }
                _ => {}
            }
        }
        if let Some(text) = pending {
            items.push(Item::Text(text));
        }
        items
    }

    #[inline]
    fn element_children_iter(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        self.dom
            .children(id)
            .iter()
            .copied()
            .filter(|&child| self.dom.node(child).is_element() && !self.dropped.contains(&child))
    }

    fn descendants_named(&self, id: NodeId, names: &[&str]) -> usize {
        let mut count = 0;
        for child in self.element_children_iter(id) {
            if names.contains(&self.tag(child)) {
                count += 1;
            }
            count += self.descendants_named(child, names);
        }
        count
    }

    fn descendant_tags(&self, id: NodeId, names: &[&str], out: &mut Vec<NodeId>) {
        for child in self.element_children_iter(id) {
            if names.contains(&self.tag(child)) {
                out.push(child);
            }
            self.descendant_tags(child, names, out);
        }
    }

    /// Convert a fragment rooted at `root` (an element) as markdownify does
    /// for a document containing only that element.
    pub fn convert_root(&self, root: NodeId) -> String {
        self.fragment_root.set(Some(root));
        let items = [Item::Element(root)];
        let text = self.process_children(&items, None, AncestorFlags::default(), false);
        trim_newlines_owned(text)
    }

    /// Convert the children of `parent` as the top level of a document
    /// (used for text fragments that markdownify re-parses as HTML).
    pub fn convert_children(&self, parent: NodeId) -> String {
        self.fragment_root.set(Some(parent));
        let items = self.children(parent);
        let text = self.process_children(&items, None, AncestorFlags::default(), false);
        trim_newlines_owned(text)
    }

    /// Convert a lone text fragment.
    pub fn convert_text(&self, text: &str) -> String {
        let items = [Item::Text(Cow::Borrowed(text))];
        let text = self.process_children(&items, None, AncestorFlags::default(), false);
        trim_newlines_owned(text)
    }

    #[inline]
    fn item_tag(&self, item: Option<&Item<'_>>) -> Option<&'a str> {
        match item {
            Some(Item::Element(id)) => Some(self.tag(*id)),
            _ => None,
        }
    }

    fn process_children(
        &self,
        items: &[Item<'_>],
        parent: Option<NodeId>,
        parent_flags: AncestorFlags,
        in_pre: bool,
    ) -> String {
        let parent_tag = parent.map(|id| self.tag(id));
        let inside = remove_inside(parent_tag);
        let mut first: Option<String> = None;
        let mut out = String::new();
        let mut prev_trail = 0usize;
        let mut streaming = false;

        for (index, item) in items.iter().enumerate() {
            let previous = index.checked_sub(1).and_then(|i| items.get(i));
            let next = items.get(index + 1);
            let string = match item {
                Item::Element(id) => self.process_tag(*id, parent_flags),
                Item::Text(text) => {
                    if py_strip(text).is_empty() {
                        if inside && (previous.is_none() || next.is_none()) {
                            continue;
                        }
                        if remove_outside(self.item_tag(previous))
                            || remove_outside(self.item_tag(next))
                        {
                            continue;
                        }
                    }
                    self.process_text(text, previous, next, parent_tag, parent_flags)
                }
            };
            if string.is_empty() {
                continue;
            }
            if !streaming {
                if let Some(prev_s) = first.take() {
                    streaming = true;
                    out.reserve(prev_s.len() + string.len());
                    if in_pre {
                        out.push_str(&prev_s);
                        out.push_str(&string);
                    } else {
                        let (lead0, content0, trail0) = extract_newlines(&prev_s);
                        for _ in 0..lead0 {
                            out.push('\n');
                        }
                        out.push_str(content0);
                        prev_trail = trail0;

                        let (mut lead, content, trail) = extract_newlines(&string);
                        if prev_trail > 0 && lead > 0 {
                            lead = 2.min(prev_trail.max(lead));
                        } else if prev_trail > 0 {
                            for _ in 0..prev_trail {
                                out.push('\n');
                            }
                        }
                        for _ in 0..lead {
                            out.push('\n');
                        }
                        out.push_str(content);
                        prev_trail = trail;
                    }
                } else {
                    first = Some(string);
                }
            } else if in_pre {
                out.push_str(&string);
            } else {
                let (mut lead, content, trail) = extract_newlines(&string);
                if prev_trail > 0 && lead > 0 {
                    lead = 2.min(prev_trail.max(lead));
                } else if prev_trail > 0 {
                    for _ in 0..prev_trail {
                        out.push('\n');
                    }
                }
                for _ in 0..lead {
                    out.push('\n');
                }
                out.push_str(content);
                prev_trail = trail;
            }
        }
        if !streaming {
            return first.unwrap_or_default();
        }
        if !in_pre {
            for _ in 0..prev_trail {
                out.push('\n');
            }
        }
        out
    }

    fn process_text(
        &self,
        text: &str,
        previous: Option<&Item<'_>>,
        next: Option<&Item<'_>>,
        parent_tag: Option<&str>,
        parent_flags: AncestorFlags,
    ) -> String {
        let collapse_ws = !parent_flags.in_pre();
        let escape_md = !parent_flags.noformat();
        let mut out = String::with_capacity(text.len() + 8);
        if collapse_ws {
            let bytes = text.as_bytes();
            let len = bytes.len();
            let mut i = 0;
            while i < len {
                let b = bytes[i];
                if matches!(b, b'\t' | b' ' | b'\r' | b'\n') {
                    let mut has_newline = matches!(b, b'\r' | b'\n');
                    i += 1;
                    while i < len && matches!(bytes[i], b'\t' | b' ' | b'\r' | b'\n') {
                        has_newline |= matches!(bytes[i], b'\r' | b'\n');
                        i += 1;
                    }
                    out.push(if has_newline { '\n' } else { ' ' });
                } else if escape_md && (b == b'*' || b == b'_') {
                    out.push('\\');
                    out.push(b as char);
                    i += 1;
                } else {
                    let start = i;
                    i += 1;
                    while i < len {
                        let nb = bytes[i];
                        if matches!(nb, b'\t' | b' ' | b'\r' | b'\n')
                            || (escape_md && (nb == b'*' || nb == b'_'))
                        {
                            break;
                        }
                        i += 1;
                    }
                    out.push_str(&text[start..i]);
                }
            }
        } else if escape_md {
            let bytes = text.as_bytes();
            let len = bytes.len();
            let mut start = 0;
            for (i, &b) in bytes.iter().enumerate() {
                if b == b'*' || b == b'_' {
                    if start < i {
                        out.push_str(&text[start..i]);
                    }
                    out.push('\\');
                    out.push(b as char);
                    start = i + 1;
                }
            }
            if start < len {
                out.push_str(&text[start..]);
            }
        } else {
            out.push_str(text);
        }

        let inside = remove_inside(parent_tag);
        let trim_start = remove_outside(self.item_tag(previous)) || (inside && previous.is_none());
        let trim_end = remove_outside(self.item_tag(next)) || (inside && next.is_none());
        if trim_start || trim_end {
            let lead_trim = if trim_start {
                out.len() - out.trim_start_matches(WS).len()
            } else {
                0
            };
            let rest = &out[lead_trim..];
            let new_len = if trim_end {
                rest.trim_end_matches(py_space).len()
            } else {
                rest.len()
            };
            if lead_trim == 0 && new_len == out.len() {
                return out;
            }
            out.truncate(lead_trim + new_len);
            if lead_trim > 0 {
                out.drain(..lead_trim);
            }
            return out;
        }
        out
    }

    fn process_tag(&self, id: NodeId, parent_flags: AncestorFlags) -> String {
        let tag = self.tag(id);
        if tag == "math" || self.attr(id, "data-latex").is_some() {
            if let Some((latex, is_block)) =
                crate::sanitize::extract_element_math_latex(self.dom, id)
            {
                if is_block && !parent_flags.inline() {
                    return format!("\n\n{latex}\n\n");
                }
                return latex;
            }
        }
        let child_flags = parent_flags.with_tag(tag);
        let in_pre = child_flags.in_pre();
        let items = self.children(id);
        let text = self.process_children(&items, Some(id), child_flags, in_pre);
        self.convert(id, tag, text, parent_flags)
    }

    fn inline(&self, markup: &str, text: String, parent_flags: AncestorFlags) -> String {
        if parent_flags.noformat() {
            return text;
        }
        let (prefix, suffix, core) = chomp(&text);
        if core.is_empty() {
            return String::new();
        }
        let mut out =
            String::with_capacity(prefix.len() + markup.len() * 2 + core.len() + suffix.len());
        out.push_str(prefix);
        out.push_str(markup);
        out.push_str(core);
        out.push_str(markup);
        out.push_str(suffix);
        out
    }

    fn convert(&self, id: NodeId, tag: &str, text: String, parent_flags: AncestorFlags) -> String {
        let inline_parent = parent_flags.inline();
        match tag {
            "a" => {
                if parent_flags.noformat() {
                    return text;
                }
                let (prefix, suffix, core) = chomp(&text);
                if core.is_empty() {
                    return String::new();
                }
                let href = self.attr(id, "href");
                let title = self.attr(id, "title").filter(|title| !title.is_empty());
                if let (Some(href), None) = (href, title) {
                    let matches_href = if core.contains("\\_") {
                        core.replace("\\_", "_") == href
                    } else {
                        core == href
                    };
                    if matches_href {
                        let mut out = String::with_capacity(href.len() + 2);
                        out.push('<');
                        out.push_str(href);
                        out.push('>');
                        return out;
                    }
                }
                match href.filter(|href| !href.is_empty()) {
                    Some(href) => {
                        let mut out = String::with_capacity(
                            prefix.len()
                                + core.len()
                                + href.len()
                                + suffix.len()
                                + title.map_or(4, |t| t.len() + 8),
                        );
                        out.push_str(prefix);
                        out.push('[');
                        out.push_str(core);
                        out.push_str("](");
                        out.push_str(href);
                        if let Some(title) = title {
                            out.push_str(" \"");
                            if title.contains('"') {
                                for c in title.chars() {
                                    if c == '"' {
                                        out.push_str("\\\"");
                                    } else {
                                        out.push(c);
                                    }
                                }
                            } else {
                                out.push_str(title);
                            }
                            out.push('"');
                        }
                        out.push(')');
                        out.push_str(suffix);
                        out
                    }
                    None => core.to_owned(),
                }
            }
            "b" | "strong" => self.inline("**", text, parent_flags),
            "em" | "i" => self.inline("*", text, parent_flags),
            "del" | "s" => self.inline("~~", text, parent_flags),
            "sub" | "sup" => self.inline("", text, parent_flags),
            "blockquote" => {
                let text = strip_chars(&text, &WS);
                if inline_parent {
                    return format!(" {text} ");
                }
                if text.is_empty() {
                    return "\n".into();
                }
                let line_count = text.bytes().filter(|&b| b == b'\n').count() + 1;
                let mut out = String::with_capacity(text.len() + line_count * 2 + 4);
                out.push('\n');
                for (i, line) in text.split('\n').enumerate() {
                    if i > 0 {
                        out.push('\n');
                    }
                    if line.is_empty() {
                        out.push('>');
                    } else {
                        out.push_str("> ");
                        out.push_str(line);
                    }
                }
                out.push_str("\n\n");
                out
            }
            "br" => {
                if inline_parent {
                    if text.is_empty() {
                        " ".into()
                    } else {
                        format!("{text} ")
                    }
                } else {
                    format!("  \n{text}")
                }
            }
            "code" | "kbd" | "samp" => {
                if parent_flags.noformat() {
                    return text;
                }
                let (prefix, suffix, core) = chomp(&text);
                if core.is_empty() {
                    return String::new();
                }
                let mut longest = 0;
                let mut run = 0;
                for b in core.bytes() {
                    if b == b'`' {
                        run += 1;
                        longest = longest.max(run);
                    } else {
                        run = 0;
                    }
                }
                let delim_len = longest + 1;
                let mut out = String::with_capacity(
                    prefix.len() + delim_len * 2 + core.len() + suffix.len() + 2,
                );
                out.push_str(prefix);
                for _ in 0..delim_len {
                    out.push('`');
                }
                if longest > 0 {
                    out.push(' ');
                    out.push_str(core);
                    out.push(' ');
                } else {
                    out.push_str(core);
                }
                for _ in 0..delim_len {
                    out.push('`');
                }
                out.push_str(suffix);
                out
            }
            "div" | "article" | "section" | "dl" => {
                let core = py_strip(&text);
                if inline_parent {
                    return format!(" {core} ");
                }
                if core.is_empty() {
                    String::new()
                } else {
                    let mut out = String::with_capacity(core.len() + 4);
                    out.push_str("\n\n");
                    out.push_str(core);
                    out.push_str("\n\n");
                    out
                }
            }
            "dd" => {
                let text = py_strip(&text);
                if inline_parent {
                    return format!(" {text} ");
                }
                if text.is_empty() {
                    return "\n".into();
                }
                let indented = indent_lines(text, "    ");
                let mut chars = indented.chars();
                chars.next();
                format!(":{}\n", chars.as_str())
            }
            "dt" => {
                let text = collapse_ws_to_space(py_strip(&text));
                if inline_parent {
                    return format!(" {text} ");
                }
                if text.is_empty() {
                    return "\n".into();
                }
                format!("\n\n{text}\n")
            }
            "hr" => "\n\n---\n\n".into(),
            "img" => {
                let alt = self.attr(id, "alt").unwrap_or("");
                let src = self.attr(id, "src").unwrap_or("");
                let title = self.attr(id, "title").unwrap_or("");
                if inline_parent {
                    return alt.to_owned();
                }
                let title_part = if title.is_empty() {
                    String::new()
                } else {
                    format!(" \"{}\"", title.replace('"', "\\\""))
                };
                format!("![{alt}]({src}{title_part})")
            }
            "video" => {
                if inline_parent {
                    return text;
                }
                let mut src = self.attr(id, "src").unwrap_or("").to_owned();
                if src.is_empty() {
                    let mut sources = Vec::new();
                    self.descendant_tags(id, &["source"], &mut sources);
                    if let Some(source) =
                        sources.into_iter().find(|s| self.attr(*s, "src").is_some())
                    {
                        src = self.attr(source, "src").unwrap_or("").to_owned();
                    }
                }
                let poster = self.attr(id, "poster").unwrap_or("");
                match (src.is_empty(), poster.is_empty()) {
                    (false, false) => format!("[![{text}]({poster})]({src})"),
                    (false, true) => format!("[{text}]({src})"),
                    (true, false) => format!("![{text}]({poster})"),
                    (true, true) => text,
                }
            }
            "ul" | "ol" => {
                if parent_flags.in_li() {
                    return format!("\n{}", text.trim_end_matches(py_space));
                }
                let before_paragraph = self.ul_ol_before_paragraph(id);
                format!("\n\n{text}{}", if before_paragraph { "\n" } else { "" })
            }
            "li" => {
                let text = py_strip(&text);
                if text.is_empty() {
                    return "\n".into();
                }
                let parent = self.parent(id);
                let bullet = match parent {
                    Some(parent) if self.tag(parent) == "ol" => {
                        let start = self
                            .attr(parent, "start")
                            .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_numeric()))
                            .and_then(|s| s.parse::<i64>().ok())
                            .unwrap_or(1);
                        let previous = self
                            .element_children_iter(parent)
                            .take_while(|child| *child != id)
                            .filter(|child| self.tag(*child) == "li")
                            .count() as i64;
                        format!("{}. ", start + previous)
                    }
                    _ => {
                        let mut depth: i64 = -1;
                        let mut current = Some(id);
                        while let Some(node) = current {
                            if self.dom.node(node).is_element() && self.tag(node) == "ul" {
                                depth += 1;
                            }
                            current = self.parent(node);
                        }
                        let bullets = ["* ", "+ ", "- "];
                        bullets[depth.rem_euclid(3) as usize].to_owned()
                    }
                };
                let width = bullet.len();
                let mut out = String::with_capacity(text.len() + width + 4);
                out.push_str(&bullet);
                let mut lines = text.split('\n');
                if let Some(first) = lines.next() {
                    out.push_str(first);
                }
                for line in lines {
                    out.push('\n');
                    if !line.is_empty() {
                        for _ in 0..width {
                            out.push(' ');
                        }
                        out.push_str(line);
                    }
                }
                out.push('\n');
                out
            }
            "p" => {
                let core = strip_chars(&text, &WS);
                if inline_parent {
                    return format!(" {core} ");
                }
                if core.is_empty() {
                    String::new()
                } else {
                    let mut out = String::with_capacity(core.len() + 4);
                    out.push_str("\n\n");
                    out.push_str(core);
                    out.push_str("\n\n");
                    out
                }
            }
            "pre" => {
                if text.is_empty() {
                    return String::new();
                }
                let trimmed_start = {
                    // re_pre_lstrip: ^[ \n]*\n
                    let mut last_nl = None;
                    for (i, b) in text.bytes().enumerate() {
                        if b == b'\n' {
                            last_nl = Some(i);
                        } else if b != b' ' {
                            break;
                        }
                    }
                    match last_nl {
                        Some(last) => &text[last + 1..],
                        None => text.as_str(),
                    }
                };
                let trimmed = trimmed_start.trim_end_matches([' ', '\n']);
                let mut out = String::with_capacity(trimmed.len() + 12);
                out.push_str("\n\n```\n");
                out.push_str(trimmed);
                out.push_str("\n```\n\n");
                out
            }
            "q" => format!("\"{text}\""),
            "script" | "style" => String::new(),
            "table" => format!("\n\n{}\n\n", py_strip(&text)),
            "caption" => format!("{}\n\n", py_strip(&text)),
            "figcaption" => format!("\n\n{}\n\n", py_strip(&text)),
            "td" | "th" => {
                let colspan = self.colspan(id);
                let core = py_strip(&text);
                let mut out = String::with_capacity(core.len() + colspan * 2 + 1);
                out.push(' ');
                if core.contains('\n') {
                    for c in core.chars() {
                        out.push(if c == '\n' { ' ' } else { c });
                    }
                } else {
                    out.push_str(core);
                }
                for _ in 0..colspan {
                    out.push_str(" |");
                }
                out
            }
            "tr" => self.convert_tr(id, text),
            _ => {
                if let Some(level) = heading_level(tag) {
                    return self.heading(level, text, inline_parent);
                }
                text
            }
        }
    }

    /// Whether a `<ul>`/`<ol>` is followed by a non-list sibling (element or
    /// non-whitespace text) in its parent's post-drop children.
    fn ul_ol_before_paragraph(&self, id: NodeId) -> bool {
        let Some(parent) = self.dom.parent(id) else {
            return false;
        };
        let raw_children = self.dom.children(parent);
        let Some(pos) = raw_children.iter().position(|&c| c == id) else {
            return false;
        };
        for &child in &raw_children[pos + 1..] {
            let node = self.dom.node(child);
            match node.kind {
                NodeKind::Element if !self.dropped.contains(&child) => {
                    return !matches!(self.tag(child), "ul" | "ol");
                }
                NodeKind::Text => {
                    let cleaned = (self.clean)(&node.data);
                    if !py_strip(&cleaned).is_empty() {
                        return true;
                    }
                }
                _ => {}
            }
        }
        false
    }

    fn colspan(&self, id: NodeId) -> usize {
        self.attr(id, "colspan")
            .filter(|value| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|value| value.parse::<usize>().ok())
            .map_or(1, |value| value.clamp(1, 1000))
    }

    fn heading(&self, level: usize, text: String, inline_parent: bool) -> String {
        if inline_parent {
            return text;
        }
        let level = level.clamp(1, 6);
        let text = py_strip(&text);
        if level <= 2 {
            let text = text.trim_end_matches(py_space);
            if text.is_empty() {
                return String::new();
            }
            let pad = if level == 1 { '=' } else { '-' };
            let count = text.chars().count();
            let mut out = String::with_capacity(text.len() + count + 5);
            out.push_str("\n\n");
            out.push_str(text);
            out.push('\n');
            for _ in 0..count {
                out.push(pad);
            }
            out.push_str("\n\n");
            return out;
        }
        let text = collapse_ws_to_space(text);
        let mut out = String::with_capacity(text.len() + level + 5);
        out.push_str("\n\n");
        for _ in 0..level {
            out.push('#');
        }
        out.push(' ');
        out.push_str(&text);
        out.push_str("\n\n");
        out
    }

    fn tr_cell_stats(&self, id: NodeId) -> (bool, usize) {
        let mut all_th = true;
        let mut total_colspan = 0usize;
        for child in self.element_children_iter(id) {
            let tag = self.tag(child);
            if tag == "td" || tag == "th" {
                if tag != "th" {
                    all_th = false;
                }
                total_colspan += self.colspan(child);
            }
            let (child_all_th, child_colspan) = self.tr_cell_stats(child);
            all_th &= child_all_th;
            total_colspan += child_colspan;
        }
        (all_th, total_colspan)
    }

    fn convert_tr(&self, id: NodeId, text: String) -> String {
        let (all_th, full_colspan) = self.tr_cell_stats(id);
        let parent = self.parent(id);
        let parent_tag = parent.map(|p| self.tag(p)).unwrap_or("");
        let is_first_row = match parent {
            Some(parent) => self.element_children_iter(parent).next() == Some(id),
            None => true,
        };
        let is_headrow = all_th
            || (parent_tag == "thead"
                && parent.is_some_and(|p| self.descendants_named(p, &["tr"]) == 1));
        let grandparent = parent.and_then(|p| self.parent(p));
        let is_head_row_missing = (is_first_row && parent_tag != "tbody")
            || (is_first_row
                && parent_tag == "tbody"
                && grandparent.is_none_or(|g| self.descendants_named(g, &["thead"]) < 1));
        let mut out = String::with_capacity(text.len() + full_colspan * 12 + 8);
        if is_headrow && is_first_row {
            out.push('|');
            out.push_str(&text);
            out.push('\n');
            push_table_sep_row(&mut out, "---", full_colspan);
            return out;
        }
        if is_head_row_missing
            || (is_first_row
                && (parent_tag == "table"
                    || (parent_tag == "tbody"
                        && parent.is_some_and(|p| self.previous_element_sibling(p).is_none()))))
        {
            push_table_sep_row(&mut out, "", full_colspan);
            push_table_sep_row(&mut out, "---", full_colspan);
        }
        out.push('|');
        out.push_str(&text);
        out.push('\n');
        out
    }

    fn previous_element_sibling(&self, id: NodeId) -> Option<NodeId> {
        let parent = self.parent(id)?;
        let mut prev = None;
        for child in self.element_children_iter(parent) {
            if child == id {
                return prev;
            }
            prev = Some(child);
        }
        None
    }
}

fn push_table_sep_row(out: &mut String, cell: &str, count: usize) {
    out.push_str("| ");
    for i in 0..count {
        if i > 0 {
            out.push_str(" | ");
        }
        out.push_str(cell);
    }
    out.push_str(" |\n");
}

fn trim_newlines_owned(mut text: String) -> String {
    let trimmed = text.trim_matches('\n');
    if trimmed.len() == text.len() {
        return text;
    }
    if trimmed.as_ptr() == text.as_ptr() {
        let new_len = trimmed.len();
        text.truncate(new_len);
        return text;
    }
    trimmed.to_owned()
}
