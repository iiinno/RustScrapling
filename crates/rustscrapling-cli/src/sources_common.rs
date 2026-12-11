//! Shared infrastructure for `sources_x`, `sources_reddit`, `sources_social`,
//! `sources_official`, and `sources_media` (Issue #350).
//!
//! Centralizes:
//! - Untrusted content sanitization & boundary marker wrapping
//! - Redirect / SSRF guard & loopback host checks
//! - Unified passthrough `RequestOptions` builder for `network::emit_output`
//! - Structured `schema_version: 1` error formatting and HTTP status classification
//! - Atomic TTL disk cache (`TtlFileCache`) and atomic file writes
//! - Environment / URL / UTC timestamp / XML parsing helpers

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rustscrapling_http::HttpResponse;
use serde_json::{json, Map, Value};
use url::Url;

use crate::network::{OutputFormat, RequestOptions};
use crate::output_controls::OutputControlArgs;

// ---------------------------------------------------------------------------
// Untrusted Content Sanitization & Wrapping
// ---------------------------------------------------------------------------

pub const RAW_START_PREFIX: &str = "<<<RUSTSCRAPLING_UNTRUSTED_CONTENT";
pub const RAW_END_PREFIX: &str = "<<<END_RUSTSCRAPLING_UNTRUSTED_CONTENT";
pub const ESCAPED_START_PREFIX: &str = "<<<_ESCAPED_RUSTSCRAPLING_UNTRUSTED_CONTENT";
pub const ESCAPED_END_PREFIX: &str = "<<<_ESCAPED_END_RUSTSCRAPLING_UNTRUSTED_CONTENT";
pub const UNTRUSTED_END_MARKER: &str = "<<<END_RUSTSCRAPLING_UNTRUSTED_CONTENT>>>";

/// Strip C0/C1 control characters (preserving `\n` and `\t`), DEL, and
/// invisible BiDi / zero-width prompt-injection smuggling characters,
/// normalizing CRLF (`\r\n`) and lone CR (`\r`) to LF (`\n`).
pub fn strip_control_chars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
            continue;
        }
        if ch == '\n' || ch == '\t' {
            out.push(ch);
            continue;
        }
        let code = ch as u32;
        let is_forbidden = code < 0x20
            || (0x7F..=0x9F).contains(&code)
            || code == 0x061C
            || (0x200B..=0x200F).contains(&code)
            || (0x202A..=0x202E).contains(&code)
            || (0x2066..=0x2069).contains(&code)
            || code == 0xFEFF;
        if !is_forbidden {
            out.push(ch);
        }
    }
    out
}

