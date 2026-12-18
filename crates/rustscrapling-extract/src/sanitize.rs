//! Safe rendering into HTML/text. Attribute and URL allow-lists prevent the
//! original HTML from entering a second parser with active markup intact.

use std::borrow::Cow;

use rustscrapling_dom::{Dom, NodeId, NodeKind};
use url::Url;

#[inline]
fn is_block_tag(tag: &str) -> bool {
    matches!(
        tag,
        "address"
            | "article"
            | "blockquote"
            | "br"
            | "dd"
            | "div"
            | "dl"
            | "dt"
            | "figcaption"
            | "figure"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "hr"
            | "li"
            | "main"
            | "ol"
            | "p"
            | "pre"
            | "section"
            | "table"
            | "td"
            | "th"
            | "tr"
            | "ul"
    )
}

/// Precomputed document traversal metadata shared across extraction passes.
pub(crate) struct DomScan {
    pub(crate) order: Vec<NodeId>,
    pub(crate) order_index: Vec<usize>,
    pub(crate) eff_excluded: Vec<bool>,
    pub(crate) script_ids: Vec<NodeId>,
    pub(crate) meta_ids: Vec<NodeId>,
}

/// Per-node text statistics computed once during content selection and reused by
/// unmarked-chrome filtering.
#[derive(Clone, Copy, Default)]
pub(crate) struct NodeTextStats {
    pub(crate) chars: usize,
    pub(crate) link_chars: usize,
    pub(crate) paragraphs: usize,
    pub(crate) subtree_end: usize,
}

/// Which nodes are left out of extracted content, decided once per document.
///
/// Whether a node is chrome can depend on its subtree (an `<aside>` or a
/// `sidebar`-named wrapper that holds the `<main>` is kept), so the decision is
/// precomputed bottom-up instead of rescanning a subtree for every ancestor
/// check: that rescan made large pages quadratic.
pub(crate) struct Exclusions(Vec<bool>);

/// Summary of unmarked chrome blocks stripped by [`Exclusions::filter_unmarked_chrome_with_scan`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RemovedChromeSummary {
    pub(crate) removed_blocks: usize,
    pub(crate) reasons: Vec<String>,
    pub(crate) remaining_visible_chars: usize,
}

/// Minimum non-whitespace characters required to recover a page whose only
/// body content was excluded because of `"toc"` class/id tokens (e.g. WHATWG
/// HTML Standard multipage index).
const STANDALONE_TOC_MIN_CHARS: usize = 400;

/// Minimum non-whitespace characters required to recover a standalone `<nav>`
/// (or `role="navigation"`) outside `<header>`/`<footer>` when the page has no
/// other visible body text (e.g. W3C spec TOC pages).
const STANDALONE_NAV_TOC_MIN_CHARS: usize = 1_500;

impl Exclusions {
    pub(crate) fn new(dom: &Dom) -> Self {
        Self::new_with_scan(dom).0
    }

    pub(crate) fn new_with_scan(dom: &Dom) -> (Self, DomScan) {
        Self::new_with_scan_opts(dom, true)
    }

    pub(crate) fn new_with_scan_opts(dom: &Dom, exclude_comments: bool) -> (Self, DomScan) {
        let order = dom.descendants_or_self(dom.root);
        let excl = Self::build_with_order(dom, &order, true, exclude_comments);
        let n_nodes = dom.nodes.len();
        let mut order_index = vec![0usize; n_nodes];
        let mut eff_excluded = vec![false; n_nodes];
        let mut script_ids = Vec::with_capacity(8);
        let mut meta_ids = Vec::with_capacity(24);
        for (idx, &id) in order.iter().enumerate() {
            let u = id as usize;
            order_index[u] = idx;
            let parent_excl = dom.parent(id).is_some_and(|p| eff_excluded[p as usize]);
            eff_excluded[u] = excl.0[u] || parent_excl;
            let node = dom.node(id);
            if node.kind == NodeKind::Element {
                match node.tag.as_ref() {
                    "script" => {
                        script_ids.push(id);
                        meta_ids.push(id);
                    }
                    "html" | "title" | "h1" | "meta" | "link" | "time" => {
                        meta_ids.push(id);
                    }
                    _ => {}
                }
            }
        }
        (
            excl,
            DomScan {
                order,
                order_index,
                eff_excluded,
                script_ids,
                meta_ids,
            },
        )
    }

    fn build(dom: &Dom, exclude_toc: bool) -> Self {
        let order = dom.descendants_or_self(dom.root);
        Self::build_with_order(dom, &order, exclude_toc, true)
    }

    fn build_with_order(
        dom: &Dom,
        order: &[NodeId],
        exclude_toc: bool,
        exclude_comments: bool,
    ) -> Self {
        let n_nodes = dom.nodes.len();
        let mut wraps = vec![false; n_nodes];
        let mut excl = vec![false; n_nodes];
        for &id in order.iter().rev() {
            let u = id as usize;
            let node = dom.node(id);
            let mut own = false;
            if node.kind == NodeKind::Element {
                let tag = node.tag.as_ref();
                own = matches!(tag, "article" | "main")
                    || (!node.attrs.is_empty() && dom.attr(id, "role") == Some("main"));
            }
            let w = own || dom.children(id).iter().any(|&child| wraps[child as usize]);
            wraps[u] = w;
            excl[u] = excluded(dom, id, w, exclude_toc, exclude_comments);
        }
        Self(excl)
    }

    pub(crate) fn contains(&self, id: NodeId) -> bool {
        self.0.get(id as usize).copied().unwrap_or(false)
    }

    /// Conservatively exclude unmarked `<div>`/`<section>`/`<p>` chrome blocks
    /// inside `root` (donation banners, newsletter signup boxes, related-article
    /// link boxes, share prompts) when they lack semantic chrome tags/classes.
    ///
    /// Biased toward preserving prose: blocks with substantial prose or without
    /// corroborating chrome signals are always kept.
    pub(crate) fn filter_unmarked_chrome_with_scan(
        &mut self,
        dom: &Dom,
        root: NodeId,
        scan: &DomScan,
        node_stats: &[NodeTextStats],
    ) -> RemovedChromeSummary {
        #[derive(Clone, Copy, Default)]
        struct ChromeMeta {
            link_count: u32,
            long_prose_paragraphs: u32,
            flags: u8, // bit 0: has_protected_tag, bit 1: has_form_control, bit 2: is_prose_p
        }
        const FLAG_PROTECTED: u8 = 1 << 0;
        const FLAG_FORM: u8 = 1 << 1;
        const FLAG_PROSE_P: u8 = 1 << 2;

        let root_start = scan.order_index[root as usize];
        let root_end = node_stats[root as usize].subtree_end;
        let sub_order = &scan.order[root_start..=root_end];
        let root_visible_chars = node_stats[root as usize].chars;
        let n_nodes = dom.nodes.len();

        let mut scratch_text = String::with_capacity(256);
        let mut scratch_stack = Vec::with_capacity(32);
        let mut node_stack = Vec::with_capacity(32);
        let mut meta = vec![ChromeMeta::default(); n_nodes];

        for &id in sub_order.iter().rev() {
            let node = dom.node(id);
            let mut cur = ChromeMeta::default();
            let is_excluded = self.0[id as usize];

            if node.kind == NodeKind::Element {
                let tag = node.tag.as_ref();
                if matches!(tag, "form" | "button" | "select" | "textarea")
                    || (tag == "input"
                        && dom
                            .attr(id, "type")
                            .is_none_or(|t| !t.eq_ignore_ascii_case("hidden")))
                {
                    cur.flags |= FLAG_FORM;
                }
                if !is_excluded
                    && (matches!(
                        tag,
                        "article" | "main" | "h1" | "pre" | "table" | "blockquote"
                    ) || (!node.attrs.is_empty() && dom.attr(id, "role") == Some("main")))
                {
                    cur.flags |= FLAG_PROTECTED;
                }
            }

            for &child in dom.children(id) {
                let cm = meta[child as usize];
                cur.flags |= cm.flags & FLAG_FORM;
                if !is_excluded {
                    cur.link_count += cm.link_count;
                    cur.flags |= cm.flags & FLAG_PROTECTED;
                    cur.long_prose_paragraphs += cm.long_prose_paragraphs;
                }
            }

            if !is_excluded && node.kind == NodeKind::Element {
                let tag = node.tag.as_ref();
                if tag == "a" {
                    cur.link_count += 1;
                } else if tag == "p" {
                    let st = node_stats[id as usize];
                    let non_link = st.chars.saturating_sub(st.link_chars);
                    let density = st.link_chars as f64 / st.chars.max(1) as f64;
                    if non_link >= 80 && density < 0.35 && (cur.flags & FLAG_FORM == 0) {
                        visible_text_into(dom, self, id, &mut scratch_text, &mut scratch_stack);
                        if boilerplate_flags(&scratch_text) == 0 {
                            cur.flags |= FLAG_PROSE_P;
                            if non_link >= 120 {
                                cur.long_prose_paragraphs += 1;
                            }
                        }
                    }
                }
            }

            meta[id as usize] = cur;
        }

        // Locate main-prose boundaries inside `root` so peripheral blocks
        // (before the first or after the last real prose paragraph) get a mild
        // positional signal without misclassifying wrappers that contain prose.
        let mut first_prose_idx: Option<usize> = None;
        let mut last_prose_idx: Option<usize> = None;
        for (offset, &id) in sub_order.iter().enumerate() {
            if !scan.eff_excluded[id as usize] && (meta[id as usize].flags & FLAG_PROSE_P != 0) {
                let global_idx = root_start + offset;
                if first_prose_idx.is_none() {
                    first_prose_idx = Some(global_idx);
                }
                last_prose_idx = Some(global_idx);
            }
        }

        // Candidates are collected first and committed together: a page whose
        // "chrome" would be most of its text (a portal of link boxes, a feed of
        // cards with buttons, a landing page that is one signup box) has no
        // other body to keep, so nothing is removed there.
        let mut candidates: Vec<(NodeId, String)> = Vec::new();
        let mut reasons: Vec<&'static str> = Vec::with_capacity(8);
        let mut candidate_chars = 0usize;
        let mut covered_until: Option<usize> = None;
        for (offset, &id) in sub_order.iter().enumerate() {
            let global_idx = root_start + offset;
            if id == root || scan.eff_excluded[id as usize] {
                continue;
            }
            if covered_until.is_some_and(|end| global_idx <= end) {
                continue;
            }
            let node = dom.node(id);
            if node.kind != NodeKind::Element {
                continue;
            }
            let tag = node.tag.as_ref();
            if !matches!(tag, "div" | "section" | "p") {
                continue;
            }

            let cm = meta[id as usize];
            if cm.flags & FLAG_PROTECTED != 0 {
                continue;
            }
            let st = node_stats[id as usize];
            let has_form_control = cm.flags & FLAG_FORM != 0;
            if st.chars == 0 && !has_form_control {
                continue;
            }

            let non_link_chars = st.chars.saturating_sub(st.link_chars);
            // Hard conservative prose guards: never drop real article prose or
            // containers holding a substantial prose paragraph.
            if tag == "p" {
                if non_link_chars > 140 && !has_form_control {
                    continue;
                }
            } else if non_link_chars > 350 || cm.long_prose_paragraphs >= 1 {
                continue;
            }

            if has_form_control {
                block_text_with_controls_into(
                    dom,
                    self,
                    id,
                    &mut scratch_text,
                    &mut scratch_stack,
                    &mut node_stack,
                );
            } else {
                visible_text_into(dom, self, id, &mut scratch_text, &mut scratch_stack);
            }
            let bp_flags = boilerplate_flags(&scratch_text);

            // Require an explicit chrome cue (boilerplate keyword or embedded
            // form/button control) so plain link lists / feeds are never dropped.
            if bp_flags == 0 && !(has_form_control && non_link_chars <= 160) {
                continue;
            }

            let has_cta_link = cm.link_count > 0
                && block_has_cta_link(
                    dom,
                    self,
                    id,
                    &mut scratch_text,
                    &mut scratch_stack,
                    &mut node_stack,
                );

            let density = st.link_chars as f64 / st.chars.max(1) as f64;
            let is_before_prose = first_prose_idx.is_some_and(|first| st.subtree_end < first);
            let is_after_prose = last_prose_idx.is_some_and(|last| global_idx > last);

            let mut score: i32 = 0;
            reasons.clear();

            if bp_flags != 0 {
                score += 2;
                push_boilerplate_reasons(bp_flags, &mut reasons);
            }
            if has_form_control {
                score += 3;
                reasons.push("form_control");
            }
            if has_cta_link {
                score += 2;
                reasons.push("cta_link");
            }
            if (density >= 0.55 && cm.link_count >= 2) || (density >= 0.70 && cm.link_count >= 1) {
                score += 2;
                reasons.push("high_link_density");
            } else if density >= 0.35 && cm.link_count >= 2 {
                score += 1;
                reasons.push("elevated_link_density");
            } else if tag == "p" && density < 0.20 && !has_form_control {
                score -= 1;
            }

            if non_link_chars <= 120 {
                score += 1;
                reasons.push("short_prose");
            } else if non_link_chars > 220 {
                score -= 3;
            }

            if is_before_prose {
                score += 1;
                reasons.push("before_prose");
            } else if is_after_prose {
                score += 1;
                reasons.push("after_prose");
            }

            if score >= 4 {
                candidate_chars += st.chars;
                covered_until = Some(st.subtree_end);
                candidates.push((id, format!("{tag}: {} (score={score})", reasons.join(", "))));
            }
        }

        let root_meta = meta[root as usize];
        if root_meta.long_prose_paragraphs == 0 && candidate_chars * 2 >= root_visible_chars {
            return RemovedChromeSummary {
                removed_blocks: 0,
                reasons: Vec::new(),
                remaining_visible_chars: root_visible_chars,
            };
        }
        let mut summary = RemovedChromeSummary {
            removed_blocks: 0,
            reasons: Vec::with_capacity(candidates.len()),
            remaining_visible_chars: root_visible_chars.saturating_sub(candidate_chars),
        };
        for (id, reason) in candidates {
            self.0[id as usize] = true;
            summary.removed_blocks += 1;
            summary.reasons.push(reason);
        }
        summary
    }

    /// Recover standalone table-of-contents pages that would otherwise extract
    /// 0 visible characters because their body is marked with `"toc"` class/id
    /// tokens (such as the WHATWG HTML Standard multipage index) or lives in a
    /// large standalone `<nav>` outside `<header>`/`<footer>` (#224).
    ///
    /// Returns `None` for small chrome-only JS app shells so `empty` / `thin`
    /// classification stays intact (#123).
    pub(crate) fn recover_standalone_toc(&mut self, dom: &Dom) -> Option<NodeId> {
        let mut without_toc = Self::build(dom, false);
        let body_id = dom
            .descendants_or_self(dom.root)
            .into_iter()
            .find(|&id| dom.node(id).is_element() && dom.node(id).tag == "body")
            .unwrap_or(dom.root);

        let toc_chars = non_ws_chars(&plain_text(dom, &without_toc, body_id));
        if toc_chars >= STANDALONE_TOC_MIN_CHARS {
            *self = without_toc;
            return Some(body_id);
        }

        let mut best_nav: Option<(NodeId, usize)> = None;
        for id in dom.descendants_or_self(body_id) {
            if id == body_id {
                continue;
            }
            let node = dom.node(id);
            if node.kind != NodeKind::Element {
                continue;
            }
            let is_nav = node.tag == "nav"
                || dom
                    .attr(id, "role")
                    .is_some_and(|role| role.eq_ignore_ascii_case("navigation"));
            if !is_nav
                || is_hidden_element(dom, id)
                || chrome_names(dom, id, false)
                || dom
                    .parent(id)
                    .is_some_and(|p| has_excluded_ancestor(dom, &without_toc, p, body_id))
            {
                continue;
            }
            without_toc.0[id as usize] = false;
            let chars = non_ws_chars(&plain_text(dom, &without_toc, id));
            without_toc.0[id as usize] = true;
            if chars >= STANDALONE_NAV_TOC_MIN_CHARS
                && best_nav.is_none_or(|(_, best)| chars > best)
            {
                best_nav = Some((id, chars));
            }
        }
        if let Some((nav_id, _)) = best_nav {
            without_toc.0[nav_id as usize] = false;
            *self = without_toc;
            return Some(nav_id);
        }
        None
    }
}

fn non_ws_chars(text: &str) -> usize {
    text.chars().filter(|c| !c.is_whitespace()).count()
}

