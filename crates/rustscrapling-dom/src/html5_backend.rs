//! Default-mode parser: html5ever (the HTML5 spec parser, the same tree
//! a browser builds) writing directly into the arena DOM through a
//! TreeSink implementation. Building RcDom first and converting it
//! cost an extra ~4 ms on the Appendix-A page; the direct sink keeps
//! the full parse inside the stage-1 budget.
//!
//! Comments are dropped unless `keep_comments` is set, and NUL bytes
//! are removed before parsing (html5ever would replace them with
//! U+FFFD). Whitespace text is kept, as in libxml2 and in browsers.

use crate::{
    intern_attr, intern_tag, intern_tag_already_lower, AttrList, Dom, DomStr, NodeId, NodeKind,
};
use html5ever::tendril::{StrTendril, TendrilSink};
use html5ever::{local_name, ns, parse_document, ParseOpts};
use markup5ever::interface::tree_builder::{ElementFlags, NodeOrText, TreeSink};
use markup5ever::interface::QuirksMode;
use markup5ever::{Attribute, ExpandedName, QualName};
use std::borrow::Cow;
use std::cell::UnsafeCell;
use std::collections::HashMap;

#[derive(Default)]
pub struct Html5Options {
    pub keep_comments: bool,
}

pub fn parse_html(input: &str, opts: &Html5Options) -> Result<Dom, String> {
    // NUL removal at the str level (NUL is one byte in UTF-8). The
    // input is already valid UTF-8, so feed it in one tendril instead
    // of the incremental from_utf8 path, which revalidates in chunks.
    let cleaned: Cow<'_, str> = if input.as_bytes().contains(&0) {
        let bytes = input.as_bytes();
        let mut out = String::with_capacity(bytes.len());
        let mut last = 0;
        for (i, &b) in bytes.iter().enumerate() {
            if b == 0 {
                if last < i {
                    out.push_str(&input[last..i]);
                }
                last = i + 1;
            }
        }
        if last < bytes.len() {
            out.push_str(&input[last..]);
        }
        Cow::Owned(out)
    } else {
        Cow::Borrowed(input)
    };
    let sink = ArenaSink::new(opts.keep_comments, (cleaned.len() / 20).max(16));
    let dom = parse_document(sink, ParseOpts::default()).one(StrTendril::from_slice(&cleaned));
    Ok(dom)
}

const DROPPED_COMMENT_ID: NodeId = NodeId::MAX;
const NO_PENDING: NodeId = NodeId::MAX;

const QUALNAME_CHUNK_SHIFT: u32 = 12;
const QUALNAME_CHUNK_CAP: usize = 1 << QUALNAME_CHUNK_SHIFT;
const QUALNAME_SLOT_MASK: u32 = (QUALNAME_CHUNK_CAP as u32) - 1;

/// Chunked arena of `QualName` values whose addresses stay stable for the
/// lifetime of `ArenaSink` (each chunk is allocated once with fixed capacity
/// and never reallocated), avoiding one heap `Box` allocation per element.
struct QualNameArena {
    chunks: Vec<Vec<QualName>>,
    /// Packed `(chunk_idx << 12) | slot_idx` indexed by `NodeId` (4 bytes/node).
    index: Vec<u32>,
}

impl QualNameArena {
    fn with_capacity(node_cap: usize) -> Self {
        let mut index = Vec::with_capacity(node_cap);
        index.push(u32::MAX); // document node
        let first_cap = (node_cap / 2).clamp(64, QUALNAME_CHUNK_CAP);
        let mut chunks = Vec::with_capacity(4);
        chunks.push(Vec::with_capacity(first_cap));
        Self { chunks, index }
    }

    #[inline]
    fn register(&mut self, id: NodeId, qname: QualName) {
        let idx = id as usize;
        if self.index.len() <= idx {
            self.index.resize(idx + 1, u32::MAX);
        }
        if self
            .chunks
            .last()
            .is_none_or(|chunk| chunk.len() == chunk.capacity())
        {
            self.chunks.push(Vec::with_capacity(QUALNAME_CHUNK_CAP));
        }
        let chunk_idx = (self.chunks.len() - 1) as u32;
        let chunk = self.chunks.last_mut().unwrap();
        let slot_idx = chunk.len() as u32;
        chunk.push(qname);
        self.index[idx] = (chunk_idx << QUALNAME_CHUNK_SHIFT) | slot_idx;
    }

