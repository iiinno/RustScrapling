//! Typed WAF vendor classification and per-vendor Chrome escalation strategy (#66, #129).
//!
//! Identifies common WAF/bot-management vendors from HTTP status codes,
//! response headers, cookies, and challenge body signatures. All 6 recognized
//! vendors (Cloudflare, DataDome, Akamai, PerimeterX, AWS WAF, Incapsula) can
//! escalate to Chrome via [`WafVendor::strategy`], with strict post-render
//! verification ensuring unresolved WAF pages always return a typed `Blocked`
//! error with `waf_vendor: Some(...)`.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Recognized WAF / bot-management vendor that refused or challenged a request.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WafVendor {
    Cloudflare,
    DataDome,
    Akamai,
    PerimeterX,
    AwsWaf,
    Incapsula,
    Google,
}

/// Per-vendor Chrome escalation and challenge-settle strategy (#129).
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct WafStrategy {
    /// Whether this WAF vendor is eligible to escalate to Chrome.
    pub browser_bypassable: bool,
    /// Whether a headed Chrome window may be tried as a final escalation tier.
    pub allow_headed: bool,
    /// Whether Chrome should run the interactive Cloudflare Turnstile solver.
    pub run_cloudflare_solver: bool,
    /// Maximum time (ms) to wait for a JS challenge / interstitial to settle or reload.
    pub challenge_settle_timeout_ms: u64,
    /// Bounded passive interaction / sensor completion wait (ms) per settle cycle.
    pub passive_wait_ms: u64,
    /// Maximum number of challenge reload/redirect settle cycles to observe.
    pub max_settle_cycles: u32,
}

impl WafVendor {
    /// Every recognized WAF vendor in canonical order.
    pub const ALL: [WafVendor; 6] = [
        Self::Cloudflare,
        Self::DataDome,
        Self::Akamai,
        Self::PerimeterX,
        Self::AwsWaf,
        Self::Incapsula,
    ];

    /// Canonical snake_case identifier for diagnostics and structured errors.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cloudflare => "cloudflare",
            Self::DataDome => "datadome",
            Self::Akamai => "akamai",
            Self::PerimeterX => "perimeterx",
            Self::AwsWaf => "aws_waf",
            Self::Incapsula => "incapsula",
            Self::Google => "google",
        }
    }

    /// Per-vendor Chrome escalation and challenge-settle configuration (#129).
    pub const fn strategy(self) -> WafStrategy {
        match self {
            Self::Cloudflare => WafStrategy {
                browser_bypassable: true,
                allow_headed: true,
                run_cloudflare_solver: true,
                challenge_settle_timeout_ms: 30_000,
                passive_wait_ms: 1_500,
                max_settle_cycles: 3,
            },
            Self::DataDome => WafStrategy {
                browser_bypassable: true,
                allow_headed: true,
                run_cloudflare_solver: false,
                challenge_settle_timeout_ms: 15_000,
                passive_wait_ms: 2_500,
                max_settle_cycles: 2,
            },
            Self::Akamai => WafStrategy {
                browser_bypassable: true,
                allow_headed: true,
                run_cloudflare_solver: false,
                challenge_settle_timeout_ms: 12_000,
                passive_wait_ms: 2_000,
                max_settle_cycles: 2,
            },
            Self::PerimeterX => WafStrategy {
                browser_bypassable: true,
                allow_headed: true,
                run_cloudflare_solver: false,
                challenge_settle_timeout_ms: 15_000,
                passive_wait_ms: 3_000,
                max_settle_cycles: 2,
            },
            Self::AwsWaf => WafStrategy {
                browser_bypassable: true,
                allow_headed: true,
                run_cloudflare_solver: false,
                challenge_settle_timeout_ms: 15_000,
                passive_wait_ms: 1_500,
                max_settle_cycles: 3,
            },
            Self::Incapsula => WafStrategy {
                browser_bypassable: true,
                allow_headed: true,
                run_cloudflare_solver: false,
                challenge_settle_timeout_ms: 12_000,
                passive_wait_ms: 1_500,
                max_settle_cycles: 2,
            },
            Self::Google => WafStrategy {
                browser_bypassable: false,
                allow_headed: false,
                run_cloudflare_solver: false,
                challenge_settle_timeout_ms: 0,
                passive_wait_ms: 0,
                max_settle_cycles: 0,
            },
        }
    }

    /// Whether RustScrapling's browser ladder has a supported Chrome escalation
    /// strategy for this vendor (#129).
    pub const fn browser_bypassable(self) -> bool {
        self.strategy().browser_bypassable
    }
}

