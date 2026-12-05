//! Arena DOM for RustScrapling (Plan section 5 and 8).
//!
//! All nodes live in one `Vec<Node>` and are referenced by `NodeId`.
//! Text is stored as dedicated text nodes, mirroring how libxml2 sees a
//! tree, so the lxml notions of an element's `text` (the text node before
//! its first child element) and `tail` (the text node right after an
//! element, as a child of its parent) can be reproduced exactly.

pub type NodeId = u32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    Document,
    Element,
    Text,
    Comment,
    Doctype,
}

#[derive(Debug, Clone)]
pub struct Node {
    pub kind: NodeKind,
    /// Element tag name, lowercased. Empty for non-element nodes.
    pub tag: Cow<'static, str>,
    /// Attributes in source order (order matters for adaptive fingerprints).
    pub attrs: AttrList,
    /// Character data for text, comment and doctype nodes.
    pub data: DomStr,
    pub parent: Option<NodeId>,
    pub children: ChildList,
    /// Bit `i` is set when attribute `i` (< 64) was written without a value
    /// (`<slot hidden>`); libxml2's HTML serializer prints those minimized.
    pub valueless_attrs: u64,
}

impl Node {
    fn new(kind: NodeKind) -> Self {
        Node {
            kind,
            tag: Cow::Borrowed(""),
            attrs: AttrList::new(),
            data: DomStr::new(),
            parent: None,
            children: SmallVec::new(),
            valueless_attrs: 0,
        }
    }

    pub fn is_element(&self) -> bool {
        self.kind == NodeKind::Element
    }
}

#[derive(Debug, Clone)]
pub struct Dom {
    pub nodes: Vec<Node>,
    /// The document node.
    pub root: NodeId,
}

impl Default for Dom {
    fn default() -> Self {
        Self::new()
    }
}

impl Dom {
    pub fn new() -> Self {
        let mut dom = Dom {
            nodes: Vec::new(),
            root: 0,
        };
        dom.root = dom.push(Node::new(NodeKind::Document));
        dom
    }

    fn push(&mut self, node: Node) -> NodeId {
        let id = self.nodes.len() as NodeId;
        self.nodes.push(node);
        id
    }

    /// Append a child node under `parent` and return its id.
    pub fn append_child(&mut self, parent: NodeId, mut node: Node) -> NodeId {
        node.parent = Some(parent);
        let id = self.push(node);
        self.nodes[parent as usize].children.push(id);
        id
    }

    pub fn add_element(
        &mut self,
        parent: NodeId,
        tag: &str,
        attrs: Vec<(String, String)>,
    ) -> NodeId {
        let mut node = Node::new(NodeKind::Element);
        node.tag = intern_tag_lower(tag);
        node.attrs = convert_attrs(attrs);
        self.append_child(parent, node)
    }

    /// Create a node that is not attached anywhere yet.
    pub fn create_detached(&mut self, kind: NodeKind) -> NodeId {
        self.push(Node::new(kind))
    }

    pub fn create_detached_element(&mut self, tag: &str, attrs: Vec<(String, String)>) -> NodeId {
        let mut node = Node::new(NodeKind::Element);
        node.tag = intern_tag_lower(tag);
        node.attrs = convert_attrs(attrs);
        self.push(node)
    }

    /// Attach a detached node as the last child of `parent`.
    pub fn attach(&mut self, parent: NodeId, child: NodeId) {
        self.detach(child);
        self.nodes[child as usize].parent = Some(parent);
        self.nodes[parent as usize].children.push(child);
    }

    /// Attach a detached node immediately before `sibling`.
    pub fn insert_before(&mut self, sibling: NodeId, child: NodeId) {
        let parent = self.nodes[sibling as usize]
            .parent
            .expect("insert_before: sibling has no parent");
        self.detach(child);
        let siblings = &mut self.nodes[parent as usize].children;
        let pos = siblings
            .iter()
            .position(|&s| s == sibling)
            .expect("insert_before: sibling not in parent");
        siblings.insert(pos, child);
        self.nodes[child as usize].parent = Some(parent);
    }

    /// Remove a node from its parent (the node stays in the arena).
    pub fn detach(&mut self, child: NodeId) {
        if let Some(parent) = self.nodes[child as usize].parent.take() {
            self.nodes[parent as usize].children.retain(|c| *c != child);
        }
    }

