//! Safe rendering into HTML/text. Attribute and URL allow-lists prevent the
//! original HTML from entering a second parser with active markup intact.

use rustscrapling_dom::{Dom, NodeId, NodeKind};
use url::Url;

const BLOCK_TAGS: &[&str] = &[
    "address",
    "article",
    "blockquote",
    "br",
    "dd",
    "div",
    "dl",
    "dt",
    "figcaption",
    "figure",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "hr",
    "li",
    "main",
    "ol",
    "p",
    "pre",
    "section",
    "table",
    "td",
    "th",
    "tr",
    "ul",
];

/// Which nodes are left out of extracted content, decided once per document.
///
/// Whether a node is chrome can depend on its subtree (an `<aside>` or a
/// `sidebar`-named wrapper that holds the `<main>` is kept), so the decision is
/// precomputed bottom-up instead of rescanning a subtree for every ancestor
/// check: that rescan made large pages quadratic.
pub(crate) struct Exclusions(Vec<bool>);

/// Summary of unmarked chrome blocks stripped by [`Exclusions::filter_unmarked_chrome`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RemovedChromeSummary {
    pub(crate) removed_blocks: usize,
    pub(crate) reasons: Vec<String>,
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
        Self::new_with_order(dom).0
    }

    pub(crate) fn new_with_order(dom: &Dom) -> (Self, Vec<NodeId>) {
        let order = dom.descendants_or_self(dom.root);
        let excl = Self::build_with_order(dom, &order, true);
        (excl, order)
    }

    fn build(dom: &Dom, exclude_toc: bool) -> Self {
        let order = dom.descendants_or_self(dom.root);
        Self::build_with_order(dom, &order, exclude_toc)
    }

    fn build_with_order(dom: &Dom, order: &[NodeId], exclude_toc: bool) -> Self {
        let mut wraps = vec![false; dom.nodes.len()];
        for &id in order.iter().rev() {
            let own = matches!(dom.node(id).tag.as_ref(), "article" | "main")
                || dom.attr(id, "role") == Some("main");
            wraps[id as usize] = own || dom.children(id).iter().any(|&child| wraps[child as usize]);
        }
        Self(
            (0..dom.nodes.len())
                .map(|index| excluded(dom, index as NodeId, wraps[index], exclude_toc))
                .collect(),
        )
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
    pub(crate) fn filter_unmarked_chrome(
        &mut self,
        dom: &Dom,
        root: NodeId,
    ) -> RemovedChromeSummary {
        #[derive(Clone, Copy, Default)]
        struct SubtreeMetrics {
            visible_chars: usize,
            link_chars: usize,
            link_count: usize,
            has_protected_tag: bool,
            has_form_control: bool,
            long_prose_paragraphs: usize,
            is_prose_p: bool,
            subtree_end: usize,
        }

        let order = dom.descendants_or_self(root);
        let n_nodes = dom.nodes.len();
        let mut order_index = vec![0usize; n_nodes];
        let mut eff_excluded = vec![false; n_nodes];
        for (idx, &id) in order.iter().enumerate() {
            order_index[id as usize] = idx;
            let parent_excl = if id == root {
                false
            } else {
                dom.parent(id).is_some_and(|p| eff_excluded[p as usize])
            };
            eff_excluded[id as usize] = self.contains(id) || parent_excl;
        }

        let mut scratch_text = String::with_capacity(256);
        let mut scratch_stack = Vec::with_capacity(32);
        let mut metrics = vec![SubtreeMetrics::default(); n_nodes];
        for &id in order.iter().rev() {
            let node = dom.node(id);
            let mut cur = SubtreeMetrics {
                subtree_end: order_index[id as usize],
                ..SubtreeMetrics::default()
            };

            if node.kind == NodeKind::Element {
                let tag = node.tag.as_ref();
                if matches!(tag, "form" | "button" | "select" | "textarea")
                    || (tag == "input"
                        && dom
                            .attr(id, "type")
                            .is_none_or(|t| !t.eq_ignore_ascii_case("hidden")))
                {
                    cur.has_form_control = true;
                }
            }

            let is_excluded = self.contains(id);
            if !is_excluded && node.kind == NodeKind::Text {
                cur.visible_chars = crate::structured::non_whitespace_chars(&node.data);
            }

            if !is_excluded && node.kind == NodeKind::Element {
                let tag = node.tag.as_ref();
                if matches!(
                    tag,
                    "article" | "main" | "h1" | "pre" | "table" | "blockquote"
                ) || dom.attr(id, "role") == Some("main")
                {
                    cur.has_protected_tag = true;
                }
            }

            for &child in dom.children(id) {
                let child_m = metrics[child as usize];
                cur.subtree_end = cur.subtree_end.max(child_m.subtree_end);
                cur.has_form_control |= child_m.has_form_control;
                if !is_excluded {
                    cur.visible_chars += child_m.visible_chars;
                    cur.link_chars += child_m.link_chars;
                    cur.link_count += child_m.link_count;
                    cur.has_protected_tag |= child_m.has_protected_tag;
                    cur.long_prose_paragraphs += child_m.long_prose_paragraphs;
                }
            }

            if !is_excluded && node.kind == NodeKind::Element {
                if node.tag == "a" {
                    cur.link_chars = cur.visible_chars;
                    cur.link_count += 1;
                } else if node.tag == "p" {
                    let non_link = cur.visible_chars.saturating_sub(cur.link_chars);
                    let density = cur.link_chars as f64 / cur.visible_chars.max(1) as f64;
                    if non_link >= 80 && density < 0.35 && !cur.has_form_control {
                        visible_text_into(dom, self, id, &mut scratch_text, &mut scratch_stack);
                        if boilerplate_flags(&scratch_text) == 0 {
                            cur.is_prose_p = true;
                            if non_link >= 120 {
                                cur.long_prose_paragraphs += 1;
                            }
                        }
                    }
                }
            }

            metrics[id as usize] = cur;
        }

        // Locate main-prose boundaries inside `root` so peripheral blocks
        // (before the first or after the last real prose paragraph) get a mild
        // positional signal without misclassifying wrappers that contain prose.
        let mut first_prose_idx: Option<usize> = None;
        let mut last_prose_idx: Option<usize> = None;
        for (idx, &id) in order.iter().enumerate() {
            if !eff_excluded[id as usize] && metrics[id as usize].is_prose_p {
                if first_prose_idx.is_none() {
                    first_prose_idx = Some(idx);
                }
                last_prose_idx = Some(idx);
            }
        }

        // Candidates are collected first and committed together: a page whose
        // "chrome" would be most of its text (a portal of link boxes, a feed of
        // cards with buttons, a landing page that is one signup box) has no
        // other body to keep, so nothing is removed there.
        let mut candidates: Vec<(NodeId, String)> = Vec::new();
        let mut candidate_chars = 0usize;
        let mut covered_until: Option<usize> = None;
        for (idx, &id) in order.iter().enumerate() {
            if id == root || eff_excluded[id as usize] {
                continue;
            }
            if covered_until.is_some_and(|end| idx <= end) {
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

            let m = metrics[id as usize];
            if m.has_protected_tag {
                continue;
            }
            if m.visible_chars == 0 && !m.has_form_control {
                continue;
            }

            let non_link_chars = m.visible_chars.saturating_sub(m.link_chars);
            // Hard conservative prose guards: never drop real article prose or
            // containers holding a substantial prose paragraph.
            if tag == "p" {
                if non_link_chars > 140 && !m.has_form_control {
                    continue;
                }
            } else if non_link_chars > 350 || m.long_prose_paragraphs >= 1 {
                continue;
            }

            block_text_with_controls_into(dom, self, id, &mut scratch_text, &mut scratch_stack);
            let bp_flags = boilerplate_flags(&scratch_text);
            let has_cta_link =
                block_has_cta_link(dom, self, id, &mut scratch_text, &mut scratch_stack);

            // Require an explicit chrome cue (boilerplate keyword or embedded
            // form/button control) so plain link lists / feeds are never dropped.
            if bp_flags == 0 && !(m.has_form_control && non_link_chars <= 160) {
                continue;
            }

            let density = m.link_chars as f64 / m.visible_chars.max(1) as f64;
            let is_before_prose = first_prose_idx.is_some_and(|first| m.subtree_end < first);
            let is_after_prose = last_prose_idx.is_some_and(|last| idx > last);

            let mut score: i32 = 0;
            let mut reasons: Vec<&'static str> = Vec::new();

            if bp_flags != 0 {
                score += 2;
                push_boilerplate_reasons(bp_flags, &mut reasons);
            }
            if m.has_form_control {
                score += 3;
                reasons.push("form_control");
            }
            if has_cta_link {
                score += 2;
                reasons.push("cta_link");
            }
            if (density >= 0.55 && m.link_count >= 2) || (density >= 0.70 && m.link_count >= 1) {
                score += 2;
                reasons.push("high_link_density");
            } else if density >= 0.35 && m.link_count >= 2 {
                score += 1;
                reasons.push("elevated_link_density");
            } else if tag == "p" && density < 0.20 && !m.has_form_control {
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
                candidate_chars += m.visible_chars;
                covered_until = Some(m.subtree_end);
                candidates.push((id, format!("{tag}: {} (score={score})", reasons.join(", "))));
            }
        }

        let root_m = metrics[root as usize];
        if root_m.long_prose_paragraphs == 0 && candidate_chars * 2 >= root_m.visible_chars {
            return RemovedChromeSummary::default();
        }
        let mut summary = RemovedChromeSummary::default();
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

fn contains_ascii_phrase_icase(haystack: &str, phrase_lower: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = phrase_lower.as_bytes();
    if nb.is_empty() {
        return true;
    }
    if hb.len() < nb.len() {
        return false;
    }
    let mut start = 0;
    while start + nb.len() <= hb.len() {
        if hb[start..start + nb.len()].eq_ignore_ascii_case(nb) {
            let before_ok = haystack[..start]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric());
            let after_idx = start + nb.len();
            let after_ok = haystack[after_idx..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_ascii_alphanumeric());
            if before_ok && after_ok {
                return true;
            }
        }
        // Advance to next UTF-8 char boundary
        let ch_len = haystack[start..].chars().next().map_or(1, char::len_utf8);
        start += ch_len;
    }
    false
}

fn boilerplate_flags(text: &str) -> u8 {
    let mut flags = 0u8;
    if contains_ascii_phrase_icase(text, "donate")
        || contains_ascii_phrase_icase(text, "donation")
        || text.contains("ご寄付")
        || text.contains("寄付")
    {
        flags |= BP_DONATION;
    }
    if contains_ascii_phrase_icase(text, "subscribe")
        || contains_ascii_phrase_icase(text, "newsletter")
        || contains_ascii_phrase_icase(text, "sign up")
        || text.contains("ニュースレター")
        || text.contains("登録")
    {
        flags |= BP_NEWSLETTER;
    }
    if contains_ascii_phrase_icase(text, "related articles") || text.contains("関連記事") {
        flags |= BP_RELATED;
    }
    if contains_ascii_phrase_icase(text, "share this") || text.contains("共有") {
        flags |= BP_SHARE;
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
}

/// Collect visible text of a candidate block plus text/labels from embedded
/// `<form>`/`<button>`/`<input>` controls (which `Exclusions::new` excludes).
fn block_text_with_controls_into(
    dom: &Dom,
    excluded: &Exclusions,
    id: NodeId,
    out: &mut String,
    stack: &mut Vec<TextFrame>,
) {
    visible_text_into(dom, excluded, id, out, stack);
    for desc in dom.descendants_or_self(id) {
        let node = dom.node(desc);
        if node.kind != NodeKind::Element {
            continue;
        }
        if node.tag == "button" {
            for child in dom.descendants_or_self(desc) {
                let cnode = dom.node(child);
                if cnode.kind == NodeKind::Text {
                    push_normalized_ws(&cnode.data, out);
                }
            }
        } else if node.tag == "input" {
            for attr in ["placeholder", "value", "aria-label"] {
                if let Some(val) = dom.attr(desc, attr) {
                    push_normalized_ws(val, out);
                }
            }
        }
    }
}

fn block_has_cta_link(
    dom: &Dom,
    excluded: &Exclusions,
    id: NodeId,
    scratch: &mut String,
    stack: &mut Vec<TextFrame>,
) -> bool {
    const ASCII_CTA: &[&str] = &[
        "donate",
        "donation",
        "subscribe",
        "newsletter",
        "sign up",
        "signup",
        "register",
        "share",
        "sharer",
        "tweet",
    ];
    const JP_CTA: &[&str] = &["ご寄付", "寄付", "ニュースレター", "登録", "共有", "シェア"];

    for desc in dom.descendants_or_self(id) {
        if excluded.contains(desc) {
            continue;
        }
        if dom.node(desc).tag != "a" {
            continue;
        }
        visible_text_into(dom, excluded, desc, scratch, stack);
        let href = dom.attr(desc, "href").unwrap_or_default();

        if ASCII_CTA.iter().any(|kw| {
            contains_ascii_phrase_icase(scratch, kw) || contains_ascii_phrase_icase(href, kw)
        }) || JP_CTA
            .iter()
            .any(|kw| scratch.contains(kw) || href.contains(kw))
        {
            return true;
        }
    }
    false
}

fn is_hidden_element(dom: &Dom, id: NodeId) -> bool {
    let node = dom.node(id);
    if dom.attr(id, "hidden").is_some() || dom.attr(id, "inert").is_some() {
        return true;
    }
    // Closed <details> bodies are not visible to the reader. Dropping them
    // also avoids carrying instructions hidden behind collapsed UI
    // (docs/DECISIONS.md D-018).
    if node.tag == "details" && dom.attr(id, "open").is_none() {
        return true;
    }
    if dom
        .attr(id, "aria-hidden")
        .is_some_and(|v| v.eq_ignore_ascii_case("true"))
    {
        return true;
    }
    if let Some(style) = dom.attr(id, "style") {
        if inline_style_excludes(style) {
            return true;
        }
    }
    false
}

/// `wraps_main` says whether the node is or contains an `<article>`, a
/// `<main>` or a `role="main"` region: the explicit content signals that
/// outrank a name.
fn excluded(dom: &Dom, id: NodeId, wraps_main: bool, exclude_toc: bool) -> bool {
    let node = dom.node(id);
    if node.kind != NodeKind::Element {
        return false;
    }
    if matches!(
        node.tag.as_ref(),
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
    if node.tag == "aside" && !wraps_main {
        return true;
    }
    if is_hidden_element(dom, id) {
        return true;
    }
    if dom.attr(id, "role").is_some_and(|role| {
        role.eq_ignore_ascii_case("navigation")
            || role.eq_ignore_ascii_case("banner")
            || role.eq_ignore_ascii_case("contentinfo")
            || role.eq_ignore_ascii_case("complementary")
            || role.eq_ignore_ascii_case("search")
            || role.eq_ignore_ascii_case("dialog")
            || role.eq_ignore_ascii_case("alertdialog")
    }) {
        return true;
    }
    // Class and id words are a guess; an element that wraps the page's
    // <article> or <main> is the layout around the content, not chrome.
    // Tailwind names its grid templates after their columns
    // (`lg:grid-cols-sidebar-content` on react.dev), and pages wrap the
    // article in `with-sidebar` containers.
    chrome_names(dom, id, exclude_toc) && !wraps_main
}

/// Class or id parts that mark site chrome. Every hyphen/underscore separated
/// part is matched, so `current-events-sidebar` and `sidebar-section__data`
/// count; see docs/DECISIONS.md D-018.
const CHROME_WORDS: &[&str] = &[
    "sidebar",
    "navigation",
    "ads",
    "advertisement",
    "advertising",
    "adslot",
    "cookie",
    "newsletter",
    "paywall",
    "popover",
    "modal",
    "promoted",
    "sponsored",
    "breadcrumb",
    "breadcrumbs",
    "pagination",
    "toolbar",
    "sharebar",
    "social",
    "sharing",
    "comments",
    "comment",
    "recommendations",
    "subscribe",
    "subscription",
    "visually",
    "sr",
    "masthead",
    "skip",
    "toc",
];

/// Whole class names only. Matching these inside a longer name drops visible
/// content: usgs.gov wraps data fields in `field--label--hidden`, where only
/// the field label is hidden.
const CHROME_CLASSES: &[&str] = &["hidden", "related"];

fn has_chrome_word(value: &str, exclude_toc: bool) -> bool {
    value
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|token| {
            CHROME_WORDS
                .iter()
                .any(|word| (exclude_toc || *word != "toc") && token.eq_ignore_ascii_case(word))
        })
}

fn chrome_names(dom: &Dom, id: NodeId, exclude_toc: bool) -> bool {
    if dom
        .attr(id, "id")
        .is_some_and(|v| has_chrome_word(v, exclude_toc))
    {
        return true;
    }
    dom.attr(id, "class").is_some_and(|value| {
        value.split_whitespace().any(|name| {
            CHROME_CLASSES
                .iter()
                .any(|word| name.eq_ignore_ascii_case(word))
                || has_chrome_word(name, exclude_toc)
        })
    })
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

#[inline]
fn push_normalized_ws(chunk: &str, out: &mut String) {
    for word in chunk.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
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
                    let mut chars = node.data.chars();
                    let starts_ws = chars.next().is_some_and(char::is_whitespace);
                    let ends_ws = node
                        .data
                        .chars()
                        .next_back()
                        .is_some_and(char::is_whitespace);
                    if starts_ws && !out.is_empty() {
                        need_space = true;
                    }
                    let mut pushed_any = false;
                    for word in node.data.split_whitespace() {
                        if need_space || pushed_any {
                            out.push(' ');
                        }
                        out.push_str(word);
                        need_space = false;
                        pushed_any = true;
                    }
                    if ends_ws && !out.is_empty() {
                        need_space = true;
                    }
                    continue;
                }
                if node.tag == "br" && !out.is_empty() {
                    need_space = true;
                }
                if BLOCK_TAGS.contains(&node.tag.as_ref()) {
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
    let mut out = String::with_capacity(2048);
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
                    let s = &node.data;
                    let mut start = 0usize;
                    let mut idx = 0usize;
                    let bytes = s.as_bytes();
                    while idx < bytes.len() {
                        let ch = s[idx..].chars().next().unwrap();
                        let ch_len = ch.len_utf8();
                        if ch == '\n' || ch == '\r' {
                            if start < idx {
                                for word in s[start..idx].split_whitespace() {
                                    if need_newline {
                                        out.push('\n');
                                        need_newline = false;
                                    } else if need_space {
                                        out.push(' ');
                                    }
                                    out.push_str(word);
                                    need_space = true;
                                }
                            }
                            if ch == '\r' && bytes.get(idx + 1) == Some(&b'\n') {
                                idx += 1;
                            }
                            if !out.is_empty() {
                                need_newline = true;
                                need_space = false;
                            }
                            start = idx + 1;
                        }
                        idx += ch_len;
                    }
                    if start < bytes.len() {
                        let tail = &s[start..];
                        let starts_ws = tail.chars().next().is_some_and(char::is_whitespace);
                        let ends_ws = tail.chars().next_back().is_some_and(char::is_whitespace);
                        if starts_ws && !out.is_empty() && !need_newline {
                            need_space = true;
                        }
                        let mut pushed_any = false;
                        for word in tail.split_whitespace() {
                            if need_newline {
                                out.push('\n');
                                need_newline = false;
                            } else if need_space || pushed_any {
                                out.push(' ');
                                need_space = false;
                            }
                            out.push_str(word);
                            pushed_any = true;
                        }
                        if ends_ws && !out.is_empty() && !need_newline {
                            need_space = true;
                        }
                    }
                    continue;
                }
                if node.tag == "br" && !out.is_empty() {
                    need_newline = true;
                    need_space = false;
                }
                if BLOCK_TAGS.contains(&node.tag.as_ref()) {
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

fn push_escaped_html(text: &str, out: &mut String) {
    let mut last = 0;
    for (i, b) in text.bytes().enumerate() {
        let esc = match b {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            b'\'' => "&#39;",
            _ => continue,
        };
        out.push_str(&text[last..i]);
        out.push_str(esc);
        last = i + 1;
    }
    out.push_str(&text[last..]);
}

/// Zero-allocation check matching `sanitize::excluded`'s inline `style` rules.
fn inline_style_excludes(style: &str) -> bool {
    let mut has_abs_or_fixed = false;
    let mut has_offscreen_or_clip = false;
    for decl in style.split(';') {
        let Some((raw_prop, raw_val)) = decl.split_once(':') else {
            continue;
        };
        let prop = raw_prop.trim();
        let mut val_trimmed = raw_val.trim();
        // Strip trailing `!important` (allowing spaces before/after `!` after whitespace removal).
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
        let prop_eq = |target: &str| {
            let mut it = prop.chars().filter(|c| !c.is_whitespace());
            target
                .chars()
                .all(|t| it.next().is_some_and(|c| c.eq_ignore_ascii_case(&t)))
                && it.next().is_none()
        };
        let val_eq = |target: &str| {
            let mut it = val_trimmed.chars().filter(|c| !c.is_whitespace());
            target
                .chars()
                .all(|t| it.next().is_some_and(|c| c.eq_ignore_ascii_case(&t)))
                && it.next().is_none()
        };
        let val_starts = |prefix: &str| {
            let mut it = val_trimmed.chars().filter(|c| !c.is_whitespace());
            prefix
                .chars()
                .all(|t| it.next().is_some_and(|c| c.eq_ignore_ascii_case(&t)))
        };

        if (prop_eq("display") && val_eq("none"))
            || (prop_eq("visibility") && val_eq("hidden"))
            || (prop_eq("content-visibility") && val_eq("hidden"))
            || (prop_eq("opacity") && val_eq("0"))
            || (prop_eq("font-size") && val_eq("0"))
        {
            return true;
        }
        if prop_eq("position") && (val_eq("absolute") || val_eq("fixed")) {
            has_abs_or_fixed = true;
            if has_offscreen_or_clip {
                return true;
            }
        } else if ((prop_eq("left") || prop_eq("top")) && val_starts("-9999"))
            || (prop_eq("clip") && val_starts("rect(0"))
        {
            has_offscreen_or_clip = true;
            if has_abs_or_fixed {
                return true;
            }
        }
    }
    false
}

/// Accept only http(s) URLs, fragments and ordinary relative references.
/// Reject active schemes and malformed control-byte URLs even when the
/// original page supplied them as attributes or entity-escaped values.
pub(crate) fn safe_url(raw: &str, page_url: Option<&str>) -> Option<String> {
    let parsed_base = page_url.and_then(|url| Url::parse(url).ok()).filter(|b| {
        matches!(b.scheme(), "http" | "https") && b.username().is_empty() && b.password().is_none()
    });
    safe_url_with_base(raw, parsed_base.as_ref())
}

fn safe_url_with_base(raw: &str, base: Option<&Url>) -> Option<String> {
    let raw = raw.trim();
    // Browsers normalize backslashes into separators for special schemes.
    // Do not let a seemingly relative URL turn into an authority-bearing URL.
    if raw.is_empty() || raw.chars().any(|c| c.is_control() || c == '\\') {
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
            .then(|| parsed.to_string());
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
    let first_part = raw.split(['/', '?', '#']).next().unwrap_or_default();
    if first_part.contains(':') {
        return None;
    }
    if let Some(base) = base {
        return base
            .join(raw)
            .ok()
            .filter(|u| {
                matches!(u.scheme(), "http" | "https")
                    && u.username().is_empty()
                    && u.password().is_none()
            })
            .map(|u| u.to_string());
    }
    Some(raw.to_owned())
}

/// True when a URL points to a status badge or GitHub camo proxy image that
/// would otherwise burn hundreds of characters of `max_chars` before the prose.
fn is_badge_url(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    let path_only = lower.split(['?', '#']).next().unwrap_or_default();
    if path_only.ends_with("/badge.svg")
        || path_only.ends_with("/badge.png")
        || path_only.ends_with("/badge")
        || (path_only.contains("/actions/workflows/") && path_only.contains("badge"))
    {
        return true;
    }
    if let Ok(parsed) = Url::parse(&lower) {
        if let Some(host) = parsed.host_str() {
            if matches!(
                host,
                "img.shields.io"
                    | "shields.io"
                    | "badgen.net"
                    | "flat.badgen.net"
                    | "badge.fury.io"
                    | "badges.gitter.im"
                    | "forthebadge.com"
            ) {
                return true;
            }
            if matches!(
                host,
                "codecov.io" | "coveralls.io" | "travis-ci.org" | "travis-ci.com" | "circleci.com"
            ) && path_only.contains("badge")
            {
                return true;
            }
        }
    }
    false
}

/// True when an `<img>` element is a decorative status badge or tracking pixel.
fn is_badge_or_tracking_img(dom: &Dom, id: NodeId, base_url: Option<&Url>) -> bool {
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
    base_url: Option<&Url>,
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
    let mut stack: Vec<NodeId> = children.iter().rev().copied().collect();
    while let Some(child) = stack.pop() {
        if excluded.contains(child) {
            continue;
        }
        let node = dom.node(child);
        match node.kind {
            NodeKind::Text => {
                if node.data.chars().any(|c| !c.is_whitespace()) {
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
fn is_permalink_anchor_link(dom: &Dom, excluded: &Exclusions, id: NodeId) -> bool {
    let Some(href) = dom.attr(id, "href") else {
        return false;
    };
    let href_trimmed = href.trim();
    if !href_trimmed.starts_with('#') && !href_trimmed.contains('#') {
        return false;
    }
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
    let mut text = String::new();
    let mut stack: Vec<NodeId> = children.iter().rev().copied().collect();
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
fn is_heading_self_anchor_link(dom: &Dom, id: NodeId, base_url: Option<&Url>) -> bool {
    let Some(href) = dom.attr(id, "href") else {
        return false;
    };
    let href_trimmed = href.trim();
    let is_same_page_frag = if href_trimmed.starts_with('#') {
        true
    } else if let Some(base) = base_url {
        Url::parse(href_trimmed)
            .or_else(|_| base.join(href_trimmed))
            .is_ok_and(|resolved| {
                resolved.fragment().is_some()
                    && resolved.scheme() == base.scheme()
                    && resolved.host_str() == base.host_str()
                    && resolved.path() == base.path()
            })
    } else {
        false
    };
    if !is_same_page_frag {
        return false;
    }
    let mut cur = dom.node(id).parent;
    for _ in 0..3 {
        let Some(parent_id) = cur else { break };
        let parent = dom.node(parent_id);
        if parent.kind == NodeKind::Element
            && matches!(parent.tag.as_ref(), "h1" | "h2" | "h3" | "h4" | "h5" | "h6")
        {
            return true;
        }
        cur = parent.parent;
    }
    false
}

/// Extract a clean language token (e.g. `language-rust` -> `rust`) from `<pre>`
/// or nested `<code>` class attributes so fenced code blocks keep their hint.
fn code_language(dom: &Dom, id: NodeId) -> Option<String> {
    let check = |node_id: NodeId| -> Option<String> {
        let class = dom.attr(node_id, "class")?;
        for token in class.split_whitespace() {
            if let Some(lang) = token
                .strip_prefix("language-")
                .or_else(|| token.strip_prefix("lang-"))
            {
                if !lang.is_empty()
                    && lang
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+' | '#'))
                {
                    return Some(lang.to_owned());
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

/// Flatten `<pre>` contents to plain code text so syntax-highlighter wrappers
/// (`<div class="cm-line">`, `<span class="line">`, `<br>`) do not turn into
/// blank lines and trailing double-space hard breaks during HTML->Markdown.
fn flatten_pre_text(dom: &Dom, excluded: &Exclusions, id: NodeId) -> String {
    enum Frame {
        Enter(NodeId),
        CloseLineBlock(usize),
    }
    let mut raw = String::new();
    let mut stack: Vec<Frame> = dom
        .children(id)
        .iter()
        .rev()
        .copied()
        .map(Frame::Enter)
        .collect();
    while let Some(frame) = stack.pop() {
        match frame {
            Frame::CloseLineBlock(before) => {
                if raw.len() > before && !raw.ends_with('\n') {
                    raw.push('\n');
                }
            }
            Frame::Enter(cur) => {
                if excluded.contains(cur) {
                    continue;
                }
                let node = dom.node(cur);
                match node.kind {
                    NodeKind::Text => raw.push_str(&node.data),
                    NodeKind::Element => {
                        let tag = node.tag.as_ref();
                        if tag == "br" {
                            raw.push('\n');
                            continue;
                        }
                        let is_line_block = matches!(tag, "div" | "p" | "li" | "tr");
                        let before = raw.len();
                        if is_line_block && !raw.is_empty() && !raw.ends_with('\n') {
                            raw.push('\n');
                        }
                        if is_line_block {
                            stack.push(Frame::CloseLineBlock(before));
                        }
                        for &child in dom.children(cur).iter().rev() {
                            stack.push(Frame::Enter(child));
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    if raw.contains('\r') {
        let mut normalized = String::with_capacity(raw.len());
        let bytes = raw.as_bytes();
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
                normalized.push_str(&raw[start..i]);
            }
        }
        let trimmed = normalized.trim_matches('\n');
        if trimmed.len() == normalized.len() {
            normalized
        } else {
            trimmed.to_owned()
        }
    } else {
        let trimmed = raw.trim_matches('\n');
        if trimmed.len() == raw.len() {
            raw
        } else {
            trimmed.to_owned()
        }
    }
}

/// Maximum open element nesting depth emitted by [`sanitized_html`] so
/// recursive downstream converters (`htmd::convert`) cannot overflow the stack
/// on adversarial HTML trees (#217). Inner text past this depth is preserved
/// flattened without wrapper tags.
const MAX_HTML_NESTING_DEPTH: usize = 128;

pub(crate) fn sanitized_html(
    dom: &Dom,
    excluded: &Exclusions,
    id: NodeId,
    page_url: Option<&str>,
) -> String {
    let parsed_base = page_url.and_then(|url| Url::parse(url).ok()).filter(|b| {
        matches!(b.scheme(), "http" | "https") && b.username().is_empty() && b.password().is_none()
    });
    let base_url = parsed_base.as_ref();
    let mut output = String::with_capacity(4096.max(dom.nodes.len() * 16));
    enum Frame<'a> {
        Enter(NodeId, usize),
        Close(&'a str),
    }
    let mut stack = vec![Frame::Enter(id, 0)];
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
                if tag == "pre" {
                    let code = flatten_pre_text(dom, excluded, cur);
                    if !code.is_empty() {
                        if depth < MAX_HTML_NESTING_DEPTH {
                            output.push_str("<pre><code");
                            if let Some(lang) = code_language(dom, cur) {
                                output.push_str(" class=\"language-");
                                push_escaped_html(&lang, &mut output);
                                output.push('"');
                            }
                            output.push('>');
                            push_escaped_html(&code, &mut output);
                            output.push_str("</code></pre>");
                        } else {
                            push_escaped_html(&code, &mut output);
                        }
                    }
                    continue;
                }
                if tag == "img" && is_badge_or_tracking_img(dom, cur, base_url) {
                    continue;
                }
                if tag == "a" && is_badge_only_link(dom, excluded, cur, base_url) {
                    continue;
                }
                if tag == "a" && is_permalink_anchor_link(dom, excluded, cur) {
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
                        let safe_value: Option<std::borrow::Cow<'_, str>> =
                            match (tag, name.as_ref()) {
                                ("a", "href") | ("img", "src") => {
                                    safe_url_with_base(value, base_url).map(std::borrow::Cow::Owned)
                                }
                                ("img", "alt") | (_, "title") | (_, "lang") => {
                                    Some(std::borrow::Cow::Borrowed(value.as_str()))
                                }
                                _ => None,
                            };
                        if let Some(value) = safe_value {
                            output.push(' ');
                            output.push_str(name);
                            output.push_str("=\"");
                            push_escaped_html(&value, &mut output);
                            output.push('"');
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

/// Single-pass iterative DOM-to-Markdown converter.
///
/// Mirrors `sanitized_html` + `htmd::convert` rules directly on `rustscrapling_dom::Dom`
/// without serializing intermediate HTML or re-parsing with `html5ever`.
pub(crate) fn dom_to_markdown(
    dom: &Dom,
    excluded: &Exclusions,
    id: NodeId,
    page_url: Option<&str>,
) -> String {
    let parsed_base = page_url.and_then(|url| Url::parse(url).ok()).filter(|b| {
        matches!(b.scheme(), "http" | "https") && b.username().is_empty() && b.password().is_none()
    });
    let base_url = parsed_base.as_ref();

    #[derive(Clone, Copy)]
    enum ListKind {
        Ul,
        Ol(usize),
    }

    #[derive(Clone, Copy)]
    struct TableState {
        in_thead: bool,
        emitted_header_sep: bool,
        row_cols: usize,
        row_is_th_only: bool,
    }

    struct MdWriter {
        out: String,
        pending_newlines: usize,
        pending_space: bool,
        blockquote_depth: usize,
        inline_depth: usize,
        code_depth: usize,
        list_stack: Vec<ListKind>,
        table: Option<TableState>,
    }

    impl MdWriter {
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
                if !self.out.ends_with([' ', '\n']) {
                    self.out.push(' ');
                }
                self.pending_space = false;
            }
        }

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
            let starts_ws = raw.chars().next().is_some_and(char::is_whitespace);
            let ends_ws = raw.chars().next_back().is_some_and(char::is_whitespace);
            if starts_ws && self.pending_newlines == 0 && !self.out.is_empty() {
                self.pending_space = true;
            }
            let mut wrote_any = false;
            for word in raw.split_whitespace() {
                if !wrote_any {
                    self.flush_breaks();
                } else {
                    self.out.push(' ');
                }
                self.out.push_str(word);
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
        CloseLink(Option<String>, Option<&'a str>, usize, usize),
        CloseQ,
        CloseBlockquote,
        CloseList,
        CloseLi,
        CloseTable,
        CloseThead,
        CloseTr,
        CloseCell(usize), // start_len
    }

    let mut w = MdWriter {
        out: String::with_capacity(4096.max(dom.nodes.len() * 12)),
        pending_newlines: 0,
        pending_space: false,
        blockquote_depth: 0,
        inline_depth: 0,
        code_depth: 0,
        list_stack: Vec::new(),
        table: None,
    };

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
                // If heading had no content after `# `, trim the `# ` prefix.
                if w.out.ends_with("# ") {
                    let trimmed = w.out.trim_end_matches('#').trim_end_matches(' ');
                    let _ = trimmed;
                }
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
                    w.out.push_str(&url);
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
            Frame::CloseTable => {
                w.table = None;
                w.push_block_break(2);
            }
            Frame::CloseThead => {
                if let Some(t) = w.table.as_mut() {
                    t.in_thead = false;
                }
            }
            Frame::CloseTr => {
                w.inline_depth = w.inline_depth.saturating_sub(1);
                if let Some(t) = w.table.as_mut() {
                    if t.row_cols > 0 {
                        w.out.push('\n');
                        if !t.emitted_header_sep && (t.in_thead || t.row_is_th_only) {
                            w.out.push('|');
                            for _ in 0..t.row_cols {
                                w.out.push_str(" --- |");
                            }
                            w.out.push('\n');
                            t.emitted_header_sep = true;
                        } else if !t.emitted_header_sep {
                            // First body row without thead: still emit separator after first row
                            // if needed, or just mark emitted.
                            t.emitted_header_sep = true;
                        }
                    }
                    t.row_cols = 0;
                    t.row_is_th_only = true;
                }
                w.pending_newlines = 0;
                w.pending_space = false;
            }
            Frame::CloseCell(start_len) => {
                w.inline_depth = w.inline_depth.saturating_sub(1);
                // Replace any newlines inside cell with spaces
                if w.out.len() > start_len && w.out[start_len..].contains('\n') {
                    let fixed = w.out[start_len..].replace('\n', " ");
                    w.out.truncate(start_len);
                    w.out.push_str(fixed.trim());
                }
                w.out.push_str(" |");
                w.pending_space = false;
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
                if tag == "pre" {
                    let code = flatten_pre_text(dom, excluded, cur);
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
                            w.out.push_str(&lang);
                        }
                        w.out.push('\n');
                        w.out.push_str(&code);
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
                        .and_then(|s| safe_url_with_base(s, base_url))
                    {
                        let alt = dom.attr(cur, "alt").unwrap_or("");
                        w.flush_breaks();
                        w.out.push_str("![");
                        w.out.push_str(alt);
                        w.out.push_str("](");
                        w.out.push_str(&src);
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
                    if is_badge_only_link(dom, excluded, cur, base_url)
                        || is_permalink_anchor_link(dom, excluded, cur)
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
                        .and_then(|h| safe_url_with_base(h, base_url));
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
                                use std::fmt::Write;
                                let _ = write!(w.out, "{}. ", *n);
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
                        w.push_block_break(2);
                        w.table = Some(TableState {
                            in_thead: false,
                            emitted_header_sep: false,
                            row_cols: 0,
                            row_is_th_only: true,
                        });
                        stack.push(Frame::CloseTable);
                    }
                    "thead" => {
                        if let Some(t) = w.table.as_mut() {
                            t.in_thead = true;
                        }
                        stack.push(Frame::CloseThead);
                    }
                    "tr" => {
                        w.flush_breaks();
                        w.inline_depth += 1;
                        if let Some(t) = w.table.as_mut() {
                            t.row_cols = 0;
                            t.row_is_th_only = true;
                        }
                        w.out.push('|');
                        stack.push(Frame::CloseTr);
                    }
                    "th" | "td" => {
                        w.inline_depth += 1;
                        if let Some(t) = w.table.as_mut() {
                            t.row_cols += 1;
                            if tag == "td" {
                                t.row_is_th_only = false;
                            }
                        }
                        w.out.push(' ');
                        w.pending_space = false;
                        w.pending_newlines = 0;
                        let start_len = w.out.len();
                        stack.push(Frame::CloseCell(start_len));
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
}
