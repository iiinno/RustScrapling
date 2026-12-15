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

use crate::util::{contains_ascii_ci, starts_with_ascii_ci};
use crate::{is_challenge, FetchError, FetchErrorKind, FetchResponse, FetchTier};
use encoding_rs::{Encoding, UTF_8};
use regex::Regex;
use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use rustscrapling_extract::{
    detect_binary_info, extract, extract_pdf_page, is_pdf, BinaryInfo, ExtractOptions,
    ExtractedPage, PdfError, PdfExtractOptions,
};
use rustscrapling_http::HttpResponse;
use std::borrow::Cow;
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

/// Meaningful-character threshold below which a valid HTML page is flagged
/// with a `"thin_content"` warning (Issue #145).
pub const THIN_CONTENT_WARNING_CHARS: usize = 120;

#[derive(Debug)]
pub struct DecodedContent {
    pub source: String,
    pub extracted: Option<ExtractedPage>,
    /// Populated when the response is a non-text binary (image, archive,
    /// octet-stream) so callers emit empty text + metadata instead of garbled
    /// binary output while preserving raw `--out` saving.
    pub binary: Option<BinaryInfo>,
    pub warnings: Vec<String>,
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
        FetchError::new(kind, message, hint)
            .with_status(self.status)
            .with_optional_final_url((!self.url.is_empty()).then(|| self.url.to_owned()))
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

    /// Returns `true` when the response explicitly declares a native Markdown
    /// `Content-Type` (`text/markdown` or `text/x-markdown`) on a non-browser tier.
    pub fn is_native_markdown(&self) -> bool {
        !self.browser_dom() && rustscrapling_http::is_markdown_content_type(self.content_type())
    }

    /// Returns `true` when native Markdown was served without `ETag` or
    /// `Last-Modified` validators (edge HTML-to-Markdown conversion stripped them).
    pub fn etag_stripped_by_edge(&self) -> bool {
        !self.browser_dom() && rustscrapling_http::is_etag_stripped_by_edge(self.headers)
    }

    /// Parse Cloudflare `Content-Signal` and IETF AIPREF `Content-Usage`
    /// directives from response headers (zero allocations).
    pub fn content_signals(&self) -> rustscrapling_http::ContentSignals {
        rustscrapling_http::parse_content_signals_from_headers(self.headers)
    }

    /// Returns `true` when the response is a direct Markdown payload on a
    /// non-browser tier (`text/markdown`, `text/x-markdown`, or `text/plain`
    /// serving `/llms.txt`, `/llms-full.txt`, `.md`/`.mdx`, or Markdown-formatted
    /// text without an HTML/XML document header).
    pub fn is_direct_markdown(&self) -> bool {
        !self.browser_dom()
            && is_direct_markdown_response(self.status, self.headers, self.body, self.url)
    }

    /// Whether the body is a document this layer parses and judges as HTML.
    ///
    /// Upstream parses every response it builds as HTML (the `Content-Type`
    /// only decides which body it keeps), but the strict decode below is only
    /// meaningful for a document we are about to extract from. A download that
    /// merely happens to sit in the HTML tier's response is not one.
    fn html_document(&self) -> bool {
        if self.is_native_markdown()
            || self.is_direct_markdown()
            || (!self.browser_dom() && is_json_content_type(self.headers))
        {
            return false;
        }
        self.browser_dom()
            || contains_ascii_ci(self.content_type().as_bytes(), b"html")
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

    /// Zero-copy decode when the body is already valid UTF-8, allocating only
    /// when transcoding from a non-UTF-8 charset or replacing invalid bytes.
    pub(crate) fn decode_source_cow(&self) -> Result<Cow<'a, str>, FetchError> {
        if self.browser_dom() {
            return std::str::from_utf8(self.body)
                .map(Cow::Borrowed)
                .map_err(|_| {
                    self.failure(FetchErrorKind::DecodeFailed, "Browser DOM is not UTF-8")
                });
        }
        let (encoding, skip) = self.source_encoding()?;
        let bytes = &self.body[skip..];
        if encoding == UTF_8 {
            if let Ok(text) = std::str::from_utf8(bytes) {
                return Ok(Cow::Borrowed(text));
            }
            if self.html_document() {
                return Err(self.failure(
                    FetchErrorKind::DecodeFailed,
                    "Body does not match its declared charset",
                ));
            }
            return Ok(String::from_utf8_lossy(bytes));
        }
        if let Some(text) = encoding.decode_without_bom_handling_and_without_replacement(bytes) {
            return Ok(text);
        }
        if self.html_document() {
            return Err(self.failure(
                FetchErrorKind::DecodeFailed,
                "Body does not match its declared charset",
            ));
        }
        // Non-document body: upstream keeps the raw bytes and decodes text
        // callers with replacement, so the acquisition still succeeded.
        Ok(encoding.decode_without_bom_handling(bytes).0)
    }

    /// Decode the body for acceptance. A browser DOM must be UTF-8; HTML must
    /// match its declared charset strictly; other bodies keep upstream's
    /// replacement-tolerant decode.
    pub fn decode_source(&self) -> Result<String, FetchError> {
        self.decode_source_cow().map(Cow::into_owned)
    }

