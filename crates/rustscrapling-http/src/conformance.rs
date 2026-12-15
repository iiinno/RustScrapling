//! Strict HTTP/2 header conformance (RFC 9113 §8.2), `Accept-Encoding`
//! negotiation (RFC 9110 §12.5.3), zero-allocation `Cache-Control` parsing
//! (RFC 9111 §5.2), and conditional request (`If-None-Match` /
//! `If-Modified-Since`, RFC 9110 §13.1) helpers.
//!
//! Pure HTTP protocol conformance to reduce redundant bandwidth and avoid
//! malformed-header rejections on strict HTTP/2 upstreams.

use crate::HttpRequest;
use std::collections::{BTreeMap, HashMap};
use std::sync::RwLock;
use std::time::Duration;
use wreq::header::{HeaderMap, HeaderName};

/// Canonical `Accept-Encoding` value advertising every content coding decoded
/// natively by `rustscrapling-http` (`wreq` gzip, deflate, brotli, zstd).
pub const CONFORMANT_ACCEPT_ENCODING: &str = "gzip, deflate, br, zstd";

/// HTTP/2 header conformance violation per RFC 9113 §8.2.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum H2HeaderViolation {
    /// HTTP/1.1 connection-specific header (`Connection`, `Keep-Alive`,
    /// `Proxy-Connection`, `Transfer-Encoding`, `Upgrade`) forbidden in HTTP/2.
    ConnectionSpecificHeader,
    /// `TE` header in HTTP/2 with any value other than `"trailers"`.
    InvalidTeHeader,
    /// Pseudo-header (`:...`) supplied inside regular request headers.
    PseudoHeaderInRequest,
    /// Control character (`\r`, `\n`, `\0`) in header name or value.
    InvalidHeaderCharacters,
}

/// Returns `true` if `name` is an HTTP/1.1 connection-specific header
/// prohibited in HTTP/2 (RFC 9113 §8.2.2) or a pseudo-header.
#[inline]
pub fn is_h2_forbidden_header_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.first() == Some(&b':') {
        return true;
    }
    match bytes.len() {
        7 => bytes.eq_ignore_ascii_case(b"upgrade"),
        10 => {
            bytes.eq_ignore_ascii_case(b"connection") || bytes.eq_ignore_ascii_case(b"keep-alive")
        }
        16 => bytes.eq_ignore_ascii_case(b"proxy-connection"),
        17 => bytes.eq_ignore_ascii_case(b"transfer-encoding"),
        _ => false,
    }
}

/// Returns `true` if `value` is a valid HTTP/2 `TE` header value
/// (`"trailers"`, case-insensitive, RFC 9113 §8.2.2).
#[inline]
pub fn is_valid_h2_te_value(value: &str) -> bool {
    value.trim().eq_ignore_ascii_case("trailers")
}

#[inline]
fn has_ctl_injection(s: &str) -> bool {
    s.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
}

/// Zero-allocation validation of request headers against RFC 9113 §8.2 HTTP/2
/// rules.
pub fn validate_h2_headers_zero_alloc<'a, I>(headers: I) -> Result<(), H2HeaderViolation>
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    for (name, value) in headers {
        if has_ctl_injection(name) || has_ctl_injection(value) {
            return Err(H2HeaderViolation::InvalidHeaderCharacters);
        }
        if name.starts_with(':') {
            return Err(H2HeaderViolation::PseudoHeaderInRequest);
        }
        if is_h2_forbidden_header_name(name) {
            return Err(H2HeaderViolation::ConnectionSpecificHeader);
        }
        if name.eq_ignore_ascii_case("te") && !is_valid_h2_te_value(value) {
            return Err(H2HeaderViolation::InvalidTeHeader);
        }
    }
    Ok(())
}

