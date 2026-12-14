//! Pure-HTTP media transcript & chapter extraction CLI subcommand and pipeline
//! adapter (`rscr media <URL>`, Issue #305).
//!
//! Supports:
//! - YouTube watch URLs (`timedtext` JSON3 / WebVTT / XML, manual captions
//!   prioritized over ASR, language selection, chapter timestamps, description links)
//! - Podcast RSS feeds (`<podcast:transcript>` in JSON / VTT / SRT,
//!   `<podcast:chapters>`, Podlove `<psc:chapters>`, and show notes)
//! - Direct WebVTT / SRT / JSON3 subtitle URLs
//!
//! Media payloads (video/audio streams and `<enclosure>` binaries) are never
//! downloaded. Outputs chapter-headed Markdown or structured JSON routed
//! through the shared `--outline` / `--section` / `--query` / `--max-chars`
//! output-controls pipeline.

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

use clap::Args;
use rustscrapling_extract::media::{
    build_timedtext_url, extract_youtube_video_id, extract_youtube_video_id_any_host,
    is_podcast_rss, is_youtube_host, parse_podcast_chapters_json, parse_podcast_rss,
    parse_timestamp, parse_transcript, parse_youtube_watch_html, select_caption_track,
    select_podcast_episode, select_podcast_transcript, CaptionKind, CaptionTrack, MediaChapter,
    MediaKind, MediaLink, MediaTranscript, TranscriptFormat, YoutubeWatchInfo,
};
use rustscrapling_extract::{ExtractOptions, ExtractedPage};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest, HttpResponse};
use serde_json::{json, Value};
use url::Url;

use crate::network::OutputFormat;
use crate::output_controls::OutputControlArgs;
use crate::sources_common::{
    build_passthrough_request_options, classify_status_kind, decode_response_text, env_non_empty,
    response_header, typed_error, PassthroughRequestOpts, SourceErrorKind,
};

pub const YOUTUBE_BASE_URL_ENV: &str = "RUSTSCRAPLING_YOUTUBE_BASE_URL";

const DEFAULT_USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

// ---------------------------------------------------------------------------
// Single-Pass Fast YouTube Watch HTML Extractor (Zero-DOM, Targeted JSON Slices)
// ---------------------------------------------------------------------------

fn json_text_fast(value: &Value) -> Option<String> {
    if let Some(s) = value.as_str() {
        let trimmed = s.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    if let Some(s) = value.get("simpleText").and_then(Value::as_str) {
        let trimmed = s.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    if let Some(runs) = value.get("runs").and_then(Value::as_array) {
        let mut buf = String::new();
        for r in runs {
            if let Some(t) = r.get("text").and_then(Value::as_str) {
                buf.push_str(t);
            }
        }
        let trimmed = buf.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    None
}

/// Tight byte-level brace-balanced JSON object scanner (no UTF-8 char decoding
/// overhead; handles strings and backslash escapes accurately).
fn scan_balanced_json_object_fast(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'{') {
        return None;
    }
    let mut depth = 0usize;
    let mut in_string = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&s[..=i]);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Extract the first JSON object value associated with `"<key>": { ... }` inside
/// a raw JSON slice without parsing surrounding megabytes of unrelated fields.
fn extract_named_json_object<'a>(json_slice: &'a str, quoted_key: &str) -> Option<&'a str> {
    let mut search_from = 0usize;
    while let Some(rel) = json_slice[search_from..].find(quoted_key) {
        let after_key = search_from + rel + quoted_key.len();
        let rest = &json_slice[after_key..];
        let bytes = rest.as_bytes();
        let mut offset = 0usize;
        while offset < bytes.len() && bytes[offset].is_ascii_whitespace() {
            offset += 1;
        }
        if offset < bytes.len() && bytes[offset] == b':' {
            offset += 1;
            while offset < bytes.len() && bytes[offset].is_ascii_whitespace() {
                offset += 1;
            }
            if offset < bytes.len() && bytes[offset] == b'{' {
                if let Some(obj) = scan_balanced_json_object_fast(&rest[offset..]) {
                    return Some(obj);
                }
            }
        }
        search_from = after_key;
    }
    None
}

/// Advance past optional closing quote/bracket, whitespace, and `=` to the opening `{`.
fn skip_to_json_object(rest: &str) -> Option<&str> {
    let bytes = rest.as_bytes();
    let mut offset = 0usize;
    while offset < bytes.len() {
        match bytes[offset] {
            b' ' | b'\t' | b'\r' | b'\n' | b'=' | b'"' | b'\'' | b']' => offset += 1,
            b'{' => return scan_balanced_json_object_fast(&rest[offset..]),
            _ => return None,
        }
    }
    None
}

/// Locate both `ytInitialPlayerResponse` and `ytInitialData` JSON slices in a
/// single forward scan over the watch HTML.
fn locate_yt_initial_slices(html: &str) -> (Option<&str>, Option<&str>) {
    let mut player_slice: Option<&str> = None;
    let mut data_slice: Option<&str> = None;
    let needle = "ytInitial";
    let mut pos = 0usize;

    while let Some(rel) = html[pos..].find(needle) {
        let start = pos + rel;
        let tail = &html[start..];
        if player_slice.is_none() && tail.starts_with("ytInitialPlayerResponse") {
            let after = &tail["ytInitialPlayerResponse".len()..];
            if let Some(obj) = skip_to_json_object(after) {
                player_slice = Some(obj);
                let obj_end = (obj.as_ptr() as usize) - (html.as_ptr() as usize) + obj.len();
                pos = obj_end;
                if data_slice.is_some() {
                    break;
                }
                continue;
            }
        } else if data_slice.is_none() && tail.starts_with("ytInitialData") {
            let after = &tail["ytInitialData".len()..];
            if let Some(obj) = skip_to_json_object(after) {
                data_slice = Some(obj);
                let obj_end = (obj.as_ptr() as usize) - (html.as_ptr() as usize) + obj.len();
                pos = obj_end;
                if player_slice.is_some() {
                    break;
                }
                continue;
            }
        }
        pos = start + needle.len();
    }

    (player_slice, data_slice)
}

