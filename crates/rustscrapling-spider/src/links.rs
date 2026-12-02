//! Pure URL discovery primitive, mirroring upstream
//! `scrapling.spiders.links`.
//!
//! Upstream `LinkExtractor` reads links out of a parsed `Response` and applies
//! regex allow/deny rules, domain filters, extension filters, HTML5
//! whitespace stripping and URL canonicalization. `restrict_css` and
//! `restrict_xpath` narrow the search to the matching subtrees through the
//! same selector engine the extraction tier uses; a restriction that matches
//! nothing yields no links, like upstream.

use super::SpiderFetchError;
use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use rustscrapling_dom::{Dom, NodeId};
use rustscrapling_select::css::css;
use rustscrapling_select::xpath::xpath;
use rustscrapling_select::Selection;
use std::collections::HashSet;
use std::sync::Arc;
use url::Url;

/// Extensions upstream refuses to follow by default.
pub const IGNORED_EXTENSIONS: &[&str] = &[
    // archives
    "7z", "7zip", "bz2", "rar", "tar", "tar.gz", "xz", "zip", // images
    "mng", "pct", "bmp", "gif", "jpg", "jpeg", "png", "pst", "psp", "tif", "tiff", "ai", "drw",
    "dxf", "eps", "ps", "svg", "cdr", "ico", "webp", // audio
    "mp3", "wma", "ogg", "wav", "ra", "aac", "mid", "au", "aiff", // video
    "3gp", "asf", "asx", "avi", "mov", "mp4", "mpg", "qt", "rm", "swf", "wmv", "m4a", "m4v", "flv",
    "webm", // office suites
    "xls", "xlsm", "xlsx", "xltm", "xltx", "potm", "potx", "ppt", "pptm", "pptx", "pps", "doc",
    "docb", "docm", "docx", "dotm", "dotx", "odt", "ods", "odg", "odp", // other
    "css", "pdf", "exe", "bin", "rss", "dmg", "iso", "apk", "jar", "sh", "rb", "js", "hta", "bat",
    "cpl", "msi", "msp", "py",
];

/// Upstream `valid_schemas`.
const VALID_SCHEMES: [&str; 3] = ["http", "https", "file"];

/// HTML5 whitespace, as removed by `w3lib.html.strip_html5_whitespace`.
fn strip_html5_whitespace(value: &str) -> &str {
    value.trim_matches(|c| matches!(c, ' ' | '\t' | '\n' | '\u{0c}' | '\r'))
}

/// Canonicalization used by upstream `Scheduler` fingerprints and by
/// `LinkExtractor`. Sorts query parameters, drops an empty query and keeps the
/// fragment only when asked to, so `"/x"` and `"/x?"` collapse.
pub fn canonical_url(raw: &str, keep_fragment: bool) -> Option<String> {
    let mut url = Url::parse(raw).ok()?;
    if !keep_fragment {
        url.set_fragment(None);
    }
    if url.query().is_some_and(str::is_empty) {
        url.set_query(None);
    } else if url.query().is_some() {
        let mut pairs: Vec<(String, String)> = url
            .query_pairs()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        pairs.sort();
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        for (key, value) in &pairs {
            serializer.append_pair(key, value);
        }
        let query = serializer.finish();
        url.set_query((!query.is_empty()).then_some(query.as_str()));
    }
    Some(url.to_string())
}

/// Every dotted suffix of the last path segment, lowercase: upstream
/// `_url_extensions("dataset.tar.gz") == ("tar.gz", "gz")`.
fn url_extensions(url: &str) -> Vec<String> {
    let Ok(parsed) = Url::parse(url) else {
        return Vec::new();
    };
    let last = parsed.path().rsplit('/').next().unwrap_or_default();
    if !last.contains('.') {
        return Vec::new();
    }
    let lower = last.to_ascii_lowercase();
    let parts: Vec<&str> = lower.split('.').collect();
    (1..parts.len())
        .filter(|index| !parts[*index].is_empty())
        .map(|index| parts[index..].join("."))
        .collect()
}

