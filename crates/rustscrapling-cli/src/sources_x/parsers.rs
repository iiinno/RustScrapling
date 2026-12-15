use std::borrow::Cow;

use rustscrapling_dom::{Dom, NodeId, NodeKind};
use rustscrapling_select::css::css;
use rustscrapling_select::Selection;
use serde_json::{Map, Value};
use url::Url;

use super::*;
use crate::sources_common::typed_error;

// ---------------------------------------------------------------------------
// Input parsing (status URL / ID, handle)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedStatusTarget {
    pub id: String,
    pub handle: Option<String>,
}

/// Extract numeric tweet ID (and optional handle) from an X/Twitter/Fx/Nitter URL or raw ID.
pub fn parse_status_target(raw: &str) -> Result<ParsedStatusTarget, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(typed_error(
            "invalid_arguments",
            "status target cannot be empty",
            "Pass an X status URL (https://x.com/user/status/12345) or numeric tweet ID",
        ));
    }
    if trimmed.chars().all(|c| c.is_ascii_digit()) {
        return Ok(ParsedStatusTarget {
            id: trimmed.to_owned(),
            handle: None,
        });
    }
    let parsed = Url::parse(trimmed).map_err(|_| {
        typed_error(
            "invalid_arguments",
            format!("invalid X status target '{trimmed}'"),
            "Pass an X status URL (https://x.com/user/status/12345) or numeric tweet ID",
        )
    })?;
    let segments: Vec<&str> = parsed
        .path_segments()
        .map(|s| s.filter(|p| !p.is_empty()).collect())
        .unwrap_or_default();
    for (idx, seg) in segments.iter().enumerate() {
        if (*seg == "status" || *seg == "statuses") && idx + 1 < segments.len() {
            let id_candidate = segments[idx + 1];
            if !id_candidate.is_empty() && id_candidate.chars().all(|c| c.is_ascii_digit()) {
                let handle = if idx >= 1 && segments[idx - 1] != "i" && segments[idx - 1] != "web" {
                    Some(segments[idx - 1].trim_start_matches('@').to_owned())
                } else {
                    None
                };
                return Ok(ParsedStatusTarget {
                    id: id_candidate.to_owned(),
                    handle,
                });
            }
        }
    }
    Err(typed_error(
        "invalid_arguments",
        format!("could not extract numeric status ID from '{trimmed}'"),
        "Pass an X status URL containing /status/<id> or a numeric tweet ID",
    ))
}

/// Normalize `@handle`, `handle`, or `https://x.com/handle` to a clean handle string.
pub fn parse_handle(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(typed_error(
            "invalid_arguments",
            "X handle cannot be empty",
            "Pass a handle like `rustlang` or `@rustlang`, or a profile URL",
        ));
    }
    let candidate = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let parsed = Url::parse(trimmed).map_err(|e| {
            typed_error(
                "invalid_arguments",
                format!("invalid profile URL '{trimmed}': {e}"),
                "Pass a handle like `@rustlang` or `https://x.com/rustlang`",
            )
        })?;
        parsed
            .path_segments()
            .and_then(|mut s| s.find(|p| !p.is_empty()))
            .unwrap_or("")
            .trim_start_matches('@')
            .to_owned()
    } else {
        trimmed.trim_start_matches('@').trim_matches('/').to_owned()
    };

    if candidate.is_empty()
        || candidate.len() > 32
        || !candidate
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err(typed_error(
            "invalid_arguments",
            format!("invalid X handle '{trimmed}'"),
            "Handles may contain ASCII letters, digits, and underscores (optionally prefixed with @)",
        ));
    }
    Ok(candidate)
}

// ---------------------------------------------------------------------------
// Fast Snowflake-Aware Tweet Deduplication Set (Zero-Alloc Numeric Fast Path)
// ---------------------------------------------------------------------------

#[derive(Default)]
pub(super) struct TweetDedupSet {
    numeric_ids: HashSet<u64>,
    other_keys: HashSet<String>,
}

impl TweetDedupSet {
    pub(super) fn with_capacity(cap: usize) -> Self {
        Self {
            numeric_ids: HashSet::with_capacity(cap),
            other_keys: HashSet::new(),
        }
    }

    #[inline]
    pub(super) fn insert(&mut self, key: &str) -> bool {
        if !key.is_empty() && key.len() <= 20 && key.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(id) = key.parse::<u64>() {
                return self.numeric_ids.insert(id);
            }
        }
        if self.other_keys.contains(key) {
            return false;
        }
        self.other_keys.insert(key.to_owned())
    }

    #[inline]
    pub(super) fn insert_post(&mut self, post: &XPost) -> bool {
        let key = if post.id.is_empty() {
            post.url.as_str()
        } else {
            post.id.as_str()
        };
        self.insert(key)
    }
}

// ---------------------------------------------------------------------------
// Sanitization & Untrusted Content Wrapping
// ---------------------------------------------------------------------------

pub(super) fn sanitize_post(post: &mut XPost, wrap: bool) -> usize {
    let mut escaped = 0usize;
    if wrap {
        let source = if post.url.is_empty() {
            post.source_channel.as_deref().unwrap_or("x")
        } else {
            post.url.as_str()
        };
        let (wrapped_text, n) = sanitize_and_wrap_untrusted(&post.text, source, true);
        post.text = wrapped_text;
        escaped += n;
    } else {
        escaped += crate::sources_common::sanitize_untrusted_in_place(&mut post.text);
    }
    if let Some(name) = post.author_name.as_mut() {
        escaped += crate::sources_common::sanitize_untrusted_in_place(name);
    }
    if let Some(handle) = post.author_handle.as_mut() {
        escaped += crate::sources_common::sanitize_untrusted_in_place(handle);
    }
    for m in &mut post.mentions {
        escaped += crate::sources_common::sanitize_untrusted_in_place(m);
    }
    for h in &mut post.hashtags {
        escaped += crate::sources_common::sanitize_untrusted_in_place(h);
    }
    if let Some(reply_h) = post.in_reply_to_handle.as_mut() {
        escaped += crate::sources_common::sanitize_untrusted_in_place(reply_h);
    }
    for media in &mut post.media_items {
        if let Some(alt) = media.alt_text.as_mut() {
            escaped += crate::sources_common::sanitize_untrusted_in_place(alt);
        }
    }
    if let Some(card) = post.card.as_mut() {
        if let Some(t) = card.title.as_mut() {
            escaped += crate::sources_common::sanitize_untrusted_in_place(t);
        }
        if let Some(d) = card.description.as_mut() {
            escaped += crate::sources_common::sanitize_untrusted_in_place(d);
        }
    }
    if let Some(quote) = post.quote.as_deref_mut() {
        escaped += sanitize_post(quote, wrap);
    }
    escaped
}

pub(super) fn sanitize_profile(profile: &mut XUserProfile, wrap: bool) -> usize {
    let mut escaped = 0usize;
    escaped += crate::sources_common::sanitize_untrusted_in_place(&mut profile.handle);
    if let Some(name) = profile.name.as_mut() {
        escaped += crate::sources_common::sanitize_untrusted_in_place(name);
    }
    if let Some(desc) = profile.description.as_mut() {
        if wrap {
            let source = format!("https://x.com/{}", profile.handle);
            let (wrapped_desc, n2) = sanitize_and_wrap_untrusted(desc, &source, true);
            *desc = wrapped_desc;
            escaped += n2;
        } else {
            escaped += crate::sources_common::sanitize_untrusted_in_place(desc);
        }
    }
    escaped
}

// ---------------------------------------------------------------------------
// Timestamp parsing & freshness calculation
// ---------------------------------------------------------------------------

pub(super) fn month_to_num(m: &str) -> Option<u32> {
    let b = m.as_bytes();
    if b.len() < 3 {
        return None;
    }
    match [b[0] | 0x20, b[1] | 0x20, b[2] | 0x20] {
        [b'j', b'a', b'n'] if b.len() == 3 || m.eq_ignore_ascii_case("january") => Some(1),
        [b'f', b'e', b'b'] if b.len() == 3 || m.eq_ignore_ascii_case("february") => Some(2),
        [b'm', b'a', b'r'] if b.len() == 3 || m.eq_ignore_ascii_case("march") => Some(3),
        [b'a', b'p', b'r'] if b.len() == 3 || m.eq_ignore_ascii_case("april") => Some(4),
        [b'm', b'a', b'y'] if b.len() == 3 => Some(5),
        [b'j', b'u', b'n'] if b.len() == 3 || m.eq_ignore_ascii_case("june") => Some(6),
        [b'j', b'u', b'l'] if b.len() == 3 || m.eq_ignore_ascii_case("july") => Some(7),
        [b'a', b'u', b'g'] if b.len() == 3 || m.eq_ignore_ascii_case("august") => Some(8),
        [b's', b'e', b'p']
            if b.len() == 3
                || m.eq_ignore_ascii_case("sept")
                || m.eq_ignore_ascii_case("september") =>
        {
            Some(9)
        }
        [b'o', b'c', b't'] if b.len() == 3 || m.eq_ignore_ascii_case("october") => Some(10),
        [b'n', b'o', b'v'] if b.len() == 3 || m.eq_ignore_ascii_case("november") => Some(11),
        [b'd', b'e', b'c'] if b.len() == 3 || m.eq_ignore_ascii_case("december") => Some(12),
        _ => None,
    }
}

/// Convert civil UTC date/time to Unix timestamp (Howard Hinnant's algorithm).
pub(super) fn ymd_hms_to_epoch(
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    min: u32,
    sec: u32,
) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 59 {
        return None;
    }
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u32;
    let m = month;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + i64::from(doe) - 719_468;
    Some(days * 86_400 + i64::from(hour) * 3_600 + i64::from(min) * 60 + i64::from(sec))
}

pub(super) fn epoch_to_iso8601(epoch: i64) -> String {
    let days = epoch.div_euclid(86_400);
    let secs = epoch.rem_euclid(86_400) as u32;
    let hour = secs / 3_600;
    let min = (secs % 3_600) / 60;
    let sec = secs % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = i64::from(yoe) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };

    if (0..=9999).contains(&year) {
        let yr = year as u32;
        let buf = [
            b'0' + (yr / 1000) as u8,
            b'0' + ((yr / 100) % 10) as u8,
            b'0' + ((yr / 10) % 10) as u8,
            b'0' + (yr % 10) as u8,
            b'-',
            b'0' + (m / 10) as u8,
            b'0' + (m % 10) as u8,
            b'-',
            b'0' + (d / 10) as u8,
            b'0' + (d % 10) as u8,
            b'T',
            b'0' + (hour / 10) as u8,
            b'0' + (hour % 10) as u8,
            b':',
            b'0' + (min / 10) as u8,
            b'0' + (min % 10) as u8,
            b':',
            b'0' + (sec / 10) as u8,
            b'0' + (sec % 10) as u8,
            b'Z',
        ];
        // All bytes are guaranteed ASCII digits / punctuation.
        return String::from(std::str::from_utf8(&buf).unwrap_or(""));
    }

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

#[inline]
fn parse_ascii_u32(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() {
        return None;
    }
    let mut acc = 0u32;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add(u32::from(b - b'0'))?;
    }
    Some(acc)
}

