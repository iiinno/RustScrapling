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
use std::borrow::Cow;
use std::collections::HashSet;
use std::hash::{BuildHasherDefault, Hasher};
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

/// Fast identity hasher for pre-hashed 128-bit keys.
#[derive(Default)]
struct PairU64Hasher(u64);

impl Hasher for PairU64Hasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        if bytes.len() >= 8 {
            self.0 = u64::from_ne_bytes(bytes[..8].try_into().unwrap());
        } else {
            let mut acc = 0u64;
            for &b in bytes {
                acc = (acc << 8) | u64::from(b);
            }
            self.0 = acc;
        }
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 ^= i;
    }
}

/// Fast 128-bit non-cryptographic URL deduplication fingerprint (two independent
/// 64-bit mixers + length), avoiding both `String` clones and cryptographic hash
/// overhead during single-page link extraction.
#[inline]
fn url_dedup_key(url: &str) -> (u64, u64) {
    let bytes = url.as_bytes();
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325 ^ (bytes.len() as u64);
    let mut h2: u64 = 0x9e37_79b9_7f4a_7c15 ^ ((bytes.len() as u64).rotate_left(32));
    let (chunks, remainder) = bytes.as_chunks::<8>();
    for chunk in chunks {
        let word = u64::from_le_bytes(*chunk);
        h1 = (h1 ^ word).wrapping_mul(0x0000_0100_0000_01b3);
        h2 = (h2.rotate_left(13) ^ word).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    for &b in remainder {
        h1 = (h1 ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        h2 = (h2.rotate_left(7) ^ u64::from(b)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    h1 ^= h1 >> 33;
    h1 = h1.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h1 ^= h1 >> 33;
    h2 ^= h2 >> 30;
    h2 = h2.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h2 ^= h2 >> 27;
    (h1, h2)
}

/// HTML5 whitespace, as removed by `w3lib.html.strip_html5_whitespace`.
#[inline]
fn strip_html5_whitespace(value: &str) -> &str {
    value.trim_matches(|c| matches!(c, ' ' | '\t' | '\n' | '\u{0c}' | '\r'))
}

/// Returns `true` when `raw` starts with an explicit URI scheme (RFC 3986
/// `ALPHA *( ALPHA / DIGIT / "+" / "-" / "." ) ":"`) that is NOT one of
/// `VALID_SCHEMES` (`http`, `https`, `file`). This fast-paths `javascript:`,
/// `mailto:`, `data:`, `tel:`, `about:`, `blob:`, etc. before `Url::join`.
#[inline]
fn has_disallowed_scheme(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    let mut i = 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b':' {
            let scheme = &raw[..i];
            return !(scheme.eq_ignore_ascii_case("http")
                || scheme.eq_ignore_ascii_case("https")
                || scheme.eq_ignore_ascii_case("file"));
        }
        if !(b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')) {
            return false;
        }
        i += 1;
    }
    false
}

/// Returns `true` if every byte in a query key or value is unescaped by
/// `url::form_urlencoded::Serializer` (and needs no percent-decoding).
#[inline]
fn is_form_urlencoded_safe(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'*' | b'-' | b'.' | b'_' | b'+'))
}

/// Returns `true` if `query` is already in exact sorted `form_urlencoded`
/// canonical form so `canonicalize_url_in_place` can skip re-serializing it.
#[inline]
fn is_already_canonical_query(query: &str) -> bool {
    if query.is_empty() {
        return false;
    }
    let mut prev: Option<(&str, &str)> = None;
    for part in query.split('&') {
        let Some((key, value)) = part.split_once('=') else {
            return false;
        };
        if value.contains('=') || !is_form_urlencoded_safe(key) || !is_form_urlencoded_safe(value) {
            return false;
        }
        if let Some(prev_pair) = prev {
            if (key, value) < prev_pair {
                return false;
            }
        }
        prev = Some((key, value));
    }
    true
}

/// Fast-path check for whether `raw` is already an exact canonical HTTP(S) URL,
/// allowing `canonical_url_cow` to avoid `Url::parse` and allocation entirely.
pub(crate) fn is_already_canonical_http_url(raw: &str, keep_fragment: bool) -> bool {
    let rest = if let Some(r) = raw.strip_prefix("https://") {
        r
    } else if let Some(r) = raw.strip_prefix("http://") {
        r
    } else {
        return false;
    };
    let bytes = rest.as_bytes();
    let Some(slash_pos) = bytes.iter().position(|&b| b == b'/') else {
        return false;
    };
    if slash_pos == 0 {
        return false;
    }
    let host = &bytes[..slash_pos];
    if host[0] == b'.'
        || host[0] == b'-'
        || host[slash_pos - 1] == b'.'
        || host[slash_pos - 1] == b'-'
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

    let after_host = &rest[slash_pos..];
    let (before_frag, frag) = match after_host.split_once('#') {
        Some((before, f)) => {
            if !keep_fragment {
                return false;
            }
            (before, Some(f))
        }
        None => (after_host, None),
    };
    if let Some(f) = frag {
        if !f
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'))
        {
            return false;
        }
    }
    let (path, query) = match before_frag.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (before_frag, None),
    };
    let path_bytes = path.as_bytes();
    for (i, &b) in path_bytes.iter().enumerate() {
        if !(b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'~' | b'.')) {
            return false;
        }
        if b == b'.' && i > 0 && path_bytes[i - 1] == b'/' {
            return false;
        }
    }
    if let Some(q) = query {
        if !is_already_canonical_query(q) {
            return false;
        }
    }
    true
}

