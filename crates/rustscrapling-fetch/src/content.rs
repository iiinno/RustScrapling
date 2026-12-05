//! Acceptance rules for an acquired document.
//!
//! A response is a success only when it carries usable content. Browser tiers
//! hand back text that CDP already decoded, so only the HTTP tier resolves the
//! charset.
//!
//! Decoding is strict for a document this layer then parses and judges as HTML:
//! a page whose bytes do not match its declared charset is not a usable page.
//! Every other body (PDF, CSV, an arbitrary download) is decoded the way
//! upstream treats it -- `ResponseFactory._extract_encoding` reads only the
//! `Content-Type` charset and defaults to UTF-8, `Selector.body` keeps the raw
//! bytes for binary and non-HTML requests, and text templates decode with
//! `errors="replace"` -- so an undecodable non-document body is not a failed
//! acquisition. Callers that print text keep the upstream `Response.text`
//! default (replacement characters) through [`crate::FetchResponse::text`].

use crate::{blocked_page, is_challenge, FetchError, FetchErrorKind, FetchResponse, FetchTier};
use encoding_rs::{Encoding, UTF_8};
use regex::Regex;
use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use rustscrapling_extract::{
    detect_binary_info, extract, extract_pdf_page, is_pdf, BinaryInfo, ExtractOptions,
    ExtractedPage, PdfError, PdfExtractOptions,
};
use rustscrapling_http::HttpResponse;
use std::sync::OnceLock;

/// Borrowed acquisition metadata. Browser tiers contain UTF-8 DOM, not HTTP bytes.
pub struct ContentInput<'a> {
    status: u16,
    headers: &'a [(String, String)],
    body: &'a [u8],
    tier: FetchTier,
    url: &'a str,
    method: Option<&'a str>,
    allow_empty: bool,
}

#[derive(Debug)]
pub struct DecodedContent {
    pub source: String,
    pub extracted: Option<ExtractedPage>,
    /// Populated when the response is a non-text binary (image, archive,
    /// octet-stream) so callers emit empty text + metadata instead of garbled
    /// binary output while preserving raw `--out` saving.
    pub binary: Option<BinaryInfo>,
}

impl<'a> ContentInput<'a> {
    pub fn new(
        status: u16,
        headers: &'a [(String, String)],
        body: &'a [u8],
        tier: FetchTier,
        url: &'a str,
    ) -> Self {
        Self {
            status,
            headers,
            body,
            tier,
            url,
            method: None,
            allow_empty: false,
        }
    }

    /// Attach the HTTP request method so body-less responses to methods such
    /// as `DELETE`, `HEAD`, `OPTIONS`, or non-HTML mutation calls are not
    /// misclassified as empty pages.
    pub fn with_method(mut self, method: &'a str) -> Self {
        self.method = Some(method);
        self
    }

    /// Explicitly allow an empty body on a successful response (for example,
    /// when a CSS selector legitimately matched an empty element).
    pub fn allow_empty_body(mut self) -> Self {
        self.allow_empty = true;
        self
    }

    fn failure(&self, kind: FetchErrorKind, message: &str) -> FetchError {
        let hint = match kind {
            FetchErrorKind::LoginRequired => {
                "Page requires authentication; supply valid session credentials or cookies"
            }
            FetchErrorKind::Blocked => "Respect the source access restrictions",
            _ => "Inspect the source response and its declared encoding",
        };
        FetchError {
            kind,
            message: message.into(),
            hint: hint.into(),
            status: Some(self.status),
            final_url: (!self.url.is_empty()).then(|| self.url.to_owned()),
            attempts: Vec::new(),
            waf_vendor: None,
        }
    }