    /// Insert character data immediately before `sibling`, merging into
    /// a preceding text sibling when one exists.
    pub fn insert_text_before(&mut self, sibling: NodeId, data: &str) {
        let parent = self.nodes[sibling as usize]
            .parent
            .expect("insert_text_before: sibling has no parent");
        let (pos, prev_text) = {
            let siblings = &self.nodes[parent as usize].children;
            let pos = siblings
                .iter()
                .position(|&s| s == sibling)
                .expect("insert_text_before: sibling not in parent");
            let prev_text = if pos > 0 {
                let prev = siblings[pos - 1];
                (self.nodes[prev as usize].kind == NodeKind::Text).then_some(prev)
            } else {
                None
            };
            (pos, prev_text)
        };
        if let Some(prev) = prev_text {
            self.nodes[prev as usize].data.push_str(data);
            return;
        }
        let mut node = Node::new(NodeKind::Text);
        node.data = DomStr::from_str_slice(data);
        let id = self.push(node);
        self.nodes[id as usize].parent = Some(parent);
        self.nodes[parent as usize].children.insert(pos, id);
    }

    pub fn add_text(&mut self, parent: NodeId, data: &str) -> NodeId {
        // Consecutive character data is merged into one text node, the way
        // libxml2 and html5ever both coalesce adjacent text.
        if let Some(&last) = self.nodes[parent as usize].children.last() {
            if self.nodes[last as usize].kind == NodeKind::Text {
                self.nodes[last as usize].data.push_str(data);
                return last;
            }
        }
        let mut node = Node::new(NodeKind::Text);
        node.data = DomStr::from_str_slice(data);
        self.append_child(parent, node)
    }

    pub fn add_comment(&mut self, parent: NodeId, data: &str) -> NodeId {
        let mut node = Node::new(NodeKind::Comment);
        node.data = DomStr::from_str_slice(data);
        self.append_child(parent, node)
    }

    pub fn add_doctype(&mut self, parent: NodeId, data: &str) -> NodeId {
        let mut node = Node::new(NodeKind::Doctype);
        node.data = DomStr::from_str_slice(data);
        self.append_child(parent, node)
    }

    pub fn node(&self, id: NodeId) -> &Node {
        &self.nodes[id as usize]
    }

    pub fn parent(&self, id: NodeId) -> Option<NodeId> {
        self.node(id).parent
    }

    pub fn children(&self, id: NodeId) -> &[NodeId] {
        &self.node(id).children
    }

    pub fn document_element(&self) -> Option<NodeId> {
        self.children(self.root)
            .iter()
            .copied()
            .find(|&c| self.node(c).is_element())
    }

