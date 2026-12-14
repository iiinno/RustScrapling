//! Yahoo! Realtime Search (`search.yahoo.co.jp/realtime/search`) leg for X
//! Japanese search, profile timeline (`ID:<handle>`), and Japanese trends
//! (`buzzTrend`) — Issue #378.
//!
//! Extracts `<script id="__NEXT_DATA__" type="application/json">...</script>`
//! directly via lightweight byte/string scanning (no full HTML DOM parse),
//! supports `oldestTweetId` pagination with ID deduplication, and classifies
//! bot-walls, rate limits, schema drift, and empty responses honestly.

use std::collections::HashSet;
use std::time::Instant;

use rustscrapling_http::HttpClient;
use serde_json::{json, Map, Value};
use url::Url;

use super::commands::SearchLegOutcome;
use super::http_and_nitter::{build_http_client, fetch_checked};
use super::parsers::{epoch_to_iso8601, parse_timestamp, value_str, value_str_ref, value_u64};
use super::*;

pub(super) const DEFAULT_YAHOO_REALTIME_BASE: &str = "https://search.yahoo.co.jp/realtime/search";

const YAHOO_BOT_WALL_MARKERS_EXACT: &[&str] = &[
    "ロボットによるアクセス",
    "画像認証",
    "アクセスを制限しています",
];

const YAHOO_BOT_WALL_MARKERS_ASCII_CI: &[&str] = &["unusual traffic", "access denied"];

/// Returns `true` if `s` contains any Japanese script character (Hiragana,
/// Katakana, halfwidth Katakana, or CJK Unified/Compatibility Ideographs).
pub fn contains_japanese(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(
            c as u32,
            0x3040..=0x309F // Hiragana
                | 0x30A0..=0x30FF // Katakana
                | 0x31F0..=0x31FF // Katakana Phonetic Extensions
                | 0xFF66..=0xFF9F // Halfwidth Katakana
                | 0x4E00..=0x9FFF // CJK Unified Ideographs
                | 0x3400..=0x4DBF // CJK Unified Ideographs Extension A
                | 0xF900..=0xFAFF // CJK Compatibility Ideographs
        )
    })
}

/// Returns `true` when `x search` should route to Yahoo! Realtime Search as
/// its primary discovery leg (`--lang ja` or Japanese characters in query).
pub fn is_japanese_search(query: &str, lang: Option<&str>) -> bool {
    if let Some(l) = lang {
        let t = l.trim();
        let b = t.as_bytes();
        if t.eq_ignore_ascii_case("ja")
            || t.eq_ignore_ascii_case("jp")
            || (b.len() >= 3 && b[..2].eq_ignore_ascii_case(b"ja") && b[2] == b'-')
        {
            return true;
        }
    }
    contains_japanese(query)
}

/// Returns `true` when `x trends` should route to Yahoo! Realtime Search
/// `buzzTrend` (`--lang ja` or Japanese `--region`).
pub fn is_japanese_trends(lang: Option<&str>, region: Option<&str>) -> bool {
    if let Some(l) = lang {
        let t = l.trim();
        let b = t.as_bytes();
        if t.eq_ignore_ascii_case("ja")
            || (b.len() >= 3 && b[..2].eq_ignore_ascii_case(b"ja") && b[2] == b'-')
        {
            return true;
        }
    }
    if let Some(r) = region {
        let t = r.trim();
        if t.eq_ignore_ascii_case("jp")
            || t.eq_ignore_ascii_case("jpn")
            || t.eq_ignore_ascii_case("japan")
            || t.eq_ignore_ascii_case("ja")
            || t == "日本"
        {
            return true;
        }
    }
    false
}

