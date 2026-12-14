use rustscrapling_dom::html5_backend::{parse_html as parse_html5, Html5Options};
use rustscrapling_dom::{Dom, NodeId};
use rustscrapling_select::css::css;
use rustscrapling_select::Selection;
use serde_json::Value;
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
// Sanitization & Untrusted Content Wrapping
// ---------------------------------------------------------------------------

pub(super) fn sanitize_post(post: &mut XPost, wrap: bool) -> usize {
    let mut escaped = 0usize;
    let source = if post.url.is_empty() {
        post.source_channel.as_deref().unwrap_or("x")
    } else {
        post.url.as_str()
    };
    let (wrapped_text, n) = sanitize_and_wrap_untrusted(&post.text, source, wrap);
    post.text = wrapped_text;
    escaped += n;
    if let Some(name) = post.author_name.take() {
        let (clean_name, n2) = escape_untrusted_markers(&strip_control_chars(&name));
        post.author_name = Some(clean_name);
        escaped += n2;
    }
    if let Some(handle) = post.author_handle.take() {
        let (clean_handle, n3) = escape_untrusted_markers(&strip_control_chars(&handle));
        post.author_handle = Some(clean_handle);
        escaped += n3;
    }
    for m in &mut post.mentions {
        let (clean, nm) = escape_untrusted_markers(&strip_control_chars(m));
        *m = clean;
        escaped += nm;
    }
    for h in &mut post.hashtags {
        let (clean, nh) = escape_untrusted_markers(&strip_control_chars(h));
        *h = clean;
        escaped += nh;
    }
    if let Some(reply_h) = post.in_reply_to_handle.take() {
        let (clean, nr) = escape_untrusted_markers(&strip_control_chars(&reply_h));
        post.in_reply_to_handle = Some(clean);
        escaped += nr;
    }
    for media in &mut post.media_items {
        if let Some(alt) = media.alt_text.take() {
            let (clean, na) = escape_untrusted_markers(&strip_control_chars(&alt));
            media.alt_text = Some(clean);
            escaped += na;
        }
    }
    if let Some(card) = post.card.as_mut() {
        if let Some(t) = card.title.take() {
            let (clean, nt) = escape_untrusted_markers(&strip_control_chars(&t));
            card.title = Some(clean);
            escaped += nt;
        }
        if let Some(d) = card.description.take() {
            let (clean, nd) = escape_untrusted_markers(&strip_control_chars(&d));
            card.description = Some(clean);
            escaped += nd;
        }
    }
    if let Some(quote) = post.quote.as_deref_mut() {
        escaped += sanitize_post(quote, wrap);
    }
    escaped
}

pub(super) fn sanitize_profile(profile: &mut XUserProfile, wrap: bool) -> usize {
    let mut escaped = 0usize;
    let (clean_handle, n0) = escape_untrusted_markers(&strip_control_chars(&profile.handle));
    profile.handle = clean_handle;
    escaped += n0;
    if let Some(name) = profile.name.take() {
        let (clean_name, n1) = escape_untrusted_markers(&strip_control_chars(&name));
        profile.name = Some(clean_name);
        escaped += n1;
    }
    if let Some(desc) = profile.description.take() {
        let source = format!("https://x.com/{}", profile.handle);
        let (wrapped_desc, n2) = sanitize_and_wrap_untrusted(&desc, &source, wrap);
        profile.description = Some(wrapped_desc);
        escaped += n2;
    }
    escaped
}

// ---------------------------------------------------------------------------
// Timestamp parsing & freshness calculation
// ---------------------------------------------------------------------------

