//! Port of Scrapling's `Response` (upstream
//! `scrapling/engines/toolbelt/custom.py`), which subclasses `Selector`
//! (`scrapling/parser.py`) and therefore carries the whole element lookup
//! surface.
//!
//! The type keeps the response metadata, the raw body and the parsed arena DOM.
//! Element lookups delegate to `rustscrapling-select` and `rustscrapling-dom`,
//! the serialiser to `rustscrapling-dom::serialize`, the adaptive engine to
//! `rustscrapling-adaptive` and `markdown` to the extractor
//! (`rustscrapling-extract`), which already hold the Scrapling semantics, so a
//! `Response` reaches the same results as the upstream class.
//!
//! Recorded as `partial` in `docs/compat/`:
//!
//! * `follow` builds a spider `Request`, which belongs to the spiders crate.

use regex::{Regex, RegexBuilder};
use rustscrapling_adaptive::{
    element_to_dict, find_similar as adaptive_find_similar, relocate as adaptive_relocate,
    ElementDict, SqliteStorage,
};
use rustscrapling_dom::serialize::outer_html;
use rustscrapling_dom::{
    libxml_backend::{parse_html, CompatOptions},
    Dom, NodeId, NodeKind,
};
use rustscrapling_extract::compat::response_markdown;
use rustscrapling_http::fetcher::ParserConfig;
use rustscrapling_http::{charset_from_headers, decode_with_label, HttpResponse};
use rustscrapling_select::public_selector::{
    FindFilter, PublicSelectorError, Selector as PublicSelector,
};
use rustscrapling_select::{css, generate, text_search, xpath, SelectError, Selection};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use url::Url;

/// Metadata attached to a response (`meta=` upstream).
pub type Meta = BTreeMap<String, Value>;

/// A rejected response operation.
#[derive(Debug)]
pub enum ResponseError {
    /// The body could not be parsed as an HTML document.
    Parse(String),
    /// A selector was malformed or produced an unusable value.
    Select(SelectError),
    /// The public selector layer refused the expression.
    Public(PublicSelectorError),
    Regex(regex::Error),
    Url(url::ParseError),
    Json(serde_json::Error),
    /// The body is not valid UTF-8 where upstream would refuse to decode it.
    Encoding,
    /// The upstream operation has no Rust implementation yet.
    Unsupported(String),
    /// The adaptive storage is disabled, misconfigured or refused the call.
    Adaptive(String),
    /// The Markdown converter rejected the DOM.
    Markdown(String),
}

impl std::fmt::Display for ResponseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Parse(message) => write!(f, "could not parse the response body: {message}"),
            Self::Select(error) => write!(f, "{error}"),
            Self::Public(error) => write!(f, "{error}"),
            Self::Regex(error) => write!(f, "{error}"),
            Self::Url(error) => write!(f, "{error}"),
            Self::Json(error) => write!(f, "{error}"),
            Self::Encoding => write!(f, "response body is not valid UTF-8"),
            Self::Unsupported(message) => write!(f, "unsupported: {message}"),
            Self::Adaptive(message) => write!(f, "adaptive: {message}"),
            Self::Markdown(message) => write!(f, "markdown: {message}"),
        }
    }
}

impl std::error::Error for ResponseError {}

impl From<SelectError> for ResponseError {
    fn from(value: SelectError) -> Self {
        Self::Select(value)
    }
}

impl From<PublicSelectorError> for ResponseError {
    fn from(value: PublicSelectorError) -> Self {
        Self::Public(value)
    }
}

impl From<regex::Error> for ResponseError {
    fn from(value: regex::Error) -> Self {
        Self::Regex(value)
    }
}

impl From<url::ParseError> for ResponseError {
    fn from(value: url::ParseError) -> Self {
        Self::Url(value)
    }
}

impl From<serde_json::Error> for ResponseError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

/// One item returned by `css`/`xpath`: an element of the response (a nested
/// `Response`, the way upstream returns `Selector` objects) or the string of a
/// text node.
#[derive(Clone, Debug)]
pub enum Selected {
    Element(Box<Response>),
    Text(String),
}