    pub fn header(&self, name: &str) -> Option<&'a str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn content_type(&self) -> &str {
        self.header("content-type").unwrap_or_default()
    }

    fn browser_dom(&self) -> bool {
        matches!(self.tier, FetchTier::Browser | FetchTier::Headed)
    }

    /// Whether the body is a document this layer parses and judges as HTML.
    ///
    /// Upstream parses every response it builds as HTML (the `Content-Type`
    /// only decides which body it keeps), but the strict decode below is only
    /// meaningful for a document we are about to extract from. A download that
    /// merely happens to sit in the HTML tier's response is not one.
    fn html_document(&self) -> bool {
        self.browser_dom()
            || self.content_type().to_ascii_lowercase().contains("html")
            || looks_html(self.body)
    }

    /// The encoding the source declared: BOM, then the `Content-Type` charset,
    /// then (for a document) an HTML `<meta>` label. Upstream
    /// `ResponseFactory._extract_encoding` (convertor.py:64-68) reads the
    /// header parameter first and falls back to UTF-8, and an unknown label is
    /// a `LookupError` while the parser is built, before any body is read.
    fn source_encoding(&self) -> Result<(&'static Encoding, usize), FetchError> {
        if let Some((encoding, skip)) = Encoding::for_bom(self.body) {
            return Ok((encoding, skip));
        }
        let label = match charset_parameter(self.content_type()) {
            Some(label) => Some(label),
            None if self.html_document() => html_charset(self.body),
            None => None,
        };
        let encoding = match label {
            Some(label) => Encoding::for_label(label.as_bytes()).ok_or_else(|| {
                self.failure(FetchErrorKind::DecodeFailed, "Unsupported declared charset")
            })?,
            None => UTF_8,
        };
        Ok((encoding, 0))
    }

    /// Decode the body for acceptance. A browser DOM must be UTF-8; HTML must
    /// match its declared charset strictly; other bodies keep upstream's
    /// replacement-tolerant decode.
    pub fn decode_source(&self) -> Result<String, FetchError> {
        if self.browser_dom() {
            return std::str::from_utf8(self.body)
                .map(str::to_owned)
                .map_err(|_| {
                    self.failure(FetchErrorKind::DecodeFailed, "Browser DOM is not UTF-8")
                });
        }
        let (encoding, skip) = self.source_encoding()?;
        let bytes = &self.body[skip..];
        if let Some(text) = encoding.decode_without_bom_handling_and_without_replacement(bytes) {
            return Ok(text.into_owned());
        }
        if self.html_document() {
            return Err(self.failure(
                FetchErrorKind::DecodeFailed,
                "Body does not match its declared charset",
            ));
        }
        // Non-document body: upstream keeps the raw bytes and decodes text
        // callers with replacement, so the acquisition still succeeded.
        Ok(encoding.decode_without_bom_handling(bytes).0.into_owned())
    }

    fn is_html(&self, source: &str) -> bool {
        self.browser_dom()
            || self.content_type().to_ascii_lowercase().contains("html")
            || looks_html(source.as_bytes())
    }

    fn is_bodyless_status(status: u16) -> bool {
        matches!(status, 204 | 205 | 304)
    }

    fn allows_empty_body(&self, html: bool) -> bool {
        if self.allow_empty || Self::is_bodyless_status(self.status) {
            return true;
        }
        match self.method.map(str::trim) {
            Some(m)
                if m.eq_ignore_ascii_case("DELETE")
                    || m.eq_ignore_ascii_case("HEAD")
                    || m.eq_ignore_ascii_case("OPTIONS") =>
            {
                true
            }
            Some(m)
                if !html
                    && (m.eq_ignore_ascii_case("POST")
                        || m.eq_ignore_ascii_case("PUT")
                        || m.eq_ignore_ascii_case("PATCH")) =>
            {
                true
            }
            _ => false,
        }
    }

    /// The typed reason this response is not a usable page, or `None`.
    pub fn defect(&self) -> Option<FetchError> {
        self.validate_html_or_body(None, None).err()
    }

    fn empty_or_renderable(&self, source: &str) -> FetchError {
        let kind = if !self.browser_dom() && has_executable_script(source) {
            FetchErrorKind::NeedsRendering
        } else {
            FetchErrorKind::Empty
        };
        self.failure(kind, "Source has no usable content")
    }
    fn login_wall_error(&self, reason: crate::login_wall::LoginWallReason) -> FetchError {
        let message = match reason {
            crate::login_wall::LoginWallReason::LoginUrl => {
                "Source redirected to a login page instead of usable content"
            }
            crate::login_wall::LoginWallReason::PasswordForm => {
                "Source returned a login form instead of usable content"
            }
        };
        self.failure(FetchErrorKind::LoginRequired, message)
    }

    fn validate_html_or_body(
        &self,
        query: Option<&str>,
        pdf_options: Option<PdfExtractOptions>,
    ) -> Result<DecodedContent, FetchError> {
        if let Some(err) = self.waf_defect() {
            return Err(err);
        }
        if blocked_page(self.status, self.body) {
            return Err(self.failure(FetchErrorKind::Blocked, "Source refused the request"));
        }
        if !(200..300).contains(&self.status) && self.status != 304 {
            return Err(self.failure(
                FetchErrorKind::HttpStatus,
                "Source returned a non-success status",
            ));
        }
        if let Some(pdf_options) = pdf_options {
            if !self.browser_dom() && is_pdf(Some(self.content_type()), self.body) {
                let page = extract_pdf_page(
                    self.body,
                    pdf_options,
                    ExtractOptions {
                        page_url: Some(self.url),
                        query,
                        content_language: self.header("content-language"),
                    },
                )
                .map_err(|err| self.pdf_failure(err))?;
                return Ok(DecodedContent {
                    source: page.text.clone(),
                    extracted: Some(page),
                    binary: None,
                });
            }
            if !self.browser_dom() {
                if let Some(binary) = detect_binary_info(Some(self.content_type()), self.body) {
                    if self.body.is_empty() {
                        return Err(
                            self.failure(FetchErrorKind::Empty, "Source has no usable content")
                        );
                    }
                    return Ok(DecodedContent {
                        source: String::new(),
                        extracted: None,
                        binary: Some(binary),
                    });
                }
            }
        } else if !self.browser_dom()
            && detect_binary_info(Some(self.content_type()), self.body).is_some()
        {
            if self.body.is_empty() {
                return Err(self.failure(FetchErrorKind::Empty, "Source has no usable content"));
            }
            return Ok(DecodedContent {
                source: String::new(),
                extracted: None,
                binary: None,
            });
        }
        let source = self.decode_source()?;
        if is_challenge(source.as_bytes()) {
            return Err(self.failure(FetchErrorKind::Blocked, "Source returned a challenge"));
        }
        let html = self.is_html(&source);
        if html && is_interstitial(&source) {
            return Err(self.failure(
                FetchErrorKind::Blocked,
                "Source returned a bot check instead of the page",
            ));
        }
        if self.allows_empty_body(html) && source.trim().is_empty() {
            return Ok(DecodedContent {
                source,
                extracted: None,
                binary: None,
            });
        }
        if html {
            let visible_raw = content_text_len(&source);
            if visible_raw == 0 && !self.allows_empty_body(html) {
                if let Some(reason) = crate::login_wall::detect_login_wall(self.url, &source, 0) {
                    return Err(self.login_wall_error(reason));
                }
                return Err(self.empty_or_renderable(&source));
            }
            let page = extract(
                &source,
                ExtractOptions {
                    page_url: Some(self.url),
                    query,
                    content_language: self.header("content-language"),
                },
            )
            .map_err(|_| self.failure(FetchErrorKind::DecodeFailed, "HTML extraction failed"))?;
            if let Some(reason) =
                crate::login_wall::detect_login_wall(self.url, &source, page.stats.extracted_chars)
            {
                return Err(self.login_wall_error(reason));
            }
            if (page.stats.extracted_chars == 0 || page.markdown.trim().is_empty())
                && !self.allows_empty_body(html)
            {
                return Err(self.failure(FetchErrorKind::Empty, "Source has no usable content"));
            }
            return Ok(DecodedContent {
                source,
                extracted: Some(page),
                binary: None,
            });
        }
        if source.trim().is_empty() {
            return Err(self.failure(FetchErrorKind::Empty, "Source has no usable content"));
        }
        Ok(DecodedContent {
            source,
            extracted: None,
            binary: None,
        })
    }

    /// Validate the response, decode its source, and extract structured
    /// markdown for HTML and PDF documents (returning typed defects instead of
    /// empty, garbled, or refused content).
    pub fn extract(&self, query: Option<&str>) -> Result<DecodedContent, FetchError> {
        self.extract_with_pdf_options(query, PdfExtractOptions::default())
    }

    /// Same as [`Self::extract`] with custom PDF size/page caps.
    pub fn extract_with_pdf_options(
        &self,
        query: Option<&str>,
        pdf_options: PdfExtractOptions,
    ) -> Result<DecodedContent, FetchError> {
        self.validate_html_or_body(query, Some(pdf_options))
    }

    fn pdf_failure(&self, err: PdfError) -> FetchError {
        match err {
            PdfError::Encrypted => FetchError {
                kind: FetchErrorKind::PdfEncrypted,
                message: "PDF is encrypted and cannot be extracted without decryption".into(),
                hint: "Provide an unencrypted PDF or download the raw bytes directly".into(),
                status: Some(self.status),
                final_url: None,
                attempts: Vec::new(),
                waf_vendor: None,
            },
            PdfError::ImageOnly { page_count } => FetchError {
                kind: FetchErrorKind::PdfImageOnly,
                message: format!(
                    "PDF contains no extractable text ({page_count} page(s); likely scanned or image-only)"
                ),
                hint: "Run OCR on the PDF or inspect the source document".into(),
                status: Some(self.status),
                final_url: None,
                attempts: Vec::new(),
                waf_vendor: None,
            },
            PdfError::TooLarge { size, max_bytes } => FetchError {
                kind: FetchErrorKind::BodyTooLarge,
                message: format!(
                    "PDF size ({size} bytes) exceeds extraction limit ({max_bytes} bytes)"
                ),
                hint: "Increase the PDF size cap or download the raw file directly".into(),
                status: Some(self.status),
                final_url: None,
                attempts: Vec::new(),
                waf_vendor: None,
            },
            PdfError::Invalid(reason) => FetchError {
                kind: FetchErrorKind::UnsupportedContent,
                message: format!("PDF extraction failed: {reason}"),
                hint: "Verify the PDF is valid or inspect the raw response bytes".into(),
                status: Some(self.status),
                final_url: None,
                attempts: Vec::new(),
                waf_vendor: None,
            },
        }
    }

    fn waf_defect(&self) -> Option<FetchError> {
        let vendor =
            crate::waf::classify_waf_with_url(self.status, self.headers, self.body, self.url)?;
        let hint = if vendor.browser_bypassable() {
            "WAF challenge remained unresolved; escalate to Chrome or verify source access manually"
        } else {
            "WAF blocks are not bypassed automatically; respect source access restrictions"
        };
        Some(FetchError {
            kind: FetchErrorKind::Blocked,
            message: format!("Source refused the request (WAF: {vendor})"),
            hint: hint.into(),
            status: Some(self.status),
            final_url: (!self.url.is_empty()).then(|| self.url.to_owned()),
            attempts: Vec::new(),
            waf_vendor: Some(vendor),
        })
    }
}