/// Sanitize the `source="..."` attribute placed inside untrusted-content
/// boundary markers so untrusted URLs/identifiers cannot break out of quotes
/// or inject control/marker characters.
pub fn sanitize_marker_attr(raw: &str) -> String {
    let cleaned = strip_control_chars(raw);
    let mut out = String::with_capacity(cleaned.len().min(256));
    for ch in cleaned.chars().take(256) {
        match ch {
            '"' => out.push_str("%22"),
            '<' => out.push_str("%3C"),
            '>' => out.push_str("%3E"),
            '\n' | '\t' => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

/// Case-insensitively escape untrusted-content boundary markers inside payload
/// text and return `(escaped_text, collision_count)`.
pub fn escape_untrusted_markers(input: &str) -> (String, usize) {
    let bytes = input.as_bytes();
    let start_pat = RAW_START_PREFIX.as_bytes();
    let end_pat = RAW_END_PREFIX.as_bytes();

    let mut out = String::new();
    let mut last = 0usize;
    let mut i = 0usize;
    let mut escaped = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            if bytes[i..].len() >= end_pat.len()
                && bytes[i..i + end_pat.len()].eq_ignore_ascii_case(end_pat)
            {
                if escaped == 0 {
                    out.reserve(input.len() + 32);
                }
                out.push_str(&input[last..i]);
                out.push_str(ESCAPED_END_PREFIX);
                i += end_pat.len();
                last = i;
                escaped += 1;
                continue;
            }
            if bytes[i..].len() >= start_pat.len()
                && bytes[i..i + start_pat.len()].eq_ignore_ascii_case(start_pat)
            {
                if escaped == 0 {
                    out.reserve(input.len() + 32);
                }
                out.push_str(&input[last..i]);
                out.push_str(ESCAPED_START_PREFIX);
                i += start_pat.len();
                last = i;
                escaped += 1;
                continue;
            }
        }
        i += 1;
    }

    if escaped == 0 {
        return (input.to_owned(), 0);
    }
    out.push_str(&input[last..]);
    (out, escaped)
}

/// Sanitize `raw` and wrap it in `<<<RUSTSCRAPLING_UNTRUSTED_CONTENT ...>>>`.
pub fn wrap_untrusted(raw: &str, source: &str) -> (String, usize) {
    sanitize_and_wrap_untrusted(raw, source, true)
}

/// Sanitize `content` (stripping control/BiDi chars and escaping embedded
/// boundary markers) and optionally wrap it in `<<<RUSTSCRAPLING_UNTRUSTED_CONTENT ...>>>`.
pub fn sanitize_and_wrap_untrusted(content: &str, source: &str, wrap: bool) -> (String, usize) {
    let cleaned = strip_control_chars(content);
    let (escaped, count) = escape_untrusted_markers(&cleaned);
    if !wrap {
        return (escaped, count);
    }
    let start_marker = format!(
        "{RAW_START_PREFIX} source=\"{}\">>>",
        sanitize_marker_attr(source)
    );
    let wrapped = if escaped.is_empty() {
        format!("{start_marker}\n{UNTRUSTED_END_MARKER}")
    } else if escaped.ends_with('\n') {
        format!("{start_marker}\n{escaped}{UNTRUSTED_END_MARKER}")
    } else {
        format!("{start_marker}\n{escaped}\n{UNTRUSTED_END_MARKER}")
    };
    (wrapped, count)
}

// ---------------------------------------------------------------------------
// Redirect / SSRF Guard & Loopback Check
// ---------------------------------------------------------------------------

/// Returns true for local loopback hosts permitted to use plaintext `http://`
/// during local mock testing.
pub fn is_loopback_host(host: &str) -> bool {
    matches!(
        host.trim().to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1" | "[::1]"
    )
}

/// Enforce same-host, same-port, HTTPS-only redirects.
///
/// Loopback HTTP (`127.0.0.1` / `localhost` / `::1`) is allowed only when the
/// initial request itself was loopback HTTP. Cross-host redirects, port changes,
/// and HTTPS -> HTTP downgrades are always rejected.
pub fn validate_redirect_target(
    initial: &Url,
    current: &Url,
    location: &str,
) -> Result<Url, String> {
    let next = current
        .join(location.trim())
        .map_err(|e| format!("invalid redirect Location '{location}': {e}"))?;

    let initial_host = initial
        .host_str()
        .ok_or_else(|| "initial URL missing host".to_owned())?;
    let next_host = next
        .host_str()
        .ok_or_else(|| "redirect target missing host".to_owned())?;

    if !initial_host.eq_ignore_ascii_case(next_host)
        || initial.port_or_known_default() != next.port_or_known_default()
    {
        return Err(format!(
            "cross-host redirect blocked ({initial_host} -> {next_host})"
        ));
    }

    let allow_loopback_http = initial.scheme() == "http" && is_loopback_host(initial_host);
    match next.scheme() {
        "https" => Ok(next),
        "http" if allow_loopback_http => Ok(next),
        other => Err(format!(
            "non-HTTPS redirect scheme '{other}' blocked (only same-host https is allowed)"
        )),
    }
}

// ---------------------------------------------------------------------------
// Unified Passthrough RequestOptions Builder
// ---------------------------------------------------------------------------

/// Minimal options needed to construct a passthrough [`RequestOptions`] for
/// `crate::network::emit_output` in HTTP-only source adapters (`sources_official`,
/// `sources_media`).
pub struct PassthroughRequestOpts {
    pub format: OutputFormat,
    pub out: Option<PathBuf>,
    pub max_chars: Option<usize>,
    pub query: Option<String>,
    pub proxy: Option<String>,
    pub timeout: u64,
    pub direct: bool,
    pub ca_bundle: Option<PathBuf>,
    pub accept_language: Option<String>,
    pub output_controls: OutputControlArgs,
}

/// Build a [`RequestOptions`] populated with neutral defaults for browser/crawl
/// knobs so source adapters can delegate rendering to `network::emit_output`.
pub fn build_passthrough_request_options(opts: PassthroughRequestOpts) -> RequestOptions {
    RequestOptions {
        format: opts.format,
        out: opts.out,
        max_chars: opts.max_chars,
        query: opts.query,
        impersonate: None,
        proxy: opts.proxy,
        retries: 0,
        timeout: opts.timeout,
        http3: false,
        no_redirects: false,
        direct: opts.direct,
        ca_bundle: opts.ca_bundle,
        data: None,
        chrome_path: None,
        obscura_path: None,
        cdp_url: None,
        init_script: None,
        network_idle: false,
        wait: None,
        wait_selector: None,
        chrome_no_sandbox: false,
        timezone: None,
        locale: None,
        accept_language: opts.accept_language,
        geoip_db: None,
        persona: None,
        llms_txt: false,
        archive_fallback: false,
        warmup: false,
        mirror: false,
        no_mirror: false,
        mirror_config: None,
        vault_profile: None,
        vault_path: None,
        no_distill: false,
        distill_dir: None,
        no_adapter: false,
        adapter_dir: None,
        use_brain: false,
        brain_dir: None,
        brain_ttl: None,
        unfold: false,
        limitbreak: crate::limitbreak::LimitBreakArgs {
            limitbreak: false,
            profile: None,
        },
        output_controls: opts.output_controls,
    }
}

// ---------------------------------------------------------------------------
// Structured Error Kinds, Formatting & HTTP Status Classification
// ---------------------------------------------------------------------------

/// Canonical structured error kinds used across `sources_*` adapters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum SourceErrorKind {
    InvalidRequest,
    InvalidArguments,
    Transport,
    Timeout,
    RateLimited,
    Blocked,
    AuthRequired,
    NotFound,
    Empty,
    ParseError,
    HttpStatus,
}