impl Selected {
    pub fn element(&self) -> Option<&Response> {
        match self {
            Self::Element(element) => Some(element.as_ref()),
            Self::Text(_) => None,
        }
    }

    /// The string of a text result; `None` for elements, whose serialised
    /// markup is not available yet.
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Element(_) => None,
            Self::Text(text) => Some(text),
        }
    }
}

/// Arguments of `Selector.get_all_text`.
#[derive(Clone, Copy, Debug)]
pub struct AllTextOptions<'a> {
    pub separator: &'a str,
    pub strip: bool,
    pub ignore_tags: &'a [&'a str],
    pub valid_values: bool,
}

impl Default for AllTextOptions<'_> {
    fn default() -> Self {
        Self {
            separator: "\n",
            strip: false,
            ignore_tags: &["script", "style"],
            valid_values: true,
        }
    }
}

/// Arguments of `Selector.re`/`re_first`.
#[derive(Clone, Copy, Debug)]
pub struct RegexOptions {
    /// Upstream replaces HTML entities in the matches. The arena DOM already
    /// holds decoded text, so no entity survives here.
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

/// A response body with its metadata, parsed once into the arena DOM.
///
/// Cloning is cheap: the DOM, the body and the metadata are shared, and only
/// the selected node changes, which is how nested `Response` views (upstream
/// `Selector` objects) are produced.
#[derive(Clone, Debug)]
pub struct Response {
    pub status: u16,
    pub reason: String,
    pub method: String,
    /// `adaptive_domain or url`, as upstream resolves it during construction.
    pub url: String,
    pub cookies: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
    pub request_headers: Vec<(String, String)>,
    /// Redirect responses, oldest first.
    pub history: Vec<Response>,
    pub meta: Meta,
    pub encoding: String,
    /// `adaptive=`, `storage=` and `storage_args=` of the selector config, which
    /// `save`/`retrieve` need.
    pub adaptive: AdaptiveConfig,
    body: Arc<Vec<u8>>,
    dom: Arc<Dom>,
    root: NodeId,
}

/// The adaptive selector configuration of one response.
///
/// Upstream keeps the storage object itself; the Rust port keeps the settings
/// and opens the SQLite file for each `save`/`retrieve` call, so a `Response`
/// stays plain data that clones and moves across threads.
#[derive(Clone, Debug, Default)]
pub struct AdaptiveConfig {
    /// `adaptive=True` upstream; `save`/`retrieve` refuse to run without it.
    pub enabled: bool,
    /// Python class name of the storage backend, `SQLiteStorageSystem` by default.
    pub storage: Option<String>,
    /// `storage_args["storage_file"]`: the SQLite file the fingerprints go to.
    pub storage_file: Option<PathBuf>,
}

/// Arguments of `Selector.find_similar`.
#[derive(Clone, Copy, Debug)]
pub struct SimilarOptions<'a> {
    pub similarity_threshold: f64,
    pub ignore_attributes: &'a [&'a str],
    pub match_text: bool,
}

impl Default for SimilarOptions<'_> {
    fn default() -> Self {
        Self {
            similarity_threshold: 0.2,
            ignore_attributes: &["href", "src"],
            match_text: false,
        }
    }
}

/// The upstream `relocate(element=...)` argument: a fingerprint dictionary, a
/// `Selector` or an element from another page.
pub enum RelocateTarget<'a> {
    Dict(&'a ElementDict),
    Element(&'a Response),
}

/// Arguments of [`Response::new`], in the order of upstream `Response.__init__`.
pub struct ResponseInit<'a> {
    pub url: &'a str,
    pub content: &'a [u8],
    pub status: u16,
    pub reason: &'a str,
    pub cookies: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
    pub request_headers: Vec<(String, String)>,
    pub encoding: &'a str,
    pub method: &'a str,
    pub history: Vec<Response>,
    pub meta: Meta,
    /// The `**selector_config` upstream pops `adaptive_domain` and
    /// `keep_comments` from.
    pub config: ParserConfig,
}