impl<'a> From<&'a HttpResponse> for ContentInput<'a> {
    fn from(response: &'a HttpResponse) -> Self {
        Self::new(
            response.status,
            &response.headers,
            &response.body,
            FetchTier::Http,
            &response.final_url,
        )
    }
}

impl<'a> From<&'a FetchResponse> for ContentInput<'a> {
    fn from(response: &'a FetchResponse) -> Self {
        Self::new(
            response.status,
            &response.headers,
            &response.body,
            response.tier,
            &response.final_url,
        )
    }
}

/// The typed reason a response with these parts is not usable, or `None`.
///
/// Daemon-side callers have the parts of a response rather than a
/// [`FetchResponse`] value, so the rule is exposed as a free function too.
pub fn content_defect(
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
    tier: FetchTier,
    url: &str,
) -> Option<FetchError> {
    ContentInput::new(status, headers, body, tier, url).defect()
}

fn charset_parameter(value: &str) -> Option<String> {
    value.split(';').skip(1).find_map(|part| {
        let (name, value) = part.split_once('=')?;
        name.trim()
            .eq_ignore_ascii_case("charset")
            .then(|| value.trim().trim_matches(['\'', '"']).trim().to_owned())
    })
}

fn looks_html(body: &[u8]) -> bool {
    let prefix = &body[..body.len().min(256)];
    let text = String::from_utf8_lossy(prefix)
        .trim_start()
        .to_ascii_lowercase();
    text.starts_with("<!doctype html") || text.starts_with("<html")
}

