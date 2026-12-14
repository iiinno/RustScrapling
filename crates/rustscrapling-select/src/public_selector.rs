//! Public Selector and Selectors operations over the existing CSS, XPath and
//! arena DOM. Semantics follow Scrapling 95cf9019, parser.py and
//! core/custom_types.py.
//!
//! `Selector` wraps one DOM node or text result; `Selectors` is the
//! list-shaped container Scrapling returns from `.css()`, `.xpath()` and
//! friends. The lxml pretty printer is ported in [`crate::pretty`] and the
//! adaptive storage is injected through [`AdaptiveStorage`], so `prettify` and
//! `save` return upstream-shaped results; operations that still have no Rust
//! implementation return a typed error instead of pretending to succeed.
//!
//! `attrib` returns upstream's [`AttributesHandler`] and `body` returns the raw
//! `str` or `bytes` the selector was built from, both as `parser.py` does.

use crate::cache::get_or_compile_regex;
use crate::{
    css, text_handler::AttributesHandler, text_search::py_strip, xpath, SelectError, SelectionNode,
};
use regex::Regex;
use rustscrapling_dom::libxml_backend::html_entity_codepoint;
use rustscrapling_dom::serialize::outer_html;
use rustscrapling_dom::{Dom, NodeId, NodeKind};
use std::borrow::Cow;
use std::rc::Rc;
use std::sync::OnceLock;

#[derive(Debug)]
pub enum PublicSelectorError {
    Select(SelectError),
    Type(String),
    Key(String),
    Index,
    Value(String),
    /// A `bytes` body is not UTF-8, where upstream's `json()` raises
    /// `UnicodeDecodeError`.
    Decode(String),
    Regex(regex::Error),
    /// The upstream operation has no Rust implementation yet; the message
    /// names the missing part instead of returning a fabricated result.
    Unsupported(String),
    /// The adaptive storage is disabled, missing or refused the call.
    Adaptive(String),
}

impl std::fmt::Display for PublicSelectorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Select(error) => write!(f, "{error}"),
            Self::Type(message) => write!(f, "type error: {message}"),
            Self::Key(key) => write!(f, "missing attribute: {key}"),
            Self::Index => write!(f, "selector index out of range"),
            Self::Value(message) => write!(f, "value error: {message}"),
            Self::Decode(message) => write!(f, "unicode decode error: {message}"),
            Self::Regex(error) => write!(f, "{error}"),
            Self::Unsupported(message) => write!(f, "unsupported: {message}"),
            Self::Adaptive(message) => write!(f, "adaptive: {message}"),
        }
    }
}

impl std::error::Error for PublicSelectorError {}

impl From<SelectError> for PublicSelectorError {
    fn from(value: SelectError) -> Self {
        Self::Select(value)
    }
}

impl From<regex::Error> for PublicSelectorError {
    fn from(value: regex::Error) -> Self {
        Self::Regex(value)
    }
}

type Result<T> = std::result::Result<T, PublicSelectorError>;

/// The adaptive storage surface `Selector.save` needs: upstream's
/// `StorageSystemMixin.save(element, identifier)`.
///
/// It lives in this crate, and is implemented by `rustscrapling-adaptive` for
/// its SQLite storage, because that crate already depends on this one; making
/// the select crate depend on the storage implementation would close a
/// dependency cycle. Implementors write the fingerprint upstream's
/// `_StorageTools.element_to_dict` produces and run upstream's
/// `relocate`/`retrieve` on it.
///
/// Upstream keeps only the storage object on the `Selector`, and `relocate`
/// scores the tree itself; in Rust the scoring engine lives in
/// `rustscrapling-adaptive`, which depends on this crate, so the whole
/// adaptive surface rides in through this one injected object.
pub trait AdaptiveStorage: std::fmt::Debug {
    /// Store the fingerprint of `element` (a node of `dom`) under
    /// `identifier`.
    fn save_fingerprint(
        &self,
        dom: &Dom,
        element: NodeId,
        identifier: &str,
    ) -> std::result::Result<(), String>;

    /// Upstream `StorageSystemMixin.retrieve(identifier)`: the fingerprint
    /// stored under `identifier` as the same JSON the storage row holds, or
    /// `None` when the identifier is unknown.
    fn retrieve_fingerprint(&self, identifier: &str)
        -> std::result::Result<Option<String>, String>;

    /// Upstream `_StorageTools.element_to_dict(element)` serialised: the
    /// fingerprint of a DOM node, in the JSON form [`Self::relocate`] and
    /// [`Self::retrieve_fingerprint`] exchange.
    fn fingerprint_json(&self, dom: &Dom, element: NodeId) -> std::result::Result<String, String>;

    /// Upstream `Selector.relocate`: score every element below `scope`
    /// against `fingerprint` (the JSON of [`Self::fingerprint_json`] or
    /// [`Self::retrieve_fingerprint`]) and return the nodes tied at the
    /// highest score when that score reaches `percentage`; empty when it
    /// does not.
    fn relocate(
        &self,
        dom: &Dom,
        scope: NodeId,
        fingerprint: &str,
        percentage: i64,
    ) -> std::result::Result<Vec<NodeId>, String>;
}

/// The message upstream raises when adaptive features are off
/// (`RuntimeError`, `parser.py` `save`).
pub const ADAPTIVE_DISABLED_MESSAGE: &str = "Can't use `adaptive` features while it's disabled \
                                             globally, you have to start a new class instance.";

