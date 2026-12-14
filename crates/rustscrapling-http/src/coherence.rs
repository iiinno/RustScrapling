//! HTTP header fingerprint coherence validation (#393).
//!
//! Verifies that outgoing or observed HTTP headers are mutually consistent
//! across `User-Agent`, `Sec-CH-UA`, `Sec-CH-UA-Platform`, `Sec-CH-UA-Mobile`,
//! and `Accept-Language` so transport impersonation profiles and persona/locale
//! overrides never drift into contradictory combinations.

use serde::{Deserialize, Serialize};

use crate::HttpRequest;

/// Single header coherence contradiction detected by [`validate_header_coherence`].
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct HeaderCoherenceIssue {
    pub code: String,
    pub message: String,
}

/// Structured coherence verdict for a set of HTTP request headers.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct HeaderCoherenceReport {
    pub ok: bool,
    pub issues: Vec<HeaderCoherenceIssue>,
}

impl HeaderCoherenceReport {
    pub fn has_issue(&self, code: &str) -> bool {
        self.issues.iter().any(|issue| issue.code == code)
    }
}

/// Validate mutual coherence of `User-Agent`, `Sec-CH-UA*`, and `Accept-Language`
/// headers, optionally anchored to an expected BCP 47 `expected_locale` (e.g.
/// `"ja-JP"`, `"en-GB"`) and `expected_mobile` viewport/device class.
pub fn validate_header_coherence(
    headers: &[(String, String)],
    expected_locale: Option<&str>,
    expected_mobile: Option<bool>,
) -> HeaderCoherenceReport {
    validate_header_coherence_iter(
        headers.iter().map(|(k, v)| (k.as_str(), v.as_str())),
        expected_locale,
        expected_mobile,
    )
}