pub(super) fn month_to_num(m: &str) -> Option<u32> {
    match m.to_ascii_lowercase().as_str() {
        "jan" | "january" => Some(1),
        "feb" | "february" => Some(2),
        "mar" | "march" => Some(3),
        "apr" | "april" => Some(4),
        "may" => Some(5),
        "jun" | "june" => Some(6),
        "jul" | "july" => Some(7),
        "aug" | "august" => Some(8),
        "sep" | "sept" | "september" => Some(9),
        "oct" | "october" => Some(10),
        "nov" | "november" => Some(11),
        "dec" | "december" => Some(12),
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

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

/// Parse ISO-8601, Twitter RFC-2822 (`Thu Dec 11 05:30:00 +0000 2026`), or
/// Nitter (`Dec 11, 2026 · 5:30 AM UTC`) timestamps into `(epoch_secs, iso8601)`.
pub fn parse_timestamp(raw: &str) -> Option<(i64, String)> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }

    // 1. ISO-8601: YYYY-MM-DD[T ]HH:MM:SS...
    if s.len() >= 10 && s.as_bytes()[4] == b'-' && s.as_bytes()[7] == b'-' {
        let year: i64 = s[0..4].parse().ok()?;
        let month: u32 = s[5..7].parse().ok()?;
        let day: u32 = s[8..10].parse().ok()?;
        let (hour, min, sec) = if s.len() >= 19
            && (s.as_bytes()[10] == b'T' || s.as_bytes()[10] == b' ')
            && s.as_bytes()[13] == b':'
            && s.as_bytes()[16] == b':'
        {
            (
                s[11..13].parse().ok()?,
                s[14..16].parse().ok()?,
                s[17..19].parse().ok()?,
            )
        } else {
            (0, 0, 0)
        };
        let epoch = ymd_hms_to_epoch(year, month, day, hour, min, sec)?;
        return Some((epoch, epoch_to_iso8601(epoch)));
    }

    // 2. Twitter RFC-2822: "Thu Dec 11 05:30:00 +0000 2026"
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() == 6 {
        if let Some(month) = month_to_num(parts[1]) {
            if let (Ok(day), Ok(year)) = (parts[2].parse::<u32>(), parts[5].parse::<i64>()) {
                let hms: Vec<&str> = parts[3].split(':').collect();
                if hms.len() == 3 {
                    if let (Ok(h), Ok(m), Ok(sec)) = (
                        hms[0].parse::<u32>(),
                        hms[1].parse::<u32>(),
                        hms[2].parse::<u32>(),
                    ) {
                        if let Some(epoch) = ymd_hms_to_epoch(year, month, day, h, m, sec) {
                            return Some((epoch, epoch_to_iso8601(epoch)));
                        }
                    }
                }
            }
        }
    }

    // 3. Nitter format: "Dec 11, 2026 · 5:30 AM UTC" or "Dec 11, 2026 · 17:30 UTC"
    let cleaned = s.replace(['·', ','], " ");
    let nparts: Vec<&str> = cleaned.split_whitespace().collect();
    if nparts.len() >= 4 {
        if let Some(month) = month_to_num(nparts[0]) {
            if let (Ok(day), Ok(year)) = (nparts[1].parse::<u32>(), nparts[2].parse::<i64>()) {
                let hm: Vec<&str> = nparts[3].split(':').collect();
                if hm.len() >= 2 {
                    if let (Ok(mut hour), Ok(min)) = (hm[0].parse::<u32>(), hm[1].parse::<u32>()) {
                        let sec = hm.get(2).and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
                        if let Some(ampm) = nparts.get(4) {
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
        }
    }

    None
}

pub(super) fn compute_freshness(posts: &[XPost]) -> Option<String> {
    posts
        .iter()
        .filter_map(|p| {
            p.created_epoch.map(|ep| {
                (
                    ep,
                    p.created_at.clone().unwrap_or_else(|| epoch_to_iso8601(ep)),
                )
            })
        })
        .max_by_key(|(ep, _)| *ep)
        .map(|(_, iso)| iso)
        .or_else(|| posts.iter().find_map(|p| p.created_at.clone()))
}

// ---------------------------------------------------------------------------
// FxEmbed & Syndication JSON Parsers
// ---------------------------------------------------------------------------

pub(super) fn value_str(val: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(s) = val.get(*key).and_then(Value::as_str) {
            if !s.is_empty() {
                return Some(s.to_owned());
            }
        }
    }
    None
}

pub(super) fn value_u64(val: &Value, keys: &[&str]) -> Option<u64> {
    for key in keys {
        if let Some(v) = val.get(*key) {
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

pub(super) fn extract_fx_media_urls(obj: &Value) -> Vec<String> {
    let mut urls = Vec::new();
    let mut seen = HashSet::new();
    let mut push_url = |u: &str| {
        let trimmed = u.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_owned()) {
            urls.push(trimmed.to_owned());
        }
    };

    if let Some(media) = obj.get("media") {
        if let Some(arr) = media.as_array() {
            for item in arr {
                if let Some(u) = item.get("url").and_then(Value::as_str) {
                    push_url(u);
                }
            }
        } else if let Some(map) = media.as_object() {
            for key in ["all", "photos", "videos"] {
                if let Some(arr) = map.get(key).and_then(Value::as_array) {
                    for item in arr {
                        if let Some(u) = item.get("url").and_then(Value::as_str) {
                            push_url(u);
                        }
                    }
                }
            }
            if let Some(ext) = map
                .get("external")
                .and_then(|e| e.get("url"))
                .and_then(Value::as_str)
            {
                push_url(ext);
            }
        }
    }
    // Syndication `mediaDetails`
    if let Some(arr) = obj.get("mediaDetails").and_then(Value::as_array) {
        for item in arr {
            if let Some(u) = value_str(item, &["media_url_https", "url"]) {
                push_url(&u);
            }
        }
    }
    urls
}

pub(super) fn extract_fx_media_items(obj: &Value) -> Vec<XMediaItem> {
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    let mut push_item = |item: XMediaItem| {
        if !item.url.is_empty() && seen.insert(item.url.clone()) {
            items.push(item);
        }
    };

    let parse_entry = |entry: &Value, default_kind: Option<&str>| -> Option<XMediaItem> {
        let url = value_str(entry, &["url", "media_url_https"])?;
        let kind = value_str(entry, &["type", "kind"]).or_else(|| default_kind.map(str::to_owned));
        let alt_text = value_str(entry, &["altText", "alt_text", "ext_alt_text", "alt"]);
        let width = value_u64(entry, &["width"]).or_else(|| {
            entry
                .get("original_info")
                .and_then(|o| value_u64(o, &["width"]))
        });
        let height = value_u64(entry, &["height"]).or_else(|| {
            entry
                .get("original_info")
                .and_then(|o| value_u64(o, &["height"]))
        });
        Some(XMediaItem {
            url,
            kind,
            alt_text,
            width,
            height,
        })
    };

    if let Some(media) = obj.get("media") {
        if let Some(arr) = media.as_array() {
            for entry in arr {
                if let Some(m) = parse_entry(entry, None) {
                    push_item(m);
                }
            }
        } else if let Some(map) = media.as_object() {
            for (key, default_kind) in [
                ("all", None),
                ("photos", Some("photo")),
                ("videos", Some("video")),
            ] {
                if let Some(arr) = map.get(key).and_then(Value::as_array) {
                    for entry in arr {
                        if let Some(m) = parse_entry(entry, default_kind) {
                            push_item(m);
                        }
                    }
                }
            }
        }
    }

    if let Some(arr) = obj.get("mediaDetails").and_then(Value::as_array) {
        for entry in arr {
            if let Some(m) = parse_entry(entry, None) {
                push_item(m);
            }
        }
    }

    items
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
        let card_val = Value::Object(card.clone());
        let title = value_str(&card_val, &["title", "headline"]);
        let description = value_str(&card_val, &["description", "summary"]);
        let url = value_str(&card_val, &["url", "card_url"]);
        let domain = value_str(&card_val, &["domain", "site_name"]);
        let image_url = value_str(&card_val, &["image", "image_url", "thumbnail_url"]);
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

    let text = value_str(obj, &["text", "raw_text", "full_text"])
        .or_else(|| obj.get("raw_text").and_then(|rt| value_str(rt, &["text"])))
        .unwrap_or_default();

    let url = value_str(obj, &["url"]).unwrap_or_else(|| match &author_handle {
        Some(h) => format!("https://x.com/{h}/status/{id}"),
        None => format!("https://x.com/i/status/{id}"),
    });

    let (created_epoch, created_at) =
        if let Some(ts) = obj.get("created_timestamp").and_then(Value::as_i64) {
            (Some(ts), Some(epoch_to_iso8601(ts)))
        } else if let Some(raw_ts) = value_str(obj, &["created_at", "date"]) {
            if let Some((ep, iso)) = parse_timestamp(&raw_ts) {
                (Some(ep), Some(iso))
            } else {
                (None, Some(raw_ts))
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

    let media_urls = extract_fx_media_urls(obj);
    let media_items = extract_fx_media_items(obj);
    let card = extract_fx_card(obj);
    let quote = if depth == 0 {
        obj.get("quote")
            .or_else(|| obj.get("quoted_status"))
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
    let joined = value_str(u, &["joined", "created_at"])
        .map(|raw| parse_timestamp(&raw).map(|(_, iso)| iso).unwrap_or(raw));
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

pub(super) fn first_element_id(dom: &Dom, scope: NodeId, selector: &str) -> Option<NodeId> {
    css(dom, scope, selector)
        .ok()?
        .into_iter()
        .find_map(|s| match s {
            Selection::Element(id) => Some(id),
            Selection::Text(_) => None,
        })
}

pub(super) fn node_text_trimmed(dom: &Dom, id: NodeId) -> String {
    dom.text_content(id)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn parse_stat_number(raw: &str) -> Option<u64> {
    let cleaned: String = raw
        .chars()
        .filter(|c| {
            c.is_ascii_digit() || *c == '.' || *c == 'K' || *c == 'M' || *c == 'k' || *c == 'm'
        })
        .collect();
    if cleaned.is_empty() {
        return None;
    }
    if let Some(num) = cleaned.strip_suffix(['K', 'k']) {
        return num.parse::<f64>().ok().map(|f| (f * 1_000.0) as u64);
    }
    if let Some(num) = cleaned.strip_suffix(['M', 'm']) {
        return num.parse::<f64>().ok().map(|f| (f * 1_000_000.0) as u64);
    }
    cleaned.parse::<u64>().ok()
}

/// Parse tweets from a Nitter HTML page (search or profile timeline).
pub fn parse_nitter_timeline_html(html: &str, instance_base: &str) -> Vec<XPost> {
    let Ok(dom) = parse_html5(html, &Html5Options::default()) else {
        return Vec::new();
    };
    let Some(root) = dom.document_element() else {
        return Vec::new();
    };
    let Ok(items) = css(&dom, root, ".timeline-item") else {
        return Vec::new();
    };

    let mut posts = Vec::new();
    let mut seen = HashSet::new();

    for sel in items {
        let Selection::Element(item_id) = sel else {
            continue;
        };
        let classes = dom.attr(item_id, "class").unwrap_or("");
        if classes.contains("show-more") || classes.contains("unavailable") {
            continue;
        }

        let content = first_element_id(&dom, item_id, ".tweet-content")
            .map(|id| node_text_trimmed(&dom, id))
            .unwrap_or_default();

        let date_link = first_element_id(&dom, item_id, ".tweet-date a")
            .or_else(|| first_element_id(&dom, item_id, "a.tweet-link"));

        let href = date_link.and_then(|id| dom.attr(id, "href")).unwrap_or("");
        let title_ts = date_link
            .and_then(|id| dom.attr(id, "title"))
            .map(str::to_owned);

        let full_link = if href.starts_with("http://") || href.starts_with("https://") {
            href.to_owned()
        } else if !href.is_empty() {
            format!("{}{}", instance_base.trim_end_matches('/'), href)
        } else {
            String::new()
        };

        let parsed_target = parse_status_target(&full_link).ok();
        let Some(target) = parsed_target else {
            continue;
        };
        if !seen.insert(target.id.clone()) {
            continue;
        }

        let author_handle = first_element_id(&dom, item_id, ".username")
            .map(|id| {
                node_text_trimmed(&dom, id)
                    .trim_start_matches('@')
                    .to_owned()
            })
            .filter(|s| !s.is_empty())
            .or(target.handle);
        let author_name = first_element_id(&dom, item_id, ".fullname")
            .map(|id| node_text_trimmed(&dom, id))
            .filter(|s| !s.is_empty());

        let canonical_url = match &author_handle {
            Some(h) => format!("https://x.com/{h}/status/{}", target.id),
            None => format!("https://x.com/i/status/{}", target.id),
        };

        let (created_epoch, created_at) = match title_ts {
            Some(raw) => match parse_timestamp(&raw) {
                Some((ep, iso)) => (Some(ep), Some(iso)),
                None => (None, Some(raw)),
            },
            None => (None, None),
        };

        let mut replies = None;
        let mut retweets = None;
        let mut likes = None;
        if let Ok(stats) = css(&dom, item_id, ".tweet-stat") {
            for (idx, stat_sel) in stats.into_iter().enumerate() {
                if let Selection::Element(sid) = stat_sel {
                    let stat_txt = node_text_trimmed(&dom, sid);
                    let num = parse_stat_number(&stat_txt);
                    let has_comment = first_element_id(&dom, sid, ".icon-comment").is_some();
                    let has_rt = first_element_id(&dom, sid, ".icon-retweet").is_some();
                    let has_heart = first_element_id(&dom, sid, ".icon-heart").is_some();
                    if has_comment || (!has_rt && !has_heart && idx == 0) {
                        replies = num;
                    } else if has_rt || (!has_comment && !has_heart && idx == 1) {
                        retweets = num;
                    } else if has_heart || idx == 3 {
                        likes = num;
                    }
                }
            }
        }

        posts.push(XPost {
            id: target.id,
            url: canonical_url,
            author_handle,
            author_name,
            text: content,
            created_at,
            created_epoch,
            likes,
            retweets,
            replies,
            source_channel: Some(format!("nitter:{instance_base}")),
            kind: Some("post".to_owned()),
            ..Default::default()
        });
    }

    posts
}