/// Extract chapter markers directly from the raw `ytInitialData` JSON slice
/// without deserializing the full 200KB–600KB `ytInitialData` object tree.
fn extract_chapters_from_initial_data_fast(data_json: &str) -> Vec<MediaChapter> {
    let mut out = Vec::new();
    for key in ["\"chapterRenderer\"", "\"macroMarkersListItemRenderer\""] {
        let mut search_from = 0usize;
        while let Some(rel) = data_json[search_from..].find(key) {
            let after_key = search_from + rel + key.len();
            let rest = &data_json[after_key..];
            let bytes = rest.as_bytes();
            let mut offset = 0usize;
            while offset < bytes.len()
                && (bytes[offset].is_ascii_whitespace() || bytes[offset] == b':')
            {
                offset += 1;
            }
            if offset < bytes.len() && bytes[offset] == b'{' {
                if let Some(obj_slice) = scan_balanced_json_object_fast(&rest[offset..]) {
                    if let Ok(ch) = serde_json::from_str::<Value>(obj_slice) {
                        let title = ch.get("title").and_then(json_text_fast);
                        let start_ms = ch
                            .get("timeRangeStartMillis")
                            .and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse::<f64>().ok()));
                        let start_sec = start_ms.map(|ms| ms / 1000.0).or_else(|| {
                            ch.get("timeDescription")
                                .and_then(json_text_fast)
                                .and_then(|t| parse_timestamp(&t))
                        });
                        if let (Some(title), Some(start_seconds)) = (title, start_sec) {
                            out.push(MediaChapter {
                                start_seconds,
                                end_seconds: None,
                                title,
                            });
                        }
                    }
                    search_from = after_key + offset + obj_slice.len();
                    continue;
                }
            }
            search_from = after_key;
        }
    }
    normalize_chapters_fast(out)
}

fn normalize_chapters_fast(mut chapters: Vec<MediaChapter>) -> Vec<MediaChapter> {
    chapters.sort_by(|a, b| {
        a.start_seconds
            .partial_cmp(&b.start_seconds)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut deduped: Vec<MediaChapter> = Vec::with_capacity(chapters.len());
    for ch in chapters {
        if let Some(last) = deduped.last() {
            if (last.start_seconds - ch.start_seconds).abs() < 0.5 && last.title == ch.title {
                continue;
            }
        }
        deduped.push(ch);
    }
    for i in 0..deduped.len() {
        if deduped[i].end_seconds.is_none() {
            if let Some(next) = deduped.get(i + 1) {
                if next.start_seconds > deduped[i].start_seconds {
                    deduped[i].end_seconds = Some(next.start_seconds);
                }
            }
        }
    }
    deduped
}

fn parse_chapters_from_description_fast(text: &str) -> Vec<MediaChapter> {
    let mut chapters = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let cleaned = line.trim_start_matches(['-', '*', '•', '[', '(']).trim();
        let mut token_end = 0usize;
        for (i, ch) in cleaned.char_indices() {
            if ch.is_ascii_digit() || ch == ':' {
                token_end = i + ch.len_utf8();
            } else {
                break;
            }
        }
        if token_end == 0 {
            continue;
        }
        let ts_token = &cleaned[..token_end];
        if !ts_token.contains(':') {
            continue;
        }
        let Some(start_seconds) = parse_timestamp(ts_token) else {
            continue;
        };
        let rest = cleaned[token_end..]
            .trim_start_matches([']', ')', ' ', '-', '–', '—', ':', '|', '\t'])
            .trim();
        if !rest.is_empty() {
            chapters.push(MediaChapter {
                start_seconds,
                end_seconds: None,
                title: rest.to_owned(),
            });
        }
    }
    if chapters.len() < 2 {
        return Vec::new();
    }
    normalize_chapters_fast(chapters)
}

fn extract_urls_from_text_fast(text: &str) -> Vec<MediaLink> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for line in text.lines() {
        let mut pos = 0usize;
        while let Some(rel) = line[pos..].find("http") {
            let start = pos + rel;
            let tail = &line[start..];
            if tail.starts_with("https://") || tail.starts_with("http://") {
                let end = tail
                    .find(|c: char| {
                        c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\'' | ')' | ']')
                    })
                    .unwrap_or(tail.len());
                let cleaned = tail[..end].trim_end_matches(['.', ',', ';', '!', '?', ')', ']']);
                if !cleaned.is_empty() && seen.insert(cleaned.to_owned()) {
                    let prefix = line[..start]
                        .trim()
                        .trim_end_matches([':', '-', '–', '—', '|'])
                        .trim();
                    let label = if !prefix.is_empty()
                        && prefix.chars().count() <= 80
                        && !prefix.contains("http://")
                        && !prefix.contains("https://")
                    {
                        Some(prefix.trim_start_matches(['-', '*', '•', ' ']).to_owned())
                            .filter(|l| !l.is_empty())
                    } else {
                        None
                    };
                    out.push(MediaLink {
                        url: cleaned.to_owned(),
                        label,
                    });
                }
                pos = start + end.max(4);
            } else {
                pos = start + 4;
            }
        }
    }
    out
}

fn resolve_media_url(raw: &str, page_url: Option<&str>) -> String {
    if raw.starts_with("http://") || raw.starts_with("https://") {
        return raw.to_owned();
    }
    if let Some(base) = page_url.and_then(|u| Url::parse(u).ok()) {
        if let Ok(joined) = base.join(raw) {
            return joined.into();
        }
    }
    raw.to_owned()
}

