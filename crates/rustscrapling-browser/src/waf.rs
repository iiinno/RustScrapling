//! Per-vendor WAF challenge wait and verification strategies for Chrome (#129).
//!
//! Extends Chrome challenge handling beyond Cloudflare to all 6 recognized WAF
//! vendors (Cloudflare, DataDome, Akamai, PerimeterX, AWS WAF, Incapsula).
//! Each vendor selects bounded JS-challenge settle waits, redirect/reload
//! completion waits, and passive sensor settle windows. After Chrome finishes,
//! the rendered DOM is strictly verified so an unresolved WAF block/challenge
//! page is never returned as a successful fetch.

use std::fmt;
use std::time::Duration;

use tokio::time::Instant;

use crate::cloudflare::{
    detect_cloudflare, settle_after_solve, solve_detected_cloudflare, wait_for_parsed,
    CloudflareChallenge,
};
use crate::{BrowserError, BrowserPage};

/// WAF vendor targeted by Chrome's per-vendor challenge strategy (#129).
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub enum WafChallengeVendor {
    Cloudflare,
    DataDome,
    Akamai,
    PerimeterX,
    AwsWaf,
    Incapsula,
    Vercel,
}

/// Per-vendor Chrome challenge wait/interaction bounds (#129).
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct WafSolveStrategy {
    /// Run the interactive Cloudflare Turnstile solver instead of generic JS settle.
    pub run_cloudflare_solver: bool,
    /// Total budget (ms) for JS challenge settle, redirect, or reload completion.
    pub challenge_settle_timeout_ms: u64,
    /// Bounded passive interaction / sensor execution wait (ms) per settle cycle.
    pub passive_wait_ms: u64,
    /// Maximum number of reload/redirect settle cycles before failing as `Blocked`.
    pub max_settle_cycles: u32,
    /// Fallback DOM poll cadence (ms) when no CDP navigation/lifecycle event fires.
    pub poll_interval_ms: u64,
}

impl WafChallengeVendor {
    pub const ALL: [WafChallengeVendor; 7] = [
        Self::Cloudflare,
        Self::DataDome,
        Self::Akamai,
        Self::PerimeterX,
        Self::AwsWaf,
        Self::Incapsula,
        Self::Vercel,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cloudflare => "cloudflare",
            Self::DataDome => "datadome",
            Self::Akamai => "akamai",
            Self::PerimeterX => "perimeterx",
            Self::AwsWaf => "aws_waf",
            Self::Incapsula => "incapsula",
            Self::Vercel => "vercel",
        }
    }

    /// Default per-vendor Chrome strategy matching `rustscrapling_fetch::WafVendor::strategy`.
    pub const fn default_strategy(self) -> WafSolveStrategy {
        match self {
            Self::Cloudflare => WafSolveStrategy {
                run_cloudflare_solver: true,
                challenge_settle_timeout_ms: 30_000,
                passive_wait_ms: 1_500,
                max_settle_cycles: 3,
                poll_interval_ms: 100,
            },
            Self::DataDome => WafSolveStrategy {
                run_cloudflare_solver: false,
                challenge_settle_timeout_ms: 15_000,
                passive_wait_ms: 2_500,
                max_settle_cycles: 2,
                poll_interval_ms: 100,
            },
            Self::Akamai => WafSolveStrategy {
                run_cloudflare_solver: false,
                challenge_settle_timeout_ms: 12_000,
                passive_wait_ms: 2_000,
                max_settle_cycles: 2,
                poll_interval_ms: 100,
            },
            Self::PerimeterX => WafSolveStrategy {
                run_cloudflare_solver: false,
                challenge_settle_timeout_ms: 15_000,
                passive_wait_ms: 3_000,
                max_settle_cycles: 2,
                poll_interval_ms: 100,
            },
            Self::AwsWaf => WafSolveStrategy {
                run_cloudflare_solver: false,
                challenge_settle_timeout_ms: 15_000,
                passive_wait_ms: 1_500,
                max_settle_cycles: 3,
                poll_interval_ms: 100,
            },
            Self::Incapsula => WafSolveStrategy {
                run_cloudflare_solver: false,
                challenge_settle_timeout_ms: 12_000,
                passive_wait_ms: 1_500,
                max_settle_cycles: 2,
                poll_interval_ms: 100,
            },
            Self::Vercel => WafSolveStrategy {
                run_cloudflare_solver: false,
                challenge_settle_timeout_ms: 12_000,
                passive_wait_ms: 1_500,
                max_settle_cycles: 2,
                poll_interval_ms: 100,
            },
        }
    }
}