fn html_charset(body: &[u8]) -> Option<String> {
    // Only ASCII declaration labels are inspected before the actual strict decode.
    let prefix = String::from_utf8_lossy(&body[..body.len().min(1024)]);
    let dom = parse_html(&prefix, &Html5Options::default()).ok()?;
    for id in dom.descendants_or_self(dom.root) {
        if dom.node(id).tag != "meta" {
            continue;
        }
        if let Some(label) = dom.attr(id, "charset") {
            return Some(label.trim().to_owned());
        }
        if dom
            .attr(id, "http-equiv")
            .is_some_and(|v| v.eq_ignore_ascii_case("content-type"))
        {
            if let Some(label) = dom.attr(id, "content").and_then(charset_parameter) {
                return Some(label);
            }
        }
    }
    None
}

pub(crate) fn has_executable_script(source: &str) -> bool {
    let Ok(dom) = parse_html(source, &Html5Options::default()) else {
        return false;
    };
    dom.descendants_or_self(dom.root).into_iter().any(|id| {
        if dom.node(id).tag != "script" {
            return false;
        }
        let kind = dom
            .attr(id, "type")
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        matches!(
            kind.as_str(),
            "" | "module" | "text/javascript" | "application/javascript"
        )
    })
}

/// Visible text length of an HTML source, ignoring document metadata.
///
/// `<head>`, `<title>`, `<script>`, `<style>` and comments do not count as
/// content: a page that only carries a title or a script tag is not usable.
fn content_text_len(source: &str) -> usize {
    let mut count = 0usize;
    walk_text(source, |byte| {
        if !byte.is_ascii_whitespace() {
            count += 1;
        }
        true
    });
    count
}

/// Feeds the bytes of body text outside comments, `<head>`, `<script>`,
/// `<style>`, `<title>` and tags to `visit`, until it returns `false`.
fn walk_text(source: &str, mut visit: impl FnMut(u8) -> bool) {
    let bytes = source.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        let rest = &bytes[index..];
        if rest.starts_with(b"<!--") {
            index += skip_past(rest, b"-->");
            continue;
        }
        if starts_tag(rest, b"<script") {
            index += skip_element(rest, b"</script");
            continue;
        }
        if starts_tag(rest, b"<style") {
            index += skip_element(rest, b"</style");
            continue;
        }
        if starts_tag(rest, b"<head") {
            index += skip_head(rest);
            continue;
        }
        if starts_tag(rest, b"<title") {
            index += skip_element(rest, b"</title");
            continue;
        }
        if rest[0] == b'<' {
            index += skip_tag(rest);
            // Adjacent elements are separate words.
            if !visit(b' ') {
                return;
            }
            continue;
        }
        if !visit(rest[0]) {
            return;
        }
        index += 1;
    }
}

/// An interstitial is a page whose whole body is the bot check: a short body
/// text that asks the visitor to prove they are human. Articles that discuss
/// CAPTCHAs are long, so only bodies under this many bytes are inspected.
const INTERSTITIAL_MAX_TEXT: usize = 2_000;

/// Prompts that bot-check pages show as their entire content. Reddit's
/// "Prove your humanity" page arrives as a 200 with 160 KiB of scripts, so
/// neither the status nor the Cloudflare markers in [`is_challenge`] see it.
const INTERSTITIAL_PROMPTS: &[&str] = &[
    "prove your humanity",
    "verify you are human",
    "verify that you are human",
    "are you a robot",
    "complete the challenge below",
    "press & hold to confirm you are",
    "pardon our interruption",
    "please enable js and disable any ad blocker",
    "request unsuccessful. incapsula incident id",
    "enter the characters you see below",
    "sorry, we just need to make sure you're not a robot",
    "type the characters you see in this image",
    "click the button below to continue shopping",
    "下に表示されている文字を入力してください",
    "ロボットではないことを確認する必要があります",
    "ショッピングを続けるには、下のボタンをクリックしてください",
];

pub fn is_interstitial(source: &str) -> bool {
    let mut text = Vec::with_capacity(512);
    let mut too_long = false;
    walk_text(source, |byte| {
        if text.len() >= INTERSTITIAL_MAX_TEXT {
            too_long = true;
            return false;
        }
        let collapsed =
            byte.is_ascii_whitespace() && text.last().is_none_or(|last: &u8| *last == b' ');
        if !collapsed {
            text.push(if byte.is_ascii_whitespace() {
                b' '
            } else {
                byte.to_ascii_lowercase()
            });
        }
        true
    });
    if too_long {
        return false;
    }
    let text = String::from_utf8_lossy(&text)
        .replace('\u{2019}', "'")
        .replace("&#39;", "'")
        .replace("&apos;", "'");
    INTERSTITIAL_PROMPTS
        .iter()
        .any(|prompt| text.contains(prompt))
}

/// Whether `bytes` begins with the tag `name` rather than a longer tag such as
/// `<header>` for `<head`.
fn starts_tag(bytes: &[u8], name: &[u8]) -> bool {
    if bytes.len() < name.len() + 1 || !bytes[..name.len()].eq_ignore_ascii_case(name) {
        return false;
    }
    matches!(
        bytes[name.len()],
        b'>' | b'/' | b' ' | b'\t' | b'\n' | b'\r'
    )
}

/// Offset just past the next occurrence of `needle`, or the end of the slice.
fn skip_past(bytes: &[u8], needle: &[u8]) -> usize {
    let mut index = 0usize;
    while index + needle.len() <= bytes.len() {
        if bytes[index..].starts_with(needle) {
            return index + needle.len();
        }
        index += 1;
    }
    bytes.len()
}