const BP_DONATION: u8 = 1 << 0;
const BP_NEWSLETTER: u8 = 1 << 1;
const BP_RELATED: u8 = 1 << 2;
const BP_SHARE: u8 = 1 << 3;
const BP_COOKIE: u8 = 1 << 4;

#[inline]
fn match_ascii_word_at(bytes: &[u8], i: usize, needle_lower: &[u8]) -> bool {
    let end = i + needle_lower.len();
    end <= bytes.len()
        && bytes[i..end].eq_ignore_ascii_case(needle_lower)
        && (end == bytes.len() || !bytes[end].is_ascii_alphanumeric())
}

fn boilerplate_flags(text: &str) -> u8 {
    const ALL_FLAGS: u8 = BP_DONATION | BP_NEWSLETTER | BP_RELATED | BP_SHARE | BP_COOKIE;
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut flags = 0u8;
    let mut prev_alnum = false;
    let mut i = 0;

    while i < len {
        let b = bytes[i];
        if b < 0x80 {
            if !prev_alnum {
                match b | 0x20 {
                    b'a' if flags & BP_COOKIE == 0 => {
                        if match_ascii_word_at(bytes, i, b"accept all cookies")
                            || match_ascii_word_at(bytes, i, b"accept cookies")
                        {
                            flags |= BP_COOKIE;
                            if flags == ALL_FLAGS {
                                return flags;
                            }
                        }
                    }
                    b'c' => {
                        if flags & BP_COOKIE == 0
                            && (match_ascii_word_at(bytes, i, b"cookie preferences")
                                || match_ascii_word_at(bytes, i, b"cookie settings")
                                || match_ascii_word_at(bytes, i, b"cookie policy"))
                        {
                            flags |= BP_COOKIE;
                            if flags == ALL_FLAGS {
                                return flags;
                            }
                        }
                        if flags & BP_SHARE == 0 && match_ascii_word_at(bytes, i, b"copy link") {
                            flags |= BP_SHARE;
                            if flags == ALL_FLAGS {
                                return flags;
                            }
                        }
                        if flags & BP_COOKIE == 0
                            && (match_ascii_word_at(
                                bytes,
                                i,
                                b"cookie\xe3\x82\x92\xe4\xbd\xbf\xe7\x94\xa8",
                            ) || match_ascii_word_at(
                                bytes,
                                i,
                                b"cookie\xe3\x81\xae\xe4\xbd\xbf\xe7\x94\xa8",
                            ) || match_ascii_word_at(
                                bytes,
                                i,
                                b"cookie\xe3\x81\xae\xe8\xa8\xad\xe5\xae\x9a",
                            ))
                        {
                            flags |= BP_COOKIE;
                            if flags == ALL_FLAGS {
                                return flags;
                            }
                        }
                    }
                    b'd' if flags & BP_DONATION == 0 => {
                        if match_ascii_word_at(bytes, i, b"donate")
                            || match_ascii_word_at(bytes, i, b"donation")
                        {
                            flags |= BP_DONATION;
                            if flags == ALL_FLAGS {
                                return flags;
                            }
                        }
                    }
                    b'm' if flags & BP_COOKIE == 0 => {
                        if match_ascii_word_at(bytes, i, b"manage cookies") {
                            flags |= BP_COOKIE;
                            if flags == ALL_FLAGS {
                                return flags;
                            }
                        }
                    }
                    b's' => {
                        if flags & BP_NEWSLETTER == 0
                            && (match_ascii_word_at(bytes, i, b"subscribe")
                                || match_ascii_word_at(bytes, i, b"sign up"))
                        {
                            flags |= BP_NEWSLETTER;
                            if flags == ALL_FLAGS {
                                return flags;
                            }
                        }
                        if flags & BP_SHARE == 0
                            && (match_ascii_word_at(bytes, i, b"share this")
                                || match_ascii_word_at(bytes, i, b"share on")
                                || match_ascii_word_at(bytes, i, b"share via"))
                        {
                            flags |= BP_SHARE;
                            if flags == ALL_FLAGS {
                                return flags;
                            }
                        }
                    }
                    b'n' if flags & BP_NEWSLETTER == 0 => {
                        if match_ascii_word_at(bytes, i, b"newsletter") {
                            flags |= BP_NEWSLETTER;
                            if flags == ALL_FLAGS {
                                return flags;
                            }
                        }
                    }
                    b'r' if flags & BP_RELATED == 0
                        && match_ascii_word_at(bytes, i, b"related articles") =>
                    {
                        flags |= BP_RELATED;
                        if flags == ALL_FLAGS {
                            return flags;
                        }
                    }
                    b'u' if flags & BP_COOKIE == 0
                        && match_ascii_word_at(bytes, i, b"uses cookies") =>
                    {
                        flags |= BP_COOKIE;
                        if flags == ALL_FLAGS {
                            return flags;
                        }
                    }
                    b'w' if flags & BP_COOKIE == 0
                        && match_ascii_word_at(bytes, i, b"we use cookies") =>
                    {
                        flags |= BP_COOKIE;
                        if flags == ALL_FLAGS {
                            return flags;
                        }
                    }
                    _ => {}
                }
            }
            prev_alnum = b.is_ascii_alphanumeric();
            i += 1;
        } else {
            prev_alnum = false;
            let rest = &bytes[i..];
            match b {
                0xE5 => {
                    if flags & BP_DONATION == 0 && rest.starts_with("寄付".as_bytes()) {
                        flags |= BP_DONATION;
                        if flags == ALL_FLAGS {
                            return flags;
                        }
                    } else if flags & BP_SHARE == 0 && rest.starts_with("共有".as_bytes()) {
                        flags |= BP_SHARE;
                        if flags == ALL_FLAGS {
                            return flags;
                        }
                    }
                }
                0xE3 => {
                    if flags & BP_NEWSLETTER == 0 && rest.starts_with("ニュースレター".as_bytes())
                    {
                        flags |= BP_NEWSLETTER;
                        if flags == ALL_FLAGS {
                            return flags;
                        }
                    } else if flags & BP_COOKIE == 0
                        && (rest.starts_with("クッキーを使用".as_bytes())
                            || rest.starts_with("クッキーの設定".as_bytes()))
                    {
                        flags |= BP_COOKIE;
                        if flags == ALL_FLAGS {
                            return flags;
                        }
                    } else if flags & BP_SHARE == 0
                        && (rest.starts_with("この記事をシェア".as_bytes())
                            || rest.starts_with("リンクをコピー".as_bytes()))
                    {
                        flags |= BP_SHARE;
                        if flags == ALL_FLAGS {
                            return flags;
                        }
                    }
                }
                0xE7 => {
                    if flags & BP_NEWSLETTER == 0 && rest.starts_with("登録".as_bytes()) {
                        flags |= BP_NEWSLETTER;
                        if flags == ALL_FLAGS {
                            return flags;
                        }
                    }
                }
                0xE9 if flags & BP_RELATED == 0 && rest.starts_with("関連記事".as_bytes()) => {
                    flags |= BP_RELATED;
                    if flags == ALL_FLAGS {
                        return flags;
                    }
                }
                _ => {}
            }
            // Advance past the full UTF-8 multi-byte sequence (always in-bounds for valid `&str`).
            i += if b < 0xE0 {
                2
            } else if b < 0xF0 {
                3
            } else {
                4
            };
        }
    }
    flags
}

fn push_boilerplate_reasons(flags: u8, reasons: &mut Vec<&'static str>) {
    if flags & BP_DONATION != 0 {
        reasons.push("donation");
    }
    if flags & BP_NEWSLETTER != 0 {
        reasons.push("newsletter_signup");
    }
    if flags & BP_RELATED != 0 {
        reasons.push("related_articles");
    }
    if flags & BP_SHARE != 0 {
        reasons.push("share_prompt");
    }
    if flags & BP_COOKIE != 0 {
        reasons.push("cookie_banner");
    }
}

/// Collect visible text of a candidate block plus text/labels from embedded
/// `<form>`/`<button>`/`<input>` controls (which `Exclusions::new` excludes).
fn block_text_with_controls_into(
    dom: &Dom,
    excluded: &Exclusions,
    id: NodeId,
    out: &mut String,
    stack: &mut Vec<TextFrame>,
    node_stack: &mut Vec<NodeId>,
) {
    visible_text_into(dom, excluded, id, out, stack);
    node_stack.clear();
    node_stack.push(id);
    while let Some(desc) = node_stack.pop() {
        let node = dom.node(desc);
        if node.kind == NodeKind::Element {
            let tag = node.tag.as_ref();
            if tag == "button" {
                let btn_mark = node_stack.len();
                for &child in dom.children(desc).iter().rev() {
                    node_stack.push(child);
                }
                while node_stack.len() > btn_mark {
                    let c = node_stack.pop().unwrap();
                    let cnode = dom.node(c);
                    if cnode.kind == NodeKind::Text {
                        push_normalized_ws(&cnode.data, out);
                    } else if cnode.kind == NodeKind::Element {
                        for &gc in dom.children(c).iter().rev() {
                            node_stack.push(gc);
                        }
                    }
                }
                continue;
            } else if tag == "input" {
                for (name, val) in &node.attrs {
                    if matches!(name.as_ref(), "placeholder" | "value" | "aria-label") {
                        push_normalized_ws(val, out);
                    }
                }
                continue;
            }
        }
        for &child in dom.children(desc).iter().rev() {
            node_stack.push(child);
        }
    }
}

fn has_cta_keyword(text: &str) -> bool {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut prev_alnum = false;
    let mut i = 0;
    while i < len {
        let b = bytes[i];
        if b < 0x80 {
            if !prev_alnum {
                let matched = match b | 0x20 {
                    b'a' => {
                        match_ascii_word_at(bytes, i, b"accept")
                            || match_ascii_word_at(bytes, i, b"accept all")
                    }
                    b'c' => {
                        match_ascii_word_at(bytes, i, b"cookie settings")
                            || match_ascii_word_at(bytes, i, b"cookie preferences")
                    }
                    b'd' => {
                        match_ascii_word_at(bytes, i, b"donate")
                            || match_ascii_word_at(bytes, i, b"donation")
                    }
                    b'm' => match_ascii_word_at(bytes, i, b"manage cookies"),
                    b's' => {
                        match_ascii_word_at(bytes, i, b"subscribe")
                            || match_ascii_word_at(bytes, i, b"sign up")
                            || match_ascii_word_at(bytes, i, b"signup")
                            || match_ascii_word_at(bytes, i, b"share")
                            || match_ascii_word_at(bytes, i, b"sharer")
                    }
                    b'n' => match_ascii_word_at(bytes, i, b"newsletter"),
                    b'r' => {
                        match_ascii_word_at(bytes, i, b"register")
                            || match_ascii_word_at(bytes, i, b"reject")
                    }
                    b't' => match_ascii_word_at(bytes, i, b"tweet"),
                    _ => false,
                };
                if matched {
                    return true;
                }
            }
            prev_alnum = b.is_ascii_alphanumeric();
        } else {
            prev_alnum = false;
            let rest = &bytes[i..];
            match b {
                0xE5 => {
                    if rest.starts_with("寄付".as_bytes())
                        || rest.starts_with("共有".as_bytes())
                        || rest.starts_with("同意".as_bytes())
                    {
                        return true;
                    }
                }
                0xE3 => {
                    if rest.starts_with("ニュースレター".as_bytes())
                        || rest.starts_with("シェア".as_bytes())
                    {
                        return true;
                    }
                }
                0xE6 if rest.starts_with("拒否".as_bytes()) => {
                    return true;
                }
                0xE7 if rest.starts_with("登録".as_bytes()) => {
                    return true;
                }
                _ => {}
            }
        }
        i += 1;
    }
    false
}

fn block_has_cta_link(
    dom: &Dom,
    excluded: &Exclusions,
    id: NodeId,
    scratch: &mut String,
    stack: &mut Vec<TextFrame>,
    node_stack: &mut Vec<NodeId>,
) -> bool {
    node_stack.clear();
    node_stack.push(id);
    while let Some(desc) = node_stack.pop() {
        if excluded.contains(desc) {
            continue;
        }
        let node = dom.node(desc);
        if node.kind == NodeKind::Element {
            if node.tag.as_ref() == "a" {
                visible_text_into(dom, excluded, desc, scratch, stack);
                if has_cta_keyword(scratch) {
                    return true;
                }
                if let Some(href) = dom.attr(desc, "href") {
                    if has_cta_keyword(href) {
                        return true;
                    }
                }
            }
            for &child in dom.children(desc).iter().rev() {
                node_stack.push(child);
            }
        }
    }
    false
}

fn is_hidden_element(dom: &Dom, id: NodeId) -> bool {
    let node = dom.node(id);
    let is_details = node.tag.as_ref() == "details";
    if node.attrs.is_empty() {
        return is_details;
    }
    let mut has_open = false;
    for (name, value) in &node.attrs {
        match name.as_ref() {
            "hidden" | "inert" => return true,
            "open" => has_open = true,
            "aria-hidden" => {
                if value.eq_ignore_ascii_case("true") {
                    return true;
                }
            }
            "style" if inline_style_excludes(value) => {
                return true;
            }
            _ => {}
        }
    }
    is_details && !has_open
}

#[inline]
fn is_excluded_role(role: &str) -> bool {
    let b = role.as_bytes();
    if b.is_empty() {
        return false;
    }
    match (b.len(), b[0] | 0x20) {
        (6, b'b') => b.eq_ignore_ascii_case(b"banner"),
        (6, b's') => b.eq_ignore_ascii_case(b"search"),
        (6, b'd') => b.eq_ignore_ascii_case(b"dialog"),
        (10, b'n') => b.eq_ignore_ascii_case(b"navigation"),
        (11, b'c') => b.eq_ignore_ascii_case(b"contentinfo"),
        (11, b'a') => b.eq_ignore_ascii_case(b"alertdialog"),
        (13, b'c') => b.eq_ignore_ascii_case(b"complementary"),
        _ => false,
    }
}

/// `wraps_main` says whether the node is or contains an `<article>`, a
/// `<main>` or a `role="main"` region: the explicit content signals that
/// outrank a name.
fn excluded(
    dom: &Dom,
    id: NodeId,
    wraps_main: bool,
    exclude_toc: bool,
    exclude_comments: bool,
) -> bool {
    let node = dom.node(id);
    if node.kind != NodeKind::Element {
        return false;
    }
    let tag = node.tag.as_ref();
    if matches!(
        tag,
        "head"
            | "script"
            | "style"
            | "noscript"
            | "template"
            | "svg"
            | "canvas"
            | "iframe"
            | "object"
            | "embed"
            | "form"
            | "input"
            | "textarea"
            | "select"
            | "option"
            | "button"
            | "dialog"
            | "nav"
            | "footer"
            | "header"
            | "audio"
            | "video"
            | "source"
            | "track"
            | "meta"
            | "link"
    ) {
        return true;
    }
    // An <aside> is chrome unless it wraps an <article> or <main>: kernel.org
    // publishes its release table in <aside><article>, so dropping every
    // <aside> would lose the page (docs/DECISIONS.md D-018).
    if tag == "aside" && !wraps_main {
        return true;
    }
    let is_details = tag == "details";
    if node.attrs.is_empty() {
        return is_details;
    }
    let mut has_open = false;
    for (name, value) in &node.attrs {
        match name.as_ref() {
            "hidden" | "inert" => return true,
            "open" => has_open = true,
            "aria-hidden" => {
                if value.eq_ignore_ascii_case("true") {
                    return true;
                }
            }
            "style" => {
                if inline_style_excludes(value) {
                    return true;
                }
            }
            "role" => {
                if is_excluded_role(value) {
                    return true;
                }
            }
            // Class and id words are a guess; an element that wraps the page's
            // <article> or <main> is the layout around the content, not chrome.
            // Tailwind names its grid templates after their columns
            // (`lg:grid-cols-sidebar-content` on react.dev), and pages wrap the
            // article in `with-sidebar` containers.
            "id" if !wraps_main => {
                if has_chrome_word(value, exclude_toc, exclude_comments) {
                    return true;
                }
            }
            "class" if !wraps_main && has_chrome_class(value, exclude_toc, exclude_comments) => {
                return true;
            }
            _ => {}
        }
    }
    is_details && !has_open
}