    fn is_html(&self, source: &str) -> bool {
        if self.is_native_markdown()
            || self.is_direct_markdown()
            || (!self.browser_dom() && is_json_content_type(self.headers))
        {
            return false;
        }
        self.browser_dom()
            || contains_ascii_ci(self.content_type().as_bytes(), b"html")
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

    /// Non-fatal quality warnings for a response that passed [`Self::defect`].
    pub fn warnings(&self) -> Vec<String> {
        if !(200..300).contains(&self.status) {
            return Vec::new();
        }
        if !self.browser_dom()
            && (is_pdf(Some(self.content_type()), self.body)
                || detect_binary_info(Some(self.content_type()), self.body).is_some())
        {
            return Vec::new();
        }
        let Ok(source) = self.decode_source_cow() else {
            return Vec::new();
        };
        if !self.is_html(&source) {
            return Vec::new();
        }
        let meaningful = content_text_len_bounded(&source, THIN_CONTENT_WARNING_CHARS);
        if meaningful > 0 && meaningful < THIN_CONTENT_WARNING_CHARS {
            vec!["thin_content".into()]
        } else {
            Vec::new()
        }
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
        let need_extracted = pdf_options.is_some();
        let is_raw_2xx_pdf = (200..300).contains(&self.status)
            && !self.browser_dom()
            && self.body.starts_with(b"%PDF-");
        if !is_raw_2xx_pdf {
            if let Some(err) = self.waf_defect() {
                return Err(err);
            }
        }
        if self.status == 429 && !is_challenge(self.body) {
            let retry_after_s = crate::rate_limit::parse_retry_after(self.headers)
                .map(crate::rate_limit::duration_to_retry_after_secs);
            return Err(FetchError::new(
                FetchErrorKind::RateLimited,
                "Source rate-limited the request (HTTP 429)",
                "Wait for Retry-After or lower request rate",
            )
            .with_status(self.status)
            .with_retry_after_s(retry_after_s));
        }
        // `waf_defect()` already evaluated `classify_waf(status, headers, body)`
        // (which is a strict superset of `classify_waf(status, &[], body)` and
        // `is_challenge(body)`), so only bare 403/429 statuses or challenge bodies
        // remain here.
        if !is_raw_2xx_pdf && (self.status == 403 || self.status == 429 || is_challenge(self.body))
        {
            return Err(self.failure(FetchErrorKind::Blocked, "Source refused the request"));
        }
        if !(200..300).contains(&self.status) && self.status != 304 {
            let excerpt = sanitize_error_body_excerpt(self.body, 500);
            return Err(self
                .failure(
                    FetchErrorKind::HttpStatus,
                    "Source returned a non-success status",
                )
                .with_body_excerpt(excerpt));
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
                    warnings: Vec::new(),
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
                        warnings: Vec::new(),
                    });
                }
            }
        } else if !self.browser_dom()
            && (is_pdf(Some(self.content_type()), self.body)
                || detect_binary_info(Some(self.content_type()), self.body).is_some())
        {
            if self.body.is_empty() {
                return Err(self.failure(FetchErrorKind::Empty, "Source has no usable content"));
            }
            // Still reject explicitly declared unsupported `charset=` header
            // values (O(1) header-only check, never scans binary body bytes).
            let _ = self.source_encoding()?;
            return Ok(DecodedContent {
                source: String::new(),
                extracted: None,
                binary: None,
                warnings: Vec::new(),
            });
        }
        let source_cow = self.decode_source_cow()?;
        let source: &str = &source_cow;
        let html = self.is_html(source);
        // Clean structured JSON APIs (e.g., CrossRef `application/json`) and
        // direct Markdown stay on Tier 1 HTTP without HTML interstitial or
        // Akamai body-text scans.
        if !html && (200..300).contains(&self.status) && is_non_html_api_or_markdown(self.headers) {
            if self.allows_empty_body(false) && source.trim().is_empty() {
                return Ok(DecodedContent {
                    source: if need_extracted {
                        source_cow.into_owned()
                    } else {
                        String::new()
                    },
                    extracted: None,
                    binary: None,
                    warnings: Vec::new(),
                });
            }
            if meaningful_char_count(source) == 0 {
                return Err(self.failure(FetchErrorKind::Empty, "Source has no usable content"));
            }
            return Ok(DecodedContent {
                source: if need_extracted {
                    source_cow.into_owned()
                } else {
                    String::new()
                },
                extracted: None,
                binary: None,
                warnings: Vec::new(),
            });
        }
        // Single fused bounded body scan shared by Akamai reference check,
        // interstitial detection, empty-body check, render-error detection,
        // and thin_content warning.
        let (collapsed_text, collapsed_too_long) =
            extract_collapsed_body_text(source, INTERSTITIAL_MAX_TEXT);
        if !is_raw_2xx_pdf
            && crate::waf::is_akamai_error_reference_from_collapsed(
                &collapsed_text,
                collapsed_too_long,
                crate::waf::has_akamai_headers(self.headers),
            )
        {
            return Err(self.waf_error(crate::waf::WafVendor::Akamai));
        }
        // Only re-check `is_challenge` on decoded source when transcoding
        // produced different bytes than `self.body` (e.g. Shift_JIS / UTF-16).
        if matches!(source_cow, Cow::Owned(_)) && is_challenge(source.as_bytes()) {
            return Err(self.failure(FetchErrorKind::Blocked, "Source returned a challenge"));
        }
        if html
            && (is_interstitial_from_collapsed(&collapsed_text, collapsed_too_long)
                || (!collapsed_too_long
                    && crate::escalate::has_bot_wall_script_markers(source.as_bytes())
                    && !crate::waf::is_rich_content_from_collapsed(
                        &source.as_bytes()[..source.len().min(512 * 1024)],
                        &collapsed_text,
                        collapsed_too_long,
                    )))
        {
            return Err(self.failure(
                FetchErrorKind::Blocked,
                "Source returned a bot check instead of the page",
            ));
        }
        if self.allows_empty_body(html) && source.trim().is_empty() {
            return Ok(DecodedContent {
                source: if need_extracted {
                    source_cow.into_owned()
                } else {
                    String::new()
                },
                extracted: None,
                binary: None,
                warnings: Vec::new(),
            });
        }
        if html {
            if collapsed_text.is_empty() && !self.allows_empty_body(html) {
                if let Some(reason) = crate::login_wall::detect_login_wall(self.url, source, 0) {
                    return Err(self.login_wall_error(reason));
                }
                return Err(self.empty_or_renderable(source));
            }
            if let Some(snippet) =
                detect_render_error_from_collapsed(&collapsed_text, collapsed_too_long)
            {
                return Err(FetchError::new(
                    FetchErrorKind::RenderFailed,
                    format!("Rendered page contains a client-side error: {snippet}"),
                    "Retry with another browser engine or inspect page JS errors",
                )
                .with_status(self.status));
            }
            // Fast path for `defect()` (`!need_extracted`): when the page has
            // rich non-chrome visible prose (>= 120 chars outside nav/header/
            // footer/aside/script/style) and no login-wall signal, HTML5
            // readability extraction is guaranteed to succeed with non-empty
            // output and no thin-browser defect.
            if !need_extracted
                && collapsed_too_long
                && !crate::login_wall::is_login_url(self.url)
                && !crate::login_wall::has_password_input_fast(source)
                && has_non_chrome_visible_text(source, MIN_BROWSER_SCRIPTED_TEXT)
            {
                return Ok(DecodedContent {
                    source: String::new(),
                    extracted: None,
                    binary: None,
                    warnings: Vec::new(),
                });
            }
            let page = extract(
                source,
                ExtractOptions {
                    page_url: Some(self.url),
                    query,
                    content_language: self.header("content-language"),
                },
            )
            .map_err(|_| self.failure(FetchErrorKind::DecodeFailed, "HTML extraction failed"))?;
            if let Some(reason) =
                crate::login_wall::detect_login_wall(self.url, source, page.stats.extracted_chars)
            {
                return Err(self.login_wall_error(reason));
            }
            if (page.stats.extracted_chars == 0 || meaningful_char_count(&page.markdown) == 0)
                && !self.allows_empty_body(html)
            {
                return Err(self.failure(FetchErrorKind::Empty, "Source has no usable content"));
            }
            if let Some(err) = self.thin_scripted_browser_defect(source, page.stats.page_chars) {
                return Err(err);
            }
            let warnings = if !need_extracted {
                Vec::new()
            } else if !collapsed_too_long {
                let meaningful = meaningful_char_count(&collapsed_text);
                if meaningful > 0 && meaningful < THIN_CONTENT_WARNING_CHARS {
                    vec!["thin_content".into()]
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
            return Ok(DecodedContent {
                source: if need_extracted {
                    source_cow.into_owned()
                } else {
                    String::new()
                },
                extracted: Some(page),
                binary: None,
                warnings,
            });
        }
        if meaningful_char_count(source) == 0 {
            return Err(self.failure(FetchErrorKind::Empty, "Source has no usable content"));
        }
        Ok(DecodedContent {
            source: if need_extracted {
                source_cow.into_owned()
            } else {
                String::new()
            },
            extracted: None,
            binary: None,
            warnings: Vec::new(),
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
            PdfError::Encrypted => FetchError::new(FetchErrorKind::PdfEncrypted, "PDF is encrypted and cannot be extracted without decryption", "Provide an unencrypted PDF or download the raw bytes directly").with_status(self.status),
            PdfError::ImageOnly { page_count } => FetchError::new(FetchErrorKind::PdfImageOnly, format!(
                    "PDF contains no extractable text ({page_count} page(s); likely scanned or image-only)"
                ), "Run OCR on the PDF or inspect the source document").with_status(self.status),
            PdfError::TooLarge { size, max_bytes } => FetchError::new(FetchErrorKind::BodyTooLarge, format!(
                    "PDF size ({size} bytes) exceeds extraction limit ({max_bytes} bytes)"
                ), "Increase the PDF size cap or download the raw file directly").with_status(self.status),
            PdfError::Invalid(reason) => FetchError::new(FetchErrorKind::UnsupportedContent, format!("PDF extraction failed: {reason}"), "Verify the PDF is valid or inspect the raw response bytes").with_status(self.status),
        }
    }

    fn waf_defect(&self) -> Option<FetchError> {
        let vendor =
            crate::waf::classify_waf_with_url(self.status, self.headers, self.body, self.url)?;
        Some(self.waf_error(vendor))
    }

    fn waf_error(&self, vendor: crate::waf::WafVendor) -> FetchError {
        let hint = if vendor.browser_bypassable() {
            "WAF challenge remained unresolved; escalate to Chrome or verify source access manually"
        } else {
            "WAF blocks are not bypassed automatically; respect source access restrictions"
        };
        FetchError::new(
            FetchErrorKind::Blocked,
            format!("Source refused the request (WAF: {vendor})"),
            hint,
        )
        .with_status(self.status)
        .with_optional_final_url((!self.url.is_empty()).then(|| self.url.to_owned()))
        .with_waf_vendor(vendor)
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

/// Returns `true` when the `Content-Type` header declares a JSON payload
/// (`application/json`, `text/json`, or any `*+json` media type such as
/// `application/vnd.api+json` or `application/ld+json`).
pub(crate) fn is_json_content_type(headers: &[(String, String)]) -> bool {
    let Some((_, value)) = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
    else {
        return false;
    };
    let media_type = value.split(';').next().unwrap_or_default().trim();
    media_type.eq_ignore_ascii_case("application/json")
        || media_type.eq_ignore_ascii_case("text/json")
        || crate::util::ends_with_ascii_ci(media_type.as_bytes(), b"+json")
}

/// Returns `true` when response headers declare a structured JSON API or
/// native Markdown media type that should stay on Tier 1 HTTP without HTML
/// interstitial/thinness heuristics.
pub(crate) fn is_non_html_api_or_markdown(headers: &[(String, String)]) -> bool {
    is_json_content_type(headers) || rustscrapling_http::has_markdown_content_type(headers)
}

/// Returns `true` when an HTTP 2xx response delivers direct Markdown without
/// requiring HTML parsing or browser escalation:
/// - Explicit `Content-Type: text/markdown` or `text/x-markdown`, OR
/// - `Content-Type: text/plain` serving `/llms.txt`, `/llms-full.txt`, a `.md` /
///   `.mdx` path, or a Markdown-structured plain-text body (not starting with
///   HTML/XML document tags).
pub fn is_direct_markdown_response(
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
    url: &str,
) -> bool {
    if !(200..300).contains(&status) || body.is_empty() {
        return false;
    }
    let content_type = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.as_str())
        .unwrap_or_default();
    if rustscrapling_http::is_markdown_content_type(content_type) {
        return true;
    }
    let media_type = content_type.split(';').next().unwrap_or_default().trim();
    if !media_type.eq_ignore_ascii_case("text/plain") {
        return false;
    }
    if rustscrapling_http::llms_txt_source_for_url(url).is_some() {
        return rustscrapling_http::is_usable_llms_txt(status, headers, body);
    }
    if looks_html_or_xml_prefix(body) {
        return false;
    }
    if url_path_is_markdown(url) {
        return body.iter().any(|b| !b.is_ascii_whitespace());
    }
    looks_like_markdown(body)
}

fn looks_html_or_xml_prefix(body: &[u8]) -> bool {
    let mut slice = body;
    while let Some(rest) = slice.strip_prefix(b"\xEF\xBB\xBF") {
        slice = rest;
    }
    let start = slice
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(slice.len());
    let trimmed = &slice[start..];
    starts_with_ascii_ci(trimmed, b"<!doctype")
        || starts_with_ascii_ci(trimmed, b"<html")
        || starts_with_ascii_ci(trimmed, b"<head")
        || starts_with_ascii_ci(trimmed, b"<body")
        || starts_with_ascii_ci(trimmed, b"<?xml")
}

fn url_path_is_markdown(url: &str) -> bool {
    let without_frag = url.split('#').next().unwrap_or(url);
    let path = without_frag.split('?').next().unwrap_or(without_frag);
    path.len() >= 3
        && (path[path.len() - 3..].eq_ignore_ascii_case(".md")
            || (path.len() >= 4 && path[path.len() - 4..].eq_ignore_ascii_case(".mdx")))
}

/// Fast bounded check over the first 4 KiB for unambiguous Markdown structure
/// (ATX heading `# `, YAML frontmatter `---\n`, or markdown link/fence cues).
fn looks_like_markdown(body: &[u8]) -> bool {
    let mut slice = &body[..body.len().min(4096)];
    while let Some(rest) = slice.strip_prefix(b"\xEF\xBB\xBF") {
        slice = rest;
    }
    let Ok(text) = std::str::from_utf8(slice) else {
        return false;
    };
    let trimmed = text.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('{') || trimmed.starts_with('[') {
        return false;
    }
    let mut has_heading = false;
    let mut has_fence = false;
    let mut has_md_link = false;
    let mut list_lines = 0usize;
    if trimmed.starts_with("---\n") || trimmed.starts_with("---\r\n") {
        if let Some(rest) = trimmed.get(4..) {
            if rest.contains("\n---") {
                return true;
            }
        }
    }
    for line in trimmed.lines().take(64) {
        let l = line.trim_start();
        if l.starts_with("# ") || l.starts_with("## ") || l.starts_with("### ") {
            has_heading = true;
            break;
        }
        if l.starts_with("```") {
            has_fence = true;
        }
        if (l.starts_with("- ") || l.starts_with("* ")) && l.len() > 4 {
            list_lines += 1;
        }
        if !has_md_link && l.contains("](") && (l.contains("http://") || l.contains("https://")) {
            has_md_link = true;
        }
    }
    has_heading
        || (has_fence && (has_md_link || list_lines >= 2))
        || (has_md_link && list_lines >= 2)
}

fn looks_html(body: &[u8]) -> bool {
    let prefix = &body[..body.len().min(256)];
    let start = prefix
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(prefix.len());
    let trimmed = &prefix[start..];
    starts_with_ascii_ci(trimmed, b"<!doctype html") || starts_with_ascii_ci(trimmed, b"<html")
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
    if !contains_ascii_ci(source.as_bytes(), b"<script") {
        return false;
    }
    let Ok(dom) = parse_html(source, &Html5Options::default()) else {
        return false;
    };
    dom.descendants_or_self(dom.root).into_iter().any(|id| {
        if dom.node(id).tag != "script" {
            return false;
        }
        let kind = dom.attr(id, "type").unwrap_or("").trim();
        kind.is_empty()
            || kind.eq_ignore_ascii_case("module")
            || kind.eq_ignore_ascii_case("text/javascript")
            || kind.eq_ignore_ascii_case("application/javascript")
    })
}

/// Whether a character is whitespace or a zero-width/invisible formatting
/// character that must not count as usable page content (Issue #145).
pub(crate) fn is_ignorable_char(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{feff}' | '\u{2060}' | '\u{180e}'
        )
}

/// Number of meaningful (non-whitespace, non-zero-width) characters in `s`.
pub(crate) fn meaningful_char_count(s: &str) -> usize {
    s.chars().filter(|&ch| !is_ignorable_char(ch)).count()
}

/// Bounded visible text length of an HTML source, ignoring document metadata,
/// whitespace, and zero-width characters, stopping once `limit` meaningful
/// characters have been counted.
pub(crate) fn content_text_len_bounded(source: &str, limit: usize) -> usize {
    let mut count = 0usize;
    walk_text_slices(source, |slice| {
        for ch in slice.chars() {
            if !is_ignorable_char(ch) {
                count += 1;
                if count >= limit {
                    return false;
                }
            }
        }
        true
    });
    count
}

/// Fast zero-allocation check for whether `source` contains at least `min_chars`
/// meaningful visible characters outside `<head>`, `<script>`, `<style>`,
/// `<title>`, `<nav>`, `<header>`, `<footer>`, `<aside>`, `<noscript>`,
/// `<template>`, and HTML comments.
fn has_non_chrome_visible_text(source: &str, min_chars: usize) -> bool {
    let bytes = source.as_bytes();
    let mut index = 0usize;
    let mut count = 0usize;
    while index < bytes.len() {
        let Some(rel) = bytes[index..].iter().position(|&b| b == b'<') else {
            for ch in source[index..].chars() {
                if !is_ignorable_char(ch) {
                    count += 1;
                    if count >= min_chars {
                        return true;
                    }
                }
            }
            return false;
        };
        let tag_pos = index + rel;
        if index < tag_pos {
            for ch in source[index..tag_pos].chars() {
                if !is_ignorable_char(ch) {
                    count += 1;
                    if count >= min_chars {
                        return true;
                    }
                }
            }
        }
        let rest = &bytes[tag_pos..];
        let advance = if rest.starts_with(b"<!--") {
            skip_past(rest, b"-->")
        } else if starts_tag(rest, b"<script") {
            skip_element(rest, b"</script")
        } else if starts_tag(rest, b"<style") {
            skip_element(rest, b"</style")
        } else if starts_tag(rest, b"<head") {
            skip_head(rest)
        } else if starts_tag(rest, b"<title") {
            skip_element(rest, b"</title")
        } else if starts_tag(rest, b"<nav") {
            skip_element(rest, b"</nav")
        } else if starts_tag(rest, b"<header") {
            skip_element(rest, b"</header")
        } else if starts_tag(rest, b"<footer") {
            skip_element(rest, b"</footer")
        } else if starts_tag(rest, b"<aside") {
            skip_element(rest, b"</aside")
        } else if starts_tag(rest, b"<noscript") {
            skip_element(rest, b"</noscript")
        } else if starts_tag(rest, b"<template") {
            skip_element(rest, b"</template")
        } else {
            skip_tag(rest)
        };
        index = tag_pos + advance;
    }
    false
}

/// Feeds contiguous UTF-8 text slices outside comments, `<head>`, `<script>`,
/// `<style>`, `<title>` and tags to `visit`, until it returns `false`.
fn walk_text_slices<'a>(source: &'a str, mut visit: impl FnMut(&'a str) -> bool) {
    let bytes = source.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        let Some(rel) = bytes[index..].iter().position(|&b| b == b'<') else {
            let _ = visit(&source[index..]);
            return;
        };
        let tag_pos = index + rel;
        if index < tag_pos && !visit(&source[index..tag_pos]) {
            return;
        }
        let rest = &bytes[tag_pos..];
        let (advance, separator) = if rest.starts_with(b"<!--") {
            (skip_past(rest, b"-->"), false)
        } else if starts_tag(rest, b"<script") {
            (skip_element(rest, b"</script"), false)
        } else if starts_tag(rest, b"<style") {
            (skip_element(rest, b"</style"), false)
        } else if starts_tag(rest, b"<head") {
            (skip_head(rest), false)
        } else if starts_tag(rest, b"<title") {
            (skip_element(rest, b"</title"), false)
        } else {
            (skip_tag(rest), true)
        };
        if separator && !visit(" ") {
            return;
        }
        index = tag_pos + advance;
    }
}

