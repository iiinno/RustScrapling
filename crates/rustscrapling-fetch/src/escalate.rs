//! Escalation, content-metric, redirect URL, and challenge-detection helpers
//! split out of `lib.rs` (#187).

use crate::*;

pub(crate) fn tier_name(tier: FetchTier) -> &'static str {
    match tier {
        FetchTier::Auto => "auto",
        FetchTier::Http => "http",
        FetchTier::Browser => "browser",
        FetchTier::Headed => "headed",
    }
}

pub(crate) fn overall_timeout_error(budget: Duration) -> FetchError {
    FetchError::new(
        FetchErrorKind::Timeout,
        format!("fetch did not finish within {}ms", budget.as_millis()),
        "increase --timeout",
    )
    .with_deadline(DEADLINE_OVERALL.to_owned())
}

/// Keep the first failure as the typed answer and describe the later ones.
pub(crate) fn note_failure(
    first: &mut Option<FetchError>,
    later: &mut Vec<String>,
    tier: FetchTier,
    error: FetchError,
) {
    if first.is_none() {
        *first = Some(error);
    } else {
        let tier = serde_json::to_value(tier)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "tier".into());
        later.push(format!(
            "{tier} tier failed ({}): {}",
            error.kind.as_str(),
            error.message
        ));
    }
}

pub(crate) fn attach_warnings(response: &mut FetchResponse) {
    for warning in ContentInput::from(&*response).warnings() {
        if !response.warnings.contains(&warning) {
            response.warnings.push(warning);
        }
    }
}

pub(crate) fn degraded_reason_for(error: &FetchError) -> String {
    match error.kind {
        FetchErrorKind::Timeout => "browser_timeout".into(),
        FetchErrorKind::BrowserUnavailable => "browser_unavailable".into(),
        _ => format!("browser_{}", error.kind.as_str()),
    }
}

pub(crate) fn is_connection_refused(message: &str) -> bool {
    rustscrapling_http::is_connection_refused_message(&message.to_ascii_lowercase())
}

pub(crate) fn is_tls_certificate_error(message: &str) -> bool {
    rustscrapling_http::is_tls_cert_verification_error(&message.to_ascii_lowercase())
}

pub(crate) fn rate_limited_error(
    status: Option<u16>,
    retry_after_s: Option<u64>,
    message: impl Into<String>,
) -> FetchError {
    FetchError::new(
        FetchErrorKind::RateLimited,
        message,
        "Wait for Retry-After or lower request rate",
    )
    .with_optional_status(status)
    .with_retry_after_s(retry_after_s)
}
pub(crate) fn escalatable(error: &FetchError, detect_blocks: bool) -> bool {
    match error.kind {
        FetchErrorKind::Blocked => {
            detect_blocks
                && error.status.is_some()
                && error.waf_vendor.is_none_or(WafVendor::browser_bypassable)
        }
        // DNS failures, TLS certificate verification failures, and connection
        // refused will fail in the browser tier too; return the HTTP error
        // immediately (#124). TLS handshake failures (alert, EOF, reset,
        // fingerprint rejection) remain escalatable so real Chrome TLS can
        // succeed (#151).
        FetchErrorKind::Dns | FetchErrorKind::ConnectionRefused => false,
        FetchErrorKind::Tls | FetchErrorKind::TlsHandshake => {
            !is_tls_certificate_error(&error.message)
        }
        FetchErrorKind::Transport => !is_connection_refused(&error.message),
        FetchErrorKind::Timeout
        | FetchErrorKind::ConnectionReset
        | FetchErrorKind::UnexpectedEof
        | FetchErrorKind::Proxy
        | FetchErrorKind::Browser
        | FetchErrorKind::BrowserUnavailable
        | FetchErrorKind::Empty
        | FetchErrorKind::NeedsRendering
        | FetchErrorKind::RenderFailed
        | FetchErrorKind::DecodeFailed => true,
        _ => false,
    }
}