/// Strip HTTP/1.1 connection-specific headers and non-`"trailers"` `TE`
/// headers from a `BTreeMap` in place for strict HTTP/2 conformance.
/// Returns the number of removed headers.
pub fn sanitize_headers_for_http2(headers: &mut BTreeMap<String, String>) -> usize {
    let before = headers.len();
    headers.retain(|name, value| {
        if is_h2_forbidden_header_name(name) {
            return false;
        }
        if name.eq_ignore_ascii_case("te") && !is_valid_h2_te_value(value) {
            return false;
        }
        true
    });
    before - headers.len()
}

/// Strip HTTP/1.1 connection-specific headers and non-`"trailers"` `TE`
/// headers from a `wreq::header::HeaderMap` in place.
/// Returns the number of removed entries.
pub fn sanitize_header_map_for_http2(headers: &mut HeaderMap) -> usize {
    const FORBIDDEN: &[&str] = &[
        "connection",
        "keep-alive",
        "proxy-connection",
        "transfer-encoding",
        "upgrade",
    ];
    let mut removed = 0usize;
    for &name in FORBIDDEN {
        let header_name = HeaderName::from_static(name);
        while headers.remove(&header_name).is_some() {
            removed += 1;
        }
    }
    let te_name = HeaderName::from_static("te");
    if let Some(te_val) = headers.get(&te_name) {
        let valid = te_val.to_str().is_ok_and(is_valid_h2_te_value);
        if !valid {
            while headers.remove(&te_name).is_some() {
                removed += 1;
            }
        }
    }
    removed
}

/// Zero-allocation check that an `Accept-Encoding` header value contains only
/// syntactically valid encodings supported by `rustscrapling-http`.
pub fn is_supported_accept_encoding(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return false;
    }
    let mut count = 0usize;
    for part in trimmed.split(',') {
        let item = part.trim();
        if item.is_empty() {
            return false;
        }
        let coding = item.split(';').next().map(str::trim).unwrap_or("");
        let supported = coding.eq_ignore_ascii_case("gzip")
            || coding.eq_ignore_ascii_case("x-gzip")
            || coding.eq_ignore_ascii_case("deflate")
            || coding.eq_ignore_ascii_case("br")
            || coding.eq_ignore_ascii_case("zstd")
            || coding.eq_ignore_ascii_case("identity")
            || coding == "*";
        if !supported {
            return false;
        }
        count += 1;
    }
    count > 0
}

/// Ensure `headers` carries a valid `Accept-Encoding` header advertising the
/// decoders supported by `rustscrapling-http`. Preserves any valid caller
/// value; inserts or replaces only when absent or unsupported.
pub fn ensure_accept_encoding(headers: &mut BTreeMap<String, String>) {
    if let Some((_, existing)) = headers
        .iter_mut()
        .find(|(k, _)| k.eq_ignore_ascii_case("accept-encoding"))
    {
        if !is_supported_accept_encoding(existing) {
            *existing = CONFORMANT_ACCEPT_ENCODING.to_owned();
        }
        return;
    }
    headers.insert(
        "Accept-Encoding".to_owned(),
        CONFORMANT_ACCEPT_ENCODING.to_owned(),
    );
}

/// Parsed RFC 9111 §5.2 `Cache-Control` directives (zero heap allocations).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CacheControlDirectives {
    pub max_age: Option<u64>,
    pub s_maxage: Option<u64>,
    pub stale_while_revalidate: Option<u64>,
    pub no_cache: bool,
    pub no_store: bool,
    pub must_revalidate: bool,
    pub private: bool,
    pub public: bool,
    pub immutable: bool,
}

impl CacheControlDirectives {
    /// Merge another parsed `Cache-Control` header into `self` (RFC 9111
    /// permits multiple `Cache-Control` header lines).
    #[inline]
    pub fn merge(&mut self, other: Self) {
        if other.max_age.is_some() {
            self.max_age = other.max_age;
        }
        if other.s_maxage.is_some() {
            self.s_maxage = other.s_maxage;
        }
        if other.stale_while_revalidate.is_some() {
            self.stale_while_revalidate = other.stale_while_revalidate;
        }
        self.no_cache |= other.no_cache;
        self.no_store |= other.no_store;
        self.must_revalidate |= other.must_revalidate;
        self.private |= other.private;
        self.public |= other.public;
        self.immutable |= other.immutable;
    }