/// Extract collapsed visible body text (stripping zero-width chars and
/// collapsing whitespace to single spaces), bounded by `max_chars`.
/// Returns `(text, truncated_because_too_long)`.
pub(crate) fn extract_collapsed_body_text(source: &str, max_chars: usize) -> (String, bool) {
    let mut out = String::with_capacity(max_chars.min(512));
    let mut chars = 0usize;
    let mut too_long = false;
    walk_text_slices(source, |slice| {
        for ch in slice.chars() {
            if matches!(
                ch,
                '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{feff}' | '\u{2060}' | '\u{180e}'
            ) {
                continue;
            }
            if ch.is_whitespace() {
                if !out.is_empty() && !out.ends_with(' ') {
                    if chars >= max_chars {
                        too_long = true;
                        return false;
                    }
                    out.push(' ');
                    chars += 1;
                }
                continue;
            }
            if chars >= max_chars {
                too_long = true;
                return false;
            }
            out.push(ch);
            chars += 1;
        }
        true
    });
    if out.ends_with(' ') {
        out.pop();
    }
    (out, too_long)
}

/// Maximum collapsed body text length considered a thin/error-only client-side
/// error screen. Full technical articles that happen to discuss JS exceptions
/// exceed this bound and are not flagged.
const RENDER_ERROR_MAX_TEXT: usize = 1_500;