/// One element or text result, borrowed from the DOM it was selected from.
#[derive(Clone, Debug)]
pub struct Selector<'dom> {
    dom: &'dom Dom,
    node: SelectionNode,
    url: &'dom str,
    raw_body: RawBody<'dom>,
    storage: Option<&'dom dyn AdaptiveStorage>,
}

/// The upstream `relocate(element=...)` argument: a `Selector`, which covers
/// the `HtmlElement` overload, or a fingerprint dict as the JSON
/// [`Selector::retrieve`] returns.
#[derive(Clone, Debug)]
pub enum RelocateElement<'a> {
    /// The element to relocate, from this or any other parsed page.
    Element(&'a Selector<'a>),
    /// The fingerprint of the element, as the JSON `retrieve` returns.
    Dict(&'a str),
}

/// The element a `save`/`relocate` fingerprint describes: a text result is
/// its parent element and an attribute result its owner element, as
/// upstream's `save` reaches the parent before storing.
fn adaptive_element(element: &Selector<'_>) -> Result<NodeId> {
    match &element.node {
        SelectionNode::Node(id) if element.is_text() => element.dom.parent(*id).ok_or_else(|| {
            PublicSelectorError::Adaptive("the text node has no parent element".into())
        }),
        SelectionNode::Node(id) => Ok(*id),
        SelectionNode::Attribute(owner, _) => Ok(*owner),
    }
}

/// Read-only borrowed view of an element's attributes, in document order.
///
/// `Selector::attrib` returns the upstream-shaped
/// [`AttributesHandler`] instead; this view is kept for callers that already
/// hold it and does not build handlers.
#[derive(Clone, Debug)]
pub struct Attributes<'dom> {
    entries: Vec<(&'dom str, &'dom str)>,
}

impl<'dom> Attributes<'dom> {
    pub fn get(&self, name: &str) -> Option<&'dom str> {
        for (key, value) in &self.entries {
            if *key == name {
                return Some(value);
            }
        }
        None
    }

    pub fn contains(&self, name: &str) -> bool {
        self.entries.iter().any(|(key, _)| *key == name)
    }

    pub fn iter(&self) -> std::slice::Iter<'_, (&'dom str, &'dom str)> {
        self.entries.iter()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// The raw body a `Selector` carries: upstream's `str | bytes`.
///
/// Upstream stores the exact `content` it was built from on `_raw_body`, so a
/// `str` content stays text and a `bytes` content (every fetched response)
/// stays bytes. Text results carry `""` either way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RawBody<'dom> {
    /// A `str` content, which upstream hands to the parser as text.
    Text(&'dom str),
    /// A `bytes` content, which upstream only decodes when asked.
    Bytes(&'dom [u8]),
}

impl<'dom> RawBody<'dom> {
    /// `bool(body)`: whether the selector carries a body at all.
    pub fn has_content(&self) -> bool {
        match self {
            Self::Text(text) => !text.is_empty(),
            Self::Bytes(bytes) => !bytes.is_empty(),
        }
    }

    /// The body text: `str` contents unchanged, `bytes` contents decoded as
    /// UTF-8, which is what upstream's `json()` does before parsing. A body
    /// that is not UTF-8 fails where upstream raises `UnicodeDecodeError`.
    pub fn decode(&self) -> std::result::Result<&'dom str, std::str::Utf8Error> {
        match self {
            Self::Text(text) => Ok(text),
            Self::Bytes(bytes) => std::str::from_utf8(bytes),
        }
    }
}

impl<'dom> From<&'dom str> for RawBody<'dom> {
    fn from(value: &'dom str) -> Self {
        Self::Text(value)
    }
}

impl<'dom> From<&'dom [u8]> for RawBody<'dom> {
    fn from(value: &'dom [u8]) -> Self {
        Self::Bytes(value)
    }
}

pub enum FindFilter<'a> {
    Tag(&'a str),
    Tags(&'a [&'a str]),
    Attributes(&'a [(&'a str, &'a str)]),
    Pattern(&'a Regex),
    Predicate(&'a dyn Fn(&Selector<'_>) -> bool),
}

#[derive(Clone, Copy, Debug)]
pub struct TextOptions<'a> {
    pub separator: &'a str,
    pub strip: bool,
    pub ignore_tags: &'a [&'a str],
    pub valid_values: bool,
}