fn validate_header_coherence_iter<'a, I>(
    headers: I,
    expected_locale: Option<&str>,
    expected_mobile: Option<bool>,
) -> HeaderCoherenceReport
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let mut issues = Vec::new();
    let mut ua: Option<&str> = None;
    let mut sec_ch_ua: Option<&str> = None;
    let mut sec_ch_ua_platform: Option<&str> = None;
    let mut sec_ch_ua_mobile: Option<&str> = None;
    let mut accept_language: Option<&str> = None;

    for (k, v) in headers {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            continue;
        }
        if ua.is_none() && k.eq_ignore_ascii_case("user-agent") {
            ua = Some(trimmed);
        } else if sec_ch_ua.is_none() && k.eq_ignore_ascii_case("sec-ch-ua") {
            sec_ch_ua = Some(trimmed);
        } else if sec_ch_ua_platform.is_none() && k.eq_ignore_ascii_case("sec-ch-ua-platform") {
            sec_ch_ua_platform = Some(trimmed);
        } else if sec_ch_ua_mobile.is_none() && k.eq_ignore_ascii_case("sec-ch-ua-mobile") {
            sec_ch_ua_mobile = Some(trimmed);
        } else if accept_language.is_none() && k.eq_ignore_ascii_case("accept-language") {
            accept_language = Some(trimmed);
        }
    }

    if let Some(ua_val) = ua {
        let is_non_chromium = is_non_chromium_browser_ua(ua_val);

        // 1. Non-Chromium browsers (Firefox / Safari) must never emit Sec-CH-UA* headers.
        if is_non_chromium {
            for (hdr, val) in [
                ("sec-ch-ua", sec_ch_ua),
                ("sec-ch-ua-platform", sec_ch_ua_platform),
                ("sec-ch-ua-mobile", sec_ch_ua_mobile),
            ] {
                if let Some(v) = val {
                    issues.push(HeaderCoherenceIssue {
                        code: "sec_ch_ua_on_non_chromium".into(),
                        message: format!(
                            "non-Chromium User-Agent '{ua_val}' must not send {hdr}: '{v}'"
                        ),
                    });
                }
            }
        } else {
            // 2. Sec-CH-UA major Chrome/Chromium/Edge version must match User-Agent major version.
            if let Some(ch_ua) = sec_ch_ua {
                let chrome_major = parse_ua_token_major(ua_val, "Chrome/");
                let edge_major = parse_ua_token_major(ua_val, "Edg/")
                    .or_else(|| parse_ua_token_major(ua_val, "EdgA/"));
                if chrome_major.is_some() || edge_major.is_some() {
                    let mut chromium_brand_matches = false;
                    let mut chromium_brand_mismatches = false;
                    let mut edge_matches = false;
                    for_each_sec_ch_ua_brand(ch_ua, |brand, ver| {
                        let maj = major_part(ver);
                        if let Some(cm) = chrome_major {
                            if brand.eq_ignore_ascii_case("Chromium")
                                || brand.eq_ignore_ascii_case("Google Chrome")
                            {
                                if maj == cm {
                                    chromium_brand_matches = true;
                                } else {
                                    chromium_brand_mismatches = true;
                                }
                            }
                        }
                        if let Some(em) = edge_major {
                            if brand.eq_ignore_ascii_case("Microsoft Edge") && maj == em {
                                edge_matches = true;
                            }
                        }
                    });
                    if let Some(cm) = chrome_major {
                        if chromium_brand_mismatches || !chromium_brand_matches {
                            issues.push(HeaderCoherenceIssue {
                                code: "sec_ch_ua_version_mismatch".into(),
                                message: format!(
                                    "Sec-CH-UA '{ch_ua}' does not match User-Agent Chrome major version {cm}"
                                ),
                            });
                        }
                    }
                    if let Some(em) = edge_major {
                        if !edge_matches {
                            issues.push(HeaderCoherenceIssue {
                                code: "sec_ch_ua_edge_version_mismatch".into(),
                                message: format!(
                                    "Sec-CH-UA '{ch_ua}' does not match User-Agent Edge major version {em}"
                                ),
                            });
                        }
                    }
                }
            }
        }

        // 3. Sec-CH-UA-Platform must match OS token in User-Agent (Windows, macOS, Linux, Android).
        if let (Some(ch_platform), Some(ua_platform)) =
            (sec_ch_ua_platform, infer_ua_platform(ua_val))
        {
            let unquoted = unquote_sf_string(ch_platform);
            if !unquoted.eq_ignore_ascii_case(ua_platform) {
                issues.push(HeaderCoherenceIssue {
                    code: "sec_ch_ua_platform_mismatch".into(),
                    message: format!(
                        "Sec-CH-UA-Platform '{ch_platform}' contradicts User-Agent OS '{ua_platform}'"
                    ),
                });
            }
        }

        // 4. Sec-CH-UA-Mobile (?0 vs ?1) must match mobile vs desktop UA and viewport.
        let ua_mobile = infer_ua_mobile(ua_val);
        if let Some(ch_mobile) = sec_ch_ua_mobile {
            match parse_sf_bool(ch_mobile) {
                Some(hint_mobile) => {
                    if hint_mobile != ua_mobile {
                        issues.push(HeaderCoherenceIssue {
                            code: "sec_ch_ua_mobile_ua_mismatch".into(),
                            message: format!(
                                "Sec-CH-UA-Mobile '{ch_mobile}' contradicts {} User-Agent",
                                if ua_mobile { "mobile" } else { "desktop" }
                            ),
                        });
                    }
                    if let Some(exp_mobile) = expected_mobile {
                        if hint_mobile != exp_mobile {
                            issues.push(HeaderCoherenceIssue {
                                code: "sec_ch_ua_mobile_viewport_mismatch".into(),
                                message: format!(
                                    "Sec-CH-UA-Mobile '{ch_mobile}' contradicts expected {} viewport/persona",
                                    if exp_mobile { "mobile" } else { "desktop" }
                                ),
                            });
                        }
                    }
                }
                None => {
                    issues.push(HeaderCoherenceIssue {
                        code: "sec_ch_ua_mobile_invalid".into(),
                        message: format!(
                            "Sec-CH-UA-Mobile must be '?0' or '?1', got '{ch_mobile}'"
                        ),
                    });
                }
            }
        }
        if let Some(exp_mobile) = expected_mobile {
            if ua_mobile != exp_mobile {
                issues.push(HeaderCoherenceIssue {
                    code: "ua_mobile_viewport_mismatch".into(),
                    message: format!(
                        "{} User-Agent contradicts expected {} viewport/persona",
                        if ua_mobile { "mobile" } else { "desktop" },
                        if exp_mobile { "mobile" } else { "desktop" }
                    ),
                });
            }
        }
    } else if let Some(ch_mobile) = sec_ch_ua_mobile {
        if parse_sf_bool(ch_mobile).is_none() {
            issues.push(HeaderCoherenceIssue {
                code: "sec_ch_ua_mobile_invalid".into(),
                message: format!("Sec-CH-UA-Mobile must be '?0' or '?1', got '{ch_mobile}'"),
            });
        }
    }

    // 5. Accept-Language must match expected persona/geo locale without conflicting defaults.
    if let Some(expected_loc) = expected_locale.map(str::trim).filter(|s| !s.is_empty()) {
        let (exp_lang, exp_region) = split_locale_tag(expected_loc);
        match accept_language {
            None => {
                issues.push(HeaderCoherenceIssue {
                    code: "accept_language_missing".into(),
                    message: format!(
                        "missing Accept-Language header for expected locale '{expected_loc}'"
                    ),
                });
            }
            Some(al_val) => {
                let first_tag = al_val
                    .split(',')
                    .next()
                    .unwrap_or("")
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim();
                let (al_lang, al_region) = split_locale_tag(first_tag);
                if al_lang.is_empty() || !al_lang.eq_ignore_ascii_case(exp_lang) {
                    issues.push(HeaderCoherenceIssue {
                        code: "accept_language_locale_mismatch".into(),
                        message: format!(
                            "Accept-Language '{al_val}' primary language '{al_lang}' does not match expected locale '{expected_loc}'"
                        ),
                    });
                } else if let (Some(er), Some(ar)) = (exp_region, al_region) {
                    if !er.eq_ignore_ascii_case(ar) {
                        issues.push(HeaderCoherenceIssue {
                            code: "accept_language_region_mismatch".into(),
                            message: format!(
                                "Accept-Language '{al_val}' primary region '{ar}' contradicts expected locale '{expected_loc}'"
                            ),
                        });
                    }
                }
            }
        }
    }

    HeaderCoherenceReport {
        ok: issues.is_empty(),
        issues,
    }
}