impl fmt::Display for WafChallengeVendor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Whether an already lowercased HTML body is an AWS WAF challenge or CAPTCHA
/// page. Ordinary pages load the application integration SDK from
/// `*.edge.sdk.awswaf.com/.../challenge.js` (note.com does), so neither the
/// `awswaf` name nor that script is evidence of a challenge.
pub fn has_aws_waf_challenge_markers(lower: &str) -> bool {
    lower.contains("aws-waf-captcha")
        || lower.contains("token.awswaf.com")
        || lower.contains("captcha.awswaf.com")
        || lower.contains("gokuprops")
}

/// Inspect rendered HTML body content for a WAF challenge or block page.
///
/// Returns `None` for normal rendered content (including ordinary pages that
/// merely load an embedded Turnstile widget or CDN scripts).
pub fn detect_waf_body(html: &str) -> Option<WafChallengeVendor> {
    if crate::cloudflare::detect_cloudflare_interstitial(html).is_some() {
        return Some(WafChallengeVendor::Cloudflare);
    }

    let prefix_len = html.len().min(32 * 1024);
    // Avoid slicing in the middle of a multi-byte UTF-8 character.
    let mut end = prefix_len;
    while end > 0 && !html.is_char_boundary(end) {
        end -= 1;
    }
    let prefix = &html[..end];

    thread_local! {
        static LOWER_PREFIX_BUF: std::cell::RefCell<Vec<u8>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    let prefix_vendor = LOWER_PREFIX_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        buf.clear();
        buf.reserve(prefix.len());
        buf.extend(prefix.as_bytes().iter().map(u8::to_ascii_lowercase));
        let lower = std::str::from_utf8(&buf).unwrap_or("");

        // 1. Cloudflare interstitial/block text
        if (lower.contains("<title>just a moment") && lower.contains("cloudflare"))
            || (lower.contains("<title>attention required") && lower.contains("cloudflare"))
            || lower.contains("checking your browser before accessing")
        {
            return Some(WafChallengeVendor::Cloudflare);
        }

        // 2. DataDome
        if lower.contains("geo.captcha-delivery.com")
            || lower.contains("captcha-delivery.com")
            || (lower.contains("datadome")
                && (lower.contains("dd.js")
                    || lower.contains("interstitial")
                    || lower.contains("captcha")))
        {
            return Some(WafChallengeVendor::DataDome);
        }

        // 3. AWS WAF
        if has_aws_waf_challenge_markers(lower) {
            return Some(WafChallengeVendor::AwsWaf);
        }

        // 4. PerimeterX / HUMAN
        if lower.contains("px-captcha")
            || lower.contains("captcha.px-cdn.net")
            || lower.contains("client.perimeterx.net")
            || (lower.contains("perimeterx")
                && (lower.contains("blocked")
                    || lower.contains("captcha")
                    || lower.contains("press & hold")))
            || (lower.contains("press & hold to confirm you are")
                && (lower.contains("_px") || lower.contains("px-")))
        {
            return Some(WafChallengeVendor::PerimeterX);
        }

        // 5. Incapsula / Imperva
        if lower.contains("incapsula incident id") || lower.contains("/_incapsula_resource") {
            return Some(WafChallengeVendor::Incapsula);
        }

        // 6. Akamai Bot Manager / Kona Site Defender (prefix check)
        if lower.contains("access denied")
            && lower.contains("reference #")
            && (lower.contains("edgesuite.net")
                || lower.contains("akamaitechnologies")
                || lower.contains("akamai"))
        {
            return Some(WafChallengeVendor::Akamai);
        }

        // 7. Vercel Security Checkpoint
        if lower.contains("vercel security checkpoint")
            || lower.contains("/.well-known/vercel/security/")
            || (lower.contains("_vc_rcs") && lower.contains("vercel"))
        {
            return Some(WafChallengeVendor::Vercel);
        }

        None
    });

    if prefix_vendor.is_some() {
        return prefix_vendor;
    }

    if is_akamai_error_reference_html(html) {
        return Some(WafChallengeVendor::Akamai);
    }

    None
}

