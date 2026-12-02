//! Default-mode parser: html5ever (the HTML5 spec parser, the same tree
//! a browser builds) writing directly into the arena DOM through a
//! TreeSink implementation. Building RcDom first and converting it
//! cost an extra ~4 ms on the Appendix-A page; the direct sink keeps
//! the full parse inside the stage-1 budget.
//!
//! Comments are dropped unless `keep_comments` is set, and NUL bytes
//! are removed before parsing (html5ever would replace them with
//! U+FFFD). Whitespace text is kept, as in libxml2 and in browsers.

use crate::{Dom, NodeId, NodeKind};
use html5ever::tendril::{StrTendril, TendrilSink};
use html5ever::{parse_document, ParseOpts};
use markup5ever::interface::tree_builder::{ElementFlags, NodeOrText, TreeSink};
use markup5ever::interface::QuirksMode;
use markup5ever::{Attribute, ExpandedName, QualName};
use std::borrow::Cow;
use std::cell::RefCell;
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
        Cow::Owned(input.chars().filter(|c| *c != '\0').collect())
    } else {
        Cow::Borrowed(input)
    };
    let sink = ArenaSink::new(opts.keep_comments, (cleaned.len() / 24).max(16));
    let dom = parse_document(sink, ParseOpts::default()).one(StrTendril::from_slice(&cleaned));
    Ok(dom)
}

const QUALNAME_CHUNK_CAP: usize = 1024;

/// Chunked arena of `QualName` values whose addresses stay stable for the
/// lifetime of `ArenaSink` (each chunk is allocated once with fixed capacity
/// and never reallocated), avoiding one heap `Box` allocation per element.
struct QualNameArena {
    chunks: Vec<Vec<QualName>>,
    index: Vec<(u32, u32)>,
}

impl QualNameArena {
    fn with_capacity(node_cap: usize) -> Self {
        let mut index = Vec::with_capacity(node_cap);
        index.push((u32::MAX, u32::MAX)); // document node
        Self {
            chunks: Vec::new(),
            index,
        }
    }

    fn register(&mut self, id: NodeId, name: Option<QualName>) {
        let idx = id as usize;
        if self.index.len() <= idx {
            self.index.resize(idx + 1, (u32::MAX, u32::MAX));
        }
        if let Some(qname) = name {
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
            self.index[idx] = (chunk_idx, slot_idx);
        } else {
            self.index[idx] = (u32::MAX, u32::MAX);
        }
    }

    fn get_ptr(&self, id: NodeId) -> *const QualName {
        let (chunk_idx, slot_idx) = self
            .index
            .get(id as usize)
            .copied()
            .expect("elem_name called on an out-of-range node");
        assert!(chunk_idx != u32::MAX, "elem_name called on a non-element");
        &self.chunks[chunk_idx as usize][slot_idx as usize] as *const QualName
    }
}

struct ArenaSink {
    dom: RefCell<Dom>,
    /// QualName per node id, kept only so `elem_name` can answer during
    /// the parse. Indexed by NodeId.
    names: RefCell<QualNameArena>,
    template_contents: RefCell<HashMap<NodeId, NodeId>>,
    keep_comments: bool,
}

impl ArenaSink {
    fn new(keep_comments: bool, node_cap: usize) -> Self {
        let dom = Dom::with_capacity(node_cap);
        ArenaSink {
            dom: RefCell::new(dom),
            names: RefCell::new(QualNameArena::with_capacity(node_cap)),
            template_contents: RefCell::new(HashMap::new()),
            keep_comments,
        }
    }

    fn register_name(&self, id: NodeId, name: Option<QualName>) {
        self.names.borrow_mut().register(id, name);
    }

    fn attr_pairs(attrs: Vec<Attribute>) -> Vec<(String, String)> {
        if attrs.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(attrs.len());
        for a in attrs {
            let key = if let Some(prefix) = &a.name.prefix {
                let prefix_str: &str = prefix;
                let local_str: &str = &a.name.local;
                let mut s = String::with_capacity(prefix_str.len() + 1 + local_str.len());
                s.push_str(prefix_str);
                s.push(':');
                s.push_str(local_str);
                s
            } else {
                let local_str: &str = &a.name.local;
                local_str.to_owned()
            };
            let val_str: &str = &a.value;
            out.push((key, val_str.to_owned()));
        }
        out
    }