#[inline]
fn is_chrome_word(token: &[u8], exclude_toc: bool, exclude_comments: bool) -> bool {
    if token.len() < 2 || token.len() > 15 {
        return false;
    }
    match (token.len(), token[0] | 0x20) {
        (2, b's') => token.eq_ignore_ascii_case(b"sr"),
        (3, b'a') => token.eq_ignore_ascii_case(b"ads"),
        (3, b't') => exclude_toc && token.eq_ignore_ascii_case(b"toc"),
        (4, b's') => token.eq_ignore_ascii_case(b"skip"),
        (4, b'g') => token.eq_ignore_ascii_case(b"gdpr"),
        (4, b'c') => token.eq_ignore_ascii_case(b"ccpa"),
        (5, b'm') => token.eq_ignore_ascii_case(b"modal"),
        (6, b'a') => token.eq_ignore_ascii_case(b"adslot"),
        (6, b'c') => token.eq_ignore_ascii_case(b"cookie"),
        (6, b'n') => token.eq_ignore_ascii_case(b"navbar"),
        (6, b's') => token.eq_ignore_ascii_case(b"social") || token.eq_ignore_ascii_case(b"subnav"),
        (6, b't') => token.eq_ignore_ascii_case(b"topbar"),
        (7, b's') => {
            token.eq_ignore_ascii_case(b"sidebar")
                || token.eq_ignore_ascii_case(b"sharing")
                || token.eq_ignore_ascii_case(b"sidenav")
        }
        (7, b'p') => {
            token.eq_ignore_ascii_case(b"popover") || token.eq_ignore_ascii_case(b"paywall")
        }
        (7, b't') => token.eq_ignore_ascii_case(b"toolbar"),
        (7, b'c') => {
            (exclude_comments && token.eq_ignore_ascii_case(b"comment"))
                || token.eq_ignore_ascii_case(b"consent")
        }
        (7, b'm') => token.eq_ignore_ascii_case(b"menubar"),
        (8, b'a') => token.eq_ignore_ascii_case(b"addtoany"),
        (8, b'm') => {
            token.eq_ignore_ascii_case(b"masthead") || token.eq_ignore_ascii_case(b"megamenu")
        }
        (8, b'o') => token.eq_ignore_ascii_case(b"onetrust"),
        (8, b'p') => token.eq_ignore_ascii_case(b"promoted"),
        (8, b's') => token.eq_ignore_ascii_case(b"sharebar"),
        (8, b'c') => exclude_comments && token.eq_ignore_ascii_case(b"comments"),
        (8, b'v') => token.eq_ignore_ascii_case(b"visually"),
        (9, b'c') => {
            token.eq_ignore_ascii_case(b"cookiebar") || token.eq_ignore_ascii_case(b"cookiebot")
        }
        (9, b'o') => token.eq_ignore_ascii_case(b"offcanvas"),
        (9, b's') => {
            token.eq_ignore_ascii_case(b"sponsored")
                || token.eq_ignore_ascii_case(b"subscribe")
                || token.eq_ignore_ascii_case(b"sharethis")
                || token.eq_ignore_ascii_case(b"socialbar")
                || token.eq_ignore_ascii_case(b"stickynav")
        }
        (10, b'n') => {
            token.eq_ignore_ascii_case(b"navigation") || token.eq_ignore_ascii_case(b"newsletter")
        }
        (10, b'b') => token.eq_ignore_ascii_case(b"breadcrumb"),
        (10, b'p') => token.eq_ignore_ascii_case(b"pagination"),
        (10, b's') => token.eq_ignore_ascii_case(b"sharelinks"),
        (11, b'a') => token.eq_ignore_ascii_case(b"advertising"),
        (11, b'b') => token.eq_ignore_ascii_case(b"breadcrumbs"),
        (11, b's') => {
            token.eq_ignore_ascii_case(b"sharewidget") || token.eq_ignore_ascii_case(b"socialshare")
        }
        (12, b'c') => {
            token.eq_ignore_ascii_case(b"cookiebanner")
                || token.eq_ignore_ascii_case(b"cookienotice")
        }
        (12, b's') => {
            token.eq_ignore_ascii_case(b"subscription")
                || token.eq_ignore_ascii_case(b"sharebuttons")
        }
        (13, b'a') => token.eq_ignore_ascii_case(b"advertisement"),
        (15, b'r') => token.eq_ignore_ascii_case(b"recommendations"),
        _ => false,
    }
}

/// Check compound hyphen/underscore chrome pairs (e.g. `sticky-nav`, `share-widget`,
/// `right-rail`, `privacy-banner`) without risking false positives on single words
/// like `share` ("market-share") or `rail` ("railway").
#[inline]
fn is_compound_chrome_pair(prev: &[u8], cur: &[u8]) -> bool {
    if prev.is_empty() || cur.is_empty() {
        return false;
    }
    match (prev.len(), prev[0] | 0x20) {
        (5, b's') if prev.eq_ignore_ascii_case(b"share") => {
            cur.eq_ignore_ascii_case(b"widget")
                || cur.eq_ignore_ascii_case(b"buttons")
                || cur.eq_ignore_ascii_case(b"button")
                || cur.eq_ignore_ascii_case(b"links")
                || cur.eq_ignore_ascii_case(b"bar")
                || cur.eq_ignore_ascii_case(b"box")
                || cur.eq_ignore_ascii_case(b"tools")
        }
        (6, b's') if prev.eq_ignore_ascii_case(b"sticky") => {
            cur.eq_ignore_ascii_case(b"nav")
                || cur.eq_ignore_ascii_case(b"header")
                || cur.eq_ignore_ascii_case(b"bar")
                || cur.eq_ignore_ascii_case(b"footer")
        }
        (7, b'p') if prev.eq_ignore_ascii_case(b"privacy") => {
            cur.eq_ignore_ascii_case(b"banner")
                || cur.eq_ignore_ascii_case(b"notice")
                || cur.eq_ignore_ascii_case(b"modal")
        }
        (5, b'r') if prev.eq_ignore_ascii_case(b"right") => cur.eq_ignore_ascii_case(b"rail"),
        (4, b'l') if prev.eq_ignore_ascii_case(b"left") => cur.eq_ignore_ascii_case(b"rail"),
        (4, b'p') if prev.eq_ignore_ascii_case(b"post") => cur.eq_ignore_ascii_case(b"share"),
        _ => false,
    }
}

fn has_chrome_word(value: &str, exclude_toc: bool, exclude_comments: bool) -> bool {
    let bytes = value.as_bytes();
    let mut i = 0;
    let mut prev_tok: &[u8] = &[];
    while i < bytes.len() {
        while i < bytes.len() && !bytes[i].is_ascii_alphanumeric() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphanumeric() {
            i += 1;
        }
        let tok = &bytes[start..i];
        if is_chrome_word(tok, exclude_toc, exclude_comments)
            || is_compound_chrome_pair(prev_tok, tok)
        {
            return true;
        }
        prev_tok = tok;
    }
    false
}

/// Whole class names only (`hidden`, `related`) plus hyphen/underscore-split
/// chrome words. Matching `hidden` inside a longer name drops visible content:
/// usgs.gov wraps data fields in `field--label--hidden`.
fn has_chrome_class(value: &str, exclude_toc: bool, exclude_comments: bool) -> bool {
    for name in value.split_whitespace() {
        let b = name.as_bytes();
        if (b.len() == 6 && b.eq_ignore_ascii_case(b"hidden"))
            || (b.len() == 7 && b.eq_ignore_ascii_case(b"related"))
            || has_chrome_word(name, exclude_toc, exclude_comments)
        {
            return true;
        }
    }
    false
}

fn chrome_names(dom: &Dom, id: NodeId, exclude_toc: bool) -> bool {
    if dom
        .attr(id, "id")
        .is_some_and(|v| has_chrome_word(v, exclude_toc, true))
    {
        return true;
    }
    dom.attr(id, "class")
        .is_some_and(|value| has_chrome_class(value, exclude_toc, true))
}

pub(crate) fn has_excluded_ancestor(
    dom: &Dom,
    excluded: &Exclusions,
    mut id: NodeId,
    root: NodeId,
) -> bool {
    loop {
        if excluded.contains(id) {
            return true;
        }
        if id == root {
            return false;
        }
        match dom.parent(id) {
            Some(parent) => id = parent,
            None => return false,
        }
    }
}

pub(crate) enum TextFrame {
    Enter(NodeId),
    Space,
}

/// Returns the UTF-8 byte length of a Unicode `White_Space` character starting
/// at `bytes[i]`, or `0` if `bytes[i]` does not start a whitespace character.
///
/// Covers the complete Unicode `White_Space` property at raw byte speed without
/// UTF-8 decoding non-whitespace multibyte sequences (such as CJK text).
#[inline(always)]
fn unicode_ws_len_at(bytes: &[u8], i: usize) -> usize {
    let b = bytes[i];
    if b < 0x80 {
        return usize::from(b == b' ' || (0x09..=0x0d).contains(&b));
    }
    match b {
        0xC2 => usize::from(bytes.get(i + 1).is_some_and(|&b1| b1 == 0xA0 || b1 == 0x85)) * 2,
        0xE1 => usize::from(bytes.get(i + 1..i + 3) == Some(&[0x9A, 0x80])) * 3,
        0xE2 => {
            if let Some(&[b1, b2]) = bytes.get(i + 1..i + 3) {
                if (b1 == 0x80 && ((0x80..=0x8A).contains(&b2) || matches!(b2, 0xA8 | 0xA9 | 0xAF)))
                    || (b1 == 0x81 && b2 == 0x9F)
                {
                    return 3;
                }
            }
            0
        }
        0xE3 => usize::from(bytes.get(i + 1..i + 3) == Some(&[0x80, 0x80])) * 3,
        _ => 0,
    }
}

#[inline(always)]
fn ends_with_unicode_ws(bytes: &[u8]) -> bool {
    let len = bytes.len();
    if len == 0 {
        return false;
    }
    let last = bytes[len - 1];
    if last < 0x80 {
        return last == b' ' || (0x09..=0x0d).contains(&last);
    }
    if len >= 2 && bytes[len - 2] == 0xC2 && (last == 0xA0 || last == 0x85) {
        return true;
    }
    if len >= 3 {
        let lead = bytes[len - 3];
        if matches!(lead, 0xE1..=0xE3) {
            return unicode_ws_len_at(bytes, len - 3) == 3;
        }
    }
    false
}

/// Fast byte-level check matching `s.chars().any(|c| !c.is_whitespace())`.
#[inline]
fn has_non_unicode_ws(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let ws = unicode_ws_len_at(bytes, i);
        if ws == 0 {
            return true;
        }
        i += ws;
    }
    false
}

#[inline]
fn push_normalized_ws(chunk: &str, out: &mut String) {
    let bytes = chunk.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        while i < len {
            let ws = unicode_ws_len_at(bytes, i);
            if ws == 0 {
                break;
            }
            i += ws;
        }
        if i >= len {
            break;
        }
        let start = i;
        while i < len {
            let ws = unicode_ws_len_at(bytes, i);
            if ws != 0 {
                if bytes[i] == b' ' && i + 1 < len && unicode_ws_len_at(bytes, i + 1) == 0 {
                    i += 2;
                    continue;
                }
                break;
            }
            i += 1;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&chunk[start..i]);
    }
}

pub(crate) fn visible_text_into(
    dom: &Dom,
    excluded: &Exclusions,
    id: NodeId,
    out: &mut String,
    stack: &mut Vec<TextFrame>,
) {
    out.clear();
    stack.clear();
    stack.push(TextFrame::Enter(id));
    let mut need_space = false;
    while let Some(frame) = stack.pop() {
        match frame {
            TextFrame::Space => {
                if !out.is_empty() {
                    need_space = true;
                }
            }
            TextFrame::Enter(cur) => {
                if excluded.contains(cur) {
                    continue;
                }
                let node = dom.node(cur);
                if node.kind == NodeKind::Text {
                    let s = node.data.as_str();
                    let bytes = s.as_bytes();
                    if bytes.is_empty() {
                        continue;
                    }
                    let starts_ws = unicode_ws_len_at(bytes, 0) != 0;
                    let ends_ws = ends_with_unicode_ws(bytes);
                    if starts_ws && !out.is_empty() {
                        need_space = true;
                    }
                    let len = bytes.len();
                    let mut i = 0;
                    let mut pushed_any = false;
                    while i < len {
                        while i < len {
                            let ws = unicode_ws_len_at(bytes, i);
                            if ws == 0 {
                                break;
                            }
                            i += ws;
                        }
                        if i >= len {
                            break;
                        }
                        let start = i;
                        while i < len {
                            let ws = unicode_ws_len_at(bytes, i);
                            if ws != 0 {
                                if bytes[i] == b' '
                                    && i + 1 < len
                                    && unicode_ws_len_at(bytes, i + 1) == 0
                                {
                                    i += 2;
                                    continue;
                                }
                                break;
                            }
                            i += 1;
                        }
                        if need_space || pushed_any {
                            out.push(' ');
                        }
                        out.push_str(&s[start..i]);
                        need_space = false;
                        pushed_any = true;
                    }
                    if ends_ws && !out.is_empty() {
                        need_space = true;
                    }
                    continue;
                }
                let tag = node.tag.as_ref();
                if tag == "br" && !out.is_empty() {
                    need_space = true;
                }
                if is_block_tag(tag) {
                    stack.push(TextFrame::Space);
                }
                for &child in dom.children(cur).iter().rev() {
                    stack.push(TextFrame::Enter(child));
                }
            }
        }
    }
}

pub(crate) fn visible_text(dom: &Dom, excluded: &Exclusions, id: NodeId) -> String {
    let mut out = String::with_capacity(64);
    let mut stack = Vec::with_capacity(16);
    visible_text_into(dom, excluded, id, &mut out, &mut stack);
    out
}

pub(crate) fn normalize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (i, word) in text.split_whitespace().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

pub(crate) fn plain_text(dom: &Dom, excluded: &Exclusions, id: NodeId) -> String {
    plain_text_with_capacity(dom, excluded, id, 2048)
}

#[inline]
fn push_plain_segment(
    seg: &str,
    out: &mut String,
    need_newline: &mut bool,
    need_space: &mut bool,
    track_edge_ws: bool,
) {
    let bytes = seg.as_bytes();
    let len = bytes.len();
    if len == 0 {
        return;
    }
    let starts_ws = track_edge_ws && unicode_ws_len_at(bytes, 0) != 0;
    let ends_ws = track_edge_ws && ends_with_unicode_ws(bytes);
    if starts_ws && !out.is_empty() && !*need_newline {
        *need_space = true;
    }
    let mut i = 0;
    let mut pushed_any = false;
    while i < len {
        while i < len {
            let ws = unicode_ws_len_at(bytes, i);
            if ws == 0 {
                break;
            }
            i += ws;
        }
        if i >= len {
            break;
        }
        let start = i;
        while i < len {
            let ws = unicode_ws_len_at(bytes, i);
            if ws != 0 {
                if bytes[i] == b' ' && i + 1 < len && unicode_ws_len_at(bytes, i + 1) == 0 {
                    i += 2;
                    continue;
                }
                break;
            }
            i += 1;
        }
        if *need_newline {
            out.push('\n');
            *need_newline = false;
        } else if *need_space || pushed_any {
            out.push(' ');
            *need_space = false;
        }
        out.push_str(&seg[start..i]);
        pushed_any = true;
    }
    if (ends_ws && !out.is_empty() && !*need_newline) || (!track_edge_ws && pushed_any) {
        *need_space = true;
    }
}