const AKAMAI_ERROR_MAX_TEXT: usize = 1_000;
const AKAMAI_REF_ONLY_MAX_RESIDUAL_ALNUM: usize = 48;
const AKAMAI_ERROR_PHRASES: &[&str] = &[
    "access denied",
    "you don't have permission to access",
    "an error occurred while processing your request",
    "service unavailable",
    "the requested url could not be retrieved",
    "invalid url",
    "errors.edgesuite.net",
    "akamaitechnologies",
    "akamai",
    "アクセスが拒否",
    "アクセスできません",
    "アクセスが制限",
    "エラーが発生しました",
    "表示できません",
    "しばらく時間をおいて",
];

fn is_akamai_error_reference_html(html: &str) -> bool {
    let Some(visible) = extract_visible_text_bounded(html, AKAMAI_ERROR_MAX_TEXT) else {
        return false;
    };
    if visible.is_empty() {
        return false;
    }
    let lower = visible
        .to_ascii_lowercase()
        .replace('\u{2019}', "'")
        .replace("&#39;", "'")
        .replace("&apos;", "'");
    if lower.contains("errors.edgesuite.net/") {
        return true;
    }
    let Some((start, end)) = find_akamai_reference_span(&lower) else {
        return false;
    };
    if AKAMAI_ERROR_PHRASES.iter().any(|p| lower.contains(p)) {
        return true;
    }
    let residual = lower[..start]
        .chars()
        .chain(lower[end..].chars())
        .filter(|ch| ch.is_alphanumeric())
        .count();
    residual <= AKAMAI_REF_ONLY_MAX_RESIDUAL_ALNUM
}

fn find_akamai_reference_span(lower: &str) -> Option<(usize, usize)> {
    let bytes = lower.as_bytes();
    for (pos, _) in lower.match_indices("reference") {
        if pos > 0
            && lower[..pos]
                .chars()
                .next_back()
                .is_some_and(char::is_alphanumeric)
        {
            continue;
        }
        let mut cursor = pos + "reference".len();
        while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
            cursor += 1;
        }
        if cursor >= bytes.len() || bytes[cursor] != b'#' {
            continue;
        }
        cursor += 1;
        while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
            cursor += 1;
        }
        let token_start = cursor;
        while cursor < bytes.len()
            && (bytes[cursor].is_ascii_alphanumeric() || bytes[cursor] == b'.')
        {
            cursor += 1;
        }
        let mut token_end = cursor;
        while token_end > token_start && bytes[token_end - 1] == b'.' {
            token_end -= 1;
        }
        let token = &lower[token_start..token_end];
        let mut parts = token.split('.');
        let Some(seg1) = parts.next() else { continue };
        let Some(seg2) = parts.next() else { continue };
        let Some(seg3) = parts.next() else { continue };
        let seg1_ok = (1..=4).contains(&seg1.len()) && seg1.bytes().all(|b| b.is_ascii_digit());
        let seg2_ok = (4..=16).contains(&seg2.len()) && seg2.bytes().all(|b| b.is_ascii_hexdigit());
        let seg3_ok = ((4..=16).contains(&seg3.len())
            && seg3.bytes().all(|b| b.is_ascii_hexdigit()))
            || seg3 == "edgesuite";
        let rest_ok = parts.all(|p| !p.is_empty() && p.len() <= 24);
        if seg1_ok && seg2_ok && seg3_ok && rest_ok {
            return Some((pos, token_end));
        }
    }
    None
}