#[inline]
fn canonicalize_url_in_place(url: &mut Url, keep_fragment: bool) {
    if !keep_fragment {
        url.set_fragment(None);
    }
    if let Some(query) = url.query() {
        if query.is_empty() {
            url.set_query(None);
        } else if !is_already_canonical_query(query) {
            let mut pairs: Vec<(String, String)> = url
                .query_pairs()
                .map(|(key, value)| (key.into_owned(), value.into_owned()))
                .collect();
            pairs.sort();
            let mut serializer =
                url::form_urlencoded::Serializer::new(String::with_capacity(query.len()));
            for (key, value) in &pairs {
                serializer.append_pair(key, value);
            }
            let normalized = serializer.finish();
            url.set_query((!normalized.is_empty()).then_some(normalized.as_str()));
        }
    }
}

/// Zero-allocation canonicalization fast path for internal callers such as
/// request fingerprinting.
pub(crate) fn canonical_url_cow<'a>(raw: &'a str, keep_fragment: bool) -> Option<Cow<'a, str>> {
    if is_already_canonical_http_url(raw, keep_fragment) {
        return Some(Cow::Borrowed(raw));
    }
    let mut url = Url::parse(raw).ok()?;
    canonicalize_url_in_place(&mut url, keep_fragment);
    Some(Cow::Owned(String::from(url)))
}

/// Canonicalization used by upstream `Scheduler` fingerprints and by
/// `LinkExtractor`. Sorts query parameters, drops an empty query and keeps the
/// fragment only when asked to, so `"/x"` and `"/x?"` collapse.
pub fn canonical_url(raw: &str, keep_fragment: bool) -> Option<String> {
    if is_already_canonical_http_url(raw, keep_fragment) {
        return Some(raw.to_owned());
    }
    let mut url = Url::parse(raw).ok()?;
    canonicalize_url_in_place(&mut url, keep_fragment);
    Some(String::from(url))
}