const JS_EXCEPTION_MARKERS: &[&str] = &[
    "TypeError",
    "ReferenceError",
    "SyntaxError",
    "RangeError",
    "ChunkLoadError",
];

const APP_ERROR_PHRASES: &[&str] = &[
    "unhandled runtime error",
    "application error",
    "something went wrong",
    "a client-side exception has occurred",
    "an unexpected error has occurred",
];

/// Detect client-side app error screens / uncaught JS exceptions when the
/// rendered body is thin/error-only, returning a concise snippet for the error.
fn detect_render_error_from_collapsed(text: &str, too_long: bool) -> Option<String> {
    if too_long || text.is_empty() || text.chars().count() > RENDER_ERROR_MAX_TEXT {
        return None;
    }
    let exception_pos = JS_EXCEPTION_MARKERS.iter().find_map(|marker| {
        text.match_indices(marker).find_map(|(pos, _)| {
            let boundary_before = pos == 0
                || !text[..pos]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_alphanumeric);
            boundary_before.then_some(pos)
        })
    });
    let match_pos = exception_pos.or_else(|| {
        let bytes = text.as_bytes();
        APP_ERROR_PHRASES
            .iter()
            .find_map(|phrase| crate::util::find_ascii_ci(bytes, phrase.as_bytes()))
    })?;
    if text.chars().count() <= 220 {
        return Some(text.to_owned());
    }
    let start = if text.is_char_boundary(match_pos) {
        match_pos
    } else {
        0
    };
    Some(
        text[start..]
            .chars()
            .take(220)
            .collect::<String>()
            .trim()
            .to_owned(),
    )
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
    "we're verifying your browser",
    "we are verifying your browser",
    "please wait while your request is being verified",
    "making sure you're not a bot",
    "making sure you are not a bot",
    "antibot challenge",
    "protected by anubis",
    "checking if the site connection is secure",
    "下に表示されている文字を入力してください",
    "ロボットではないことを確認する必要があります",
    "ショッピングを続けるには、下のボタンをクリックしてください",
];

