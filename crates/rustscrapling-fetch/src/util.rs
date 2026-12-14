//! Shared internal utilities for `rustscrapling-fetch` (timestamps, HTML
//! escaping, RFC 6265 / wildcard domain matching, and secret detection /
//! redaction).

use serde_json::Value;
use std::time::{SystemTime, UNIX_EPOCH};

/// Marker substituted when redacting secret values from text or JSON outputs.
pub(crate) const REDACTED_MARKER: &str = "[REDACTED]";

/// Exact (lowercased) HTTP header names that carry credentials or signing
/// material not already matched by [`SENSITIVE_HEADER_SUBSTRINGS`].
const SENSITIVE_HEADER_EXACT: &[&str] = &["ocp-apim-subscription-key", "x-sign"];

/// Substrings (lowercased) that identify HTTP headers carrying credentials,
/// tokens, cookies, or signing material.
const SENSITIVE_HEADER_SUBSTRINGS: &[&str] = &[
    "authorization",
    "auth",
    "cookie",
    "token",
    "secret",
    "api-key",
    "apikey",
    "x-key",
    "csrf",
    "xsrf",
    "session",
    "passwd",
    "password",
    "signature",
    "signing",
    "credential",
    "bearer",
    "private-key",
    "hmac",
];

/// Exact (lowercased) query parameter names that carry secrets.
const SENSITIVE_QUERY_EXACT: &[&str] = &["sid", "pwd", "csrf", "xsrf"];

/// Substrings (lowercased) that identify URL query parameters carrying secrets
/// or signatures.
const SENSITIVE_QUERY_SUBSTRINGS: &[&str] = &[
    "token",
    "secret",
    "auth",
    "apikey",
    "api_key",
    "sig",
    "signature",
    "signing",
    "key",
    "password",
    "passwd",
    "session",
    "cookie",
    "jwt",
    "bearer",
    "credential",
];

/// Current Unix timestamp in seconds.
pub(crate) fn now_unix_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Current Unix timestamp in milliseconds.
pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Zero-allocation ASCII case-insensitive substring search.
/// `needle_lower` MUST contain only lowercase ASCII bytes (non-letter bytes are matched exactly).
#[inline]
pub(crate) fn find_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> Option<usize> {
    let nlen = needle_lower.len();
    if nlen == 0 {
        return Some(0);
    }
    if haystack.len() < nlen {
        return None;
    }
    let first = needle_lower[0];
    let last = needle_lower[nlen - 1];
    let end = haystack.len() - nlen + 1;
    let search = &haystack[..end];
    let mut offset = 0;
    if first.is_ascii_lowercase() {
        while let Some(rel) = search[offset..].iter().position(|&b| (b | 0x20) == first) {
            let i = offset + rel;
            if haystack[i + nlen - 1].to_ascii_lowercase() == last
                && haystack[i..i + nlen].eq_ignore_ascii_case(needle_lower)
            {
                return Some(i);
            }
            offset = i + 1;
        }
    } else {
        while let Some(rel) = search[offset..].iter().position(|&b| b == first) {
            let i = offset + rel;
            if haystack[i + nlen - 1].to_ascii_lowercase() == last
                && haystack[i..i + nlen].eq_ignore_ascii_case(needle_lower)
            {
                return Some(i);
            }
            offset = i + 1;
        }
    }
    None
}

/// Zero-allocation ASCII case-insensitive substring containment check.
/// `needle_lower` MUST contain only lowercase ASCII bytes.
#[inline]
pub(crate) fn contains_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> bool {
    find_ascii_ci(haystack, needle_lower).is_some()
}