    #[inline]
    fn get_ptr(&self, id: NodeId) -> *const QualName {
        let packed = self
            .index
            .get(id as usize)
            .copied()
            .expect("elem_name called on an out-of-range node");
        debug_assert!(packed != u32::MAX, "elem_name called on a non-element");
        let chunk_idx = (packed >> QUALNAME_CHUNK_SHIFT) as usize;
        let slot_idx = (packed & QUALNAME_SLOT_MASK) as usize;
        // SAFETY: `register` is the only writer of `packed` and always stores
        // valid indices into `self.chunks`.
        unsafe { self.chunks.get_unchecked(chunk_idx).get_unchecked(slot_idx) as *const QualName }
    }
}

/// Coalesces consecutive `AppendText` chunks for the same parent into a
/// reusable buffer so entity-heavy text nodes do not hit O(N^2) `Box<str>`
/// reallocations in `DomStr::push_str`.
struct PendingText {
    parent: NodeId,
    first: Option<StrTendril>,
    buf: String,
}

impl PendingText {
    fn new() -> Self {
        Self {
            parent: NO_PENDING,
            first: None,
            buf: String::new(),
        }
    }

    #[inline]
    fn has_pending(&self) -> bool {
        self.parent != NO_PENDING
    }

    #[inline]
    fn flush(&mut self, dom: &mut Dom) {
        let parent = self.parent;
        if parent == NO_PENDING {
            return;
        }
        self.parent = NO_PENDING;
        if !self.buf.is_empty() {
            dom.add_text(parent, &self.buf);
            self.buf.clear();
        } else if let Some(first) = self.first.take() {
            dom.add_text(parent, &first);
        }
    }

    #[inline]
    fn push(&mut self, dom: &mut Dom, parent: NodeId, text: StrTendril) {
        if self.parent == parent {
            if let Some(first) = self.first.take() {
                self.buf.reserve(first.len() + text.len());
                self.buf.push_str(&first);
            }
            self.buf.push_str(&text);
            return;
        }
        if self.parent != NO_PENDING {
            self.flush(dom);
        }
        self.parent = parent;
        self.first = Some(text);
    }
}

struct SinkDom {
    dom: Dom,
    pending: PendingText,
}

impl SinkDom {
    #[inline]
    fn flush(&mut self) {
        if self.pending.has_pending() {
            self.pending.flush(&mut self.dom);
        }
    }
}

struct ArenaSink {
    /// Single-threaded interior mutability (`ArenaSink` is `!Sync` and no
    /// `TreeSink` method re-enters `state` while holding a mutable reference).
    state: UnsafeCell<SinkDom>,
    /// QualName per node id, kept only so `elem_name` can answer during
    /// the parse. Indexed by NodeId.
    names: UnsafeCell<QualNameArena>,
    template_contents: UnsafeCell<HashMap<NodeId, NodeId>>,
    keep_comments: bool,
}

impl ArenaSink {
    fn new(keep_comments: bool, node_cap: usize) -> Self {
        let dom = Dom::with_capacity(node_cap);
        ArenaSink {
            state: UnsafeCell::new(SinkDom {
                dom,
                pending: PendingText::new(),
            }),
            names: UnsafeCell::new(QualNameArena::with_capacity(node_cap)),
            template_contents: UnsafeCell::new(HashMap::new()),
            keep_comments,
        }
    }

    #[inline]
    fn convert_attr(a: Attribute) -> (Cow<'static, str>, DomStr) {
        let key = if let Some(prefix) = &a.name.prefix {
            let prefix_str: &str = prefix;
            let local_str: &str = &a.name.local;
            let mut s = String::with_capacity(prefix_str.len() + 1 + local_str.len());
            s.push_str(prefix_str);
            s.push(':');
            s.push_str(local_str);
            Cow::Owned(s)
        } else {
            intern_attr(&a.name.local)
        };
        let val_str: &str = &a.value;
        (key, DomStr::from_str_slice(val_str))
    }

    #[inline]
    fn attr_pairs(mut attrs: Vec<Attribute>) -> AttrList {
        match attrs.len() {
            0 => AttrList::new(),
            1 => vec![Self::convert_attr(attrs.pop().unwrap())],
            n => {
                let mut out = AttrList::with_capacity(n);
                for a in attrs {
                    out.push(Self::convert_attr(a));
                }
                out
            }
        }
    }