/// Fast single-pass YouTube watch HTML parser.
///
/// Locates `ytInitialPlayerResponse` and `ytInitialData` in a single forward
/// pass, extracts only the needed sub-objects (`videoDetails`, `microformat`,
/// `captions`) from `ytInitialPlayerResponse` (completely skipping
/// `streamingData`/`adPlacements`/`playbackTracking`), and scans `ytInitialData`
/// directly for chapter renderers without materializing the full 200KB+ JSON tree.
pub(crate) fn parse_youtube_watch_html_fast(
    html: &str,
    page_url: Option<&str>,
) -> Result<YoutubeWatchInfo, String> {
    let (player_slice, data_slice) = locate_yt_initial_slices(html);
    let Some(player_json) = player_slice else {
        return parse_youtube_watch_html(html, page_url);
    };

    let details: Value = extract_named_json_object(player_json, "\"videoDetails\"")
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or(Value::Null);
    let micro_root: Value = extract_named_json_object(player_json, "\"microformat\"")
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or(Value::Null);
    let micro = micro_root
        .get("playerMicroformatRenderer")
        .unwrap_or(&Value::Null);
    let captions: Value = extract_named_json_object(player_json, "\"captions\"")
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or(Value::Null);

    if details.is_null() && micro.is_null() && captions.is_null() {
        return parse_youtube_watch_html(html, page_url);
    }

    let video_id = details
        .get("videoId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| page_url.and_then(extract_youtube_video_id))
        .unwrap_or_default();

    let title = details
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| micro.get("title").and_then(json_text_fast))
        .unwrap_or_else(|| {
            if video_id.is_empty() {
                "YouTube Video".to_owned()
            } else {
                format!("YouTube Video {video_id}")
            }
        });

    let channel = details
        .get("author")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            micro
                .get("ownerChannelName")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });

    let channel_id = details
        .get("channelId")
        .and_then(Value::as_str)
        .map(str::to_owned);

    let duration_seconds = details
        .get("lengthSeconds")
        .and_then(|v| {
            v.as_str()
                .and_then(|s| s.parse::<f64>().ok())
                .or_else(|| v.as_f64())
        })
        .or_else(|| {
            micro
                .get("lengthSeconds")
                .and_then(|v| v.as_str().and_then(|s| s.parse::<f64>().ok()))
        });

    let publish_date = micro
        .get("publishDate")
        .or_else(|| micro.get("uploadDate"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    let description = details
        .get("shortDescription")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| micro.get("description").and_then(json_text_fast))
        .unwrap_or_default();

    let mut caption_tracks = Vec::new();
    if let Some(tracks) = captions
        .pointer("/playerCaptionsTracklistRenderer/captionTracks")
        .and_then(Value::as_array)
    {
        caption_tracks.reserve(tracks.len());
        for track in tracks {
            let Some(raw_base) = track.get("baseUrl").and_then(Value::as_str) else {
                continue;
            };
            let base_url = resolve_media_url(raw_base, page_url);
            let language = track
                .get("languageCode")
                .and_then(Value::as_str)
                .unwrap_or("und")
                .to_owned();
            let name = track.get("name").and_then(json_text_fast);
            let vss_id = track
                .get("vssId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let is_asr = track.get("kind").and_then(Value::as_str) == Some("asr")
                || vss_id.as_deref().is_some_and(|v| v.starts_with("a."));
            caption_tracks.push(CaptionTrack {
                language,
                name,
                kind: if is_asr {
                    CaptionKind::Auto
                } else {
                    CaptionKind::Manual
                },
                base_url,
                vss_id,
            });
        }
    }

    let mut chapters = data_slice
        .map(extract_chapters_from_initial_data_fast)
        .unwrap_or_default();
    if chapters.is_empty() {
        chapters = parse_chapters_from_description_fast(&description);
    }
    let links = extract_urls_from_text_fast(&description);

    Ok(YoutubeWatchInfo {
        video_id,
        title,
        channel,
        channel_id,
        duration_seconds,
        publish_date,
        description,
        caption_tracks,
        chapters,
        links,
    })
}

#[derive(Clone, Debug, Args)]
pub struct MediaArgs {
    /// YouTube URL, Podcast RSS feed URL, or direct WebVTT/SRT/JSON3 subtitle URL.
    pub url: String,
    /// Comma-separated preferred caption/transcript languages in priority order (e.g. "ja,en").
    #[arg(long)]
    pub lang: Option<String>,
    /// Prefer auto-generated (ASR) captions over manual captions on YouTube.
    #[arg(long)]
    pub prefer_auto: bool,
    /// Episode selector for Podcast RSS: 1-based index (default: 1 = latest) or title substring.
    #[arg(long)]
    pub episode: Option<String>,
    /// Override YouTube base URL (e.g. http://127.0.0.1:8080 for tests; or set RUSTSCRAPLING_YOUTUBE_BASE_URL).
    #[arg(long)]
    pub youtube_base_url: Option<String>,
    /// Response format (JSON by default).
    #[arg(long, value_enum, default_value_t = OutputFormat::Json)]
    pub format: OutputFormat,
    /// Save the entire response to a file, leaving only a JSON receipt on stdout.
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Maximum number of Unicode characters printed to stdout.
    #[arg(long)]
    pub max_chars: Option<usize>,
    /// Filter transcript to matching chapters/passages (IDF-ranked) and rank JSON paragraphs.
    #[arg(long)]
    pub query: Option<String>,
    /// Total timeout in seconds.
    #[arg(long, default_value_t = 20)]
    pub timeout: u64,
    /// Disable environment proxy lookup and all explicit proxies.
    #[arg(long, conflicts_with = "proxy")]
    pub direct: bool,
    /// Explicit HTTP(S)/SOCKS proxy URL.
    #[arg(long)]
    pub proxy: Option<String>,
    /// Custom PEM certificate authority bundle; TLS verification stays on.
    #[arg(long)]
    pub ca_bundle: Option<PathBuf>,
    /// Allow returning exit 0 when no transcript cues (or podcast show notes) are found.
    #[arg(long)]
    pub allow_empty: bool,
    #[command(flatten)]
    pub output_controls: OutputControlArgs,
}

fn parse_lang_list(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or_default()
        .split([',', ';'])
        .map(|part| part.split('=').next().unwrap_or(part).trim())
        .filter(|s| !s.is_empty() && *s != "*")
        .map(str::to_owned)
        .collect()
}

fn resolve_youtube_base_override(explicit: Option<&str>) -> Option<String> {
    explicit
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_owned())
        .or_else(|| env_non_empty(YOUTUBE_BASE_URL_ENV).map(|s| s.trim_end_matches('/').to_owned()))
}