impl Default for TextOptions<'_> {
    fn default() -> Self {
        Self {
            separator: "\n",
            strip: false,
            ignore_tags: &["script", "style"],
            valid_values: true,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct RegexOptions {
    pub replace_entities: bool,
    pub clean_match: bool,
    pub case_sensitive: bool,
}

impl Default for RegexOptions {
    fn default() -> Self {
        Self {
            replace_entities: true,
            clean_match: false,
            case_sensitive: true,
        }
    }
}

#[derive(Clone, Copy)]
pub enum RegexPattern<'a> {
    Text(&'a str),
    Compiled(&'a Regex),
}

#[derive(Debug, PartialEq, Eq)]
pub enum RegexFirst<T> {
    Match(String),
    Default(T),
}

impl<'dom> Selector<'dom> {
    pub fn new(dom: &'dom Dom, id: NodeId) -> Result<Self> {
        let node = dom
            .nodes
            .get(id as usize)
            .ok_or_else(|| PublicSelectorError::Value("node is not in the supplied DOM".into()))?;
        let id = if node.kind == NodeKind::Document {
            dom.document_element()
                .ok_or_else(|| PublicSelectorError::Value("document has no element".into()))?
        } else {
            id
        };
        Ok(Self {
            dom,
            node: SelectionNode::Node(id),
            url: "",
            raw_body: RawBody::Text(""),
            storage: None,
        })
    }

    /// Attach the page URL used by `urljoin`.
    pub fn with_url(self, url: &'dom str) -> Self {
        Self { url, ..self }
    }

    /// Attach the raw response body `body()` and `json()` see first. A `str`
    /// body stays text and a `&[u8]` body stays bytes, as upstream keeps the
    /// `content` it was constructed with.
    pub fn with_body(self, raw_body: impl Into<RawBody<'dom>>) -> Self {
        Self {
            raw_body: raw_body.into(),
            ..self
        }
    }

    /// Attach the adaptive storage `save` writes to. Upstream keeps the
    /// storage object itself on every `Selector`; here the caller injects the
    /// implementation.
    pub fn with_storage(self, storage: &'dom dyn AdaptiveStorage) -> Self {
        Self {
            storage: Some(storage),
            ..self
        }
    }

    fn wrap(&self, node: SelectionNode) -> Self {
        Self {
            dom: self.dom,
            node,
            url: self.url,
            raw_body: self.raw_body,
            storage: self.storage,
        }
    }

    pub fn element_id(&self) -> Option<NodeId> {
        match self.node {
            SelectionNode::Node(id) if self.dom.node(id).is_element() => Some(id),
            _ => None,
        }
    }

    /// The subtree `relocate` searches: upstream runs XPath `.//*` from the
    /// selector's root, so an element or text node is its own scope (a text
    /// node has no element descendants and scores nothing) and an attribute
    /// result keeps its owner element as the root.
    fn relocate_scope(&self) -> NodeId {
        match &self.node {
            SelectionNode::Node(id) => *id,
            SelectionNode::Attribute(owner, _) => *owner,
        }
    }
    pub fn is_text(&self) -> bool {
        match &self.node {
            SelectionNode::Node(id) => self.dom.node(*id).kind == NodeKind::Text,
            SelectionNode::Attribute(_, _) => true,
        }
    }

    /// lxml `Selector.tag`: `#text` for text and attribute results.
    pub fn tag(&self) -> &'dom str {
        match self.element_id() {
            Some(id) => &self.dom.node(id).tag,
            None => "#text",
        }
    }

    pub fn text(&self) -> &'dom str {
        match &self.node {
            SelectionNode::Node(id) if self.is_text() => &self.dom.node(*id).data,
            SelectionNode::Node(id) => self.dom.text(*id).unwrap_or_default(),
            SelectionNode::Attribute(id, name) => self.dom.attr(*id, name).unwrap_or_default(),
        }
    }

    /// `Selector.attrib`: upstream's `AttributesHandler` over the element's
    /// attributes, in document order. Text results have an empty handler.
    pub fn attrib(&self) -> AttributesHandler {
        let Some(id) = self.element_id() else {
            return AttributesHandler::default();
        };
        AttributesHandler::new(
            self.dom
                .node(id)
                .attrs
                .iter()
                .map(|(key, value)| (key.as_ref(), value.as_str())),
        )
    }

    /// lxml `tostring(..., method="html", with_tail=False)`; text results
    /// serialise to their own text, as in Scrapling.
    pub fn html_content(&self) -> String {
        match self.element_id() {
            Some(id) => outer_html(self.dom, id),
            None => self.text().to_owned(),
        }
    }

    /// `Selector.body`: the raw body attached with `with_body`, which is the
    /// exact `str` or `bytes` content upstream keeps on `_raw_body`. Text
    /// results return `""`.
    pub fn body(&self) -> RawBody<'dom> {
        if self.is_text() {
            return RawBody::Text("");
        }
        self.raw_body
    }

    /// lxml's `pretty_print=True` HTML dump of the element; text results
    /// return their own text, as upstream returns `str(root)` for them.
    pub fn prettify(&self) -> Result<String> {
        if self.is_text() {
            return Ok(self.text().to_owned());
        }
        match &self.node {
            SelectionNode::Node(id) => Ok(crate::pretty::pretty_html(self.dom, *id)),
            SelectionNode::Attribute(id, name) => {
                Ok(self.dom.attr(*id, name).unwrap_or_default().to_owned())
            }
        }
    }

    /// `Selector.save`: store the element's fingerprint under `identifier`.
    ///
    /// Upstream needs adaptive features and a storage object on the selector;
    /// in Rust the storage is injected with [`Selector::with_storage`]. A text
    /// result is saved as its parent element and an attribute result as its
    /// owner element, exactly like upstream, while a text or attribute result
    /// with no element at all is a typed error instead of a host-language
    /// crash.
    pub fn save(&self, element: &Self, identifier: &str) -> Result<()> {
        let Some(storage) = self.storage else {
            return Err(PublicSelectorError::Adaptive(
                ADAPTIVE_DISABLED_MESSAGE.into(),
            ));
        };
        let node = adaptive_element(element)?;
        storage
            .save_fingerprint(element.dom, node, identifier)
            .map_err(PublicSelectorError::Adaptive)
    }

    /// `Selector.retrieve`: the fingerprint stored under `identifier`.
    ///
    /// Upstream returns the stored `Dict[str, Any]`; Rust returns the same
    /// mapping as the JSON the storage row holds (what [`Selector::relocate`]
    /// takes as [`RelocateElement::Dict`]), or `None` for an unknown
    /// identifier. Without an injected storage this is the same typed
    /// `RuntimeError` message as upstream.
    pub fn retrieve(&self, identifier: &str) -> Result<Option<String>> {
        let Some(storage) = self.storage else {
            return Err(PublicSelectorError::Adaptive(
                ADAPTIVE_DISABLED_MESSAGE.into(),
            ));
        };
        storage
            .retrieve_fingerprint(identifier)
            .map_err(PublicSelectorError::Adaptive)
    }

    /// `Selector.relocate`: search this page (the subtree below the selector)
    /// for the element `fingerprint` describes, returning the elements tied
    /// at the highest matching score when it reaches `percentage`.
    ///
    /// Upstream takes a `Dict`, an `HtmlElement` or a `Selector`, and the two
    /// overloads only pick the return wrapper (`list` vs `Selectors`); Rust
    /// expresses the input as [`RelocateElement`] and both overloads as the
    /// one `Vec<Selector>` return. Upstream calls this with the default
    /// `percentage=40`. Like `save`, the engine is the injected storage
    /// object, so a selector without `with_storage` gets the typed
    /// `RuntimeError` message instead of upstream's storage-free success.
    pub fn relocate(&self, element: RelocateElement<'_>, percentage: i64) -> Result<Vec<Self>> {
        let Some(storage) = self.storage else {
            return Err(PublicSelectorError::Adaptive(
                ADAPTIVE_DISABLED_MESSAGE.into(),
            ));
        };
        let scope = self.relocate_scope();
        match element {
            RelocateElement::Dict(fingerprint) => {
                self.relocate_with(storage, scope, fingerprint, percentage)
            }
            RelocateElement::Element(target) => {
                let node = adaptive_element(target)?;
                let fingerprint = storage
                    .fingerprint_json(target.dom, node)
                    .map_err(PublicSelectorError::Adaptive)?;
                self.relocate_with(storage, scope, &fingerprint, percentage)
            }
        }
    }

    fn relocate_with(
        &self,
        storage: &'dom dyn AdaptiveStorage,
        scope: NodeId,
        fingerprint: &str,
        percentage: i64,
    ) -> Result<Vec<Self>> {
        let nodes = storage
            .relocate(self.dom, scope, fingerprint, percentage)
            .map_err(PublicSelectorError::Adaptive)?;
        Ok(nodes
            .into_iter()
            .map(|id| self.wrap(SelectionNode::Node(id)))
            .collect())
    }

    pub fn has_class(&self, class_name: &str) -> bool {
        let Some(id) = self.element_id() else {
            return false;
        };
        self.dom
            .attr(id, "class")
            .is_some_and(|value| value.split_whitespace().any(|name| name == class_name))
    }

    pub fn urljoin(&self, relative_url: &str) -> String {
        urljoin(self.url, relative_url)
    }

    pub fn getitem(&self, key: &str) -> Result<&'dom str> {
        if self.is_text() {
            let message = "text nodes do not have attributes";
            return Err(PublicSelectorError::Type(message.into()));
        }
        let Some(id) = self.element_id() else {
            return Err(PublicSelectorError::Key(key.to_owned()));
        };
        let value = self.dom.attr(id, key);
        value.ok_or_else(|| PublicSelectorError::Key(key.to_owned()))
    }

    pub fn contains(&self, key: &str) -> bool {
        self.element_id()
            .is_some_and(|id| self.dom.attr(id, key).is_some())
    }

    pub fn css(&self, expression: &str) -> Result<Vec<Self>> {
        if self.is_text() {
            return Ok(Vec::new());
        }
        let Some(scope) = self.element_id() else {
            return Ok(Vec::new());
        };
        let mut results = Vec::new();
        css::select_each(self.dom, scope, expression, |node| {
            results.push(self.wrap(node));
        })?;
        Ok(results)
    }

    pub fn xpath(&self, expression: &str, variables: &[(String, String)]) -> Result<Vec<Self>> {
        if self.is_text() {
            return Ok(Vec::new());
        }
        let Some(scope) = self.element_id() else {
            return Ok(Vec::new());
        };
        let mut results = Vec::new();
        xpath::select_each(self.dom, scope, expression, variables, |node| {
            results.push(self.wrap(node));
        })?;
        Ok(results)
    }

    pub fn parent(&self) -> Option<Self> {
        let id = match &self.node {
            SelectionNode::Attribute(owner, _) => Some(*owner),
            SelectionNode::Node(id) if self.is_text() => {
                let container = self.dom.parent(*id)?;
                let children = self.dom.children(container);
                let position = children.iter().position(|child| child == id)?;
                // lxml smart strings attach a tail to the preceding element
                // or comment.
                let previous = position.checked_sub(1);
                previous.map(|index| children[index]).or(Some(container))
            }
            SelectionNode::Node(id) => self.dom.parent(*id),
        }?;
        if self.dom.node(id).kind == NodeKind::Document {
            return None;
        }
        Some(self.wrap(SelectionNode::Node(id)))
    }

    pub fn children(&self) -> Vec<Self> {
        let Some(id) = self.element_id() else {
            return Vec::new();
        };
        let mut results = Vec::new();
        for child in self.dom.element_children(id) {
            results.push(self.wrap(SelectionNode::Node(child)));
        }
        results
    }

    pub fn siblings(&self) -> Vec<Self> {
        let Some(parent) = self.parent() else {
            return Vec::new();
        };
        let children = parent.children();
        children
            .into_iter()
            .filter(|child| child.node != self.node)
            .collect()
    }

    /// Every element below this one, in document order (XPath `.//*`).
    pub fn below_elements(&self) -> Selectors<'dom> {
        let Some(id) = self.element_id() else {
            return Selectors::new(Vec::new());
        };
        let mut results = Vec::new();
        for descendant in self.dom.descendants_or_self(id) {
            if descendant != id && self.dom.node(descendant).is_element() {
                results.push(self.wrap(SelectionNode::Node(descendant)));
            }
        }
        Selectors::new(results)
    }

    /// Ancestors from the immediate parent upwards, as lxml's
    /// `iterancestors()`; text results have none.
    pub fn iterancestors(&self) -> impl Iterator<Item = Selector<'dom>> + '_ {
        let mut results = Vec::new();
        if let Some(id) = self.element_id() {
            for ancestor in self.dom.ancestors(id) {
                if self.dom.node(ancestor).is_element() {
                    results.push(self.wrap(SelectionNode::Node(ancestor)));
                }
            }
        }
        results.into_iter()
    }

    pub fn find_ancestor<F>(&self, predicate: F) -> Option<Selector<'dom>>
    where
        F: Fn(&Selector<'dom>) -> bool,
    {
        self.iterancestors().find(|ancestor| predicate(ancestor))
    }

    /// `Selector.path`: ancestors of this element, nearest first.
    pub fn path(&self) -> Selectors<'dom> {
        Selectors::new(self.iterancestors().collect())
    }

    pub fn next(&self) -> Option<Self> {
        let id = self.element_id()?;
        let sibling = self.dom.next_element_sibling(id);
        sibling.map(|sibling| self.wrap(SelectionNode::Node(sibling)))
    }

    pub fn previous(&self) -> Option<Self> {
        let id = self.element_id()?;
        let sibling = self.dom.prev_element_sibling(id);
        sibling.map(|sibling| self.wrap(SelectionNode::Node(sibling)))
    }

    /// Serialise this node: text for text results, outer HTML for elements.
    pub fn get(&self) -> String {
        self.html_content()
    }

    pub fn getall(&self) -> Vec<String> {
        vec![self.get()]
    }

    /// Parse the attached raw body (or the element text) as JSON.
    pub fn json(&self) -> Result<serde_json::Value> {
        let text = self.text();
        let source = if self.is_text() {
            text
        } else if self.raw_body.has_content() {
            self.raw_body
                .decode()
                .map_err(|error| PublicSelectorError::Decode(error.to_string()))?
        } else if !text.is_empty() {
            text
        } else {
            let options = TextOptions {
                strip: true,
                ..Default::default()
            };
            let text = self.get_all_text(options);
            return self.json_from_text(&text);
        };
        self.json_from_text(source)
    }

    fn json_from_text(&self, source: &str) -> Result<serde_json::Value> {
        serde_json::from_str(source).map_err(|error| {
            PublicSelectorError::Value(format!("response is not valid JSON: {error}"))
        })
    }

    pub fn get_all_text(&self, options: TextOptions<'_>) -> String {
        if self.is_text() {
            return self.text().to_owned();
        }
        let Some(root) = self.element_id() else {
            return String::new();
        };
        let mut stack = vec![root];
        let mut strings = Vec::new();
        while let Some(id) = stack.pop() {
            let node = self.dom.node(id);
            if node.kind == NodeKind::Element && is_ignored(options.ignore_tags, &node.tag) {
                continue;
            }
            match node.kind {
                NodeKind::Text => {
                    let text = if options.strip {
                        py_strip(&node.data)
                    } else {
                        &node.data
                    };
                    let keep = !node.data.is_empty()
                        && (!options.valid_values || !py_strip(text).is_empty());
                    if keep {
                        strings.push(text);
                    }
                }
                NodeKind::Element | NodeKind::Document => {
                    for child in self.dom.children(id).iter().rev() {
                        stack.push(*child);
                    }
                }
                _ => {}
            }
        }
        strings.join(options.separator)
    }

    pub fn find_all(
        &self,
        filters: &[FindFilter<'_>],
        keywords: &[(&str, &str)],
    ) -> Result<Vec<Self>> {
        if self.is_text() {
            return Ok(Vec::new());
        }
        if filters.is_empty() && keywords.is_empty() {
            return Err(PublicSelectorError::Type(
                "at least one search filter is required".into(),
            ));
        }
        let mut tags = Vec::new();
        let mut attributes: Vec<(&str, &str)> = Vec::new();
        for filter in filters {
            match filter {
                FindFilter::Tag(tag) => tags.push(*tag),
                FindFilter::Tags(items) => tags.extend(items.iter().copied()),
                FindFilter::Attributes(items) => {
                    for &(key, value) in *items {
                        set_attribute(&mut attributes, key, value);
                    }
                }
                _ => {}
            }
        }
        for &(key, value) in keywords {
            let key = match key {
                "class_" => "class",
                "for_" => "for",
                _ => key,
            };
            set_attribute(&mut attributes, key, value);
        }
        tags.sort_unstable();
        tags.dedup();
        if tags.is_empty() {
            tags.push("*");
        }
        let mut expressions = Vec::new();
        for tag in tags {
            let mut expression = tag.to_owned();
            for &(key, value) in &attributes {
                let classes: Vec<_> = value
                    .split(py_space)
                    .filter(|name| !name.is_empty())
                    .collect();
                if key == "class" && !classes.is_empty() {
                    for class in classes {
                        let escaped = escape_css_string(class);
                        expression.push_str(&format!("[class~=\"{escaped}\"]"));
                    }
                } else {
                    expression.push_str(&format!("[{key}=\"{}\"]", escape_css_string(value)));
                }
            }
            if expression != "*" {
                expressions.push(expression);
            }
        }
        let mut results = if expressions.is_empty() {
            self.xpath(".//*", &[])?
        } else {
            self.css(&expressions.join(", "))?
        };
        for filter in filters {
            if let FindFilter::Pattern(pattern) = filter {
                results.retain(|item| pattern.is_match(item.text()));
            }
        }
        for filter in filters {
            if let FindFilter::Predicate(predicate) = filter {
                results.retain(|item| predicate(item));
            }
        }
        Ok(results)
    }

    pub fn find(
        &self,
        filters: &[FindFilter<'_>],
        keywords: &[(&str, &str)],
    ) -> Result<Option<Self>> {
        Ok(self.find_all(filters, keywords)?.into_iter().next())
    }

    /// Text patterns also accept Python's `\Z` end-of-text anchor.
    /// Other syntax uses the regex crate; unsupported constructs return a
    /// regex error. Compiled expressions retain their flags even when
    /// `case_sensitive` is supplied.
    pub fn re(&self, pattern: RegexPattern<'_>, options: RegexOptions) -> Result<Vec<String>> {
        let cached: Option<Rc<Regex>>;
        let regex: &Regex = match pattern {
            RegexPattern::Text(text) => {
                let translated = python_end_anchor(text);
                cached = Some(get_or_compile_regex(
                    translated.as_ref(),
                    options.case_sensitive,
                )?);
                cached.as_deref().unwrap()
            }
            RegexPattern::Compiled(compiled) => compiled,
        };
        let text = if options.clean_match {
            Cow::Owned(clean_regex_text(self.text()))
        } else {
            Cow::Borrowed(self.text())
        };
        let mut result = Vec::new();
        let cap_len = regex.captures_len();
        if cap_len <= 1 {
            for found in regex.find_iter(&text) {
                let value = found.as_str();
                result.push(if options.replace_entities {
                    replace_entities(value)
                } else {
                    value.to_owned()
                });
            }
        } else {
            for captures in regex.captures_iter(&text) {
                for group in 1..cap_len {
                    let value = captures.get(group).map_or("", |value| value.as_str());
                    result.push(if options.replace_entities {
                        replace_entities(value)
                    } else {
                        value.to_owned()
                    });
                }
            }
        }
        Ok(result)
    }

    pub fn re_first(
        &self,
        pattern: RegexPattern<'_>,
        options: RegexOptions,
    ) -> Result<Option<String>> {
        let cached: Option<Rc<Regex>>;
        let regex: &Regex = match pattern {
            RegexPattern::Text(text) => {
                let translated = python_end_anchor(text);
                cached = Some(get_or_compile_regex(
                    translated.as_ref(),
                    options.case_sensitive,
                )?);
                cached.as_deref().unwrap()
            }
            RegexPattern::Compiled(compiled) => compiled,
        };
        let text = if options.clean_match {
            Cow::Owned(clean_regex_text(self.text()))
        } else {
            Cow::Borrowed(self.text())
        };
        let matched = if regex.captures_len() <= 1 {
            regex.find(&text).map(|m| m.as_str())
        } else {
            regex
                .captures(&text)
                .map(|caps| caps.get(1).map_or("", |m| m.as_str()))
        };
        Ok(matched.map(|value| {
            if options.replace_entities {
                replace_entities(value)
            } else {
                value.to_owned()
            }
        }))
    }

    pub fn re_first_or<T>(
        &self,
        pattern: RegexPattern<'_>,
        default: T,
        options: RegexOptions,
    ) -> Result<RegexFirst<T>> {
        Ok(match self.re_first(pattern, options)? {
            Some(value) => RegexFirst::Match(value),
            None => RegexFirst::Default(default),
        })
    }
}

/// Scrapling's `Selectors`: a list of `Selector` objects with flattened
/// `css`/`xpath`/`re` helpers.
#[derive(Debug)]
pub struct Selectors<'dom> {
    items: Vec<Selector<'dom>>,
}

