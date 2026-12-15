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

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};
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

/// Lookup table of bytes that may start a forbidden control/BiDi sequence or `\r`:
/// - `0x00..=0x1F` except `\n` (`0x0A`) and `\t` (`0x09`)
/// - `0x7F` (DEL)
/// - `0xC2` (UTF-8 lead for U+0080..=U+009F)
/// - `0xD8` (UTF-8 lead for U+061C Arabic Letter Mark)
/// - `0xE2` (UTF-8 lead for U+200B..=U+200F, U+202A..=U+202E, U+2066..=U+2069)
/// - `0xEF` (UTF-8 lead for U+FEFF BOM)
const STRIP_CANDIDATE_BYTE: [bool; 256] = {
    let mut table = [false; 256];
    let mut b = 0usize;
    while b < 0x20 {
        if b != b'\n' as usize && b != b'\t' as usize {
            table[b] = true;
        }
        b += 1;
    }
    table[0x7F] = true;
    table[0xC2] = true;
    table[0xD8] = true;
    table[0xE2] = true;
    table[0xEF] = true;
    table
};

/// Single-pass zero-allocation (when clean) control/BiDi stripper returning `Cow`.
#[inline]
pub(crate) fn strip_control_chars_cow(input: &str) -> Cow<'_, str> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    // Fast-path scan: avoid allocation entirely when input is clean.
    while i < len {
        let b = bytes[i];
        if !STRIP_CANDIDATE_BYTE[b as usize] {
            i += 1;
            continue;
        }
        match b {
            0x00..=0x1F | 0x7F => break,
            0xC2 => {
                if bytes[i + 1] <= 0x9F {
                    break;
                }
                i += 2;
            }
            0xD8 => {
                if bytes[i + 1] == 0x9C {
                    break;
                }
                i += 2;
            }
            0xE2 => {
                let b1 = bytes[i + 1];
                let b2 = bytes[i + 2];
                if (b1 == 0x80 && ((0x8B..=0x8F).contains(&b2) || (0xAA..=0xAE).contains(&b2)))
                    || (b1 == 0x81 && (0xA6..=0xA9).contains(&b2))
                {
                    break;
                }
                i += 3;
            }
            0xEF => {
                if bytes[i + 1] == 0xBB && bytes[i + 2] == 0xBF {
                    break;
                }
                i += 3;
            }
            _ => i += 1,
        }
    }

    if i == len {
        return Cow::Borrowed(input);
    }

    // Slow path: copy clean spans with `push_str` and skip/normalize dirty bytes.
    let mut out = String::with_capacity(len);
    out.push_str(&input[..i]);
    let mut last = i;

    while i < len {
        let b = bytes[i];
        if !STRIP_CANDIDATE_BYTE[b as usize] {
            i += 1;
            continue;
        }
        match b {
            b'\r' => {
                out.push_str(&input[last..i]);
                out.push('\n');
                if i + 1 < len && bytes[i + 1] == b'\n' {
                    i += 2;
                } else {
                    i += 1;
                }
                last = i;
            }
            0x00..=0x1F | 0x7F => {
                out.push_str(&input[last..i]);
                i += 1;
                last = i;
            }
            0xC2 => {
                if bytes[i + 1] <= 0x9F {
                    out.push_str(&input[last..i]);
                    i += 2;
                    last = i;
                } else {
                    i += 2;
                }
            }
            0xD8 => {
                if bytes[i + 1] == 0x9C {
                    out.push_str(&input[last..i]);
                    i += 2;
                    last = i;
                } else {
                    i += 2;
                }
            }
            0xE2 => {
                let b1 = bytes[i + 1];
                let b2 = bytes[i + 2];
                if (b1 == 0x80 && ((0x8B..=0x8F).contains(&b2) || (0xAA..=0xAE).contains(&b2)))
                    || (b1 == 0x81 && (0xA6..=0xA9).contains(&b2))
                {
                    out.push_str(&input[last..i]);
                    i += 3;
                    last = i;
                } else {
                    i += 3;
                }
            }
            0xEF => {
                if bytes[i + 1] == 0xBB && bytes[i + 2] == 0xBF {
                    out.push_str(&input[last..i]);
                    i += 3;
                    last = i;
                } else {
                    i += 3;
                }
            }
            _ => i += 1,
        }
    }

    out.push_str(&input[last..]);
    Cow::Owned(out)
}

/// Strip C0/C1 control characters (preserving `\n` and `\t`), DEL, and
/// invisible BiDi / zero-width prompt-injection smuggling characters,
/// normalizing CRLF (`\r\n`) and lone CR (`\r`) to LF (`\n`).
pub fn strip_control_chars(input: &str) -> String {
    strip_control_chars_cow(input).into_owned()
}

fn sanitize_marker_attr_into(raw: &str, out: &mut String) {
    let cleaned = strip_control_chars_cow(raw);
    for ch in cleaned.chars().take(256) {
        match ch {
            '"' => out.push_str("%22"),
            '<' => out.push_str("%3C"),
            '>' => out.push_str("%3E"),
            '\n' | '\t' => out.push(' '),
            c => out.push(c),
        }
    }
}

/// Sanitize the `source="..."` attribute placed inside untrusted-content
/// boundary markers so untrusted URLs/identifiers cannot break out of quotes
/// or inject control/marker characters.
#[allow(dead_code)]
pub fn sanitize_marker_attr(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(256));
    sanitize_marker_attr_into(raw, &mut out);
    out
}

/// Zero-allocation (when clean) marker escaper using `find('<')` jumps.
#[inline]
pub(crate) fn escape_untrusted_markers_cow(input: &str) -> (Cow<'_, str>, usize) {
    let bytes = input.as_bytes();
    let start_pat = RAW_START_PREFIX.as_bytes();
    let end_pat = RAW_END_PREFIX.as_bytes();
    let min_pat = start_pat.len().min(end_pat.len());
    if bytes.len() < min_pat {
        return (Cow::Borrowed(input), 0);
    }

    let mut out = String::new();
    let mut last = 0usize;
    let mut pos = 0usize;
    let mut escaped = 0usize;

    while let Some(rel) = input[pos..].find('<') {
        let i = pos + rel;
        let rem = &bytes[i..];
        if rem.len() < min_pat {
            break;
        }
        if rem[1] == b'<' && rem[2] == b'<' {
            if rem.len() >= end_pat.len() && rem[..end_pat.len()].eq_ignore_ascii_case(end_pat) {
                if escaped == 0 {
                    out.reserve(input.len() + 32);
                }
                out.push_str(&input[last..i]);
                out.push_str(ESCAPED_END_PREFIX);
                pos = i + end_pat.len();
                last = pos;
                escaped += 1;
                continue;
            }
            if rem.len() >= start_pat.len()
                && rem[..start_pat.len()].eq_ignore_ascii_case(start_pat)
            {
                if escaped == 0 {
                    out.reserve(input.len() + 32);
                }
                out.push_str(&input[last..i]);
                out.push_str(ESCAPED_START_PREFIX);
                pos = i + start_pat.len();
                last = pos;
                escaped += 1;
                continue;
            }
        }
        pos = i + 1;
    }

    if escaped == 0 {
        return (Cow::Borrowed(input), 0);
    }
    out.push_str(&input[last..]);
    (Cow::Owned(out), escaped)
}