#[inline]
fn parse_ascii_i64(bytes: &[u8]) -> Option<i64> {
    if bytes.is_empty() {
        return None;
    }
    let (neg, digits) = if bytes[0] == b'-' {
        (true, &bytes[1..])
    } else if bytes[0] == b'+' {
        (false, &bytes[1..])
    } else {
        (false, bytes)
    };
    if digits.is_empty() {
        return None;
    }
    let mut acc = 0i64;
    for &b in digits {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add(i64::from(b - b'0'))?;
    }
    Some(if neg { -acc } else { acc })
}

#[inline]
fn parse_hms_bytes(s: &str, allow_two_part: bool) -> Option<(u32, u32, u32)> {
    let mut it = s.as_bytes().split(|&b| b == b':');
    let h = parse_ascii_u32(it.next()?)?;
    let m = parse_ascii_u32(it.next()?)?;
    let sec = match it.next() {
        Some(sec_b) => parse_ascii_u32(sec_b)?,
        None if allow_two_part => 0,
        None => return None,
    };
    if it.next().is_some() {
        return None;
    }
    Some((h, m, sec))
}

/// Parse ISO-8601, Twitter RFC-2822 (`Thu Dec 11 05:30:00 +0000 2026`), or
/// Nitter (`Dec 11, 2026 · 5:30 AM UTC`) timestamps into `(epoch_secs, iso8601)`.
pub fn parse_timestamp(raw: &str) -> Option<(i64, String)> {
    let s = raw.trim();
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return None;
    }

    // 1. ISO-8601: YYYY-MM-DD[T ]HH:MM:SS...
    if bytes.len() >= 10 && bytes[4] == b'-' && bytes[7] == b'-' {
        let year = parse_ascii_i64(&bytes[0..4])?;
        let month = parse_ascii_u32(&bytes[5..7])?;
        let day = parse_ascii_u32(&bytes[8..10])?;
        let (hour, min, sec) = if bytes.len() >= 19
            && (bytes[10] == b'T' || bytes[10] == b' ')
            && bytes[13] == b':'
            && bytes[16] == b':'
        {
            (
                parse_ascii_u32(&bytes[11..13])?,
                parse_ascii_u32(&bytes[14..16])?,
                parse_ascii_u32(&bytes[17..19])?,
            )
        } else {
            (0, 0, 0)
        };
        let epoch = ymd_hms_to_epoch(year, month, day, hour, min, sec)?;
        return Some((epoch, epoch_to_iso8601(epoch)));
    }

    // 2. Twitter RFC-2822: "Thu Dec 11 05:30:00 +0000 2026"
    {
        let mut it = s.split_ascii_whitespace();
        if let (Some(_dow), Some(mon_s), Some(day_s), Some(hms_s), Some(_tz), Some(year_s), None) = (
            it.next(),
            it.next(),
            it.next(),
            it.next(),
            it.next(),
            it.next(),
            it.next(),
        ) {
            if let Some(month) = month_to_num(mon_s) {
                if let (Some(day), Some(year), Some((h, m, sec))) = (
                    parse_ascii_u32(day_s.as_bytes()),
                    parse_ascii_i64(year_s.as_bytes()),
                    parse_hms_bytes(hms_s, false),
                ) {
                    if let Some(epoch) = ymd_hms_to_epoch(year, month, day, h, m, sec) {
                        return Some((epoch, epoch_to_iso8601(epoch)));
                    }
                }
            }
        }
    }

    // 3. Nitter format: "Dec 11, 2026 · 5:30 AM UTC" or "Dec 11, 2026 · 17:30 UTC"
    let mut nit = s
        .split(|c: char| c.is_whitespace() || c == ',' || c == '·')
        .filter(|tok| !tok.is_empty());
    if let (Some(mon_s), Some(day_s), Some(year_s), Some(hm_s)) =
        (nit.next(), nit.next(), nit.next(), nit.next())
    {
        if let Some(month) = month_to_num(mon_s) {
            if let (Some(day), Some(year), Some((mut hour, min, sec))) = (
                parse_ascii_u32(day_s.as_bytes()),
                parse_ascii_i64(year_s.as_bytes()),
                parse_hms_bytes(hm_s, true),
            ) {
                if let Some(ampm) = nit.next() {
                    if ampm.eq_ignore_ascii_case("PM") && hour < 12 {
                        hour += 12;
                    } else if ampm.eq_ignore_ascii_case("AM") && hour == 12 {
                        hour = 0;
                    }
                }
                if let Some(epoch) = ymd_hms_to_epoch(year, month, day, hour, min, sec) {
                    return Some((epoch, epoch_to_iso8601(epoch)));
                }
            }
        }
    }

    None
}

pub(super) fn compute_freshness(posts: &[XPost]) -> Option<String> {
    posts
        .iter()
        .filter_map(|p| p.created_epoch.map(|ep| (ep, p)))
        .max_by_key(|(ep, _)| *ep)
        .map(|(ep, p)| p.created_at.clone().unwrap_or_else(|| epoch_to_iso8601(ep)))
        .or_else(|| posts.iter().find_map(|p| p.created_at.clone()))
}

// ---------------------------------------------------------------------------
// FxEmbed & Syndication JSON Parsers
// ---------------------------------------------------------------------------

#[inline]
pub(super) fn value_str_ref<'a>(val: &'a Value, keys: &[&str]) -> Option<&'a str> {
    let map = val.as_object()?;
    map_str_ref(map, keys)
}

#[inline]
fn map_str_ref<'a>(map: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(s) = map.get(*key).and_then(Value::as_str) {
            if !s.is_empty() {
                return Some(s);
            }
        }
    }
    None
}

#[inline]
fn map_str(map: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    map_str_ref(map, keys).map(str::to_owned)
}

#[inline]
pub(super) fn value_str(val: &Value, keys: &[&str]) -> Option<String> {
    value_str_ref(val, keys).map(str::to_owned)
}

pub(super) fn value_u64(val: &Value, keys: &[&str]) -> Option<u64> {
    let map = val.as_object()?;
    for key in keys {
        if let Some(v) = map.get(*key) {
            if let Some(n) = v.as_u64() {
                return Some(n);
            }
            if let Some(s) = v.as_str() {
                if let Ok(n) = s.parse::<u64>() {
                    return Some(n);
                }
            }
        }
    }
    None
}

/// Select the highest-bitrate MP4 video URL from a `video_info.variants` or `variants` array.
fn best_video_variant_url(entry: &Value) -> Option<&str> {
    let variants = entry
        .get("video_info")
        .and_then(|v| v.get("variants"))
        .or_else(|| entry.get("variants"))
        .and_then(Value::as_array)?;
    let mut best_url: Option<&str> = None;
    let mut best_bitrate: u64 = 0;
    for v in variants {
        let Some(url) = v.get("url").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if url.is_empty() {
            continue;
        }
        let content_type = v.get("content_type").and_then(Value::as_str).unwrap_or("");
        let is_mp4 = content_type == "video/mp4" || url.contains(".mp4");
        if !is_mp4 {
            continue;
        }
        let bitrate = v.get("bitrate").and_then(Value::as_u64).unwrap_or(0);
        if best_url.is_none() || bitrate >= best_bitrate {
            best_url = Some(url);
            best_bitrate = bitrate;
        }
    }
    best_url
}

fn parse_fx_media_entry(entry: &Value, default_kind: Option<&str>) -> Option<XMediaItem> {
    let raw_kind = value_str_ref(entry, &["type", "kind"]).or(default_kind);
    let is_video = raw_kind
        .map(|k| k.eq_ignore_ascii_case("video") || k.eq_ignore_ascii_case("animated_gif"))
        .unwrap_or(false);
    let url_ref = if is_video {
        best_video_variant_url(entry)
            .or_else(|| value_str_ref(entry, &["url", "media_url_https"]))?
    } else {
        value_str_ref(entry, &["url", "media_url_https"])?
    };
    let trimmed = url_ref.trim();
    if trimmed.is_empty() {
        return None;
    }
    let kind = raw_kind.map(str::to_owned);
    let alt_text = value_str(entry, &["altText", "alt_text", "ext_alt_text", "alt"]);
    let orig = entry.get("original_info");
    let width =
        value_u64(entry, &["width"]).or_else(|| orig.and_then(|o| value_u64(o, &["width"])));
    let height =
        value_u64(entry, &["height"]).or_else(|| orig.and_then(|o| value_u64(o, &["height"])));
    Some(XMediaItem {
        url: trimmed.to_owned(),
        kind,
        alt_text,
        width,
        height,
    })
}

/// Extract both deduplicated `media_urls` and rich `media_items` in a single pass
/// across FxEmbed (`media`), Syndication (`mediaDetails`), and `extended_entities`/`entities`.
fn extract_fx_media_both(obj: &Value) -> (Vec<String>, Vec<XMediaItem>) {
    let mut urls: Vec<String> = Vec::new();
    let mut items: Vec<XMediaItem> = Vec::new();

    let push_url = |urls: &mut Vec<String>, u: &str| {
        let trimmed = u.trim();
        if !trimmed.is_empty() && !urls.iter().any(|existing| existing == trimmed) {
            urls.push(trimmed.to_owned());
        }
    };

    let push_entry = |urls: &mut Vec<String>,
                      items: &mut Vec<XMediaItem>,
                      entry: &Value,
                      default_kind: Option<&str>| {
        if let Some(m) = parse_fx_media_entry(entry, default_kind) {
            push_url(urls, &m.url);
            if !items.iter().any(|existing| existing.url == m.url) {
                items.push(m);
            }
        }
    };

    if let Some(media) = obj.get("media") {
        if let Some(arr) = media.as_array() {
            for entry in arr {
                push_entry(&mut urls, &mut items, entry, None);
            }
        } else if let Some(map) = media.as_object() {
            for (key, default_kind) in [
                ("all", None),
                ("photos", Some("photo")),
                ("videos", Some("video")),
            ] {
                if let Some(arr) = map.get(key).and_then(Value::as_array) {
                    for entry in arr {
                        push_entry(&mut urls, &mut items, entry, default_kind);
                    }
                }
            }
            if let Some(ext_url) = map
                .get("external")
                .and_then(|e| e.get("url"))
                .and_then(Value::as_str)
            {
                push_url(&mut urls, ext_url);
            }
        }
    }

    // Syndication `mediaDetails`
    if let Some(arr) = obj.get("mediaDetails").and_then(Value::as_array) {
        for entry in arr {
            push_entry(&mut urls, &mut items, entry, None);
        }
    }

    // Fallback: `extended_entities.media` or `entities.media`
    if items.is_empty() {
        for container_key in ["extended_entities", "entities"] {
            if let Some(arr) = obj
                .get(container_key)
                .and_then(|e| e.get("media"))
                .and_then(Value::as_array)
            {
                for entry in arr {
                    push_entry(&mut urls, &mut items, entry, None);
                }
                if !items.is_empty() {
                    break;
                }
            }
        }
    }

    (urls, items)
}

#[allow(dead_code)]
pub(super) fn extract_fx_media_urls(obj: &Value) -> Vec<String> {
    extract_fx_media_both(obj).0
}

#[allow(dead_code)]
pub(super) fn extract_fx_media_items(obj: &Value) -> Vec<XMediaItem> {
    extract_fx_media_both(obj).1
}