impl<'dom> Selectors<'dom> {
    pub fn new(items: Vec<Selector<'dom>>) -> Self {
        Self { items }
    }

    pub fn iter(&self) -> std::slice::Iter<'_, Selector<'dom>> {
        self.items.iter()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Scrapling's `length` property; the same value as `len()`.
    pub fn length(&self) -> usize {
        self.items.len()
    }

    pub fn first(&self) -> Option<Selector<'dom>> {
        self.items.first().cloned()
    }

    pub fn last(&self) -> Option<Selector<'dom>> {
        self.items.last().cloned()
    }

    pub fn getitem(&self, position: isize) -> Result<Selector<'dom>> {
        Ok(index(&self.items, position)?.clone())
    }

    pub fn getitem_slice(
        &self,
        start: Option<isize>,
        stop: Option<isize>,
        step: isize,
    ) -> Result<Selectors<'dom>> {
        Ok(Selectors::new(slice(&self.items, start, stop, step)?))
    }

    pub fn xpath(
        &self,
        expression: &str,
        variables: &[(String, String)],
    ) -> Result<Selectors<'dom>> {
        let mut results = Vec::new();
        for item in &self.items {
            results.extend(item.xpath(expression, variables)?);
        }
        Ok(Selectors::new(results))
    }

    pub fn css(&self, expression: &str) -> Result<Selectors<'dom>> {
        let mut results = Vec::new();
        for item in &self.items {
            results.extend(item.css(expression)?);
        }
        Ok(Selectors::new(results))
    }

    pub fn re(&self, pattern: RegexPattern<'_>, options: RegexOptions) -> Result<Vec<String>> {
        let mut results = Vec::new();
        for item in &self.items {
            results.extend(item.re(pattern, options)?);
        }
        Ok(results)
    }

    pub fn re_first(
        &self,
        pattern: RegexPattern<'_>,
        options: RegexOptions,
    ) -> Result<Option<String>> {
        for item in &self.items {
            if let Some(value) = item.re_first(pattern, options)? {
                return Ok(Some(value));
            }
        }
        Ok(None)
    }

    pub fn search<F>(&self, predicate: F) -> Option<Selector<'dom>>
    where
        F: Fn(&Selector<'dom>) -> bool,
    {
        self.items.iter().find(|item| predicate(item)).cloned()
    }

    pub fn filter<F>(&self, predicate: F) -> Selectors<'dom>
    where
        F: Fn(&Selector<'dom>) -> bool,
    {
        let mut results = Vec::new();
        for item in &self.items {
            if predicate(item) {
                results.push(item.clone());
            }
        }
        Selectors::new(results)
    }

    pub fn get(&self) -> Option<String> {
        self.items.first().map(Selector::get)
    }

    pub fn get_or(&self, default: &str) -> String {
        match self.get() {
            Some(value) => value,
            None => default.to_owned(),
        }
    }

    pub fn getall(&self) -> Vec<String> {
        let mut results = Vec::new();
        for item in &self.items {
            results.push(item.get());
        }
        results
    }
}

fn is_ignored(ignore_tags: &[&str], tag: &str) -> bool {
    ignore_tags.contains(&"*") || ignore_tags.contains(&tag)
}

/// Python list indexing, including negative indices and an explicit
/// out-of-range error.
pub fn index<T>(items: &[T], position: isize) -> Result<&T> {
    let length = items.len() as i128;
    let mut position = position as i128;
    if position < 0 {
        position += length;
    }
    if position < 0 || position >= length {
        return Err(PublicSelectorError::Index);
    }
    Ok(&items[position as usize])
}

/// Python slice bounds. An omitted negative stop differs from an explicit
/// `-1`.
pub fn slice<T: Clone>(
    items: &[T],
    start: Option<isize>,
    stop: Option<isize>,
    step: isize,
) -> Result<Vec<T>> {
    if step == 0 {
        return Err(PublicSelectorError::Value(
            "slice step cannot be zero".into(),
        ));
    }
    let length = items.len() as i128;
    let step = step as i128;
    let reverse = step < 0;
    let bound = |value: isize| {
        let mut value = value as i128;
        if value < 0 {
            value += length;
        }
        if reverse {
            value.clamp(-1, length - 1)
        } else {
            value.clamp(0, length)
        }
    };
    let mut position = match start {
        Some(value) => bound(value),
        None if reverse => length - 1,
        None => 0,
    };
    let stop = match stop {
        Some(value) => bound(value),
        None if reverse => -1,
        None => length,
    };
    let mut result = Vec::new();
    loop {
        let in_range = if reverse {
            position > stop
        } else {
            position < stop
        };
        if !in_range {
            break;
        }
        result.push(items[position as usize].clone());
        position += step;
    }
    Ok(result)
}

/// Python `urllib.parse.urljoin` for the http(s) cases Scrapling documents.
/// RFC 3986 reference resolution with dot-segment removal; scheme-specific
/// normalisation (IDN, default ports) is not performed.
pub fn urljoin(base: &str, relative: &str) -> String {
    // `urllib.parse.urlsplit` removes leading C0 controls and spaces and every
    // ASCII tab or newline before it resolves the reference.
    let relative = normalize_urllib_input(relative);
    if relative.contains("://") || has_scheme(&relative) {
        return relative.to_string();
    }
    let (base_scheme, base_authority, base_path, base_query, _) = split_url(base);
    let origin = match base_authority {
        Some(authority) => format!("{base_scheme}://{authority}"),
        None => base_scheme.to_owned(),
    };
    if relative.is_empty() {
        return format!("{origin}{base_path}{base_query}");
    }
    if let Some(rest) = relative.strip_prefix("//") {
        return format!("{base_scheme}://{rest}");
    }
    if relative.starts_with('#') {
        return format!("{origin}{base_path}{base_query}{relative}");
    }
    if relative.starts_with('?') {
        return format!("{origin}{base_path}{relative}");
    }
    let (relative_path, relative_query, relative_fragment) = split_relative(&relative);
    let path = if relative_path.starts_with('/') {
        remove_dot_segments(relative_path)
    } else {
        let directory = match base_path.rfind('/') {
            Some(index) => &base_path[..=index],
            None => "/",
        };
        remove_dot_segments(&format!("{directory}{relative_path}"))
    };
    format!("{origin}{path}{relative_query}{relative_fragment}")
}

/// The preprocessing `urllib.parse.urlsplit` applies to its input: leading C0
/// control and space characters are stripped, and tabs, carriage returns and
/// newlines are removed everywhere.
fn normalize_urllib_input(url: &str) -> Cow<'_, str> {
    let trimmed = url.trim_start_matches(|character: char| character <= ' ');
    if trimmed.contains(['\t', '\n', '\r']) {
        Cow::Owned(trimmed.replace(['\t', '\n', '\r'], ""))
    } else {
        Cow::Borrowed(trimmed)
    }
}