pub(crate) fn plain_text_with_capacity(
    dom: &Dom,
    excluded: &Exclusions,
    id: NodeId,
    expected_bytes: usize,
) -> String {
    let mut out = String::with_capacity(expected_bytes.max(2048));
    enum Frame {
        Enter(NodeId),
        Newline,
    }
    let mut stack = Vec::with_capacity(64);
    stack.push(Frame::Enter(id));
    let mut need_newline = false;
    let mut need_space = false;
    while let Some(frame) = stack.pop() {
        match frame {
            Frame::Newline => {
                if !out.is_empty() {
                    need_newline = true;
                    need_space = false;
                }
            }
            Frame::Enter(cur) => {
                if excluded.contains(cur) {
                    continue;
                }
                let node = dom.node(cur);
                if node.kind == NodeKind::Text {
                    let s = node.data.as_str();
                    let bytes = s.as_bytes();
                    // Fast path: most text nodes have no embedded CR/LF.
                    if let Some(first_nl) = bytes.iter().position(|&b| b == b'\n' || b == b'\r') {
                        let mut start = 0usize;
                        let mut idx = first_nl;
                        while idx < bytes.len() {
                            let b = bytes[idx];
                            if b == b'\n' || b == b'\r' {
                                if start < idx {
                                    push_plain_segment(
                                        &s[start..idx],
                                        &mut out,
                                        &mut need_newline,
                                        &mut need_space,
                                        false,
                                    );
                                }
                                if b == b'\r' && bytes.get(idx + 1) == Some(&b'\n') {
                                    idx += 1;
                                }
                                if !out.is_empty() {
                                    need_newline = true;
                                    need_space = false;
                                }
                                start = idx + 1;
                            }
                            idx += 1;
                        }
                        if start < bytes.len() {
                            push_plain_segment(
                                &s[start..],
                                &mut out,
                                &mut need_newline,
                                &mut need_space,
                                true,
                            );
                        }
                    } else {
                        push_plain_segment(s, &mut out, &mut need_newline, &mut need_space, true);
                    }
                    continue;
                }
                let tag = node.tag.as_ref();
                if tag == "br" && !out.is_empty() {
                    need_newline = true;
                    need_space = false;
                }
                if is_block_tag(tag) {
                    stack.push(Frame::Newline);
                }
                for &child in dom.children(cur).iter().rev() {
                    stack.push(Frame::Enter(child));
                }
            }
        }
    }
    out
}

const ESCAPE_HTML_LUT: [u8; 256] = {
    let mut t = [0u8; 256];
    t[b'&' as usize] = 1;
    t[b'<' as usize] = 2;
    t[b'>' as usize] = 3;
    t[b'"' as usize] = 4;
    t[b'\'' as usize] = 5;
    t
};

#[inline(always)]
fn swar_has_zero(v: u64) -> bool {
    v.wrapping_sub(0x0101_0101_0101_0101) & !v & 0x8080_8080_8080_8080 != 0
}

#[inline(always)]
fn swar_has_html_escape(w: u64) -> bool {
    swar_has_zero(w ^ 0x2626_2626_2626_2626) // '&'
        | swar_has_zero(w ^ 0x3C3C_3C3C_3C3C_3C3C) // '<'
        | swar_has_zero(w ^ 0x3E3E_3E3E_3E3E_3E3E) // '>'
        | swar_has_zero(w ^ 0x2222_2222_2222_2222) // '"'
        | swar_has_zero(w ^ 0x2727_2727_2727_2727) // '\''
}

fn push_escaped_html(text: &str, out: &mut String) {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut last = 0usize;
    let mut i = 0usize;
    while i < len {
        while i + 8 <= len {
            let w = u64::from_ne_bytes(bytes[i..i + 8].try_into().unwrap());
            if swar_has_html_escape(w) {
                break;
            }
            i += 8;
        }
        let end = (i + 8).min(len);
        while i < end {
            let kind = ESCAPE_HTML_LUT[bytes[i] as usize];
            if kind != 0 {
                if last < i {
                    out.push_str(&text[last..i]);
                }
                let esc = match kind {
                    1 => "&amp;",
                    2 => "&lt;",
                    3 => "&gt;",
                    4 => "&quot;",
                    _ => "&#39;",
                };
                out.push_str(esc);
                last = i + 1;
            }
            i += 1;
        }
    }
    if last < len {
        out.push_str(&text[last..]);
    }
}

#[inline]
fn eq_icase_no_ws(s: &str, target_lower: &[u8]) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() == target_lower.len() {
        return bytes.eq_ignore_ascii_case(target_lower);
    }
    if bytes.len() < target_lower.len() {
        return false;
    }
    let mut ti = 0;
    for c in s.chars() {
        if c.is_whitespace() {
            continue;
        }
        if ti >= target_lower.len()
            || !c.is_ascii()
            || !(c as u8).eq_ignore_ascii_case(&target_lower[ti])
        {
            return false;
        }
        ti += 1;
    }
    ti == target_lower.len()
}

#[inline]
fn starts_icase_no_ws(s: &str, prefix_lower: &[u8]) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() >= prefix_lower.len()
        && bytes[..prefix_lower.len()].eq_ignore_ascii_case(prefix_lower)
    {
        return true;
    }
    let mut ti = 0;
    for c in s.chars() {
        if c.is_whitespace() {
            continue;
        }
        if !c.is_ascii() || !(c as u8).eq_ignore_ascii_case(&prefix_lower[ti]) {
            return false;
        }
        ti += 1;
        if ti == prefix_lower.len() {
            return true;
        }
    }
    false
}

/// Zero-allocation byte-level check matching `sanitize::excluded`'s inline `style` rules.
fn inline_style_excludes(style: &str) -> bool {
    let mut has_abs_or_fixed = false;
    let mut has_offscreen_or_clip = false;
    for decl in style.split(';') {
        let Some((raw_prop, raw_val)) = decl.split_once(':') else {
            continue;
        };
        let prop = raw_prop.trim();
        let Some(&first) = prop.as_bytes().first() else {
            continue;
        };
        let first_lc = first | 0x20;
        if !matches!(
            first_lc,
            b'd' | b'v' | b'c' | b'o' | b'f' | b'p' | b'l' | b't'
        ) {
            continue;
        }
        let mut val_trimmed = raw_val.trim();
        // Strip trailing `!important` (allowing spaces before/after `!`).
        if let Some(split_at) = val_trimmed.len().checked_sub(9) {
            if split_at >= 1
                && val_trimmed
                    .get(split_at..)
                    .is_some_and(|tail| tail.eq_ignore_ascii_case("important"))
            {
                let before = val_trimmed[..split_at].trim_end();
                if let Some(before_bang) = before.strip_suffix('!') {
                    val_trimmed = before_bang.trim_end();
                }
            }
        }
        match first_lc {
            b'd' if eq_icase_no_ws(prop, b"display") && eq_icase_no_ws(val_trimmed, b"none") => {
                return true;
            }
            b'v' if eq_icase_no_ws(prop, b"visibility")
                && eq_icase_no_ws(val_trimmed, b"hidden") =>
            {
                return true;
            }
            b'c' => {
                if eq_icase_no_ws(prop, b"content-visibility")
                    && eq_icase_no_ws(val_trimmed, b"hidden")
                {
                    return true;
                }
                if eq_icase_no_ws(prop, b"clip") && starts_icase_no_ws(val_trimmed, b"rect(0") {
                    has_offscreen_or_clip = true;
                    if has_abs_or_fixed {
                        return true;
                    }
                }
            }
            b'o' if eq_icase_no_ws(prop, b"opacity") && eq_icase_no_ws(val_trimmed, b"0") => {
                return true;
            }
            b'f' if eq_icase_no_ws(prop, b"font-size") && eq_icase_no_ws(val_trimmed, b"0") => {
                return true;
            }
            b'p' if eq_icase_no_ws(prop, b"position")
                && (eq_icase_no_ws(val_trimmed, b"absolute")
                    || eq_icase_no_ws(val_trimmed, b"fixed")) =>
            {
                has_abs_or_fixed = true;
                if has_offscreen_or_clip {
                    return true;
                }
            }
            b'l' if eq_icase_no_ws(prop, b"left") && starts_icase_no_ws(val_trimmed, b"-9999") => {
                has_offscreen_or_clip = true;
                if has_abs_or_fixed {
                    return true;
                }
            }
            b't' if eq_icase_no_ws(prop, b"top") && starts_icase_no_ws(val_trimmed, b"-9999") => {
                has_offscreen_or_clip = true;
                if has_abs_or_fixed {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Pre-parsed base URL plus its origin prefix (`scheme://host[:port]`) for fast
/// zero-parse joining of clean root-relative paths (`/path/to/page`).
pub(crate) struct ParsedBaseUrl {
    url: Url,
    origin_len: usize,
}

impl ParsedBaseUrl {
    #[inline]
    fn origin_prefix(&self) -> &str {
        &self.url.as_str()[..self.origin_len]
    }
}

pub(crate) fn parse_base_url(page_url: Option<&str>) -> Option<ParsedBaseUrl> {
    let url = page_url.and_then(|u| Url::parse(u).ok()).filter(|b| {
        matches!(b.scheme(), "http" | "https") && b.username().is_empty() && b.password().is_none()
    })?;
    let s = url.as_str();
    let after_scheme = s.find("://").map(|p| p + 3)?;
    let origin_len = s[after_scheme..]
        .find('/')
        .map(|p| after_scheme + p)
        .unwrap_or(s.len());
    Some(ParsedBaseUrl { url, origin_len })
}

/// Accept only http(s) URLs, fragments and ordinary relative references.
/// Reject active schemes and malformed control-byte URLs even when the
/// original page supplied them as attributes or entity-escaped values.
pub(crate) fn safe_url(raw: &str, page_url: Option<&str>) -> Option<String> {
    let parsed_base = parse_base_url(page_url);
    safe_url_with_base(raw, parsed_base.as_ref()).map(Cow::into_owned)
}

#[inline]
fn is_clean_absolute_http_ascii(raw: &str) -> bool {
    let rest = if let Some(r) = raw.strip_prefix("https://") {
        r
    } else if let Some(r) = raw.strip_prefix("http://") {
        r
    } else {
        return false;
    };
    let bytes = rest.as_bytes();
    let Some(slash) = bytes.iter().position(|&b| b == b'/') else {
        return false;
    };
    let host = &bytes[..slash];
    if host.is_empty()
        || !host[0].is_ascii_lowercase() && !host[0].is_ascii_digit()
        || !host[host.len() - 1].is_ascii_lowercase() && !host[host.len() - 1].is_ascii_digit()
    {
        return false;
    }
    let mut has_alpha = false;
    let mut prev_dot = false;
    for &b in host {
        if b.is_ascii_lowercase() {
            has_alpha = true;
            prev_dot = false;
        } else if b.is_ascii_digit() || b == b'-' {
            prev_dot = false;
        } else if b == b'.' {
            if prev_dot {
                return false;
            }
            prev_dot = true;
        } else {
            return false;
        }
    }
    if !has_alpha {
        return false;
    }
    let path_and_more = &bytes[slash..];
    let mut prev = b'/';
    for &b in &path_and_more[1..] {
        if !(0x21..=0x7E).contains(&b)
            || matches!(b, b'\\' | b'<' | b'>' | b'"' | b'`' | b'{' | b'}' | b'^')
        {
            return false;
        }
        if prev == b'/' && b == b'.' {
            return false;
        }
        prev = b;
    }
    true
}

#[inline]
fn is_clean_root_relative_ascii(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'/' || bytes[1] == b'/' {
        return false;
    }
    let mut prev = b'/';
    for &b in &bytes[1..] {
        // Reject non-ASCII, control chars, spaces, and characters that WHATWG URL
        // percent-encodes or normalizes differently.
        if !(0x21..=0x7E).contains(&b)
            || matches!(b, b'\\' | b'<' | b'>' | b'"' | b'`' | b'{' | b'}' | b'^')
        {
            return false;
        }
        // Reject dot-segments (`/.` or `/..`) so `Url::join` normalizes them.
        if prev == b'/' && b == b'.' {
            return false;
        }
        prev = b;
    }
    true
}

/// Zero-allocation resolved URL representation for clean absolute and
/// clean root-relative URLs (avoiding per-link `String` allocations).
enum SafeUrl<'a> {
    Borrowed(&'a str),
    OriginRelative(&'a str, &'a str),
    Owned(String),
}

impl SafeUrl<'_> {
    #[inline]
    fn push_into(&self, out: &mut String) {
        match self {
            Self::Borrowed(s) => out.push_str(s),
            Self::OriginRelative(origin, path) => {
                out.push_str(origin);
                out.push_str(path);
            }
            Self::Owned(s) => out.push_str(s),
        }
    }

    #[inline]
    fn push_escaped_html_into(&self, out: &mut String) {
        match self {
            Self::Borrowed(s) => push_escaped_html(s, out),
            Self::OriginRelative(origin, path) => {
                push_escaped_html(origin, out);
                push_escaped_html(path, out);
            }
            Self::Owned(s) => push_escaped_html(s, out),
        }
    }
}

fn safe_url_ref_with_base<'a>(
    raw: &'a str,
    base: Option<&'a ParsedBaseUrl>,
) -> Option<SafeUrl<'a>> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    // Zero-alloc fast path for clean canonical `http(s)://host/path` ASCII URLs.
    if is_clean_absolute_http_ascii(raw) {
        return Some(SafeUrl::Borrowed(raw));
    }
    // Browsers normalize backslashes into separators for special schemes.
    // Do not let a seemingly relative URL turn into an authority-bearing URL.
    if raw.is_ascii() {
        if raw.bytes().any(|b| b < 0x20 || b == 0x7f || b == b'\\') {
            return None;
        }
    } else if raw.chars().any(|c| c.is_control() || c == '\\') {
        return None;
    }
    // Fast-path obvious relative URLs (`#...` or `/path` without `//`) to avoid a
    // failing `Url::parse(raw)` call on every internal link.
    let is_obvious_relative =
        raw.starts_with('#') || (raw.starts_with('/') && !raw.starts_with("//"));
    if !is_obvious_relative {
        if let Ok(parsed) = Url::parse(raw) {
            return (matches!(parsed.scheme(), "http" | "https")
                && parsed.username().is_empty()
                && parsed.password().is_none())
            .then(|| SafeUrl::Owned(parsed.to_string()));
        }
    }
    // A protocol-relative reference is an absolute authority URL in a browser.
    // When there is no trusted page_url, the generic relative-reference path
    // below would otherwise preserve embedded credentials verbatim.
    if raw.starts_with("//") {
        let authority = Url::parse(&format!("https:{raw}")).ok()?;
        if !authority.username().is_empty() || authority.password().is_some() {
            return None;
        }
    }
    // A colon preceding a slash/query/fragment denotes an unsupported scheme.
    if !is_obvious_relative {
        let first_part = raw.split(['/', '?', '#']).next().unwrap_or_default();
        if first_part.contains(':') {
            return None;
        }
    }
    if let Some(base) = base {
        if is_clean_root_relative_ascii(raw) {
            return Some(SafeUrl::OriginRelative(base.origin_prefix(), raw));
        }
        return base
            .url
            .join(raw)
            .ok()
            .filter(|u| {
                matches!(u.scheme(), "http" | "https")
                    && u.username().is_empty()
                    && u.password().is_none()
            })
            .map(|u| SafeUrl::Owned(u.to_string()));
    }
    Some(SafeUrl::Borrowed(raw))
}

fn safe_url_with_base<'a>(raw: &'a str, base: Option<&'a ParsedBaseUrl>) -> Option<Cow<'a, str>> {
    match safe_url_ref_with_base(raw, base)? {
        SafeUrl::Borrowed(s) => Some(Cow::Borrowed(s)),
        SafeUrl::OriginRelative(origin, path) => {
            let mut out = String::with_capacity(origin.len() + path.len());
            out.push_str(origin);
            out.push_str(path);
            Some(Cow::Owned(out))
        }
        SafeUrl::Owned(s) => Some(Cow::Owned(s)),
    }
}

#[inline]
fn ends_with_ascii_icase(haystack: &str, suffix_lower: &str) -> bool {
    let hb = haystack.as_bytes();
    let sb = suffix_lower.as_bytes();
    hb.len() >= sb.len() && hb[hb.len() - sb.len()..].eq_ignore_ascii_case(sb)
}

/// True when a URL points to a status badge or GitHub camo proxy image that
/// would otherwise burn hundreds of characters of `max_chars` before the prose.
fn is_badge_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let path_only = trimmed.split(['?', '#']).next().unwrap_or_default();
    if ends_with_ascii_icase(path_only, "/badge.svg")
        || ends_with_ascii_icase(path_only, "/badge.png")
        || ends_with_ascii_icase(path_only, "/badge")
        || (contains_ascii_icase(path_only, "/actions/workflows/")
            && contains_ascii_icase(path_only, "badge"))
    {
        return true;
    }
    if let Some(scheme_end) = path_only.find("://") {
        let after = &path_only[scheme_end + 3..];
        let authority = after.split('/').next().unwrap_or_default();
        let host_port = authority.rsplit('@').next().unwrap_or(authority);
        let host = host_port.split(':').next().unwrap_or(host_port);
        if host.eq_ignore_ascii_case("img.shields.io")
            || host.eq_ignore_ascii_case("shields.io")
            || host.eq_ignore_ascii_case("badgen.net")
            || host.eq_ignore_ascii_case("flat.badgen.net")
            || host.eq_ignore_ascii_case("badge.fury.io")
            || host.eq_ignore_ascii_case("badges.gitter.im")
            || host.eq_ignore_ascii_case("forthebadge.com")
        {
            return true;
        }
        if (host.eq_ignore_ascii_case("codecov.io")
            || host.eq_ignore_ascii_case("coveralls.io")
            || host.eq_ignore_ascii_case("travis-ci.org")
            || host.eq_ignore_ascii_case("travis-ci.com")
            || host.eq_ignore_ascii_case("circleci.com"))
            && contains_ascii_icase(path_only, "badge")
        {
            return true;
        }
    }
    false
}

/// True when an `<img>` element is a decorative status badge or tracking pixel.
fn is_badge_or_tracking_img(dom: &Dom, id: NodeId, base_url: Option<&ParsedBaseUrl>) -> bool {
    if ["width", "height"].iter().any(|k| {
        dom.attr(id, k)
            .is_some_and(|v| v.trim() == "0" || v.trim() == "1")
    }) {
        return true;
    }
    // GitHub serves every README image (screenshots and diagrams too) through
    // camo; the original URL in `data-canonical-src` says whether it is a badge.
    if let Some(canonical) = dom.attr(id, "data-canonical-src") {
        return is_badge_url(canonical);
    }
    if let Some(src) = dom.attr(id, "src") {
        if is_badge_url(src) {
            return true;
        }
        if let Some(resolved) = safe_url_with_base(src, base_url) {
            if is_badge_url(&resolved) {
                return true;
            }
        }
    }
    false
}

/// True when an `<a>` element contains no non-whitespace text and only wraps
/// badge/tracking images (e.g. GitHub README CI/license badges).
fn is_badge_only_link(
    dom: &Dom,
    excluded: &Exclusions,
    id: NodeId,
    base_url: Option<&ParsedBaseUrl>,
    stack: &mut Vec<NodeId>,
) -> bool {
    let children = dom.children(id);
    if children.len() == 1 {
        let child = children[0];
        if !excluded.contains(child) {
            let node = dom.node(child);
            if node.kind == NodeKind::Element && node.tag == "img" {
                return is_badge_or_tracking_img(dom, child, base_url);
            }
            if node.kind == NodeKind::Text {
                return false;
            }
        }
    }
    let mut saw_badge_img = false;
    stack.clear();
    stack.extend(children.iter().rev().copied());
    while let Some(child) = stack.pop() {
        if excluded.contains(child) {
            continue;
        }
        let node = dom.node(child);
        match node.kind {
            NodeKind::Text => {
                if has_non_unicode_ws(&node.data) {
                    return false;
                }
            }
            NodeKind::Element if node.tag == "img" => {
                if is_badge_or_tracking_img(dom, child, base_url) {
                    saw_badge_img = true;
                } else {
                    return false;
                }
            }
            NodeKind::Element => {
                for &grandchild in dom.children(child).iter().rev() {
                    stack.push(grandchild);
                }
            }
            _ => {}
        }
    }
    saw_badge_img
}

/// True when an `<a>` element is a decorative permalink/anchor glyph
/// (e.g. RFC `[¶](#section-...)`, docs.rs `[§](#about)`, Wikipedia `[↑](#cite_ref-...)`)
/// whose href points to an in-page fragment (`#...`).
fn is_permalink_anchor_link(
    dom: &Dom,
    excluded: &Exclusions,
    id: NodeId,
    text: &mut String,
    stack: &mut Vec<NodeId>,
) -> bool {
    let Some(href) = dom.attr(id, "href") else {
        return false;
    };
    if !href.as_bytes().contains(&b'#') {
        return false;
    }
    let href_trimmed = href.trim();
    let children = dom.children(id);
    // Fast path for the common case: a single text node child (zero Vec/String allocation).
    if children.len() == 1 {
        let child = children[0];
        if !excluded.contains(child) {
            let cnode = dom.node(child);
            if cnode.kind == NodeKind::Text {
                return is_permalink_text(cnode.data.trim(), href_trimmed);
            }
        }
    }
    text.clear();
    stack.clear();
    stack.extend(children.iter().rev().copied());
    while let Some(child) = stack.pop() {
        if excluded.contains(child) {
            continue;
        }
        let node = dom.node(child);
        match node.kind {
            NodeKind::Text => text.push_str(&node.data),
            NodeKind::Element if node.tag == "img" => return false,
            NodeKind::Element => {
                for &grandchild in dom.children(child).iter().rev() {
                    stack.push(grandchild);
                }
            }
            _ => {}
        }
    }
    is_permalink_text(text.trim(), href_trimmed)
}

#[inline]
fn is_permalink_text(trimmed: &str, href_trimmed: &str) -> bool {
    if matches!(trimmed, "¶" | "§" | "#" | "↑" | "↩" | "↩︎" | "🔗" | "⚓") {
        return true;
    }
    // Wikipedia / doc inline citation markers like `[1]`, `[14]` pointing to `#cite_note-...`
    if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() <= 8 {
        let inner = &trimmed[1..trimmed.len() - 1];
        if inner
            .bytes()
            .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
        {
            return contains_ascii_icase(href_trimmed, "#cite_note")
                || contains_ascii_icase(href_trimmed, "#fn")
                || contains_ascii_icase(href_trimmed, "#footnote");
        }
    }
    false
}

#[inline]
fn contains_ascii_icase(haystack: &str, needle_lower: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle_lower.as_bytes();
    hb.len() >= nb.len() && hb.windows(nb.len()).any(|w| w.eq_ignore_ascii_case(nb))
}

/// True when an `<a>` inside an `<h1>`..`<h6>` heading is a self-anchor link
/// pointing to a fragment on the current page (e.g. mdBook/GitHub/RFC heading
/// permalinks). Unwrapping it keeps clean `# Heading` text without 80+ chars
/// of redundant URL noise per heading.
fn is_heading_self_anchor_link(dom: &Dom, id: NodeId, base_url: Option<&ParsedBaseUrl>) -> bool {
    let Some(href) = dom.attr(id, "href") else {
        return false;
    };
    let href_trimmed = href.trim();
    // Without a `#` fragment, a link can never be a same-page fragment anchor.
    if !href_trimmed.contains('#') {
        return false;
    }
    // Check parent chain first (<=3 pointer hops) before any URL parsing.
    let mut in_heading = false;
    let mut cur = dom.node(id).parent;
    for _ in 0..3 {
        let Some(parent_id) = cur else { break };
        let parent = dom.node(parent_id);
        if parent.kind == NodeKind::Element
            && matches!(parent.tag.as_ref(), "h1" | "h2" | "h3" | "h4" | "h5" | "h6")
        {
            in_heading = true;
            break;
        }
        cur = parent.parent;
    }
    if !in_heading {
        return false;
    }
    if href_trimmed.starts_with('#') {
        return true;
    }
    if let Some(base) = base_url {
        return Url::parse(href_trimmed)
            .or_else(|_| base.url.join(href_trimmed))
            .is_ok_and(|resolved| {
                resolved.fragment().is_some()
                    && resolved.scheme() == base.url.scheme()
                    && resolved.host_str() == base.url.host_str()
                    && resolved.path() == base.url.path()
            });
    }
    false
}

/// Extract a clean language token (e.g. `language-rust` -> `rust`) from `<pre>`
/// or nested `<code>` class attributes so fenced code blocks keep their hint.
fn code_language(dom: &Dom, id: NodeId) -> Option<&str> {
    let check = |node_id: NodeId| -> Option<&str> {
        let class = dom.attr(node_id, "class")?;
        for token in class.split_whitespace() {
            if let Some(lang) = token
                .strip_prefix("language-")
                .or_else(|| token.strip_prefix("lang-"))
            {
                if !lang.is_empty()
                    && lang.bytes().all(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'+' | b'#')
                    })
                {
                    return Some(lang);
                }
            }
        }
        None
    };
    if let Some(lang) = check(id) {
        return Some(lang);
    }
    for &child in dom.children(id) {
        if dom.node(child).tag == "code" {
            if let Some(lang) = check(child) {
                return Some(lang);
            }
        }
    }
    None
}