/// Lightweight byte/string scan to extract the JSON body inside
/// `<script id="__NEXT_DATA__" ...>...</script>` without building a full DOM.
pub fn extract_next_data_json(html: &str) -> Result<&str, ChannelFailure> {
    const MARKER: &str = "__NEXT_DATA__";
    let bytes = html.as_bytes();
    let mut search_pos = 0usize;

    // Fast path: jump directly to `__NEXT_DATA__` using std's optimized Two-Way search
    // instead of scanning every `<script` tag in large HTML documents.
    while let Some(rel) = html[search_pos..].find(MARKER) {
        let marker_pos = search_pos + rel;
        let after_marker = marker_pos + MARKER.len();
        search_pos = after_marker;

        // Verify `id="__NEXT_DATA__"`, `id='__NEXT_DATA__'`, or `id=__NEXT_DATA__`.
        let before = &bytes[..marker_pos];
        let is_id_attr = if before.ends_with(b"id=\"") {
            after_marker < bytes.len() && bytes[after_marker] == b'"'
        } else if before.ends_with(b"id='") {
            after_marker < bytes.len() && bytes[after_marker] == b'\''
        } else if before.ends_with(b"id=") {
            after_marker < bytes.len()
                && (bytes[after_marker].is_ascii_whitespace() || bytes[after_marker] == b'>')
        } else {
            false
        };
        if !is_id_attr {
            continue;
        }

        // Scan backward to the opening `<` of this tag (abort if we hit `>` first).
        let mut lt_pos = None;
        let mut i = marker_pos;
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
        let Some(tag_start) = lt_pos else {
            continue;
        };
        let after_name = tag_start + b"<script".len();
        if after_name >= marker_pos
            || !bytes[tag_start..after_name].eq_ignore_ascii_case(b"<script")
            || !bytes[after_name].is_ascii_whitespace()
        {
            continue;
        }

        let Some(gt_rel) = bytes[after_marker..].iter().position(|&b| b == b'>') else {
            break;
        };
        let content_start = after_marker + gt_rel + 1;

        // Fast path: lowercase `</script` via std Two-Way search, fallback to ASCII CI.
        let close_rel = html[content_start..]
            .find("</script")
            .or_else(|| find_ascii_case_insensitive_str(&html[content_start..], "</script"));
        let Some(close_rel) = close_rel else {
            return Err(ChannelFailure::new(
                ChannelFailureKind::SchemaDrift,
                Some(200),
                "unterminated <script id=\"__NEXT_DATA__\"> tag in Yahoo! Realtime HTML",
            ));
        };
        let json_slice = html[content_start..content_start + close_rel].trim();
        if json_slice.is_empty() {
            return Err(ChannelFailure::new(
                ChannelFailureKind::SchemaDrift,
                Some(200),
                "empty <script id=\"__NEXT_DATA__\"> payload in Yahoo! Realtime HTML",
            ));
        }
        return Ok(json_slice);
    }

    // Zero-allocation bot-wall detection (no full-document `to_ascii_lowercase()`).
    // Skip multi-byte Japanese UTF-8 markers when the document is pure ASCII.
    if !html.is_ascii() {
        for marker in YAHOO_BOT_WALL_MARKERS_EXACT {
            if html.contains(marker) {
                return Err(ChannelFailure::new(
                    ChannelFailureKind::BotWall,
                    Some(200),
                    format!("Yahoo! Realtime bot-wall detected (marker: {marker})"),
                ));
            }
        }
    }
    for marker in YAHOO_BOT_WALL_MARKERS_ASCII_CI {
        if find_ascii_case_insensitive_str(html, marker).is_some() {
            return Err(ChannelFailure::new(
                ChannelFailureKind::BotWall,
                Some(200),
                format!("Yahoo! Realtime bot-wall detected (marker: {marker})"),
            ));
        }
    }

    Err(ChannelFailure::new(
        ChannelFailureKind::SchemaDrift,
        Some(200),
        "missing <script id=\"__NEXT_DATA__\"> in Yahoo! Realtime Search HTML",
    ))
}