    /// Whether storing validators (`ETag` / `Last-Modified`) for future
    /// conditional revalidation is permitted by RFC 9111.
    #[inline]
    pub fn allows_conditional_storage(&self) -> bool {
        !self.no_store
    }

    /// Effective freshness lifetime (`s-maxage` takes precedence over `max-age`
    /// for shared caches; returns `None` when neither is present or when
    /// `no-store` / `no-cache` is set).
    #[inline]
    pub fn freshness_lifetime(&self) -> Option<Duration> {
        if self.no_store || self.no_cache {
            return None;
        }
        self.s_maxage.or(self.max_age).map(Duration::from_secs)
    }
}

/// Zero-allocation parser for an HTTP `Cache-Control` header value.
pub fn parse_cache_control(raw: &str) -> CacheControlDirectives {
    let mut out = CacheControlDirectives::default();
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        // Skip commas and OWS.
        while i < bytes.len() && (bytes[i] == b',' || bytes[i] == b' ' || bytes[i] == b'\t') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && bytes[i] != b'='
            && bytes[i] != b','
            && bytes[i] != b' '
            && bytes[i] != b'\t'
        {
            i += 1;
        }
        let name = &raw[name_start..i];
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
            i += 1;
        }
        let mut value: Option<&str> = None;
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'"' {
                i += 1;
                let val_start = i;
                while i < bytes.len() && bytes[i] != b'"' {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                value = Some(&raw[val_start..i]);
                if i < bytes.len() && bytes[i] == b'"' {
                    i += 1;
                }
            } else {
                let val_start = i;
                while i < bytes.len() && bytes[i] != b',' && bytes[i] != b' ' && bytes[i] != b'\t' {
                    i += 1;
                }
                value = Some(&raw[val_start..i]);
            }
        }
        // Advance past any trailing characters before next comma.
        while i < bytes.len() && bytes[i] != b',' {
            i += 1;
        }

        match name.len() {
            6 if name.eq_ignore_ascii_case("public") => out.public = true,
            7 => {
                if name.eq_ignore_ascii_case("max-age") {
                    if let Some(v) = value.and_then(parse_delta_u64) {
                        out.max_age = Some(v);
                    }
                } else if name.eq_ignore_ascii_case("private") {
                    out.private = true;
                }
            }
            8 => {
                if name.eq_ignore_ascii_case("s-maxage") {
                    if let Some(v) = value.and_then(parse_delta_u64) {
                        out.s_maxage = Some(v);
                    }
                } else if name.eq_ignore_ascii_case("no-cache") {
                    out.no_cache = true;
                } else if name.eq_ignore_ascii_case("no-store") {
                    out.no_store = true;
                }
            }
            9 if name.eq_ignore_ascii_case("immutable") => out.immutable = true,
            15 if name.eq_ignore_ascii_case("must-revalidate") => out.must_revalidate = true,
            22 if name.eq_ignore_ascii_case("stale-while-revalidate") => {
                if let Some(v) = value.and_then(parse_delta_u64) {
                    out.stale_while_revalidate = Some(v);
                }
            }
            _ => {}
        }
    }
    out
}

/// Parse and merge all `Cache-Control` response headers from `(name, value)`
/// pairs with zero heap allocations.
pub fn parse_cache_control_from_pairs(headers: &[(String, String)]) -> CacheControlDirectives {
    let mut combined = CacheControlDirectives::default();
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("cache-control") {
            combined.merge(parse_cache_control(value));
        }
    }
    combined
}

#[inline]
fn parse_delta_u64(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.is_empty() {
        return None;
    }
    let mut acc = 0u64;
    for &c in b {
        if !c.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add(u64::from(c - b'0'))?;
    }
    Some(acc)
}

/// Validators extracted from an HTTP response for subsequent RFC 9110 §13.1
/// conditional requests (`If-None-Match` / `If-Modified-Since`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ConditionalValidators {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub cache_control: CacheControlDirectives,
}