impl fmt::Display for WafVendor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Classify a response as a challenge or refusal from a specific WAF vendor.
///
/// Returns `None` for normal content responses (even when served behind a CDN
/// such as Cloudflare or Akamai) and for generic refusals without recognizable
/// vendor markers.
pub fn classify_waf(status: u16, headers: &[(String, String)], body: &[u8]) -> Option<WafVendor> {
    let body_prefix = &body[..body.len().min(32 * 1024)];
    let body_lower = String::from_utf8_lossy(body_prefix).to_ascii_lowercase();
    let refused_status = matches!(status, 403 | 429 | 503);

    // 1. Cloudflare
    if crate::cloudflare_challenge(headers, body) {
        return Some(WafVendor::Cloudflare);
    }
    if refused_status
        && (has_header_containing(headers, "server", "cloudflare") || has_header(headers, "cf-ray"))
        && (body_lower.contains("cloudflare")
            || body_lower.contains("attention required")
            || body_lower.contains("cf-error")
            || body_lower.contains("ray id"))
    {
        return Some(WafVendor::Cloudflare);
    }

    // 2. DataDome
    if has_header_eq(headers, "x-datadome", "protected")
        || (refused_status
            && (has_header(headers, "x-datadome")
                || has_header(headers, "x-dd-b")
                || has_header(headers, "x-dd-type")
                || has_set_cookie_containing(headers, "datadome=")))
        || body_lower.contains("geo.captcha-delivery.com")
        || body_lower.contains("captcha-delivery.com")
        || (body_lower.contains("datadome")
            && (body_lower.contains("dd.js")
                || body_lower.contains("interstitial")
                || body_lower.contains("captcha")))
    {
        return Some(WafVendor::DataDome);
    }

    // 3. AWS WAF
    if has_header_value_in(
        headers,
        "x-amzn-waf-action",
        &["challenge", "captcha", "block"],
    ) || body_lower.contains("aws-waf-captcha")
        || body_lower.contains("token.awswaf.com")
        || (matches!(status, 202 | 403 | 405 | 429) && body_lower.contains("awswaf"))
    {
        return Some(WafVendor::AwsWaf);
    }

    // 4. PerimeterX / HUMAN
    if (refused_status
        && (has_header_prefix(headers, "x-px-")
            || has_set_cookie_containing(headers, "_pxhd=")
            || has_set_cookie_containing(headers, "_pxvid=")
            || has_set_cookie_containing(headers, "_px3=")))
        || body_lower.contains("px-captcha")
        || body_lower.contains("captcha.px-cdn.net")
        || body_lower.contains("client.perimeterx.net")
        || (body_lower.contains("perimeterx")
            && (body_lower.contains("blocked")
                || body_lower.contains("captcha")
                || body_lower.contains("press & hold")))
        || (body_lower.contains("press & hold to confirm you are")
            && (body_lower.contains("_px") || body_lower.contains("px-")))
    {
        return Some(WafVendor::PerimeterX);
    }

    // 5. Incapsula / Imperva
    if body_lower.contains("incapsula incident id")
        || body_lower.contains("/_incapsula_resource")
        || (refused_status
            && (has_header(headers, "x-iinfo")
                || has_header_containing(headers, "x-cdn", "imperva")
                || has_header_containing(headers, "x-cdn", "incapsula")
                || has_set_cookie_containing(headers, "incap_ses_")
                || has_set_cookie_containing(headers, "visid_incap_")))
    {
        return Some(WafVendor::Incapsula);
    }

    // 6. Akamai Bot Manager / Kona Site Defender
    if (body_lower.contains("access denied")
        && body_lower.contains("reference #")
        && (body_lower.contains("edgesuite.net")
            || body_lower.contains("akamaitechnologies")
            || body_lower.contains("akamai")))
        || (matches!(status, 403 | 429)
            && (has_header_containing(headers, "server", "akamai")
                || has_header_prefix(headers, "x-akamai-")
                || has_set_cookie_containing(headers, "_abck=")
                || has_set_cookie_containing(headers, "bm_sz=")
                || has_set_cookie_containing(headers, "ak_bmsc=")))
    {
        return Some(WafVendor::Akamai);
    }

    // 7. Google /sorry/ unusual-traffic block page (#123)
    if body_lower.contains("our systems have detected unusual traffic")
        || (body_lower.contains("/sorry/")
            && (body_lower.contains("unusual traffic")
                || body_lower.contains("g-recaptcha")
                || body_lower.contains("google")))
    {
        return Some(WafVendor::Google);
    }

    None
}