pub fn is_interstitial(source: &str) -> bool {
    let (text, too_long) = extract_collapsed_body_text(source, INTERSTITIAL_MAX_TEXT);
    is_interstitial_from_collapsed(&text, too_long)
}

fn is_interstitial_from_collapsed(text: &str, too_long: bool) -> bool {
    if too_long || text.is_empty() {
        return false;
    }
    let mut normalized = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if bytes[i..].starts_with(b"&#39;") {
                normalized.push('\'');
                i += 5;
                continue;
            }
            if starts_with_ascii_ci(&bytes[i..], b"&apos;") {
                normalized.push('\'');
                i += 6;
                continue;
            }
        }
        if bytes[i] == 0xE2 && i + 2 < bytes.len() && bytes[i + 1] == 0x80 && bytes[i + 2] == 0x99 {
            normalized.push('\'');
            i += 3;
            continue;
        }
        let b = bytes[i];
        if b.is_ascii() {
            normalized.push(b.to_ascii_lowercase() as char);
            i += 1;
        } else {
            let ch = text[i..].chars().next().unwrap();
            normalized.push(ch);
            i += ch.len_utf8();
        }
    }
    INTERSTITIAL_PROMPTS
        .iter()
        .any(|prompt| normalized.contains(prompt))
}

/// Whether `bytes` begins with the tag `name` rather than a longer tag such as
/// `<header>` for `<head`.
#[inline]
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
    if needle.is_empty() {
        return 0;
    }
    let first = needle[0];
    let mut index = 0usize;
    while index + needle.len() <= bytes.len() {
        let Some(rel) = bytes[index..bytes.len() - needle.len() + 1]
            .iter()
            .position(|&b| b == first)
        else {
            break;
        };
        index += rel;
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
        let Some(rel) = bytes[index..].iter().position(|&b| b == b'<') else {
            break;
        };
        index += rel;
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
        let Some(rel) = bytes[index..bytes.len() - close.len() + 1]
            .iter()
            .position(|&b| b == b'<')
        else {
            break;
        };
        index += rel;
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
    while index < bytes.len() {
        let Some(rel) = bytes[index..]
            .iter()
            .position(|&b| b == b'>' || b == b'"' || b == b'\'')
        else {
            break;
        };
        index += rel;
        let byte = bytes[index];
        if byte == b'>' {
            return index + 1;
        }
        // Inside quoted attribute value: jump directly to matching closing quote.
        let quote = byte;
        index += 1;
        let Some(qrel) = bytes[index..].iter().position(|&b| b == quote) else {
            return bytes.len();
        };
        index += qrel + 1;
    }
    bytes.len()
}