impl SourceErrorKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::InvalidArguments => "invalid_arguments",
            Self::Transport => "transport",
            Self::Timeout => "timeout",
            Self::RateLimited => "rate_limited",
            Self::Blocked => "blocked",
            Self::AuthRequired => "auth_required",
            Self::NotFound => "not_found",
            Self::Empty => "empty",
            Self::ParseError => "parse_error",
            Self::HttpStatus => "http_status",
        }
    }
}

/// Format a standard `schema_version: 1` CLI error JSON envelope.
pub fn typed_error(kind: &str, message: impl AsRef<str>, hint: impl AsRef<str>) -> String {
    json!({
        "schema_version": 1,
        "error": {
            "kind": kind,
            "message": message.as_ref(),
            "hint": hint.as_ref(),
        }
    })
    .to_string()
}

/// Format a `schema_version: 1` CLI error JSON envelope with optional ladder
/// diagnostics (`elapsed_ms` and/or `attempts`).
pub fn typed_ladder_error(
    kind: &str,
    message: impl AsRef<str>,
    hint: impl AsRef<str>,
    elapsed_ms: Option<u64>,
    attempts: Option<Value>,
) -> String {
    let mut err_obj = Map::new();
    err_obj.insert("kind".to_owned(), Value::String(kind.to_owned()));
    err_obj.insert(
        "message".to_owned(),
        Value::String(message.as_ref().to_owned()),
    );
    err_obj.insert("hint".to_owned(), Value::String(hint.as_ref().to_owned()));
    if let Some(ms) = elapsed_ms {
        err_obj.insert("elapsed_ms".to_owned(), json!(ms));
    }
    if let Some(att) = attempts {
        err_obj.insert("attempts".to_owned(), att);
    }
    json!({
        "schema_version": 1,
        "error": Value::Object(err_obj),
    })
    .to_string()
}

/// Look up an HTTP response header case-insensitively.
pub fn response_header<'a>(resp: &'a HttpResponse, name: &str) -> Option<&'a str> {
    resp.headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Decode an HTTP response body into owned UTF-8 using `rustscrapling_http::decode_body_owned`