/// Extract collapsed visible text outside `<head>`, `<title>`, `<script>`,
/// `<style>`, comments, and tags. Returns `None` if text exceeds `max_chars`.
fn extract_visible_text_bounded(source: &str, max_chars: usize) -> Option<String> {
    let bytes = source.as_bytes();
    let mut i = 0usize;
    let mut text_start = 0usize;
    let mut out = String::new();
    let mut count = 0usize;

    let push_slice = |slice: &str, out: &mut String, count: &mut usize| -> bool {
        for ch in slice.chars() {
            if matches!(
                ch,
                '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{feff}' | '\u{2060}' | '\u{180e}'
            ) {
                continue;
            }
            if ch.is_whitespace() {
                if !out.is_empty() && !out.ends_with(' ') {
                    if *count >= max_chars {
                        return false;
                    }
                    out.push(' ');
                    *count += 1;
                }
                continue;
            }
            if *count >= max_chars {
                return false;
            }
            out.push(ch);
            *count += 1;
        }
        true
    };

    let starts_tag = |rest: &[u8], name: &[u8]| {
        rest.len() > name.len()
            && rest[..name.len()].eq_ignore_ascii_case(name)
            && matches!(rest[name.len()], b'>' | b'/' | b' ' | b'\t' | b'\n' | b'\r')
    };
    let skip_tag = |rest: &[u8]| {
        let mut j = 0usize;
        let mut quote = 0u8;
        while j < rest.len() {
            let b = rest[j];
            if quote != 0 {
                if b == quote {
                    quote = 0;
                }
            } else if b == b'"' || b == b'\'' {
                quote = b;
            } else if b == b'>' {
                return j + 1;
            }
            j += 1;
        }
        rest.len()
    };
    let skip_until_close = |rest: &[u8], close: &[u8]| {
        let mut j = 0usize;
        while j + close.len() <= rest.len() {
            if starts_tag(&rest[j..], close) {
                return j + skip_tag(&rest[j..]);
            }
            j += 1;
        }
        rest.len()
    };

    while i < bytes.len() {
        // Jump directly to the next `<` instead of running tag checks on every text byte.
        let Some(rel_lt) = bytes[i..].iter().position(|&b| b == b'<') else {
            break;
        };
        i += rel_lt;
        let rest = &bytes[i..];
        let (adv, sep) = if rest.starts_with(b"<!--") {
            let mut j = 4usize;
            while j + 3 <= rest.len() && &rest[j..j + 3] != b"-->" {
                j += 1;
            }
            ((j + 3).min(rest.len()), false)
        } else if starts_tag(rest, b"<script") {
            (skip_until_close(rest, b"</script"), false)
        } else if starts_tag(rest, b"<style") {
            (skip_until_close(rest, b"</style"), false)
        } else if starts_tag(rest, b"<title") {
            (skip_until_close(rest, b"</title"), false)
        } else if starts_tag(rest, b"<head") {
            let mut j = 0usize;
            while j < rest.len() {
                if let Some(rel) = rest[j..].iter().position(|&b| b == b'<') {
                    j += rel;
                    if starts_tag(&rest[j..], b"</head") || starts_tag(&rest[j..], b"<body") {
                        j += skip_tag(&rest[j..]);
                        break;
                    }
                    j += 1;
                } else {
                    j = rest.len();
                    break;
                }
            }
            (j, false)
        } else {
            (skip_tag(rest), true)
        };
        if text_start < i && !push_slice(&source[text_start..i], &mut out, &mut count) {
            return None;
        }
        if sep && !push_slice(" ", &mut out, &mut count) {
            return None;
        }
        i += adv;
        text_start = i;
    }
    if text_start < bytes.len() && !push_slice(&source[text_start..], &mut out, &mut count) {
        return None;
    }
    if out.ends_with(' ') {
        out.pop();
    }
    Some(out)
}