impl<'a> ResponseInit<'a> {
    /// The upstream defaults: method `GET`, encoding `utf-8`, no history, no
    /// metadata and the default parser configuration.
    pub fn new(url: &'a str, content: &'a [u8], status: u16, reason: &'a str) -> Self {
        Self {
            url,
            content,
            status,
            reason,
            cookies: Vec::new(),
            headers: Vec::new(),
            request_headers: Vec::new(),
            encoding: "utf-8",
            method: "GET",
            history: Vec::new(),
            meta: BTreeMap::new(),
            config: ParserConfig::default(),
        }
    }
}

impl Response {
    pub fn new(init: ResponseInit<'_>) -> Result<Self, ResponseError> {
        // Upstream `Response.__init__` (`engines/toolbelt/custom.py`) encodes a
        // `str` content to UTF-8 and hands the bytes plus the `encoding` label
        // to `Selector`; an unknown label raises `LookupError` there, so it is
        // a typed error here instead of a silent fallback.
        let text = decode_with_label(init.encoding, init.content).ok_or_else(|| {
            ResponseError::Parse(format!("unknown encoding: '{}'", init.encoding))
        })?;
        let dom = parse_html(
            &text,
            &CompatOptions {
                keep_comments: init.config.keep_comments,
                huge_tree: init.config.huge_tree,
                ..CompatOptions::default()
            },
        )
        .map_err(ResponseError::Parse)?;
        let root = dom
            .document_element()
            .ok_or_else(|| ResponseError::Parse("body has no root element".into()))?;
        Ok(Self {
            status: init.status,
            reason: init.reason.to_owned(),
            method: init.method.to_owned(),
            url: init.config.response_url(init.url).to_owned(),
            cookies: init.cookies,
            headers: init.headers,
            request_headers: init.request_headers,
            history: init.history,
            meta: init.meta,
            encoding: init.encoding.to_owned(),
            adaptive: adaptive_config(&init.config),
            body: Arc::new(init.content.to_vec()),
            dom: Arc::new(dom),
            root,
        })
    }

    /// Build a response from an HTTP client result, which is how the fetchers
    /// hand their payload to the parser. The charset comes from the
    /// `Content-Type` parameter and falls back to detection, as upstream
    /// `ResponseFactory` does.
    pub fn from_http(
        method: &str,
        response: &HttpResponse,
        request_headers: Vec<(String, String)>,
        config: &ParserConfig,
    ) -> Result<Self, ResponseError> {
        let declared = charset_from_headers(&response.headers);
        let encoding = declared
            .as_deref()
            .map(|label| label.trim().trim_matches('"').to_owned())
            .unwrap_or_else(|| "utf-8".into());
        // Upstream `ResponseFactory` passes the header charset (default
        // `utf-8`) to `Selector(encoding=...)`; an unknown label raises
        // `LookupError` there, so it is a typed error here as well.
        let text = decode_with_label(&encoding, &response.body)
            .ok_or_else(|| ResponseError::Parse(format!("unknown encoding: '{encoding}'")))?;
        let dom = parse_html(
            &text,
            &CompatOptions {
                keep_comments: config.keep_comments,
                huge_tree: config.huge_tree,
                ..CompatOptions::default()
            },
        )
        .map_err(ResponseError::Parse)?;
        let root = dom
            .document_element()
            .ok_or_else(|| ResponseError::Parse("body has no root element".into()))?;
        Ok(Self {
            status: response.status,
            // The HTTP client does not expose a reason phrase; upstream keeps
            // whatever its transport reported.
            reason: String::new(),
            method: method.to_owned(),
            url: config.response_url(&response.final_url).to_owned(),
            cookies: cookies_from_headers(&response.headers),
            headers: response.headers.clone(),
            request_headers,
            history: Vec::new(),
            meta: BTreeMap::new(),
            encoding,
            adaptive: adaptive_config(config),
            body: Arc::new(response.body.clone()),
            dom: Arc::new(dom),
            root,
        })
    }

    /// `Response.body`: the raw payload, untouched.
    pub fn body(&self) -> &[u8] {
        &self.body
    }

    /// The parsed document, for callers that need to drive the selector
    /// engines directly.
    pub fn dom(&self) -> &Dom {
        &self.dom
    }

    /// The node this response currently stands for.
    pub fn root_id(&self) -> NodeId {
        self.root
    }