fn has_scheme(value: &str) -> bool {
    let Some(index) = value.find(':') else {
        return false;
    };
    let scheme = &value[..index];
    let mut characters = scheme.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    characters.all(|character| character.is_ascii_alphanumeric() || "+-.".contains(character))
}

/// Split into `(scheme, authority, path, query, fragment)`; empty strings
/// when a component is absent except the optional authority.
fn split_url(url: &str) -> (&str, Option<&str>, &str, &str, &str) {
    let (scheme, rest) = match url.find("://") {
        Some(index) => (&url[..index], &url[index + 3..]),
        None => ("", url),
    };
    let (authority, rest) = if scheme.is_empty() {
        (None, rest)
    } else {
        match rest.find('/') {
            Some(index) => (Some(&rest[..index]), &rest[index..]),
            None => (Some(rest), ""),
        }
    };
    let (path, query, fragment) = split_relative(rest);
    (scheme, authority, path, query, fragment)
}

/// Split `path?query#fragment`; path is empty when the URL starts with a
/// query or fragment.
fn split_relative(rest: &str) -> (&str, &str, &str) {
    let (without_fragment, fragment) = match rest.find('#') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    let (path, query) = match without_fragment.find('?') {
        Some(index) => (&without_fragment[..index], &without_fragment[index..]),
        None => (without_fragment, ""),
    };
    (path, query, fragment)
}