fn find_ascii_case_insensitive_str(haystack: &str, needle: &str) -> Option<usize> {
    let h_bytes = haystack.as_bytes();
    let n_bytes = needle.as_bytes();
    if n_bytes.is_empty() || h_bytes.len() < n_bytes.len() {
        return None;
    }
    let last_start = h_bytes.len() - n_bytes.len();
    // Anchor on a non-alphabetic ASCII byte (e.g. `<` or ` `) and delegate to
    // `str::find(char)` which uses std's SWAR/SIMD `memchr`.
    if let Some(anchor_off) = n_bytes.iter().position(|b| !b.is_ascii_alphabetic()) {
        let anchor_char = n_bytes[anchor_off] as char;
        let mut pos = 0usize;
        while pos <= last_start {
            let search_slice = &haystack[pos + anchor_off..=last_start + anchor_off];
            let rel = search_slice.find(anchor_char)?;
            let start = pos + rel;
            if h_bytes[start..start + n_bytes.len()].eq_ignore_ascii_case(n_bytes) {
                return Some(start);
            }
            pos = start + 1;
        }
        return None;
    }

    let first_low = n_bytes[0].to_ascii_lowercase();
    let mut i = 0usize;
    while i <= last_start {
        if (h_bytes[i] | 0x20) == first_low
            && h_bytes[i..i + n_bytes.len()].eq_ignore_ascii_case(n_bytes)
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[derive(Clone, Debug, Default)]
pub struct YahooTimelinePage {
    pub posts: Vec<XPost>,
    pub pagination_params: Vec<(String, String)>,
    pub oldest_tweet_id: Option<String>,
    pub has_next: bool,
}

#[derive(Clone, Debug)]
pub struct YahooTrendItem {
    pub rank: u64,
    pub query: String,
    pub tweet_count: Option<u64>,
    pub genre: Option<String>,
    pub rank_diff: Option<i64>,
    pub rank_up: Option<bool>,
    pub child_buzz: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct YahooTrendsPage {
    pub buzz_timestamp: Option<i64>,
    pub buzz_timestamp_iso: Option<String>,
    pub items: Vec<YahooTrendItem>,
}

fn value_i64(val: &Value, keys: &[&str]) -> Option<i64> {
    for key in keys {
        if let Some(v) = val.get(*key) {
            if let Some(n) = v.as_i64() {
                return Some(n);
            }
            if let Some(s) = v.as_str() {
                if let Ok(n) = s.trim().parse::<i64>() {
                    return Some(n);
                }
            }
        }
    }
    None
}

fn extract_yahoo_media(entry: &Value) -> (Vec<String>, Vec<XMediaItem>) {
    let mut urls: Vec<String> = Vec::new();
    let mut items: Vec<XMediaItem> = Vec::new();

    let push_media = |urls: &mut Vec<String>,
                      items: &mut Vec<XMediaItem>,
                      u: &str,
                      kind: Option<&str>,
                      alt_text: Option<&str>,
                      width: Option<u64>,
                      height: Option<u64>| {
        let trimmed = u.trim();
        if !trimmed.is_empty() && !urls.iter().any(|existing| existing == trimmed) {
            let owned = trimmed.to_owned();
            urls.push(owned.clone());
            items.push(XMediaItem {
                url: owned,
                kind: kind.map(str::to_owned),
                alt_text: alt_text
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
                width,
                height,
            });
        }
    };

    if let Some(arr) = entry.get("media").and_then(Value::as_array) {
        urls.reserve(arr.len());
        items.reserve(arr.len());
        for item in arr {
            if let Some(s) = item.as_str() {
                push_media(&mut urls, &mut items, s, None, None, None, None);
                continue;
            }
            let outer_kind = value_str_ref(item, &["type", "kind", "mediaType"]);
            let outer_alt = value_str_ref(item, &["altText", "alt_text", "alt"]);
            let outer_w = value_u64(item, &["width"]);
            let outer_h = value_u64(item, &["height"]);
            if let Some(u) = value_str_ref(
                item,
                &["url", "mediaUrl", "imageUrl", "thumbnailUrl", "src"],
            ) {
                push_media(
                    &mut urls, &mut items, u, outer_kind, outer_alt, outer_w, outer_h,
                );
            }
            if let Some(inner) = item.get("item") {
                if let Some(u) = value_str_ref(
                    inner,
                    &[
                        "mediaUrl",
                        "url",
                        "imageUrl",
                        "thumbnailUrl",
                        "mediaUrlHttps",
                    ],
                ) {
                    let kind = value_str_ref(inner, &["type", "kind"]).or(outer_kind);
                    let alt = value_str_ref(inner, &["altText", "alt_text", "alt"]).or(outer_alt);
                    let w = value_u64(inner, &["width"]).or(outer_w);
                    let h = value_u64(inner, &["height"]).or(outer_h);
                    push_media(&mut urls, &mut items, u, kind, alt, w, h);
                }
            }
        }
    }
    (urls, items)
}

fn extract_yahoo_card(entry: &Value) -> Option<XCardPreview> {
    let card = entry
        .get("card")
        .or_else(|| entry.get("linkCard"))
        .or_else(|| entry.get("urlCard"))?;
    let title = value_str(card, &["title", "headline"]);
    let description = value_str(card, &["description", "summary"]);
    let url = value_str(card, &["url", "expandedUrl", "linkUrl"]);
    let domain = value_str(card, &["domain", "siteName"]);
    let image_url = value_str(card, &["imageUrl", "thumbnailUrl", "image"]);
    if title.is_some() || description.is_some() || url.is_some() {
        Some(XCardPreview {
            title,
            description,
            url,
            domain,
            image_url,
        })
    } else {
        None
    }
}

fn extract_string_list(entry: &Value, key: &str, obj_keys: &[&str]) -> Vec<String> {
    let Some(arr) = entry.get(key).and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::with_capacity(arr.len());
    for item in arr {
        let candidate = item.as_str().or_else(|| value_str_ref(item, obj_keys));
        if let Some(s) = candidate {
            let trimmed = s.trim();
            if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
                out.push(trimmed.to_owned());
            }
        }
    }
    out
}

fn extract_display_text(entry: &Value) -> String {
    if let Some(s) = value_str_ref(entry, &["displayText", "display_text", "text"]) {
        return s.to_owned();
    }
    if let Some(arr) = entry.get("displayText").and_then(Value::as_array) {
        let mut total_len = 0usize;
        for v in arr {
            if let Some(s) = v.as_str().or_else(|| value_str_ref(v, &["text", "body"])) {
                total_len += s.len();
            }
        }
        let mut out = String::with_capacity(total_len);
        for v in arr {
            if let Some(s) = v.as_str().or_else(|| value_str_ref(v, &["text", "body"])) {
                out.push_str(s);
            }
        }
        return out;
    }
    String::new()
}

/// Parse a single entry from `props.pageProps.pageData.timeline.entry[]`.
pub fn parse_yahoo_entry(entry: &Value, channel: &str) -> Option<XPost> {
    parse_yahoo_entry_inner(entry, channel, 0)
}

fn parse_yahoo_entry_inner(entry: &Value, channel: &str, depth: u8) -> Option<XPost> {
    let id = value_str(entry, &["id", "tweetId", "id_str"]).or_else(|| {
        entry
            .get("id")
            .and_then(Value::as_u64)
            .map(|n| n.to_string())
    })?;

    let author_handle = value_str_ref(entry, &["screenName", "screen_name"])
        .map(|h| h.trim_start_matches('@'))
        .filter(|h| !h.is_empty())
        .map(str::to_owned);
    let author_name = value_str(entry, &["name", "userName"]);
    let text = extract_display_text(entry);

    let url = value_str(entry, &["url"]).unwrap_or_else(|| match &author_handle {
        Some(h) => format!("https://x.com/{h}/status/{id}"),
        None => format!("https://x.com/i/status/{id}"),
    });

    let (created_epoch, created_at) =
        if let Some(ep) = value_i64(entry, &["createdAt", "created_at"]) {
            (Some(ep), Some(epoch_to_iso8601(ep)))
        } else if let Some(raw_ts) = value_str_ref(entry, &["createdAt", "created_at"]) {
            if let Some((ep, iso)) = parse_timestamp(raw_ts) {
                (Some(ep), Some(iso))
            } else {
                (None, Some(raw_ts.to_owned()))
            }
        } else {
            (None, None)
        };

    let likes = value_u64(entry, &["likesCount", "likes_count", "likes"]);
    let retweets = value_u64(entry, &["rtCount", "rt_count", "retweets"]);
    let replies = value_u64(entry, &["replyCount", "reply_count", "replies"]);
    let (media_urls, media_items) = extract_yahoo_media(entry);
    let card = extract_yahoo_card(entry);
    let mentions = extract_string_list(entry, "mentions", &["screenName", "name", "text"]);
    let hashtags = extract_string_list(entry, "hashtags", &["text", "tag", "name"]);

    let quote = if depth == 0 {
        entry
            .get("quote")
            .or_else(|| entry.get("quotedTweet"))
            .or_else(|| entry.get("quoted_tweet"))
            .and_then(|q| parse_yahoo_entry_inner(q, channel, 1))
            .map(Box::new)
    } else {
        None
    };

    let in_reply_to_id = value_str(entry, &["inReplyTo", "in_reply_to", "inReplyToStatusId"])
        .or_else(|| {
            entry
                .get("inReplyTo")
                .and_then(Value::as_u64)
                .map(|n| n.to_string())
        })
        .or_else(|| {
            entry
                .get("inReplyTo")
                .and_then(|v| value_str(v, &["id", "tweetId", "statusId"]))
        });

    let has_full_payload = !text.is_empty()
        && (likes.is_some() || retweets.is_some() || replies.is_some() || author_handle.is_some());

    Some(XPost {
        id,
        url,
        author_handle,
        author_name,
        text,
        created_at,
        created_epoch,
        likes,
        retweets,
        replies,
        lang: value_str(entry, &["lang"]).or_else(|| Some("ja".to_owned())),
        in_reply_to_id,
        media_urls,
        media_items,
        card,
        mentions,
        hashtags,
        quote,
        hydrated: if has_full_payload { Some(true) } else { None },
        source_channel: Some(channel.to_owned()),
        kind: Some("post".to_owned()),
        ..Default::default()
    })
}

/// Parse timeline entries and pagination metadata from Yahoo! Realtime Search HTML.
pub fn parse_yahoo_timeline_html(
    html: &str,
    channel: &str,
) -> Result<YahooTimelinePage, ChannelFailure> {
    let json_str = extract_next_data_json(html)?;
    let root: Value = serde_json::from_str(json_str).map_err(|e| {
        ChannelFailure::new(
            ChannelFailureKind::SchemaDrift,
            Some(200),
            format!("invalid __NEXT_DATA__ JSON: {e}"),
        )
    })?;

    let page_data = root
        .get("props")
        .and_then(|p| p.get("pageProps"))
        .and_then(|p| p.get("pageData"))
        .ok_or_else(|| {
            ChannelFailure::new(
                ChannelFailureKind::SchemaDrift,
                Some(200),
                "missing props.pageProps.pageData in Yahoo! Realtime __NEXT_DATA__",
            )
        })?;

    let timeline = page_data.get("timeline").ok_or_else(|| {
        ChannelFailure::new(
            ChannelFailureKind::SchemaDrift,
            Some(200),
            "missing pageData.timeline in Yahoo! Realtime __NEXT_DATA__",
        )
    })?;

    let entries = timeline
        .get("entry")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ChannelFailure::new(
                ChannelFailureKind::SchemaDrift,
                Some(200),
                "missing pageData.timeline.entry array in Yahoo! Realtime __NEXT_DATA__",
            )
        })?;

    let mut posts = Vec::with_capacity(entries.len());
    let mut seen = HashSet::with_capacity(entries.len());
    for item in entries {
        if let Some(post) = parse_yahoo_entry(item, channel) {
            if seen.insert(post.id.clone()) {
                posts.push(post);
            }
        }
    }

    let mut pagination_params = Vec::new();
    let mut has_next = !posts.is_empty();
    let mut explicit_oldest: Option<String> = None;

    if let Some(pag) = page_data.get("pagination") {
        if let Some(flag) = pag
            .get("hasNext")
            .or_else(|| pag.get("has_next"))
            .and_then(Value::as_bool)
        {
            has_next = flag;
        }
        if let Some(params_obj) = pag.get("params").and_then(Value::as_object) {
            for (k, v) in params_obj {
                let val_str = match v {
                    Value::String(s) => s.clone(),
                    Value::Number(n) => n.to_string(),
                    Value::Bool(b) => b.to_string(),
                    _ => continue,
                };
                if k == "oldestTweetId" && !val_str.is_empty() {
                    explicit_oldest = Some(val_str);
                    continue;
                }
                pagination_params.push((k.clone(), val_str));
            }
        }
    }

    // Oldest tweet ID: prefer explicit pagination oldestTweetId if non-empty,
    // otherwise pick the numerically smallest snowflake ID (or last entry's ID).
    let oldest_tweet_id = explicit_oldest.or_else(|| {
        let min_numeric = posts
            .iter()
            .filter_map(|p| p.id.parse::<u64>().ok().map(|n| (n, p.id.as_str())))
            .min_by_key(|(n, _)| *n)
            .map(|(_, s)| s.to_owned());
        min_numeric.or_else(|| posts.last().map(|p| p.id.clone()))
    });

    Ok(YahooTimelinePage {
        posts,
        pagination_params,
        oldest_tweet_id,
        has_next,
    })
}