impl ConditionalValidators {
    /// Returns `true` when at least one validator is present and `Cache-Control`
    /// does not forbid storage (`no-store`).
    #[inline]
    pub fn is_revalidatable(&self) -> bool {
        self.cache_control.allows_conditional_storage()
            && (self.etag.is_some() || self.last_modified.is_some())
    }
}

/// Extract `ETag`, `Last-Modified`, and `Cache-Control` from response headers.
pub fn extract_conditional_validators(headers: &[(String, String)]) -> ConditionalValidators {
    let mut validators = ConditionalValidators::default();
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("etag") {
            let trimmed = value.trim();
            if !trimmed.is_empty() && !has_ctl_injection(trimmed) {
                validators.etag = Some(trimmed.to_owned());
            }
        } else if name.eq_ignore_ascii_case("last-modified") {
            let trimmed = value.trim();
            if !trimmed.is_empty() && !has_ctl_injection(trimmed) {
                validators.last_modified = Some(trimmed.to_owned());
            }
        } else if name.eq_ignore_ascii_case("cache-control") {
            validators.cache_control.merge(parse_cache_control(value));
        }
    }
    validators
}

/// Attach `If-None-Match` and `If-Modified-Since` conditional headers onto
/// `request` when `request.method` is `GET` or `HEAD` and `validators` permits
/// revalidation. Never overwrites explicit caller-supplied conditional headers.
/// Returns `true` if at least one conditional header was added.
pub fn apply_conditional_headers(
    request: &mut HttpRequest,
    validators: &ConditionalValidators,
) -> bool {
    if !validators.is_revalidatable() {
        return false;
    }
    if !request.method.eq_ignore_ascii_case("GET") && !request.method.eq_ignore_ascii_case("HEAD") {
        return false;
    }
    let mut added = false;
    if let Some(ref etag) = validators.etag {
        if !request
            .headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("if-none-match"))
        {
            request
                .headers
                .insert("If-None-Match".to_owned(), etag.clone());
            added = true;
        }
    }
    if let Some(ref last_modified) = validators.last_modified {
        if !request
            .headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("if-modified-since"))
        {
            request
                .headers
                .insert("If-Modified-Since".to_owned(), last_modified.clone());
            added = true;
        }
    }
    added
}

/// Returns `true` for HTTP `304 Not Modified`.
#[inline]
pub fn is_not_modified(status: u16) -> bool {
    status == 304
}

/// Bounded in-memory validator store mapping URLs to their last observed
/// `ETag` / `Last-Modified` validators for polite conditional revalidation.
#[derive(Debug)]
pub struct ConditionalValidatorStore {
    max_entries: usize,
    entries: RwLock<HashMap<String, ConditionalValidators>>,
}

impl ConditionalValidatorStore {
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            entries: RwLock::new(HashMap::new()),
        }
    }

    /// Record validators from a response for `url` if storage is permitted.
    pub fn record(&self, url: &str, headers: &[(String, String)]) {
        let validators = extract_conditional_validators(headers);
        if !validators.is_revalidatable() {
            return;
        }
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= self.max_entries && !guard.contains_key(url) {
            if let Some(evict_key) = guard.keys().next().cloned() {
                guard.remove(&evict_key);
            }
        }
        guard.insert(url.to_owned(), validators);
    }

    /// Look up stored validators for `url`.
    pub fn get(&self, url: &str) -> Option<ConditionalValidators> {
        let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
        guard.get(url).cloned()
    }

    /// Apply stored validators (if any) to `request`.
    pub fn apply_to_request(&self, request: &mut HttpRequest) -> bool {
        let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
        if let Some(validators) = guard.get(&request.url) {
            apply_conditional_headers(request, validators)
        } else {
            false
        }
    }

    pub fn len(&self) -> usize {
        self.entries.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Binary opt-in / opt-out preference declared by Cloudflare `Content-Signal`
/// or IETF AIPREF `Content-Usage`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SignalPreference {
    Allow,
    Disallow,
}