enum PreFrame {
    Enter(NodeId),
    CloseLineBlock(usize),
}

/// Flatten `<pre>` contents into `buf` so syntax-highlighter wrappers
/// (`<div class="cm-line">`, `<span class="line">`, `<br>`) do not turn into
/// blank lines and trailing double-space hard breaks during HTML->Markdown.
fn flatten_pre_text_into<'a>(
    dom: &Dom,
    excluded: &Exclusions,
    id: NodeId,
    buf: &'a mut String,
    stack: &mut Vec<PreFrame>,
) -> &'a str {
    buf.clear();
    stack.clear();
    for &child in dom.children(id).iter().rev() {
        stack.push(PreFrame::Enter(child));
    }
    while let Some(frame) = stack.pop() {
        match frame {
            PreFrame::CloseLineBlock(before) => {
                if buf.len() > before && !buf.ends_with('\n') {
                    buf.push('\n');
                }
            }
            PreFrame::Enter(cur) => {
                if excluded.contains(cur) {
                    continue;
                }
                let node = dom.node(cur);
                match node.kind {
                    NodeKind::Text => buf.push_str(&node.data),
                    NodeKind::Element => {
                        let tag = node.tag.as_ref();
                        if tag == "br" {
                            buf.push('\n');
                            continue;
                        }
                        let is_line_block = matches!(tag, "div" | "p" | "li" | "tr");
                        let before = buf.len();
                        if is_line_block && !buf.is_empty() && !buf.ends_with('\n') {
                            buf.push('\n');
                        }
                        if is_line_block {
                            stack.push(PreFrame::CloseLineBlock(before));
                        }
                        for &child in dom.children(cur).iter().rev() {
                            stack.push(PreFrame::Enter(child));
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    if buf.as_bytes().contains(&b'\r') {
        let mut normalized = String::with_capacity(buf.len());
        let bytes = buf.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\r' {
                normalized.push('\n');
                if bytes.get(i + 1) == Some(&b'\n') {
                    i += 1;
                }
                i += 1;
            } else {
                let start = i;
                while i < bytes.len() && bytes[i] != b'\r' {
                    i += 1;
                }
                normalized.push_str(&buf[start..i]);
            }
        }
        *buf = normalized;
    }
    buf.trim_matches('\n')
}

/// Maximum open element nesting depth emitted by [`sanitized_html_with_base`] so
/// downstream HTML consumers cannot overflow the stack on adversarial HTML
/// trees (#217). Inner text past this depth is preserved flattened without
/// wrapper tags.
const MAX_HTML_NESTING_DEPTH: usize = 128;

pub(crate) fn sanitized_html_with_base(
    dom: &Dom,
    excluded: &Exclusions,
    id: NodeId,
    base_url: Option<&ParsedBaseUrl>,
) -> String {
    let mut output = String::with_capacity(4096.max(dom.nodes.len() * 16));
    let mut pre_buf = String::new();
    let mut pre_stack = Vec::new();
    let mut link_stack = Vec::new();
    let mut link_text = String::new();
    enum Frame<'a> {
        Enter(NodeId, usize),
        Close(&'a str),
    }
    let mut stack = Vec::with_capacity(64);
    stack.push(Frame::Enter(id, 0));
    while let Some(frame) = stack.pop() {
        match frame {
            Frame::Close(tag) => {
                output.push_str("</");
                output.push_str(tag);
                output.push('>');
            }
            Frame::Enter(cur, depth) => {
                if excluded.contains(cur) {
                    continue;
                }
                let node = dom.node(cur);
                match node.kind {
                    NodeKind::Text => {
                        push_escaped_html(&node.data, &mut output);
                        continue;
                    }
                    NodeKind::Element => {}
                    _ => continue,
                }
                // Limit renderable tags to HTML prose/formatting so a malformed DOM
                // cannot smuggle SVG/XML, foreign content, or custom active elements.
                let tag = node.tag.as_ref();
                if tag == "math"
                    || (!node.attrs.is_empty() && dom.attr(cur, "data-latex").is_some())
                {
                    if let Some((latex, _is_block)) = extract_element_math_latex(dom, cur) {
                        push_escaped_html(&latex, &mut output);
                        continue;
                    }
                }
                if tag == "pre" {
                    let code =
                        flatten_pre_text_into(dom, excluded, cur, &mut pre_buf, &mut pre_stack);
                    if !code.is_empty() {
                        if depth < MAX_HTML_NESTING_DEPTH {
                            output.push_str("<pre><code");
                            if let Some(lang) = code_language(dom, cur) {
                                output.push_str(" class=\"language-");
                                push_escaped_html(lang, &mut output);
                                output.push('"');
                            }
                            output.push('>');
                            push_escaped_html(code, &mut output);
                            output.push_str("</code></pre>");
                        } else {
                            push_escaped_html(code, &mut output);
                        }
                    }
                    continue;
                }
                if tag == "img" && is_badge_or_tracking_img(dom, cur, base_url) {
                    continue;
                }
                if tag == "a" && is_badge_only_link(dom, excluded, cur, base_url, &mut link_stack) {
                    continue;
                }
                if tag == "a"
                    && is_permalink_anchor_link(dom, excluded, cur, &mut link_text, &mut link_stack)
                {
                    continue;
                }
                let allowed = matches!(
                    tag,
                    "a" | "abbr"
                        | "article"
                        | "b"
                        | "blockquote"
                        | "br"
                        | "caption"
                        | "code"
                        | "dd"
                        | "del"
                        | "details"
                        | "div"
                        | "dl"
                        | "dt"
                        | "em"
                        | "figcaption"
                        | "figure"
                        | "h1"
                        | "h2"
                        | "h3"
                        | "h4"
                        | "h5"
                        | "h6"
                        | "hr"
                        | "i"
                        | "img"
                        | "ins"
                        | "kbd"
                        | "li"
                        | "main"
                        | "mark"
                        | "ol"
                        | "p"
                        | "pre"
                        | "q"
                        | "s"
                        | "samp"
                        | "section"
                        | "small"
                        | "span"
                        | "strong"
                        | "sub"
                        | "summary"
                        | "sup"
                        | "table"
                        | "tbody"
                        | "td"
                        | "tfoot"
                        | "th"
                        | "thead"
                        | "time"
                        | "tr"
                        | "u"
                        | "ul"
                        | "var"
                );
                let is_void = matches!(tag, "br" | "hr" | "img");
                let emit_tag = allowed
                    && (depth < MAX_HTML_NESTING_DEPTH || is_void)
                    && !(tag == "a" && is_heading_self_anchor_link(dom, cur, base_url));
                if emit_tag {
                    output.push('<');
                    output.push_str(tag);
                    for (name, value) in &node.attrs {
                        match (tag, name.as_ref()) {
                            ("a", "href") | ("img", "src") => {
                                if let Some(url) = safe_url_ref_with_base(value, base_url) {
                                    output.push(' ');
                                    output.push_str(name);
                                    output.push_str("=\"");
                                    url.push_escaped_html_into(&mut output);
                                    output.push('"');
                                }
                            }
                            ("img", "alt") | (_, "title") | (_, "lang") => {
                                output.push(' ');
                                output.push_str(name);
                                output.push_str("=\"");
                                push_escaped_html(value.as_str(), &mut output);
                                output.push('"');
                            }
                            _ => {}
                        }
                    }
                    output.push('>');
                }
                if !is_void {
                    let child_depth = if emit_tag { depth + 1 } else { depth };
                    if emit_tag {
                        stack.push(Frame::Close(tag));
                    }
                    for &child in dom.children(cur).iter().rev() {
                        stack.push(Frame::Enter(child, child_depth));
                    }
                }
            }
        }
    }
    output
}

const MAX_MD_TABLE_SPAN: usize = 64;

fn parse_md_colspan(attr: Option<&str>) -> usize {
    attr.and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(1)
        .min(MAX_MD_TABLE_SPAN)
}

fn parse_md_rowspan(attr: Option<&str>, remaining_rows: usize) -> usize {
    match attr.and_then(|v| v.trim().parse::<usize>().ok()) {
        Some(0) => remaining_rows.clamp(1, MAX_MD_TABLE_SPAN),
        Some(n) => n.min(MAX_MD_TABLE_SPAN),
        None => 1,
    }
}

/// Format raw LaTeX string into `$...$` (inline) or `$$...$$` (block),
/// avoiding double-wrapping when delimiters are already present.
pub(crate) fn format_latex_math(raw: &str, is_block: bool) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if (trimmed.starts_with("$$") && trimmed.ends_with("$$") && trimmed.len() >= 4)
        || (trimmed.starts_with('$') && trimmed.ends_with('$') && trimmed.len() >= 2)
    {
        return trimmed.to_owned();
    }
    if is_block {
        format!("$${trimmed}$$")
    } else {
        format!("${trimmed}$")
    }
}

fn is_display_math_element(dom: &Dom, id: NodeId) -> bool {
    let node = dom.node(id);
    if dom
        .attr(id, "display")
        .is_some_and(|v| v.eq_ignore_ascii_case("block"))
        || dom
            .attr(id, "mode")
            .is_some_and(|v| v.eq_ignore_ascii_case("display"))
        || dom
            .attr(id, "data-display")
            .is_some_and(|v| v.eq_ignore_ascii_case("block") || v.eq_ignore_ascii_case("true"))
    {
        return true;
    }
    if matches!(node.tag.as_ref(), "div" | "p" | "section" | "figure") {
        return true;
    }
    if let Some(cls) = dom.attr(id, "class") {
        let lower = cls.to_ascii_lowercase();
        if lower.contains("display")
            || lower.contains("math-block")
            || lower.contains("katex-display")
        {
            return true;
        }
    }
    if let Some(parent) = dom.parent(id) {
        if let Some(cls) = dom.attr(parent, "class") {
            let lower = cls.to_ascii_lowercase();
            if lower.contains("katex-display") || lower.contains("mathjax_display") {
                return true;
            }
        }
    }
    false
}

/// Extract LaTeX math from `<math>` (via `<annotation encoding="application/x-tex">`,
/// `data-latex`, `alttext`, or non-annotation MathML fallback) or any element with
/// `data-latex`. Returns `(formatted_latex, is_block)`.
pub(crate) fn extract_element_math_latex(dom: &Dom, id: NodeId) -> Option<(String, bool)> {
    let node = dom.node(id);
    if node.kind != NodeKind::Element {
        return None;
    }
    let tag = node.tag.as_ref();

    // 1. Explicit `data-latex` attribute on any element (KaTeX, MathJax, Notion, etc.)
    if let Some(latex) = dom
        .attr(id, "data-latex")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let is_block = is_display_math_element(dom, id);
        return Some((format_latex_math(latex, is_block), is_block));
    }

    if tag != "math" {
        return None;
    }

    let is_block = is_display_math_element(dom, id);

    // 2. `<annotation encoding="application/x-tex">` (or any encoding containing tex/latex)
    let mut stack: Vec<NodeId> = dom.children(id).iter().copied().rev().collect();
    while let Some(cur) = stack.pop() {
        let cn = dom.node(cur);
        if cn.kind == NodeKind::Element {
            if cn.tag.as_ref() == "annotation" {
                let enc = dom.attr(cur, "encoding").unwrap_or("");
                let enc_lower = enc.to_ascii_lowercase();
                if enc_lower.contains("tex") || enc_lower.contains("latex") {
                    let tex = dom.text_content(cur);
                    let trimmed = tex.trim();
                    if !trimmed.is_empty() {
                        return Some((format_latex_math(trimmed, is_block), is_block));
                    }
                }
            }
            for &ch in dom.children(cur).iter().rev() {
                stack.push(ch);
            }
        }
    }

    // 3. `<math alttext="...">` fallback (common on Wikipedia / MathML)
    if let Some(alt) = dom
        .attr(id, "alttext")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some((format_latex_math(alt, is_block), is_block));
    }

    // 4. Plain MathML text fallback (skipping `<annotation>` / `<annotation-xml>`).
    let mut fallback = String::new();
    let mut fstack: Vec<NodeId> = dom.children(id).iter().copied().rev().collect();
    while let Some(cur) = fstack.pop() {
        let cn = dom.node(cur);
        match cn.kind {
            NodeKind::Text => {
                let t = cn.data.trim();
                if !t.is_empty() {
                    if !fallback.is_empty() {
                        fallback.push(' ');
                    }
                    fallback.push_str(t);
                }
            }
            NodeKind::Element if !matches!(cn.tag.as_ref(), "annotation" | "annotation-xml") => {
                for &ch in dom.children(cur).iter().rev() {
                    fstack.push(ch);
                }
            }
            _ => {}
        }
    }
    if fallback.is_empty() {
        None
    } else {
        Some((format_latex_math(&fallback, is_block), is_block))
    }
}