/// Case-insensitively escape untrusted-content boundary markers inside payload
/// text and return `(escaped_text, collision_count)`.
#[allow(dead_code)]
pub fn escape_untrusted_markers(input: &str) -> (String, usize) {
    let (cow, count) = escape_untrusted_markers_cow(input);
    (cow.into_owned(), count)
}

/// Sanitize a `String` field in place with zero allocations when already clean.
#[inline]
pub(crate) fn sanitize_untrusted_in_place(field: &mut String) -> usize {
    let cleaned = strip_control_chars_cow(field);
    match cleaned {
        Cow::Borrowed(_) => {
            let (escaped, count) = escape_untrusted_markers_cow(field);
            if let Cow::Owned(s) = escaped {
                *field = s;
            }
            count
        }
        Cow::Owned(cleaned_str) => {
            let (escaped, count) = escape_untrusted_markers_cow(&cleaned_str);
            *field = match escaped {
                Cow::Borrowed(_) => cleaned_str,
                Cow::Owned(s) => s,
            };
            count
        }
    }
}

/// Sanitize `raw` and wrap it in `<<<RUSTSCRAPLING_UNTRUSTED_CONTENT ...>>>`.
pub fn wrap_untrusted(raw: &str, source: &str) -> (String, usize) {
    sanitize_and_wrap_untrusted(raw, source, true)
}

/// Sanitize `content` (stripping control/BiDi chars and escaping embedded
/// boundary markers) and optionally wrap it in `<<<RUSTSCRAPLING_UNTRUSTED_CONTENT ...>>>`.
pub fn sanitize_and_wrap_untrusted(content: &str, source: &str, wrap: bool) -> (String, usize) {
    let cleaned = strip_control_chars_cow(content);
    let (escaped, count) = escape_untrusted_markers_cow(&cleaned);
    if !wrap {
        let out = match escaped {
            Cow::Owned(s) => s,
            Cow::Borrowed(_) => cleaned.into_owned(),
        };
        return (out, count);
    }
    let escaped_str: &str = &escaped;
    let cap = RAW_START_PREFIX.len()
        + 14
        + source.len().min(256)
        + escaped_str.len()
        + UNTRUSTED_END_MARKER.len()
        + 2;
    let mut wrapped = String::with_capacity(cap);
    wrapped.push_str(RAW_START_PREFIX);
    wrapped.push_str(" source=\"");
    sanitize_marker_attr_into(source, &mut wrapped);
    wrapped.push_str("\">>>\n");
    if !escaped_str.is_empty() {
        wrapped.push_str(escaped_str);
        if !escaped_str.ends_with('\n') {
            wrapped.push('\n');
        }
    }
    wrapped.push_str(UNTRUSTED_END_MARKER);
    (wrapped, count)
}

// ---------------------------------------------------------------------------
// Redirect / SSRF Guard & Loopback Check
// ---------------------------------------------------------------------------

/// Returns true for local loopback hosts permitted to use plaintext `http://`
/// during local mock testing.
pub fn is_loopback_host(host: &str) -> bool {
    let h = host.trim();
    h == "127.0.0.1" || h == "::1" || h == "[::1]" || h.eq_ignore_ascii_case("localhost")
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

/// Decode a single XML/HTML entity name (without leading `&` or trailing `;`).
#[inline]
pub(crate) fn decode_xml_entity_char(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" | "#39" => Some('\''),
        "nbsp" => Some(' '),
        s if s.starts_with("#x") || s.starts_with("#X") => u32::from_str_radix(&s[2..], 16)
            .ok()
            .and_then(char::from_u32),
        s if s.starts_with('#') => s[1..].parse::<u32>().ok().and_then(char::from_u32),
        _ => None,
    }
}