impl SignalPreference {
    /// Combine two preferences conservatively: an explicit `Disallow` takes
    /// precedence over `Allow`.
    #[inline]
    fn merge_opt(dst: &mut Option<Self>, src: Option<Self>) {
        match (*dst, src) {
            (_, None) => {}
            (Some(Self::Disallow), _) | (_, Some(Self::Disallow)) => {
                *dst = Some(Self::Disallow);
            }
            (None, Some(Self::Allow)) | (Some(Self::Allow), Some(Self::Allow)) => {
                *dst = Some(Self::Allow);
            }
        }
    }
}

/// Structured, zero-allocation representation of Cloudflare `Content-Signal`
/// (`ai-train`, `search`, `ai-input`) and IETF AIPREF `Content-Usage`
/// (`train-ai`, `train-genai`, `search`, `bots`, `ai-input`/`infer`) directives.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ContentSignals {
    /// `Content-Signal: ai-train=yes|no` or `Content-Usage: train-ai=y|n`.
    pub ai_train: Option<SignalPreference>,
    /// `Content-Signal: search=yes|no` or `Content-Usage: search=y|n`.
    pub search: Option<SignalPreference>,
    /// `Content-Signal: ai-input=yes|no` or `Content-Usage: ai-input=y|n` / `infer=y|n`.
    pub ai_input: Option<SignalPreference>,
    /// IETF AIPREF `Content-Usage: train-genai=y|n`.
    pub train_genai: Option<SignalPreference>,
    /// IETF AIPREF `Content-Usage: bots=y|n`.
    pub bots: Option<SignalPreference>,
}

impl ContentSignals {
    /// Returns `true` when no directive was declared.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.ai_train.is_none()
            && self.search.is_none()
            && self.ai_input.is_none()
            && self.train_genai.is_none()
            && self.bots.is_none()
    }

    /// Merge `other` into `self` (explicit `Disallow` takes precedence).
    #[inline]
    pub fn merge(&mut self, other: Self) {
        SignalPreference::merge_opt(&mut self.ai_train, other.ai_train);
        SignalPreference::merge_opt(&mut self.search, other.search);
        SignalPreference::merge_opt(&mut self.ai_input, other.ai_input);
        SignalPreference::merge_opt(&mut self.train_genai, other.train_genai);
        SignalPreference::merge_opt(&mut self.bots, other.bots);
    }

    /// Whether grounding / RAG / inference input (`ai-input`) is permitted
    /// (defaults to `true` unless explicitly disallowed).
    #[inline]
    pub fn allows_ai_input(&self) -> bool {
        self.ai_input != Some(SignalPreference::Disallow)
    }

    /// Whether model training (`ai-train` / `train-ai` / `train-genai`) is
    /// permitted (defaults to `true` unless explicitly disallowed).
    #[inline]
    pub fn allows_ai_train(&self) -> bool {
        self.ai_train != Some(SignalPreference::Disallow)
            && self.train_genai != Some(SignalPreference::Disallow)
    }

    /// Whether search indexing (`search`) is permitted (defaults to `true`
    /// unless explicitly disallowed).
    #[inline]
    pub fn allows_search(&self) -> bool {
        self.search != Some(SignalPreference::Disallow)
    }
}

#[inline]
fn parse_signal_bool(raw: &str) -> Option<SignalPreference> {
    let token = raw
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .trim_matches('"');
    if token.eq_ignore_ascii_case("yes") || token.eq_ignore_ascii_case("y") {
        Some(SignalPreference::Allow)
    } else if token.eq_ignore_ascii_case("no") || token.eq_ignore_ascii_case("n") {
        Some(SignalPreference::Disallow)
    } else {
        None
    }
}