/// Whether a kept `<table>` sits anywhere below `id`.
fn contains_table(dom: &Dom, excluded: &Exclusions, id: NodeId) -> bool {
    let mut stack: Vec<NodeId> = dom.children(id).to_vec();
    while let Some(cur) = stack.pop() {
        if excluded.contains(cur) || !dom.node(cur).is_element() {
            continue;
        }
        if dom.node(cur).tag == "table" {
            return true;
        }
        stack.extend_from_slice(dom.children(cur));
    }
    false
}

/// A table that arranges the page rather than data: it holds other tables and
/// has no header cell of its own. A pipe table cannot nest, so its cells are
/// rendered as blocks and the inner tables keep their own grids.
fn is_layout_table(dom: &Dom, excluded: &Exclusions, table_id: NodeId) -> bool {
    let has_own_header = || {
        let mut stack: Vec<NodeId> = dom.children(table_id).to_vec();
        while let Some(cur) = stack.pop() {
            if excluded.contains(cur) || !dom.node(cur).is_element() {
                continue;
            }
            match dom.node(cur).tag.as_ref() {
                "th" => return true,
                "thead" | "tbody" | "tfoot" | "tr" => stack.extend_from_slice(dom.children(cur)),
                _ => {}
            }
        }
        false
    };
    contains_table(dom, excluded, table_id) && !has_own_header()
}

/// Render an HTML `<table>` to a rectangular Markdown pipe table with full
/// `colspan` and `rowspan` expansion so no cells are silently dropped.
fn render_markdown_table_grid(
    dom: &Dom,
    excluded: &Exclusions,
    table_id: NodeId,
    base_url: Option<&ParsedBaseUrl>,
) -> Option<String> {
    #[derive(Clone)]
    struct MdGridCell {
        text: String,
        is_th: bool,
    }

    // Collect direct rows in logical section order: thead -> tbody/tr -> tfoot.
    let mut rows: Vec<(bool, NodeId)> = Vec::new(); // (in_thead, tr_id)
    let mut body_rows: Vec<(bool, NodeId)> = Vec::new();
    let mut foot_rows: Vec<(bool, NodeId)> = Vec::new();

    for &child in dom.children(table_id) {
        if excluded.contains(child) || !dom.node(child).is_element() {
            continue;
        }
        match dom.node(child).tag.as_ref() {
            "thead" => {
                for &tr in dom.children(child) {
                    if !excluded.contains(tr)
                        && dom.node(tr).is_element()
                        && dom.node(tr).tag == "tr"
                    {
                        rows.push((true, tr));
                    }
                }
            }
            "tbody" => {
                for &tr in dom.children(child) {
                    if !excluded.contains(tr)
                        && dom.node(tr).is_element()
                        && dom.node(tr).tag == "tr"
                    {
                        body_rows.push((false, tr));
                    }
                }
            }
            "tfoot" => {
                for &tr in dom.children(child) {
                    if !excluded.contains(tr)
                        && dom.node(tr).is_element()
                        && dom.node(tr).tag == "tr"
                    {
                        foot_rows.push((false, tr));
                    }
                }
            }
            "tr" => body_rows.push((false, child)),
            _ => {}
        }
    }
    rows.extend(body_rows);
    rows.extend(foot_rows);

    if rows.is_empty() {
        return None;
    }

    let mut grid: Vec<Vec<Option<MdGridCell>>> = Vec::new();
    let mut row_in_thead: Vec<bool> = Vec::new();

    for (r_idx, &(in_thead, tr_id)) in rows.iter().enumerate() {
        while grid.len() <= r_idx {
            grid.push(Vec::new());
            row_in_thead.push(in_thead);
        }
        row_in_thead[r_idx] = in_thead;

        let mut c_idx = 0usize;
        for &cell_id in dom.children(tr_id) {
            if excluded.contains(cell_id) || !dom.node(cell_id).is_element() {
                continue;
            }
            let tag = dom.node(cell_id).tag.as_ref();
            if tag != "td" && tag != "th" {
                continue;
            }
            let colspan = parse_md_colspan(dom.attr(cell_id, "colspan"));
            let rowspan = parse_md_rowspan(dom.attr(cell_id, "rowspan"), rows.len() - r_idx);
            let cell_md = render_table_cell_md(dom, excluded, cell_id, base_url);

            while c_idx < grid[r_idx].len() && grid[r_idx][c_idx].is_some() {
                c_idx += 1;
            }

            let entry = MdGridCell {
                text: cell_md,
                is_th: tag == "th",
            };
            // A cell holding a whole table fills only its first slot: copying
            // it into every spanned slot multiplies at each nesting level.
            let spanned = if colspan * rowspan > 1 && contains_table(dom, excluded, cell_id) {
                MdGridCell {
                    text: String::new(),
                    is_th: entry.is_th,
                }
            } else {
                entry.clone()
            };
            for r_off in 0..rowspan {
                let tr = r_idx + r_off;
                while grid.len() <= tr {
                    grid.push(Vec::new());
                    row_in_thead.push(in_thead);
                }
                let needed = c_idx + colspan;
                if grid[tr].len() < needed {
                    grid[tr].resize(needed, None);
                }
                for c_off in 0..colspan {
                    if grid[tr][c_idx + c_off].is_none() {
                        let first = r_off == 0 && c_off == 0;
                        let cell = if first { &entry } else { &spanned };
                        grid[tr][c_idx + c_off] = Some(cell.clone());
                    }
                }
            }
            c_idx += colspan;
        }
    }

    let num_cols = grid.iter().map(Vec::len).max().unwrap_or(0);
    if num_cols == 0 {
        return None;
    }

    // Filter out completely empty rows and pad all rows to `num_cols`.
    let mut final_rows: Vec<(bool, bool, Vec<String>)> = Vec::new(); // (in_thead, all_th, cells)
    for (in_thead, mut row) in row_in_thead.into_iter().zip(grid) {
        row.resize(num_cols, None);
        let mut all_th = true;
        let mut has_content = false;
        let mut texts = Vec::with_capacity(num_cols);
        for cell_opt in row {
            match cell_opt {
                Some(cell) => {
                    if !cell.is_th {
                        all_th = false;
                    }
                    if has_non_unicode_ws(&cell.text) {
                        has_content = true;
                    }
                    texts.push(cell.text);
                }
                None => {
                    all_th = false;
                    texts.push(String::new());
                }
            }
        }
        if has_content {
            final_rows.push((in_thead, all_th, texts));
        }
    }

    if final_rows.is_empty() {
        return None;
    }

    let mut out = String::with_capacity(final_rows.len() * num_cols * 16);
    let mut emitted_sep = false;

    for (idx, (in_thead, all_th, cells)) in final_rows.iter().enumerate() {
        out.push('|');
        for cell in cells {
            out.push(' ');
            out.push_str(cell);
            out.push_str(" |");
        }
        out.push('\n');
        // Emit header separator after the last thead row, or after an all-th first row.
        let next_is_thead = final_rows
            .get(idx + 1)
            .is_some_and(|(next_th, _, _)| *next_th);
        if !emitted_sep && ((*in_thead && !next_is_thead) || (!*in_thead && *all_th && idx == 0)) {
            out.push('|');
            for _ in 0..num_cols {
                out.push_str(" --- |");
            }
            out.push('\n');
            emitted_sep = true;
        }
    }

    if out.ends_with('\n') {
        out.pop();
    }
    Some(out)
}

fn render_table_cell_md(
    dom: &Dom,
    excluded: &Exclusions,
    cell_id: NodeId,
    base_url: Option<&ParsedBaseUrl>,
) -> String {
    let mut parts = Vec::new();
    for &child in dom.children(cell_id) {
        if excluded.contains(child) {
            continue;
        }
        let rendered = dom_to_markdown_with_base(dom, excluded, child, base_url);
        if !rendered.is_empty() {
            parts.push(rendered);
        }
    }
    let joined = parts.join(" ");
    let mut cleaned = String::with_capacity(joined.len());
    let mut prev_space = true;
    for ch in joined.chars() {
        if ch == '\n' || ch == '\r' || ch.is_whitespace() {
            if !prev_space {
                cleaned.push(' ');
                prev_space = true;
            }
        } else if ch == '|' {
            cleaned.push_str("\\|");
            prev_space = false;
        } else {
            cleaned.push(ch);
            prev_space = false;
        }
    }
    if cleaned.ends_with(' ') {
        cleaned.pop();
    }
    cleaned
}