fn rewrite_host_if_override(raw_url: &str, base_override: Option<&str>) -> String {
    let Some(base_str) = base_override else {
        return raw_url.to_owned();
    };
    let Ok(base) = Url::parse(base_str) else {
        return raw_url.to_owned();
    };
    let Ok(mut target) = Url::parse(raw_url) else {
        return format!("{base_str}/{raw_url}");
    };
    if target.host_str().is_some_and(is_youtube_host) {
        let _ = target.set_scheme(base.scheme());
        if let Some(host) = base.host_str() {
            let _ = target.set_host(Some(host));
        }
        let _ = target.set_port(base.port());
    }
    target.into()
}

fn media_http_status_error(status: u16, context: &str, hint: &str) -> String {
    let kind = classify_status_kind(status, status == 401);
    typed_error(
        kind.as_str(),
        format!("{context} returned HTTP {status}"),
        hint,
    )
}

async fn http_get_text(
    client: &HttpClient,
    url: &str,
    accept_language: Option<&str>,
) -> Result<(HttpResponse, String), String> {
    let mut req = HttpRequest::new("GET", url)
        .header("User-Agent", DEFAULT_USER_AGENT)
        .header(
            "Accept-Language",
            accept_language.unwrap_or("en-US,en;q=0.9,ja;q=0.8"),
        );
    req = req.header("Accept", "*/*");
    let resp = client.request(req).await.map_err(|err| {
        typed_error(
            err.kind.as_str(),
            &err.message,
            "Check network connectivity, proxy settings, or --youtube-base-url",
        )
    })?;
    let text = decode_response_text(&resp);
    Ok((resp, text))
}

/// Returns true when `target` is a YouTube watch/shorts/live/youtu.be URL.
pub(crate) fn is_youtube_target(target: &str) -> bool {
    extract_youtube_video_id(target).is_some()
}

/// Returns true when an HTTP response body/headers represent a Podcast RSS feed
/// or standalone WebVTT/SRT subtitle track suitable for media transcript extraction.
pub(crate) fn is_media_http_response(resp: &HttpResponse) -> bool {
    if !(200..300).contains(&resp.status) || resp.body.is_empty() {
        return false;
    }
    let ct = response_header(resp, "content-type")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if ct.contains("text/vtt") || ct.contains("subrip") || ct.contains("application/srt") {
        return true;
    }
    let (prefix, _) = rustscrapling_http::decode_body_owned(
        &resp.headers,
        resp.body[..resp.body.len().min(16_384)].to_vec(),
        &resp.final_url,
    );
    let trimmed = prefix.trim_start_matches('\u{feff}').trim_start();
    if trimmed.starts_with("WEBVTT") {
        return true;
    }
    is_podcast_rss(&prefix, Some(&ct))
}

fn build_media_document(
    transcript: &MediaTranscript,
    status: u16,
    final_url: &str,
    query: Option<&str>,
) -> (Value, ExtractedPage) {
    let page = transcript.to_extracted_page(ExtractOptions {
        page_url: Some(final_url),
        query,
        content_language: transcript.language.as_deref(),
    });
    let doc = json!({
        "schema_version": 1,
        "url": final_url,
        "status": status,
        "tier": "http",
        "protocol": "HTTP/1.1",
        "media": transcript,
        "metadata": page.metadata,
        "extraction": page.stats,
        "headings": page.headings,
        "paragraphs": page.paragraphs,
        "content": {
            "html": "",
            "text": page.text,
            "markdown": page.markdown,
        },
        "truncated": false,
    });
    (doc, page)
}