    pub fn attr(&self, id: NodeId, name: &str) -> Option<&str> {
        self.node(id)
            .attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn element_children(&self, id: NodeId) -> Vec<NodeId> {
        self.children(id)
            .iter()
            .copied()
            .filter(|&c| self.node(c).is_element())
            .collect()
    }

    /// Element siblings including `id` itself (elements only), in order.
    pub fn element_siblings(&self, id: NodeId) -> Vec<NodeId> {
        match self.parent(id) {
            Some(p) => self.element_children(p),
            None => vec![id],
        }
    }

    pub fn next_element_sibling(&self, id: NodeId) -> Option<NodeId> {
        let parent = self.parent(id)?;
        let sibs = self.children(parent);
        let pos = sibs.iter().position(|&s| s == id)?;
        sibs[pos + 1..]
            .iter()
            .copied()
            .find(|&s| self.node(s).is_element())
    }

    pub fn prev_element_sibling(&self, id: NodeId) -> Option<NodeId> {
        let parent = self.parent(id)?;
        let sibs = self.children(parent);
        let pos = sibs.iter().position(|&s| s == id)?;
        sibs[..pos]
            .iter()
            .rev()
            .copied()
            .find(|&s| self.node(s).is_element())
    }

    /// lxml `.text`: content of the first child when it is a text node.
    pub fn text(&self, id: NodeId) -> Option<&str> {
        let first = self.children(id).first().copied()?;
        let node = self.node(first);
        if node.kind == NodeKind::Text {
            Some(&node.data)
        } else {
            None
        }
    }

    /// lxml `.tail`: content of the next sibling when it is a text node.
    pub fn tail(&self, id: NodeId) -> Option<&str> {
        let parent = self.parent(id)?;
        let sibs = self.children(parent);
        let pos = sibs.iter().position(|&s| s == id)?;
        let next = sibs.get(pos + 1).copied()?;
        let node = self.node(next);
        if node.kind == NodeKind::Text {
            Some(&node.data)
        } else {
            None
        }
    }

    /// All descendant character data concatenated in document order.
    /// Comment content is excluded, matching lxml `text_content()` closely
    /// enough for extraction use; script and style text is included.
    pub fn text_content(&self, id: NodeId) -> String {
        let mut out = String::new();
        self.collect_text(id, &mut out);
        out
    }

    fn collect_text(&self, id: NodeId, out: &mut String) {
        for &child in self.children(id) {
            let node = self.node(child);
            match node.kind {
                NodeKind::Text => out.push_str(&node.data),
                NodeKind::Element => self.collect_text(child, out),
                _ => {}
            }
        }
    }

    /// Every node in document order (pre-order), starting at `id`.
    /// Iterative so arbitrarily deep HTML trees cannot overflow the stack (#217).
    pub fn descendants_or_self(&self, id: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        let mut stack = vec![id];
        while let Some(cur) = stack.pop() {
            out.push(cur);
            for &child in self.children(cur).iter().rev() {
                stack.push(child);
            }
        }
        out
    }

    pub fn ancestors(&self, id: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        let mut cur = self.parent(id);
        while let Some(p) = cur {
            out.push(p);
            cur = self.parent(p);
        }
        out
    }

    pub fn element_count(&self) -> usize {
        self.nodes.iter().filter(|n| n.is_element()).count()
    }

    /// 1-based index of `id` among same-tag element siblings (0 when not an
    /// element). Used by generated XPath and by fixture identities.
    pub fn same_tag_index(&self, id: NodeId) -> usize {
        let node = self.node(id);
        if !node.is_element() {
            return 0;
        }
        let Some(parent) = self.parent(id) else {
            return 1;
        };
        let mut idx = 0;
        for &sib in self.children(parent) {
            let snode = self.node(sib);
            if snode.is_element() && snode.tag == node.tag {
                idx += 1;
            }
            if sib == id {
                return idx;
            }
        }
        idx
    }

    /// Absolute element path like `/html/body/div[2]/span`, where `[n]` is
    /// the 1-based same-tag index and is omitted when it is 1 and the tag
    /// is unique among siblings. This matches the shape of generated full
    /// XPath selectors closely enough to identify elements in fixtures.
    pub fn element_path(&self, id: NodeId) -> String {
        let mut parts: Vec<String> = Vec::new();
        let mut cur = Some(id);
        while let Some(n) = cur {
            let node = self.node(n);
            if node.is_element() {
                let mut total = 0usize;
                let mut idx = 0usize;
                if let Some(parent) = self.parent(n) {
                    for &s in self.children(parent) {
                        let snode = self.node(s);
                        if snode.is_element() && snode.tag == node.tag {
                            total += 1;
                            if s == n {
                                idx = total;
                            }
                        }
                    }
                } else {
                    total = 1;
                    idx = 1;
                }
                if total > 1 {
                    parts.push(format!("{}[{}]", node.tag, idx));
                } else {
                    parts.push(node.tag.to_string());
                }
            }
            cur = self.parent(n);
        }
        parts.reverse();
        format!("/{}", parts.join("/"))
    }

    /// Create a DOM with preallocated node storage to reduce reallocations during parsing.
    pub fn with_capacity(node_capacity: usize) -> Self {
        let mut dom = Dom {
            nodes: Vec::with_capacity(node_capacity.max(1)),
            root: 0,
        };
        dom.root = dom.push(Node::new(NodeKind::Document));
        dom
    }

    pub(crate) fn add_element_owned(
        &mut self,
        parent: NodeId,
        tag: Cow<'static, str>,
        attrs: AttrList,
        valueless_attrs: u64,
    ) -> NodeId {
        let mut node = Node::new(NodeKind::Element);
        node.tag = tag;
        node.attrs = attrs;
        node.valueless_attrs = valueless_attrs;
        self.append_child(parent, node)
    }

    pub(crate) fn create_detached_element_owned(
        &mut self,
        tag: Cow<'static, str>,
        attrs: AttrList,
    ) -> NodeId {
        let mut node = Node::new(NodeKind::Element);
        node.tag = tag;
        node.attrs = attrs;
        self.push(node)
    }

    /// Return a node's attributes as owned `(String, String)` pairs.
    pub fn attrs_owned(&self, id: NodeId) -> Vec<(String, String)> {
        self.node(id)
            .attrs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    pub(crate) fn add_text_cow(
        &mut self,
        parent: NodeId,
        data: std::borrow::Cow<'_, str>,
    ) -> NodeId {
        if let Some(&last) = self.nodes[parent as usize].children.last() {
            if self.nodes[last as usize].kind == NodeKind::Text {
                self.nodes[last as usize].data.push_str(&data);
                return last;
            }
        }
        let mut node = Node::new(NodeKind::Text);
        node.data = DomStr::from(data);
        self.append_child(parent, node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> (Dom, NodeId, NodeId) {
        let mut dom = Dom::new();
        let html = dom.add_element(dom.root, "html", vec![]);
        let body = dom.add_element(html, "body", vec![]);
        let div = dom.add_element(body, "div", vec![("id".to_string(), "x".to_string())]);
        dom.add_text(div, "before");
        let span = dom.add_element(div, "span", vec![]);
        dom.add_text(span, "inner");
        dom.add_text(div, "after");
        (dom, div, span)
    }

    #[test]
    fn text_and_tail_follow_lxml() {
        let (dom, div, span) = sample();
        assert_eq!(dom.text(div), Some("before"));
        assert_eq!(dom.text(span), Some("inner"));
        assert_eq!(dom.tail(span), Some("after"));
        assert_eq!(dom.tail(div), None);
    }

    #[test]
    fn text_content_concatenates() {
        let (dom, div, _) = sample();
        assert_eq!(dom.text_content(div), "beforeinnerafter");
    }

    #[test]
    fn element_path_uses_same_tag_index() {
        let mut dom = Dom::new();
        let html = dom.add_element(dom.root, "html", vec![]);
        let body = dom.add_element(html, "body", vec![]);
        let _d1 = dom.add_element(body, "div", vec![]);
        let d2 = dom.add_element(body, "div", vec![]);
        assert_eq!(dom.element_path(d2), "/html/body/div[2]");
    }
}

/// Intern common HTML5 tag names as `&'static str` to avoid heap allocation per element.
#[inline]
pub(crate) fn intern_tag(tag: &str) -> Cow<'static, str> {
    if let Some(s) = static_tag(tag) {
        return Cow::Borrowed(s);
    }
    if tag.bytes().any(|b| b.is_ascii_uppercase()) {
        let lower = tag.to_ascii_lowercase();
        if let Some(s) = static_tag(&lower) {
            Cow::Borrowed(s)
        } else {
            Cow::Owned(lower)
        }
    } else {
        Cow::Owned(tag.to_owned())
    }
}

#[inline]
pub(crate) fn intern_tag_lower(tag: &str) -> Cow<'static, str> {
    intern_tag(tag)
}

#[inline]
fn static_tag(tag: &str) -> Option<&'static str> {
    Some(match tag {
        "a" => "a",
        "abbr" => "abbr",
        "address" => "address",
        "area" => "area",
        "article" => "article",
        "aside" => "aside",
        "audio" => "audio",
        "b" => "b",
        "base" => "base",
        "bdi" => "bdi",
        "bdo" => "bdo",
        "blockquote" => "blockquote",
        "body" => "body",
        "br" => "br",
        "button" => "button",
        "canvas" => "canvas",
        "caption" => "caption",
        "cite" => "cite",
        "code" => "code",
        "col" => "col",
        "colgroup" => "colgroup",
        "data" => "data",
        "datalist" => "datalist",
        "dd" => "dd",
        "del" => "del",
        "details" => "details",
        "dfn" => "dfn",
        "dialog" => "dialog",
        "div" => "div",
        "dl" => "dl",
        "dt" => "dt",
        "em" => "em",
        "embed" => "embed",
        "fieldset" => "fieldset",
        "figcaption" => "figcaption",
        "figure" => "figure",
        "footer" => "footer",
        "form" => "form",
        "h1" => "h1",
        "h2" => "h2",
        "h3" => "h3",
        "h4" => "h4",
        "h5" => "h5",
        "h6" => "h6",
        "head" => "head",
        "header" => "header",
        "hgroup" => "hgroup",
        "hr" => "hr",
        "html" => "html",
        "i" => "i",
        "iframe" => "iframe",
        "img" => "img",
        "input" => "input",
        "ins" => "ins",
        "kbd" => "kbd",
        "label" => "label",
        "legend" => "legend",
        "li" => "li",
        "link" => "link",
        "main" => "main",
        "map" => "map",
        "mark" => "mark",
        "menu" => "menu",
        "meta" => "meta",
        "meter" => "meter",
        "nav" => "nav",
        "noscript" => "noscript",
        "object" => "object",
        "ol" => "ol",
        "optgroup" => "optgroup",
        "option" => "option",
        "output" => "output",
        "p" => "p",
        "path" => "path",
        "picture" => "picture",
        "pre" => "pre",
        "progress" => "progress",
        "q" => "q",
        "rp" => "rp",
        "rt" => "rt",
        "ruby" => "ruby",
        "s" => "s",
        "samp" => "samp",
        "script" => "script",
        "search" => "search",
        "section" => "section",
        "select" => "select",
        "slot" => "slot",
        "small" => "small",
        "source" => "source",
        "span" => "span",
        "strong" => "strong",
        "style" => "style",
        "sub" => "sub",
        "summary" => "summary",
        "sup" => "sup",
        "svg" => "svg",
        "table" => "table",
        "tbody" => "tbody",
        "td" => "td",
        "template" => "template",
        "textarea" => "textarea",
        "tfoot" => "tfoot",
        "th" => "th",
        "thead" => "thead",
        "time" => "time",
        "title" => "title",
        "tr" => "tr",
        "track" => "track",
        "u" => "u",
        "ul" => "ul",
        "var" => "var",
        "video" => "video",
        "wbr" => "wbr",
        _ => return None,
    })
}

/// Intern common HTML attribute names as `&'static str`.
#[inline]
pub(crate) fn intern_attr(name: &str) -> Cow<'static, str> {
    if let Some(s) = static_attr(name) {
        Cow::Borrowed(s)
    } else {
        Cow::Owned(name.to_owned())
    }
}