pub(super) fn extract_fx_card(obj: &Value) -> Option<XCardPreview> {
    // 1. Direct `card` object (FxEmbed or Syndication)
    if let Some(card) = obj.get("card").and_then(Value::as_object) {
        if let Some(bv) = card.get("binding_values").and_then(Value::as_object) {
            let bv_str = |k: &str| {
                bv.get(k)
                    .and_then(|v| v.get("string_value"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            };
            let bv_img = |k: &str| {
                bv.get(k)
                    .and_then(|v| v.get("image_value"))
                    .and_then(|i| i.get("url"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            };
            let title = bv_str("title");
            let description = bv_str("description");
            let url = bv_str("card_url")
                .or_else(|| card.get("url").and_then(Value::as_str).map(str::to_owned));
            let domain = bv_str("domain").or_else(|| bv_str("vanity_url"));
            let image_url = bv_img("summary_photo_image_large")
                .or_else(|| bv_img("summary_photo_image"))
                .or_else(|| bv_img("thumbnail_image_large"))
                .or_else(|| bv_img("thumbnail_image"));
            if title.is_some() || description.is_some() || url.is_some() {
                return Some(XCardPreview {
                    title,
                    description,
                    url,
                    domain,
                    image_url,
                });
            }
        }
        let title = map_str(card, &["title", "headline"]);
        let description = map_str(card, &["description", "summary"]);
        let url = map_str(card, &["url", "card_url"]);
        let domain = map_str(card, &["domain", "site_name"]);
        let image_url = map_str(card, &["image", "image_url", "thumbnail_url"]);
        if title.is_some() || description.is_some() || url.is_some() {
            return Some(XCardPreview {
                title,
                description,
                url,
                domain,
                image_url,
            });
        }
    }

    // 2. FxEmbed `media.external`
    if let Some(ext) = obj.get("media").and_then(|m| m.get("external")) {
        let url = value_str(ext, &["url"]);
        let title = value_str(ext, &["title"]);
        let description = value_str(ext, &["description"]);
        let domain = value_str(ext, &["domain", "provider"]);
        let image_url = value_str(ext, &["thumbnail_url", "image"]);
        if title.is_some() || description.is_some() || url.is_some() {
            return Some(XCardPreview {
                title,
                description,
                url,
                domain,
                image_url,
            });
        }
    }

    None
}

/// Extract X Article or long-form `note_tweet` text when present on FxEmbed/Syndication payloads.
fn extract_fx_longform_text(obj: &Value) -> Option<String> {
    // 1. X Article (`article.title` + `article.content.blocks[].text` or `preview_text`)
    if let Some(article) = obj.get("article").and_then(Value::as_object) {
        let title = map_str_ref(article, &["title"])
            .map(str::trim)
            .unwrap_or("");
        let mut body = String::new();
        if let Some(blocks) = article
            .get("content")
            .and_then(|c| c.get("blocks"))
            .and_then(Value::as_array)
        {
            for block in blocks {
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    let trimmed = t.trim();
                    if !trimmed.is_empty() {
                        if !body.is_empty() {
                            body.push_str("\n\n");
                        }
                        body.push_str(trimmed);
                    }
                }
            }
        }
        if body.is_empty() {
            if let Some(fallback) = map_str_ref(article, &["text", "body", "preview_text"]) {
                body.push_str(fallback.trim());
            }
        }
        if !title.is_empty() && !body.is_empty() {
            let mut combined = String::with_capacity(title.len() + 2 + body.len());
            combined.push_str(title);
            combined.push_str("\n\n");
            combined.push_str(&body);
            return Some(combined);
        }
        if !body.is_empty() {
            return Some(body);
        }
        if !title.is_empty() {
            return Some(title.to_owned());
        }
    }

    // 2. X long-form `note_tweet`
    if let Some(note) = obj.get("note_tweet") {
        let note_text = note
            .get("note_tweet_results")
            .and_then(|r| r.get("result"))
            .and_then(|r| value_str_ref(r, &["text"]))
            .or_else(|| note.get("result").and_then(|r| value_str_ref(r, &["text"])))
            .or_else(|| value_str_ref(note, &["text", "full_text"]));
        if let Some(t) = note_text {
            let trimmed = t.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }

    None
}

pub(super) fn parse_fx_tweet(obj: &Value, channel: &str) -> Option<XPost> {
    parse_fx_tweet_inner(obj, channel, 0)
}

fn parse_fx_tweet_inner(obj: &Value, channel: &str, depth: u8) -> Option<XPost> {
    let id = value_str(obj, &["id", "id_str", "rest_id"])
        .or_else(|| obj.get("id").and_then(Value::as_u64).map(|n| n.to_string()))?;

    let author = obj.get("author").or_else(|| obj.get("user"));
    let author_handle = author
        .and_then(|a| value_str(a, &["screen_name", "username", "handle"]))
        .or_else(|| value_str(obj, &["screen_name", "author_handle"]));
    let author_name = author
        .and_then(|a| value_str(a, &["name", "display_name"]))
        .or_else(|| value_str(obj, &["author_name"]));

    let base_text = value_str_ref(obj, &["text", "raw_text", "full_text"]).or_else(|| {
        obj.get("raw_text")
            .and_then(|rt| value_str_ref(rt, &["text"]))
    });
    let text = if let Some(longform) = extract_fx_longform_text(obj) {
        if base_text.map(|b| longform.len() >= b.len()).unwrap_or(true) {
            longform
        } else {
            base_text.unwrap_or("").to_owned()
        }
    } else {
        base_text.unwrap_or("").to_owned()
    };

    let url = value_str(obj, &["url"]).unwrap_or_else(|| match &author_handle {
        Some(h) => format!("https://x.com/{h}/status/{id}"),
        None => format!("https://x.com/i/status/{id}"),
    });

    let (created_epoch, created_at) =
        if let Some(ts) = obj.get("created_timestamp").and_then(Value::as_i64) {
            (Some(ts), Some(epoch_to_iso8601(ts)))
        } else if let Some(raw_ts) = value_str_ref(obj, &["created_at", "date"]) {
            if let Some((ep, iso)) = parse_timestamp(raw_ts) {
                (Some(ep), Some(iso))
            } else {
                (None, Some(raw_ts.to_owned()))
            }
        } else {
            (None, None)
        };

    let in_reply_to_id = value_str(
        obj,
        &[
            "replying_to_status",
            "in_reply_to_status_id_str",
            "in_reply_to_id",
        ],
    )
    .or_else(|| {
        obj.get("replying_to")
            .and_then(|r| value_str(r, &["status", "id", "status_id"]))
    });

    let in_reply_to_handle = value_str(
        obj,
        &[
            "replying_to",
            "in_reply_to_screen_name",
            "in_reply_to_handle",
        ],
    )
    .or_else(|| {
        obj.get("replying_to")
            .and_then(|r| value_str(r, &["screen_name", "username", "handle"]))
    });
    let conversation_id = value_str(obj, &["conversation_id", "conversation_id_str"]);

    let (media_urls, media_items) = extract_fx_media_both(obj);
    let card = extract_fx_card(obj);
    let quote = if depth == 0 {
        obj.get("quote")
            .or_else(|| obj.get("quoted_status"))
            .or_else(|| {
                obj.get("quoted_status_result")
                    .and_then(|r| r.get("result"))
                    .map(|r| r.get("tweet").unwrap_or(r))
            })
            .and_then(|q| parse_fx_tweet_inner(q, channel, 1))
            .map(Box::new)
    } else {
        None
    };

    let author_profile = author
        .and_then(parse_fx_user_profile)
        .filter(|p| p.followers.is_some() || p.description.is_some() || p.tweets.is_some());

    Some(XPost {
        id,
        url,
        author_handle,
        author_name,
        text,
        created_at,
        created_epoch,
        likes: value_u64(obj, &["likes", "favorite_count"]),
        retweets: value_u64(obj, &["retweets", "reposts", "retweet_count"]),
        replies: value_u64(obj, &["replies", "reply_count", "conversation_count"]),
        views: value_u64(obj, &["views", "view_count"]),
        bookmarks: value_u64(obj, &["bookmarks", "bookmark_count"]),
        quotes_count: value_u64(obj, &["quotes", "quote_count"]),
        lang: value_str(obj, &["lang"]),
        in_reply_to_id,
        in_reply_to_handle,
        conversation_id,
        media_urls,
        media_items,
        card,
        quote,
        author_profile,
        source_channel: Some(channel.to_owned()),
        kind: Some("post".to_owned()),
        ..Default::default()
    })
}

pub(super) fn parse_fx_user_profile(root: &Value) -> Option<XUserProfile> {
    let u = root
        .get("user")
        .or_else(|| root.get("author"))
        .or_else(|| root.get("profile"))
        .unwrap_or(root);
    let handle = value_str(u, &["screen_name", "username", "handle"])?;
    let joined = value_str_ref(u, &["joined", "created_at"]).map(|raw| {
        parse_timestamp(raw)
            .map(|(_, iso)| iso)
            .unwrap_or_else(|| raw.to_owned())
    });
    Some(XUserProfile {
        handle,
        name: value_str(u, &["name", "display_name"]),
        description: value_str(u, &["description", "bio"]),
        followers: value_u64(u, &["followers", "followers_count"]),
        following: value_u64(u, &["following", "friends_count"]),
        tweets: value_u64(u, &["tweets", "statuses", "statuses_count"]),
        likes: value_u64(u, &["likes", "favourites_count"]),
        media_count: value_u64(u, &["media_count"]),
        joined,
        avatar_url: value_str(u, &["avatar_url", "profile_image_url_https"]),
    })
}

/// Extract embedded X/Twitter status links from search snippets/content,
/// including `https://x.com/<user>/status/<id>`, `https://twitter.com/<user>/status/<id>`,
/// and relative markdown links like `(/<user>/status/<id>)`.
/// Returns deduplicated `(id, handle, canonical_url)` tuples in order of appearance.
pub(super) fn extract_embedded_status_urls(text: &str) -> Vec<(String, Option<String>, String)> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let bytes = text.as_bytes();
    let marker = b"/status/";
    let mut pos = 0usize;

    while pos + marker.len() < bytes.len() {
        let Some(rel) = text[pos..].find("/status/") else {
            break;
        };
        let status_idx = pos + rel;
        let id_start = status_idx + marker.len();
        let mut id_end = id_start;
        while id_end < bytes.len() && bytes[id_end].is_ascii_digit() {
            id_end += 1;
        }
        pos = id_end.max(id_start + 1);
        if id_end == id_start {
            continue;
        }
        let id = &text[id_start..id_end];

        // Walk backward to extract the handle segment immediately before `/status/`
        let mut handle_start = status_idx;
        while handle_start > 0 {
            let b = bytes[handle_start - 1];
            if b.is_ascii_alphanumeric() || b == b'_' {
                handle_start -= 1;
            } else {
                break;
            }
        }
        if handle_start == status_idx {
            continue;
        }
        let handle_raw = &text[handle_start..status_idx];

        // Verify the prefix right before the handle is a valid X/Twitter URL or relative link `(/`
        let prefix = &text[..handle_start];
        let valid_prefix = prefix.ends_with("x.com/")
            || prefix.ends_with("twitter.com/")
            || prefix.ends_with("mobile.x.com/")
            || prefix.ends_with("mobile.twitter.com/")
            || prefix.ends_with("(/");
        if !valid_prefix {
            continue;
        }

        let handle =
            if handle_raw.eq_ignore_ascii_case("i") || handle_raw.eq_ignore_ascii_case("web") {
                None
            } else {
                Some(handle_raw.to_owned())
            };
        if seen.insert(id.to_owned()) {
            let canonical = match &handle {
                Some(h) => format!("https://x.com/{h}/status/{id}"),
                None => format!("https://x.com/i/status/{id}"),
            };
            out.push((id.to_owned(), handle, canonical));
        }
    }
    out
}

pub(super) fn syndication_token(tweet_id: &str) -> String {
    if let Ok(id_num) = tweet_id.parse::<f64>() {
        let val = (id_num / 1e15) * std::f64::consts::PI;
        let scaled = (val * 1_000_000.0).round() as u64;
        format!("{scaled:x}")
    } else {
        "0".to_owned()
    }
}

pub(super) fn extract_fx_cursor(root: &Value) -> Option<String> {
    if let Some(c) = root.get("cursor") {
        if let Some(s) = c.as_str().filter(|s| !s.is_empty()) {
            return Some(s.to_owned());
        }
        if let Some(s) = c
            .get("bottom")
            .or_else(|| c.get("next"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_owned());
        }
    }
    root.get("next_cursor")
        .or_else(|| root.get("bottom_cursor"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

// ---------------------------------------------------------------------------
// Nitter HTML Parser (using rustscrapling_dom + rustscrapling_select)
// ---------------------------------------------------------------------------

#[allow(dead_code)]
pub(super) fn first_element_id(dom: &Dom, scope: NodeId, selector: &str) -> Option<NodeId> {
    css(dom, scope, selector)
        .ok()?
        .into_iter()
        .find_map(|s| match s {
            Selection::Element(id) => Some(id),
            Selection::Text(_) => None,
        })
}

/// Collect and whitespace-collapse text content of `id` in a single pass without
/// allocating an intermediate `String` or `Vec<&str>`.
#[allow(dead_code)]
pub(super) fn node_text_trimmed(dom: &Dom, id: NodeId) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    collect_trimmed_text(dom, id, &mut out, &mut pending_space);
    out
}

#[allow(dead_code)]
fn collect_trimmed_text(dom: &Dom, id: NodeId, out: &mut String, pending_space: &mut bool) {
    let node = dom.node(id);
    match node.kind {
        NodeKind::Text => {
            for word in node.data.as_str().split_whitespace() {
                if *pending_space {
                    out.push(' ');
                }
                out.push_str(word);
                *pending_space = true;
            }
        }
        NodeKind::Element | NodeKind::Document => {
            for &child in &node.children {
                collect_trimmed_text(dom, child, out, pending_space);
            }
        }
        _ => {}
    }
}

/// Single-pass zero-allocation stat number parser (`1,234`, `1.5K`, `2.3M`).
pub(super) fn parse_stat_number(raw: &str) -> Option<u64> {
    let mut int_part: u64 = 0;
    let mut frac_part: u64 = 0;
    let mut frac_div: f64 = 1.0;
    let mut seen_dot = false;
    let mut has_digit = false;
    let mut suffix: u8 = 0;

    for &b in raw.as_bytes() {
        if b.is_ascii_digit() {
            if suffix != 0 {
                return None;
            }
            has_digit = true;
            let d = u64::from(b - b'0');
            if !seen_dot {
                int_part = int_part.checked_mul(10)?.checked_add(d)?;
            } else if frac_div < 1e12 {
                frac_part = frac_part * 10 + d;
                frac_div *= 10.0;
            }
        } else if b == b'.' {
            if seen_dot || suffix != 0 {
                return None;
            }
            seen_dot = true;
        } else if matches!(b, b'K' | b'k' | b'M' | b'm') {
            if suffix != 0 {
                return None;
            }
            suffix = b;
        }
    }

    if !has_digit {
        return None;
    }

    match suffix {
        b'K' | b'k' => {
            let val = int_part as f64 + (frac_part as f64 / frac_div);
            Some((val * 1_000.0) as u64)
        }
        b'M' | b'm' => {
            let val = int_part as f64 + (frac_part as f64 / frac_div);
            Some((val * 1_000_000.0) as u64)
        }
        _ if seen_dot => None,
        _ => Some(int_part),
    }
}

#[inline]
fn class_list_has(classes: &str, needle: &str) -> bool {
    classes.split_ascii_whitespace().any(|c| c == needle)
}

#[inline]
fn resolve_nitter_url(base_trimmed: &str, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_owned()
    } else if trimmed.starts_with('/') {
        let mut out = String::with_capacity(base_trimmed.len() + trimmed.len());
        out.push_str(base_trimmed);
        out.push_str(trimmed);
        out
    } else if !trimmed.is_empty() {
        let mut out = String::with_capacity(base_trimmed.len() + 1 + trimmed.len());
        out.push_str(base_trimmed);
        out.push('/');
        out.push_str(trimmed);
        out
    } else {
        String::new()
    }
}

/// Fast-path parser for Nitter relative or absolute status links like
/// `/user/status/123456789#m` or `https://nitter.example/user/status/123456789?s=20`.
fn parse_nitter_status_href(href: &str) -> Option<(String, Option<String>)> {
    let marker = "/status/";
    let status_pos = href.find(marker)?;
    let id_start = status_pos + marker.len();
    let bytes = href.as_bytes();
    let mut id_end = id_start;
    while id_end < bytes.len() && bytes[id_end].is_ascii_digit() {
        id_end += 1;
    }
    if id_end == id_start {
        return None;
    }
    // Verify the ID terminates cleanly (end, `#`, `?`, `/`).
    if id_end < bytes.len() && !matches!(bytes[id_end], b'#' | b'?' | b'/') {
        return None;
    }
    let id = &href[id_start..id_end];
    let prefix = &href[..status_pos];
    let handle_seg = prefix.rsplit('/').next().unwrap_or("");
    let handle = if !handle_seg.is_empty()
        && handle_seg != "i"
        && handle_seg != "web"
        && !handle_seg.contains(':')
    {
        Some(handle_seg.trim_start_matches('@').to_owned())
    } else {
        None
    };
    Some((id.to_owned(), handle))
}

#[inline]
fn is_void_html_tag(tag: &str) -> bool {
    matches!(tag.len(), 2..=6)
        && (tag.eq_ignore_ascii_case("img")
            || tag.eq_ignore_ascii_case("br")
            || tag.eq_ignore_ascii_case("hr")
            || tag.eq_ignore_ascii_case("input")
            || tag.eq_ignore_ascii_case("meta")
            || tag.eq_ignore_ascii_case("link")
            || tag.eq_ignore_ascii_case("source")
            || tag.eq_ignore_ascii_case("area")
            || tag.eq_ignore_ascii_case("base")
            || tag.eq_ignore_ascii_case("col")
            || tag.eq_ignore_ascii_case("embed")
            || tag.eq_ignore_ascii_case("param")
            || tag.eq_ignore_ascii_case("track")
            || tag.eq_ignore_ascii_case("wbr"))
}

/// Zero-allocation HTML attribute lookup inside a tag's attribute slice.
fn extract_tag_attr<'a>(attrs: &'a str, target: &str) -> Option<&'a str> {
    let bytes = attrs.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= len {
            break;
        }
        let name_start = i;
        while i < len
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
            && bytes[i] != b'>'
        {
            i += 1;
        }
        let name = &attrs[name_start..i];
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let val = if i < len && bytes[i] == b'=' {
            i += 1;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= len {
                ""
            } else if bytes[i] == b'"' || bytes[i] == b'\'' {
                let quote = bytes[i];
                i += 1;
                let v_start = i;
                while i < len && bytes[i] != quote {
                    i += 1;
                }
                let v = &attrs[v_start..i];
                if i < len {
                    i += 1;
                }
                v
            } else {
                let v_start = i;
                while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                &attrs[v_start..i]
            }
        } else {
            ""
        };
        if name.eq_ignore_ascii_case(target) {
            return Some(val);
        }
    }
    None
}

fn decode_html_entity(ent: &str) -> Option<char> {
    match ent {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some(' '),
        _ if ent.starts_with('#') => {
            let rest = &ent[1..];
            let code = if let Some(hex) = rest.strip_prefix(['x', 'X']) {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                rest.parse::<u32>().ok()?
            };
            char::from_u32(code)
        }
        _ => None,
    }
}

fn decode_attr_cow(raw: &str) -> Cow<'_, str> {
    if !raw.contains('&') {
        return Cow::Borrowed(raw);
    }
    let mut out = String::with_capacity(raw.len());
    let mut pos = 0usize;
    while let Some(amp_rel) = raw[pos..].find('&') {
        let amp = pos + amp_rel;
        out.push_str(&raw[pos..amp]);
        if let Some(semi_rel) = raw[amp + 1..].find(';') {
            if semi_rel <= 10 {
                let ent = &raw[amp + 1..amp + 1 + semi_rel];
                if let Some(ch) = decode_html_entity(ent) {
                    out.push(ch);
                    pos = amp + 1 + semi_rel + 1;
                    continue;
                }
            }
        }
        out.push('&');
        pos = amp + 1;
    }
    out.push_str(&raw[pos..]);
    Cow::Owned(out)
}