/// Single-pass iterative DOM-to-Markdown converter.
///
/// Mirrors `sanitized_html` sanitization rules directly on `rustscrapling_dom::Dom`
/// without serializing intermediate HTML or re-parsing with `html5ever`.
pub(crate) fn dom_to_markdown_with_base(
    dom: &Dom,
    excluded: &Exclusions,
    id: NodeId,
    base_url: Option<&ParsedBaseUrl>,
) -> String {
    #[derive(Clone, Copy)]
    enum ListKind {
        Ul,
        Ol(usize),
    }

    struct MdWriter {
        out: String,
        pending_newlines: usize,
        pending_space: bool,
        blockquote_depth: usize,
        inline_depth: usize,
        code_depth: usize,
        list_stack: Vec<ListKind>,
    }

    impl MdWriter {
        #[inline]
        fn flush_breaks(&mut self) {
            if self.out.is_empty() {
                self.pending_newlines = 0;
                self.pending_space = false;
                return;
            }
            if self.pending_newlines > 0 {
                let n = self.pending_newlines.min(2);
                for _ in 0..n {
                    self.out.push('\n');
                    if self.blockquote_depth > 0 {
                        for _ in 0..self.blockquote_depth {
                            self.out.push_str("> ");
                        }
                    }
                }
                self.pending_newlines = 0;
                self.pending_space = false;
            } else if self.pending_space {
                if !matches!(self.out.as_bytes().last(), Some(b' ' | b'\n')) {
                    self.out.push(' ');
                }
                self.pending_space = false;
            }
        }

        #[inline]
        fn push_block_break(&mut self, n: usize) {
            if self.inline_depth == 0 && !self.out.is_empty() {
                self.pending_newlines = self.pending_newlines.max(n);
                self.pending_space = false;
            }
        }

        fn push_text(&mut self, raw: &str) {
            if self.code_depth > 0 {
                if raw.is_empty() {
                    return;
                }
                self.flush_breaks();
                self.out.push_str(raw);
                return;
            }
            let bytes = raw.as_bytes();
            let len = bytes.len();
            if len == 0 {
                return;
            }
            let starts_ws = unicode_ws_len_at(bytes, 0) != 0;
            let ends_ws = ends_with_unicode_ws(bytes);
            if starts_ws && self.pending_newlines == 0 && !self.out.is_empty() {
                self.pending_space = true;
            }
            let mut i = 0;
            let mut wrote_any = false;
            while i < len {
                while i < len {
                    let ws = unicode_ws_len_at(bytes, i);
                    if ws == 0 {
                        break;
                    }
                    i += ws;
                }
                if i >= len {
                    break;
                }
                let start = i;
                while i < len {
                    let ws = unicode_ws_len_at(bytes, i);
                    if ws != 0 {
                        if bytes[i] == b' ' && i + 1 < len && unicode_ws_len_at(bytes, i + 1) == 0 {
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                if !wrote_any {
                    self.flush_breaks();
                } else {
                    self.out.push(' ');
                }
                self.out.push_str(&raw[start..i]);
                wrote_any = true;
            }
            if ends_ws && self.pending_newlines == 0 && !self.out.is_empty() {
                self.pending_space = true;
            }
        }
    }

    enum Frame<'a> {
        Enter(NodeId, usize),
        CloseBlock(usize),
        CloseHeading,
        CloseWrap(&'static str, usize, usize), // (close_marker, start_len_before_open, open_len)
        CloseCode(usize, usize),
        CloseLink(Option<SafeUrl<'a>>, Option<&'a str>, usize, usize),
        CloseQ,
        CloseBlockquote,
        CloseList,
        CloseLi,
    }

    let mut w = MdWriter {
        out: String::with_capacity(4096.max(dom.nodes.len() * 12)),
        pending_newlines: 0,
        pending_space: false,
        blockquote_depth: 0,
        inline_depth: 0,
        code_depth: 0,
        list_stack: Vec::with_capacity(8),
    };

    let mut pre_buf = String::new();
    let mut pre_stack = Vec::new();
    let mut link_stack = Vec::new();
    let mut link_text = String::new();
    let mut stack = Vec::with_capacity(64);
    stack.push(Frame::Enter(id, 0));

    while let Some(frame) = stack.pop() {
        match frame {
            Frame::CloseBlock(n) => {
                w.push_block_break(n);
            }
            Frame::CloseHeading => {
                w.inline_depth = w.inline_depth.saturating_sub(1);
                w.pending_space = false;
                w.push_block_break(2);
            }
            Frame::CloseWrap(marker, before_open, after_open) => {
                if w.out.len() <= after_open {
                    w.out.truncate(before_open);
                } else {
                    w.pending_space = false;
                    w.out.push_str(marker);
                }
            }
            Frame::CloseCode(before_open, after_open) => {
                w.code_depth = w.code_depth.saturating_sub(1);
                if w.out.len() <= after_open {
                    w.out.truncate(before_open);
                } else {
                    w.out.push('`');
                }
            }
            Frame::CloseLink(href, title, before_open, after_open) => {
                if w.out.len() <= after_open {
                    w.out.truncate(before_open);
                } else if let Some(url) = href {
                    w.pending_space = false;
                    w.out.push_str("](");
                    url.push_into(&mut w.out);
                    if let Some(t) = title {
                        w.out.push_str(" \"");
                        for c in t.chars() {
                            if c == '"' {
                                w.out.push_str("\\\"");
                            } else {
                                w.out.push(c);
                            }
                        }
                        w.out.push('"');
                    }
                    w.out.push(')');
                }
            }
            Frame::CloseQ => {
                w.out.push('"');
            }
            Frame::CloseBlockquote => {
                w.blockquote_depth = w.blockquote_depth.saturating_sub(1);
                w.push_block_break(2);
            }
            Frame::CloseList => {
                w.list_stack.pop();
                if w.list_stack.is_empty() {
                    w.push_block_break(2);
                } else {
                    w.push_block_break(1);
                }
            }
            Frame::CloseLi => {
                w.push_block_break(1);
            }
            Frame::Enter(cur, depth) => {
                if excluded.contains(cur) {
                    continue;
                }
                let node = dom.node(cur);
                match node.kind {
                    NodeKind::Text => {
                        w.push_text(&node.data);
                        continue;
                    }
                    NodeKind::Element => {}
                    _ => continue,
                }
                let tag = node.tag.as_ref();
                // Preserve LaTeX math from `<math>`, `<annotation encoding="application/x-tex">`,
                // and `data-latex` attributes without garbling presentation MathML.
                if tag == "math"
                    || (!node.attrs.is_empty() && dom.attr(cur, "data-latex").is_some())
                {
                    if let Some((latex, is_block)) = extract_element_math_latex(dom, cur) {
                        if is_block && w.inline_depth == 0 {
                            w.push_block_break(2);
                            w.flush_breaks();
                            w.out.push_str(&latex);
                            w.push_block_break(2);
                        } else {
                            w.flush_breaks();
                            w.out.push_str(&latex);
                        }
                        continue;
                    }
                }
                if tag == "pre" {
                    let code =
                        flatten_pre_text_into(dom, excluded, cur, &mut pre_buf, &mut pre_stack);
                    if !code.is_empty() {
                        w.push_block_break(2);
                        w.flush_breaks();
                        let mut max_run = 0usize;
                        let mut run = 0usize;
                        for b in code.bytes() {
                            if b == b'`' {
                                run += 1;
                                max_run = max_run.max(run);
                            } else {
                                run = 0;
                            }
                        }
                        let fence_len = (max_run + 1).max(3);
                        for _ in 0..fence_len {
                            w.out.push('`');
                        }
                        if let Some(lang) = code_language(dom, cur) {
                            w.out.push_str(lang);
                        }
                        w.out.push('\n');
                        w.out.push_str(code);
                        if !code.ends_with('\n') {
                            w.out.push('\n');
                        }
                        for _ in 0..fence_len {
                            w.out.push('`');
                        }
                        w.push_block_break(2);
                    }
                    continue;
                }
                if tag == "img" {
                    if is_badge_or_tracking_img(dom, cur, base_url) {
                        continue;
                    }
                    if let Some(src) = dom
                        .attr(cur, "src")
                        .and_then(|s| safe_url_ref_with_base(s, base_url))
                    {
                        let alt = dom.attr(cur, "alt").unwrap_or("");
                        w.flush_breaks();
                        w.out.push_str("![");
                        w.out.push_str(alt);
                        w.out.push_str("](");
                        src.push_into(&mut w.out);
                        if let Some(title) = dom.attr(cur, "title").filter(|t| !t.is_empty()) {
                            w.out.push_str(" \"");
                            w.out.push_str(title);
                            w.out.push('"');
                        }
                        w.out.push(')');
                    }
                    continue;
                }
                if tag == "a" {
                    if is_badge_only_link(dom, excluded, cur, base_url, &mut link_stack)
                        || is_permalink_anchor_link(
                            dom,
                            excluded,
                            cur,
                            &mut link_text,
                            &mut link_stack,
                        )
                    {
                        continue;
                    }
                    if is_heading_self_anchor_link(dom, cur, base_url) {
                        for &child in dom.children(cur).iter().rev() {
                            stack.push(Frame::Enter(child, depth + 1));
                        }
                        continue;
                    }
                    let safe_href = dom
                        .attr(cur, "href")
                        .and_then(|h| safe_url_ref_with_base(h, base_url));
                    if let Some(href) = safe_href {
                        w.flush_breaks();
                        let before = w.out.len();
                        w.out.push('[');
                        let after = w.out.len();
                        let title = dom.attr(cur, "title").filter(|t| !t.is_empty());
                        stack.push(Frame::CloseLink(Some(href), title, before, after));
                    }
                    for &child in dom.children(cur).iter().rev() {
                        stack.push(Frame::Enter(child, depth + 1));
                    }
                    continue;
                }
                if tag == "br" {
                    if w.inline_depth > 0 {
                        w.pending_space = true;
                    } else if !w.out.is_empty() {
                        w.out.push_str("  \n");
                        w.pending_newlines = 0;
                        w.pending_space = false;
                    }
                    continue;
                }
                if tag == "hr" {
                    w.push_block_break(2);
                    w.flush_breaks();
                    w.out.push_str("---");
                    w.push_block_break(2);
                    continue;
                }

                // Depth cap matching sanitized_html
                if depth >= MAX_HTML_NESTING_DEPTH {
                    for &child in dom.children(cur).iter().rev() {
                        stack.push(Frame::Enter(child, depth));
                    }
                    continue;
                }

                match tag {
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                        let level = (tag.as_bytes()[1] - b'0') as usize;
                        w.push_block_break(2);
                        w.flush_breaks();
                        for _ in 0..level {
                            w.out.push('#');
                        }
                        w.out.push(' ');
                        w.inline_depth += 1;
                        stack.push(Frame::CloseHeading);
                    }
                    "p" | "div" | "section" | "article" | "main" | "figure" | "figcaption"
                    | "details" | "summary" | "dl" | "dt" | "dd" => {
                        w.push_block_break(2);
                        stack.push(Frame::CloseBlock(2));
                    }
                    "blockquote" => {
                        w.push_block_break(2);
                        w.flush_breaks();
                        w.blockquote_depth += 1;
                        w.out.push_str("> ");
                        stack.push(Frame::CloseBlockquote);
                    }
                    "ul" => {
                        if w.list_stack.is_empty() {
                            w.push_block_break(2);
                        } else {
                            w.push_block_break(1);
                        }
                        w.list_stack.push(ListKind::Ul);
                        stack.push(Frame::CloseList);
                    }
                    "ol" => {
                        if w.list_stack.is_empty() {
                            w.push_block_break(2);
                        } else {
                            w.push_block_break(1);
                        }
                        let start = dom
                            .attr(cur, "start")
                            .and_then(|s| s.trim().parse::<usize>().ok())
                            .unwrap_or(1);
                        w.list_stack.push(ListKind::Ol(start));
                        stack.push(Frame::CloseList);
                    }
                    "li" => {
                        w.push_block_break(1);
                        w.flush_breaks();
                        let indent = w.list_stack.len().saturating_sub(1);
                        for _ in 0..indent {
                            w.out.push_str("  ");
                        }
                        match w.list_stack.last_mut() {
                            Some(ListKind::Ol(n)) => {
                                push_usize(*n, &mut w.out);
                                w.out.push_str(". ");
                                *n += 1;
                            }
                            _ => w.out.push_str("* "),
                        }
                        stack.push(Frame::CloseLi);
                    }
                    "strong" | "b" => {
                        w.flush_breaks();
                        let before = w.out.len();
                        w.out.push_str("**");
                        let after = w.out.len();
                        stack.push(Frame::CloseWrap("**", before, after));
                    }
                    "em" | "i" => {
                        w.flush_breaks();
                        let before = w.out.len();
                        w.out.push('*');
                        let after = w.out.len();
                        stack.push(Frame::CloseWrap("*", before, after));
                    }
                    "del" | "s" => {
                        w.flush_breaks();
                        let before = w.out.len();
                        w.out.push_str("~~");
                        let after = w.out.len();
                        stack.push(Frame::CloseWrap("~~", before, after));
                    }
                    "code" | "kbd" | "samp" | "var" => {
                        w.flush_breaks();
                        let before = w.out.len();
                        w.out.push('`');
                        let after = w.out.len();
                        w.code_depth += 1;
                        stack.push(Frame::CloseCode(before, after));
                    }
                    "q" => {
                        w.flush_breaks();
                        w.out.push('"');
                        stack.push(Frame::CloseQ);
                    }
                    "table" => {
                        let grid = if is_layout_table(dom, excluded, cur) {
                            None
                        } else {
                            render_markdown_table_grid(dom, excluded, cur, base_url)
                        };
                        w.push_block_break(2);
                        if let Some(table_md) = grid {
                            for &child in dom.children(cur) {
                                if dom.node(child).tag == "caption" && !excluded.contains(child) {
                                    let caption =
                                        dom_to_markdown_with_base(dom, excluded, child, base_url);
                                    if !caption.is_empty() {
                                        w.flush_breaks();
                                        w.out.push_str(&caption);
                                        w.push_block_break(2);
                                    }
                                }
                            }
                            w.flush_breaks();
                            w.out.push_str(&table_md);
                            w.push_block_break(2);
                            continue;
                        }
                        stack.push(Frame::CloseBlock(2));
                    }
                    // Reached only below a table that has no grid of its own.
                    "caption" | "tr" | "td" | "th" => {
                        w.push_block_break(2);
                        stack.push(Frame::CloseBlock(2));
                    }
                    _ => {}
                }

                for &child in dom.children(cur).iter().rev() {
                    stack.push(Frame::Enter(child, depth + 1));
                }
            }
        }
    }

    while w.out.ends_with('\n') || w.out.ends_with(' ') {
        w.out.pop();
    }
    w.out
}

#[inline]
fn push_usize(mut n: usize, out: &mut String) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    // SAFETY: `buf[i..]` contains only ASCII digits `'0'..='9'`.
    out.push_str(unsafe { std::str::from_utf8_unchecked(&buf[i..]) });
}

#[cfg(test)]
mod nested_table_tests {
    /// Hacker News shape: the page is one table, the stories are another one
    /// inside its cell (#479).
    #[test]
    fn layout_table_keeps_the_tables_inside_its_cells() {
        let md = crate::markdown(
            r#"<body><center><table id="main">
              <tr><td><table><tr><td><a href="https://example.com/nav">Nav</a></td></tr></table></td></tr>
              <tr><td><table>
                <tr><td>1.</td><td><a href="https://example.com/1">First story</a></td></tr>
                <tr><td>2.</td><td><a href="https://example.com/2">Second story</a></td></tr>
              </table></td></tr>
              <tr><td>Footer links</td></tr>
            </table></center></body>"#,
        )
        .unwrap();
        assert_eq!(
            md,
            "| [Nav](https://example.com/nav) |\n\n\
             | 1. | [First story](https://example.com/1) |\n\
             | 2. | [Second story](https://example.com/2) |\n\n\
             Footer links"
        );
    }

    #[test]
    fn article_in_a_layout_cell_keeps_its_data_table_and_headings() {
        let md = crate::markdown(
            "<body><table><tr><td><h1>お知らせ</h1><p>一つ目の段落。</p>\
             <table><tr><th>日付</th><th>内容</th></tr><tr><td>12月18日</td><td>説明会</td></tr></table>\
             <p>二つ目の段落。</p></td></tr></table></body>",
        )
        .unwrap();
        assert_eq!(
            md,
            "# お知らせ\n\n一つ目の段落。\n\n\
             | 日付 | 内容 |\n| --- | --- |\n| 12月18日 | 説明会 |\n\n\
             二つ目の段落。"
        );
    }

    /// A table with header cells stays a grid; the inner table's text moves
    /// into its cell, once, however many columns the cell spans.
    #[test]
    fn data_table_keeps_its_grid_and_the_inner_table_text() {
        for wrap in [("", ""), ("<div>", "</div>")] {
            let md = crate::markdown(&format!(
                "<body><table><tr><th>Key</th><th>Value</th><th>Note</th></tr>\
                 <tr><td>Ports</td><td colspan=\"2\">{}<table><tr><td>inner-a</td><td>inner-b</td></tr></table>{}</td></tr>\
                 </table></body>",
                wrap.0, wrap.1
            ))
            .unwrap();
            assert!(
                md.starts_with("| Key | Value | Note |\n| --- | --- | --- |\n| Ports |"),
                "{md}"
            );
            assert_eq!(md.matches("inner-a").count(), 1, "{md}");
            assert_eq!(md.matches("inner-b").count(), 1, "{md}");
        }
    }

    #[test]
    fn caption_is_kept_above_the_grid() {
        let md = crate::markdown(
            "<body><table><caption>Opening hours</caption>\
             <tr><th>Day</th></tr><tr><td>Monday</td></tr></table></body>",
        )
        .unwrap();
        assert_eq!(md, "Opening hours\n\n| Day |\n| --- |\n| Monday |");
    }
}

#[cfg(test)]
mod markdown_cleanup_tests {
    use crate::{extract, ExtractOptions};

    #[test]
    fn code_blocks_preserve_original_newlines_without_blank_line_inflation() {
        let html = r#"
        <html><body><article>
          <h1>Quick Start</h1>
          <p>Create a button component in React to verify code block formatting.</p>
          <pre><code class="language-jsx"><div class="cm-line"><span>function</span> MyButton() {</div><div class="cm-line">  return (</div><div class="cm-line">    &lt;button&gt;I'm a button&lt;/button&gt;</div><div class="cm-line">  );</div><div class="cm-line">}</div></code></pre>
          <pre><code><span>line1</span><br><span>line2</span><br><span>line3</span></code></pre>
        </article></body></html>
        "#;
        let page = extract(html, ExtractOptions::default()).expect("extract");
        assert!(
            page.markdown.contains(
                "function MyButton() {\n  return (\n    <button>I'm a button</button>\n  );\n}"
            ),
            "unexpected markdown:\n{}",
            page.markdown
        );
        assert!(
            page.markdown.contains("line1\nline2\nline3"),
            "unexpected br-based code block:\n{}",
            page.markdown
        );
        assert!(
            !page.markdown.contains("function MyButton() {  \n"),
            "code block must not insert trailing double spaces:\n{}",
            page.markdown
        );
    }

    #[test]
    fn heading_self_anchor_links_and_cite_notes_are_cleaned() {
        let html = r##"<html><body><main>
            <h1><a class="header" href="#rpit-lifetime-capture-rules">RPIT lifetime capture rules</a></h1>
            <h2><a class="header" href="https://doc.rust-lang.org/edition-guide/rust-2024/rpit.html#summary">Summary</a></h2>
            <p>HTTP/3 uses QUIC<sup><a href="#cite_note-rfc9000-3">[3]</a></sup> over UDP.</p>
            <h3><a href="https://example.com/external">External Heading Link</a></h3>
        </main></body></html>"##;
        let out = crate::extract(
            html,
            crate::ExtractOptions {
                page_url: Some("https://doc.rust-lang.org/edition-guide/rust-2024/rpit.html"),
                ..Default::default()
            },
        )
        .expect("extract");
        let md = &out.markdown;
        assert!(
            md.contains("# RPIT lifetime capture rules"),
            "h1 unwrapped:
{md}"
        );
        assert!(
            md.contains("## Summary"),
            "h2 unwrapped:
{md}"
        );
        assert!(
            !md.contains("#rpit-lifetime-capture-rules"),
            "self-anchor URL leaked:
{md}"
        );
        assert!(
            !md.contains("#cite_note-rfc9000-3"),
            "cite_note URL leaked:
{md}"
        );
        assert!(
            md.contains("https://example.com/external"),
            "external heading link lost:
{md}"
        );
    }

    #[test]
    fn permalink_anchor_links_are_omitted_from_markdown() {
        let html = r##"<html><body><main>
            <h2><a class="doc-anchor" href="#about-quic">§</a>About QUIC</h2>
            <p>QUIC is a multiplexed transport over UDP.<a href="https://www.rfc-editor.org/rfc/rfc9000.html#section-1">¶</a></p>
            <p>See <a href="https://www.rfc-editor.org/rfc/rfc9114.html">RFC 9114</a> for HTTP/3.<a href="#cite_ref-1">↑</a></p>
        </main></body></html>"##;
        let out = crate::extract(
            html,
            crate::ExtractOptions {
                page_url: Some("https://www.rfc-editor.org/rfc/rfc9000.html"),
                ..Default::default()
            },
        )
        .expect("extract");
        let md = &out.markdown;
        assert!(
            md.contains("About QUIC"),
            "heading lost:
{md}"
        );
        assert!(
            !md.contains('§'),
            "section glyph leaked:
{md}"
        );
        assert!(
            !md.contains('¶'),
            "pilcrow glyph leaked:
{md}"
        );
        assert!(
            !md.contains('↑'),
            "up-arrow glyph leaked:
{md}"
        );
        assert!(
            md.contains("[RFC 9114](https://www.rfc-editor.org/rfc/rfc9114.html)"),
            "real link lost:
{md}"
        );
    }

    #[test]
    fn badge_links_and_camo_urls_are_omitted_so_prose_comes_first() {
        let html = r#"
        <html><body><article>
          <p>
            <a href="https://github.com/iiinno/RustScrapling/actions"><img src="https://camo.githubusercontent.com/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/68747470733a2f2f696d672e736869656c64732e696f2f62616467652f43492d70617373696e672d677265656e" data-canonical-src="https://img.shields.io/badge/CI-passing-green" alt="CI"></a>
            <a href="https://crates.io/crates/rustscrapling"><img src="https://img.shields.io/crates/v/rustscrapling.svg" alt="Crates.io"></a>
            <a href="https://github.com/iiinno/RustScrapling/actions/workflows/ci.yml"><img src="https://github.com/iiinno/RustScrapling/actions/workflows/ci.yml/badge.svg" alt="Build"></a>
          </p>
          <h1>RustScrapling</h1>
          <p>High-performance Rust web scraping library with adaptive selectors and stealth browser support.</p>
          <p><img src="https://example.com/diagram.png" alt="Architecture diagram"></p>
          <p><img src="https://camo.githubusercontent.com/abcdef/73637265656e73686f74" data-canonical-src="https://example.com/screenshot.png" alt="Screenshot"></p>
        </article></body></html>
        "#;
        let page = extract(html, ExtractOptions::default()).expect("extract");
        assert!(
            !page
                .markdown
                .contains("camo.githubusercontent.com/0123456789"),
            "camo badge URL leaked into markdown:\n{}",
            page.markdown
        );
        assert!(
            !page.markdown.contains("img.shields.io"),
            "shields.io badge URL leaked into markdown:\n{}",
            page.markdown
        );
        assert!(
            !page.markdown.contains("badge.svg"),
            "workflow badge URL leaked into markdown:\n{}",
            page.markdown
        );
        assert!(
            page.markdown
                .contains("High-performance Rust web scraping library"),
            "article prose missing:\n{}",
            page.markdown
        );
        assert!(
            page.markdown.contains("https://example.com/diagram.png"),
            "regular content image should be preserved:\n{}",
            page.markdown
        );
        assert!(
            page.markdown.contains("camo.githubusercontent.com/abcdef"),
            "a README screenshot served through camo must be kept:\n{}",
            page.markdown
        );
    }

    #[test]
    fn unmarked_donation_newsletter_and_related_blocks_are_stripped_with_stats() {
        let html = r#"
        <html><body><article>
          <h1>Rust Memory Safety in Practice</h1>
          <div class="callout-top">
            <p>Support independent engineering journalism. Please donate today to keep our articles free.</p>
            <a href="https://example.org/donate">Donate now</a>
          </div>
          <p>Ownership and borrowing allow Rust programs to guarantee memory safety at compile time without relying on a tracing garbage collector or runtime reference counting in hot paths.</p>
          <p>In real production services, predictable tail latency comes from eliminating stop-the-world pauses while keeping heap allocations explicit and localized to well-defined arenas.</p>
          <div class="box-signup">
            <h3>Weekly Systems Digest</h3>
            <p>Subscribe to our newsletter for weekly Rust benchmarks and deep dives.</p>
            <form action="/join">
              <input type="email" placeholder="you@example.com">
              <button type="submit">Sign up</button>
            </form>
          </div>
          <div class="more-reading">
            <h3>Related Articles</h3>
            <ul>
              <li><a href="https://example.org/post-1">Understanding Pin and Unpin in Async Rust</a></li>
              <li><a href="https://example.org/post-2">Zero-Copy HTML Parsing Architecture</a></li>
              <li><a href="https://example.org/post-3">Lock-Free Queues Under Contention</a></li>
            </ul>
          </div>
          <div class="jp-support">
            <p>この記事が役に立ったら、ご寄付で活動を応援してください。</p>
            <a href="https://example.org/jp-donate">寄付する</a>
          </div>
        </article></body></html>
        "#;
        let page = extract(html, ExtractOptions::default()).expect("extract");

        // Main article prose is preserved.
        assert!(page.markdown.contains("Ownership and borrowing allow Rust"));
        assert!(page.markdown.contains("predictable tail latency"));
        assert!(page.text.contains("Ownership and borrowing allow Rust"));

        // Unmarked chrome blocks are stripped from both markdown and text.
        assert!(
            !page.markdown.contains("Donate now") && !page.text.contains("Donate now"),
            "donation banner leaked:\nmd:\n{}\ntext:\n{}",
            page.markdown,
            page.text
        );
        assert!(
            !page.markdown.contains("Weekly Systems Digest")
                && !page.text.contains("Weekly Systems Digest"),
            "newsletter signup leaked:\nmd:\n{}\ntext:\n{}",
            page.markdown,
            page.text
        );
        assert!(
            !page.markdown.contains("Related Articles") && !page.text.contains("Related Articles"),
            "related articles leaked:\nmd:\n{}\ntext:\n{}",
            page.markdown,
            page.text
        );
        assert!(
            !page.markdown.contains("ご寄付で活動を応援")
                && !page.text.contains("ご寄付で活動を応援"),
            "Japanese donation banner leaked:\nmd:\n{}\ntext:\n{}",
            page.markdown,
            page.text
        );

        // Stats record count and reasons.
        assert_eq!(
            page.stats.removed_chrome_blocks, 4,
            "stats={:?}",
            page.stats
        );
        assert_eq!(page.stats.removed_chrome_reasons.len(), 4);
        assert!(page
            .stats
            .removed_chrome_reasons
            .iter()
            .any(|r| r.contains("donation")));
        assert!(page
            .stats
            .removed_chrome_reasons
            .iter()
            .any(|r| r.contains("newsletter_signup")));
        assert!(page
            .stats
            .removed_chrome_reasons
            .iter()
            .any(|r| r.contains("related_articles")));
    }

    #[test]
    fn prose_mentioning_donate_or_subscribe_is_preserved_and_zero_stats_omitted_in_json() {
        let html = r#"
        <html><body><article>
          <h1>Open Source Sustainability</h1>
          <p>Many open-source foundations explain how companies can donate engineering time or subscribe to commercial support agreements so core maintainers can fund security audits, continuous integration runners, and long-term maintenance releases.</p>
          <p>When teams evaluate whether to subscribe to a hosted registry or donate directly to upstream crate authors, transparent governance and predictable release cadences matter far more than one-off sponsorship banners.</p>
        </article></body></html>
        "#;
        let page = extract(html, ExtractOptions::default()).expect("extract");

        assert!(
            page.markdown
                .contains("donate engineering time or subscribe"),
            "first prose paragraph was dropped:\n{}",
            page.markdown
        );
        assert!(
            page.markdown
                .contains("donate directly to upstream crate authors"),
            "second prose paragraph was dropped:\n{}",
            page.markdown
        );
        assert_eq!(page.stats.removed_chrome_blocks, 0);
        assert!(page.stats.removed_chrome_reasons.is_empty());

        let json = serde_json::to_string(&page.stats).expect("serialize stats");
        assert!(
            !json.contains("removed_chrome_blocks") && !json.contains("removed_chrome_reasons"),
            "zero chrome removal fields should be omitted from JSON: {json}"
        );
    }

    #[test]
    fn deeply_nested_html_does_not_stack_overflow_and_preserves_text() {
        let depth = 6000;
        let mut html = String::with_capacity(depth * 11 + 64);
        html.push_str("<!doctype html><html><body>");
        for _ in 0..depth {
            html.push_str("<div>");
        }
        html.push_str("<p>deep leaf prose preserved safely</p>");
        for _ in 0..depth {
            html.push_str("</div>");
        }
        html.push_str("</body></html>");
        let page = extract(&html, ExtractOptions::default()).expect("extract deeply nested HTML");
        assert!(
            page.text.contains("deep leaf prose preserved safely"),
            "missing text: {}",
            page.text
        );
        assert!(
            page.markdown.contains("deep leaf prose preserved safely"),
            "missing markdown: {}",
            page.markdown
        );
    }

    #[test]
    fn inline_style_with_multibyte_char_at_important_offset_does_not_panic() {
        // Minimal repro from #235: `ab朝日cdef` is 12 bytes; byte offset 3 falls inside '朝' (bytes 2..5).
        let html = r#"<!doctype html><html><head><title>repro</title></head><body>
<div style="display:ab朝日cdef">hello</div>
<div style="font-family: '朝日新聞明朝', sans-serif">japanese font text</div>
<div style="display: none !important">hidden text</div>
<div style="display: none ! IMPORTANT">hidden upper</div>
<p>some text here</p>
</body></html>"#;
        let page = extract(html, ExtractOptions::default()).expect("extract must not panic");
        assert!(page.text.contains("hello"), "text={}", page.text);
        assert!(
            page.text.contains("japanese font text"),
            "text={}",
            page.text
        );
        assert!(page.text.contains("some text here"), "text={}", page.text);
        assert!(
            page.markdown.contains("some text here"),
            "md={}",
            page.markdown
        );
        assert!(
            !page.text.contains("hidden text"),
            "display:none !important must stay excluded: {}",
            page.text
        );
        assert!(
            !page.text.contains("hidden upper"),
            "display:none ! IMPORTANT must stay excluded: {}",
            page.text
        );

        // Sweep every alignment where `len - 9` lands inside a 2-, 3-, or 4-byte UTF-8 char.
        for pad in 0..8 {
            for sample in ["é", "朝", "𠮟"] {
                let tail = "x".repeat(pad);
                let style = format!("font-family:a{sample}{tail}");
                assert!(!super::inline_style_excludes(&style), "style={style}");
            }
        }
        assert!(super::inline_style_excludes(
            "visibility: hidden ! important"
        ));
        assert!(!super::inline_style_excludes("display: 朝日 !important"));
    }

    #[test]
    fn strips_cookie_banners_sticky_nav_share_widgets_and_empty_wrapper_tables_preserving_signal() {
        let html = r#"<!doctype html>
        <html><body>
          <div class="sticky-nav"><a href="/home">Home</a> <a href="/pricing">Pricing</a> <a href="/docs">Docs</a></div>
          <div class="cookie-banner">We use cookies to improve your experience. <button>Accept all cookies</button> <button>Manage cookies</button></div>
          <div class="right-rail">
            <div class="share-widget"><a href="https://x.com/share">Share on X</a> <a href="https://facebook.com/sharer">Share on Facebook</a></div>
          </div>
          <article>
            <h1>Zero-Allocation HTML to Markdown Pipeline</h1>
            <div>We use cookies to personalize ads and measure traffic. <a href="/cookies">Cookie preferences</a> <button>Accept all</button></div>
            <div>当サイトではクッキーを使用しています。利便性向上のため同意をお願いします。<button>すべて同意</button></div>
            <p>Primary prose explains how buffer-reusing serializers eliminate per-node heap churn while preserving inline citations such as <a href="/docs/rfc-9110">RFC 9110 HTTP Semantics</a> and <a href="https://example.org/spec">the specification</a>.</p>
            <table>
              <tbody>
                <tr><td>   </td><td>&nbsp;</td></tr>
                <tr><td></td><td></td></tr>
              </tbody>
            </table>
            <table>
              <thead>
                <tr><th>Metric</th><th>Before</th><th>After</th></tr>
              </thead>
              <tbody>
                <tr><td></td><td>   </td><td></td></tr>
                <tr><td>Throughput</td><td>15.5 MB/s</td><td>21.0 MB/s</td></tr>
                <tr><td>Allocations</td><td>420/doc</td><td>12/doc</td></tr>
              </tbody>
            </table>
            <pre><code class="language-rust">fn fast_escape(s: &amp;str) -&gt; usize {
    s.len()
}</code></pre>
            <p>日本語の本文でも全角スペース　や改行が適切に正規化され、<a href="/jp/guide">日本語ガイド</a>へのリンクが保持されます。</p>
            <div class="post-share">Share this article: <a href="https://example.com/share">Copy link</a></div>
          </article>
        </body></html>"#;

        let page = extract(
            html,
            ExtractOptions {
                page_url: Some("https://docs.example.com/articles/perf"),
                ..Default::default()
            },
        )
        .expect("extract");

        let md = &page.markdown;

        // Boilerplate and UI chrome must be stripped.
        assert!(
            !md.contains("Accept all cookies"),
            "cookie banner leaked:\n{md}"
        );
        assert!(
            !md.contains("Manage cookies"),
            "cookie banner leaked:\n{md}"
        );
        assert!(
            !md.contains("We use cookies to personalize ads"),
            "unmarked EN cookie banner leaked:\n{md}"
        );
        assert!(
            !md.contains("当サイトではクッキーを使用しています"),
            "unmarked JP cookie banner leaked:\n{md}"
        );
        assert!(!md.contains("Share on X"), "share widget leaked:\n{md}");
        assert!(
            !md.contains("Share this article"),
            "post-share widget leaked:\n{md}"
        );
        assert!(!md.contains("Pricing"), "sticky nav leaked:\n{md}");
        assert!(
            !md.contains("|  |  |"),
            "empty wrapper table or spacer row leaked:\n{md}"
        );

        // Primary prose, inline citations, data table, and code block must be preserved cleanly.
        assert!(
            md.contains("# Zero-Allocation HTML to Markdown Pipeline"),
            "missing heading:\n{md}"
        );
        assert!(
            md.contains("[RFC 9110 HTTP Semantics](https://docs.example.com/docs/rfc-9110)"),
            "root-relative citation link not resolved cleanly:\n{md}"
        );
        assert!(
            md.contains("[the specification](https://example.org/spec)"),
            "absolute citation link missing:\n{md}"
        );
        assert!(
            md.contains("[日本語ガイド](https://docs.example.com/jp/guide)"),
            "Japanese citation link missing:\n{md}"
        );
        assert!(
            md.contains("| Metric | Before | After |"),
            "table header missing:\n{md}"
        );
        assert!(
            md.contains("| Throughput | 15.5 MB/s | 21.0 MB/s |"),
            "table row missing:\n{md}"
        );
        assert!(
            md.contains("| Allocations | 420/doc | 12/doc |"),
            "table row missing:\n{md}"
        );
        assert!(
            md.contains("```rust\nfn fast_escape(s: &str) -> usize {"),
            "code block missing:\n{md}"
        );
        assert!(
            md.contains("日本語の本文でも全角スペース や改行が適切に正規化され"),
            "fullwidth space normalization failed:\n{md}"
        );

        // Verify high LLM information density: output markdown is significantly more compact
        // than raw noisy HTML while retaining 100% of primary signal.
        assert!(
            md.len() * 2 < html.len(),
            "expected high compression / info density (md={} bytes vs html={} bytes)",
            md.len(),
            html.len()
        );
    }
}