/// Convenience wrapper validating headers stored on an [`HttpRequest`].
pub fn validate_request_coherence(
    request: &HttpRequest,
    expected_locale: Option<&str>,
    expected_mobile: Option<bool>,
) -> HeaderCoherenceReport {
    validate_header_coherence_iter(
        request
            .headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str())),
        expected_locale,
        expected_mobile,
    )
}

/// Parse the major numeric version immediately following `token` (e.g. `"Chrome/"`).
pub fn parse_ua_token_major<'a>(ua: &'a str, token: &str) -> Option<&'a str> {
    let idx = ua.find(token)?;
    let rest = &ua[idx + token.len()..];
    let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    (digits_len > 0).then_some(&rest[..digits_len])
}

/// Infer canonical `Sec-CH-UA-Platform` OS name (`"Windows"`, `"macOS"`, `"Linux"`,
/// `"Android"`, `"iOS"`) from a `User-Agent` string.
pub fn infer_ua_platform(ua: &str) -> Option<&'static str> {
    if ua.contains("Android") {
        Some("Android")
    } else if ua.contains("iPhone") || ua.contains("iPad") {
        Some("iOS")
    } else if ua.contains("Windows NT") || ua.contains("Windows") {
        Some("Windows")
    } else if ua.contains("Macintosh") || ua.contains("Mac OS X") {
        Some("macOS")
    } else if ua.contains("Linux") {
        Some("Linux")
    } else {
        None
    }
}

/// Infer whether a `User-Agent` represents a mobile device.
pub fn infer_ua_mobile(ua: &str) -> bool {
    ua.contains("Android") || ua.contains("Mobile") || ua.contains("iPhone") || ua.contains("iPad")
}

fn is_chromium_ua(ua: &str) -> bool {
    ua.contains("Chrome/")
        || ua.contains("Chromium/")
        || ua.contains("Edg/")
        || ua.contains("EdgA/")
}

fn is_non_chromium_browser_ua(ua: &str) -> bool {
    (ua.contains("Firefox/") || (ua.contains("Safari/") && ua.contains("Version/")))
        && !is_chromium_ua(ua)
}