/// Zero-allocation parser for Cloudflare `Content-Signal` header / `robots.txt`
/// value (e.g. `"ai-train=no, search=yes, ai-input=yes"`).
pub fn parse_content_signal_value(raw: &str) -> ContentSignals {
    let mut out = ContentSignals::default();
    for entry in raw.split(',') {
        let trimmed = entry.trim();
        let Some((key_raw, val_raw)) = trimmed.split_once('=') else {
            continue;
        };
        let key = key_raw.trim();
        let Some(pref) = parse_signal_bool(val_raw) else {
            continue;
        };
        if key.eq_ignore_ascii_case("ai-train") {
            SignalPreference::merge_opt(&mut out.ai_train, Some(pref));
        } else if key.eq_ignore_ascii_case("search") {
            SignalPreference::merge_opt(&mut out.search, Some(pref));
        } else if key.eq_ignore_ascii_case("ai-input") {
            SignalPreference::merge_opt(&mut out.ai_input, Some(pref));
        }
    }
    out
}

/// Zero-allocation parser for IETF AIPREF `Content-Usage` header / `robots.txt`
/// value (e.g. `"bots=y, train-ai=n, train-genai=n, search=y"`).
pub fn parse_content_usage_value(raw: &str) -> ContentSignals {
    let mut out = ContentSignals::default();
    for entry in raw.split(',') {
        let trimmed = entry.trim();
        let Some((key_raw, val_raw)) = trimmed.split_once('=') else {
            continue;
        };
        let key = key_raw.trim();
        let Some(pref) = parse_signal_bool(val_raw) else {
            continue;
        };
        if key.eq_ignore_ascii_case("train-ai") || key.eq_ignore_ascii_case("ai-train") {
            SignalPreference::merge_opt(&mut out.ai_train, Some(pref));
        } else if key.eq_ignore_ascii_case("train-genai") {
            SignalPreference::merge_opt(&mut out.train_genai, Some(pref));
        } else if key.eq_ignore_ascii_case("search") {
            SignalPreference::merge_opt(&mut out.search, Some(pref));
        } else if key.eq_ignore_ascii_case("ai-input") || key.eq_ignore_ascii_case("infer") {
            SignalPreference::merge_opt(&mut out.ai_input, Some(pref));
        } else if key.eq_ignore_ascii_case("bots") {
            SignalPreference::merge_opt(&mut out.bots, Some(pref));
        }
    }
    out
}

/// Zero-allocation parser extracting and merging Cloudflare `Content-Signal`
/// and IETF AIPREF `Content-Usage` directives from HTTP response headers.
pub fn parse_content_signals_from_headers(headers: &[(String, String)]) -> ContentSignals {
    let mut combined = ContentSignals::default();
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("content-signal") {
            combined.merge(parse_content_signal_value(value));
        } else if name.eq_ignore_ascii_case("content-usage") {
            combined.merge(parse_content_usage_value(value));
        }
    }
    combined
}

/// Zero-allocation parser extracting `Content-Signal:` and `Content-Usage:`
/// directives from a `robots.txt` document for `user_agent`.
///
/// Honors `User-agent:` group scoping: specific matching `User-agent` groups
/// take precedence over wildcard `*` groups when both declare signals, while
/// top-level (pre-group) declarations always apply.
pub fn parse_content_signals_from_robots_txt(robots_txt: &str, user_agent: &str) -> ContentSignals {
    let ua_query = user_agent.trim();
    let mut global_signals = ContentSignals::default();
    let mut wildcard_signals = ContentSignals::default();
    let mut specific_signals = ContentSignals::default();

    let mut in_group = false;
    let mut seen_rule_in_group = false;
    let mut group_matches_specific = false;
    let mut group_matches_wildcard = false;

    for raw_line in robots_txt.lines() {
        let line = raw_line
            .split('#')
            .next()
            .unwrap_or_default()
            .trim()
            .trim_start_matches('\u{feff}');
        if line.is_empty() {
            continue;
        }
        let Some((field_raw, value_raw)) = line.split_once(':') else {
            continue;
        };
        let field = field_raw.trim();
        let value = value_raw.trim();

        if field.eq_ignore_ascii_case("user-agent") {
            if !in_group || seen_rule_in_group {
                in_group = true;
                seen_rule_in_group = false;
                group_matches_specific = false;
                group_matches_wildcard = false;
            }
            if value == "*" {
                group_matches_wildcard = true;
            } else if !ua_query.is_empty()
                && !value.is_empty()
                && ua_matches_robots_token(ua_query, value)
            {
                group_matches_specific = true;
            }
            continue;
        }

        if in_group {
            seen_rule_in_group = true;
        }

        let parsed = if field.eq_ignore_ascii_case("content-signal") {
            parse_content_signal_value(value)
        } else if field.eq_ignore_ascii_case("content-usage") {
            parse_content_usage_value(value)
        } else {
            continue;
        };

        if !in_group {
            global_signals.merge(parsed);
        } else {
            if group_matches_specific {
                specific_signals.merge(parsed);
            }
            if group_matches_wildcard {
                wildcard_signals.merge(parsed);
            }
        }
    }

    let mut out = global_signals;
    if !specific_signals.is_empty() {
        out.merge(specific_signals);
    } else {
        out.merge(wildcard_signals);
    }
    out
}