/// Zero-allocation (when no `&` is present) XML/HTML entity decoder.
#[inline]
pub(crate) fn decode_xml_entities_cow(input: &str) -> Cow<'_, str> {
    let Some(first_amp) = input.find('&') else {
        return Cow::Borrowed(input);
    };
    let mut out = String::with_capacity(input.len());
    out.push_str(&input[..first_amp]);
    let mut rest = &input[first_amp..];
    while let Some(idx) = rest.find('&') {
        out.push_str(&rest[..idx]);
        let after = &rest[idx + 1..];
        let search_bound = after.len().min(12);
        if let Some(semi) = after.as_bytes()[..search_bound]
            .iter()
            .position(|&b| b == b';')
        {
            if let Some(ch) = decode_xml_entity_char(&after[..semi]) {
                out.push(ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// Decode standard named and numeric (`&#123;`, `&#x1F600;`) XML/HTML entities.
pub fn decode_xml_entities(input: &str) -> String {
    decode_xml_entities_cow(input).into_owned()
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

#[inline]
fn is_xml_tag_delim(b: u8, allow_slash: bool) -> bool {
    matches!(b, b'>' | b' ' | b'\t' | b'\n' | b'\r') || (allow_slash && b == b'/')
}

/// Zero-allocation byte scanner for `<tag` followed by a valid XML tag delimiter.
/// Searches directly for `tag` (Two-Way SIMD) rather than visiting every `<`.
/// Returns `after_name` (byte offset immediately after `<tag`).
#[inline]
fn find_open_xml_tag(xml: &str, tag: &str, mut pos: usize, allow_slash: bool) -> Option<usize> {
    let bytes = xml.as_bytes();
    let tlen = tag.len();
    if tlen == 0 || pos + 1 >= bytes.len() {
        return None;
    }
    pos += 1;
    while let Some(rel) = xml[pos..].find(tag) {
        let name_start = pos + rel;
        let after_name = name_start + tlen;
        if bytes[name_start - 1] == b'<'
            && after_name < bytes.len()
            && is_xml_tag_delim(bytes[after_name], allow_slash)
        {
            return Some(after_name);
        }
        pos = name_start + 1;
    }
    None
}

/// Zero-allocation byte scanner for `</tag>`. Searches directly for `tag` (Two-Way SIMD).
/// Returns byte offset of `<`.
#[inline]
fn find_close_xml_tag(xml: &str, tag: &str, mut pos: usize) -> Option<usize> {
    let bytes = xml.as_bytes();
    let tlen = tag.len();
    if tlen == 0 || pos + 2 >= bytes.len() {
        return None;
    }
    pos += 2;
    while let Some(rel) = xml[pos..].find(tag) {
        let name_start = pos + rel;
        let name_end = name_start + tlen;
        if bytes[name_start - 2] == b'<'
            && bytes[name_start - 1] == b'/'
            && name_end < bytes.len()
            && bytes[name_end] == b'>'
        {
            return Some(name_start - 2);
        }
        pos = name_start + 1;
    }
    None
}

/// Extract up to `limit` inner slices of non-self-closing `<tag ...>...</tag>` blocks.
pub(crate) fn extract_xml_blocks_limit<'a>(xml: &'a str, tag: &str, limit: usize) -> Vec<&'a str> {
    if limit == 0 {
        return Vec::new();
    }
    let close_len = tag.len() + 3; // "</" + tag + ">"
    let mut blocks = Vec::with_capacity(limit.min(32));
    let mut pos = 0usize;
    while let Some(after_name) = find_open_xml_tag(xml, tag, pos, true) {
        let Some(gt_rel) = xml[after_name..].find('>') else {
            break;
        };
        let gt_pos = after_name + gt_rel;
        if xml.as_bytes()[gt_pos - 1] == b'/' {
            pos = gt_pos + 1;
            continue;
        }
        let content_start = gt_pos + 1;
        let Some(close_pos) = find_close_xml_tag(xml, tag, content_start) else {
            break;
        };
        blocks.push(&xml[content_start..close_pos]);
        if blocks.len() >= limit {
            break;
        }
        pos = close_pos + close_len;
    }
    blocks
}

/// Extract inner slices of all non-self-closing `<tag ...>...</tag>` blocks.
pub fn extract_xml_blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    extract_xml_blocks_limit(xml, tag, usize::MAX)
}

/// Extract the first `<tag>...</tag>` inner text from `block`, handling CDATA
/// and decoding XML entities (for non-CDATA text).
pub fn extract_xml_tag(block: &str, tag: &str) -> Option<String> {
    let after_name = find_open_xml_tag(block, tag, 0, true)?;
    let gt_rel = block[after_name..].find('>')?;
    let gt_pos = after_name + gt_rel;
    if block.as_bytes()[gt_pos - 1] == b'/' {
        return Some(String::new());
    }
    let content_start = gt_pos + 1;
    let close_pos = find_close_xml_tag(block, tag, content_start)?;
    let raw = &block[content_start..close_pos];
    let trimmed = raw.trim();
    if let Some(inner) = trimmed
        .strip_prefix("<![CDATA[")
        .and_then(|v| v.strip_suffix("]]>"))
    {
        Some(inner.to_owned())
    } else {
        Some(decode_xml_entities(trimmed))
    }
}

/// Zero-allocation helper to extract an attribute value (`attr="..."` or `attr='...'`)
/// as a raw slice (double-quoted match takes precedence over single-quoted).
#[inline]
pub(crate) fn extract_xml_attr_raw<'a>(tag_str: &'a str, attr: &str) -> Option<&'a str> {
    let bytes = tag_str.as_bytes();
    let alen = attr.len();
    let mut single_fallback: Option<&'a str> = None;
    let mut pos = 0usize;
    while let Some(rel) = tag_str[pos..].find(attr) {
        let after_attr = pos + rel + alen;
        if after_attr + 1 < bytes.len() && bytes[after_attr] == b'=' {
            let q = bytes[after_attr + 1];
            if q == b'"' {
                let val_start = after_attr + 2;
                if let Some(end) = tag_str[val_start..].find('"') {
                    return Some(&tag_str[val_start..val_start + end]);
                }
            } else if q == b'\'' && single_fallback.is_none() {
                let val_start = after_attr + 2;
                if let Some(end) = tag_str[val_start..].find('\'') {
                    single_fallback = Some(&tag_str[val_start..val_start + end]);
                }
            }
        }
        pos = after_attr;
    }
    single_fallback
}

/// Extract an attribute value (`attr="..."` or `attr='...'`) from an XML tag
/// header string, decoding XML entities.
pub fn extract_xml_attr(tag_str: &str, attr: &str) -> Option<String> {
    extract_xml_attr_raw(tag_str, attr).map(decode_xml_entities)
}

/// Find the first `<tag ...>` in `xml` carrying `attr` and return its value.
pub fn extract_xml_tag_attr(xml: &str, tag: &str, attr: &str) -> Option<String> {
    let mut cursor = 0usize;
    while let Some(after_name) = find_open_xml_tag(xml, tag, cursor, false) {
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
// Fast In-Memory Mirror Circuit-Breaker & Health Scoring
// ---------------------------------------------------------------------------

/// Current Unix timestamp in milliseconds.
pub fn now_unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Clone, Debug)]
pub struct CircuitBreakerConfig {
    /// Number of consecutive non-severe failures required to trip the circuit.
    pub failure_threshold: u32,
    /// Base cooldown duration in milliseconds when circuit opens.
    pub base_cooldown_ms: u64,
    /// Maximum exponential-backoff cooldown duration in milliseconds.
    pub max_cooldown_ms: u64,
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: 2,
            base_cooldown_ms: 30_000,
            max_cooldown_ms: 300_000,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct MirrorHealthSnapshot {
    pub consecutive_failures: u32,
    pub total_successes: u64,
    pub total_failures: u64,
    pub ewma_latency_ms: Option<u64>,
    pub open_until_ms: u64,
    pub last_error: Option<String>,
}

/// Lock-light in-memory circuit-breaker & latency-weighted health tracker for
/// upstream SNS/API mirrors. Dead or rate-limited mirrors are skipped in <1 ms
/// instead of burning 5–10 s sequential timeouts.
pub struct MirrorCircuitBreaker {
    cfg: CircuitBreakerConfig,
    entries: RwLock<HashMap<String, MirrorHealthSnapshot>>,
}

impl MirrorCircuitBreaker {
    pub fn new(cfg: CircuitBreakerConfig) -> Self {
        Self {
            cfg,
            entries: RwLock::new(HashMap::new()),
        }
    }

    /// Returns `true` if `key` is currently tripped open (dead/rate-limited).
    pub fn is_open(&self, key: &str) -> bool {
        let now = now_unix_millis();
        let Ok(guard) = self.entries.read() else {
            return false;
        };
        guard
            .get(key)
            .is_some_and(|st| st.open_until_ms > 0 && now < st.open_until_ms)
    }

    /// Compute a `[0.0, 1.0]` health score for ordering healthy mirrors first.
    /// Open circuits score `0.0`; unseen mirrors score `1.0`.
    pub fn health_score(&self, key: &str) -> f64 {
        let now = now_unix_millis();
        let Ok(guard) = self.entries.read() else {
            return 1.0;
        };
        let Some(st) = guard.get(key) else {
            return 1.0;
        };
        if st.open_until_ms > 0 && now < st.open_until_ms {
            return 0.0;
        }
        let total = st.total_successes + st.total_failures;
        let success_rate = if total == 0 {
            1.0
        } else {
            (st.total_successes as f64) / (total as f64)
        };
        let failure_penalty = 1.0 / (1.0 + f64::from(st.consecutive_failures));
        let latency_factor = match st.ewma_latency_ms {
            Some(ms) if ms > 0 => 1.0 / (1.0 + (ms as f64) / 2500.0),
            _ => 1.0,
        };
        (0.55 * success_rate + 0.30 * failure_penalty + 0.15 * latency_factor).clamp(0.01, 1.0)
    }