/// Minimum effective text score required before an HTTP HTML page is trusted
/// without browser escalation for Latin-script pages.
pub(crate) const MIN_USEFUL_TEXT_LATIN: usize = 200;

/// Minimum extracted main text for a scripted browser-rendered page (#98).
const MIN_BROWSER_SCRIPTED_TEXT: usize = 120;

impl<'a> ContentInput<'a> {
    /// A scripted page that was already rendered by a browser but still
    /// shows an unrendered loading shell under [`MIN_BROWSER_SCRIPTED_TEXT`]
    /// characters is a typed `thin` failure rather than a fake success (#98).
    fn thin_scripted_browser_defect(&self, source: &str, page_chars: usize) -> Option<FetchError> {
        if !(self.browser_dom()
            && page_chars < MIN_BROWSER_SCRIPTED_TEXT
            && has_executable_script(source))
        {
            return None;
        }
        if is_unrendered_loading_shell(source)
            || (page_chars < 60 && is_empty_script_placeholder_shell(source))
        {
            Some(self.failure(
                FetchErrorKind::ThinContent,
                "Browser rendered page remained too thin after waiting for scripts",
            ))
        } else {
            None
        }
    }
}

/// Whether `source` contains an empty placeholder/mount container (`<div>` /
/// `<main>` / `<section>` / `<ul>` / `<ol>` with no inner text) paired with a
/// non-trivial inline `<script>` (>= 256 bytes) that has not populated it yet (#220).
fn is_empty_script_placeholder_shell(source: &str) -> bool {
    let lower = source.to_ascii_lowercase();
    let mut script_bytes = 0usize;
    let mut rest = lower.as_str();
    while let Some(start) = rest.find("<script") {
        let after_tag = &rest[start + 7..];
        let Some(open_end) = after_tag.find('>') else {
            break;
        };
        let body_start = &after_tag[open_end + 1..];
        let Some(close) = body_start.find("</script") else {
            break;
        };
        script_bytes = script_bytes.saturating_add(body_start[..close].trim().len());
        if script_bytes >= 256 {
            break;
        }
        rest = &body_start[close + 8..];
    }
    if script_bytes < 256 {
        return false;
    }
    let body = match lower.find("<body") {
        Some(idx) => &lower[idx..],
        None => &lower,
    };
    for tag in ["div", "main", "section", "ul", "ol"] {
        let open_pat = format!("<{tag}");
        let close_pat = format!("</{tag}>");
        let mut cursor = body;
        while let Some(pos) = cursor.find(&open_pat) {
            let after_name = &cursor[pos + open_pat.len()..];
            if !after_name
                .as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_whitespace())
            {
                cursor = after_name;
                continue;
            }
            let Some(gt) = after_name.find('>') else {
                break;
            };
            let attrs = &after_name[..gt];
            let inner = &after_name[gt + 1..];
            let is_mount = attrs.contains("placeholder")
                || attrs.contains("id=\"root\"")
                || attrs.contains("id='root'")
                || attrs.contains("id=\"app\"")
                || attrs.contains("id='app'")
                || attrs.contains("id=\"__next\"")
                || attrs.contains("id=\"__nuxt\"");
            if is_mount && inner.trim_start().starts_with(&close_pat) {
                return true;
            }
            cursor = inner;
        }
    }
    false
}

/// Whether `body` (already lowercased) contains a generic `loading <label>...`
/// placeholder phrase without matching site-specific literals.
fn has_loading_ellipsis(body: &str) -> bool {
    let mut rest = body;
    while let Some(pos) = rest.find("loading") {
        let after = &rest[pos + "loading".len()..];
        let trimmed = after.trim_start_matches(' ');
        if trimmed.starts_with("...") || trimmed.starts_with('\u{2026}') {
            return true;
        }
        // Generic `loading <short noun phrase>...` (up to 24 ASCII letters/spaces).
        let mut word_len = 0usize;
        for ch in trimmed.chars() {
            if (ch.is_ascii_alphabetic() || ch == ' ') && word_len < 24 {
                word_len += ch.len_utf8();
            } else {
                break;
            }
        }
        if word_len > 0 {
            let tail = &trimmed[word_len..];
            if tail.starts_with("...") || tail.starts_with('\u{2026}') {
                return true;
            }
        }
        rest = after;
    }
    false
}