    fn append_node_or_text(&self, parent: NodeId, child: NodeOrText<NodeId>) {
        match child {
            NodeOrText::AppendNode(id) => {
                let mut dom = self.dom.borrow_mut();
                if !self.keep_comments && dom.node(id).kind == NodeKind::Comment {
                    return;
                }
                dom.attach(parent, id);
            }
            NodeOrText::AppendText(text) => {
                if !text.is_empty() {
                    self.dom.borrow_mut().add_text(parent, &text);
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
        self.dom.into_inner()
    }

    fn parse_error(&self, _msg: Cow<'static, str>) {}

    fn get_document(&self) -> NodeId {
        self.dom.borrow().root
    }

    fn elem_name<'a>(&'a self, target: &'a NodeId) -> ExpandedName<'a> {
        // Each chunk inside `QualNameArena` is fixed-capacity and never
        // reallocated, so the returned QualName pointer stays valid for the
        // lifetime of `&'a self`.
        let ptr = self.names.borrow().get_ptr(*target);
        unsafe { (*ptr).expanded() }
    }

    fn create_element(
        &self,
        name: QualName,
        attrs: Vec<Attribute>,
        _flags: ElementFlags,
    ) -> NodeId {
        let pairs = Self::attr_pairs(attrs);
        let local_str: &str = &name.local;
        let is_template = local_str == "template";
        let tag = if local_str.bytes().any(|b| b.is_ascii_uppercase()) {
            local_str.to_ascii_lowercase()
        } else {
            local_str.to_owned()
        };
        let mut dom = self.dom.borrow_mut();
        let id = dom.create_detached_element_owned(tag, pairs);
        if is_template {
            let contents = dom.create_detached(NodeKind::Document);
            dom.attach(id, contents);
            drop(dom);
            let mut names = self.names.borrow_mut();
            names.register(id, Some(name));
            names.register(contents, None);
            self.template_contents.borrow_mut().insert(id, contents);
        } else {
            drop(dom);
            self.names.borrow_mut().register(id, Some(name));
        }
        id
    }

    fn create_comment(&self, text: StrTendril) -> NodeId {
        let id = {
            let mut dom = self.dom.borrow_mut();
            let id = dom.create_detached(NodeKind::Comment);
            if self.keep_comments {
                let text_str: &str = &text;
                dom.nodes[id as usize].data = text_str.to_owned();
            }
            id
        };
        self.register_name(id, None);
        id
    }

    fn create_pi(&self, _target: StrTendril, data: StrTendril) -> NodeId {
        // The arena has no processing-instruction kind; compat mode
        // drops PIs too. A detached comment node stands in so the
        // handle stays valid.
        let id = {
            let mut dom = self.dom.borrow_mut();
            let id = dom.create_detached(NodeKind::Comment);
            if self.keep_comments {
                let data_str: &str = &data;
                dom.nodes[id as usize].data = data_str.to_owned();
            }
            id
        };
        self.register_name(id, None);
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
        let has_parent = self.dom.borrow().node(*element).parent.is_some();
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
        let root = self.dom.borrow().root;
        self.dom.borrow_mut().add_doctype(root, &name);
    }

    fn get_template_contents(&self, target: &NodeId) -> NodeId {
        *self
            .template_contents
            .borrow()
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
                if !self.keep_comments && self.dom.borrow().node(id).kind == NodeKind::Comment {
                    return;
                }
                self.dom.borrow_mut().insert_before(*sibling, id);
            }
            NodeOrText::AppendText(text) => {
                if !text.is_empty() {
                    self.dom.borrow_mut().insert_text_before(*sibling, &text);
                }
            }
        }
    }

    fn add_attrs_if_missing(&self, target: &NodeId, attrs: Vec<Attribute>) {
        let pairs = Self::attr_pairs(attrs);
        let mut dom = self.dom.borrow_mut();
        let node = &mut dom.nodes[*target as usize];
        for (k, v) in pairs {
            if !node.attrs.iter().any(|(ek, _)| *ek == k) {
                node.attrs.push((k, v));
            }
        }
    }

    fn remove_from_parent(&self, target: &NodeId) {
        self.dom.borrow_mut().detach(*target);
    }

    fn reparent_children(&self, node: &NodeId, new_parent: &NodeId) {
        let mut dom = self.dom.borrow_mut();
        let children = dom.nodes[*node as usize].children.clone();
        for child in children {
            dom.attach(*new_parent, child);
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
            .map(|n| dom.node(n).tag.clone())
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
}