    /// A nested response over one node of the same document, which is what
    /// upstream does when it returns child `Selector` objects.
    pub fn view(&self, root: NodeId) -> Self {
        let mut view = self.clone();
        view.root = root;
        view
    }

    /// `Selector.tag`.
    pub fn tag(&self) -> &str {
        &self.dom.node(self.root).tag
    }

    /// `Selector.text`: the element's own leading text, not its descendants'.
    pub fn text(&self) -> &str {
        self.dom.text(self.root).unwrap_or("")
    }

    /// `Selector.attrib`.
    pub fn attrib(&self) -> Vec<(String, String)> {
        self.dom.node(self.root).attrs.clone()
    }

    /// `Selector.__getitem__`: one attribute, or `None` when it is absent.
    pub fn attribute(&self, name: &str) -> Option<&str> {
        self.dom.attr(self.root, name)
    }

    /// `Selector.__contains__`.
    pub fn contains_attribute(&self, name: &str) -> bool {
        self.attribute(name).is_some()
    }

    /// `Selector.has_class`.
    pub fn has_class(&self, class_name: &str) -> bool {
        self.attribute("class")
            .is_some_and(|classes| classes.split_whitespace().any(|name| name == class_name))
    }

    /// `Selector.css`, including `::text` and `::attr(name)` results.
    pub fn css(&self, selector: &str) -> Result<Vec<Selected>, ResponseError> {
        let items: Vec<Selection> = css::css(&self.dom, self.root, selector)?;
        Ok(items.into_iter().map(|item| self.selected(item)).collect())
    }

    /// `Selector.xpath`.
    pub fn xpath(&self, expression: &str) -> Result<Vec<Selected>, ResponseError> {
        let items: Vec<Selection> = xpath::xpath(&self.dom, self.root, expression, &[])?;
        Ok(items.into_iter().map(|item| self.selected(item)).collect())
    }

    /// `Selector.find_by_text`.
    pub fn find_by_text(&self, text: &str, options: text_search::FindByTextOpts) -> Vec<Self> {
        text_search::find_by_text(&self.dom, self.root, text, options)
            .into_iter()
            .map(|id| self.view(id))
            .collect()
    }

    /// `Selector.find_by_regex`.
    pub fn find_by_regex(
        &self,
        pattern: &str,
        options: text_search::FindByRegexOpts,
    ) -> Result<Vec<Self>, ResponseError> {
        let nodes = text_search::find_by_regex(&self.dom, self.root, pattern, options)?;
        Ok(nodes.into_iter().map(|id| self.view(id)).collect())
    }