    #[inline]
    fn append_node_or_text(&self, parent: NodeId, child: NodeOrText<NodeId>) {
        match child {
            NodeOrText::AppendNode(id) => {
                if id == DROPPED_COMMENT_ID {
                    return;
                }
                // SAFETY: Single-threaded TreeSink; no other reference to `self.state` is live.
                let state = unsafe { &mut *self.state.get() };
                state.flush();
                if let Some(old_parent) = state.dom.nodes[id as usize].parent.replace(parent) {
                    state.dom.nodes[old_parent as usize]
                        .children
                        .retain(|c| *c != id);
                }
                state.dom.nodes[parent as usize].children.push(id);
            }
            NodeOrText::AppendText(text) => {
                if !text.is_empty() {
                    // SAFETY: Single-threaded TreeSink; no other reference to `self.state` is live.
                    let state = unsafe { &mut *self.state.get() };
                    let SinkDom { dom, pending } = state;
                    pending.push(dom, parent, text);
                }
            }
        }
    }
}

impl TreeSink for ArenaSink {
    type Handle = NodeId;
    type Output = Dom;
    type ElemName<'a> = ExpandedName<'a>;

    fn finish(self) -> Dom {
        let mut state = self.state.into_inner();
        state.flush();
        state.dom
    }

    fn parse_error(&self, _msg: Cow<'static, str>) {}

    fn get_document(&self) -> NodeId {
        0
    }

    fn elem_name<'a>(&'a self, target: &'a NodeId) -> ExpandedName<'a> {
        // Each chunk inside `QualNameArena` is fixed-capacity and never
        // reallocated, so the returned QualName pointer stays valid for the
        // lifetime of `&'a self`.
        let ptr = unsafe { (&*self.names.get()).get_ptr(*target) };
        unsafe { (*ptr).expanded() }
    }

    fn create_element(
        &self,
        name: QualName,
        attrs: Vec<Attribute>,
        _flags: ElementFlags,
    ) -> NodeId {
        let pairs = Self::attr_pairs(attrs);
        let is_template = name.local == local_name!("template");
        let tag = if name.ns == ns!(html) {
            intern_tag_already_lower(&name.local)
        } else {
            intern_tag(&name.local)
        };
        let id = {
            // SAFETY: Single-threaded TreeSink; no other reference to `self.state` is live.
            let state = unsafe { &mut *self.state.get() };
            let id = state.dom.create_detached_element_owned(tag, pairs);
            if is_template {
                let contents = state.dom.create_detached(NodeKind::Document);
                state.dom.attach(id, contents);
                // SAFETY: `self.names` and `self.template_contents` are disjoint from `self.state`.
                unsafe {
                    (&mut *self.names.get()).register(id, name);
                    (&mut *self.template_contents.get()).insert(id, contents);
                }
                return id;
            }
            id
        };
        // SAFETY: Single-threaded TreeSink; no other reference to `self.names` is live.
        unsafe {
            (&mut *self.names.get()).register(id, name);
        }
        id
    }

    fn create_comment(&self, text: StrTendril) -> NodeId {
        if !self.keep_comments {
            return DROPPED_COMMENT_ID;
        }
        let state = unsafe { &mut *self.state.get() };
        let id = state.dom.create_detached(NodeKind::Comment);
        let text_str: &str = &text;
        state.dom.nodes[id as usize].data = DomStr::from_str_slice(text_str);
        id
    }

    fn create_pi(&self, _target: StrTendril, data: StrTendril) -> NodeId {
        // The arena has no processing-instruction kind; compat mode
        // drops PIs too. A detached comment node stands in so the
        // handle stays valid.
        if !self.keep_comments {
            return DROPPED_COMMENT_ID;
        }
        let state = unsafe { &mut *self.state.get() };
        let id = state.dom.create_detached(NodeKind::Comment);
        let data_str: &str = &data;
        state.dom.nodes[id as usize].data = DomStr::from_str_slice(data_str);
        id
    }

    fn append(&self, parent: &NodeId, child: NodeOrText<NodeId>) {
        self.append_node_or_text(*parent, child);
    }

    fn append_based_on_parent_node(
        &self,
        element: &NodeId,
        prev_element: &NodeId,
        child: NodeOrText<NodeId>,
    ) {
        let has_parent = unsafe { (&*self.state.get()).dom.node(*element).parent.is_some() };
        if has_parent {
            self.append_before_sibling(element, child);
        } else {
            self.append(prev_element, child);
        }
    }

    fn append_doctype_to_document(
        &self,
        name: StrTendril,
        _public_id: StrTendril,
        _system_id: StrTendril,
    ) {
        let state = unsafe { &mut *self.state.get() };
        state.flush();
        let root = state.dom.root;
        state.dom.add_doctype(root, &name);
    }

    fn get_template_contents(&self, target: &NodeId) -> NodeId {
        *unsafe { &*self.template_contents.get() }
            .get(target)
            .expect("get_template_contents on a non-template")
    }

    fn same_node(&self, x: &NodeId, y: &NodeId) -> bool {
        x == y
    }

    fn set_quirks_mode(&self, _mode: QuirksMode) {}

    fn append_before_sibling(&self, sibling: &NodeId, new_node: NodeOrText<NodeId>) {
        match new_node {
            NodeOrText::AppendNode(id) => {
                if id == DROPPED_COMMENT_ID {
                    return;
                }
                let state = unsafe { &mut *self.state.get() };
                state.flush();
                state.dom.insert_before(*sibling, id);
            }
            NodeOrText::AppendText(text) => {
                if !text.is_empty() {
                    let state = unsafe { &mut *self.state.get() };
                    state.flush();
                    state.dom.insert_text_before(*sibling, &text);
                }
            }
        }
    }

    fn add_attrs_if_missing(&self, target: &NodeId, attrs: Vec<Attribute>) {
        let pairs = Self::attr_pairs(attrs);
        let state = unsafe { &mut *self.state.get() };
        let node = &mut state.dom.nodes[*target as usize];
        for (k, v) in pairs {
            if !node.attrs.iter().any(|(ek, _)| *ek == k) {
                node.attrs.push((k, v));
            }
        }
    }

    fn remove_from_parent(&self, target: &NodeId) {
        if *target == DROPPED_COMMENT_ID {
            return;
        }
        let state = unsafe { &mut *self.state.get() };
        state.flush();
        state.dom.detach(*target);
    }

    fn reparent_children(&self, node: &NodeId, new_parent: &NodeId) {
        let state = unsafe { &mut *self.state.get() };
        state.flush();
        let children = std::mem::take(&mut state.dom.nodes[*node as usize].children);
        for child in children {
            state.dom.nodes[child as usize].parent = Some(*new_parent);
            state.dom.nodes[*new_parent as usize].children.push(child);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_basic_document() {
        let html = "<html><body><div id='a'>hi<span>there</span> tail</div></body></html>";
        let dom = parse_html(html, &Html5Options::default()).unwrap();
        let root = dom.document_element().unwrap();
        assert_eq!(dom.node(root).tag, "html");
        assert_eq!(dom.element_count(), 5);
        assert!(dom.text_content(dom.root).contains("there"));
    }

    #[test]
    fn html5_inserts_tbody_too() {
        let html = "<html><body><table><tr><td>1</td></tr></table></body></html>";
        let dom = parse_html(html, &Html5Options::default()).unwrap();
        let tags: Vec<String> = dom
            .descendants_or_self(dom.root)
            .into_iter()
            .filter(|&n| dom.node(n).is_element())
            .map(|n| dom.node(n).tag.to_string())
            .collect();
        assert!(tags.iter().any(|t| t == "tbody"), "tags: {:?}", tags);
    }

    #[test]
    fn foster_parenting_and_text_merging() {
        // Text inside a table but outside cells is foster-parented
        // before the table by the HTML5 algorithm.
        let html = "<html><body><table>hello<tr><td>1</td></tr></table></body></html>";
        let dom = parse_html(html, &Html5Options::default()).unwrap();
        let body_text = dom.text_content(dom.root);
        assert!(body_text.contains("hello"), "text: {}", body_text);
        let body = dom
            .descendants_or_self(dom.root)
            .into_iter()
            .find(|&n| dom.node(n).tag == "body")
            .unwrap();
        // 'hello' must be a direct text child of body (before the table).
        let first_text = dom.children(body).first().copied().unwrap();
        assert_eq!(dom.node(first_text).kind, NodeKind::Text);
        assert_eq!(dom.node(first_text).data, "hello");
    }

    #[test]
    fn coalesces_entity_heavy_text_and_drops_comments_by_default() {
        let html = "<html><body><!-- drop me --><p>A &amp; B &lt; C &gt; D &quot;E&quot; 日本語</p></body></html>";
        let dom = parse_html(html, &Html5Options::default()).unwrap();
        assert!(!dom.nodes.iter().any(|n| n.kind == NodeKind::Comment));
        assert_eq!(dom.text_content(dom.root), "A & B < C > D \"E\" 日本語");

        let dom_keep = parse_html(
            html,
            &Html5Options {
                keep_comments: true,
            },
        )
        .unwrap();
        assert!(dom_keep
            .nodes
            .iter()
            .any(|n| n.kind == NodeKind::Comment && n.data == " drop me "));
    }
}