/// Parse `props.pageProps.pageData.buzzTrend` from Yahoo! Realtime Search HTML.
pub fn parse_yahoo_trends_html(html: &str) -> Result<YahooTrendsPage, ChannelFailure> {
    let json_str = extract_next_data_json(html)?;
    let root: Value = serde_json::from_str(json_str).map_err(|e| {
        ChannelFailure::new(
            ChannelFailureKind::SchemaDrift,
            Some(200),
            format!("invalid __NEXT_DATA__ JSON: {e}"),
        )
    })?;

    let page_data = root
        .get("props")
        .and_then(|p| p.get("pageProps"))
        .and_then(|p| p.get("pageData"))
        .ok_or_else(|| {
            ChannelFailure::new(
                ChannelFailureKind::SchemaDrift,
                Some(200),
                "missing props.pageProps.pageData in Yahoo! Realtime __NEXT_DATA__",
            )
        })?;

    let buzz = page_data.get("buzzTrend").ok_or_else(|| {
        ChannelFailure::new(
            ChannelFailureKind::SchemaDrift,
            Some(200),
            "missing pageData.buzzTrend in Yahoo! Realtime __NEXT_DATA__",
        )
    })?;

    let raw_items = buzz.get("items").and_then(Value::as_array).ok_or_else(|| {
        ChannelFailure::new(
            ChannelFailureKind::SchemaDrift,
            Some(200),
            "missing pageData.buzzTrend.items array in Yahoo! Realtime __NEXT_DATA__",
        )
    })?;

    let buzz_timestamp = value_i64(buzz, &["buzzTimestamp", "buzz_timestamp"]);
    let buzz_timestamp_iso = buzz_timestamp.map(epoch_to_iso8601).or_else(|| {
        value_str(buzz, &["buzzTimestamp", "buzz_timestamp"])
            .and_then(|s| parse_timestamp(&s).map(|(_, iso)| iso))
    });

    let mut items = Vec::with_capacity(raw_items.len());
    for (idx, item) in raw_items.iter().enumerate() {
        let Some(query) = value_str(item, &["query", "name", "title"]) else {
            continue;
        };
        let trimmed_q = query.trim();
        if trimmed_q.is_empty() {
            continue;
        }
        let rank = value_u64(item, &["rank"]).unwrap_or((idx + 1) as u64);
        let tweet_count = value_u64(item, &["tweetCount", "tweet_count", "volume"]);
        let genre = value_str(item, &["genre", "category"]);
        let rank_diff = value_i64(item, &["rankDiff", "rank_diff"]);
        let rank_up = item
            .get("rankUp")
            .or_else(|| item.get("rank_up"))
            .and_then(|v| {
                v.as_bool()
                    .or_else(|| v.as_u64().map(|n| n > 0))
                    .or_else(|| v.as_i64().map(|n| n > 0))
            });
        let child_buzz = extract_string_list(item, "childBuzz", &["query", "text", "name"]);

        items.push(YahooTrendItem {
            rank,
            query: trimmed_q.to_owned(),
            tweet_count,
            genre,
            rank_diff,
            rank_up,
            child_buzz,
        });
    }

    Ok(YahooTrendsPage {
        buzz_timestamp,
        buzz_timestamp_iso,
        items,
    })
}