/// Offset past the document head. HTML allows omitting `</head>`, so the
/// start of `<body>` also ends the skipped region.
fn skip_head(bytes: &[u8]) -> usize {
    let mut index = 0usize;
    while index < bytes.len() {
        let rest = &bytes[index..];
        if starts_tag(rest, b"</head") || starts_tag(rest, b"<body") {
            return index + skip_tag(rest);
        }
        index += 1;
    }
    bytes.len()
}

/// Offset just past the closing tag, so the element body is not counted.
fn skip_element(bytes: &[u8], close: &[u8]) -> usize {
    let mut index = 0usize;
    while index + close.len() <= bytes.len() {
        if starts_tag(&bytes[index..], close) {
            return index + skip_tag(&bytes[index..]);
        }
        index += 1;
    }
    bytes.len()
}

/// Offset just past one tag, honouring quoted attribute values.
fn skip_tag(bytes: &[u8]) -> usize {
    let mut index = 0usize;
    let mut quote = 0u8;
    while index < bytes.len() {
        let byte = bytes[index];
        if quote != 0 {
            if byte == quote {
                quote = 0;
            }
        } else if byte == b'"' || byte == b'\'' {
            quote = byte;
        } else if byte == b'>' {
            return index + 1;
        }
        index += 1;
    }
    bytes.len()
}

/// Minimum effective text score required before an HTTP HTML page is trusted
/// without browser escalation for Latin-script pages.
pub(crate) const MIN_USEFUL_TEXT_LATIN: usize = 200;

/// Calibrated minimum effective text score for CJK-heavy pages (Japanese,
/// Chinese, Korean). With 2.5x per-character weighting, a concise ~60-char
/// Japanese notice/summary scores ~150 and passes cleanly without false
/// browser escalation, while short loading/login stubs (< ~55 chars) still
/// escalate.
pub(crate) const MIN_USEFUL_TEXT_CJK: usize = 140;

/// Maximum effective body text score for an HTML page to still be considered
/// a redirect-only stub (allows tiny placeholder text like "Redirecting...").
const CLIENT_REDIRECT_MAX_BODY_SCORE: usize = 80;

/// Maximum `<meta http-equiv="refresh">` delay in seconds eligible for
/// immediate HTTP-tier following.
const MAX_META_REFRESH_DELAY_SECS: f64 = 5.0;

/// Whether `ch` is a CJK ideograph, Japanese kana, or Korean Hangul character
/// whose per-character information density is ~2.5x Latin prose.
pub fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3040..=0x309F // Hiragana
            | 0x30A0..=0x30FF // Katakana
            | 0x31F0..=0x31FF // Katakana Phonetic Extensions
            | 0x3400..=0x4DBF // CJK Unified Ideographs Extension A
            | 0x4E00..=0x9FFF // CJK Unified Ideographs
            | 0xAC00..=0xD7AF // Hangul Syllables
            | 0xF900..=0xFAFF // CJK Compatibility Ideographs
            | 0xFF66..=0xFF9D // Halfwidth Katakana
            | 0x20000..=0x2A6DF // CJK Unified Ideographs Extension B
    )
}

/// Information-weighted character score for visible text.
///
/// CJK characters carry ~2.5x the information density of Latin characters
/// (a 60-character Japanese notice conveys roughly as much information as a
/// 150-character English paragraph). Whitespace is collapsed so spacing alone
/// cannot inflate the score, while non-CJK text scores ~1.0 per character.
pub fn effective_text_score(text: &str) -> usize {
    let mut cjk = 0usize;
    let mut non_cjk = 0usize;
    let mut prev_ws = true;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                non_cjk += 1;
                prev_ws = true;
            }
            continue;
        }
        if ch.is_control() {
            continue;
        }
        prev_ws = false;
        if is_cjk_char(ch) {
            cjk += 1;
        } else {
            non_cjk += 1;
        }
    }
    if prev_ws && non_cjk > 0 {
        non_cjk -= 1;
    }
    (non_cjk * 2 + cjk * 5) / 2
}

/// Minimum effective text score required before an HTTP HTML page is trusted
/// without browser escalation. CJK-heavy pages (>= 30% CJK among
/// non-whitespace characters) use [`MIN_USEFUL_TEXT_CJK`]; other pages keep
/// [`MIN_USEFUL_TEXT_LATIN`].
pub fn useful_text_threshold(text: &str) -> usize {
    let mut cjk = 0usize;
    let mut non_ws = 0usize;
    for ch in text.chars() {
        if ch.is_whitespace() || ch.is_control() {
            continue;
        }
        non_ws += 1;
        if is_cjk_char(ch) {
            cjk += 1;
        }
    }
    if non_ws > 0 && cjk * 10 >= non_ws * 3 {
        MIN_USEFUL_TEXT_CJK
    } else {
        MIN_USEFUL_TEXT_LATIN
    }
}