fn remove_dot_segments(path: &str) -> String {
    let mut output: Vec<&str> = Vec::new();
    let absolute = path.starts_with('/');
    let trailing = path.ends_with('/') || path.ends_with("/.") || path.ends_with("/..");
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                output.pop();
            }
            other => output.push(other),
        }
    }
    let mut result = String::new();
    if absolute {
        result.push('/');
    }
    result.push_str(&output.join("/"));
    if trailing && !result.ends_with('/') {
        result.push('/');
    }
    if result.is_empty() {
        result.push('/');
    }
    result
}

fn set_attribute<'a>(attributes: &mut Vec<(&'a str, &'a str)>, key: &'a str, value: &'a str) {
    if let Some(item) = attributes.iter_mut().find(|item| item.0 == key) {
        item.1 = value;
    } else {
        attributes.push((key, value));
    }
}

fn escape_css_string(value: &str) -> String {
    let quoted = value.replace('"', "\\\"");
    let lines = quoted.replace('\n', "\\A ");
    let returns = lines.replace('\r', "\\D ");
    returns.replace('\u{c}', "\\C ")
}

fn py_space(character: char) -> bool {
    character.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&character)
}

fn python_end_anchor(pattern: &str) -> Cow<'_, str> {
    let mut characters = pattern.char_indices();
    let mut output = String::new();
    let mut copied = 0;
    while let Some((_, character)) = characters.next() {
        if character == '\\' {
            if let Some((index, 'Z')) = characters.next() {
                output.push_str(&pattern[copied..index]);
                output.push('z');
                copied = index + 1;
            }
        }
    }
    if copied == 0 {
        Cow::Borrowed(pattern)
    } else {
        output.push_str(&pattern[copied..]);
        Cow::Owned(output)
    }
}