/// Append text to `out`, decoding HTML entities and collapsing whitespace in one pass.
fn append_decoded_collapsed(raw: &str, out: &mut String, pending_space: &mut bool) {
    if raw.is_empty() {
        return;
    }
    if !raw.contains('&') {
        for word in raw.split_whitespace() {
            if *pending_space {
                out.push(' ');
            }
            out.push_str(word);
            *pending_space = true;
        }
        return;
    }
    let decoded = decode_attr_cow(raw);
    for word in decoded.split_whitespace() {
        if *pending_space {
            out.push(' ');
        }
        out.push_str(word);
        *pending_space = true;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NitterScope {
    Content,
    Username,
    Fullname,
    TweetDate,
    Stat,
    Attachments,
    StillImage,
    Video,
    Card,
    CardTitle,
    CardDesc,
    CardDest,
    Quote,
    QuoteUsername,
    QuoteFullname,
    QuoteText,
    QuoteDate,
}

/// Find the end `>` of an HTML tag starting after `<`, respecting quoted attribute values.
#[inline]
fn find_tag_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let mut quote: u8 = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if quote != 0 {
            if b == quote {
                quote = 0;
            }
        } else if b == b'"' || b == b'\'' {
            quote = b;
        } else if b == b'>' {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Parse tweets from a Nitter HTML page (search or profile timeline) using a
/// single-pass byte scanner (zero full DOM construction).
pub fn parse_nitter_timeline_html(html: &str, instance_base: &str) -> Vec<XPost> {
    let bytes = html.as_bytes();
    let base_trimmed = instance_base.trim_end_matches('/');
    let source_channel = format!("nitter:{instance_base}");

    let mut posts = Vec::with_capacity(24);
    let mut seen: HashSet<String> = HashSet::with_capacity(24);
    let mut search_pos = 0usize;

    while let Some(rel) = html[search_pos..].find("timeline-item") {
        let hit = search_pos + rel;
        search_pos = hit + "timeline-item".len();

        // Walk backward to the opening `<` of this element (abort if `>` seen first).
        let mut lt_pos = None;
        let mut i = hit;
        while i > 0 {
            i -= 1;
            let b = bytes[i];
            if b == b'<' {
                lt_pos = Some(i);
                break;
            }
            if b == b'>' {
                break;
            }
        }
        let Some(tag_open) = lt_pos else {
            continue;
        };
        let Some(tag_close) = find_tag_end(bytes, tag_open + 1) else {
            break;
        };
        let tag_inner = &html[tag_open + 1..tag_close];
        let trimmed_inner = tag_inner.trim_start();
        if trimmed_inner.starts_with('/') || trimmed_inner.starts_with('!') {
            continue;
        }
        let name_end = trimmed_inner
            .bytes()
            .position(|b| b.is_ascii_whitespace() || b == b'/')
            .unwrap_or(trimmed_inner.len());
        let root_attrs = &trimmed_inner[name_end..];
        let Some(root_classes) = extract_tag_attr(root_attrs, "class") else {
            continue;
        };
        if !class_list_has(root_classes, "timeline-item")
            || class_list_has(root_classes, "show-more")
            || class_list_has(root_classes, "unavailable")
        {
            continue;
        }

        // Single-pass scan inside this `.timeline-item` until its matching closing tag.
        let mut pos = tag_close + 1;
        let mut depth: i32 = 1;
        let mut scopes: Vec<(NitterScope, i32)> = Vec::with_capacity(8);

        let mut content = String::new();
        let mut content_ws = false;
        let mut content_done = false;
        let mut username = String::new();
        let mut username_ws = false;
        let mut username_done = false;
        let mut fullname = String::new();
        let mut fullname_ws = false;
        let mut fullname_done = false;
        let mut date_href: Option<String> = None;
        let mut date_title: Option<String> = None;
        let mut tweet_link_href: Option<String> = None;
        let mut tweet_link_title: Option<String> = None;

        let mut replies = None;
        let mut retweets = None;
        let mut likes = None;
        let mut stat_idx = 0usize;
        let mut stat_buf = String::new();
        let mut stat_ws = false;
        let mut stat_comment = false;
        let mut stat_rt = false;
        let mut stat_heart = false;

        let mut media_urls: Vec<String> = Vec::new();
        let mut media_items: Vec<XMediaItem> = Vec::new();
        let mut pending_still_idx: Option<usize> = None;
        let mut video_captured = false;

        let mut card_url: Option<String> = None;
        let mut card_title = String::new();
        let mut card_title_ws = false;
        let mut card_desc = String::new();
        let mut card_desc_ws = false;
        let mut card_dest = String::new();
        let mut card_dest_ws = false;
        let mut card_image: Option<String> = None;

        let mut has_quote = false;
        let mut quote_href: Option<String> = None;
        let mut quote_title_ts: Option<String> = None;
        let mut quote_username = String::new();
        let mut quote_username_ws = false;
        let mut quote_fullname = String::new();
        let mut quote_fullname_ws = false;
        let mut quote_text = String::new();
        let mut quote_text_ws = false;

        while pos < bytes.len() && depth > 0 {
            let next_lt = match html[pos..].find('<') {
                Some(r) => pos + r,
                None => bytes.len(),
            };
            if next_lt > pos {
                if let Some(&(active, _)) = scopes.last() {
                    let chunk = &html[pos..next_lt];
                    match active {
                        NitterScope::Content => {
                            append_decoded_collapsed(chunk, &mut content, &mut content_ws)
                        }
                        NitterScope::Username => {
                            append_decoded_collapsed(chunk, &mut username, &mut username_ws)
                        }
                        NitterScope::Fullname => {
                            append_decoded_collapsed(chunk, &mut fullname, &mut fullname_ws)
                        }
                        NitterScope::Stat => {
                            append_decoded_collapsed(chunk, &mut stat_buf, &mut stat_ws)
                        }
                        NitterScope::CardTitle => {
                            append_decoded_collapsed(chunk, &mut card_title, &mut card_title_ws)
                        }
                        NitterScope::CardDesc => {
                            append_decoded_collapsed(chunk, &mut card_desc, &mut card_desc_ws)
                        }
                        NitterScope::CardDest => {
                            append_decoded_collapsed(chunk, &mut card_dest, &mut card_dest_ws)
                        }
                        NitterScope::QuoteUsername => append_decoded_collapsed(
                            chunk,
                            &mut quote_username,
                            &mut quote_username_ws,
                        ),
                        NitterScope::QuoteFullname => append_decoded_collapsed(
                            chunk,
                            &mut quote_fullname,
                            &mut quote_fullname_ws,
                        ),
                        NitterScope::QuoteText => {
                            append_decoded_collapsed(chunk, &mut quote_text, &mut quote_text_ws)
                        }
                        _ => {}
                    }
                }
            }
            if next_lt >= bytes.len() {
                pos = bytes.len();
                break;
            }

            // Skip HTML comments `<!-- ... -->`
            if html[next_lt..].starts_with("<!--") {
                pos = match html[next_lt + 4..].find("-->") {
                    Some(r) => next_lt + 4 + r + 3,
                    None => bytes.len(),
                };
                continue;
            }

            let Some(gt) = find_tag_end(bytes, next_lt + 1) else {
                pos = bytes.len();
                break;
            };
            let raw_tag = html[next_lt + 1..gt].trim();
            pos = gt + 1;

            if raw_tag.is_empty() || raw_tag.starts_with('!') {
                continue;
            }

            if raw_tag.starts_with('/') {
                depth -= 1;
                while let Some(&(sc, enter_depth)) = scopes.last() {
                    if depth < enter_depth {
                        scopes.pop();
                        match sc {
                            NitterScope::Content => content_done = true,
                            NitterScope::Username => username_done = true,
                            NitterScope::Fullname => fullname_done = true,
                            NitterScope::StillImage => pending_still_idx = None,
                            NitterScope::Stat => {
                                let num = parse_stat_number(&stat_buf);
                                if stat_comment || (!stat_rt && !stat_heart && stat_idx == 0) {
                                    replies = num;
                                } else if stat_rt || (!stat_comment && !stat_heart && stat_idx == 1)
                                {
                                    retweets = num;
                                } else if stat_heart || stat_idx == 3 {
                                    likes = num;
                                }
                                stat_idx += 1;
                                stat_buf.clear();
                                stat_ws = false;
                                stat_comment = false;
                                stat_rt = false;
                                stat_heart = false;
                            }
                            _ => {}
                        }
                    } else {
                        break;
                    }
                }
                continue;
            }

            let self_closing = raw_tag.ends_with('/');
            let tag_body = if self_closing {
                raw_tag[..raw_tag.len() - 1].trim_end()
            } else {
                raw_tag
            };
            let name_end = tag_body
                .bytes()
                .position(|b| b.is_ascii_whitespace())
                .unwrap_or(tag_body.len());
            let tag_name = &tag_body[..name_end];
            let attrs = &tag_body[name_end..];
            let is_void = self_closing || is_void_html_tag(tag_name);

            if !is_void {
                depth += 1;
            }

            let classes = extract_tag_attr(attrs, "class").unwrap_or("");
            let active_scope = scopes.last().map(|&(s, _)| s);

            match active_scope {
                None => {
                    if !classes.is_empty() {
                        if !has_quote && class_list_has(classes, "quote") {
                            has_quote = true;
                            if !is_void {
                                scopes.push((NitterScope::Quote, depth));
                            }
                        } else if class_list_has(classes, "attachments") {
                            if !is_void {
                                scopes.push((NitterScope::Attachments, depth));
                            }
                        } else if class_list_has(classes, "card") {
                            if !is_void {
                                scopes.push((NitterScope::Card, depth));
                            }
                        } else if !content_done && class_list_has(classes, "tweet-content") {
                            if !is_void {
                                scopes.push((NitterScope::Content, depth));
                            }
                        } else if !username_done && class_list_has(classes, "username") {
                            if !is_void {
                                scopes.push((NitterScope::Username, depth));
                            }
                        } else if !fullname_done && class_list_has(classes, "fullname") {
                            if !is_void {
                                scopes.push((NitterScope::Fullname, depth));
                            }
                        } else if class_list_has(classes, "tweet-stat") {
                            if !is_void {
                                scopes.push((NitterScope::Stat, depth));
                            }
                        } else if date_href.is_none() && class_list_has(classes, "tweet-date") {
                            if !is_void {
                                scopes.push((NitterScope::TweetDate, depth));
                            }
                        } else if tweet_link_href.is_none()
                            && tag_name.eq_ignore_ascii_case("a")
                            && class_list_has(classes, "tweet-link")
                        {
                            if let Some(h) = extract_tag_attr(attrs, "href") {
                                tweet_link_href = Some(decode_attr_cow(h).into_owned());
                            }
                            if let Some(t) = extract_tag_attr(attrs, "title") {
                                tweet_link_title = Some(decode_attr_cow(t).into_owned());
                            }
                        }
                    }
                }
                Some(NitterScope::TweetDate) => {
                    if date_href.is_none() && tag_name.eq_ignore_ascii_case("a") {
                        if let Some(h) = extract_tag_attr(attrs, "href") {
                            date_href = Some(decode_attr_cow(h).into_owned());
                        }
                        if let Some(t) = extract_tag_attr(attrs, "title") {
                            date_title = Some(decode_attr_cow(t).into_owned());
                        }
                    }
                }
                Some(NitterScope::Stat) => {
                    if !classes.is_empty() {
                        if class_list_has(classes, "icon-comment") {
                            stat_comment = true;
                        }
                        if class_list_has(classes, "icon-retweet") {
                            stat_rt = true;
                        }
                        if class_list_has(classes, "icon-heart") {
                            stat_heart = true;
                        }
                    }
                }
                Some(NitterScope::Attachments) => {
                    if tag_name.eq_ignore_ascii_case("a") && class_list_has(classes, "still-image")
                    {
                        if let Some(href) = extract_tag_attr(attrs, "href") {
                            let decoded = decode_attr_cow(href);
                            let resolved = resolve_nitter_url(base_trimmed, &decoded);
                            if !resolved.is_empty() && !media_urls.iter().any(|u| u == &resolved) {
                                let idx = media_items.len();
                                media_urls.push(resolved.clone());
                                media_items.push(XMediaItem {
                                    url: resolved,
                                    kind: Some("photo".to_owned()),
                                    alt_text: None,
                                    width: None,
                                    height: None,
                                });
                                if !is_void {
                                    pending_still_idx = Some(idx);
                                    scopes.push((NitterScope::StillImage, depth));
                                }
                            }
                        }
                    } else if tag_name.eq_ignore_ascii_case("video") {
                        video_captured = false;
                        if let Some(src) = extract_tag_attr(attrs, "src") {
                            let decoded = decode_attr_cow(src);
                            let resolved = resolve_nitter_url(base_trimmed, &decoded);
                            if !resolved.is_empty() && !media_urls.iter().any(|u| u == &resolved) {
                                media_urls.push(resolved.clone());
                                media_items.push(XMediaItem {
                                    url: resolved,
                                    kind: Some("video".to_owned()),
                                    alt_text: None,
                                    width: None,
                                    height: None,
                                });
                                video_captured = true;
                            }
                        }
                        if !is_void {
                            scopes.push((NitterScope::Video, depth));
                        } else if !video_captured {
                            if let Some(poster) = extract_tag_attr(attrs, "poster") {
                                let decoded = decode_attr_cow(poster);
                                let resolved = resolve_nitter_url(base_trimmed, &decoded);
                                if !resolved.is_empty()
                                    && !media_urls.iter().any(|u| u == &resolved)
                                {
                                    media_urls.push(resolved.clone());
                                    media_items.push(XMediaItem {
                                        url: resolved,
                                        kind: Some("video".to_owned()),
                                        alt_text: None,
                                        width: None,
                                        height: None,
                                    });
                                }
                            }
                        }
                    }
                }
                Some(NitterScope::StillImage) => {
                    if let Some(idx) = pending_still_idx {
                        if tag_name.eq_ignore_ascii_case("img")
                            && media_items[idx].alt_text.is_none()
                        {
                            if let Some(alt) = extract_tag_attr(attrs, "alt") {
                                let decoded = decode_attr_cow(alt);
                                let trimmed = decoded.trim();
                                if !trimmed.is_empty() {
                                    media_items[idx].alt_text = Some(trimmed.to_owned());
                                }
                            }
                        }
                    }
                }
                Some(NitterScope::Video) => {
                    if !video_captured && tag_name.eq_ignore_ascii_case("source") {
                        if let Some(src) = extract_tag_attr(attrs, "src") {
                            let decoded = decode_attr_cow(src);
                            let resolved = resolve_nitter_url(base_trimmed, &decoded);
                            if !resolved.is_empty() && !media_urls.iter().any(|u| u == &resolved) {
                                media_urls.push(resolved.clone());
                                media_items.push(XMediaItem {
                                    url: resolved,
                                    kind: Some("video".to_owned()),
                                    alt_text: None,
                                    width: None,
                                    height: None,
                                });
                                video_captured = true;
                            }
                        }
                    }
                }
                Some(NitterScope::Card) => {
                    if card_url.is_none() && tag_name.eq_ignore_ascii_case("a") {
                        if let Some(href) = extract_tag_attr(attrs, "href") {
                            let decoded = decode_attr_cow(href);
                            let resolved = resolve_nitter_url(base_trimmed, &decoded);
                            if !resolved.is_empty() {
                                card_url = Some(resolved);
                            }
                        }
                    }
                    if card_title.is_empty() && class_list_has(classes, "card-title") {
                        if !is_void {
                            scopes.push((NitterScope::CardTitle, depth));
                        }
                    } else if card_desc.is_empty() && class_list_has(classes, "card-description") {
                        if !is_void {
                            scopes.push((NitterScope::CardDesc, depth));
                        }
                    } else if card_dest.is_empty() && class_list_has(classes, "card-destination") {
                        if !is_void {
                            scopes.push((NitterScope::CardDest, depth));
                        }
                    } else if card_image.is_none() && tag_name.eq_ignore_ascii_case("img") {
                        if let Some(src) = extract_tag_attr(attrs, "src") {
                            let decoded = decode_attr_cow(src);
                            let resolved = resolve_nitter_url(base_trimmed, &decoded);
                            if !resolved.is_empty() {
                                card_image = Some(resolved);
                            }
                        }
                    }
                }
                Some(NitterScope::Quote) => {
                    if quote_href.is_none()
                        && tag_name.eq_ignore_ascii_case("a")
                        && class_list_has(classes, "quote-link")
                    {
                        if let Some(href) = extract_tag_attr(attrs, "href") {
                            quote_href = Some(decode_attr_cow(href).into_owned());
                        }
                    } else if class_list_has(classes, "tweet-date") {
                        if !is_void {
                            scopes.push((NitterScope::QuoteDate, depth));
                        }
                    } else if quote_username.is_empty() && class_list_has(classes, "username") {
                        if !is_void {
                            scopes.push((NitterScope::QuoteUsername, depth));
                        }
                    } else if quote_fullname.is_empty() && class_list_has(classes, "fullname") {
                        if !is_void {
                            scopes.push((NitterScope::QuoteFullname, depth));
                        }
                    } else if quote_text.is_empty()
                        && (class_list_has(classes, "quote-text")
                            || class_list_has(classes, "tweet-content"))
                        && !is_void
                    {
                        scopes.push((NitterScope::QuoteText, depth));
                    }
                }
                Some(NitterScope::QuoteDate) if tag_name.eq_ignore_ascii_case("a") => {
                    if quote_href.is_none() {
                        if let Some(href) = extract_tag_attr(attrs, "href") {
                            quote_href = Some(decode_attr_cow(href).into_owned());
                        }
                    }
                    if quote_title_ts.is_none() {
                        if let Some(t) = extract_tag_attr(attrs, "title") {
                            quote_title_ts = Some(decode_attr_cow(t).into_owned());
                        }
                    }
                }
                _ => {}
            }
        }

        // Advance outer search past the entire `.timeline-item` block.
        search_pos = pos;

        let href = date_href
            .as_deref()
            .or(tweet_link_href.as_deref())
            .unwrap_or("");
        let title_ts = date_title.or(tweet_link_title);

        let parsed = parse_nitter_status_href(href).or_else(|| {
            let full_link = resolve_nitter_url(base_trimmed, href);
            parse_status_target(&full_link)
                .ok()
                .map(|t| (t.id, t.handle))
        });
        let Some((target_id, target_handle)) = parsed else {
            continue;
        };
        if !seen.insert(target_id.clone()) {
            continue;
        }

        let author_handle = {
            let clean = username.trim_start_matches('@');
            if !clean.is_empty() {
                Some(clean.to_owned())
            } else {
                target_handle
            }
        };
        let author_name = if !fullname.is_empty() {
            Some(fullname)
        } else {
            None
        };

        let canonical_url = match &author_handle {
            Some(h) => format!("https://x.com/{h}/status/{target_id}"),
            None => format!("https://x.com/i/status/{target_id}"),
        };

        let (created_epoch, created_at) = match title_ts {
            Some(raw) => match parse_timestamp(&raw) {
                Some((ep, iso)) => (Some(ep), Some(iso)),
                None => (None, Some(raw)),
            },
            None => (None, None),
        };

        let card = if !card_title.is_empty() || !card_desc.is_empty() || card_url.is_some() {
            Some(XCardPreview {
                title: (!card_title.is_empty()).then_some(card_title),
                description: (!card_desc.is_empty()).then_some(card_desc),
                url: card_url,
                domain: (!card_dest.is_empty()).then_some(card_dest),
                image_url: card_image,
            })
        } else {
            None
        };

        let quote = if has_quote {
            quote_href
                .as_deref()
                .and_then(parse_nitter_status_href)
                .map(|(qid, qhref_handle)| {
                    let q_handle = {
                        let clean = quote_username.trim_start_matches('@');
                        if !clean.is_empty() {
                            Some(clean.to_owned())
                        } else {
                            qhref_handle
                        }
                    };
                    let q_url = match &q_handle {
                        Some(h) => format!("https://x.com/{h}/status/{qid}"),
                        None => format!("https://x.com/i/status/{qid}"),
                    };
                    let (q_ep, q_iso) = match quote_title_ts {
                        Some(raw) => match parse_timestamp(&raw) {
                            Some((ep, iso)) => (Some(ep), Some(iso)),
                            None => (None, Some(raw)),
                        },
                        None => (None, None),
                    };
                    Box::new(XPost {
                        id: qid,
                        url: q_url,
                        author_handle: q_handle,
                        author_name: (!quote_fullname.is_empty()).then_some(quote_fullname),
                        text: quote_text,
                        created_at: q_iso,
                        created_epoch: q_ep,
                        source_channel: Some(source_channel.clone()),
                        kind: Some("post".to_owned()),
                        ..Default::default()
                    })
                })
        } else {
            None
        };

        posts.push(XPost {
            id: target_id,
            url: canonical_url,
            author_handle,
            author_name,
            text: content,
            created_at,
            created_epoch,
            likes,
            retweets,
            replies,
            media_urls,
            media_items,
            card,
            quote,
            source_channel: Some(source_channel.clone()),
            kind: Some("post".to_owned()),
            ..Default::default()
        });
    }

    posts
}

#[cfg(test)]
mod bench_tests {
    use super::*;
    use crate::sources_x::render::{render_markdown, render_text};
    use crate::sources_x::yahoo_realtime::{
        extract_next_data_json, parse_yahoo_timeline_html, parse_yahoo_trends_html,
    };
    use serde_json::json;
    use std::hint::black_box;
    use std::time::Instant;

    fn build_nitter_html(count: usize) -> String {
        let mut html = String::with_capacity(count * 1024 + 512);
        html.push_str(
            "<!DOCTYPE html><html><head><title>Nitter</title></head><body><div class=\"timeline\">",
        );
        for i in 0..count {
            let id = 1_900_000_000_000_000_000u64 + i as u64;
            html.push_str(&format!(
                r#"<div class="timeline-item">
  <div class="tweet-body">
    <div class="tweet-header">
      <a class="fullname" href="/user_{i}">Rust Developer {i}</a>
      <a class="username" href="/user_{i}">@user_{i}</a>
      <span class="tweet-date"><a href="/user_{i}/status/{id}#m" title="Dec 11, 2026 · 5:30 AM UTC">Dec 11</a></span>
    </div>
    <div class="tweet-content media-body">Benchmarking   single-pass   DOM   extraction   in   RustScrapling   #{i}   https://example.com/post/{i}</div>
    <div class="attachments"><div class="gallery-row"><div class="attachment image"><a class="still-image" href="/pic/orig/media%2Fphoto_{i}.jpg"><img src="/pic/media%2Fphoto_{i}.jpg" alt="Diagram {i}" /></a></div></div></div>
    <div class="card"><a class="card-container" href="https://example.com/article/{i}"><div class="card-content"><h2 class="card-title">Article Title {i}</h2><p class="card-description">Summary for article {i}</p><span class="card-destination">example.com</span></div></a></div>
    <div class="quote quote-big"><a class="quote-link" href="/quoted_{i}/status/{qid}#m"></a><div class="tweet-name-row"><a class="fullname">Quoted Author {i}</a><a class="username">@quoted_{i}</a></div><div class="quote-text">Quoted post content #{i}</div></div>
    <div class="tweet-stats">
      <span class="tweet-stat"><div class="icon-container"><span class="icon-comment"></span> {replies}</div></span>
      <span class="tweet-stat"><div class="icon-container"><span class="icon-retweet"></span> {rts}K</div></span>
      <span class="tweet-stat"><div class="icon-container"><span class="icon-quote"></span> 12</div></span>
      <span class="tweet-stat"><div class="icon-container"><span class="icon-heart"></span> {likes}.5K</div></span>
    </div>
  </div>
</div>"#,
                qid = id - 1000,
                replies = (i % 40) + 1,
                rts = (i % 9) + 1,
                likes = (i % 50) + 1,
            ));
        }
        html.push_str(
            "<div class=\"timeline-item show-more\"><a href=\"?cursor=next\">Load more</a></div>",
        );
        html.push_str("</div></body></html>");
        html
    }

    fn build_fxembed_tweets(count: usize) -> Vec<Value> {
        (0..count)
            .map(|i| {
                json!({
                    "id": format!("{}", 1_910_000_000_000_000_000u64 + i as u64),
                    "url": format!("https://x.com/rustdev_{i}/status/{}", 1_910_000_000_000_000_000u64 + i as u64),
                    "text": format!("Shipping Loop 3 parser optimizations #{i} with zero-alloc timestamps and media extraction."),
                    "created_at": "Fri Dec 11 05:30:00 +0000 2026",
                    "author": {
                        "screen_name": format!("rustdev_{i}"),
                        "name": format!("Rust Dev {i}"),
                        "followers": 12000 + i * 17,
                        "following": 250,
                        "statuses": 4200,
                        "likes": 9100,
                        "description": "Systems programming in Rust",
                        "joined": "Thu Sep 21 22:20:07 +0000 2023",
                        "avatar_url": format!("https://pbs.twimg.com/avatar_{i}.png")
                    },
                    "likes": 420 + i,
                    "reposts": 55 + i,
                    "replies": 14,
                    "views": 18500,
                    "bookmarks": 32,
                    "quotes": 7,
                    "lang": "en",
                    "media": {
                        "photos": [
                            {"url": format!("https://pbs.twimg.com/media/p_{i}_1.jpg"), "altText": "Bench chart", "width": 1200, "height": 800},
                            {"url": format!("https://pbs.twimg.com/media/p_{i}_2.jpg"), "width": 1200, "height": 800}
                        ],
                        "videos": [
                            {"url": format!("https://video.twimg.com/v_{i}.mp4"), "width": 1920, "height": 1080}
                        ]
                    },
                    "card": {
                        "title": format!("RustScrapling Benchmark {i}"),
                        "description": "Fast HTML and JSON extraction",
                        "url": format!("https://example.com/bench/{i}"),
                        "domain": "example.com",
                        "image": format!("https://example.com/img/{i}.png")
                    },
                    "quote": {
                        "id": format!("{}", 1_909_000_000_000_000_000u64 + i as u64),
                        "text": format!("Previous benchmark baseline #{i}"),
                        "created_at": "Thu Dec 10 12:00:00 +0000 2026",
                        "author": {"screen_name": "baseline_op", "name": "Baseline OP"},
                        "likes": 100
                    }
                })
            })
            .collect()
    }

    fn build_syndication_tweets(count: usize) -> Vec<Value> {
        (0..count)
            .map(|i| {
                json!({
                    "id_str": format!("{}", 1_920_000_000_000_000_000u64 + i as u64),
                    "text": format!("Syndication payload #{i} with binding_values card and mediaDetails."),
                    "created_at": "2026-12-11T05:30:00.000Z",
                    "user": {
                        "screen_name": format!("syn_user_{i}"),
                        "name": format!("Syn User {i}")
                    },
                    "favorite_count": 300 + i,
                    "retweet_count": 40 + i,
                    "conversation_count": 9,
                    "mediaDetails": [
                        {
                            "media_url_https": format!("https://pbs.twimg.com/media/syn_{i}.jpg"),
                            "type": "photo",
                            "ext_alt_text": "Syndication alt",
                            "original_info": {"width": 1024, "height": 768}
                        }
                    ],
                    "card": {
                        "url": format!("https://t.co/abc{i}"),
                        "binding_values": {
                            "title": {"string_value": format!("Syn Card {i}")},
                            "description": {"string_value": "Card summary text"},
                            "card_url": {"string_value": format!("https://example.org/syn/{i}")},
                            "domain": {"string_value": "example.org"},
                            "summary_photo_image_large": {"image_value": {"url": format!("https://example.org/img/{i}.jpg")}}
                        }
                    }
                })
            })
            .collect()
    }

    fn build_yahoo_timeline_html(count: usize, padding_scripts: usize) -> String {
        let mut html = String::with_capacity(padding_scripts * 1200 + count * 900);
        html.push_str("<!DOCTYPE html><html><head>");
        for i in 0..padding_scripts {
            html.push_str(&format!(
                "<script type=\"text/javascript\">window.__chunk_{i} = \"{}\";</script>",
                "x".repeat(1000)
            ));
        }
        html.push_str("</head><body><div id=\"__next\"></div><script id=\"__NEXT_DATA__\" type=\"application/json\">");
        let entries: Vec<Value> = (0..count)
            .map(|i| {
                json!({
                    "id": format!("{}", 1_930_000_000_000_000_000u64 + i as u64),
                    "screenName": format!("jp_user_{i}"),
                    "name": format!("日本語ユーザー{i}"),
                    "displayText": [
                        format!("沼津港の海鮮丼が美味しい #{i} "),
                        {"text": "#沼津 "},
                        {"text": "https://example.jp/item"}
                    ],
                    "createdAt": 1796967000i64 - (i as i64 * 60),
                    "likesCount": 120 + i,
                    "rtCount": 25 + i,
                    "replyCount": 4,
                    "media": [
                        {"type": "image", "item": {"mediaUrl": format!("https://pbs.twimg.com/media/yh_{i}_1.jpg"), "width": 1200, "height": 900}},
                        {"type": "image", "item": {"mediaUrl": format!("https://pbs.twimg.com/media/yh_{i}_2.jpg")}}
                    ],
                    "mentions": [{"screenName": "numazu_city"}, {"screenName": "shizuoka_info"}],
                    "hashtags": [{"text": "沼津"}, {"text": "静岡"}]
                })
            })
            .collect();
        let next_data = json!({
            "props": {
                "pageProps": {
                    "pageData": {
                        "timeline": { "entry": entries },
                        "pagination": {
                            "hasNext": true,
                            "params": {
                                "p": "沼津",
                                "oldestTweetId": "1930000000000000000",
                                "rkf": 1
                            }
                        }
                    }
                }
            }
        });
        html.push_str(&next_data.to_string());
        html.push_str("</script></body></html>");
        html
    }

    fn build_yahoo_trends_html(count: usize) -> String {
        let items: Vec<Value> = (0..count)
            .map(|i| {
                json!({
                    "rank": i + 1,
                    "query": format!("トレンドワード{i}"),
                    "tweetCount": 50000 - i * 1000,
                    "genre": "エンタメ",
                    "rankDiff": 2,
                    "rankUp": true,
                    "childBuzz": [
                        {"query": format!("関連ワードA_{i}")},
                        {"query": format!("関連ワードB_{i}")}
                    ]
                })
            })
            .collect();
        let next_data = json!({
            "props": {
                "pageProps": {
                    "pageData": {
                        "buzzTrend": {
                            "buzzTimestamp": 1796967000i64,
                            "items": items
                        }
                    }
                }
            }
        });
        format!(
            "<!DOCTYPE html><html><head><script>var a=1;</script></head><body><script id=\"__NEXT_DATA__\" type=\"application/json\">{}</script></body></html>",
            next_data
        )
    }

    fn build_yahoo_botwall_html(size_kb: usize) -> String {
        let mut html = String::with_capacity(size_kb * 1024 + 256);
        html.push_str("<!DOCTYPE html><html><head><title>Yahoo</title></head><body>");
        for _ in 0..size_kb {
            html.push_str("<div>");
            html.push_str(&"A".repeat(1000));
            html.push_str("</div>");
        }
        html.push_str("<p>Unusual Traffic detected on your network</p></body></html>");
        html
    }

    fn build_render_payload(count: usize) -> Value {
        let posts: Vec<Value> = (0..count)
            .map(|i| {
                json!({
                    "id": format!("{}", 1_940_000_000_000_000_000u64 + i as u64),
                    "url": format!("https://x.com/render_u_{i}/status/{}", 1_940_000_000_000_000_000u64 + i as u64),
                    "author_handle": format!("render_u_{i}"),
                    "author_name": format!("Render User {i}"),
                    "created_at": "2026-12-11T05:30:00Z",
                    "text": format!("Rendered post body #{i} with multiple metrics, media, card, and quoted tweet."),
                    "likes": 500 + i,
                    "retweets": 80 + i,
                    "replies": 15 + i,
                    "views": 25000 + i * 100,
                    "bookmarks": 40,
                    "quotes": 6,
                    "media": [
                        {"url": format!("https://pbs.twimg.com/media/r_{i}.jpg"), "kind": "photo", "alt_text": "Diagram description"}
                    ],
                    "card": {
                        "title": format!("Card Title {i}"),
                        "url": format!("https://example.com/c/{i}")
                    },
                    "quote": {
                        "author_handle": "quoted_user",
                        "text": format!("Quoted text for #{i}")
                    },
                    "all_terms_matched": true,
                    "term_coverage": 1.0
                })
            })
            .collect();
        json!({
            "command": "x search",
            "channel": "fxembed_v2",
            "elapsed_ms": 142,
            "freshness": "2026-12-11T05:30:00Z",
            "instance": "https://api.fxtwitter.com",
            "all_terms_matched": true,
            "result_count": count,
            "unique_authors": count,
            "hydrated_count": count,
            "top_likes": 530,
            "profile": {
                "handle": "rustlang",
                "name": "Rust Language",
                "followers": 350000,
                "following": 120,
                "tweets": 4800,
                "likes": 12000,
                "joined": "2012-01-01T00:00:00Z",
                "description": "Empowering everyone to build reliable and efficient software."
            },
            "posts": posts
        })
    }

    #[test]
    #[ignore]
    fn bench_loop3_02_x_parsers() {
        let nitter_html = build_nitter_html(25);
        let fx_tweets = build_fxembed_tweets(20);
        let syn_tweets = build_syndication_tweets(20);
        let yahoo_html = build_yahoo_timeline_html(30, 120);
        let yahoo_trends_html = build_yahoo_trends_html(20);
        let yahoo_botwall_html = build_yahoo_botwall_html(100);
        let render_payload = build_render_payload(30);
        let timestamps = [
            "2026-12-11T05:30:00Z",
            "Fri Dec 11 05:30:00 +0000 2026",
            "Dec 11, 2026 · 5:30 AM UTC",
            "Dec 11, 2026 · 17:30 UTC",
        ];

        // Warmup
        for _ in 0..5 {
            black_box(parse_nitter_timeline_html(
                &nitter_html,
                "https://nitter.example",
            ));
            for t in &fx_tweets {
                black_box(parse_fx_tweet(t, "fxembed_v2"));
            }
            for t in &syn_tweets {
                black_box(parse_fx_tweet(t, "syndication"));
            }
            black_box(parse_yahoo_timeline_html(&yahoo_html, "yahoo_realtime")).ok();
            black_box(parse_yahoo_trends_html(&yahoo_trends_html)).ok();
            let _ = black_box(extract_next_data_json(&yahoo_botwall_html));
            black_box(render_markdown(&render_payload));
            black_box(render_text(&render_payload));
        }

        // 1. Nitter HTML timeline (25 items x 100 iters)
        let iters = 100u32;
        let t0 = Instant::now();
        let mut total_posts = 0usize;
        for _ in 0..iters {
            let p = parse_nitter_timeline_html(black_box(&nitter_html), "https://nitter.example");
            total_posts += p.len();
            black_box(p);
        }
        let d_nitter = t0.elapsed();

        // 2. FxEmbed v2 tweets (20 tweets x 1000 iters)
        let fx_iters = 1000u32;
        let t0 = Instant::now();
        for _ in 0..fx_iters {
            for t in &fx_tweets {
                black_box(parse_fx_tweet(black_box(t), "fxembed_v2"));
            }
        }
        let d_fx = t0.elapsed();

        // 3. Syndication tweets (20 tweets x 1000 iters)
        let t0 = Instant::now();
        for _ in 0..fx_iters {
            for t in &syn_tweets {
                black_box(parse_fx_tweet(black_box(t), "syndication"));
            }
        }
        let d_syn = t0.elapsed();

        // 4. Timestamps (4 formats x 25_000 iters = 100k parses)
        let ts_iters = 25_000u32;
        let t0 = Instant::now();
        for _ in 0..ts_iters {
            for ts in &timestamps {
                black_box(parse_timestamp(black_box(ts)));
            }
        }
        let d_ts = t0.elapsed();

        // 5. Yahoo extract_next_data_json (150KB HTML hit x 1000 iters)
        let yh_scan_iters = 1000u32;
        let t0 = Instant::now();
        for _ in 0..yh_scan_iters {
            black_box(extract_next_data_json(black_box(&yahoo_html))).unwrap();
        }
        let d_yh_hit = t0.elapsed();

        // 6. Yahoo extract_next_data_json (100KB bot-wall miss x 1000 iters)
        let t0 = Instant::now();
        for _ in 0..yh_scan_iters {
            let _ = black_box(extract_next_data_json(black_box(&yahoo_botwall_html)));
        }
        let d_yh_bot = t0.elapsed();

        // 7. Yahoo timeline HTML end-to-end (30 entries x 300 iters)
        let yh_tl_iters = 300u32;
        let t0 = Instant::now();
        for _ in 0..yh_tl_iters {
            black_box(parse_yahoo_timeline_html(
                black_box(&yahoo_html),
                "yahoo_realtime",
            ))
            .unwrap();
        }
        let d_yh_tl = t0.elapsed();

        // 8. Yahoo trends HTML end-to-end (20 trends x 1000 iters)
        let t0 = Instant::now();
        for _ in 0..yh_scan_iters {
            black_box(parse_yahoo_trends_html(black_box(&yahoo_trends_html))).unwrap();
        }
        let d_yh_tr = t0.elapsed();

        // 9. render_markdown (30 posts x 1000 iters)
        let r_iters = 1000u32;
        let t0 = Instant::now();
        for _ in 0..r_iters {
            black_box(render_markdown(black_box(&render_payload)));
        }
        let d_rmd = t0.elapsed();

        // 10. render_text (30 posts x 1000 iters)
        let t0 = Instant::now();
        for _ in 0..r_iters {
            black_box(render_text(black_box(&render_payload)));
        }
        let d_rtxt = t0.elapsed();

        println!("=== L3-02 BENCHMARK RESULTS ===");
        println!(
            "nitter_timeline_25posts:    {:.2} us/page  (total {:.2} ms, posts={})",
            d_nitter.as_secs_f64() * 1e6 / f64::from(iters),
            d_nitter.as_secs_f64() * 1e3,
            total_posts
        );
        println!(
            "fxembed_v2_20tweets:        {:.2} us/batch (total {:.2} ms)",
            d_fx.as_secs_f64() * 1e6 / f64::from(fx_iters),
            d_fx.as_secs_f64() * 1e3
        );
        println!(
            "syndication_20tweets:       {:.2} us/batch (total {:.2} ms)",
            d_syn.as_secs_f64() * 1e6 / f64::from(fx_iters),
            d_syn.as_secs_f64() * 1e3
        );
        println!(
            "parse_timestamp_4fmts:      {:.2} ns/call  (total {:.2} ms)",
            d_ts.as_secs_f64() * 1e9 / f64::from(ts_iters * 4),
            d_ts.as_secs_f64() * 1e3
        );
        println!(
            "yahoo_next_data_150kb_hit:  {:.2} us/call  (total {:.2} ms)",
            d_yh_hit.as_secs_f64() * 1e6 / f64::from(yh_scan_iters),
            d_yh_hit.as_secs_f64() * 1e3
        );
        println!(
            "yahoo_next_data_100kb_bot:  {:.2} us/call  (total {:.2} ms)",
            d_yh_bot.as_secs_f64() * 1e6 / f64::from(yh_scan_iters),
            d_yh_bot.as_secs_f64() * 1e3
        );
        println!(
            "yahoo_timeline_30posts:     {:.2} us/page  (total {:.2} ms)",
            d_yh_tl.as_secs_f64() * 1e6 / f64::from(yh_tl_iters),
            d_yh_tl.as_secs_f64() * 1e3
        );
        println!(
            "yahoo_trends_20items:       {:.2} us/page  (total {:.2} ms)",
            d_yh_tr.as_secs_f64() * 1e6 / f64::from(yh_scan_iters),
            d_yh_tr.as_secs_f64() * 1e3
        );
        println!(
            "render_markdown_30posts:    {:.2} us/call  (total {:.2} ms)",
            d_rmd.as_secs_f64() * 1e6 / f64::from(r_iters),
            d_rmd.as_secs_f64() * 1e3
        );
        println!(
            "render_text_30posts:        {:.2} us/call  (total {:.2} ms)",
            d_rtxt.as_secs_f64() * 1e6 / f64::from(r_iters),
            d_rtxt.as_secs_f64() * 1e3
        );
    }

    #[test]
    fn nitter_extracts_media_card_and_quote_without_leaking_outer_fields() {
        let html = build_nitter_html(2);
        let posts = parse_nitter_timeline_html(&html, "https://nitter.example");
        assert_eq!(posts.len(), 2);

        let p0 = &posts[0];
        assert_eq!(p0.author_handle.as_deref(), Some("user_0"));
        assert_eq!(p0.author_name.as_deref(), Some("Rust Developer 0"));
        assert!(p0.text.contains("single-pass DOM extraction"));
        assert!(!p0.text.contains("   "));
        assert_eq!(
            p0.media_urls,
            vec!["https://nitter.example/pic/orig/media%2Fphoto_0.jpg"]
        );
        assert_eq!(p0.media_items.len(), 1);
        assert_eq!(p0.media_items[0].kind.as_deref(), Some("photo"));
        assert_eq!(p0.media_items[0].alt_text.as_deref(), Some("Diagram 0"));

        let card = p0.card.as_ref().expect("card should be extracted");
        assert_eq!(card.title.as_deref(), Some("Article Title 0"));
        assert_eq!(card.description.as_deref(), Some("Summary for article 0"));
        assert_eq!(card.domain.as_deref(), Some("example.com"));
        assert_eq!(card.url.as_deref(), Some("https://example.com/article/0"));

        let quote = p0.quote.as_ref().expect("quote should be extracted");
        assert_eq!(quote.author_handle.as_deref(), Some("quoted_0"));
        assert_eq!(quote.author_name.as_deref(), Some("Quoted Author 0"));
        assert_eq!(quote.text, "Quoted post content #0");

        assert_eq!(p0.replies, Some(1));
        assert_eq!(p0.retweets, Some(1000));
        assert_eq!(p0.likes, Some(1500));
    }

    #[test]
    fn fxembed_extracts_article_note_tweet_video_variants_and_quoted_result() {
        let article_tweet = json!({
            "id": "55501",
            "text": "Short link https://t.co/xyz",
            "author": {"screen_name": "writer_rs", "name": "Writer RS"},
            "article": {
                "title": "Deep Dive into Arena DOM",
                "content": {
                    "blocks": [
                        {"text": "Paragraph one of the X Article."},
                        {"text": "Paragraph two with benchmarks."}
                    ]
                }
            },
            "quoted_status_result": {
                "result": {
                    "id_str": "55500",
                    "text": "Quoted via GraphQL result wrapper",
                    "user": {"screen_name": "orig_op"}
                }
            }
        });
        let p = parse_fx_tweet(&article_tweet, "fxembed_v2").unwrap();
        assert_eq!(
            p.text,
            "Deep Dive into Arena DOM\n\nParagraph one of the X Article.\n\nParagraph two with benchmarks."
        );
        let q = p.quote.as_ref().unwrap();
        assert_eq!(q.id, "55500");
        assert_eq!(q.author_handle.as_deref(), Some("orig_op"));

        let note_and_video = json!({
            "id_str": "55502",
            "text": "Truncated tweet...",
            "note_tweet": {
                "note_tweet_results": {
                    "result": {
                        "text": "Full untruncated note_tweet body that exceeds 280 characters in production."
                    }
                }
            },
            "mediaDetails": [
                {
                    "type": "video",
                    "media_url_https": "https://pbs.twimg.com/poster.jpg",
                    "video_info": {
                        "variants": [
                            {"content_type": "application/x-mpegURL", "url": "https://video.twimg.com/pl.m3u8"},
                            {"content_type": "video/mp4", "bitrate": 832000, "url": "https://video.twimg.com/low.mp4"},
                            {"content_type": "video/mp4", "bitrate": 2176000, "url": "https://video.twimg.com/high.mp4"}
                        ]
                    }
                }
            ]
        });
        let p2 = parse_fx_tweet(&note_and_video, "syndication").unwrap();
        assert!(p2.text.starts_with("Full untruncated note_tweet body"));
        assert_eq!(p2.media_urls, vec!["https://video.twimg.com/high.mp4"]);
        assert_eq!(p2.media_items.len(), 1);
        assert_eq!(p2.media_items[0].kind.as_deref(), Some("video"));
    }

    #[test]
    fn yahoo_realtime_extracts_media_items_quote_card_and_botwall() {
        let entry = json!({
            "id": "77701",
            "screenName": "@jp_dev",
            "name": "JP Dev",
            "displayText": ["速報: ", {"text": "RustScrapling Loop 3"}],
            "createdAt": 1796967000i64,
            "likesCount": 42,
            "media": [
                {"type": "photo", "item": {"mediaUrl": "https://pbs.twimg.com/media/jp1.jpg", "width": 800, "height": 600, "altText": "ベンチマーク"}}
            ],
            "card": {
                "title": "公式ブログ",
                "url": "https://example.jp/blog",
                "domain": "example.jp"
            },
            "quotedTweet": {
                "id": "77700",
                "screenName": "quoted_jp",
                "displayText": "元の投稿"
            }
        });
        let post = crate::sources_x::yahoo_realtime::parse_yahoo_entry(&entry, "yahoo_realtime")
            .expect("should parse yahoo entry");
        assert_eq!(post.text, "速報: RustScrapling Loop 3");
        assert_eq!(post.media_urls, vec!["https://pbs.twimg.com/media/jp1.jpg"]);
        assert_eq!(post.media_items.len(), 1);
        assert_eq!(post.media_items[0].width, Some(800));
        assert_eq!(
            post.media_items[0].alt_text.as_deref(),
            Some("ベンチマーク")
        );
        assert_eq!(
            post.card.as_ref().and_then(|c| c.title.as_deref()),
            Some("公式ブログ")
        );
        assert_eq!(post.quote.as_ref().map(|q| q.id.as_str()), Some("77700"));

        let bot_html = build_yahoo_botwall_html(2);
        let err = extract_next_data_json(&bot_html).unwrap_err();
        assert_eq!(err.kind, ChannelFailureKind::BotWall);
    }

    #[test]
    fn render_markdown_and_text_preserve_format() {
        let payload = build_render_payload(2);
        let md = render_markdown(&payload);
        assert!(md.starts_with("# x search\n- channel: `fxembed_v2` | elapsed_ms: `142` | freshness: `2026-12-11T05:30:00Z`\n"));
        assert!(md.contains("## Rust Language (@rustlang)\n- followers: 350000 | following: 120 | tweets: 4800 | likes: 12000 | joined: 2012-01-01T00:00:00Z\n"));
        assert!(md.contains("### Render User 0 (@render_u_0, 2026-12-11T05:30:00Z)\n"));
        assert!(md.contains("- likes: 500 | retweets: 80 | replies: 15 | views: 25000 | bookmarks: 40 | quotes: 6\n"));
        assert!(md.contains(
            "- [photo] https://pbs.twimg.com/media/r_0.jpg (alt: Diagram description)\n"
        ));
        assert!(md.contains("\n> Card: Card Title 0 https://example.com/c/0\n"));
        assert!(md.contains("\n> Quoted @quoted_user: Quoted text for #0\n"));

        let txt = render_text(&payload);
        assert!(txt.starts_with("channel=fxembed_v2 elapsed_ms=142 freshness=2026-12-11T05:30:00Z\n\nprofile=@rustlang (Rust Language) followers=350000\n"));
        assert!(
            txt.contains("\n\n@render_u_0 https://x.com/render_u_0/status/1940000000000000000\n")
        );
        assert!(txt.ends_with('\n'));
    }
}