#[inline]
fn intern_attr_owned(name: String) -> Cow<'static, str> {
    if let Some(s) = static_attr(&name) {
        Cow::Borrowed(s)
    } else {
        Cow::Owned(name)
    }
}

#[inline]
fn static_attr(name: &str) -> Option<&'static str> {
    Some(match name {
        "class" => "class",
        "id" => "id",
        "href" => "href",
        "src" => "src",
        "style" => "style",
        "type" => "type",
        "name" => "name",
        "value" => "value",
        "rel" => "rel",
        "target" => "target",
        "title" => "title",
        "alt" => "alt",
        "width" => "width",
        "height" => "height",
        "role" => "role",
        "lang" => "lang",
        "dir" => "dir",
        "tabindex" => "tabindex",
        "hidden" => "hidden",
        "disabled" => "disabled",
        "checked" => "checked",
        "selected" => "selected",
        "readonly" => "readonly",
        "required" => "required",
        "placeholder" => "placeholder",
        "action" => "action",
        "method" => "method",
        "for" => "for",
        "content" => "content",
        "property" => "property",
        "charset" => "charset",
        "http-equiv" => "http-equiv",
        "itemprop" => "itemprop",
        "itemscope" => "itemscope",
        "itemtype" => "itemtype",
        "aria-label" => "aria-label",
        "aria-hidden" => "aria-hidden",
        "aria-expanded" => "aria-expanded",
        "aria-controls" => "aria-controls",
        "aria-current" => "aria-current",
        "aria-labelledby" => "aria-labelledby",
        "aria-describedby" => "aria-describedby",
        "data-id" => "data-id",
        "data-testid" => "data-testid",
        "data-state" => "data-state",
        "data-value" => "data-value",
        "loading" => "loading",
        "decoding" => "decoding",
        "srcset" => "srcset",
        "sizes" => "sizes",
        "media" => "media",
        "async" => "async",
        "defer" => "defer",
        "crossorigin" => "crossorigin",
        "integrity" => "integrity",
        "viewbox" => "viewbox",
        "d" => "d",
        "fill" => "fill",
        "stroke" => "stroke",
        "xmlns" => "xmlns",
        "colspan" => "colspan",
        "rowspan" => "rowspan",
        "scope" => "scope",
        _ => return None,
    })
}

pub mod dom_str;
pub use dom_str::DomStr;
use smallvec::SmallVec;
use std::borrow::Cow;

pub type AttrList = Vec<(Cow<'static, str>, DomStr)>;
pub type ChildList = SmallVec<[NodeId; 4]>;

fn convert_attrs(attrs: Vec<(String, String)>) -> AttrList {
    attrs
        .into_iter()
        .map(|(k, v)| (intern_attr_owned(k), DomStr::from_owned(v)))
        .collect()
}

pub mod html5_backend;
pub mod libxml_backend;
pub mod serialize;