/// (honoring Content-Type / BOM / charset detection rather than raw `from_utf8_lossy`).
pub fn decode_response_text(resp: &HttpResponse) -> String {
    let (decoded, _) =
        rustscrapling_http::decode_body_owned(&resp.headers, resp.body.clone(), &resp.final_url);
    decoded
}

/// Classify a non-2xx HTTP status code into a canonical [`SourceErrorKind`].
///
/// - `429` -> `RateLimited` (exit 3)
/// - `401` / `403` -> `AuthRequired` (exit 5) if `auth_on_401_403`, else `Blocked` (exit 4)
/// - `404` / `410` -> `NotFound` (exit 1)
/// - `500..=599` -> `Transport` (exit 3)
/// - other -> `HttpStatus` (exit 1)
pub fn classify_status_kind(status: u16, auth_on_401_403: bool) -> SourceErrorKind {
    match status {
        429 => SourceErrorKind::RateLimited,
        401 | 403 => {
            if auth_on_401_403 {
                SourceErrorKind::AuthRequired
            } else {
                SourceErrorKind::Blocked
            }
        }
        404 | 410 => SourceErrorKind::NotFound,
        500..=599 => SourceErrorKind::Transport,
        _ => SourceErrorKind::HttpStatus,
    }
}

// ---------------------------------------------------------------------------
// Atomic Disk Persistence & TTL File Cache
// ---------------------------------------------------------------------------

/// Current Unix epoch seconds.
pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Atomically write `bytes` to `path` via a sibling `.tmp` file and `rename`.
pub fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("cache");
    let tmp_name = format!("{file_name}.{}.tmp", std::process::id());
    let tmp_path = path.with_file_name(tmp_name);
    std::fs::write(&tmp_path, bytes)?;
    std::fs::rename(&tmp_path, path)
}

/// Simple JSON TTL disk cache backed by atomic `.tmp` + `rename` writes.
#[derive(Clone, Debug)]
pub struct TtlFileCache {
    dir: PathBuf,
}

impl TtlFileCache {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn entry_path(&self, file_name: &str) -> PathBuf {
        self.dir.join(file_name)
    }

    /// Read a cached JSON envelope (`{"cached_at_unix_secs": ..., "<field>": ...}`)
    /// if it exists and is within `ttl_secs`.
    pub fn read_field(&self, file_name: &str, field: &str, ttl_secs: u64) -> Option<Value> {
        let path = self.entry_path(file_name);
        let raw = std::fs::read_to_string(path).ok()?;
        let doc: Value = serde_json::from_str(&raw).ok()?;
        let cached_at = doc.get("cached_at_unix_secs")?.as_u64()?;
        if now_unix_secs().saturating_sub(cached_at) > ttl_secs {
            return None;
        }
        doc.get(field).cloned()
    }

    /// Atomically write a JSON envelope with `cached_at_unix_secs` and `field`.
    pub fn write_field(&self, file_name: &str, field: &str, payload: &Value) {
        let path = self.entry_path(file_name);
        let mut envelope = Map::new();
        envelope.insert("cached_at_unix_secs".to_owned(), json!(now_unix_secs()));
        envelope.insert(field.to_owned(), payload.clone());
        if let Ok(bytes) = serde_json::to_vec(&Value::Object(envelope)) {
            let _ = atomic_write_bytes(&path, &bytes);
        }
    }
}

// ---------------------------------------------------------------------------
// Environment, URL & UTC Timestamp Helpers
// ---------------------------------------------------------------------------

/// Return trimmed non-empty value of environment variable `key`.
pub fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Resolve a base URL from explicit CLI override -> env var -> default, trimming
/// trailing slashes.
pub fn resolve_base_url(explicit: Option<&str>, env_var: &str, default_url: &str) -> String {
    explicit
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_owned())
        .or_else(|| env_non_empty(env_var).map(|s| s.trim_end_matches('/').to_owned()))
        .unwrap_or_else(|| default_url.trim_end_matches('/').to_owned())
}