fn clean_regex_text(value: &str) -> String {
    let mut output = String::new();
    let mut last_space = false;
    for character in value.chars() {
        let character = if matches!(character, '\t' | '\r' | '\n') {
            ' '
        } else {
            character
        };
        if character != ' ' || !last_space {
            output.push(character);
        }
        last_space = character == ' ';
    }
    py_strip(&output).to_owned()
}

fn replace_entities(value: &str) -> String {
    if !value.contains('&') {
        return value.to_owned();
    }
    static ENTITIES: OnceLock<Regex> = OnceLock::new();
    let expression = ENTITIES.get_or_init(|| {
        Regex::new(r"(?i)&([a-z0-9]+|#[0-9]+|#x[a-f0-9]+)(;?)").expect("constant entity regex")
    });
    expression
        .replace_all(value, |captures: &regex::Captures<'_>| {
            let entity = &captures[1];
            let number = if entity.starts_with("#x") || entity.starts_with("#X") {
                u32::from_str_radix(&entity[2..], 16).ok()
            } else if let Some(decimal) = entity.strip_prefix('#') {
                decimal.parse().ok()
            } else {
                html_entity_codepoint(entity)
                    .or_else(|| html_entity_codepoint(&entity.to_ascii_lowercase()))
            };
            let converted = number.and_then(entity_character);
            match converted {
                Some(character) => character.to_string(),
                None if &captures[2] == ";" => String::new(),
                None => captures[0].to_owned(),
            }
        })
        .into_owned()
}