/// Like [`classify_waf`], also considering the final URL (e.g. Google `/sorry/`
/// redirects).
pub fn classify_waf_with_url(
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
    url: &str,
) -> Option<WafVendor> {
    if let Some(vendor) = classify_waf(status, headers, body) {
        return Some(vendor);
    }
    if let Ok(parsed) = url::Url::parse(url) {
        let path_lower = parsed.path().to_ascii_lowercase();
        if path_lower.starts_with("/sorry/") || path_lower == "/sorry" {
            return Some(WafVendor::Google);
        }
    }
    None
}

/// Classify a WAF block from a partial or mid-response browser observation
/// (e.g., when Obscura/CDP disconnects or returns EOF after receiving challenge
/// response headers but before the DOM body can be read, #149).
pub fn classify_waf_mid_response(
    status: Option<u16>,
    headers: &[(String, String)],
    body: &[u8],
) -> Option<WafVendor> {
    if let Some(vendor) = classify_waf(status.unwrap_or(0), headers, body) {
        return Some(vendor);
    }
    if body.is_empty()
        && matches!(status, Some(403 | 429 | 503))
        && (has_header_containing(headers, "server", "cloudflare") || has_header(headers, "cf-ray"))
    {
        return Some(WafVendor::Cloudflare);
    }
    None
}

fn has_header(headers: &[(String, String)], name: &str) -> bool {
    headers
        .iter()
        .any(|(key, value)| key.eq_ignore_ascii_case(name) && !value.trim().is_empty())
}

fn has_header_eq(headers: &[(String, String)], name: &str, expected: &str) -> bool {
    headers.iter().any(|(key, value)| {
        key.eq_ignore_ascii_case(name) && value.trim().eq_ignore_ascii_case(expected)
    })
}

fn has_header_value_in(headers: &[(String, String)], name: &str, expected: &[&str]) -> bool {
    headers.iter().any(|(key, value)| {
        key.eq_ignore_ascii_case(name)
            && expected
                .iter()
                .any(|candidate| value.trim().eq_ignore_ascii_case(candidate))
    })
}

fn has_header_containing(headers: &[(String, String)], name: &str, needle: &str) -> bool {
    headers.iter().any(|(key, value)| {
        key.eq_ignore_ascii_case(name) && value.to_ascii_lowercase().contains(needle)
    })
}

fn has_header_prefix(headers: &[(String, String)], prefix: &str) -> bool {
    headers
        .iter()
        .any(|(key, _)| key.to_ascii_lowercase().starts_with(prefix))
}