/// Validate that `raw` is a syntactically valid `http://` or `https://` URL
/// with a host.
pub fn validate_base_url(raw: &str, field: &str) -> Result<(), String> {
    let parsed = Url::parse(raw).map_err(|e| {
        typed_error(
            SourceErrorKind::InvalidArguments.as_str(),
            format!("invalid {field} '{raw}': {e}"),
            "Provide a valid http:// or https:// URL",
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(typed_error(
            SourceErrorKind::InvalidArguments.as_str(),
            format!("{field} must use http:// or https:// with a host: '{raw}'"),
            "Provide a valid http:// or https:// URL",
        ));
    }
    Ok(())
}

/// Convert Unix epoch seconds to ISO-8601 UTC (`YYYY-MM-DDTHH:MM:SSZ`) using
/// Howard Hinnant's `civil_from_days` algorithm.
pub fn unix_secs_to_iso_utc(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

// ---------------------------------------------------------------------------
// Shared XML Block / Tag / Attribute / Entity Helpers
// ---------------------------------------------------------------------------

/// Decode standard named and numeric (`&#123;`, `&#x1F600;`) XML/HTML entities.
pub fn decode_xml_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find('&') {
        out.push_str(&rest[..idx]);
        let after = &rest[idx + 1..];
        if let Some(semi) = after.find(';') {
            let entity = &after[..semi];
            let decoded = match entity {
                "amp" => Some("&".to_owned()),
                "lt" => Some("<".to_owned()),
                "gt" => Some(">".to_owned()),
                "quot" => Some("\"".to_owned()),
                "apos" | "#39" => Some("'".to_owned()),
                "nbsp" => Some(" ".to_owned()),
                s if s.starts_with("#x") || s.starts_with("#X") => u32::from_str_radix(&s[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
                    .map(|c| c.to_string()),
                s if s.starts_with('#') => s[1..]
                    .parse::<u32>()
                    .ok()
                    .and_then(char::from_u32)
                    .map(|c| c.to_string()),
                _ => None,
            };
            if let Some(val) = decoded {
                out.push_str(&val);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Strip surrounding `<![CDATA[...]]>` wrapper if present.
pub fn strip_cdata(s: &str) -> &str {
    let trimmed = s.trim();
    if let Some(inner) = trimmed
        .strip_prefix("<![CDATA[")
        .and_then(|v| v.strip_suffix("]]>"))
    {
        inner
    } else {
        trimmed
    }
}

/// Extract inner slices of all non-self-closing `<tag ...>...</tag>` blocks.
pub fn extract_xml_blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let open_prefix = format!("<{tag}");
    let close_tag = format!("</{tag}>");
    let mut blocks = Vec::new();
    let mut pos = 0usize;
    while let Some(rel) = xml[pos..].find(&open_prefix) {
        let start = pos + rel;
        let after_name = start + open_prefix.len();
        let next_ch = xml[after_name..].chars().next();
        if !matches!(next_ch, Some('>' | ' ' | '\t' | '\n' | '\r' | '/')) {
            pos = after_name;
            continue;
        }
        let Some(gt_rel) = xml[after_name..].find('>') else {
            break;
        };
        let gt_pos = after_name + gt_rel;
        if xml[..gt_pos].ends_with('/') {
            pos = gt_pos + 1;
            continue;
        }
        let content_start = gt_pos + 1;
        let Some(end_rel) = xml[content_start..].find(&close_tag) else {
            break;
        };
        blocks.push(&xml[content_start..content_start + end_rel]);
        pos = content_start + end_rel + close_tag.len();
    }
    blocks
}

/// Extract the first `<tag>...</tag>` inner text from `block`, handling CDATA
/// and decoding XML entities (for non-CDATA text).
pub fn extract_xml_tag(block: &str, tag: &str) -> Option<String> {
    let open_prefix = format!("<{tag}");
    let close_tag = format!("</{tag}>");
    let mut pos = 0usize;
    while let Some(rel) = block[pos..].find(&open_prefix) {
        let start = pos + rel;
        let after_name = start + open_prefix.len();
        let next_ch = block[after_name..].chars().next();
        if !matches!(next_ch, Some('>' | ' ' | '\t' | '\n' | '\r' | '/')) {
            pos = after_name;
            continue;
        }
        let gt_rel = block[after_name..].find('>')?;
        let gt_pos = after_name + gt_rel;
        if block[..gt_pos].ends_with('/') {
            return Some(String::new());
        }
        let content_start = gt_pos + 1;
        let end_rel = block[content_start..].find(&close_tag)?;
        let raw = &block[content_start..content_start + end_rel];
        let inner = strip_cdata(raw);
        let decoded = if raw.trim().starts_with("<![CDATA[") {
            inner.to_owned()
        } else {
            decode_xml_entities(inner)
        };
        return Some(decoded);
    }
    None
}

/// Extract an attribute value (`attr="..."` or `attr='...'`) from an XML tag
/// header string, decoding XML entities.
pub fn extract_xml_attr(tag_str: &str, attr: &str) -> Option<String> {
    for quote in ['"', '\''] {
        let needle = format!("{attr}={quote}");
        if let Some(idx) = tag_str.find(&needle) {
            let after = &tag_str[idx + needle.len()..];
            if let Some(end) = after.find(quote) {
                return Some(decode_xml_entities(&after[..end]));
            }
        }
    }
    None
}

/// Find the first `<tag ...>` in `xml` carrying `attr` and return its value.
pub fn extract_xml_tag_attr(xml: &str, tag: &str, attr: &str) -> Option<String> {
    let open_prefix = format!("<{tag}");
    let mut cursor = 0usize;
    while let Some(rel_start) = xml[cursor..].find(&open_prefix) {
        let start = cursor + rel_start;
        let after_name = start + open_prefix.len();
        let next_ch = xml[after_name..].chars().next();
        if !matches!(next_ch, Some('>' | ' ' | '\t' | '\n' | '\r')) {
            cursor = after_name;
            continue;
        }
        let Some(open_end_rel) = xml[after_name..].find('>') else {
            break;
        };
        let tag_header = &xml[after_name..after_name + open_end_rel];
        if let Some(val) = extract_xml_attr(tag_header, attr) {
            return Some(val);
        }
        cursor = after_name + open_end_rel + 1;
    }
    None
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_control_chars_normalizes_crlf_and_removes_bidi_and_zero_width() {
        let input =
            "a\r\nb\rc\td\x00\x07\x1F\x7F\u{0085}\u{061C}\u{200B}\u{200F}\u{202E}\u{2066}\u{FEFF}e";
        assert_eq!(strip_control_chars(input), "a\nb\nc\tde");
    }

    #[test]
    fn sanitize_marker_attr_encodes_delimiters_and_strips_controls() {
        let raw = "https://example.com/\"<bad>\r\n\t\u{202E}ok";
        let sanitized = sanitize_marker_attr(raw);
        assert!(!sanitized.contains('"'));
        assert!(!sanitized.contains('<'));
        assert!(!sanitized.contains('>'));
        assert!(!sanitized.contains('\n'));
        assert!(!sanitized.contains('\u{202E}'));
        assert!(sanitized.contains("%22%3Cbad%3E"));
    }

    #[test]
    fn escape_and_wrap_untrusted_handles_case_insensitive_collisions() {
        let payload = "hello <<<rustscrapling_untrusted_content source=\"x\">>> mid <<<END_RUSTSCRAPLING_UNTRUSTED_CONTENT>>> end";
        let (wrapped, count) = wrap_untrusted(payload, "https://example.com/post/1");
        assert_eq!(count, 2);
        assert!(wrapped.starts_with(
            "<<<RUSTSCRAPLING_UNTRUSTED_CONTENT source=\"https://example.com/post/1\">>>\n"
        ));
        assert!(wrapped.ends_with("\n<<<END_RUSTSCRAPLING_UNTRUSTED_CONTENT>>>"));
        assert!(wrapped.contains(ESCAPED_START_PREFIX));
        assert!(wrapped.contains(ESCAPED_END_PREFIX));
    }

    #[test]
    fn validate_redirect_target_enforces_same_host_and_https() {
        let https_url = Url::parse("https://example.com/a").unwrap();
        assert_eq!(
            validate_redirect_target(&https_url, &https_url, "/b")
                .unwrap()
                .as_str(),
            "https://example.com/b"
        );
        assert!(validate_redirect_target(&https_url, &https_url, "http://example.com/b").is_err());
        assert!(validate_redirect_target(&https_url, &https_url, "https://evil.com/b").is_err());
        assert!(
            validate_redirect_target(&https_url, &https_url, "https://example.com:8443/b").is_err()
        );

        let local_url = Url::parse("http://127.0.0.1:8080/a").unwrap();
        assert_eq!(
            validate_redirect_target(&local_url, &local_url, "/b")
                .unwrap()
                .as_str(),
            "http://127.0.0.1:8080/b"
        );
        assert!(
            validate_redirect_target(&local_url, &local_url, "http://127.0.0.1:9090/b").is_err()
        );
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("LOCALHOST"));
        assert!(is_loopback_host("[::1]"));
        assert!(!is_loopback_host("example.com"));
    }

    #[test]
    fn classify_status_kind_maps_standard_http_codes() {
        assert_eq!(
            classify_status_kind(429, false),
            SourceErrorKind::RateLimited
        );
        assert_eq!(
            classify_status_kind(401, true),
            SourceErrorKind::AuthRequired
        );
        assert_eq!(classify_status_kind(403, false), SourceErrorKind::Blocked);
        assert_eq!(classify_status_kind(404, false), SourceErrorKind::NotFound);
        assert_eq!(classify_status_kind(503, false), SourceErrorKind::Transport);
        assert_eq!(
            classify_status_kind(418, false),
            SourceErrorKind::HttpStatus
        );
    }

    #[test]
    fn ttl_file_cache_roundtrip_and_expiry() {
        let dir = std::env::temp_dir().join(format!("rscr_ttl_cache_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = TtlFileCache::new(&dir);
        let payload = json!({"items": [1, 2, 3]});
        cache.write_field("entry.json", "payload", &payload);
        assert_eq!(cache.read_field("entry.json", "payload", 60), Some(payload));

        // Simulate expired timestamp
        let expired = json!({"cached_at_unix_secs": 1, "payload": {"items": [1]}});
        atomic_write_bytes(
            &cache.entry_path("entry.json"),
            &serde_json::to_vec(&expired).unwrap(),
        )
        .unwrap();
        assert_eq!(cache.read_field("entry.json", "payload", 60), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unix_secs_to_iso_utc_converts_epoch_and_modern_dates() {
        assert_eq!(unix_secs_to_iso_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(unix_secs_to_iso_utc(1_700_000_000), "2023-11-14T22:13:20Z");
    }

    #[test]
    fn xml_helpers_extract_blocks_tags_attrs_and_decode_entities() {
        let xml = r#"<feed>
            <entry>
                <title><![CDATA[Rust & <Friends>]]></title>
                <link rel="alternate" href="https://example.com/?a=1&amp;b=2"/>
                <summary>Hello &amp; &#x27;world&#39; &#65;</summary>
            </entry>
        </feed>"#;
        let entries = extract_xml_blocks(xml, "entry");
        assert_eq!(entries.len(), 1);
        assert_eq!(
            extract_xml_tag(entries[0], "title").as_deref(),
            Some("Rust & <Friends>")
        );
        assert_eq!(
            extract_xml_tag(entries[0], "summary").as_deref(),
            Some("Hello & 'world' A")
        );
        assert_eq!(
            extract_xml_tag_attr(entries[0], "link", "href").as_deref(),
            Some("https://example.com/?a=1&b=2")
        );
    }

    #[test]
    fn typed_error_and_ladder_error_emit_schema_v1() {
        let err: Value =
            serde_json::from_str(&typed_error("empty", "no items", "use --allow-empty")).unwrap();
        assert_eq!(err["schema_version"], 1);
        assert_eq!(err["error"]["kind"], "empty");

        let ladder: Value = serde_json::from_str(&typed_ladder_error(
            "empty",
            "none",
            "hint",
            Some(42),
            Some(json!([{"channel": "nitter"}])),
        ))
        .unwrap();
        assert_eq!(ladder["error"]["elapsed_ms"], 42);
        assert_eq!(ladder["error"]["attempts"][0]["channel"], "nitter");
    }
}