    /// The `Selector` view of this node: the filter vocabulary of
    /// `find`/`find_all`, the serialiser, and the raw body upstream keeps on
    /// `_raw_body`, which is always the response bytes.
    pub fn selector(&self) -> Result<PublicSelector<'_>, ResponseError> {
        Ok(PublicSelector::new(self.dom.as_ref(), self.root)?
            .with_url(&self.url)
            .with_body(self.body.as_slice()))
    }

    /// `Selector.find_all`: tag names, tag-name lists, attribute mappings,
    /// regular expressions and predicates, plus `keywords` attributes.
    pub fn find_all(
        &self,
        filters: &[FindFilter<'_>],
        keywords: &[(&str, &str)],
    ) -> Result<Vec<Self>, ResponseError> {
        let selector = self.selector()?;
        Ok(selector
            .find_all(filters, keywords)?
            .into_iter()
            .filter_map(|item| item.element_id())
            .map(|id| self.view(id))
            .collect())
    }

    /// `Selector.find`: the first `find_all` result, `None` when nothing matches.
    pub fn find(
        &self,
        filters: &[FindFilter<'_>],
        keywords: &[(&str, &str)],
    ) -> Result<Option<Self>, ResponseError> {
        Ok(self.find_all(filters, keywords)?.into_iter().next())
    }

    /// `Selector.get`: the outer HTML of an element, the text of a text result.
    pub fn get(&self) -> String {
        match self.dom.node(self.root).kind {
            NodeKind::Text => self.dom.node(self.root).data.clone(),
            _ => outer_html(&self.dom, self.root),
        }
    }

    /// `Selector.getall`: a single-element list holding `get`.
    pub fn getall(&self) -> Vec<String> {
        vec![self.get()]
    }

    /// `Selector.html_content`: the same serialisation as `get` for elements.
    pub fn html_content(&self) -> String {
        self.get()
    }

    /// `Selector.prettify`: lxml's `pretty_print=True` dump, ported in
    /// `rustscrapling_select::pretty`.
    pub fn prettify(&self) -> Result<String, ResponseError> {
        if self.dom.node(self.root).kind == NodeKind::Text {
            return Ok(self.dom.node(self.root).data.clone());
        }
        Ok(rustscrapling_select::pretty::pretty_html(
            self.dom.as_ref(),
            self.root,
        ))
    }

    /// `Selector.find_similar`: elements at the same depth with the same tag
    /// chain whose attributes are similar enough.
    pub fn find_similar(&self, options: SimilarOptions<'_>) -> Vec<Self> {
        adaptive_find_similar(
            self.dom.as_ref(),
            self.root,
            options.similarity_threshold,
            options.ignore_attributes,
            options.match_text,
        )
        .into_iter()
        .map(|id| self.view(id))
        .collect()
    }

    /// `Selector.relocate`: search a (possibly changed) page for the element the
    /// fingerprint describes, keeping the highest-scoring matches at or above
    /// `percentage`.
    ///
    /// Upstream's `selector_type` only picks between two Python wrappers of the
    /// same elements, so the Rust `Vec<Response>` is both of the overload
    /// return types.
    pub fn relocate(&self, target: RelocateTarget<'_>, percentage: i64) -> Vec<Self> {
        let fingerprint;
        let dict = match target {
            RelocateTarget::Dict(dict) => dict,
            RelocateTarget::Element(element) => {
                fingerprint = element_to_dict(element.dom.as_ref(), element.root);
                &fingerprint
            }
        };
        adaptive_relocate(self.dom.as_ref(), self.root, dict, percentage)
            .into_iter()
            .map(|id| self.view(id))
            .collect()
    }

    /// `Selector.save`: store the element's fingerprint under `identifier`.
    pub fn save(&self, element: &Self, identifier: &str) -> Result<(), ResponseError> {
        let storage = self.adaptive_storage()?;
        let node = if element.dom.node(element.root).kind == NodeKind::Text {
            // Upstream moves a text node up to its parent before saving.
            element.dom.parent(element.root).ok_or_else(|| {
                ResponseError::Adaptive("the text node has no parent element".into())
            })?
        } else {
            element.root
        };
        storage
            .save_element(element.dom.as_ref(), node, identifier)
            .map_err(|error| ResponseError::Adaptive(error.to_string()))
    }

    /// `Selector.retrieve`: the fingerprint stored under `identifier`.
    pub fn retrieve(&self, identifier: &str) -> Result<Option<ElementDict>, ResponseError> {
        self.adaptive_storage()?
            .retrieve(identifier)
            .map_err(|error| ResponseError::Adaptive(error.to_string()))
    }

    /// `Response.markdown`: strip noise and hidden content, then convert the
    /// page or every `css_selector` match to Markdown.
    pub fn markdown(
        &self,
        css_selector: Option<&str>,
        main_content_only: bool,
    ) -> Result<String, ResponseError> {
        response_markdown(
            self.dom.as_ref(),
            self.root,
            css_selector,
            main_content_only,
        )
        .map_err(ResponseError::Markdown)
    }

    fn adaptive_storage(&self) -> Result<SqliteStorage, ResponseError> {
        if !self.adaptive.enabled {
            let message = "Can't use `adaptive` features while it's disabled globally, \
                           you have to start a new class instance.";
            return Err(ResponseError::Adaptive(message.into()));
        }
        match self.adaptive.storage.as_deref() {
            None | Some("SQLiteStorageSystem") => {}
            Some(storage) => {
                let message = format!(
                    "only the SQLite adaptive storage is implemented; `{storage}` has no Rust port"
                );
                return Err(ResponseError::Unsupported(message));
            }
        }
        let Some(path) = self.adaptive.storage_file.as_deref() else {
            let message = "adaptive storage needs `storage_args={\"storage_file\": \"...\"}`; \
                           upstream's default file lives inside its package directory";
            return Err(ResponseError::Unsupported(message.into()));
        };
        let url = self.url.as_str();
        SqliteStorage::open(path, Some(url))
            .map_err(|error| ResponseError::Adaptive(error.to_string()))
    }

    /// `Selector.get_all_text`: every descendant string, ignoring the text
    /// inside `ignore_tags`.
    pub fn get_all_text(&self, options: AllTextOptions<'_>) -> String {
        let mut parts: Vec<&str> = Vec::new();
        for id in self.dom.descendants_or_self(self.root) {
            let node = self.dom.node(id);
            if node.kind != NodeKind::Text || node.data.is_empty() {
                continue;
            }
            if self.is_ignored(id, options.ignore_tags) {
                continue;
            }
            let text = if options.strip {
                node.data.trim()
            } else {
                node.data.as_str()
            };
            if !options.valid_values || !text.trim().is_empty() {
                parts.push(text);
            }
        }
        parts.join(options.separator)
    }

    fn is_ignored(&self, id: NodeId, ignore_tags: &[&str]) -> bool {
        if ignore_tags.is_empty() {
            return false;
        }
        let parent = match self.dom.parent(id) {
            Some(parent) => parent,
            None => return false,
        };
        std::iter::once(parent)
            .chain(self.dom.ancestors(parent))
            .any(|node| {
                let node = self.dom.node(node);
                node.is_element() && ignore_tags.contains(&node.tag.as_str())
            })
    }

    /// `Selector.re`: regex matches of the element's own text. Capture groups
    /// are flattened the way Python's `re.findall` returns them.
    pub fn re(&self, pattern: &str, options: RegexOptions) -> Result<Vec<String>, ResponseError> {
        let regex = RegexBuilder::new(pattern)
            .case_insensitive(!options.case_sensitive)
            .build()?;
        let raw = self.text();
        let input = if options.clean_match {
            text_search::clean_text(raw)
        } else {
            raw.to_owned()
        };
        Ok(find_all(&regex, &input))
    }

    /// `Selector.re_first`, with `None` for the upstream default.
    pub fn re_first(
        &self,
        pattern: &str,
        options: RegexOptions,
    ) -> Result<Option<String>, ResponseError> {
        Ok(self.re(pattern, options)?.into_iter().next())
    }

    /// `Selector.json`: the raw body first, then the element text, then the
    /// collected text, as upstream falls back.
    pub fn json(&self) -> Result<Value, ResponseError> {
        if !self.body.is_empty() {
            let text = std::str::from_utf8(&self.body).map_err(|_| ResponseError::Encoding)?;
            return serde_json::from_str(text).map_err(Into::into);
        }
        let text = self.text();
        if !text.is_empty() {
            return serde_json::from_str(text).map_err(Into::into);
        }
        let text = self.get_all_text(AllTextOptions {
            strip: true,
            ..AllTextOptions::default()
        });
        serde_json::from_str(&text).map_err(Into::into)
    }

    /// `Selector.urljoin`.
    pub fn urljoin(&self, relative_url: &str) -> Result<String, ResponseError> {
        Ok(Url::parse(&self.url)?.join(relative_url)?.into())
    }

    /// `Selector.parent`, `None` above the document element.
    pub fn parent(&self) -> Option<Self> {
        self.element_parent().map(|id| self.view(id))
    }

    fn element_parent(&self) -> Option<NodeId> {
        self.dom
            .parent(self.root)
            .filter(|id| self.dom.node(*id).is_element())
    }

    /// `Selector.below_elements`: every element below this one.
    pub fn below_elements(&self) -> Vec<Self> {
        self.dom
            .descendants_or_self(self.root)
            .into_iter()
            .skip(1)
            .filter(|id| self.dom.node(*id).is_element())
            .map(|id| self.view(id))
            .collect()
    }

    /// `Selector.children`.
    pub fn children(&self) -> Vec<Self> {
        self.dom
            .element_children(self.root)
            .into_iter()
            .map(|id| self.view(id))
            .collect()
    }

    /// `Selector.siblings`: the other elements of the parent.
    pub fn siblings(&self) -> Vec<Self> {
        let Some(parent) = self.element_parent() else {
            return Vec::new();
        };
        self.dom
            .element_children(parent)
            .into_iter()
            .filter(|id| *id != self.root)
            .map(|id| self.view(id))
            .collect()
    }

    /// `Selector.iterancestors`: bottom-up, starting at the parent.
    pub fn iterancestors(&self) -> Vec<Self> {
        self.dom
            .ancestors(self.root)
            .into_iter()
            .filter(|id| self.dom.node(*id).is_element())
            .map(|id| self.view(id))
            .collect()
    }

    /// `Selector.find_ancestor`: the closest ancestor the predicate accepts.
    pub fn find_ancestor(&self, predicate: impl Fn(&Self) -> bool) -> Option<Self> {
        self.iterancestors()
            .into_iter()
            .find(|ancestor| predicate(ancestor))
    }

    /// `Selector.path`: the ancestors of this element.
    pub fn path(&self) -> Vec<Self> {
        self.iterancestors()
    }

    /// `Selector.next`.
    pub fn next(&self) -> Option<Self> {
        self.dom
            .next_element_sibling(self.root)
            .map(|id| self.view(id))
    }

    /// `Selector.previous`.
    pub fn previous(&self) -> Option<Self> {
        self.dom
            .prev_element_sibling(self.root)
            .map(|id| self.view(id))
    }

    /// `Selector.generate_css_selector`.
    pub fn generate_css_selector(&self) -> Result<String, ResponseError> {
        generate::generate_css_selector(&self.dom, self.root).map_err(Into::into)
    }

    /// `Selector.generate_full_css_selector`.
    pub fn generate_full_css_selector(&self) -> Result<String, ResponseError> {
        generate::generate_full_css_selector(&self.dom, self.root).map_err(Into::into)
    }

    /// `Selector.generate_xpath_selector`.
    pub fn generate_xpath_selector(&self) -> Result<String, ResponseError> {
        generate::generate_xpath_selector(&self.dom, self.root).map_err(Into::into)
    }

    /// `Selector.generate_full_xpath_selector`.
    pub fn generate_full_xpath_selector(&self) -> Result<String, ResponseError> {
        generate::generate_full_xpath_selector(&self.dom, self.root).map_err(Into::into)
    }

    fn selected(&self, item: Selection) -> Selected {
        match item {
            Selection::Element(id) => Selected::Element(Box::new(self.view(id))),
            Selection::Text(text) => Selected::Text(text),
        }
    }
}

/// The adaptive settings of a parser configuration.
fn adaptive_config(config: &ParserConfig) -> AdaptiveConfig {
    AdaptiveConfig {
        enabled: config.adaptive.unwrap_or(false),
        storage: config.storage.clone(),
        storage_file: config
            .storage_args
            .as_ref()
            .and_then(|args| args.get("storage_file"))
            .map(PathBuf::from),
    }
}

/// Python `re.findall`: whole matches without groups, the group values (all
/// groups, flattened) when the pattern has any.
fn find_all(regex: &Regex, input: &str) -> Vec<String> {
    let groups = regex.captures_len().saturating_sub(1);
    let mut matches = Vec::new();
    if groups == 0 {
        for found in regex.find_iter(input) {
            matches.push(found.as_str().to_owned());
        }
        return matches;
    }
    for captures in regex.captures_iter(input) {
        for index in 1..captures.len() {
            matches.push(
                captures
                    .get(index)
                    .map(|found| found.as_str().to_owned())
                    .unwrap_or_default(),
            );
        }
    }
    matches
}

/// The cookies carried by `Set-Cookie` headers: the name/value pair of each
/// header, with the cookie attributes dropped.
pub fn cookies_from_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    let mut cookies = Vec::new();
    for (name, value) in headers {
        if !name.eq_ignore_ascii_case("set-cookie") {
            continue;
        }
        let pair = value.split(';').next().unwrap_or_default().trim();
        if let Some((cookie_name, cookie_value)) = pair.split_once('=') {
            let cookie_name = cookie_name.trim();
            if !cookie_name.is_empty() {
                cookies.push((cookie_name.to_owned(), cookie_value.trim().to_owned()));
            }
        }
    }
    cookies
}