fn has_set_cookie_containing(headers: &[(String, String)], needle: &str) -> bool {
    headers.iter().any(|(key, value)| {
        key.eq_ignore_ascii_case("set-cookie") && value.to_ascii_lowercase().contains(needle)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hdrs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn normal_200_pages_behind_cdns_are_not_classified_as_waf_blocks() {
        let html = b"<html><body><main>Normal article content served via CDN.</main></body></html>";
        assert_eq!(
            classify_waf(
                200,
                &hdrs(&[("server", "cloudflare"), ("cf-ray", "8abc1234-NRT")]),
                html,
            ),
            None
        );
        assert_eq!(
            classify_waf(200, &hdrs(&[("server", "AkamaiGHost")]), html),
            None
        );
        assert_eq!(
            classify_waf(200, &hdrs(&[("x-iinfo", "12-34567890-0")]), html),
            None
        );
    }

    #[test]
    fn detects_cloudflare_challenge_and_marks_browser_bypassable() {
        let vendor = classify_waf(
            403,
            &hdrs(&[("cf-mitigated", "challenge"), ("server", "cloudflare")]),
            b"<html><title>Just a moment...</title>Cloudflare</html>",
        );
        assert_eq!(vendor, Some(WafVendor::Cloudflare));
        assert!(WafVendor::Cloudflare.browser_bypassable());
    }

    #[test]
    fn detects_all_waf_vendors_as_browser_bypassable_with_per_vendor_strategies() {
        type Case<'a> = (&'a str, u16, Vec<(String, String)>, &'a [u8], WafVendor);
        let cases: &[Case<'_>] = &[
            (
                "datadome header",
                403,
                hdrs(&[("x-datadome", "protected")]),
                b"<html>blocked</html>",
                WafVendor::DataDome,
            ),
            (
                "datadome body",
                200,
                hdrs(&[("content-type", "text/html")]),
                b"<html><script src='https://geo.captcha-delivery.com/c.js'></script></html>",
                WafVendor::DataDome,
            ),
            (
                "akamai 403",
                403,
                hdrs(&[("server", "AkamaiGHost"), ("set-cookie", "_abck=abc; Path=/")]),
                b"<html><title>Access Denied</title>Reference #18.abc</html>",
                WafVendor::Akamai,
            ),
            (
                "akamai rendered 200 block",
                200,
                hdrs(&[("content-type", "text/html")]),
                b"<html><title>Access Denied</title>Reference #18.abc.edgesuite.net</html>",
                WafVendor::Akamai,
            ),
            (
                "perimeterx captcha",
                403,
                hdrs(&[("content-type", "text/html")]),
                b"<html><div id='px-captcha'></div><script src='https://captcha.px-cdn.net/a.js'></script></html>",
                WafVendor::PerimeterX,
            ),
            (
                "aws waf challenge",
                202,
                hdrs(&[("x-amzn-waf-action", "challenge")]),
                b"<html><script src='https://token.awswaf.com/challenge.js'></script></html>",
                WafVendor::AwsWaf,
            ),
            (
                "incapsula interstitial",
                200,
                hdrs(&[("content-type", "text/html")]),
                b"<html><body>Request unsuccessful. Incapsula incident ID: 12345</body></html>",
                WafVendor::Incapsula,
            ),
        ];

        for (label, status, headers, body, expected) in cases {
            assert_eq!(
                classify_waf(*status, headers, body),
                Some(*expected),
                "case {label}"
            );
            assert!(
                expected.browser_bypassable(),
                "WAF vendor {expected} must be eligible for Chrome escalation (#129)"
            );
            let strategy = expected.strategy();
            assert!(strategy.browser_bypassable);
            assert!(strategy.challenge_settle_timeout_ms > 0);
            assert!(strategy.passive_wait_ms > 0);
            assert!(strategy.max_settle_cycles > 0);
            assert_eq!(
                strategy.run_cloudflare_solver,
                *expected == WafVendor::Cloudflare
            );
        }
        assert_eq!(WafVendor::ALL.len(), 6);
        assert!(WafVendor::ALL.iter().all(|v| v.browser_bypassable()));
    }
}
