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

impl Exclusions {
    pub(crate) fn new(dom: &Dom) -> Self {
        let mut wraps = vec![false; dom.nodes.len()];
        for &id in dom.descendants_or_self(dom.root).iter().rev() {
            let own = matches!(dom.node(id).tag.as_ref(), "article" | "main")
                || dom.attr(id, "role") == Some("main");
            wraps[id as usize] = own || dom.children(id).iter().any(|&child| wraps[child as usize]);
        }
        Self(
            (0..dom.nodes.len())
                .map(|index| excluded(dom, index as NodeId, wraps[index]))
                .collect(),
        )
    }

    pub(crate) fn contains(&self, id: NodeId) -> bool {
        self.0.get(id as usize).copied().unwrap_or(false)
    }
}

/// `wraps_main` says whether the node is or contains an `<article>`, a
/// `<main>` or a `role="main"` region: the explicit content signals that
/// outrank a name.
fn excluded(dom: &Dom, id: NodeId, wraps_main: bool) -> bool {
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
    if dom.attr(id, "role").is_some_and(|role| {
        matches!(
            role.to_ascii_lowercase().as_str(),
            "navigation"
                | "banner"
                | "contentinfo"
                | "complementary"
                | "search"
                | "dialog"
                | "alertdialog"
        )
    }) {
        return true;
    }
    if let Some(style) = dom.attr(id, "style") {
        let declarations: Vec<String> = style
            .to_ascii_lowercase()
            .split(';')
            .map(|d| d.chars().filter(|c| !c.is_whitespace()).collect::<String>())
            .map(|d| d.trim_end_matches("!important").to_owned())
            .collect();
        if declarations.iter().any(|s| {
            matches!(
                s.as_str(),
                "display:none"
                    | "visibility:hidden"
                    | "content-visibility:hidden"
                    | "opacity:0"
                    | "font-size:0"
            )
        }) {
            return true;
        }
        if declarations
            .iter()
            .any(|s| s == "position:absolute" || s == "position:fixed")
            && declarations.iter().any(|s| {
                s.starts_with("left:-9999")
                    || s.starts_with("top:-9999")
                    || s.starts_with("clip:rect(0")
            })
        {
            return true;
        }
    }
    // Class and id words are a guess; an element that wraps the page's
    // <article> or <main> is the layout around the content, not chrome.
    // Tailwind names its grid templates after their columns
    // (`lg:grid-cols-sidebar-content` on react.dev), and pages wrap the
    // article in `with-sidebar` containers.
    chrome_names(dom, id) && !wraps_main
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

fn has_chrome_word(value: &str) -> bool {
    value
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|token| {
            CHROME_WORDS
                .iter()
                .any(|word| token.eq_ignore_ascii_case(word))
        })
}