    /// Return EWMA latency in milliseconds if observed.
    #[cfg(test)]
    pub fn ewma_latency_ms(&self, key: &str) -> Option<u64> {
        let guard = self.entries.read().ok()?;
        guard.get(key)?.ewma_latency_ms
    }

    /// Record a successful mirror response and close any open circuit.
    pub fn record_success(&self, key: &str, latency_ms: u64) {
        if let Ok(mut guard) = self.entries.write() {
            let st = guard.entry(key.to_owned()).or_default();
            st.consecutive_failures = 0;
            st.total_successes = st.total_successes.saturating_add(1);
            st.open_until_ms = 0;
            st.last_error = None;
            st.ewma_latency_ms = Some(match st.ewma_latency_ms {
                Some(prev) => ((prev as f64) * 0.7 + (latency_ms as f64) * 0.3).round() as u64,
                None => latency_ms,
            });
        }
    }

    /// Record a mirror failure. When `severe` is `true` (timeout/transport,
    /// 429 rate-limit, bot-wall, 5xx) or `consecutive_failures >= threshold`,
    /// the circuit opens with exponential backoff.
    pub fn record_failure(&self, key: &str, reason: impl Into<String>, severe: bool) {
        let now = now_unix_millis();
        if let Ok(mut guard) = self.entries.write() {
            let st = guard.entry(key.to_owned()).or_default();
            st.consecutive_failures = st.consecutive_failures.saturating_add(1);
            st.total_failures = st.total_failures.saturating_add(1);
            st.last_error = Some(reason.into());
            if severe || st.consecutive_failures >= self.cfg.failure_threshold {
                let shift = st.consecutive_failures.saturating_sub(1).min(6);
                let backoff = self
                    .cfg
                    .base_cooldown_ms
                    .saturating_mul(1u64 << shift)
                    .min(self.cfg.max_cooldown_ms);
                st.open_until_ms = now.saturating_add(backoff);
            }
        }
    }

    /// Return a cloned snapshot for diagnostics/tests.
    #[cfg(test)]
    fn health_snapshot(&self, key: &str) -> Option<MirrorHealthSnapshot> {
        self.entries.read().ok()?.get(key).cloned()
    }
}

/// Process-wide mirror circuit breaker keyed by `(origin|channel)` so distinct
/// endpoints and loopback test servers never collide.
pub fn global_mirror_breaker() -> &'static MirrorCircuitBreaker {
    static GLOBAL: OnceLock<MirrorCircuitBreaker> = OnceLock::new();
    GLOBAL.get_or_init(|| MirrorCircuitBreaker::new(CircuitBreakerConfig::default()))
}

// ---------------------------------------------------------------------------
// Structured HTML Metadata Extraction (JSON-LD, __NEXT_DATA__, OGP, Meta)
// ---------------------------------------------------------------------------

/// Structured post/article extracted from JS-gated or login-nag SNS HTML pages
/// via `__NEXT_DATA__`, JSON-LD, inline Meta/Threads JSON, or OGP/meta tags.
#[derive(Clone, Debug, Default)]
pub struct ExtractedPagePost {
    pub title: Option<String>,
    pub text: String,
    pub author: Option<String>,
    pub author_handle: Option<String>,
    pub created_at: Option<String>,
    pub tags: Vec<String>,
    pub links: Vec<String>,
    pub media_urls: Vec<String>,
    pub metrics: BTreeMap<String, Value>,
    pub extraction_source: String,
}

#[inline]
pub(crate) fn find_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    let nlen = n.len();
    if nlen > h.len() {
        return None;
    }
    let first = n[0];
    // Fast path: when first byte is non-alphabetic ASCII (e.g. '<', '/', etc.),
    // jump directly via stdlib's SIMD/memchr `str::find`.
    if first < 0x80 && !first.is_ascii_alphabetic() {
        let first_ch = first as char;
        let mut pos = 0usize;
        let max_start = h.len() - nlen;
        while let Some(rel) = haystack[pos..].find(first_ch) {
            let idx = pos + rel;
            if idx > max_start {
                return None;
            }
            if h[idx + 1..idx + nlen].eq_ignore_ascii_case(&n[1..]) {
                return Some(idx);
            }
            pos = idx + 1;
        }
        return None;
    }
    let first_lo = first.to_ascii_lowercase();
    let rest = &n[1..];
    let limit = h.len() - nlen;
    let mut i = 0usize;
    while i <= limit {
        if (h[i] | 0x20) == first_lo && h[i + 1..i + nlen].eq_ignore_ascii_case(rest) {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Extract `<script id="__NEXT_DATA__" ...>...</script>` JSON from HTML.
pub fn extract_next_data_json(html: &str) -> Option<Value> {
    let mut cursor = 0usize;
    while let Some(rel) = find_ascii_ci(&html[cursor..], "<script") {
        let start = cursor + rel;
        let gt_rel = html[start..].find('>')?;
        let open_tag = &html[start..start + gt_rel + 1];
        let body_start = start + gt_rel + 1;
        let close_rel = find_ascii_ci(&html[body_start..], "</script>")?;
        let body = &html[body_start..body_start + close_rel];
        if open_tag.contains("__NEXT_DATA__") {
            let trimmed = body.trim();
            if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                return Some(val);
            }
        }
        cursor = body_start + close_rel + "</script>".len();
    }
    None
}

/// Extract all `<script type="application/ld+json">...</script>` JSON objects
/// from HTML (flattening top-level arrays and `@graph` arrays).
pub fn extract_json_ld_blocks(html: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel) = find_ascii_ci(&html[cursor..], "<script") {
        let start = cursor + rel;
        let Some(gt_rel) = html[start..].find('>') else {
            break;
        };
        let open_tag = &html[start..start + gt_rel + 1];
        let body_start = start + gt_rel + 1;
        let Some(close_rel) = find_ascii_ci(&html[body_start..], "</script>") else {
            break;
        };
        let body = html[body_start..body_start + close_rel].trim();
        if find_ascii_ci(open_tag, "application/ld+json").is_some() {
            if let Ok(val) = serde_json::from_str::<Value>(body) {
                flatten_json_ld_value(val, &mut out);
            }
        }
        cursor = body_start + close_rel + "</script>".len();
    }
    out
}

fn flatten_json_ld_value(val: Value, out: &mut Vec<Value>) {
    match val {
        Value::Array(arr) => {
            for item in arr {
                flatten_json_ld_value(item, out);
            }
        }
        Value::Object(ref map) => {
            if let Some(graph) = map.get("@graph").and_then(Value::as_array) {
                for item in graph {
                    flatten_json_ld_value(item.clone(), out);
                }
            }
            out.push(val);
        }
        _ => {}
    }
}