/// Fetch a YouTube watch page + caption track purely over HTTP (never downloads media).
pub(crate) async fn fetch_youtube_document(
    client: &HttpClient,
    original_url: &str,
    preferred_langs: &[String],
    prefer_auto: bool,
    youtube_base_override: Option<&str>,
    query: Option<&str>,
) -> Result<(Value, ExtractedPage), String> {
    fetch_youtube_document_inner(
        client,
        original_url,
        preferred_langs,
        prefer_auto,
        youtube_base_override,
        query,
        false,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn fetch_youtube_document_inner(
    client: &HttpClient,
    original_url: &str,
    preferred_langs: &[String],
    prefer_auto: bool,
    youtube_base_override: Option<&str>,
    query: Option<&str>,
    allow_empty: bool,
    prefetched_watch: Option<(u16, String, String)>,
) -> Result<(Value, ExtractedPage), String> {
    let base_override = resolve_youtube_base_override(youtube_base_override);
    let accept_lang = if preferred_langs.is_empty() {
        None
    } else {
        Some(preferred_langs.join(","))
    };

    let (watch_status, watch_final_url, watch_html) = match prefetched_watch {
        Some(pre) => pre,
        None => {
            let parsed_input = Url::parse(original_url).ok();
            let video_id = extract_youtube_video_id(original_url)
                .or_else(|| {
                    parsed_input
                        .as_ref()
                        .and_then(extract_youtube_video_id_any_host)
                })
                .ok_or_else(|| {
                    typed_error(
                        "invalid_request",
                        format!("Could not extract YouTube video ID from '{original_url}'"),
                        "Provide a YouTube URL like https://www.youtube.com/watch?v=<ID> or https://youtu.be/<ID>",
                    )
                })?;

            let watch_url = if let Some(base) = &base_override {
                format!("{base}/watch?v={video_id}")
            } else if parsed_input
                .as_ref()
                .and_then(|u| u.host_str())
                .is_some_and(|h| !is_youtube_host(h))
            {
                original_url.to_owned()
            } else {
                format!("https://www.youtube.com/watch?v={video_id}")
            };

            let (watch_resp, html) =
                http_get_text(client, &watch_url, accept_lang.as_deref()).await?;
            if !(200..300).contains(&watch_resp.status) {
                return Err(media_http_status_error(
                    watch_resp.status,
                    "YouTube watch page",
                    "Verify the video URL is public and reachable",
                ));
            }
            (watch_resp.status, watch_resp.final_url, html)
        }
    };

    let info = parse_youtube_watch_html_fast(&watch_html, Some(&watch_final_url)).map_err(|e| {
        typed_error(
            "parse",
            e,
            "Ensure the URL points to a public YouTube watch page",
        )
    })?;

    // Order tracks: primary selected track first, then remaining tracks as resilient fallback.
    let mut track_order: Vec<&CaptionTrack> = Vec::with_capacity(info.caption_tracks.len());
    if let Some(primary) = select_caption_track(&info.caption_tracks, preferred_langs, prefer_auto)
    {
        track_order.push(primary);
        for t in &info.caption_tracks {
            if !std::ptr::eq(t, primary) {
                track_order.push(t);
            }
        }
    }

    let mut cues = Vec::new();
    let mut transcript_format = None;
    let mut transcript_url = None;
    let mut language = None;
    let mut caption_kind = None;
    let mut last_track_error: Option<String> = None;

    'tracks: for track in track_order {
        let rewritten_base = rewrite_host_if_override(&track.base_url, base_override.as_deref());
        let candidates = [
            (
                build_timedtext_url(&rewritten_base, TranscriptFormat::Json3),
                Some(TranscriptFormat::Json3),
            ),
            (
                build_timedtext_url(&rewritten_base, TranscriptFormat::WebVtt),
                Some(TranscriptFormat::WebVtt),
            ),
            (rewritten_base, None),
        ];

        for (candidate_url, hint) in candidates {
            match http_get_text(client, &candidate_url, accept_lang.as_deref()).await {
                Ok((resp, body)) => {
                    if !(200..300).contains(&resp.status) {
                        last_track_error = Some(media_http_status_error(
                            resp.status,
                            "YouTube timedtext endpoint",
                            "Retry later or pass --lang to select another caption track",
                        ));
                        continue;
                    }
                    if body.trim().is_empty() {
                        continue;
                    }
                    let ct = response_header(&resp, "content-type");
                    match parse_transcript(&body, None, ct)
                        .or_else(|_| parse_transcript(&body, hint, ct))
                    {
                        Ok((fmt, parsed_cues)) if !parsed_cues.is_empty() => {
                            cues = parsed_cues;
                            transcript_format = Some(fmt);
                            transcript_url = Some(candidate_url);
                            language = Some(track.language.clone());
                            caption_kind = Some(track.kind);
                            last_track_error = None;
                            break 'tracks;
                        }
                        Ok(_) => {}
                        Err(e) => {
                            last_track_error = Some(typed_error(
                                "parse",
                                e,
                                "Caption track response could not be parsed as JSON3, WebVTT, or XML",
                            ));
                        }
                    }
                }
                Err(e) => {
                    last_track_error = Some(e);
                }
            }
        }
    }

    if cues.is_empty() {
        if let Some(err) = last_track_error {
            return Err(err);
        }
        if !allow_empty {
            return Err(typed_error(
                SourceErrorKind::Empty.as_str(),
                "YouTube video returned no extractable caption cues",
                "Try --prefer-auto, another --lang, or pass --allow-empty to return metadata without cues",
            ));
        }
    }

    let transcript = MediaTranscript {
        kind: MediaKind::Youtube,
        source_url: original_url.to_owned(),
        title: info.title,
        channel: info.channel,
        video_id: Some(info.video_id),
        episode_title: None,
        duration_seconds: info.duration_seconds,
        publish_date: info.publish_date,
        language,
        caption_kind,
        transcript_format,
        transcript_url,
        chapters: info.chapters,
        cues,
        show_notes: None,
        links: info.links,
        available_tracks: info.caption_tracks,
    };

    Ok(build_media_document(
        &transcript,
        watch_status,
        original_url,
        query,
    ))
}

/// Upgrade a fetched Podcast RSS or WebVTT/SRT HTTP response into a structured
/// media transcript document (fetching `<podcast:transcript>` and optional
/// `<podcast:chapters>` concurrently over HTTP without touching audio/video enclosures).
pub(crate) async fn extract_media_from_response(
    client: &HttpClient,
    resp: &HttpResponse,
    episode_selector: Option<&str>,
    preferred_langs: &[String],
    query: Option<&str>,
) -> Result<(Value, ExtractedPage), String> {
    extract_media_from_response_inner(
        client,
        resp,
        episode_selector,
        preferred_langs,
        query,
        false,
        None,
    )
    .await
}

async fn extract_media_from_response_inner(
    client: &HttpClient,
    resp: &HttpResponse,
    episode_selector: Option<&str>,
    preferred_langs: &[String],
    query: Option<&str>,
    allow_empty: bool,
    predecoded_body: Option<&str>,
) -> Result<(Value, ExtractedPage), String> {
    let ct = response_header(resp, "content-type").map(str::to_owned);
    let owned_body;
    let body: &str = match predecoded_body {
        Some(s) => s,
        None => {
            owned_body = decode_response_text(resp);
            &owned_body
        }
    };
    let accept_lang = if preferred_langs.is_empty() {
        None
    } else {
        Some(preferred_langs.join(","))
    };

    if is_podcast_rss(body, ct.as_deref()) {
        let feed = parse_podcast_rss(body, Some(&resp.final_url))
            .map_err(|e| typed_error("parse", e, "Verify the Podcast RSS XML is valid"))?;
        let ep = select_podcast_episode(&feed, episode_selector).ok_or_else(|| {
            typed_error(
                "invalid_request",
                "Requested podcast episode was not found in feed",
                "Use a 1-based episode index or matching title substring with --episode",
            )
        })?;

        let chapters_url = if ep.chapters.is_empty() {
            ep.chapters_url.as_deref()
        } else {
            None
        };
        let tr_link = select_podcast_transcript(&ep.transcripts, preferred_langs);

        // Fetch external chapters JSON and transcript concurrently via tokio::join!
        let chapters_fut = async {
            if let Some(ch_url) = chapters_url {
                http_get_text(client, ch_url, accept_lang.as_deref())
                    .await
                    .ok()
            } else {
                None
            }
        };
        let transcript_fut = async {
            if let Some(link) = tr_link {
                Some(http_get_text(client, &link.url, accept_lang.as_deref()).await)
            } else {
                None
            }
        };
        let (ch_res, tr_res) = tokio::join!(chapters_fut, transcript_fut);

        let mut chapters = ep.chapters.clone();
        if let Some((ch_resp, ch_body)) = ch_res {
            if (200..300).contains(&ch_resp.status) {
                if let Ok(parsed_ch) = parse_podcast_chapters_json(&ch_body) {
                    chapters = parsed_ch;
                }
            }
        }

        let mut cues = Vec::new();
        let mut transcript_format = None;
        let mut transcript_url = None;
        let mut language = feed.language.clone();
        let mut last_transcript_error: Option<String> = None;

        if let (Some(link), Some(fetch_res)) = (tr_link, tr_res) {
            if link.language.is_some() {
                language = link.language.clone();
            }
            match fetch_res {
                Ok((tr_resp, tr_body)) => {
                    if !(200..300).contains(&tr_resp.status) {
                        last_transcript_error = Some(media_http_status_error(
                            tr_resp.status,
                            "Podcast transcript URL",
                            "Verify the <podcast:transcript> URL is reachable",
                        ));
                    } else {
                        let tr_ct =
                            response_header(&tr_resp, "content-type").or(link.mime_type.as_deref());
                        match parse_transcript(&tr_body, None, tr_ct) {
                            Ok((fmt, parsed_cues)) => {
                                cues = parsed_cues;
                                transcript_format = Some(fmt);
                                transcript_url = Some(link.url.clone());
                            }
                            Err(e) => {
                                last_transcript_error = Some(typed_error(
                                    "parse",
                                    e,
                                    "Podcast transcript response could not be parsed",
                                ));
                            }
                        }
                    }
                }
                Err(e) => {
                    last_transcript_error = Some(e);
                }
            }
        }

        if cues.is_empty() && ep.show_notes.is_empty() {
            if let Some(err) = last_transcript_error {
                return Err(err);
            }
            if !allow_empty {
                return Err(typed_error(
                    SourceErrorKind::Empty.as_str(),
                    "Podcast episode contained no transcript cues or show notes",
                    "Pass --allow-empty to return episode metadata without transcript content",
                ));
            }
        }

        let transcript = MediaTranscript {
            kind: MediaKind::Podcast,
            source_url: resp.final_url.clone(),
            title: ep.title.clone(),
            channel: Some(feed.title.clone()),
            video_id: None,
            episode_title: Some(ep.title.clone()),
            duration_seconds: ep.duration_seconds,
            publish_date: ep.pub_date.clone(),
            language,
            caption_kind: (!cues.is_empty()).then_some(CaptionKind::Manual),
            transcript_format,
            transcript_url,
            chapters,
            cues,
            show_notes: (!ep.show_notes.is_empty()).then(|| ep.show_notes.clone()),
            links: ep.links.clone(),
            available_tracks: Vec::new(),
        };
        return Ok(build_media_document(
            &transcript,
            resp.status,
            &resp.final_url,
            query,
        ));
    }

    let (fmt, cues) = parse_transcript(body, None, ct.as_deref()).map_err(|e| {
        typed_error(
            "parse",
            e,
            "Provide a valid WebVTT, SRT, or JSON transcript",
        )
    })?;
    if cues.is_empty() && !allow_empty {
        return Err(typed_error(
            SourceErrorKind::Empty.as_str(),
            "Transcript contained no cues",
            "Pass --allow-empty to accept an empty subtitle track",
        ));
    }
    let title = Url::parse(&resp.final_url)
        .ok()
        .and_then(|u| {
            u.path_segments()
                .and_then(|mut s| s.next_back())
                .filter(|seg| !seg.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "Media Transcript".to_owned());
    let transcript = MediaTranscript {
        kind: MediaKind::Subtitles,
        source_url: resp.final_url.clone(),
        title,
        channel: None,
        video_id: None,
        episode_title: None,
        duration_seconds: cues
            .last()
            .and_then(|c| c.end_seconds.or(Some(c.start_seconds))),
        publish_date: None,
        language: None,
        caption_kind: Some(CaptionKind::Unknown),
        transcript_format: Some(fmt),
        transcript_url: Some(resp.final_url.clone()),
        chapters: Vec::new(),
        cues,
        show_notes: None,
        links: Vec::new(),
        available_tracks: Vec::new(),
    };
    Ok(build_media_document(
        &transcript,
        resp.status,
        &resp.final_url,
        query,
    ))
}

/// Entry point for `rscr media <URL>`.
pub fn run(args: MediaArgs) -> Result<(), String> {
    args.output_controls.check_options(args.format)?;
    if args.timeout == 0 {
        return Err(typed_error(
            "invalid_request",
            "timeout must be positive",
            "Set --timeout to a positive number",
        ));
    }
    let preferred_langs = parse_lang_list(args.lang.as_deref());
    let base_override = resolve_youtube_base_override(args.youtube_base_url.as_deref());

    let mut http_opts = HttpOptions {
        direct: args.direct,
        proxy: args.proxy.clone(),
        ca_bundle: args.ca_bundle.clone(),
        timeout: Duration::from_secs(args.timeout),
        ..Default::default()
    };
    crate::policy::guard_http(&mut http_opts);

    let client = HttpClient::new(http_opts).map_err(|err| {
        typed_error(
            err.kind.as_str(),
            &err.message,
            "Check network/proxy/TLS settings",
        )
    })?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| typed_error("transport", e.to_string(), "Check async runtime"))?;

    let (document, page) = rt.block_on(async {
        let parsed_url = Url::parse(&args.url).ok();
        let is_yt = is_youtube_target(&args.url)
            || (base_override.is_some()
                && parsed_url
                    .as_ref()
                    .and_then(extract_youtube_video_id_any_host)
                    .is_some());

        if is_yt {
            fetch_youtube_document_inner(
                &client,
                &args.url,
                &preferred_langs,
                args.prefer_auto,
                base_override.as_deref(),
                args.query.as_deref(),
                args.allow_empty,
                None,
            )
            .await
        } else {
            let accept_lang = if preferred_langs.is_empty() {
                None
            } else {
                Some(preferred_langs.join(","))
            };
            let (resp, body_text) =
                http_get_text(&client, &args.url, accept_lang.as_deref()).await?;
            if !(200..300).contains(&resp.status) {
                return Err(media_http_status_error(
                    resp.status,
                    "Media source",
                    "Verify the URL is reachable",
                ));
            }
            // If a mock server serves a YouTube watch page at a non-youtube host,
            // reuse the already-fetched watch HTML without a duplicate HTTP round-trip.
            if body_text.contains("ytInitialPlayerResponse") {
                return fetch_youtube_document_inner(
                    &client,
                    &args.url,
                    &preferred_langs,
                    args.prefer_auto,
                    base_override.as_deref(),
                    args.query.as_deref(),
                    args.allow_empty,
                    Some((resp.status, resp.final_url, body_text)),
                )
                .await;
            }
            extract_media_from_response_inner(
                &client,
                &resp,
                args.episode.as_deref(),
                &preferred_langs,
                args.query.as_deref(),
                args.allow_empty,
                Some(&body_text),
            )
            .await
        }
    })?;

    let req_opts = build_passthrough_request_options(PassthroughRequestOpts {
        format: args.format,
        out: args.out,
        max_chars: args.max_chars,
        query: args.query,
        proxy: args.proxy,
        timeout: args.timeout,
        direct: args.direct,
        ca_bundle: args.ca_bundle,
        accept_language: args.lang,
        output_controls: args.output_controls,
    });

    crate::network::emit_output(document, &req_opts, Some(&page), None)
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    fn build_realistic_300kb_youtube_watch_html() -> String {
        let mut html = String::with_capacity(340_000);
        html.push_str(
            "<!DOCTYPE html><html><head><title>Rust Performance Deep Dive</title></head><body>",
        );
        // Realistic head/CSS/inline scripts padding before ytInitialPlayerResponse (~40KB).
        for i in 0..400 {
            html.push_str(&format!(
                "<script>window.__yt_cfg_{i} = \"padding_metadata_block_{i}_abcdefghij0123456789\";</script>\n"
            ));
        }

        // Realistic ytInitialPlayerResponse (~60KB with large streamingData / playbackTracking).
        html.push_str("<script>var ytInitialPlayerResponse = {");
        html.push_str("\"responseContext\":{\"serviceTrackingParams\":[{\"service\":\"GFEEDBACK\",\"params\":[{\"key\":\"logged_in\",\"value\":\"0\"}]}]},");
        html.push_str("\"streamingData\":{\"expiresInSeconds\":\"21540\",\"adaptiveFormats\":[");
        for i in 0..160 {
            if i > 0 {
                html.push(',');
            }
            html.push_str(&format!(
                "{{\"itag\":{},\"url\":\"https://rr1---sn.googlevideo.com/videoplayback?id={i}&sig=abcdef0123456789abcdef0123456789\",\"mimeType\":\"video/mp4; codecs=\\\"avc1.640028\\\"\",\"bitrate\":{},\"width\":1920,\"height\":1080,\"contentLength\":\"12345678\"}}",
                137 + i,
                500_000 + i * 1000
            ));
        }
        html.push_str("]},");
        html.push_str("\"videoDetails\":{\"videoId\":\"dQw4w9WgXcQ\",\"title\":\"Rust Zero-Alloc Parsing Deep Dive\",\"lengthSeconds\":\"1842\",\"channelId\":\"UC_rust_perf\",\"shortDescription\":\"Deep dive into fast parsers.\\n\\nLinks: https://rust-lang.org and https://example.com/bench\",\"author\":\"Rust Perf Lab\"},");
        html.push_str("\"microformat\":{\"playerMicroformatRenderer\":{\"publishDate\":\"2026-12-10\",\"ownerChannelName\":\"Rust Perf Lab\"}},");
        html.push_str("\"captions\":{\"playerCaptionsTracklistRenderer\":{\"captionTracks\":[");
        html.push_str("{\"baseUrl\":\"https://www.youtube.com/api/timedtext?v=dQw4w9WgXcQ&lang=en\",\"name\":{\"simpleText\":\"English\"},\"vssId\":\".en\",\"languageCode\":\"en\"},");
        html.push_str("{\"baseUrl\":\"https://www.youtube.com/api/timedtext?v=dQw4w9WgXcQ&lang=ja&kind=asr\",\"name\":{\"runs\":[{\"text\":\"Japanese (auto-generated)\"}]},\"vssId\":\"a.ja\",\"languageCode\":\"ja\",\"kind\":\"asr\"}");
        html.push_str("]}}");
        html.push_str("};</script>\n");

        // Realistic ytInitialData (~260KB of recommendations + 5 chapters -> >310KB total HTML).
        html.push_str("<script>var ytInitialData = {\"contents\":{\"twoColumnWatchNextResults\":{\"secondaryResults\":{\"secondaryResults\":{\"results\":[");
        for i in 0..900 {
            if i > 0 {
                html.push(',');
            }
            html.push_str(&format!(
                "{{\"compactVideoRenderer\":{{\"videoId\":\"vid_{i:04}\",\"title\":{{\"simpleText\":\"Recommended Video #{i} — Systems Programming & Async Rust\"}},\"longBylineText\":{{\"runs\":[{{\"text\":\"Channel {i}\"}}]}},\"viewCountText\":{{\"simpleText\":\"123,456 views\"}},\"lengthText\":{{\"simpleText\":\"14:22\"}}}}}}"
            ));
        }
        html.push_str("]}}}},\"playerOverlays\":{\"playerOverlayRenderer\":{\"decoratedPlayerBarRenderer\":{\"decoratedPlayerBarRenderer\":{\"playerBar\":{\"multiMarkersPlayerBarRenderer\":{\"markersMap\":[{\"key\":\"DESCRIPTION_CHAPTERS\",\"value\":{\"chapters\":[");
        let chapter_defs = [
            (0, "Introduction"),
            (180_000, "Profiling Allocation Hotspots"),
            (540_000, "Single-Pass JSON Scanning"),
            (1_020_000, "Hedged Parallel Racing"),
            (1_500_000, "Benchmarks & Conclusions"),
        ];
        for (idx, (ms, title)) in chapter_defs.iter().enumerate() {
            if idx > 0 {
                html.push(',');
            }
            html.push_str(&format!(
                "{{\"chapterRenderer\":{{\"title\":{{\"simpleText\":\"{title}\"}},\"timeRangeStartMillis\":{ms}}}}}"
            ));
        }
        html.push_str("]}}]}}}}}}};</script></body></html>");
        html
    }

    #[test]
    fn youtube_single_pass_fast_parser_parity_and_300kb_speedup() {
        let html = build_realistic_300kb_youtube_watch_html();
        assert!(
            html.len() >= 300_000,
            "fixture must be >=300KB, got {} bytes",
            html.len()
        );

        let url = Some("https://www.youtube.com/watch?v=dQw4w9WgXcQ");
        let baseline = parse_youtube_watch_html(&html, url).expect("baseline parse");
        let fast = parse_youtube_watch_html_fast(&html, url).expect("fast parse");

        // Exact structural parity.
        assert_eq!(fast, baseline);
        assert_eq!(fast.video_id, "dQw4w9WgXcQ");
        assert_eq!(fast.caption_tracks.len(), 2);
        assert_eq!(fast.chapters.len(), 5);
        assert_eq!(fast.links.len(), 2);

        let iters = if cfg!(debug_assertions) {
            5usize
        } else {
            50usize
        };
        let t_before = Instant::now();
        for _ in 0..iters {
            let r = parse_youtube_watch_html(&html, url).unwrap();
            std::hint::black_box(r);
        }
        let before_us = t_before.elapsed().as_micros();

        let t_after = Instant::now();
        for _ in 0..iters {
            let r = parse_youtube_watch_html_fast(&html, url).unwrap();
            std::hint::black_box(r);
        }
        let after_us = t_after.elapsed().as_micros();
        let speedup = (before_us as f64) / (after_us.max(1) as f64);
        eprintln!(
            "[LB2-05 PROOF] YouTube 300KB ({} bytes, {iters} iters): before={:.2}ms ({:.2}ms/op) vs after={:.2}ms ({:.2}ms/op) => {:.2}x speedup",
            html.len(),
            before_us as f64 / 1000.0,
            before_us as f64 / (iters as f64 * 1000.0),
            after_us as f64 / 1000.0,
            after_us as f64 / (iters as f64 * 1000.0),
            speedup
        );
        assert!(
            after_us < before_us,
            "fast parser ({after_us}us) must be faster than baseline ({before_us}us)"
        );
    }

    #[test]
    fn podcast_parallel_chapters_and_transcript_fetch_saves_roundtrip() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();

        rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let base = format!("http://{addr}");

            let rss = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
                <rss version="2.0" xmlns:podcast="https://podcastindex.org/namespace/1.0">
                  <channel>
                    <title>Rust Systems Podcast</title>
                    <language>en</language>
                    <item>
                      <title>Episode 1</title>
                      <podcast:chapters url="{base}/chapters.json" type="application/json+chapters"/>
                      <podcast:transcript url="{base}/ep1.vtt" type="text/vtt" language="en"/>
                    </item>
                  </channel>
                </rss>"#
            );
            let rss_for_server = rss.clone();

            let server = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else {
                        break;
                    };
                    let rss_body = rss_for_server.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 2048];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        if req.contains("/feed.xml") {
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/rss+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                rss_body.len(),
                                rss_body
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        } else if req.contains("/chapters.json") {
                            tokio::time::sleep(Duration::from_millis(120)).await;
                            let body = r#"{"version":"1.2.0","chapters":[{"startTime":0,"title":"Intro"},{"startTime":60,"title":"Main"}]}"#;
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        } else {
                            tokio::time::sleep(Duration::from_millis(120)).await;
                            let body = "WEBVTT\n\n00:00:01.000 --> 00:00:05.000\nHello parallel podcast world.\n";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/vtt\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        }
                    });
                }
            });

            let client = HttpClient::new(HttpOptions {
                direct: true,
                timeout: Duration::from_secs(5),
                ..Default::default()
            })
            .unwrap();

            let (resp, _text) = http_get_text(&client, &format!("{base}/feed.xml"), None)
                .await
                .expect("feed fetch should succeed");

            let t0 = Instant::now();
            let (doc, _page) =
                extract_media_from_response(&client, &resp, None, &["en".to_owned()], None)
                    .await
                    .expect("parallel podcast fetch should succeed");
            let elapsed_ms = t0.elapsed().as_millis();
            assert_eq!(doc["media"]["chapters"].as_array().unwrap().len(), 2);
            assert_eq!(doc["media"]["cues"].as_array().unwrap().len(), 1);
            assert!(
                elapsed_ms < 220,
                "tokio::join! parallel chapters+transcript should finish in <220ms (vs >=240ms sequential), took {elapsed_ms}ms"
            );
            eprintln!(
                "[LB2-05 PROOF] Podcast chapters+transcript parallel tokio::join!={elapsed_ms}ms (vs >=240ms sequential)"
            );
            server.abort();
        });
    }
}