fn entity_character(number: u32) -> Option<char> {
    if number == 0 || (0xd800..=0xdfff).contains(&number) {
        return Some('\u{fffd}');
    }
    if (0x80..=0x9f).contains(&number) {
        return windows_1252(number);
    }
    char::from_u32(number)
}

/// The HTML5 named-character-reference replacements for C1 code points, which
/// is Python's `html.unescape` mapping.
fn windows_1252(number: u32) -> Option<char> {
    let character = match number {
        0x80 => '\u{20ac}',
        0x82 => '\u{201a}',
        0x83 => '\u{192}',
        0x84 => '\u{201e}',
        0x85 => '\u{2026}',
        0x86 => '\u{2020}',
        0x87 => '\u{2021}',
        0x88 => '\u{2c6}',
        0x89 => '\u{2030}',
        0x8a => '\u{160}',
        0x8b => '\u{2039}',
        0x8c => '\u{152}',
        0x8e => '\u{17d}',
        0x91 => '\u{2018}',
        0x92 => '\u{2019}',
        0x93 => '\u{201c}',
        0x94 => '\u{201d}',
        0x95 => '\u{2022}',
        0x96 => '\u{2013}',
        0x97 => '\u{2014}',
        0x98 => '\u{2dc}',
        0x99 => '\u{2122}',
        0x9a => '\u{161}',
        0x9b => '\u{203a}',
        0x9c => '\u{153}',
        0x9e => '\u{17e}',
        0x9f => '\u{178}',
        _ => return None,
    };
    Some(character)
}