/// Run the per-vendor Chrome challenge strategy on the current page (#129).
///
/// Returns `Ok(true)` if a challenge was actively waited out / solved and
/// cleared, `Ok(false)` if no WAF challenge was present on initial load, or
/// `Err(BrowserError::Blocked)` if the rendered DOM still matches a WAF
/// block/challenge after the strategy's bounded cycles complete.
pub async fn solve_waf_challenge(
    page: &BrowserPage,
    vendor: WafChallengeVendor,
    strategy: WafSolveStrategy,
    timeout_ms: f64,
) -> Result<bool, BrowserError> {
    if strategy.run_cloudflare_solver {
        let initial_html = page.source_with_shadow(false).await?;
        if let Some(challenge) = detect_cloudflare(&initial_html) {
            solve_detected_cloudflare(page, challenge, timeout_ms).await?;
            settle_after_solve(page, timeout_ms).await?;
            let settled_html = page.source_with_shadow(false).await?;
            if let Some(still_blocked) = detect_waf_body(&settled_html) {
                return Err(BrowserError::Blocked(format!(
                    "{} WAF challenge remained unresolved after Chrome solver",
                    still_blocked.as_str()
                )));
            }
            return Ok(challenge != CloudflareChallenge::Embedded);
        }
        if let Some(other_waf) = detect_waf_body(&initial_html) {
            return wait_js_challenge_settle(
                page,
                other_waf,
                other_waf.default_strategy(),
                timeout_ms,
            )
            .await;
        }
        return Ok(false);
    }

    let initial_html = page.source_with_shadow(false).await?;
    // If the site actually served a Cloudflare interstitial under another hint,
    // handle it with Cloudflare's solver so we never return a challenge page.
    if let Some(cf) = detect_cloudflare(&initial_html) {
        if cf != CloudflareChallenge::Embedded {
            solve_detected_cloudflare(page, cf, timeout_ms).await?;
            settle_after_solve(page, timeout_ms).await?;
            let settled_html = page.source_with_shadow(false).await?;
            if let Some(still_blocked) = detect_waf_body(&settled_html) {
                return Err(BrowserError::Blocked(format!(
                    "{} WAF challenge remained unresolved after Chrome solver",
                    still_blocked.as_str()
                )));
            }
            return Ok(true);
        }
    }

    let Some(active_vendor) = detect_waf_body(&initial_html) else {
        return Ok(false);
    };

    // Prefer the requested vendor's strategy bounds while preserving the
    // observed vendor label in any unresolved Blocked error.
    let _ = vendor;
    wait_js_challenge_settle(page, active_vendor, strategy, timeout_ms).await
}