fn chrome_names(dom: &Dom, id: NodeId) -> bool {
    if dom.attr(id, "id").is_some_and(has_chrome_word) {
        return true;
    }
    dom.attr(id, "class").is_some_and(|value| {
        value.split_whitespace().any(|name| {
            CHROME_CLASSES
                .iter()
                .any(|word| name.eq_ignore_ascii_case(word))
                || has_chrome_word(name)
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

pub(crate) fn visible_text(dom: &Dom, excluded: &Exclusions, id: NodeId) -> String {
    let mut result = String::new();
    fn walk(dom: &Dom, excluded: &Exclusions, id: NodeId, out: &mut String) {
        if excluded.contains(id) {
            return;
        }
        let node = dom.node(id);
        if node.kind == NodeKind::Text {
            out.push_str(&node.data);
        }
        if node.tag == "br" {
            out.push(' ');
        }
        for &child in dom.children(id) {
            walk(dom, excluded, child, out);
        }
        if BLOCK_TAGS.contains(&node.tag.as_ref()) {
            out.push(' ');
        }
    }
    walk(dom, excluded, id, &mut result);
    normalize(&result)
}

pub(crate) fn normalize(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn plain_text(dom: &Dom, excluded: &Exclusions, id: NodeId) -> String {
    let mut result = String::new();
    fn walk(dom: &Dom, excluded: &Exclusions, id: NodeId, out: &mut String) {
        if excluded.contains(id) {
            return;
        }
        let node = dom.node(id);
        if node.kind == NodeKind::Text {
            out.push_str(&node.data);
        }
        if node.tag == "br" {
            out.push('\n');
        }
        for &child in dom.children(id) {
            walk(dom, excluded, child, out);
        }
        if BLOCK_TAGS.contains(&node.tag.as_ref()) {
            out.push('\n');
        }
    }
    walk(dom, excluded, id, &mut result);
    let mut lines = Vec::new();
    for line in result.lines() {
        let line = normalize(line);
        if !line.is_empty() {
            lines.push(line);
        }
    }
    lines.join("\n")
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// Accept only http(s) URLs, fragments and ordinary relative references.
/// Reject active schemes and malformed control-byte URLs even when the
/// original page supplied them as attributes or entity-escaped values.
pub(crate) fn safe_url(raw: &str, page_url: Option<&str>) -> Option<String> {
    let raw = raw.trim();
    // Browsers normalize backslashes into separators for special schemes.
    // Do not let a seemingly relative URL turn into an authority-bearing URL.
    if raw.is_empty() || raw.chars().any(|c| c.is_control() || c == '\\') {
        return None;
    }
    if let Ok(parsed) = Url::parse(raw) {
        return (matches!(parsed.scheme(), "http" | "https")
            && parsed.username().is_empty()
            && parsed.password().is_none())
        .then(|| parsed.to_string());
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
    if let Some(base) = page_url.and_then(|url| Url::parse(url).ok()).filter(|b| {
        matches!(b.scheme(), "http" | "https") && b.username().is_empty() && b.password().is_none()
    }) {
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

pub(crate) fn sanitized_html(
    dom: &Dom,
    excluded: &Exclusions,
    id: NodeId,
    page_url: Option<&str>,
) -> String {
    let mut output = String::new();
    fn write(
        dom: &Dom,
        excluded: &Exclusions,
        id: NodeId,
        page_url: Option<&str>,
        out: &mut String,
    ) {
        if excluded.contains(id) {
            return;
        }
        let node = dom.node(id);
        match node.kind {
            NodeKind::Text => {
                out.push_str(&escape_html(&node.data));
                return;
            }
            NodeKind::Element => {}
            _ => return,
        }
        // Limit renderable tags to HTML prose/formatting so a malformed DOM
        // cannot smuggle SVG/XML, foreign content, or custom active elements.
        let tag = node.tag.as_ref();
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
        if tag == "img"
            && ["width", "height"].iter().any(|k| {
                dom.attr(id, k)
                    .is_some_and(|v| v.trim() == "0" || v.trim() == "1")
            })
        {
            return;
        }
        if allowed {
            out.push('<');
            out.push_str(tag);
            for (name, value) in &node.attrs {
                let safe_value = match (tag, name.as_ref()) {
                    ("a", "href") | ("img", "src") => safe_url(value, page_url),
                    ("img", "alt") | (_, "title") | (_, "lang") => Some(value.to_string()),
                    _ => None,
                };
                if let Some(value) = safe_value {
                    out.push(' ');
                    out.push_str(name);
                    out.push_str("=\"");
                    out.push_str(&escape_html(&value));
                    out.push('"');
                }
            }
            out.push('>');
        }
        if !matches!(tag, "br" | "hr" | "img") {
            for &child in dom.children(id) {
                write(dom, excluded, child, page_url, out);
            }
            if allowed {
                out.push_str("</");
                out.push_str(tag);
                out.push('>');
            }
        }
    }
    write(dom, excluded, id, page_url, &mut output);
    output
}