/// Whether a thin browser-rendered HTML document still carries an unrendered
/// loading placeholder, spinner, or busy indicator (#98).
fn is_unrendered_loading_shell(source: &str) -> bool {
    let lower = source.to_ascii_lowercase();
    let has_loading_attr = lower.contains("aria-busy=\"true\"")
        || lower.contains("aria-busy='true'")
        || lower.contains("role=\"progressbar\"")
        || lower.contains("role='progressbar'")
        || lower.contains("class=\"spinner\"")
        || lower.contains("class=\"loading\"")
        || lower.contains("class=\"skeleton\"");
    if has_loading_attr {
        return true;
    }
    let body = match lower.find("<body") {
        Some(idx) => &lower[idx..],
        None => &lower,
    };
    has_loading_ellipsis(body)
        || [
            "loading the application",
            "now loading",
            "please wait",
            "読み込み中",
            "読込中",
        ]
        .iter()
        .any(|marker| body.contains(marker))
}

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
pub fn detect_client_redirect(
    headers: &[(String, String)],
    body: &[u8],
    url: &str,
) -> Option<String> {
    let input = ContentInput::new(200, headers, body, FetchTier::Http, url);
    if !input.html_document() {
        return None;
    }
    let source = input.decode_source_cow().ok()?;
    // Only follow client-side redirects on stub pages without substantive body
    // text. Checking the bounded body text first short-circuits large clean
    // articles after ~256 visible chars without scanning the entire document.
    let (body_text, has_real_body) = extract_collapsed_body_text(&source, 256);
    if has_real_body || effective_text_score(&body_text) > CLIENT_REDIRECT_MAX_BODY_SCORE {
        return None;
    }
    let bytes = source.as_bytes();
    let has_refresh = contains_ascii_ci(bytes, b"refresh");
    let has_location = contains_ascii_ci(bytes, b"location");
    if !has_refresh && !has_location {
        return None;
    }
    if is_interstitial_from_collapsed(&body_text, has_real_body) {
        return None;
    }

    scan_client_redirect_fast(&source, has_refresh, has_location)
}

/// Zero-DOM single-pass scanner for `<meta http-equiv="refresh">` (outside
/// `<noscript>` and HTML comments) and single trivial inline `<script>`
/// redirects (only when no external `<script src="...">` bundles exist).
fn scan_client_redirect_fast(
    source: &str,
    check_refresh: bool,
    check_location: bool,
) -> Option<String> {
    let bytes = source.as_bytes();
    let mut pos = 0usize;
    let mut noscript_depth = 0usize;
    let mut has_external_script = false;
    let mut inline_script_count = 0usize;
    let mut single_inline_script: Option<&str> = None;

    while pos < bytes.len() {
        let Some(rel) = bytes[pos..].iter().position(|&b| b == b'<') else {
            break;
        };
        pos += rel;
        let rest = &bytes[pos..];

        // Skip HTML comments `<!-- ... -->`.
        if rest.starts_with(b"<!--") {
            if let Some(end_rel) = rest[4..].windows(3).position(|w| w == b"-->") {
                pos += 4 + end_rel + 3;
                continue;
            }
            break;
        }

        // Track `<noscript>` / `</noscript>` nesting.
        if starts_with_ascii_ci(rest, b"<noscript")
            && rest
                .get(9)
                .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
        {
            if let Some(gt) = find_html_tag_close(&rest[9..]) {
                if !source[pos + 9..pos + 9 + gt].trim_end().ends_with('/') {
                    noscript_depth += 1;
                }
                pos += 9 + gt + 1;
                continue;
            }
            break;
        }
        if starts_with_ascii_ci(rest, b"</noscript")
            && rest
                .get(10)
                .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>')
        {
            noscript_depth = noscript_depth.saturating_sub(1);
            if let Some(gt) = bytes[pos + 10..].iter().position(|&b| b == b'>') {
                pos += 10 + gt + 1;
                continue;
            }
            break;
        }

        // 1. `<meta http-equiv="refresh" content="...">` outside `<noscript>`.
        if check_refresh
            && noscript_depth == 0
            && starts_with_ascii_ci(rest, b"<meta")
            && rest
                .get(5)
                .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
        {
            let Some(gt) = find_html_tag_close(&rest[5..]) else {
                break;
            };
            let attrs = &source[pos + 5..pos + 5 + gt];
            let mut is_refresh = false;
            let mut content_val: Option<&str> = None;
            parse_tag_attrs(attrs, |name, val| {
                if name.eq_ignore_ascii_case("http-equiv") {
                    if val.is_some_and(|v| v.trim().eq_ignore_ascii_case("refresh")) {
                        is_refresh = true;
                    }
                } else if name.eq_ignore_ascii_case("content") {
                    content_val = val;
                }
            });
            if is_refresh {
                if let Some(raw_content) = content_val {
                    let decoded = decode_basic_html_entities(raw_content);
                    if let Some(target) = parse_meta_refresh(&decoded) {
                        return Some(target);
                    }
                }
            }
            pos += 5 + gt + 1;
            continue;
        }

        // 2. `<script ...>...</script>` (only needed when `check_location`).
        if starts_with_ascii_ci(rest, b"<script")
            && rest
                .get(7)
                .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
        {
            let Some(gt) = find_html_tag_close(&rest[7..]) else {
                break;
            };
            let attrs = &source[pos + 7..pos + 7 + gt];
            let content_start = pos + 7 + gt + 1;
            let self_closing = attrs.trim_end().ends_with('/');

            let mut script_type: Option<&str> = None;
            let mut has_src = false;
            parse_tag_attrs(attrs, |name, val| {
                if name.eq_ignore_ascii_case("type") {
                    script_type = val;
                } else if name.eq_ignore_ascii_case("src")
                    && val.is_some_and(|v| !v.trim().is_empty())
                {
                    has_src = true;
                }
            });

            let body = if self_closing {
                pos = content_start;
                ""
            } else if let Some(close_rel) =
                crate::util::find_ascii_ci(&bytes[content_start..], b"</script")
            {
                let script_body = &source[content_start..content_start + close_rel];
                let after_close = content_start + close_rel + 8;
                pos = bytes[after_close..]
                    .iter()
                    .position(|&b| b == b'>')
                    .map_or(bytes.len(), |gt_rel| after_close + gt_rel + 1);
                script_body
            } else {
                pos = bytes.len();
                &source[content_start..]
            };

            if check_location {
                let kind = script_type.unwrap_or("").trim();
                let executable = kind.is_empty()
                    || kind.eq_ignore_ascii_case("module")
                    || kind.eq_ignore_ascii_case("text/javascript")
                    || kind.eq_ignore_ascii_case("application/javascript");
                if executable {
                    if has_src {
                        has_external_script = true;
                    } else {
                        let trimmed = body.trim();
                        if !trimmed.is_empty() {
                            inline_script_count += 1;
                            if inline_script_count == 1 {
                                single_inline_script = Some(trimmed);
                            }
                        }
                    }
                }
            }
            continue;
        }

        pos += 1;
    }

    if check_location && !has_external_script && inline_script_count == 1 {
        if let Some(script) = single_inline_script {
            return parse_trivial_js_redirect(script);
        }
    }
    None
}