fn for_each_sec_ch_ua_brand<F>(raw: &str, mut f: F)
where
    F: FnMut(&str, &str),
{
    for part in raw.split(',') {
        let mut segments = part.split(';');
        let Some(brand_raw) = segments.next() else {
            continue;
        };
        let brand = unquote_sf_string(brand_raw);
        if brand.is_empty() {
            continue;
        }
        for param in segments {
            let trimmed = param.trim();
            if let Some(val) = trimmed
                .strip_prefix("v=")
                .or_else(|| trimmed.strip_prefix("V="))
            {
                let version = unquote_sf_string(val);
                if !version.is_empty() {
                    f(brand, version);
                }
            }
        }
    }
}

fn unquote_sf_string(raw: &str) -> &str {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed)
}

fn parse_sf_bool(raw: &str) -> Option<bool> {
    match raw.trim() {
        "?0" => Some(false),
        "?1" => Some(true),
        _ => None,
    }
}

fn major_part(version: &str) -> &str {
    version.trim().split('.').next().unwrap_or("")
}

fn split_locale_tag(raw: &str) -> (&str, Option<&str>) {
    let trimmed = raw.trim();
    let mut parts = trimmed.split(['-', '_']).filter(|p| !p.is_empty());
    let lang = parts.next().unwrap_or("");
    let mut region = None;
    for part in parts {
        if part.len() == 2 && part.bytes().all(|b| b.is_ascii_alphabetic()) {
            region = Some(part);
        }
    }
    (lang, region)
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
    fn coherent_desktop_and_mobile_headers_pass() {
        let win_chrome = hdrs(&[
            (
                "User-Agent",
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36",
            ),
            (
                "Sec-CH-UA",
                "\"Chromium\";v=\"149\", \"Not:A-Brand\";v=\"24\", \"Google Chrome\";v=\"149\"",
            ),
            ("Sec-CH-UA-Platform", "\"Windows\""),
            ("Sec-CH-UA-Mobile", "?0"),
            ("Accept-Language", "en-US,en;q=0.9"),
        ]);
        let r = validate_header_coherence(&win_chrome, Some("en-US"), Some(false));
        assert!(r.ok, "unexpected issues: {:?}", r.issues);

        let android_chrome = hdrs(&[
            (
                "User-Agent",
                "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Mobile Safari/537.36",
            ),
            (
                "Sec-CH-UA",
                "\"Chromium\";v=\"149\", \"Not:A-Brand\";v=\"24\", \"Google Chrome\";v=\"149\"",
            ),
            ("Sec-CH-UA-Platform", "\"Android\""),
            ("Sec-CH-UA-Mobile", "?1"),
            ("Accept-Language", "ja-JP,ja;q=0.9,en-US;q=0.8,en;q=0.7"),
        ]);
        let r = validate_header_coherence(&android_chrome, Some("ja-JP"), Some(true));
        assert!(r.ok, "unexpected issues: {:?}", r.issues);
    }

    #[test]
    fn catches_version_platform_mobile_and_locale_drift() {
        let drifted = hdrs(&[
            (
                "User-Agent",
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36",
            ),
            (
                "Sec-CH-UA",
                "\"Chromium\";v=\"131\", \"Not:A-Brand\";v=\"24\", \"Google Chrome\";v=\"131\"",
            ),
            ("Sec-CH-UA-Platform", "\"Windows\""),
            ("Sec-CH-UA-Mobile", "?1"),
            ("Accept-Language", "en-US,en;q=0.9"),
        ]);
        let r = validate_header_coherence(&drifted, Some("en-GB"), Some(false));
        assert!(!r.ok);
        assert!(r.has_issue("sec_ch_ua_version_mismatch"));
        assert!(r.has_issue("sec_ch_ua_platform_mismatch"));
        assert!(r.has_issue("sec_ch_ua_mobile_ua_mismatch"));
        assert!(r.has_issue("sec_ch_ua_mobile_viewport_mismatch"));
        assert!(r.has_issue("accept_language_region_mismatch"));
    }

    #[test]
    fn catches_client_hints_leaked_on_firefox_and_safari() {
        let firefox = hdrs(&[
            (
                "User-Agent",
                "Mozilla/5.0 (X11; Linux x86_64; rv:151.0) Gecko/20100101 Firefox/151.0",
            ),
            ("Sec-CH-UA", "\"Chromium\";v=\"149\""),
            ("Accept-Language", "en-US,en;q=0.9"),
        ]);
        let r = validate_header_coherence(&firefox, Some("en-US"), Some(false));
        assert!(!r.ok);
        assert!(r.has_issue("sec_ch_ua_on_non_chromium"));
    }
}