fn host_matches(host: &str, domain: &str) -> bool {
    host == domain || host.ends_with(&format!(".{domain}"))
}

fn lowercase_domains(domains: &[String]) -> Vec<String> {
    let mut lowered = Vec::with_capacity(domains.len());
    for domain in domains {
        lowered.push(domain.to_ascii_lowercase());
    }
    lowered
}

fn extension_set(extensions: &[String]) -> HashSet<String> {
    let mut set = HashSet::new();
    for extension in extensions {
        let lowered = extension.to_ascii_lowercase();
        set.insert(lowered.trim_start_matches('.').to_owned());
    }
    set
}

fn default_extension_set() -> HashSet<String> {
    let mut set = HashSet::with_capacity(IGNORED_EXTENSIONS.len());
    for extension in IGNORED_EXTENSIONS {
        set.insert((*extension).to_owned());
    }
    set
}

/// Append element matches to a scope list without visiting a node twice.
fn extend_scopes(scopes: &mut Vec<NodeId>, selected: Vec<Selection>) {
    for selection in selected {
        let Selection::Element(id) = selection else {
            continue;
        };
        if !scopes.contains(&id) {
            scopes.push(id);
        }
    }
}

/// Callback applied to each extracted URL before filtering; `None` drops it
/// (upstream `process`).
pub type ProcessFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Constructor arguments of [`LinkExtractor`], mirroring the upstream keywords.
#[derive(Clone, Debug)]
pub struct LinkExtractorConfig {
    /// Regex patterns a URL must match to be kept. Empty means match all.
    pub allow: Vec<String>,
    /// Regex patterns a URL must not match. Takes precedence over `allow`.
    pub deny: Vec<String>,
    /// Hosts to keep, matching the exact host or any subdomain.
    pub allow_domains: Vec<String>,
    /// Hosts to exclude, same matching rules as `allow_domains`.
    pub deny_domains: Vec<String>,
    /// CSS selectors that scope extraction to matching subtrees
    /// (upstream `restrict_css`). Empty means the whole document.
    pub restrict_css: Vec<String>,
    /// XPath expressions that scope extraction to matching subtrees
    /// (upstream `restrict_xpath`). Empty means the whole document.
    pub restrict_xpath: Vec<String>,
    /// Element tags to read links from. Defaults to `a` and `area`.
    pub tags: Vec<String>,
    /// Attributes on those tags to read URLs from. Defaults to `href`.
    pub attrs: Vec<String>,
    /// Canonicalize URLs before filtering.
    pub canonicalize: bool,
    /// Strip HTML5 whitespace from extracted URLs.
    pub strip: bool,
    /// Keep the fragment while canonicalizing.
    pub keep_fragment: bool,
    /// Extensions to drop. `None` keeps the upstream default set; `Some(vec![])`
    /// allows everything.
    pub deny_extensions: Option<Vec<String>>,
}

impl Default for LinkExtractorConfig {
    fn default() -> Self {
        Self::upstream_defaults()
    }
}

impl LinkExtractorConfig {
    /// Upstream defaults: `tags=("a", "area")`, `attrs=("href",)`,
    /// `canonicalize=True`, `strip=True`, `keep_fragment=False`, and the default
    /// ignored-extension set.
    pub fn upstream_defaults() -> Self {
        Self {
            allow: Vec::new(),
            deny: Vec::new(),
            allow_domains: Vec::new(),
            deny_domains: Vec::new(),
            restrict_css: Vec::new(),
            restrict_xpath: Vec::new(),
            tags: vec!["a".to_string(), "area".to_string()],
            attrs: vec!["href".to_string()],
            canonicalize: true,
            strip: true,
            keep_fragment: false,
            deny_extensions: None,
        }
    }
}

/// Regex-based link discovery over a single HTML document.
pub struct LinkExtractor {
    allow: Vec<regex::Regex>,
    deny: Vec<regex::Regex>,
    allow_domains: Vec<String>,
    deny_domains: Vec<String>,
    restrict_css: Vec<String>,
    restrict_xpath: Vec<String>,
    tags: Vec<String>,
    attrs: Vec<String>,
    canonicalize: bool,
    strip: bool,
    keep_fragment: bool,
    deny_extensions: HashSet<String>,
    process: Option<ProcessFn>,
}