/// Detect an immediate/short-delay (`<= 5s`) `<meta http-equiv="refresh">` or
/// trivial redirect-only `<script>` stub on an HTML page with no real body
/// text, returning the raw target URL string to resolve against the page URL.
pub(crate) fn detect_client_redirect(
    headers: &[(String, String)],
    body: &[u8],
    url: &str,
) -> Option<String> {
    let input = ContentInput::new(200, headers, body, FetchTier::Http, url);
    if !input.html_document() {
        return None;
    }
    let source = input.decode_source().ok()?;
    if is_interstitial(&source) {
        return None;
    }
    // Only follow client-side redirects on stub pages without substantive body text.
    let mut body_sample = Vec::with_capacity(256);
    let mut has_real_body = false;
    walk_text(&source, |byte| {
        if body_sample.len() >= 256 {
            has_real_body = true;
            return false;
        }
        body_sample.push(byte);
        true
    });
    if has_real_body {
        return None;
    }
    let body_text = String::from_utf8_lossy(&body_sample);
    if effective_text_score(&body_text) > CLIENT_REDIRECT_MAX_BODY_SCORE {
        return None;
    }

    let dom = parse_html(&source, &Html5Options::default()).ok()?;
    // 1. Check `<meta http-equiv="refresh" content="...;url=...">` outside `<noscript>`.
    for id in dom.descendants_or_self(dom.root) {
        if dom.node(id).tag != "meta" || has_ancestor_tag(&dom, id, "noscript") {
            continue;
        }
        let is_refresh = dom
            .attr(id, "http-equiv")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("refresh"));
        if !is_refresh {
            continue;
        }
        if let Some(target) = dom.attr(id, "content").and_then(parse_meta_refresh) {
            return Some(target);
        }
    }

    // 2. Check trivial redirect-only inline `<script>` stubs (no external script bundles).
    let mut inline_scripts = Vec::new();
    for id in dom.descendants_or_self(dom.root) {
        if dom.node(id).tag != "script" {
            continue;
        }
        let kind = dom
            .attr(id, "type")
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !matches!(
            kind.as_str(),
            "" | "module" | "text/javascript" | "application/javascript"
        ) {
            continue;
        }
        if dom
            .attr(id, "src")
            .is_some_and(|src| !src.trim().is_empty())
        {
            return None;
        }
        let text = dom.text_content(id);
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            inline_scripts.push(trimmed.to_owned());
        }
    }
    if inline_scripts.len() == 1 {
        return parse_trivial_js_redirect(&inline_scripts[0]);
    }
    None
}

fn has_ancestor_tag(
    dom: &rustscrapling_dom::Dom,
    mut id: rustscrapling_dom::NodeId,
    tag: &str,
) -> bool {
    while let Some(parent) = dom.node(id).parent {
        if dom.node(parent).tag == tag {
            return true;
        }
        id = parent;
    }
    false
}

/// Parse `<meta http-equiv="refresh" content="<delay>; url=<target>">`.
/// Returns `Some(target)` only when `0 <= delay <= 5` seconds and a non-empty,
/// non-fragment target URL is present.
fn parse_meta_refresh(content: &str) -> Option<String> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }
    let sep_idx = trimmed.find([';', ','])?;
    let delay_str = trimmed[..sep_idx].trim();
    let delay: f64 = delay_str.parse().ok()?;
    if !delay.is_finite() || !(0.0..=MAX_META_REFRESH_DELAY_SECS).contains(&delay) {
        return None;
    }
    let mut rest = trimmed[sep_idx + 1..].trim();
    if rest.len() >= 3 && rest[..3].eq_ignore_ascii_case("url") {
        let after_url = rest[3..].trim_start();
        if let Some(after_eq) = after_url.strip_prefix('=') {
            rest = after_eq.trim();
        }
    }
    let target = strip_matching_quotes(rest).trim();
    if target.is_empty() || target.starts_with('#') {
        return None;
    }
    Some(target.to_owned())
}

fn strip_matching_quotes(value: &str) -> &str {
    let bytes = value.as_bytes();
    if bytes.len() >= 2
        && ((bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\''))
    {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

/// Parse a trivial redirect-only JS stub such as:
/// - `window.location = "/real-page";`
/// - `location.href = '/real-page';`
/// - `window.location.replace("/real-page");`
/// - `location.assign("/real-page");`
fn parse_trivial_js_redirect(script: &str) -> Option<String> {
    let cleaned = strip_js_comments(script);
    let mut body = cleaned.trim();
    for strict in [
        "\"use strict\";",
        "'use strict';",
        "\"use strict\"",
        "'use strict'",
    ] {
        if let Some(rest) = body.strip_prefix(strict) {
            body = rest.trim();
        }
    }
    // Unwrap a single trivial IIFE if present.
    body = unwrap_trivial_iife(body).trim();

    static JS_REDIRECT_RE: OnceLock<Regex> = OnceLock::new();
    let re = JS_REDIRECT_RE.get_or_init(|| {
        Regex::new(
            r#"(?s)^(?:(?:window|self|top|document)\.)?location(?:\.href)?\s*=\s*(?:"([^"\\]*(?:\\.[^"\\]*)*)"|'([^'\\]*(?:\\.[^'\\]*)*)')\s*;?$|^((?:(?:window|self|top|document)\.)?location\.(?:replace|assign))\s*\(\s*(?:"([^"\\]*(?:\\.[^"\\]*)*)"|'([^'\\]*(?:\\.[^'\\]*)*)')\s*\)\s*;?$"#,
        )
        .expect("valid JS redirect regex")
    });

    let caps = re.captures(body)?;
    let raw = caps
        .get(1)
        .or_else(|| caps.get(2))
        .or_else(|| caps.get(4))
        .or_else(|| caps.get(5))?
        .as_str();
    let unescaped = unescape_js_string(raw);
    let target = unescaped.trim();
    if target.is_empty() || target.starts_with('#') {
        return None;
    }
    Some(target.to_owned())
}

fn unwrap_trivial_iife(body: &str) -> &str {
    static IIFE_RE: OnceLock<Regex> = OnceLock::new();
    let re = IIFE_RE.get_or_init(|| {
        Regex::new(
            r"(?s)^\(\s*(?:function\s*\(\s*\)|\(\s*\)\s*=>)\s*\{(.*)\}\s*\)\s*\(\s*\)\s*;?$|^\(\s*function\s*\(\s*\)\s*\{(.*)\}\s*\(\s*\)\s*\)\s*;?$",
        )
        .expect("valid IIFE regex")
    });
    if let Some(caps) = re.captures(body) {
        if let Some(inner) = caps.get(1).or_else(|| caps.get(2)) {
            return inner.as_str();
        }
    }
    body
}

/// Remove JS `//` and `/* */` comments while preserving string literals
/// (so `"https://..."` is never truncated).
fn strip_js_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            out.push(ch);
            if ch == '\\' {
                if let Some(escaped) = chars.next() {
                    out.push(escaped);
                }
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        if ch == '"' || ch == '\'' {
            quote = Some(ch);
            out.push(ch);
            continue;
        }
        if ch == '/' {
            match chars.peek().copied() {
                Some('/') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if c == '\n' {
                            out.push('\n');
                            break;
                        }
                    }
                    continue;
                }
                Some('*') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '*' && chars.peek() == Some(&'/') {
                            chars.next();
                            break;
                        }
                    }
                    out.push(' ');
                    continue;
                }
                _ => {}
            }
        }
        out.push(ch);
    }
    out
}