fn find_html_tag_close(bytes: &[u8]) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (i, &b) in bytes.iter().enumerate() {
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            return Some(i);
        }
    }
    None
}

fn parse_tag_attrs<'a>(attrs: &'a str, mut on_attr: impl FnMut(&'a str, Option<&'a str>)) {
    let bytes = attrs.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
            && bytes[i] != b'>'
        {
            i += 1;
        }
        let name = &attrs[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let val = if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let val_start = i;
                while i < bytes.len() && bytes[i] != q {
                    i += 1;
                }
                let v = &attrs[val_start..i];
                if i < bytes.len() {
                    i += 1;
                }
                Some(v)
            } else {
                let val_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                Some(&attrs[val_start..i])
            }
        } else {
            None
        };
        if !name.is_empty() {
            on_attr(name, val);
        }
    }
}

fn decode_basic_html_entities(input: &str) -> Cow<'_, str> {
    if !input.contains('&') {
        return Cow::Borrowed(input);
    }
    Cow::Owned(
        input
            .replace("&amp;", "&")
            .replace("&#38;", "&")
            .replace("&#x26;", "&")
            .replace("&#X26;", "&")
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
            .replace("&#x27;", "'"),
    )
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
/// - `setTimeout(function() { location.replace("/real-page"); }, 0);` (delay `<= 5000ms`)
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
    // Unwrap a single trivial IIFE or bounded `setTimeout(..., <= 5000)` if present.
    body = unwrap_trivial_iife(body).trim();
    body = unwrap_trivial_set_timeout(body).trim();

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

fn unwrap_trivial_set_timeout(body: &str) -> &str {
    if !contains_ascii_ci(body.as_bytes(), b"settimeout") {
        return body;
    }
    static SET_TIMEOUT_RE: OnceLock<Regex> = OnceLock::new();
    let re = SET_TIMEOUT_RE.get_or_init(|| {
        Regex::new(
            r"(?s)^(?:(?:window|self)\.)?setTimeout\s*\(\s*(?:function\s*\(\s*\)|\(\s*\)\s*=>)\s*\{(.*)\}\s*(?:,\s*(\d+)\s*)?\)\s*;?$",
        )
        .expect("valid setTimeout regex")
    });
    if let Some(caps) = re.captures(body) {
        let delay_ok = caps
            .get(2)
            .is_none_or(|m| m.as_str().parse::<u64>().is_ok_and(|ms| ms <= 5_000));
        if delay_ok {
            if let Some(inner) = caps.get(1) {
                return inner.as_str();
            }
        }
    }
    body
}

fn unwrap_trivial_iife(body: &str) -> &str {
    if !body.starts_with('(') {
        return body;
    }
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
fn strip_js_comments(input: &str) -> Cow<'_, str> {
    if !input.contains("//") && !input.contains("/*") {
        return Cow::Borrowed(input);
    }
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
    Cow::Owned(out)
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

/// Strip HTML tags (plus `<script>`, `<style>`, `<noscript>`, `<svg>`, and
/// HTML comment bodies) and collapse whitespace from a non-2xx error body into a
/// compact plain-text excerpt so AI agents can read 404/410 migration hints
/// without falling back to external HTTP tools.
fn sanitize_error_body_excerpt(body: &[u8], max_chars: usize) -> Option<String> {
    if body.is_empty() || max_chars == 0 {
        return None;
    }
    let slice = &body[..body.len().min(32 * 1024)];
    let raw = String::from_utf8_lossy(slice);
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(max_chars.min(len));
    let mut prev_ws = true;
    let mut chars_written = 0usize;
    let mut i = 0usize;
    let mut skip_until: Option<&'static [u8]> = None;

    while i < len && chars_written < max_chars {
        if let Some(end_marker) = skip_until {
            if bytes[i..].len() >= end_marker.len()
                && bytes[i..i + end_marker.len()].eq_ignore_ascii_case(end_marker)
            {
                i += end_marker.len();
                if end_marker.starts_with(b"</") {
                    while i < len && bytes[i] != b'>' {
                        i += 1;
                    }
                    if i < len {
                        i += 1;
                    }
                }
                skip_until = None;
            } else {
                i += 1;
            }
            continue;
        }

        if bytes[i] == b'<' {
            if bytes[i..].starts_with(b"<!--") {
                i += 4;
                skip_until = Some(b"-->");
                continue;
            }
            let rest = &bytes[i + 1..];
            let mut matched_block: Option<&'static [u8]> = None;
            for (tag, close) in [
                (b"script" as &[u8], b"</script" as &[u8]),
                (b"style", b"</style"),
                (b"noscript", b"</noscript"),
                (b"svg", b"</svg"),
            ] {
                if rest.len() >= tag.len()
                    && rest[..tag.len()].eq_ignore_ascii_case(tag)
                    && rest
                        .get(tag.len())
                        .is_none_or(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
                {
                    matched_block = Some(close);
                    break;
                }
            }
            // Advance past the opening tag.
            while i < len && bytes[i] != b'>' {
                i += 1;
            }
            let self_closing = i > 0 && bytes[i - 1] == b'/';
            if i < len {
                i += 1;
            }
            if !self_closing {
                skip_until = matched_block;
            }
            if !prev_ws && chars_written < max_chars {
                out.push(' ');
                prev_ws = true;
                chars_written += 1;
            }
            continue;
        }

        let Some(ch) = raw[i..].chars().next() else {
            break;
        };
        i += ch.len_utf8();
        if ch.is_control() && !ch.is_whitespace() {
            continue;
        }
        if ch.is_whitespace() {
            if !prev_ws && chars_written < max_chars {
                out.push(' ');
                prev_ws = true;
                chars_written += 1;
            }
        } else {
            out.push(ch);
            prev_ws = false;
            chars_written += 1;
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

#[cfg(test)]
mod tests;
