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

/// Escape `&`, `<`, `>`, `"`, and `'` for safe inclusion in HTML text or
/// attribute values.
pub(crate) fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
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
    let pat = pattern.trim().to_ascii_lowercase();
    let dom = domain.trim().to_ascii_lowercase();
    if pat == "*" || pat == dom {
        return true;
    }
    if let Some(suffix) = pat.strip_prefix("*.") {
        return domain_matches(&dom, suffix);
    }
    false
}

/// Returns `true` when an HTTP header (or JSON key) name carries credentials,
/// tokens, cookies, or signing material.
pub(crate) fn is_sensitive_header_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if SENSITIVE_HEADER_EXACT.contains(&lower.as_str()) {
        return true;
    }
    SENSITIVE_HEADER_SUBSTRINGS
        .iter()
        .any(|needle| lower.contains(needle))
}

/// Returns `true` when a URL query parameter name looks like a credential,
/// token, or signature.
pub(crate) fn is_sensitive_query_param(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if SENSITIVE_QUERY_EXACT.contains(&lower.as_str()) {
        return true;
    }
    SENSITIVE_QUERY_SUBSTRINGS
        .iter()
        .any(|needle| lower == *needle || lower.contains(needle))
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