fn unescape_js_string(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('/') => out.push('/'),
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some('\'') => out.push('\''),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(body: Vec<u8>, content_type: &str) -> HttpResponse {
        HttpResponse {
            status: 200,
            final_url: "https://example.test/article".into(),
            headers: vec![("Content-Type".into(), content_type.into())],
            body,
            http_version: "HTTP/1.1".into(),
            attempts: 1,
            http3_attempted: false,
            ip_family: None,
            ip_family_failed_over: false,
        }
    }

    #[test]
    fn content_language_header_reaches_the_metadata() {
        let mut page = response(
            b"<html><body><p>Inhalt des Artikels</p></body></html>".to_vec(),
            "text/html; charset=utf-8",
        );
        page.headers
            .push(("Content-Language".into(), "de_de, en".into()));
        let parsed = ContentInput::from(&page).extract(None).unwrap();
        assert_eq!(
            parsed.extracted.unwrap().metadata.language.as_deref(),
            Some("de-DE")
        );
    }

    #[test]
    fn utf8_bom_precedes_http_declaration() {
        let body = response(
            "\u{feff}研究🦀".as_bytes().to_vec(),
            "text/plain; charset=shift_jis",
        );
        assert_eq!(ContentInput::from(&body).decode_source().unwrap(), "研究🦀");
    }

    #[test]
    fn commented_meta_is_not_a_charset_declaration() {
        let body = response("<html><head><!-- <meta charset='shift_jis'> --></head><body><p>研究🦀</p></body></html>".as_bytes().to_vec(), "text/html");
        let parsed = ContentInput::from(&body).extract(None).unwrap();
        assert_eq!(parsed.extracted.unwrap().markdown.trim(), "研究🦀");
    }

    #[test]
    fn unsupported_html_charset_is_explicit_failure() {
        let body = response(
            b"<html><head><meta charset='x-unknown'></head><body>content</body></html>".to_vec(),
            "text/html",
        );
        let error = ContentInput::from(&body).decode_source().unwrap_err();
        assert_eq!(error.kind, FetchErrorKind::DecodeFailed);
        assert_eq!(error.status, Some(200));
    }

    #[test]
    fn non_document_body_keeps_a_lenient_decode() {
        let body = response(
            b"%PDF-1.4\n%\x93\x8c\x8b\n1 0 obj\n".to_vec(),
            "application/pdf",
        );
        let input = ContentInput::from(&body);
        assert!(input.defect().is_none());
        assert!(input.decode_source().unwrap().starts_with("%PDF-1.4"));
    }

    #[test]
    fn declared_windows_1252_is_used_for_a_non_document_body() {
        let body = response(
            b"name,city\nJos\xe9,M\xfcnchen\n".to_vec(),
            "text/csv; charset=windows-1252",
        );
        assert_eq!(
            ContentInput::from(&body).decode_source().unwrap(),
            "name,city\nJos\u{e9},M\u{fc}nchen\n"
        );
    }

    #[test]
    fn json_ld_alone_is_empty_not_a_renderable_shell() {
        let body = response(b"<html><head><script type='application/ld+json'>{\"name\":\"metadata\"}</script></head><body></body></html>".to_vec(), "text/html");
        let result = ContentInput::from(&body).extract(None);
        assert!(matches!(
            result,
            Err(FetchError {
                kind: FetchErrorKind::Empty,
                ..
            })
        ));
    }

    #[test]
    fn title_only_page_is_empty() {
        let body = response(
            b"<!doctype html><html><head><title>Only metadata</title></head><body></body></html>"
                .to_vec(),
            "text/html",
        );
        assert_eq!(
            ContentInput::from(&body).defect().map(|error| error.kind),
            Some(FetchErrorKind::Empty)
        );
    }

    #[test]
    fn omitted_head_close_still_counts_body_text() {
        let body = response(
            b"<html><head><title>Title</title><body><p>content</p></body></html>".to_vec(),
            "text/html",
        );
        assert!(ContentInput::from(&body).defect().is_none());
    }

    #[test]
    fn short_visible_paragraph_is_usable() {
        let body = response(b"<html><body><p>OK</p></body></html>".to_vec(), "text/html");
        assert!(ContentInput::from(&body).defect().is_none());
    }

    #[test]
    fn meta_refresh_parsing_respects_delay_and_url() {
        assert_eq!(
            parse_meta_refresh("0;url=/real-page").as_deref(),
            Some("/real-page")
        );
        assert_eq!(
            parse_meta_refresh("5; URL='https://example.test/next'").as_deref(),
            Some("https://example.test/next")
        );
        assert_eq!(parse_meta_refresh("6;url=/too-slow"), None);
        assert_eq!(parse_meta_refresh("0"), None);
        assert_eq!(parse_meta_refresh("0;url=#anchor"), None);
    }

    #[test]
    fn noscript_meta_refresh_is_not_followed() {
        let headers = vec![("Content-Type".into(), "text/html; charset=utf-8".into())];
        let body = b"<html><head><noscript><meta http-equiv='refresh' content='0;url=/nojs'></noscript></head><body></body></html>";
        assert_eq!(
            detect_client_redirect(&headers, body, "https://example.test/"),
            None
        );
    }

    #[test]
    fn trivial_js_redirect_handles_urls_and_rejects_complex_scripts() {
        assert_eq!(
            parse_trivial_js_redirect(r#"window.location = "https://example.test/real";"#)
                .as_deref(),
            Some("https://example.test/real")
        );
        assert_eq!(
            parse_trivial_js_redirect("// jump\nlocation.replace('/next\\/page');").as_deref(),
            Some("/next/page")
        );
        assert_eq!(
            parse_trivial_js_redirect(r#"(function(){ location.href = "/iife"; })();"#).as_deref(),
            Some("/iife")
        );
        assert_eq!(
            parse_trivial_js_redirect(r#"if (navigator.webdriver) { location.href = "/bot"; }"#),
            None
        );
    }

    #[test]
    fn cjk_scoring_weights_japanese_and_keeps_latin_threshold() {
        let jp = "本日のシステムメンテナンスは午前3時から午前5時まで実施されます。作業中は一部サービスをご利用いただけません。ご不便をおかけします。";
        assert!(effective_text_score(jp) >= useful_text_threshold(jp));
        assert_eq!(useful_text_threshold(jp), MIN_USEFUL_TEXT_CJK);

        let en_short = "This short English stub has fewer than two hundred characters.";
        assert_eq!(useful_text_threshold(en_short), MIN_USEFUL_TEXT_LATIN);
        assert!(effective_text_score(en_short) < useful_text_threshold(en_short));
    }

    #[test]
    fn amazon_captcha_interstitials_are_blocked() {
        for html in [
            "<!doctype html><html><head><title>Amazon.com</title></head><body><h4>Enter the characters you see below</h4><p>Sorry, we just need to make sure you&#39;re not a robot.</p><form><label>Type the characters you see in this image:</label><input name='field-keywords'></form></body></html>",
            "<!doctype html><html><head><title>Amazon.co.jp</title></head><body><h4>下に表示されている文字を入力してください</h4><p>申し訳ありませんが、ロボットではないことを確認する必要があります。</p></body></html>",
            "<!doctype html><html><body><p>Click the button below to continue shopping</p></body></html>",
        ] {
            let body = response(html.as_bytes().to_vec(), "text/html; charset=utf-8");
            assert_eq!(
                ContentInput::from(&body).defect().map(|error| error.kind),
                Some(FetchErrorKind::Blocked),
                "expected blocked for: {html}"
            );
        }
    }

    #[test]
    fn long_article_mentioning_captcha_phrase_is_not_blocked() {
        let filler = "This article analyzes e-commerce anti-bot measures in detail. ".repeat(50);
        let html = format!(
            "<!doctype html><html><body><article><p>Sites often show \"Enter the characters you see below\" on bot checks.</p><p>{filler}</p></article></body></html>"
        );
        let body = response(html.into_bytes(), "text/html; charset=utf-8");
        assert!(ContentInput::from(&body).defect().is_none());
    }

    #[test]
    fn bodyless_success_statuses_are_not_rejected_as_empty() {
        for status in [204u16, 205, 304] {
            let mut resp = response(Vec::new(), "");
            resp.status = status;
            let input = ContentInput::from(&resp);
            assert!(
                input.defect().is_none(),
                "status {status} should not be flagged as a defect"
            );
            let decoded = input.extract(None).expect("extract should succeed");
            assert!(decoded.source.is_empty());
            assert!(decoded.extracted.is_none());
        }
    }

    #[test]
    fn bodyless_methods_and_non_html_mutations_allow_empty_body() {
        for method in ["DELETE", "HEAD", "OPTIONS"] {
            let resp = response(Vec::new(), "text/html; charset=utf-8");
            let input = ContentInput::from(&resp).with_method(method);
            assert!(
                input.defect().is_none(),
                "{method} with empty body should not be rejected"
            );
            assert!(input.extract(None).is_ok());
        }
        for method in ["POST", "PUT", "PATCH"] {
            let resp = response(Vec::new(), "application/json");
            let input = ContentInput::from(&resp).with_method(method);
            assert!(
                input.defect().is_none(),
                "{method} non-HTML empty body should not be rejected"
            );
            assert!(input.extract(None).is_ok());
        }
    }

    #[test]
    fn get_empty_and_delete_bot_check_still_fail() {
        let empty_get = response(Vec::new(), "text/html; charset=utf-8");
        assert_eq!(
            ContentInput::from(&empty_get)
                .with_method("GET")
                .defect()
                .map(|e| e.kind),
            Some(FetchErrorKind::Empty)
        );
        let captcha_delete = response(
            b"<html><body><h4>Enter the characters you see below</h4></body></html>".to_vec(),
            "text/html; charset=utf-8",
        );
        assert_eq!(
            ContentInput::from(&captcha_delete)
                .with_method("DELETE")
                .defect()
                .map(|e| e.kind),
            Some(FetchErrorKind::Blocked)
        );
    }
}