/// Bounded JS-challenge settle, reload/redirect completion, and passive sensor
/// wait for DataDome, Akamai, PerimeterX, AWS WAF, and Incapsula (#129).
async fn wait_js_challenge_settle(
    page: &BrowserPage,
    vendor: WafChallengeVendor,
    strategy: WafSolveStrategy,
    timeout_ms: f64,
) -> Result<bool, BrowserError> {
    let caller_budget = Duration::try_from_secs_f64((timeout_ms / 1000.0).max(0.0))
        .unwrap_or(Duration::from_secs(30));
    let strategy_budget = Duration::from_millis(strategy.challenge_settle_timeout_ms.max(1));
    let deadline = Instant::now() + caller_budget.min(strategy_budget);
    let poll = Duration::from_millis(strategy.poll_interval_ms.max(20));
    let passive_window = Duration::from_millis(strategy.passive_wait_ms.max(20));
    let cycles = strategy.max_settle_cycles.max(1);

    let mut last_loader = page.main_loader_id();
    let mut last_detected = vendor;

    for _cycle in 0..cycles {
        let remaining_total = deadline.saturating_duration_since(Instant::now());
        if remaining_total.is_zero() {
            break;
        }
        let cycle_deadline = Instant::now() + remaining_total.min(passive_window);
        let mut last_read: Option<Instant> = None;

        loop {
            let notified = page.monitor_notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let mut wait_cap = poll;
            if !page.is_main_navigating() {
                let loader = page.main_loader_id();
                let elapsed_since_read = last_read.map(|at| at.elapsed());
                let should_read = loader != last_loader
                    || elapsed_since_read.is_none_or(|elapsed| elapsed >= poll);
                if should_read {
                    last_loader = loader;
                    last_read = Some(Instant::now());
                    let html = page.source_with_shadow(false).await?;
                    match detect_waf_body(&html) {
                        None => {
                            let settle_ms = deadline
                                .saturating_duration_since(Instant::now())
                                .as_secs_f64()
                                * 1000.0;
                            if settle_ms > 1.0 {
                                let _ = wait_for_parsed(page, settle_ms).await;
                                let _ = settle_after_solve(page, settle_ms).await;
                            }
                            let final_html = page.source_with_shadow(false).await?;
                            if let Some(still) = detect_waf_body(&final_html) {
                                last_detected = still;
                            } else {
                                return Ok(true);
                            }
                        }
                        Some(found) => {
                            last_detected = found;
                        }
                    }
                } else if let Some(elapsed) = elapsed_since_read {
                    wait_cap = poll.saturating_sub(elapsed);
                }
            }

            let remaining_cycle = cycle_deadline.saturating_duration_since(Instant::now());
            if remaining_cycle.is_zero() {
                break;
            }
            let _ = tokio::time::timeout(remaining_cycle.min(wait_cap), notified).await;
        }

        // If a reload/redirect is in flight at the end of the cycle, wait for
        // it to finish parsing within the remaining budget before re-checking.
        let remaining_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_secs_f64()
            * 1000.0;
        if page.is_main_navigating() && remaining_ms > 1.0 {
            let _ = wait_for_parsed(page, remaining_ms).await;
        }
    }

    // Strict final rendered-body check: never return a WAF block page as Ok.
    let final_html = page.source_with_shadow(false).await?;
    if let Some(still) = detect_waf_body(&final_html) {
        return Err(BrowserError::Blocked(format!(
            "{} WAF challenge/block remained unresolved after Chrome strategy",
            still.as_str()
        )));
    }
    let _ = last_detected;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_strategies_cover_all_six_waf_vendors() {
        assert_eq!(WafChallengeVendor::ALL.len(), 7);
        for vendor in WafChallengeVendor::ALL {
            let strategy = vendor.default_strategy();
            assert!(strategy.challenge_settle_timeout_ms > 0);
            assert!(strategy.passive_wait_ms > 0);
            assert!(strategy.max_settle_cycles > 0);
            assert!(strategy.poll_interval_ms > 0);
            assert_eq!(
                strategy.run_cloudflare_solver,
                vendor == WafChallengeVendor::Cloudflare
            );
        }
    }

    #[test]
    fn detect_waf_body_recognizes_all_six_vendors_and_ignores_normal_pages() {
        let cases = [
            (
                "<html><title>Just a moment...</title>Cloudflare</html>",
                Some(WafChallengeVendor::Cloudflare),
            ),
            (
                "<html><script src='https://geo.captcha-delivery.com/c.js'></script></html>",
                Some(WafChallengeVendor::DataDome),
            ),
            (
                "<html><title>Access Denied</title>Reference #18.abc.edgesuite.net</html>",
                Some(WafChallengeVendor::Akamai),
            ),
            (
                "<html><div id='px-captcha'></div><script src='https://captcha.px-cdn.net/a.js'></script></html>",
                Some(WafChallengeVendor::PerimeterX),
            ),
            (
                "<html><script src='https://token.awswaf.com/challenge.js'></script></html>",
                Some(WafChallengeVendor::AwsWaf),
            ),
            (
                "<html><body>Request unsuccessful. Incapsula incident ID: 999</body></html>",
                Some(WafChallengeVendor::Incapsula),
            ),
            (
                "<html><body><p>Reference #18.30153b17.1764945123.1a2b3c4d</p></body></html>",
                Some(WafChallengeVendor::Akamai),
            ),
            (
                "<html><body><h1>Access Denied</h1><p>You don't have permission to access this server.</p><p>Reference #18.30153b17.1764945123.1a2b3c4d</p></body></html>",
                Some(WafChallengeVendor::Akamai),
            ),
            (
                "<html><body><main>Normal article content after challenge cleared.</main></body></html>",
                None,
            ),
            // note.com: an ordinary page that loads AWS WAF's application
            // integration SDK to obtain tokens for its own API calls.
            (
                "<html><head><link rel=\"preload\" href=\"https://0123.edge.sdk.awswaf.com/0123/4567/challenge.js\" as=\"script\"></head><body><main>Articles to verify</main><script>\"AwsWafChallengeScriptProvider\"</script></body></html>",
                None,
            ),
            (
                "<html><script src='https://0123.4567.us-east-1.captcha.awswaf.com/captcha.js'></script></html>",
                Some(WafChallengeVendor::AwsWaf),
            ),
            (
                "<html><script>window.gokuProps = {};</script><div id='challenge-container'></div></html>",
                Some(WafChallengeVendor::AwsWaf),
            ),
        ];

        for (html, expected) in cases {
            assert_eq!(detect_waf_body(html), expected, "html: {html}");
        }
    }
}