#[inline]
fn ua_matches_robots_token(user_agent: &str, token: &str) -> bool {
    let ua = user_agent.as_bytes();
    let tok = token.as_bytes();
    if tok.len() > ua.len() {
        return false;
    }
    ua.windows(tok.len()).any(|w| w.eq_ignore_ascii_case(tok))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_and_sanitizes_http2_headers() {
        let mut headers = BTreeMap::new();
        headers.insert("Connection".to_owned(), "keep-alive".to_owned());
        headers.insert("Keep-Alive".to_owned(), "timeout=5".to_owned());
        headers.insert("TE".to_owned(), "gzip".to_owned());
        headers.insert("Accept-Encoding".to_owned(), "gzip, br".to_owned());

        assert_eq!(
            validate_h2_headers_zero_alloc(headers.iter().map(|(k, v)| (k.as_str(), v.as_str()))),
            Err(H2HeaderViolation::ConnectionSpecificHeader)
        );
        let removed = sanitize_headers_for_http2(&mut headers);
        assert_eq!(removed, 3);
        assert_eq!(
            validate_h2_headers_zero_alloc(headers.iter().map(|(k, v)| (k.as_str(), v.as_str()))),
            Ok(())
        );

        // `TE: trailers` is explicitly allowed by RFC 9113 §8.2.2.
        headers.insert("TE".to_owned(), "trailers".to_owned());
        assert_eq!(
            validate_h2_headers_zero_alloc(headers.iter().map(|(k, v)| (k.as_str(), v.as_str()))),
            Ok(())
        );
    }

    #[test]
    fn parses_cache_control_zero_alloc() {
        let cc = parse_cache_control(
            "public, max-age=3600, s-maxage=\"7200\", stale-while-revalidate=60, immutable",
        );
        assert!(cc.public);
        assert!(cc.immutable);
        assert!(!cc.no_store);
        assert_eq!(cc.max_age, Some(3600));
        assert_eq!(cc.s_maxage, Some(7200));
        assert_eq!(cc.stale_while_revalidate, Some(60));
        assert_eq!(cc.freshness_lifetime(), Some(Duration::from_secs(7200)));

        let no_store = parse_cache_control("private, no-store, no-cache, must-revalidate");
        assert!(no_store.private);
        assert!(no_store.no_store);
        assert!(no_store.no_cache);
        assert!(no_store.must_revalidate);
        assert!(!no_store.allows_conditional_storage());
        assert_eq!(no_store.freshness_lifetime(), None);
    }

    #[test]
    fn conditional_validators_and_store_roundtrip() {
        let store = ConditionalValidatorStore::new(16);
        let resp_headers = vec![
            ("etag".to_owned(), "W/\"abc123\"".to_owned()),
            (
                "last-modified".to_owned(),
                "Tue, 15 Dec 2026 01:00:00 GMT".to_owned(),
            ),
            ("cache-control".to_owned(), "max-age=60".to_owned()),
        ];
        store.record("https://example.com/article", &resp_headers);

        let mut req = HttpRequest::get("https://example.com/article");
        assert!(store.apply_to_request(&mut req));
        assert_eq!(
            req.headers.get("If-None-Match").map(String::as_str),
            Some("W/\"abc123\"")
        );
        assert_eq!(
            req.headers.get("If-Modified-Since").map(String::as_str),
            Some("Tue, 15 Dec 2026 01:00:00 GMT")
        );

        // POST requests must not receive GET/HEAD conditional headers.
        let mut post_req = HttpRequest::new("POST", "https://example.com/article");
        assert!(!store.apply_to_request(&mut post_req));
        assert!(!post_req.headers.contains_key("If-None-Match"));

        // Responses with `no-store` must not be stored.
        let no_store_headers = vec![
            ("etag".to_owned(), "\"secret\"".to_owned()),
            ("cache-control".to_owned(), "no-store".to_owned()),
        ];
        store.record("https://example.com/private", &no_store_headers);
        assert!(store.get("https://example.com/private").is_none());
    }

    #[test]
    fn accept_encoding_conformance() {
        assert!(is_supported_accept_encoding("gzip, deflate, br, zstd"));
        assert!(is_supported_accept_encoding("gzip;q=1.0, br;q=0.8"));
        assert!(!is_supported_accept_encoding(""));
        assert!(!is_supported_accept_encoding("lzma, gzip"));

        let mut headers = BTreeMap::new();
        ensure_accept_encoding(&mut headers);
        assert_eq!(
            headers.get("Accept-Encoding").map(String::as_str),
            Some(CONFORMANT_ACCEPT_ENCODING)
        );
    }

    #[test]
    fn parses_cloudflare_content_signal_and_aipref_content_usage_headers() {
        let cf = parse_content_signal_value("ai-train=no, search=yes, ai-input=yes");
        assert_eq!(cf.ai_train, Some(SignalPreference::Disallow));
        assert_eq!(cf.search, Some(SignalPreference::Allow));
        assert_eq!(cf.ai_input, Some(SignalPreference::Allow));
        assert!(!cf.allows_ai_train());
        assert!(cf.allows_search());
        assert!(cf.allows_ai_input());

        let aipref = parse_content_usage_value("bots=y, train-ai=n;p=1, search=y");
        assert_eq!(aipref.bots, Some(SignalPreference::Allow));
        assert_eq!(aipref.ai_train, Some(SignalPreference::Disallow));
        assert_eq!(aipref.search, Some(SignalPreference::Allow));
        assert!(!aipref.allows_ai_train());
        assert!(aipref.allows_search());
        assert!(aipref.allows_ai_input());

        let headers = vec![
            (
                "Content-Signal".to_owned(),
                "search=yes, ai-input=no".to_owned(),
            ),
            ("Content-Usage".to_owned(), "train-ai=n, bots=y".to_owned()),
        ];
        let combined = parse_content_signals_from_headers(&headers);
        assert!(combined.allows_search());
        assert!(!combined.allows_ai_input());
        assert!(!combined.allows_ai_train());
        assert_eq!(combined.bots, Some(SignalPreference::Allow));
    }

    #[test]
    fn parses_content_signals_from_robots_txt_with_user_agent_scoping() {
        let robots = r#"
# Site-wide crawler policy
User-agent: *
Content-Signal: ai-train=no, search=yes, ai-input=no
Content-Usage: train-ai=n

User-agent: RustScrapling
Content-Signal: ai-train=no, search=yes, ai-input=yes
"#;
        let specific = parse_content_signals_from_robots_txt(robots, "RustScrapling/1.0");
        assert!(!specific.allows_ai_train());
        assert!(specific.allows_search());
        assert!(specific.allows_ai_input());

        let fallback = parse_content_signals_from_robots_txt(robots, "OtherBot/2.0");
        assert!(!fallback.allows_ai_train());
        assert!(fallback.allows_search());
        assert!(!fallback.allows_ai_input());
    }
}