/// Extract Open Graph (`og:*`), Twitter Card (`twitter:*`), Article (`article:*`),
/// and standard HTML `<meta>` tags into a lowercase-keyed map.
pub fn extract_ogp_meta(html: &str) -> BTreeMap<String, String> {
    let mut meta = BTreeMap::new();
    let mut cursor = 0usize;
    while let Some(rel) = find_ascii_ci(&html[cursor..], "<meta") {
        let start = cursor + rel;
        let after = start + 5;
        let next_ch = html[after..].chars().next();
        if !matches!(next_ch, Some(' ' | '\t' | '\n' | '\r')) {
            cursor = after;
            continue;
        }
        let Some(gt_rel) = html[after..].find('>') else {
            break;
        };
        let tag = &html[after..after + gt_rel];
        let key = extract_xml_attr(tag, "property")
            .or_else(|| extract_xml_attr(tag, "name"))
            .map(|k| k.trim().to_ascii_lowercase());
        let content = extract_xml_attr(tag, "content").map(|v| v.trim().to_owned());
        if let (Some(k), Some(v)) = (key, content) {
            if !k.is_empty() && !v.is_empty() {
                meta.entry(k).or_insert(v);
            }
        }
        cursor = after + gt_rel + 1;
    }
    meta
}

fn strip_html_tags_basic(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_tag = false;
    for ch in raw.chars() {
        match ch {
            '<' => {
                in_tag = true;
                out.push(' ');
            }
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    let decoded = decode_xml_entities(&out);
    decoded
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn json_ld_is_post_type(val: &Value) -> bool {
    let matches_name = |s: &str| {
        matches!(
            s,
            "Article"
                | "BlogPosting"
                | "NewsArticle"
                | "TechArticle"
                | "SocialMediaPosting"
                | "DiscussionForumPosting"
                | "Posting"
        )
    };
    match val.get("@type") {
        Some(Value::String(s)) => matches_name(s),
        Some(Value::Array(arr)) => arr.iter().filter_map(Value::as_str).any(matches_name),
        _ => false,
    }
}

fn extract_from_next_data(next: &Value) -> Option<ExtractedPagePost> {
    let page_props = next.get("props").and_then(|p| p.get("pageProps"))?;
    // Zenn: props.pageProps.article, Note: props.pageProps.note, Generic: post/item
    let obj = page_props
        .get("article")
        .or_else(|| page_props.get("note"))
        .or_else(|| page_props.get("post"))
        .or_else(|| page_props.get("item"))
        .filter(|v| v.is_object())?;

    let title = obj
        .get("title")
        .or_else(|| obj.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let raw_body = obj
        .get("bodyHtml")
        .or_else(|| obj.get("body_html"))
        .or_else(|| obj.get("body"))
        .or_else(|| obj.get("rendered_body"))
        .or_else(|| obj.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let text = if raw_body.contains('<') && raw_body.contains('>') {
        strip_html_tags_basic(raw_body)
    } else {
        raw_body.trim().to_owned()
    };
    if text.is_empty() && title.is_none() {
        return None;
    }

    let user = obj.get("user").or_else(|| obj.get("author"));
    let author = user
        .and_then(|u| {
            u.get("name")
                .or_else(|| u.get("nickname"))
                .or_else(|| u.get("displayName"))
                .and_then(Value::as_str)
        })
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let author_handle = user
        .and_then(|u| {
            u.get("username")
                .or_else(|| u.get("urlname"))
                .or_else(|| u.get("handle"))
                .and_then(Value::as_str)
        })
        .filter(|s| !s.is_empty())
        .map(|s| format!("@{}", s.trim_start_matches('@')));

    let created_at = obj
        .get("publishedAt")
        .or_else(|| obj.get("published_at"))
        .or_else(|| obj.get("publishAt"))
        .or_else(|| obj.get("createdAt"))
        .or_else(|| obj.get("created_at"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    let mut tags = Vec::new();
    for key in ["topics", "hashtags", "tags"] {
        if let Some(arr) = obj.get(key).and_then(Value::as_array) {
            for item in arr {
                let t = item.as_str().or_else(|| {
                    item.get("name")
                        .or_else(|| item.get("displayName"))
                        .or_else(|| item.get("hashtag").and_then(|h| h.get("name")))
                        .and_then(Value::as_str)
                });
                if let Some(tag) = t {
                    let clean = tag.trim().trim_start_matches('#');
                    if !clean.is_empty() && !tags.iter().any(|x| x == clean) {
                        tags.push(clean.to_owned());
                    }
                }
            }
        }
    }

    let mut metrics = BTreeMap::new();
    for (src, dst) in [
        ("likedCount", "likes"),
        ("likeCount", "likes"),
        ("like_count", "likes"),
        ("likes_count", "likes"),
        ("bookmarkedCount", "bookmarks"),
        ("commentCount", "replies"),
        ("comments_count", "replies"),
    ] {
        if let Some(v) = obj.get(src).and_then(Value::as_u64) {
            metrics.insert(dst.to_owned(), json!(v));
        }
    }

    Some(ExtractedPagePost {
        title,
        text,
        author,
        author_handle,
        created_at,
        tags,
        links: Vec::new(),
        media_urls: Vec::new(),
        metrics,
        extraction_source: "next_data".to_owned(),
    })
}

fn extract_from_json_ld(blocks: &[Value]) -> Option<ExtractedPagePost> {
    let target = blocks
        .iter()
        .find(|v| json_ld_is_post_type(v))
        .or_else(|| {
            blocks.iter().find(|v| {
                v.get("articleBody").is_some()
                    || v.get("headline").is_some()
                    || v.get("text").is_some()
            })
        })?;

    let title = target
        .get("headline")
        .or_else(|| target.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let text = target
        .get("articleBody")
        .or_else(|| target.get("text"))
        .or_else(|| target.get("description"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    if text.is_empty() && title.is_none() {
        return None;
    }

    let author_val = target.get("author");
    let author_obj = match author_val {
        Some(Value::Array(arr)) => arr.first(),
        other => other,
    };
    let author = author_obj
        .and_then(|a| a.as_str().or_else(|| a.get("name").and_then(Value::as_str)))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let author_handle = author_obj
        .and_then(|a| {
            a.get("alternateName")
                .or_else(|| a.get("identifier"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("@{}", s.trim_start_matches('@')));

    let created_at = target
        .get("datePublished")
        .or_else(|| target.get("dateCreated"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    let mut tags = Vec::new();
    match target.get("keywords") {
        Some(Value::String(s)) => {
            for kw in s.split(',') {
                let clean = kw.trim().trim_start_matches('#');
                if !clean.is_empty() && !tags.iter().any(|t| t == clean) {
                    tags.push(clean.to_owned());
                }
            }
        }
        Some(Value::Array(arr)) => {
            for kw in arr.iter().filter_map(Value::as_str) {
                let clean = kw.trim().trim_start_matches('#');
                if !clean.is_empty() && !tags.iter().any(|t| t == clean) {
                    tags.push(clean.to_owned());
                }
            }
        }
        _ => {}
    }

    let mut media_urls = Vec::new();
    match target.get("image") {
        Some(Value::String(s)) if !s.is_empty() => media_urls.push(s.clone()),
        Some(Value::Object(map)) => {
            if let Some(u) = map.get("url").and_then(Value::as_str) {
                media_urls.push(u.to_owned());
            }
        }
        Some(Value::Array(arr)) => {
            for img in arr {
                if let Some(u) = img
                    .as_str()
                    .or_else(|| img.get("url").and_then(Value::as_str))
                {
                    if !u.is_empty() && !media_urls.iter().any(|m| m == u) {
                        media_urls.push(u.to_owned());
                    }
                }
            }
        }
        _ => {}
    }

    let mut metrics = BTreeMap::new();
    if let Some(stats) = target.get("interactionStatistic").and_then(Value::as_array) {
        for stat in stats {
            let kind = stat
                .get("interactionType")
                .and_then(|t| {
                    t.as_str()
                        .or_else(|| t.get("@type").and_then(Value::as_str))
                })
                .unwrap_or("")
                .to_ascii_lowercase();
            let count = stat
                .get("userInteractionCount")
                .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse::<u64>().ok()));
            if let Some(c) = count {
                if kind.contains("like") {
                    metrics.insert("likes".to_owned(), json!(c));
                } else if kind.contains("comment") || kind.contains("reply") {
                    metrics.insert("replies".to_owned(), json!(c));
                } else if kind.contains("share") || kind.contains("repost") {
                    metrics.insert("reposts".to_owned(), json!(c));
                }
            }
        }
    }

    Some(ExtractedPagePost {
        title,
        text,
        author,
        author_handle,
        created_at,
        tags,
        links: Vec::new(),
        media_urls,
        metrics,
        extraction_source: "json_ld".to_owned(),
    })
}

/// Extract structured post/article content from an HTML page (including
/// JS-gated or login-nag SNS pages like Threads, Note, Zenn, Qiita, Mastodon)
/// via `__NEXT_DATA__`, JSON-LD, or OGP/Twitter meta tags.
pub fn extract_structured_page_post(
    html: &str,
    page_url: &str,
    _platform: &str,
) -> Option<ExtractedPagePost> {
    let ogp = extract_ogp_meta(html);

    if let Some(next) = extract_next_data_json(html) {
        if let Some(mut post) = extract_from_next_data(&next) {
            if post.media_urls.is_empty() {
                if let Some(img) = ogp.get("og:image").or_else(|| ogp.get("twitter:image")) {
                    post.media_urls.push(img.clone());
                }
            }
            if post.created_at.is_none() {
                post.created_at = ogp.get("article:published_time").cloned();
            }
            return Some(post);
        }
    }

    let ld_blocks = extract_json_ld_blocks(html);
    if let Some(mut post) = extract_from_json_ld(&ld_blocks) {
        if post.media_urls.is_empty() {
            if let Some(img) = ogp.get("og:image").or_else(|| ogp.get("twitter:image")) {
                post.media_urls.push(img.clone());
            }
        }
        if post.author_handle.is_none() {
            if let Some(creator) = ogp.get("twitter:creator") {
                post.author_handle = Some(format!("@{}", creator.trim_start_matches('@')));
            }
        }
        return Some(post);
    }

    // Fallback to OGP / Twitter Card / standard meta tags (effective on Threads,
    // Instagram, and login-gated SNS shells that still emit rich OGP previews).
    let title = ogp
        .get("og:title")
        .or_else(|| ogp.get("twitter:title"))
        .cloned();
    let text = ogp
        .get("og:description")
        .or_else(|| ogp.get("twitter:description"))
        .or_else(|| ogp.get("description"))
        .cloned()
        .unwrap_or_default();
    if title.is_none() && text.is_empty() {
        return None;
    }

    let mut author = ogp
        .get("article:author")
        .or_else(|| ogp.get("author"))
        .cloned();
    let mut author_handle = ogp
        .get("twitter:creator")
        .map(|h| format!("@{}", h.trim_start_matches('@')));

    // Threads/Fediverse OGP titles often follow "Display Name (@handle) on Threads"
    if author_handle.is_none() {
        if let Some(ref t) = title {
            if let Some(start) = t.find("(@") {
                if let Some(end) = t[start + 1..].find(')') {
                    let h = &t[start + 1..start + 1 + end];
                    if h.len() > 1 {
                        author_handle = Some(h.to_owned());
                        if author.is_none() {
                            let prefix = t[..start].trim();
                            if !prefix.is_empty() {
                                author = Some(prefix.to_owned());
                            }
                        }
                    }
                }
            }
        }
    }

    let mut media_urls = Vec::new();
    if let Some(img) = ogp.get("og:image").or_else(|| ogp.get("twitter:image")) {
        media_urls.push(img.clone());
    }

    let mut links = Vec::new();
    if let Some(og_url) = ogp.get("og:url") {
        if og_url != page_url {
            links.push(og_url.clone());
        }
    }

    let mut tags = Vec::new();
    if let Some(tag) = ogp.get("article:tag") {
        tags.push(tag.trim_start_matches('#').to_owned());
    }

    Some(ExtractedPagePost {
        title,
        text,
        author,
        author_handle,
        created_at: ogp.get("article:published_time").cloned(),
        tags,
        links,
        media_urls,
        metrics: BTreeMap::new(),
        extraction_source: "ogp_meta".to_owned(),
    })
}

// ---------------------------------------------------------------------------
// Zero-DOM Single-Pass Streaming JSON Scanner (Zero-Alloc Fast Path)
// ---------------------------------------------------------------------------

/// Lightweight RFC 8259 streaming JSON scanner that parses directly from `&str`
/// without constructing intermediate `serde_json::Value` DOM trees or `BTreeMap`s.
/// Unescaped keys and string values borrow directly from the input buffer; ignored
/// values (nested objects, arrays, strings, numbers) are skipped at raw byte speed.
pub struct JsonScanner<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonScanner<'a> {
    #[inline]
    pub fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    #[inline]
    pub fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\n' | b'\r' => self.pos += 1,
                _ => break,
            }
        }
    }

    #[inline]
    pub fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    #[inline]
    #[allow(dead_code)]
    pub fn is_eof(&mut self) -> bool {
        self.skip_ws();
        self.pos >= self.bytes.len()
    }

    #[inline]
    fn expect_byte(&mut self, expected: u8) -> Result<(), &'static str> {
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&expected) {
            self.pos += 1;
            Ok(())
        } else {
            Err("unexpected JSON token")
        }
    }

    /// Parse a JSON string, borrowing directly when no escape sequences occur.
    pub fn next_string(&mut self) -> Result<Cow<'a, str>, &'static str> {
        self.skip_ws();
        if self.bytes.get(self.pos) != Some(&b'"') {
            return Err("expected JSON string");
        }
        self.pos += 1;
        let start = self.pos;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                let s = &self.src[start..self.pos];
                self.pos += 1;
                return Ok(Cow::Borrowed(s));
            }
            if b == b'\\' {
                return self.next_string_escaped(start);
            }
            if b < 0x20 {
                return Err("unescaped control character in JSON string");
            }
            self.pos += 1;
        }
        Err("unterminated JSON string")
    }

    fn next_string_escaped(&mut self, start: usize) -> Result<Cow<'a, str>, &'static str> {
        let mut out = String::with_capacity((self.pos - start) + 32);
        out.push_str(&self.src[start..self.pos]);
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(Cow::Owned(out));
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = *self.bytes.get(self.pos).ok_or("unterminated JSON escape")?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\x08'),
                    b'f' => out.push('\x0c'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.read_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if self.bytes.get(self.pos..self.pos + 2) == Some(b"\\u") {
                                self.pos += 2;
                                let low = self.read_hex4()?;
                                if (0xDC00..=0xDFFF).contains(&low) {
                                    let combined = 0x10000
                                        + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                                    out.push(char::from_u32(combined).unwrap_or('\u{FFFD}'));
                                } else {
                                    out.push('\u{FFFD}');
                                }
                            } else {
                                out.push('\u{FFFD}');
                            }
                        } else {
                            out.push(char::from_u32(code as u32).unwrap_or('\u{FFFD}'));
                        }
                    }
                    _ => return Err("invalid JSON escape sequence"),
                }
                continue;
            }
            if b < 0x20 {
                return Err("unescaped control character in JSON string");
            }
            let chunk_start = self.pos;
            self.pos += 1;
            while self.pos < self.bytes.len() {
                let nb = self.bytes[self.pos];
                if nb == b'"' || nb == b'\\' || nb < 0x20 {
                    break;
                }
                self.pos += 1;
            }
            out.push_str(&self.src[chunk_start..self.pos]);
        }
        Err("unterminated JSON string")
    }

    fn read_hex4(&mut self) -> Result<u16, &'static str> {
        if self.pos + 4 > self.bytes.len() {
            return Err("incomplete \\uXXXX escape");
        }
        let hex = &self.src[self.pos..self.pos + 4];
        self.pos += 4;
        u16::from_str_radix(hex, 16).map_err(|_| "invalid hex in \\uXXXX escape")
    }

    fn read_number_slice(&mut self) -> Result<&'a str, &'static str> {
        self.skip_ws();
        let start = self.pos;
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        let digit_start = self.pos;
        while self.pos < self.bytes.len()
            && matches!(
                self.bytes[self.pos],
                b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-'
            )
        {
            self.pos += 1;
        }
        if self.pos == digit_start {
            return Err("expected JSON number");
        }
        Ok(&self.src[start..self.pos])
    }

    /// Read an optional string (`null` or non-string returns `Ok(None)` cleanly).
    pub fn next_opt_string(&mut self) -> Result<Option<Cow<'a, str>>, &'static str> {
        match self.peek() {
            Some(b'"') => self.next_string().map(Some),
            Some(_) => {
                self.skip_value()?;
                Ok(None)
            }
            None => Err("unexpected EOF"),
        }
    }

    /// Read a string or integer ID as a string (returns `None` on null/other).
    pub fn next_opt_id_string(&mut self) -> Result<Option<Cow<'a, str>>, &'static str> {
        match self.peek() {
            Some(b'"') => self.next_string().map(Some),
            Some(b'0'..=b'9' | b'-') => {
                let s = self.read_number_slice()?;
                Ok(Some(Cow::Borrowed(s)))
            }
            Some(_) => {
                self.skip_value()?;
                Ok(None)
            }
            None => Err("unexpected EOF"),
        }
    }

    /// Read an optional `i64` (accepts integer, float truncated to i64, or numeric string).
    pub fn next_opt_i64(&mut self) -> Result<Option<i64>, &'static str> {
        match self.peek() {
            Some(b'0'..=b'9' | b'-') => {
                let s = self.read_number_slice()?;
                if let Ok(n) = s.parse::<i64>() {
                    Ok(Some(n))
                } else if let Ok(f) = s.parse::<f64>() {
                    Ok(Some(f as i64))
                } else {
                    Err("invalid JSON number")
                }
            }
            Some(b'"') => {
                let s = self.next_string()?;
                Ok(s.trim().parse::<i64>().ok())
            }
            Some(_) => {
                self.skip_value()?;
                Ok(None)
            }
            None => Err("unexpected EOF"),
        }
    }

    /// Read an optional `u64` (accepts non-negative integer, float, or numeric string).
    pub fn next_opt_u64(&mut self) -> Result<Option<u64>, &'static str> {
        match self.peek() {
            Some(b'0'..=b'9') => {
                let s = self.read_number_slice()?;
                if let Ok(n) = s.parse::<u64>() {
                    Ok(Some(n))
                } else if let Ok(f) = s.parse::<f64>() {
                    Ok((f >= 0.0).then_some(f as u64))
                } else {
                    Err("invalid JSON number")
                }
            }
            Some(b'"') => {
                let s = self.next_string()?;
                Ok(s.trim().parse::<u64>().ok())
            }
            Some(_) => {
                self.skip_value()?;
                Ok(None)
            }
            None => Err("unexpected EOF"),
        }
    }

    /// Read an optional `f64`.
    pub fn next_opt_f64(&mut self) -> Result<Option<f64>, &'static str> {
        match self.peek() {
            Some(b'0'..=b'9' | b'-') => {
                let s = self.read_number_slice()?;
                s.parse::<f64>().map(Some).map_err(|_| "invalid JSON float")
            }
            Some(_) => {
                self.skip_value()?;
                Ok(None)
            }
            None => Err("unexpected EOF"),
        }
    }

    /// Read an optional `bool`.
    pub fn next_opt_bool(&mut self) -> Result<Option<bool>, &'static str> {
        match self.peek() {
            Some(b't') if self.bytes.get(self.pos..self.pos + 4) == Some(b"true") => {
                self.pos += 4;
                Ok(Some(true))
            }
            Some(b'f') if self.bytes.get(self.pos..self.pos + 5) == Some(b"false") => {
                self.pos += 5;
                Ok(Some(false))
            }
            Some(_) => {
                self.skip_value()?;
                Ok(None)
            }
            None => Err("unexpected EOF"),
        }
    }

    /// Skip any JSON value (object, array, string, number, bool, null) with zero allocations.
    pub fn skip_value(&mut self) -> Result<(), &'static str> {
        let mut depth = 0usize;
        loop {
            self.skip_ws();
            let b = *self.bytes.get(self.pos).ok_or("unexpected EOF")?;
            match b {
                b'"' => {
                    self.pos += 1;
                    while self.pos < self.bytes.len() {
                        let c = self.bytes[self.pos];
                        if c == b'"' {
                            self.pos += 1;
                            break;
                        }
                        if c == b'\\' {
                            self.pos += 2;
                        } else {
                            self.pos += 1;
                        }
                    }
                    if self.pos > self.bytes.len() {
                        return Err("unterminated JSON string");
                    }
                }
                b'{' | b'[' => {
                    self.pos += 1;
                    depth += 1;
                    if depth > 128 {
                        return Err("JSON nesting too deep");
                    }
                    self.skip_ws();
                    if matches!(self.bytes.get(self.pos), Some(b'}' | b']')) {
                        self.pos += 1;
                        depth -= 1;
                    } else {
                        continue;
                    }
                }
                b't' if self.bytes.get(self.pos..self.pos + 4) == Some(b"true") => self.pos += 4,
                b'f' if self.bytes.get(self.pos..self.pos + 5) == Some(b"false") => self.pos += 5,
                b'n' if self.bytes.get(self.pos..self.pos + 4) == Some(b"null") => self.pos += 4,
                b'-' | b'0'..=b'9' => {
                    let _ = self.read_number_slice()?;
                }
                _ => return Err("unexpected JSON value byte"),
            }

            // Close any enclosing containers / consume separators
            while depth > 0 {
                self.skip_ws();
                match self.bytes.get(self.pos) {
                    Some(b',' | b':') => {
                        self.pos += 1;
                        break;
                    }
                    Some(b'}' | b']') => {
                        self.pos += 1;
                        depth -= 1;
                    }
                    _ => return Err("expected separator or closing bracket while skipping JSON"),
                }
            }
            if depth == 0 {
                return Ok(());
            }
        }
    }

    /// Iterate over all fields of a JSON object `{ "k": v, ... }`.
    /// The callback MUST consume or skip the value for every field.
    pub fn read_object<F>(&mut self, mut on_field: F) -> Result<(), &'static str>
    where
        F: FnMut(&str, &mut Self) -> Result<(), &'static str>,
    {
        self.expect_byte(b'{')?;
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(());
        }
        loop {
            let key = self.next_string()?;
            self.expect_byte(b':')?;
            on_field(key.as_ref(), self)?;
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(());
                }
                _ => return Err("expected ',' or '}' in JSON object"),
            }
        }
    }

    /// Iterate over all elements of a JSON array `[ v, ... ]`.
    /// The callback MUST consume or skip each element.
    pub fn read_array<F>(&mut self, mut on_elem: F) -> Result<(), &'static str>
    where
        F: FnMut(&mut Self) -> Result<(), &'static str>,
    {
        self.expect_byte(b'[')?;
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(());
        }
        loop {
            on_elem(self)?;
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(());
                }
                _ => return Err("expected ',' or ']' in JSON array"),
            }
        }
    }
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

    #[test]
    fn mirror_circuit_breaker_trips_scores_and_recovers() {
        let cb = MirrorCircuitBreaker::new(CircuitBreakerConfig {
            failure_threshold: 2,
            base_cooldown_ms: 5_000,
            max_cooldown_ms: 60_000,
        });
        assert!(!cb.is_open("m1"));
        assert!((cb.health_score("m1") - 1.0).abs() < f64::EPSILON);

        // Severe failure trips circuit open immediately
        cb.record_failure("m1", "HTTP 429", true);
        assert!(cb.is_open("m1"));
        assert_eq!(cb.health_score("m1"), 0.0);

        // Fast healthy mirror retains high score
        cb.record_success("m2", 40);
        assert!(!cb.is_open("m2"));
        assert!(cb.health_score("m2") > 0.9);
        assert_eq!(cb.ewma_latency_ms("m2"), Some(40));
        assert_eq!(cb.health_snapshot("m2").unwrap().total_successes, 1);

        // Recovery closes circuit
        cb.record_success("m1", 120);
        assert!(!cb.is_open("m1"));
        assert!(cb.health_score("m1") > 0.5);
    }

    #[test]
    fn structured_page_post_extracts_next_data_json_ld_and_ogp() {
        let next_html = r#"<html><head><meta property="og:image" content="https://cdn.example/cover.png"/></head>
        <body><script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{"article":{"title":"Rust Async Guide","bodyHtml":"<p>Fast &amp; clean</p>","publishedAt":"2026-12-10T00:00:00Z","likedCount":99,"user":{"name":"Alice","username":"alice_dev"},"topics":[{"name":"rust"}]}}}}</script></body></html>"#;
        let p1 = extract_structured_page_post(
            next_html,
            "https://zenn.dev/alice_dev/articles/x",
            "zenn",
        )
        .expect("next_data extracted");
        assert_eq!(p1.extraction_source, "next_data");
        assert_eq!(p1.title.as_deref(), Some("Rust Async Guide"));
        assert_eq!(p1.text, "Fast & clean");
        assert_eq!(p1.author_handle.as_deref(), Some("@alice_dev"));
        assert_eq!(p1.metrics.get("likes"), Some(&json!(99)));
        assert_eq!(p1.media_urls, vec!["https://cdn.example/cover.png"]);

        let ld_html = r#"<html><head><script type="application/ld+json">{"@context":"https://schema.org","@type":"SocialMediaPosting","headline":"Threads Update","articleBody":"Launching zero-browser extraction!","datePublished":"2026-12-12T10:00:00Z","author":{"@type":"Person","name":"Bob","alternateName":"bob_rs"},"keywords":["rust","sns"],"interactionStatistic":[{"@type":"InteractionCounter","interactionType":"https://schema.org/LikeAction","userInteractionCount":42}]}</script></head><body>Please log in</body></html>"#;
        let p2 = extract_structured_page_post(
            ld_html,
            "https://www.threads.net/@bob_rs/post/1",
            "threads",
        )
        .expect("json_ld extracted");
        assert_eq!(p2.extraction_source, "json_ld");
        assert_eq!(p2.text, "Launching zero-browser extraction!");
        assert_eq!(p2.author.as_deref(), Some("Bob"));
        assert_eq!(p2.author_handle.as_deref(), Some("@bob_rs"));
        assert_eq!(p2.metrics.get("likes"), Some(&json!(42)));

        let ogp_html = r#"<html><head>
            <meta property="og:title" content="Jane Doe (@janedoe) on Threads"/>
            <meta property="og:description" content="Pure HTTP OGP extraction works even behind a login wall."/>
            <meta property="og:image" content="https://cdn.threads.net/img1.jpg"/>
        </head><body>Log in to continue</body></html>"#;
        let p3 = extract_structured_page_post(
            ogp_html,
            "https://www.threads.net/@janedoe/post/2",
            "threads",
        )
        .expect("ogp extracted");
        assert_eq!(p3.extraction_source, "ogp_meta");
        assert_eq!(p3.author.as_deref(), Some("Jane Doe"));
        assert_eq!(p3.author_handle.as_deref(), Some("@janedoe"));
        assert!(p3.text.contains("Pure HTTP OGP extraction"));
    }
}