pub(crate) fn domain(input: &str) -> Result<String, FetchError> {
    let parsed = Url::parse(input).map_err(|_| {
        FetchError::new(
            FetchErrorKind::InvalidRequest,
            "invalid URL",
            "provide an absolute HTTP(S) URL",
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(FetchError::new(
            FetchErrorKind::InvalidRequest,
            "unsupported URL scheme",
            "only HTTP and HTTPS are supported",
        ));
    }
    parsed
        .host_str()
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| {
            FetchError::new(
                FetchErrorKind::InvalidRequest,
                "missing hostname",
                "provide a URL hostname",
            )
        })
}

/// Maximum client-side (`<meta http-equiv="refresh">` / trivial JS redirect)
/// hops followed directly on the HTTP tier.
pub(crate) const MAX_CLIENT_REDIRECT_HOPS: usize = 3;

/// Minimum visible text an HTML page must carry before the HTTP tier is
/// trusted. A JavaScript shell or an unrecognised interstitial renders far
/// less, so the browser is tried; if the browser also finds little, the HTTP
/// response is still returned rather than turning a usable page into an error.
pub(crate) const MIN_USEFUL_TEXT: usize = content::MIN_USEFUL_TEXT_LATIN;

pub(crate) fn strip_fragment(url: &Url) -> String {
    let mut normalized = url.clone();
    normalized.set_fragment(None);
    normalized.into()
}

pub(crate) fn normalize_redirect_url(raw: &str) -> Option<String> {
    Url::parse(raw).ok().map(|u| strip_fragment(&u))
}

/// What a replay with a WAF clearance gave (D-049, #130).
pub(crate) enum Replay {
    /// The page, to return as it is.
    Page(Box<FetchResponse>),
    /// Not the page; plain HTTP would not get it either.
    NeedsBrowser { cloudflare: bool },
}

/// A replayed page that runs scripts and reads less than its calibrated useful
/// threshold, or less than the browser read on this same page when that was
/// shorter: rendering filled it, and HTTP cannot stand in for it. The
/// browser's measure is the page's own; another page of the host is judged by
/// the general threshold.
pub(crate) fn thinner_than_rendered(body: &[u8], rendered_text: Option<usize>) -> bool {
    let Some((text, threshold)) = content_metrics(&[], body, "") else {
        return false;
    };
    let needed = rendered_text.map_or(threshold, |rendered| threshold.min(rendered * 9 / 10));
    text < needed && content::has_executable_script(&String::from_utf8_lossy(body))
}

/// Information-weighted content score and calibrated usability threshold for
/// an HTML body, or `None` when the body is not HTML.
///
/// Decodes with declared charset when headers are available so Shift_JIS/EUC-JP
/// Japanese pages are scored accurately alongside UTF-8 pages.
pub(crate) fn content_metrics(
    headers: &[(String, String)],
    body: &[u8],
    url: &str,
) -> Option<(usize, usize)> {
    if content::is_non_html_api_or_markdown(headers) {
        return None;
    }
    let visible = visible_text_len(body)?;
    if visible >= MIN_USEFUL_TEXT * 10 {
        return Some((visible, MIN_USEFUL_TEXT));
    }
    let decoded = ContentInput::new(200, headers, body, FetchTier::Http, url)
        .decode_source()
        .ok();
    let source = decoded
        .as_deref()
        .map(std::borrow::Cow::Borrowed)
        .unwrap_or_else(|| String::from_utf8_lossy(body));
    let (score, threshold) =
        rustscrapling_extract::extract(&source, rustscrapling_extract::ExtractOptions::default())
            .map(|page| {
                let weighted = content::effective_text_score(&page.markdown);
                let score = weighted.max(page.stats.page_chars);
                let threshold = content::useful_text_threshold(&page.markdown);
                (score, threshold)
            })
            .unwrap_or((visible, MIN_USEFUL_TEXT));
    Some((score, threshold))
}

/// Visible text length of an HTML body, or `None` when the body is not HTML and
/// must never be judged by length. Script and style bodies are excluded because
/// a JavaScript shell can carry more code than prose.
/// Text of the page a caller would get: the visible text outside navigation,
/// headers, footers and the document head, as the extractor counts it. A JS
/// app's server HTML can carry enough menu and footer text to pass
/// [`MIN_USEFUL_TEXT`] while its content is still a spinner (note.com: 202
/// visible characters, 13 of them outside the page chrome). `None` for
/// non-HTML bodies. A page with plenty of visible text is not parsed.
pub(crate) fn content_text_len(body: &[u8]) -> Option<usize> {
    content_metrics(&[], body, "").map(|(score, _)| score)
}

pub(crate) fn visible_text_len(body: &[u8]) -> Option<usize> {
    visible_text_len_bounded(body, usize::MAX)
}

pub(crate) fn visible_text_len_bounded(body: &[u8], stop_at: usize) -> Option<usize> {
    // Markup is recognised from the head, but the text is counted over the
    // whole document: news and app pages carry more than 64 KiB of inline CSS,
    // JSON and scripts before the first paragraph, and counting only the head
    // called those pages thin and sent them to the browser.
    let head = &body[..body.len().min(65_536)];
    // Partial documents often omit <html> and <!doctype>, so any tag pair is
    // enough evidence that this is markup rather than JSON or an image.
    let markup = crate::util::contains_ascii_ci(head, b"<html")
        || crate::util::contains_ascii_ci(head, b"<!doctype")
        || crate::util::contains_ascii_ci(head, b"<body")
        || (crate::util::contains_ascii_ci(head, b"<div")
            && crate::util::contains_ascii_ci(head, b"</div"));
    if !markup {
        return None;
    }
    let source = match std::str::from_utf8(body) {
        Ok(s) => std::borrow::Cow::Borrowed(s),
        Err(_) => String::from_utf8_lossy(body),
    };
    let bytes = source.as_bytes();
    const SCRIPT: &[u8] = b"<script";
    const SCRIPT_END: &[u8] = b"</script";
    const STYLE: &[u8] = b"<style";
    const STYLE_END: &[u8] = b"</style";
    let mut count = 0usize;
    let mut skipping: u8 = 0;
    let mut index = 0;
    let mut text_start = 0;
    while index < bytes.len() {
        if skipping == 2 || skipping == 3 {
            // Inside <script> or <style>: jump directly to next '<'
            let Some(rel) = bytes[index..].iter().position(|&b| b == b'<') else {
                break;
            };
            index += rel;
            let rest = &bytes[index..];
            if crate::util::starts_with_ascii_ci(rest, SCRIPT_END) {
                skipping = 0;
                index += SCRIPT_END.len();
                text_start = index;
                continue;
            }
            if crate::util::starts_with_ascii_ci(rest, STYLE_END) {
                skipping = 0;
                index += STYLE_END.len();
                text_start = index;
                continue;
            }
            if crate::util::starts_with_ascii_ci(rest, SCRIPT) {
                skipping = 2;
                index += SCRIPT.len();
                text_start = index;
                continue;
            }
            if crate::util::starts_with_ascii_ci(rest, STYLE) {
                skipping = 3;
                index += STYLE.len();
                text_start = index;
                continue;
            }
            index += 1;
            continue;
        }
        if skipping == 1 {
            // Inside an open tag: jump directly to next '>'
            let Some(rel) = bytes[index..].iter().position(|&b| b == b'>') else {
                break;
            };
            index += rel + 1;
            skipping = 0;
            text_start = index;
            continue;
        }
        // skipping == 0: jump directly to next '<' or '>'
        let Some(rel) = bytes[index..].iter().position(|&b| b == b'<' || b == b'>') else {
            break;
        };
        index += rel;
        let byte = bytes[index];
        if byte == b'>' {
            text_start = index + 1;
            index += 1;
            continue;
        }
        let rest = &bytes[index..];
        if crate::util::starts_with_ascii_ci(rest, SCRIPT) {
            if text_start < index {
                count += content::meaningful_char_count(&source[text_start..index]);
                if count >= stop_at {
                    return Some(count);
                }
            }
            skipping = 2;
            index += SCRIPT.len();
            text_start = index;
            continue;
        }
        if crate::util::starts_with_ascii_ci(rest, SCRIPT_END) {
            index += SCRIPT_END.len();
            text_start = index;
            continue;
        }
        if crate::util::starts_with_ascii_ci(rest, STYLE) {
            if text_start < index {
                count += content::meaningful_char_count(&source[text_start..index]);
                if count >= stop_at {
                    return Some(count);
                }
            }
            skipping = 3;
            index += STYLE.len();
            text_start = index;
            continue;
        }
        if crate::util::starts_with_ascii_ci(rest, STYLE_END) {
            index += STYLE_END.len();
            text_start = index;
            continue;
        }
        if text_start < index {
            count += content::meaningful_char_count(&source[text_start..index]);
            if count >= stop_at {
                return Some(count);
            }
        }
        skipping = 1;
        index += 1;
    }
    if skipping == 0 && text_start < bytes.len() {
        count += content::meaningful_char_count(&source[text_start..]);
    }
    Some(count)
}

/// Whether the response headers or body indicate an anti-bot challenge
/// (Cloudflare challenge, Turnstile, Vercel Security Checkpoint, Akamai Edge,
/// DataDome, PerimeterX, AWS WAF, Incapsula, ScrapingCourse Antibot, Anubis,
/// or CAPTCHA/bot interstitial). Ordinary 200 pages, clean JSON APIs, direct
/// Markdown, and plain non-challenge 403/404 refusals return `false`.
pub fn challenge_detected(headers: &[(String, String)], body: &[u8]) -> bool {
    if headers.iter().any(|(name, value)| {
        let v = value.trim();
        (name.eq_ignore_ascii_case("cf-mitigated") && v.eq_ignore_ascii_case("challenge"))
            || (name.eq_ignore_ascii_case("x-vercel-mitigated")
                && (v.eq_ignore_ascii_case("challenge")
                    || v.eq_ignore_ascii_case("deny")
                    || v.eq_ignore_ascii_case("block")))
            || (name.eq_ignore_ascii_case("x-vercel-challenge-token") && !v.is_empty())
            || (name.eq_ignore_ascii_case("x-amzn-waf-action")
                && (v.eq_ignore_ascii_case("challenge")
                    || v.eq_ignore_ascii_case("captcha")
                    || v.eq_ignore_ascii_case("block")))
            || (name.eq_ignore_ascii_case("x-datadome") && v.eq_ignore_ascii_case("protected"))
    }) {
        return true;
    }
    if content::is_non_html_api_or_markdown(headers) {
        return false;
    }
    if is_challenge(body)
        || crate::waf::classify_waf(200, headers, body).is_some()
        || (has_bot_wall_script_markers(body) && !crate::waf::is_rich_content_html(body))
    {
        return true;
    }
    let prefix = &body[..body.len().min(65_536)];
    match std::str::from_utf8(prefix) {
        Ok(source) => content::is_interstitial(source),
        Err(_) => {
            let source = String::from_utf8_lossy(prefix);
            content::is_interstitial(&source)
        }
    }
}

/// Fast zero-allocation check for non-Cloudflare 200 OK bot-wall script and
/// markup signatures (Anubis proof-of-work, ScrapingCourse Antibot) in the
/// first 32 KiB of `body` (without checking `is_rich_content_html`).
pub(crate) fn has_bot_wall_script_markers(body: &[u8]) -> bool {
    let page = &body[..body.len().min(32 * 1024)];
    // Anubis PoW bot-wall (https://anubis.techaro.lol)
    let is_anubis = crate::util::contains_ascii_ci(page, b"id=\"anubis_challenge\"")
        || crate::util::contains_ascii_ci(page, b"id='anubis_challenge'")
        || crate::util::contains_ascii_ci(page, b"anubis_version")
        || crate::util::contains_ascii_ci(page, b"/.within.website/x/cmd/anubis/")
        || crate::util::contains_ascii_ci(page, b"techaro.lol/anubis")
        || (crate::util::contains_ascii_ci(page, b"anubis")
            && (crate::util::contains_ascii_ci(page, b"making sure you're not a bot")
                || crate::util::contains_ascii_ci(page, b"making sure you are not a bot")
                || crate::util::contains_ascii_ci(page, b"proof-of-work")
                || crate::util::contains_ascii_ci(page, b"why am i seeing this")));
    if is_anubis {
        return true;
    }
    // ScrapingCourse Antibot challenge & generic JS antibot verification walls
    (crate::util::contains_ascii_ci(page, b"scrapingcourse")
        && crate::util::contains_ascii_ci(page, b"antibot"))
        || (crate::util::contains_ascii_ci(page, b"antibot-challenge")
            && (crate::util::contains_ascii_ci(page, b"challenge")
                || crate::util::contains_ascii_ci(page, b"verify")
                || crate::util::contains_ascii_ci(page, b"redirect")
                || crate::util::contains_ascii_ci(page, b"checking")))
        || crate::util::contains_ascii_ci(page, b"please wait while your request is being verified")
}

/// Fast zero-allocation check for Cloudflare / Turnstile challenge markers in
/// the first 16 KiB of `body` (without checking `is_rich_content_html`).
pub(crate) fn has_challenge_markers(body: &[u8]) -> bool {
    let page = &body[..body.len().min(16384)];
    // `/cdn-cgi/challenge-platform/` and `cf-chl-` appear in ordinary pages of
    // Cloudflare-protected sites (Bot Fight Mode's jsd/main.js, an embedded
    // Turnstile form). Only the interstitial's own markers are evidence; the
    // status-based 403/429 check in `blocked()` still covers real refusals.
    (crate::util::contains_ascii_ci(page, b"<title>just a moment")
        && crate::util::contains_ascii_ci(page, b"cloudflare"))
        || (crate::util::contains_ascii_ci(page, b"<title>attention required")
            && crate::util::contains_ascii_ci(page, b"cloudflare"))
        || crate::util::contains_ascii_ci(page, b"checking your browser before accessing")
        || crate::util::contains_ascii_ci(page, b"_cf_chl_opt")
        || (crate::util::contains_ascii_ci(page, b"cf-turnstile")
            && (crate::util::contains_ascii_ci(page, b"just a moment")
                || crate::util::contains_ascii_ci(page, b"verify you are human")
                || crate::util::contains_ascii_ci(
                    page,
                    b"checking if the site connection is secure",
                )))
        || crate::util::contains_ascii_ci(page, b"ctype: 'non-interactive'")
        || crate::util::contains_ascii_ci(page, b"ctype: 'managed'")
        || crate::util::contains_ascii_ci(page, b"ctype: 'interactive'")
}

pub(crate) fn is_challenge(body: &[u8]) -> bool {
    if !has_challenge_markers(body) {
        return false;
    }
    !crate::waf::is_rich_content_html(body)
}