fn build_yahoo_search_url(
    base_url: &str,
    query: &str,
    media_image: bool,
    pagination_params: &[(String, String)],
    oldest_tweet_id: Option<&str>,
) -> Result<String, ChannelFailure> {
    let mut url = Url::parse(base_url).map_err(|e| {
        ChannelFailure::new(
            ChannelFailureKind::Transport,
            None,
            format!("invalid Yahoo! Realtime base URL '{base_url}': {e}"),
        )
    })?;
    {
        let mut pairs = url.query_pairs_mut();
        let mut has_p = false;
        let mut has_mtype = false;
        for (k, v) in pagination_params {
            if k == "oldestTweetId" {
                continue;
            }
            if k == "p" {
                has_p = true;
            }
            if k == "mtype" {
                has_mtype = true;
            }
            pairs.append_pair(k, v);
        }
        if !has_p {
            pairs.append_pair("p", query);
        }
        if media_image && !has_mtype {
            pairs.append_pair("mtype", "image");
        }
        if let Some(oldest) = oldest_tweet_id {
            pairs.append_pair("oldestTweetId", oldest);
        }
    }
    Ok(url.to_string())
}

/// Fetch timeline posts from Yahoo! Realtime Search with `oldestTweetId`
/// pagination and tweet-ID deduplication until `limit` posts are gathered or
/// no more pages exist.
pub(super) async fn run_yahoo_realtime_timeline_leg(
    cfg: &XConfig,
    query: &str,
    limit: usize,
    media_image: bool,
    channel: &str,
) -> SearchLegOutcome {
    let mut attempts = Vec::new();
    let client = match build_http_client(cfg.timeout, cfg.direct, cfg.max_body_bytes) {
        Ok(c) => c,
        Err(e) => {
            attempts.push(ChannelAttempt {
                channel: channel.to_owned(),
                target: cfg.yahoo_realtime_base_url.clone(),
                status: None,
                outcome: "failed".to_owned(),
                error_kind: Some(ChannelFailureKind::Transport.as_str().to_owned()),
                elapsed_ms: 0,
                detail: Some(e),
            });
            return SearchLegOutcome {
                posts: Vec::new(),
                succeeded: false,
                instance: Some(cfg.yahoo_realtime_base_url.clone()),
                query_decomposed: false,
                sub_queries_used: Vec::new(),
                attempts,
            };
        }
    };

    // Each Yahoo! Realtime page typically returns ~20-40 entries.
    // Cap pages generously enough to cover `--limit 50`..`200` without runaway loops.
    let max_pages = (limit.div_ceil(20) + 1).clamp(1, 10);
    let mut collected: Vec<XPost> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut seen_oldest_ids: HashSet<String> = HashSet::new();
    let mut next_params: Vec<(String, String)> = Vec::new();
    let mut next_oldest: Option<String> = None;
    let mut any_valid_page = false;

    for _page_idx in 0..max_pages {
        let page_url = match build_yahoo_search_url(
            &cfg.yahoo_realtime_base_url,
            query,
            media_image,
            &next_params,
            next_oldest.as_deref(),
        ) {
            Ok(u) => u,
            Err(fail) => {
                attempts.push(ChannelAttempt {
                    channel: channel.to_owned(),
                    target: cfg.yahoo_realtime_base_url.clone(),
                    status: fail.status,
                    outcome: "failed".to_owned(),
                    error_kind: Some(fail.kind.as_str().to_owned()),
                    elapsed_ms: 0,
                    detail: Some(fail.detail),
                });
                break;
            }
        };

        let step = Instant::now();
        match fetch_checked(
            &client,
            &page_url,
            "text/html,application/xhtml+xml,*/*;q=0.8",
            cfg.max_body_bytes,
        )
        .await
        {
            Ok((resp, body)) => match parse_yahoo_timeline_html(&body, channel) {
                Ok(page) => {
                    any_valid_page = true;
                    let page_count = page.posts.len();
                    let mut newly_added = 0usize;
                    for post in page.posts {
                        if seen_ids.insert(post.id.clone()) {
                            collected.push(post);
                            newly_added += 1;
                        }
                    }

                    attempts.push(ChannelAttempt {
                        channel: channel.to_owned(),
                        target: page_url,
                        status: Some(resp.status),
                        outcome: if page_count == 0 { "empty" } else { "ok" }.to_owned(),
                        error_kind: if page_count == 0 {
                            Some(ChannelFailureKind::Empty.as_str().to_owned())
                        } else {
                            None
                        },
                        elapsed_ms: step.elapsed().as_millis() as u64,
                        detail: if page_count == 0 {
                            Some("0 timeline entries in Yahoo! Realtime __NEXT_DATA__".to_owned())
                        } else {
                            None
                        },
                    });

                    if collected.len() >= limit || newly_added == 0 || !page.has_next {
                        break;
                    }

                    match page.oldest_tweet_id {
                        Some(oldest)
                            if !oldest.is_empty() && seen_oldest_ids.insert(oldest.clone()) =>
                        {
                            next_params = page.pagination_params;
                            next_oldest = Some(oldest);
                        }
                        _ => break,
                    }
                }
                Err(fail) => {
                    attempts.push(ChannelAttempt {
                        channel: channel.to_owned(),
                        target: page_url,
                        status: fail.status.or(Some(resp.status)),
                        outcome: "failed".to_owned(),
                        error_kind: Some(fail.kind.as_str().to_owned()),
                        elapsed_ms: step.elapsed().as_millis() as u64,
                        detail: Some(fail.detail),
                    });
                    break;
                }
            },
            Err(fail) => {
                attempts.push(ChannelAttempt {
                    channel: channel.to_owned(),
                    target: page_url,
                    status: fail.status,
                    outcome: "failed".to_owned(),
                    error_kind: Some(fail.kind.as_str().to_owned()),
                    elapsed_ms: step.elapsed().as_millis() as u64,
                    detail: Some(fail.detail),
                });
                break;
            }
        }
    }

    SearchLegOutcome {
        posts: collected,
        succeeded: any_valid_page,
        instance: Some(cfg.yahoo_realtime_base_url.clone()),
        query_decomposed: false,
        sub_queries_used: Vec::new(),
        attempts,
    }
}