/// Check whether any dotted suffix of the last path segment is in `deny_extensions`,
/// matching upstream `_url_extensions("dataset.tar.gz") == ("tar.gz", "gz")` with
/// zero heap allocation for lowercase paths.
#[inline]
fn path_has_denied_extension(path: &str, deny_extensions: &HashSet<String>) -> bool {
    let last = path.rsplit('/').next().unwrap_or_default();
    if !last.contains('.') {
        return false;
    }
    if !last.bytes().any(|b| b.is_ascii_uppercase()) {
        for (i, b) in last.bytes().enumerate() {
            if b == b'.' {
                let ext = &last[i + 1..];
                if !ext.is_empty() && !ext.starts_with('.') && deny_extensions.contains(ext) {
                    return true;
                }
            }
        }
        return false;
    }
    let lower = last.to_ascii_lowercase();
    for (i, b) in lower.bytes().enumerate() {
        if b == b'.' {
            let ext = &lower[i + 1..];
            if !ext.is_empty() && !ext.starts_with('.') && deny_extensions.contains(ext) {
                return true;
            }
        }
    }
    false
}

#[inline]
fn host_matches(host: &str, domain: &str) -> bool {
    host == domain
        || (host.len() > domain.len()
            && host.as_bytes()[host.len() - domain.len() - 1] == b'.'
            && host.ends_with(domain))
}

fn lowercase_domains(domains: &[String]) -> Vec<String> {
    let mut lowered = Vec::with_capacity(domains.len());
    for domain in domains {
        lowered.push(domain.to_ascii_lowercase());
    }
    lowered
}

fn extension_set(extensions: &[String]) -> HashSet<String> {
    let mut set = HashSet::with_capacity(extensions.len());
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

/// Decode common HTML attribute character references (`&amp;`, `&lt;`, `&gt;`,
/// `&quot;`, `&apos;`, `&#DEC;`, `&#xHEX;`). Returns `Cow::Borrowed` when no
/// `&` is present.
fn decode_html_attr_entities(raw: &str) -> Cow<'_, str> {
    if !raw.contains('&') {
        return Cow::Borrowed(raw);
    }
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(rel_semi) = bytes[i + 1..].iter().take(12).position(|&b| b == b';') {
                let entity = &raw[i + 1..i + 1 + rel_semi];
                let decoded = match entity {
                    "amp" | "AMP" => Some('&'),
                    "lt" | "LT" => Some('<'),
                    "gt" | "GT" => Some('>'),
                    "quot" | "QUOT" => Some('"'),
                    "apos" => Some('\''),
                    "nbsp" => Some('\u{00a0}'),
                    _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                        u32::from_str_radix(&entity[2..], 16)
                            .ok()
                            .and_then(char::from_u32)
                    }
                    _ if entity.starts_with('#') => {
                        entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                    }
                    _ => None,
                };
                if let Some(ch) = decoded {
                    out.push(ch);
                    i += rel_semi + 2;
                    continue;
                }
            }
        }
        let ch = raw[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    Cow::Owned(out)
}

#[inline]
fn is_raw_text_tag(tag: &str) -> bool {
    tag.eq_ignore_ascii_case("script")
        || tag.eq_ignore_ascii_case("style")
        || tag.eq_ignore_ascii_case("textarea")
        || tag.eq_ignore_ascii_case("title")
        || tag.eq_ignore_ascii_case("xmp")
        || tag.eq_ignore_ascii_case("iframe")
        || tag.eq_ignore_ascii_case("noembed")
        || tag.eq_ignore_ascii_case("noframes")
}

#[inline]
fn find_subslice_ascii_icase(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    let first_lo = needle[0].to_ascii_lowercase();
    let first_hi = needle[0].to_ascii_uppercase();
    let limit = haystack.len() - needle.len();
    for i in 0..=limit {
        let b = haystack[i];
        if (b == first_lo || b == first_hi)
            && haystack[i + 1..i + needle.len()].eq_ignore_ascii_case(&needle[1..])
        {
            return Some(i);
        }
    }
    None
}