/// Zero-allocation ASCII case-insensitive prefix check.
#[inline]
pub(crate) fn starts_with_ascii_ci(haystack: &[u8], prefix: &[u8]) -> bool {
    haystack.len() >= prefix.len() && haystack[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// Zero-allocation ASCII case-insensitive suffix check.
#[inline]
pub(crate) fn ends_with_ascii_ci(haystack: &[u8], suffix: &[u8]) -> bool {
    haystack.len() >= suffix.len()
        && haystack[haystack.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}

/// Count non-overlapping occurrences of lowercase ASCII `needle_lower` in `haystack`,
/// stopping early once `limit` matches are found.
#[inline]
pub(crate) fn count_ascii_ci_up_to(haystack: &[u8], needle_lower: &[u8], limit: usize) -> usize {
    if needle_lower.is_empty() || limit == 0 {
        return 0;
    }
    let mut count = 0usize;
    let mut offset = 0usize;
    while offset < haystack.len() {
        let Some(rel) = find_ascii_ci(&haystack[offset..], needle_lower) else {
            break;
        };
        count += 1;
        if count >= limit {
            return count;
        }
        offset += rel + needle_lower.len();
    }
    count
}

/// Escape `&`, `<`, `>`, `"`, and `'` for safe inclusion in HTML text or
/// attribute values, appending directly into `out`.
pub(crate) fn push_html_escaped(out: &mut String, input: &str) {
    let mut last = 0usize;
    for (idx, b) in input.bytes().enumerate() {
        let repl = match b {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            b'\'' => "&#39;",
            _ => continue,
        };
        if last < idx {
            out.push_str(&input[last..idx]);
        }
        out.push_str(repl);
        last = idx + 1;
    }
    if last < input.len() {
        out.push_str(&input[last..]);
    }
}

/// Escape `&`, `<`, `>`, `"`, and `'` for safe inclusion in HTML text or
/// attribute values.
pub(crate) fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    push_html_escaped(&mut out, input);
    out
}

/// RFC 6265 §5.1.3 domain-match: `host` equals `domain` or is a subdomain of
/// it (both arguments are expected to be lowercased).
pub(crate) fn domain_matches(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

/// Wildcard domain pattern match (`"*"`, exact domain, or `"*.suffix"`),
/// case-insensitive and whitespace-trimmed.
pub(crate) fn domain_pattern_matches(pattern: &str, domain: &str) -> bool {
    let pat = pattern.trim();
    let dom = domain.trim();
    if pat == "*" || pat.eq_ignore_ascii_case(dom) {
        return true;
    }
    if let Some(suffix) = pat.strip_prefix("*.") {
        return dom.eq_ignore_ascii_case(suffix)
            || (dom.len() > suffix.len()
                && dom.as_bytes()[dom.len() - suffix.len() - 1] == b'.'
                && ends_with_ascii_ci(dom.as_bytes(), suffix.as_bytes()));
    }
    false
}

/// Returns `true` when an HTTP header (or JSON key) name carries credentials,
/// tokens, cookies, or signing material.
pub(crate) fn is_sensitive_header_name(name: &str) -> bool {
    let trimmed = name.trim();
    if SENSITIVE_HEADER_EXACT
        .iter()
        .any(|exact| trimmed.eq_ignore_ascii_case(exact))
    {
        return true;
    }
    let bytes = trimmed.as_bytes();
    SENSITIVE_HEADER_SUBSTRINGS
        .iter()
        .any(|needle| contains_ascii_ci(bytes, needle.as_bytes()))
}

/// Returns `true` when a URL query parameter name looks like a credential,
/// token, or signature.
pub(crate) fn is_sensitive_query_param(name: &str) -> bool {
    let trimmed = name.trim();
    if SENSITIVE_QUERY_EXACT
        .iter()
        .any(|exact| trimmed.eq_ignore_ascii_case(exact))
    {
        return true;
    }
    let bytes = trimmed.as_bytes();
    SENSITIVE_QUERY_SUBSTRINGS
        .iter()
        .any(|needle| contains_ascii_ci(bytes, needle.as_bytes()))
}

/// Heuristic check for string values that look like bearer tokens, API keys,
/// or JWTs.
pub(crate) fn looks_like_secret_value(val: &str) -> bool {
    let trimmed = val.trim();
    trimmed.len() >= 16
        && (trimmed.starts_with("Bearer ")
            || trimmed.starts_with("Basic ")
            || trimmed.starts_with("sk_")
            || trimmed.starts_with("ghp_")
            || trimmed.starts_with("eyJ"))
}

/// Redact tokens in whitespace-separated text that heuristically look like
/// secrets.
pub(crate) fn redact_secrets_in_text(text: &str) -> String {
    text.split_whitespace()
        .map(|tok| {
            if looks_like_secret_value(tok) {
                REDACTED_MARKER
            } else {
                tok
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Replace any occurrence of known `secrets` (length >= 4) in `text` with
/// `[REDACTED]`.
pub(crate) fn redact_known_secrets_in_text(text: &str, secrets: &[String]) -> String {
    if text.is_empty() || secrets.is_empty() {
        return text.to_owned();
    }
    let mut sorted: Vec<&str> = secrets
        .iter()
        .map(String::as_str)
        .filter(|s| s.len() >= 4)
        .collect();
    sorted.sort_by_key(|s| std::cmp::Reverse(s.len()));
    sorted.dedup();
    let mut out = text.to_owned();
    for secret in sorted {
        if out.contains(secret) {
            out = out.replace(secret, REDACTED_MARKER);
        }
    }
    out
}

/// Recursively redact sensitive object keys and secret-looking string values
/// in a JSON document, incrementing `count` for each redacted entry.
pub(crate) fn redact_json_secrets(val: &mut Value, count: &mut usize) {
    match val {
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if is_sensitive_header_name(k) {
                    *v = Value::String(REDACTED_MARKER.into());
                    *count += 1;
                } else {
                    redact_json_secrets(v, count);
                }
            }
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                redact_json_secrets(item, count);
            }
        }
        Value::String(s) if looks_like_secret_value(s) => {
            *s = REDACTED_MARKER.into();
            *count += 1;
        }
        _ => {}
    }
}

/// Recursively redact known `secrets` (and string values under sensitive
/// header keys) from a JSON document.
pub(crate) fn redact_known_secrets_in_json(value: &mut Value, secrets: &[String]) {
    if secrets.is_empty() {
        return;
    }
    match value {
        Value::String(s) => {
            let redacted = redact_known_secrets_in_text(s, secrets);
            if redacted != *s {
                *s = redacted;
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                redact_known_secrets_in_json(item, secrets);
            }
        }
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if is_sensitive_header_name(k) && v.is_string() {
                    *v = Value::String(REDACTED_MARKER.to_owned());
                } else {
                    redact_known_secrets_in_json(v, secrets);
                }
            }
        }
        _ => {}
    }
}