impl Default for LinkExtractor {
    fn default() -> Self {
        Self::new(LinkExtractorConfig::upstream_defaults())
            .expect("default LinkExtractor has no patterns to compile")
    }
}

impl LinkExtractor {
    pub fn new(config: LinkExtractorConfig) -> Result<Self, SpiderFetchError> {
        let compile = |patterns: &[String], reason: &'static str| {
            let mut compiled = Vec::with_capacity(patterns.len());
            for pattern in patterns {
                let regex = regex::RegexBuilder::new(pattern)
                    .size_limit(1 << 20)
                    .build()
                    .map_err(|_| SpiderFetchError::InvalidRequest(reason))?;
                compiled.push(regex);
            }
            Ok(compiled)
        };
        let allow = compile(&config.allow, "invalid LinkExtractor allow regex")?;
        let deny = compile(&config.deny, "invalid LinkExtractor deny regex")?;
        let allow_domains = lowercase_domains(&config.allow_domains);
        let deny_domains = lowercase_domains(&config.deny_domains);
        let deny_extensions = match config.deny_extensions {
            Some(extensions) => extension_set(&extensions),
            None => default_extension_set(),
        };
        Ok(Self {
            allow,
            deny,
            allow_domains,
            deny_domains,
            restrict_css: config.restrict_css,
            restrict_xpath: config.restrict_xpath,
            tags: config.tags,
            attrs: config.attrs,
            canonicalize: config.canonicalize,
            strip: config.strip,
            keep_fragment: config.keep_fragment,
            deny_extensions,
            process: None,
        })
    }

    /// Upstream `process`: rewrite or drop each extracted URL before filtering.
    pub fn with_process(mut self, process: ProcessFn) -> Self {
        self.process = Some(process);
        self
    }

    /// Return absolute, filtered, deduped URLs from `base_url` plus `html`.
    pub fn extract(&self, base_url: &str, html: &str) -> Result<Vec<String>, SpiderFetchError> {
        self.extract_limited(base_url, html, usize::MAX, |_| true)
    }

    /// Like [`Self::extract`], but stops once `limit` eligible new URLs have
    /// been collected. Only URLs passing `eligible` count towards the limit, so
    /// a page that starts with external or already-visited links cannot starve
    /// the frontier budget.
    pub fn extract_limited<F>(
        &self,
        base_url: &str,
        html: &str,
        limit: usize,
        eligible: F,
    ) -> Result<Vec<String>, SpiderFetchError>
    where
        F: FnMut(&str) -> bool,
    {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let base = Url::parse(base_url)
            .map_err(|_| SpiderFetchError::InvalidRequest("invalid response URL"))?;
        let dom = parse_html(html, &Html5Options::default())
            .map_err(|_| SpiderFetchError::InvalidRequest("invalid HTML document"))?;
        self.extract_limited_from_dom(&base, &dom, limit, eligible)
    }

    /// Search scopes, as upstream `LinkExtractor.extract`: the whole document
    /// when unrestricted, otherwise the union of the XPath matches and the CSS
    /// matches. A restriction that matches nothing yields an empty scope list.
    fn scopes(&self, dom: &Dom) -> Result<Vec<NodeId>, SpiderFetchError> {
        if self.restrict_css.is_empty() && self.restrict_xpath.is_empty() {
            return Ok(vec![dom.root]);
        }
        let mut scopes = Vec::new();
        for expression in &self.restrict_xpath {
            let selected = match xpath(dom, dom.root, expression, &[]) {
                Ok(selected) => selected,
                Err(_) => {
                    let message = "invalid restrict_xpath expression";
                    return Err(SpiderFetchError::InvalidRequest(message));
                }
            };
            extend_scopes(&mut scopes, selected);
        }
        for expression in &self.restrict_css {
            let selected = match css(dom, dom.root, expression) {
                Ok(selected) => selected,
                Err(_) => {
                    let message = "invalid restrict_css selector";
                    return Err(SpiderFetchError::InvalidRequest(message));
                }
            };
            extend_scopes(&mut scopes, selected);
        }
        Ok(scopes)
    }

    /// URL-only filter, as upstream `LinkExtractor.matches`.
    pub fn matches(&self, url: &str) -> bool {
        let url = if self.canonicalize {
            match canonical_url(url, self.keep_fragment) {
                Some(url) => url,
                None => return false,
            }
        } else {
            url.to_owned()
        };
        self.passes(&url)
    }

    fn normalize(&self, base: &Url, value: &str) -> Option<String> {
        let raw = if self.strip {
            strip_html5_whitespace(value)
        } else {
            value
        };
        if raw.is_empty() {
            return None;
        }
        let joined = base.join(raw).ok()?.to_string();
        let joined = match &self.process {
            Some(process) => process(&joined)?,
            None => joined,
        };
        if joined.is_empty() {
            return None;
        }
        if self.canonicalize {
            canonical_url(&joined, self.keep_fragment)
        } else {
            Some(joined)
        }
    }

    fn passes(&self, url: &str) -> bool {
        let Ok(parsed) = Url::parse(url) else {
            return false;
        };
        if !VALID_SCHEMES.contains(&parsed.scheme()) {
            return false;
        }
        let extensions = url_extensions(url);
        if !self.deny_extensions.is_empty()
            && extensions
                .iter()
                .any(|ext| self.deny_extensions.contains(ext))
        {
            return false;
        }
        if !self.allow.is_empty() && !self.allow.iter().any(|rule| rule.is_match(url)) {
            return false;
        }
        if self.deny.iter().any(|rule| rule.is_match(url)) {
            return false;
        }
        if self.allow_domains.is_empty() && self.deny_domains.is_empty() {
            return true;
        }
        let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
        if !self.allow_domains.is_empty()
            && !self
                .allow_domains
                .iter()
                .any(|domain| host_matches(&host, domain))
        {
            return false;
        }
        !self
            .deny_domains
            .iter()
            .any(|domain| host_matches(&host, domain))
    }

    /// Extract links directly from an already-parsed DOM without reparsing HTML
    /// or allocating an intermediate `descendants_or_self` Vec.
    pub(crate) fn extract_limited_from_dom<F>(
        &self,
        base: &Url,
        dom: &Dom,
        limit: usize,
        mut eligible: F,
    ) -> Result<Vec<String>, SpiderFetchError>
    where
        F: FnMut(&str) -> bool,
    {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let scopes = self.scopes(dom)?;
        let mut seen = HashSet::new();
        let mut links = Vec::new();
        for scope in scopes {
            let flow = walk_dom_links(dom, scope, &mut |node| {
                let node_ref = dom.node(node);
                if !node_ref.is_element() || !self.tags.iter().any(|tag| tag == &node_ref.tag) {
                    return std::ops::ControlFlow::Continue(());
                }
                for attr in &self.attrs {
                    let Some(value) = dom.attr(node, attr) else {
                        continue;
                    };
                    let Some(url) = self.normalize(base, value) else {
                        continue;
                    };
                    if !self.passes(&url) || !eligible(&url) {
                        continue;
                    }
                    if seen.insert(url.clone()) {
                        links.push(url);
                        if links.len() == limit {
                            return std::ops::ControlFlow::Break(());
                        }
                    }
                }
                std::ops::ControlFlow::Continue(())
            });
            if flow.is_break() {
                break;
            }
        }
        Ok(links)
    }
}

fn walk_dom_links(
    dom: &Dom,
    id: NodeId,
    visit: &mut impl FnMut(NodeId) -> std::ops::ControlFlow<()>,
) -> std::ops::ControlFlow<()> {
    visit(id)?;
    for &child in dom.children(id) {
        let node = dom.node(child);
        if node.is_element() || node.kind == rustscrapling_dom::NodeKind::Document {
            walk_dom_links(dom, child, visit)?;
        }
    }
    std::ops::ControlFlow::Continue(())
}