/// Fast zero-DOM streaming HTML tag/attribute scanner for unrestricted
/// `LinkExtractor::extract_limited`. Skips comments, declarations, and raw-text
/// elements (`<script>`, `<style>`, `<textarea>`, `<title>`, etc.) while
/// yielding attribute values in exact document order.
fn scan_html_tag_attrs(
    html: &str,
    tags: &[String],
    attrs: &[String],
    mut visit: impl FnMut(&str) -> std::ops::ControlFlow<()>,
) {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        // Jump straight to next '<'
        let Some(rel_lt) = bytes[i..].iter().position(|&b| b == b'<') else {
            break;
        };
        i += rel_lt + 1;
        if i >= len {
            break;
        }
        let b = bytes[i];
        if b == b'!' {
            // Comment <!-- ... --> or DOCTYPE / CDATA <!...>
            if bytes[i..].starts_with(b"!--") {
                i += 3;
                if let Some(end) = bytes[i..].windows(3).position(|w| w == b"-->") {
                    i += end + 3;
                } else {
                    break;
                }
            } else if let Some(gt) = bytes[i..].iter().position(|&c| c == b'>') {
                i += gt + 1;
            } else {
                break;
            }
            continue;
        }
        if b == b'/' || b == b'?' {
            // Closing tag or processing instruction
            if let Some(gt) = bytes[i..].iter().position(|&c| c == b'>') {
                i += gt + 1;
            } else {
                break;
            }
            continue;
        }
        if !b.is_ascii_alphabetic() {
            continue;
        }

        let tag_start = i;
        while i < len
            && !matches!(
                bytes[i],
                b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b'/' | b'>'
            )
        {
            i += 1;
        }
        let tag = &html[tag_start..i];
        let want_tag = tags.iter().any(|t| t.eq_ignore_ascii_case(tag));
        let raw_text = !want_tag && is_raw_text_tag(tag);

        if !want_tag {
            // Advance to end of start tag, respecting quotes inside attributes.
            while i < len {
                match bytes[i] {
                    b'>' => {
                        i += 1;
                        break;
                    }
                    b'"' | b'\'' => {
                        let q = bytes[i];
                        i += 1;
                        if let Some(end) = bytes[i..].iter().position(|&c| c == q) {
                            i += end + 1;
                        } else {
                            i = len;
                            break;
                        }
                    }
                    _ => i += 1,
                }
            }
            if raw_text && i < len {
                // Skip raw text until matching `</tag`
                let mut close_pat = [0u8; 16];
                close_pat[0] = b'<';
                close_pat[1] = b'/';
                let tbytes = tag.as_bytes();
                let plen = 2 + tbytes.len().min(14);
                close_pat[2..plen].copy_from_slice(&tbytes[..plen - 2]);
                if let Some(pos) = find_subslice_ascii_icase(&bytes[i..], &close_pat[..plen]) {
                    i += pos + plen;
                    if let Some(gt) = bytes[i..].iter().position(|&c| c == b'>') {
                        i += gt + 1;
                    }
                } else {
                    break;
                }
            }
            continue;
        }

        // Parse attributes of a matching start tag.
        while i < len {
            while i < len && matches!(bytes[i], b' ' | b'\t' | b'\n' | b'\r' | b'\x0c') {
                i += 1;
            }
            if i >= len {
                break;
            }
            if bytes[i] == b'>' {
                i += 1;
                break;
            }
            if bytes[i] == b'/' {
                i += 1;
                if i < len && bytes[i] == b'>' {
                    i += 1;
                    break;
                }
                continue;
            }
            let attr_start = i;
            while i < len
                && !matches!(
                    bytes[i],
                    b'=' | b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b'/' | b'>'
                )
            {
                i += 1;
            }
            let attr_name = &html[attr_start..i];
            while i < len && matches!(bytes[i], b' ' | b'\t' | b'\n' | b'\r' | b'\x0c') {
                i += 1;
            }
            let mut attr_val: Option<&str> = None;
            if i < len && bytes[i] == b'=' {
                i += 1;
                while i < len && matches!(bytes[i], b' ' | b'\t' | b'\n' | b'\r' | b'\x0c') {
                    i += 1;
                }
                if i < len {
                    match bytes[i] {
                        b'"' | b'\'' => {
                            let q = bytes[i];
                            i += 1;
                            let vstart = i;
                            if let Some(end) = bytes[i..].iter().position(|&c| c == q) {
                                attr_val = Some(&html[vstart..vstart + end]);
                                i = vstart + end + 1;
                            } else {
                                attr_val = Some(&html[vstart..]);
                                i = len;
                            }
                        }
                        b'>' => {
                            attr_val = Some("");
                        }
                        _ => {
                            let vstart = i;
                            while i < len
                                && !matches!(
                                    bytes[i],
                                    b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b'>'
                                )
                            {
                                i += 1;
                            }
                            attr_val = Some(&html[vstart..i]);
                        }
                    }
                }
            }
            if let Some(raw_val) = attr_val {
                if attrs.iter().any(|a| a.eq_ignore_ascii_case(attr_name)) {
                    let decoded = decode_html_attr_entities(raw_val);
                    if visit(&decoded).is_break() {
                        return;
                    }
                }
            }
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
        mut eligible: F,
    ) -> Result<Vec<String>, SpiderFetchError>
    where
        F: FnMut(&str) -> bool,
    {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let base = Url::parse(base_url)
            .map_err(|_| SpiderFetchError::InvalidRequest("invalid response URL"))?;
        // Fast path: when no CSS/XPath scope restriction is configured and the
        // document contains no `<template` elements, scan tags/attributes in a
        // single streaming pass without constructing an html5ever DOM tree.
        if self.restrict_css.is_empty()
            && self.restrict_xpath.is_empty()
            && find_subslice_ascii_icase(html.as_bytes(), b"<template").is_none()
        {
            let initial_cap = limit.min(256);
            let mut seen: HashSet<(u64, u64), BuildHasherDefault<PairU64Hasher>> =
                HashSet::with_capacity_and_hasher(initial_cap, BuildHasherDefault::default());
            let mut links = Vec::with_capacity(initial_cap);
            let fast_fragment_drop =
                !self.keep_fragment && self.canonicalize && self.process.is_none();
            let mut fragment_base_handled = false;

            scan_html_tag_attrs(html, &self.tags, &self.attrs, |value| {
                if fast_fragment_drop {
                    let trimmed = if self.strip {
                        strip_html5_whitespace(value)
                    } else {
                        value
                    };
                    if trimmed.starts_with('#') {
                        if fragment_base_handled {
                            return std::ops::ControlFlow::Continue(());
                        }
                        fragment_base_handled = true;
                    }
                }
                let Some(url) = self.normalize_and_filter(&base, value) else {
                    return std::ops::ControlFlow::Continue(());
                };
                let key = url_dedup_key(&url);
                if seen.contains(&key) {
                    return std::ops::ControlFlow::Continue(());
                }
                if !eligible(&url) {
                    return std::ops::ControlFlow::Continue(());
                }
                seen.insert(key);
                links.push(url);
                if links.len() == limit {
                    return std::ops::ControlFlow::Break(());
                }
                std::ops::ControlFlow::Continue(())
            });
            return Ok(links);
        }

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
        let Ok(mut parsed) = Url::parse(url) else {
            return false;
        };
        if self.canonicalize {
            canonicalize_url_in_place(&mut parsed, self.keep_fragment);
        }
        self.passes_parsed(&parsed)
    }

    /// Resolve, process, canonicalize, and validate a single attribute value in
    /// one `Url` parse (zero redundant `Url::parse` calls).
    #[inline]
    fn normalize_and_filter(&self, base: &Url, value: &str) -> Option<String> {
        let raw = if self.strip {
            strip_html5_whitespace(value)
        } else {
            value
        };
        if raw.is_empty() {
            return None;
        }
        if let Some(process) = &self.process {
            let joined = base.join(raw).ok()?;
            let processed = process(joined.as_str())?;
            if processed.is_empty() {
                return None;
            }
            let mut parsed = Url::parse(&processed).ok()?;
            if self.canonicalize {
                canonicalize_url_in_place(&mut parsed, self.keep_fragment);
            }
            return self.passes_parsed(&parsed).then(|| String::from(parsed));
        }

        // Fast-path reject disallowed schemes (javascript:, mailto:, data:, tel:, etc.)
        // before invoking `Url::join`.
        if has_disallowed_scheme(raw) {
            return None;
        }

        let mut parsed = base.join(raw).ok()?;
        if !VALID_SCHEMES.contains(&parsed.scheme()) {
            return None;
        }
        if self.canonicalize {
            canonicalize_url_in_place(&mut parsed, self.keep_fragment);
        }
        self.passes_parsed(&parsed).then(|| String::from(parsed))
    }

    #[inline]
    fn passes_parsed(&self, parsed: &Url) -> bool {
        if !VALID_SCHEMES.contains(&parsed.scheme()) {
            return false;
        }
        if !self.deny_extensions.is_empty()
            && path_has_denied_extension(parsed.path(), &self.deny_extensions)
        {
            return false;
        }
        if !self.allow_domains.is_empty() || !self.deny_domains.is_empty() {
            let raw_host = parsed.host_str().unwrap_or_default();
            let host: Cow<'_, str> = if raw_host.bytes().any(|b| b.is_ascii_uppercase()) {
                Cow::Owned(raw_host.to_ascii_lowercase())
            } else {
                Cow::Borrowed(raw_host)
            };
            if !self.allow_domains.is_empty()
                && !self
                    .allow_domains
                    .iter()
                    .any(|domain| host_matches(&host, domain))
            {
                return false;
            }
            if self
                .deny_domains
                .iter()
                .any(|domain| host_matches(&host, domain))
            {
                return false;
            }
        }
        if !self.allow.is_empty() || !self.deny.is_empty() {
            let url_str = parsed.as_str();
            if !self.allow.is_empty() && !self.allow.iter().any(|rule| rule.is_match(url_str)) {
                return false;
            }
            if self.deny.iter().any(|rule| rule.is_match(url_str)) {
                return false;
            }
        }
        true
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
        let initial_cap = limit.min(256);
        let mut seen: HashSet<(u64, u64), BuildHasherDefault<PairU64Hasher>> =
            HashSet::with_capacity_and_hasher(initial_cap, BuildHasherDefault::default());
        let mut links = Vec::with_capacity(initial_cap);
        let mut stack: Vec<NodeId> = Vec::with_capacity(64);
        let fast_fragment_drop = !self.keep_fragment && self.canonicalize && self.process.is_none();
        let mut fragment_base_handled = false;

        for scope in scopes {
            stack.clear();
            stack.push(scope);
            while let Some(node) = stack.pop() {
                let node_ref = dom.node(node);
                if node_ref.is_element() && self.tags.iter().any(|tag| tag == &node_ref.tag) {
                    for attr in &self.attrs {
                        let Some(value) = dom.attr(node, attr) else {
                            continue;
                        };
                        if fast_fragment_drop {
                            let trimmed = if self.strip {
                                strip_html5_whitespace(value)
                            } else {
                                value
                            };
                            if trimmed.starts_with('#') {
                                if fragment_base_handled {
                                    continue;
                                }
                                fragment_base_handled = true;
                            }
                        }
                        let Some(url) = self.normalize_and_filter(base, value) else {
                            continue;
                        };
                        let key = url_dedup_key(&url);
                        if seen.contains(&key) {
                            continue;
                        }
                        if !eligible(&url) {
                            continue;
                        }
                        seen.insert(key);
                        links.push(url);
                        if links.len() == limit {
                            return Ok(links);
                        }
                    }
                }
                let children = dom.children(node);
                for &child in children.iter().rev() {
                    let child_node = dom.node(child);
                    if child_node.is_element()
                        || child_node.kind == rustscrapling_dom::NodeKind::Document
                    {
                        stack.push(child);
                    }
                }
            }
        }
        Ok(links)
    }
}