/// Fetch Japanese trends from Yahoo! Realtime Search `buzzTrend`.
pub(super) async fn fetch_yahoo_realtime_trends(
    client: &HttpClient,
    cfg: &XConfig,
    limit: usize,
) -> (
    Result<(Vec<Value>, Option<i64>, Option<String>, usize), ChannelFailure>,
    ChannelAttempt,
) {
    let url = cfg.yahoo_realtime_base_url.clone();
    let step = Instant::now();

    match fetch_checked(
        client,
        &url,
        "text/html,application/xhtml+xml,*/*;q=0.8",
        cfg.max_body_bytes,
    )
    .await
    {
        Ok((resp, body)) => match parse_yahoo_trends_html(&body) {
            Ok(page) => {
                let mut trends_out = Vec::new();
                let mut escaped = 0usize;

                for item in page.items.into_iter().take(limit) {
                    let (name, e1) =
                        sanitize_and_wrap_untrusted(&item.query, &url, cfg.wrap_untrusted);
                    escaped += e1;

                    let mut obj = Map::new();
                    obj.insert("rank".to_owned(), json!(item.rank));
                    obj.insert("name".to_owned(), json!(name));
                    obj.insert("query".to_owned(), json!(name));

                    if let Some(ref g) = item.genre {
                        let (sg, e2) = sanitize_and_wrap_untrusted(g, &url, cfg.wrap_untrusted);
                        escaped += e2;
                        obj.insert("genre".to_owned(), json!(sg));
                        obj.insert("context".to_owned(), json!(sg));
                    }
                    if let Some(v) = item.tweet_count {
                        obj.insert("tweet_count".to_owned(), json!(v));
                    }
                    if let Some(diff) = item.rank_diff {
                        obj.insert("rank_diff".to_owned(), json!(diff));
                    }
                    if let Some(up) = item.rank_up {
                        obj.insert("rank_up".to_owned(), json!(up));
                    }
                    if !item.child_buzz.is_empty() {
                        let mut clean_children = Vec::with_capacity(item.child_buzz.len());
                        for child in &item.child_buzz {
                            let (sc, ec) =
                                sanitize_and_wrap_untrusted(child, &url, cfg.wrap_untrusted);
                            escaped += ec;
                            clean_children.push(sc);
                        }
                        obj.insert("child_buzz".to_owned(), json!(clean_children));
                    }
                    trends_out.push(Value::Object(obj));
                }

                let attempt = ChannelAttempt {
                    channel: "yahoo_realtime_trends".to_owned(),
                    target: url,
                    status: Some(resp.status),
                    outcome: if trends_out.is_empty() { "empty" } else { "ok" }.to_owned(),
                    error_kind: if trends_out.is_empty() {
                        Some(ChannelFailureKind::Empty.as_str().to_owned())
                    } else {
                        None
                    },
                    elapsed_ms: step.elapsed().as_millis() as u64,
                    detail: if trends_out.is_empty() {
                        Some("0 buzzTrend items in Yahoo! Realtime __NEXT_DATA__".to_owned())
                    } else {
                        None
                    },
                };
                (
                    Ok((
                        trends_out,
                        page.buzz_timestamp,
                        page.buzz_timestamp_iso,
                        escaped,
                    )),
                    attempt,
                )
            }
            Err(fail) => {
                let attempt = ChannelAttempt {
                    channel: "yahoo_realtime_trends".to_owned(),
                    target: url,
                    status: fail.status.or(Some(resp.status)),
                    outcome: "failed".to_owned(),
                    error_kind: Some(fail.kind.as_str().to_owned()),
                    elapsed_ms: step.elapsed().as_millis() as u64,
                    detail: Some(fail.detail.clone()),
                };
                (Err(fail), attempt)
            }
        },
        Err(fail) => {
            let attempt = ChannelAttempt {
                channel: "yahoo_realtime_trends".to_owned(),
                target: url,
                status: fail.status,
                outcome: "failed".to_owned(),
                error_kind: Some(fail.kind.as_str().to_owned()),
                elapsed_ms: step.elapsed().as_millis() as u64,
                detail: Some(fail.detail.clone()),
            };
            (Err(fail), attempt)
        }
    }
}
