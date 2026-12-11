//! Pure-HTTP media transcript, chapter, and show-notes extraction (#305).
//!
//! Extracts text artifacts from video/audio sources without downloading media
//! payloads:
//! - YouTube watch pages (`ytInitialPlayerResponse` caption tracks, manual
//!   captions prioritized over ASR, language selection, chapter timestamps,
//!   description links)
//! - Podcast RSS feeds (`<podcast:transcript>` in SRT / WebVTT / JSON,
//!   `<podcast:chapters>`, Podlove `<psc:chapters>`, and show notes)
//! - Standalone WebVTT, SRT, YouTube `timedtext` JSON3 / XML, and Podcasting 2.0
//!   JSON transcripts
//!
//! Renders chapter-headed Markdown compatible with `--outline`, `--section`,
//! `--query`, and token-budget controls.

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::{build_stats, rank, ExtractOptions, ExtractedPage, Metadata};

/// Kind of media source extracted.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Youtube,
    Podcast,
    Subtitles,
}

/// Whether a caption track is human-authored or auto-generated (ASR).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CaptionKind {
    Manual,
    Auto,
    Unknown,
}

impl CaptionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Auto => "auto",
            Self::Unknown => "unknown",
        }
    }
}

/// Wire format of a parsed transcript payload.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptFormat {
    Json3,
    WebVtt,
    Srt,
    PodcastJson,
    TimedTextXml,
    PlainText,
}

impl TranscriptFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Json3 => "json3",
            Self::WebVtt => "vtt",
            Self::Srt => "srt",
            Self::PodcastJson => "podcast_json",
            Self::TimedTextXml => "timedtext_xml",
            Self::PlainText => "text",
        }
    }
}

/// A single timed transcript cue.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TranscriptCue {
    pub start_seconds: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speaker: Option<String>,
    pub text: String,
}

/// A timed chapter marker.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct MediaChapter {
    pub start_seconds: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_seconds: Option<f64>,
    pub title: String,
}

/// A link extracted from a video description or podcast show notes.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MediaLink {
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// A YouTube caption track advertised in `ytInitialPlayerResponse`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CaptionTrack {
    pub language: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub kind: CaptionKind,
    pub base_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vss_id: Option<String>,
}

/// Parsed YouTube watch page metadata, caption tracks, chapters, and links.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct YoutubeWatchInfo {
    pub video_id: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publish_date: Option<String>,
    pub description: String,
    pub caption_tracks: Vec<CaptionTrack>,
    pub chapters: Vec<MediaChapter>,
    pub links: Vec<MediaLink>,
}

/// A `<podcast:transcript>` element inside a Podcast RSS `<item>`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PodcastTranscriptLink {
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rel: Option<String>,
}

/// A single episode in a Podcast RSS feed.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PodcastEpisode {
    pub index: usize,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pub_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enclosure_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enclosure_type: Option<String>,
    pub show_notes: String,
    pub links: Vec<MediaLink>,
    pub transcripts: Vec<PodcastTranscriptLink>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chapters_url: Option<String>,
    pub chapters: Vec<MediaChapter>,
}

/// A parsed Podcast RSS feed.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PodcastFeed {
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    pub episodes: Vec<PodcastEpisode>,
}

/// Unified extracted media transcript document.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct MediaTranscript {
    pub kind: MediaKind,
    pub source_url: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publish_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caption_kind: Option<CaptionKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcript_format: Option<TranscriptFormat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcript_url: Option<String>,
    pub chapters: Vec<MediaChapter>,
    pub cues: Vec<TranscriptCue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_notes: Option<String>,
    pub links: Vec<MediaLink>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub available_tracks: Vec<CaptionTrack>,
}

/// Format seconds as `MM:SS` or `HH:MM:SS`.
pub fn format_timestamp(seconds: f64) -> String {
    let total = seconds.max(0.0).floor() as u64;
    let hours = total / 3600;
    let mins = (total % 3600) / 60;
    let secs = total % 60;
    if hours > 0 {
        format!("{hours:02}:{mins:02}:{secs:02}")
    } else {
        format!("{mins:02}:{secs:02}")
    }
}

/// Parse a timestamp string (`HH:MM:SS.mmm`, `HH:MM:SS,mmm`, `MM:SS.mmm`, `MM:SS`,
/// or raw seconds) into seconds.
pub fn parse_timestamp(raw: &str) -> Option<f64> {
    let s = raw.trim().replace(',', ".");
    if s.is_empty() {
        return None;
    }
    if !s.contains(':') {
        return s.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0);
    }
    let parts: Vec<&str> = s.split(':').collect();
    match parts.as_slice() {
        [m, sec] => {
            let mins: f64 = m.parse().ok()?;
            let secs: f64 = sec.parse().ok()?;
            if mins >= 0.0 && secs >= 0.0 {
                Some(mins * 60.0 + secs)
            } else {
                None
            }
        }
        [h, m, sec] => {
            let hours: f64 = h.parse().ok()?;
            let mins: f64 = m.parse().ok()?;
            let secs: f64 = sec.parse().ok()?;
            if hours >= 0.0 && mins >= 0.0 && secs >= 0.0 {
                Some(hours * 3600.0 + mins * 60.0 + secs)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn is_valid_video_id(id: &str) -> bool {
    (6..=20).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Return true if `host` is a YouTube domain.
pub fn is_youtube_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    h == "youtube.com"
        || h.ends_with(".youtube.com")
        || h == "youtu.be"
        || h == "youtube-nocookie.com"
        || h.ends_with(".youtube-nocookie.com")
}

/// Extract a YouTube video ID from a standard YouTube URL (`/watch?v=`,
/// `youtu.be/<id>`, `/shorts/<id>`, `/live/<id>`, `/embed/<id>`).
pub fn extract_youtube_video_id(input: &str) -> Option<String> {
    let parsed = Url::parse(input.trim()).ok()?;
    let host = parsed.host_str()?;
    if !is_youtube_host(host) {
        return None;
    }
    extract_youtube_video_id_any_host(&parsed)
}

/// Extract a YouTube video ID from a URL regardless of host (used when a custom
/// mock/base URL is configured for tests).
pub fn extract_youtube_video_id_any_host(parsed: &Url) -> Option<String> {
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    if host == "youtu.be" {
        let seg = parsed.path_segments()?.next()?;
        return is_valid_video_id(seg).then(|| seg.to_owned());
    }
    if let Some((_, v)) = parsed.query_pairs().find(|(k, _)| k == "v") {
        if is_valid_video_id(&v) {
            return Some(v.into_owned());
        }
    }
    let segs: Vec<&str> = parsed
        .path_segments()
        .map(|s| s.filter(|p| !p.is_empty()).collect())
        .unwrap_or_default();
    if segs.len() >= 2
        && matches!(segs[0], "shorts" | "live" | "embed" | "v")
        && is_valid_video_id(segs[1])
    {
        return Some(segs[1].to_owned());
    }
    None
}

/// Build a YouTube timedtext URL requesting a specific format (`json3` or `vtt`).
pub fn build_timedtext_url(base_url: &str, format: TranscriptFormat) -> String {
    let fmt_val = match format {
        TranscriptFormat::Json3 => "json3",
        TranscriptFormat::WebVtt => "vtt",
        TranscriptFormat::TimedTextXml => "srv3",
        _ => return base_url.to_owned(),
    };
    let Ok(mut parsed) = Url::parse(base_url) else {
        if base_url.contains("fmt=") {
            return base_url.to_owned();
        }
        let sep = if base_url.contains('?') { '&' } else { '?' };
        return format!("{base_url}{sep}fmt={fmt_val}");
    };
    let pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| k != "fmt")
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    {
        let mut qp = parsed.query_pairs_mut();
        qp.clear();
        for (k, v) in pairs {
            qp.append_pair(&k, &v);
        }
        qp.append_pair("fmt", fmt_val);
    }
    parsed.into()
}

/// Extract a brace-balanced JSON object starting after a marker in HTML/JS.
fn extract_js_json_object(source: &str, markers: &[&str]) -> Option<Value> {
    for marker in markers {
        let mut search_from = 0;
        while let Some(pos) = source[search_from..].find(marker) {
            let after_marker = search_from + pos + marker.len();
            let rest = &source[after_marker..];
            // Find the opening '{' skipping whitespace and optional `=`.
            let mut offset = 0;
            let bytes = rest.as_bytes();
            while offset < bytes.len()
                && (bytes[offset].is_ascii_whitespace() || bytes[offset] == b'=')
            {
                offset += 1;
            }
            if offset < bytes.len() && bytes[offset] == b'{' {
                if let Some(slice) = scan_balanced_json_object(&rest[offset..]) {
                    if let Ok(val) = serde_json::from_str::<Value>(slice) {
                        return Some(val);
                    }
                }
            }
            search_from = after_marker;
        }
    }
    None
}

fn scan_balanced_json_object(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'{') {
        return None;
    }
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(&s[..=i]);
                }
            }
            _ => {}
        }
    }
    None
}

fn json_text(value: &Value) -> Option<String> {
    if let Some(s) = value.as_str() {
        let trimmed = s.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    if let Some(s) = value.get("simpleText").and_then(Value::as_str) {
        let trimmed = s.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    if let Some(runs) = value.get("runs").and_then(Value::as_array) {
        let joined: String = runs
            .iter()
            .filter_map(|r| r.get("text").and_then(Value::as_str))
            .collect();
        let trimmed = joined.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    None
}

/// Parse YouTube watch page HTML (`ytInitialPlayerResponse` + optional `ytInitialData`).
pub fn parse_youtube_watch_html(
    html: &str,
    page_url: Option<&str>,
) -> Result<YoutubeWatchInfo, String> {
    let player = extract_js_json_object(
        html,
        &[
            "var ytInitialPlayerResponse",
            "window[\"ytInitialPlayerResponse\"]",
            "window['ytInitialPlayerResponse']",
            "ytInitialPlayerResponse",
        ],
    )
    .ok_or_else(|| "ytInitialPlayerResponse not found in YouTube watch HTML".to_owned())?;

    let details = player.get("videoDetails").unwrap_or(&Value::Null);
    let micro = player
        .pointer("/microformat/playerMicroformatRenderer")
        .unwrap_or(&Value::Null);

    let video_id = details
        .get("videoId")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| page_url.and_then(extract_youtube_video_id))
        .unwrap_or_default();

    let title = details
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| micro.get("title").and_then(json_text))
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
        .or_else(|| micro.get("description").and_then(json_text))
        .unwrap_or_default();

    let mut caption_tracks = Vec::new();
    if let Some(tracks) = player
        .pointer("/captions/playerCaptionsTracklistRenderer/captionTracks")
        .and_then(Value::as_array)
    {
        for track in tracks {
            let Some(raw_base) = track.get("baseUrl").and_then(Value::as_str) else {
                continue;
            };
            let base_url = resolve_url(raw_base, page_url);
            let language = track
                .get("languageCode")
                .and_then(Value::as_str)
                .unwrap_or("und")
                .to_owned();
            let name = track.get("name").and_then(json_text);
            let vss_id = track
                .get("vssId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let is_asr = track.get("kind").and_then(Value::as_str) == Some("asr")
                || vss_id.as_deref().is_some_and(|v| v.starts_with("a."));
            let kind = if is_asr {
                CaptionKind::Auto
            } else {
                CaptionKind::Manual
            };
            caption_tracks.push(CaptionTrack {
                language,
                name,
                kind,
                base_url,
                vss_id,
            });
        }
    }

    let mut chapters = extract_chapters_from_initial_data(html);
    if chapters.is_empty() {
        chapters = parse_chapters_from_text(&description);
    }
    let links = extract_urls_from_text(&description);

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

fn extract_chapters_from_initial_data(html: &str) -> Vec<MediaChapter> {
    let Some(data) = extract_js_json_object(
        html,
        &[
            "var ytInitialData",
            "window[\"ytInitialData\"]",
            "window['ytInitialData']",
        ],
    ) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    collect_chapter_renderers(&data, &mut out);
    normalize_chapters(out)
}

fn collect_chapter_renderers(val: &Value, out: &mut Vec<MediaChapter>) {
    match val {
        Value::Object(map) => {
            if let Some(ch) = map
                .get("chapterRenderer")
                .or_else(|| map.get("macroMarkersListItemRenderer"))
            {
                let title = ch.get("title").and_then(json_text);
                let start_ms = ch
                    .get("timeRangeStartMillis")
                    .and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse::<f64>().ok()));
                let start_sec = start_ms.map(|ms| ms / 1000.0).or_else(|| {
                    ch.get("timeDescription")
                        .and_then(json_text)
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
            for child in map.values() {
                collect_chapter_renderers(child, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_chapter_renderers(item, out);
            }
        }
        _ => {}
    }
}

/// Select the best caption track matching `preferred_langs`, prioritizing manual
/// captions over auto-generated (ASR) captions unless `prefer_auto` is set.
pub fn select_caption_track<'a>(
    tracks: &'a [CaptionTrack],
    preferred_langs: &[String],
    prefer_auto: bool,
) -> Option<&'a CaptionTrack> {
    if tracks.is_empty() {
        return None;
    }
    let primary_kind = if prefer_auto {
        CaptionKind::Auto
    } else {
        CaptionKind::Manual
    };
    let secondary_kind = if prefer_auto {
        CaptionKind::Manual
    } else {
        CaptionKind::Auto
    };

    for raw_lang in preferred_langs {
        let wanted = raw_lang.trim().to_ascii_lowercase();
        if wanted.is_empty() {
            continue;
        }
        // 1. Exact language + preferred kind
        if let Some(t) = tracks
            .iter()
            .find(|t| t.kind == primary_kind && t.language.eq_ignore_ascii_case(&wanted))
        {
            return Some(t);
        }
        // 2. Prefix match (e.g. `en` matches `en-US`) + preferred kind
        if let Some(t) = tracks
            .iter()
            .find(|t| t.kind == primary_kind && lang_matches_prefix(&t.language, &wanted))
        {
            return Some(t);
        }
        // 3. Exact language + fallback kind
        if let Some(t) = tracks
            .iter()
            .find(|t| t.kind == secondary_kind && t.language.eq_ignore_ascii_case(&wanted))
        {
            return Some(t);
        }
        // 4. Prefix match + fallback kind
        if let Some(t) = tracks
            .iter()
            .find(|t| t.kind == secondary_kind && lang_matches_prefix(&t.language, &wanted))
        {
            return Some(t);
        }
    }

    // No explicit language matched: prefer primary_kind (manual by default),
    // then prefer English/Japanese if multiple, otherwise first track.
    if let Some(t) = tracks.iter().find(|t| t.kind == primary_kind) {
        return Some(t);
    }
    tracks.first()
}

fn lang_matches_prefix(track_lang: &str, wanted: &str) -> bool {
    let tl = track_lang.to_ascii_lowercase();
    tl == wanted
        || tl
            .strip_prefix(wanted)
            .is_some_and(|rest| rest.starts_with('-') || rest.starts_with('_'))
        || wanted
            .strip_prefix(tl.as_str())
            .is_some_and(|rest| rest.starts_with('-') || rest.starts_with('_'))
}

/// Extract timestamped chapter markers from a video description or show notes.
pub fn parse_chapters_from_text(text: &str) -> Vec<MediaChapter> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"^\s*(?:[-*•]\s*)?[\[\(]?(\d{1,2}:\d{2}(?::\d{2})?)[\]\)]?\s*(?:[-–—:|]\s*)?(.+?)\s*$",
        )
        .expect("chapter regex")
    });

    let mut found = Vec::new();
    for line in text.lines() {
        let Some(caps) = re.captures(line) else {
            continue;
        };
        let Some(start) = parse_timestamp(&caps[1]) else {
            continue;
        };
        let title = caps[2].trim();
        if title.is_empty() || title.starts_with("http://") || title.starts_with("https://") {
            continue;
        }
        found.push(MediaChapter {
            start_seconds: start,
            end_seconds: None,
            title: title.to_owned(),
        });
    }
    if found.len() < 2 {
        return Vec::new();
    }
    normalize_chapters(found)
}

fn normalize_chapters(mut chapters: Vec<MediaChapter>) -> Vec<MediaChapter> {
    chapters.sort_by(|a, b| {
        a.start_seconds
            .partial_cmp(&b.start_seconds)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut deduped: Vec<MediaChapter> = Vec::with_capacity(chapters.len());
    for ch in chapters {
        if let Some(last) = deduped.last() {
            if (last.start_seconds - ch.start_seconds).abs() < 0.5
                && last.title.eq_ignore_ascii_case(&ch.title)
            {
                continue;
            }
        }
        deduped.push(ch);
    }
    for i in 0..deduped.len() {
        if deduped[i].end_seconds.is_none() && i + 1 < deduped.len() {
            deduped[i].end_seconds = Some(deduped[i + 1].start_seconds);
        }
    }
    deduped
}

/// Extract HTTP(S) URLs from a description or show notes text.
pub fn extract_urls_from_text(text: &str) -> Vec<MediaLink> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r#"https?://[^\s<>"'\)\]]+"#).expect("url regex"));
    let mut seen = HashSet::new();
    let mut links = Vec::new();
    for line in text.lines() {
        for m in re.find_iter(line) {
            let cleaned = m
                .as_str()
                .trim_end_matches(['.', ',', ';', '!', '?', ')', ']']);
            if cleaned.is_empty() || !seen.insert(cleaned.to_owned()) {
                continue;
            }
            let prefix = line[..m.start()]
                .trim()
                .trim_end_matches([':', '-', '–', '—', '|'])
                .trim();
            let label = if !prefix.is_empty()
                && prefix.chars().count() <= 80
                && !prefix.contains("http://")
                && !prefix.contains("https://")
            {
                Some(prefix.trim_start_matches(['-', '*', '•', ' ']).to_owned())
            } else {
                None
            };
            links.push(MediaLink {
                url: cleaned.to_owned(),
                label: label.filter(|l| !l.is_empty()),
            });
        }
    }
    links
}

/// Detect and parse a transcript payload in JSON3, WebVTT, SRT, Podcast JSON,
/// or YouTube timedtext XML format.
pub fn parse_transcript(
    raw: &str,
    format_hint: Option<TranscriptFormat>,
    content_type: Option<&str>,
) -> Result<(TranscriptFormat, Vec<TranscriptCue>), String> {
    let trimmed = raw.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Err("transcript payload is empty".to_owned());
    }

    let fmt = format_hint.unwrap_or_else(|| detect_transcript_format(trimmed, content_type));
    let cues = match fmt {
        TranscriptFormat::Json3 => parse_youtube_json3(trimmed)?,
        TranscriptFormat::WebVtt => parse_webvtt(trimmed)?,
        TranscriptFormat::Srt => parse_srt(trimmed)?,
        TranscriptFormat::PodcastJson => parse_podcast_json_transcript(trimmed)?,
        TranscriptFormat::TimedTextXml => parse_timedtext_xml(trimmed)?,
        TranscriptFormat::PlainText => trimmed
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .enumerate()
            .map(|(i, line)| TranscriptCue {
                start_seconds: i as f64,
                end_seconds: None,
                speaker: None,
                text: line.to_owned(),
            })
            .collect(),
    };
    Ok((fmt, cues))
}

fn detect_transcript_format(trimmed: &str, content_type: Option<&str>) -> TranscriptFormat {
    let ct = content_type.unwrap_or_default().to_ascii_lowercase();
    if trimmed.starts_with("WEBVTT") || ct.contains("text/vtt") {
        return TranscriptFormat::WebVtt;
    }
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            if val.get("events").and_then(Value::as_array).is_some() {
                return TranscriptFormat::Json3;
            }
            if val.get("segments").and_then(Value::as_array).is_some() || val.is_array() {
                return TranscriptFormat::PodcastJson;
            }
        }
    }
    if ct.contains("srt") || ct.contains("subrip") || looks_like_srt(trimmed) {
        return TranscriptFormat::Srt;
    }
    if trimmed.starts_with('<')
        && (trimmed.contains("<transcript")
            || trimmed.contains("<timedtext")
            || trimmed.contains("<text ")
            || trimmed.contains("<p "))
    {
        return TranscriptFormat::TimedTextXml;
    }
    TranscriptFormat::PlainText
}

fn looks_like_srt(text: &str) -> bool {
    text.lines().take(8).any(|line| {
        line.contains("-->")
            && line
                .split("-->")
                .next()
                .is_some_and(|left| parse_timestamp(left).is_some())
    })
}

/// Parse YouTube `timedtext` JSON3 (`&fmt=json3`).
pub fn parse_youtube_json3(raw: &str) -> Result<Vec<TranscriptCue>, String> {
    let val: Value =
        serde_json::from_str(raw).map_err(|e| format!("invalid json3 transcript: {e}"))?;
    let events = val
        .get("events")
        .and_then(Value::as_array)
        .ok_or_else(|| "json3 transcript missing 'events' array".to_owned())?;

    let mut cues = Vec::new();
    for ev in events {
        let Some(segs) = ev.get("segs").and_then(Value::as_array) else {
            continue;
        };
        let mut text = String::new();
        for seg in segs {
            if let Some(piece) = seg.get("utf8").and_then(Value::as_str) {
                text.push_str(piece);
            }
        }
        let cleaned = normalize_cue_text(&decode_html_entities(&text));
        if cleaned.is_empty() {
            continue;
        }
        let start_ms = ev
            .get("tStartMs")
            .and_then(Value::as_f64)
            .unwrap_or_default();
        let end_seconds = ev
            .get("dDurationMs")
            .and_then(Value::as_f64)
            .map(|d| (start_ms + d) / 1000.0);
        cues.push(TranscriptCue {
            start_seconds: start_ms / 1000.0,
            end_seconds,
            speaker: None,
            text: cleaned,
        });
    }
    Ok(dedupe_rolling_cues(cues))
}

/// Parse WebVTT subtitles (YouTube `&fmt=vtt`, Podcast `<podcast:transcript>`, Vimeo, etc.).
pub fn parse_webvtt(raw: &str) -> Result<Vec<TranscriptCue>, String> {
    let normalized = raw
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let mut cues = Vec::new();

    for block in normalized.split("\n\n") {
        let lines: Vec<&str> = block
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if lines.is_empty() {
            continue;
        }
        if lines[0].starts_with("WEBVTT")
            || lines[0].starts_with("NOTE")
            || lines[0].starts_with("STYLE")
            || lines[0].starts_with("REGION")
        {
            continue;
        }
        let Some(ts_idx) = lines.iter().position(|l| l.contains("-->")) else {
            continue;
        };
        let (start, end) = match parse_cue_timing_line(lines[ts_idx]) {
            Some(pair) => pair,
            None => continue,
        };
        let raw_text = lines[ts_idx + 1..].join(" ");
        let (speaker, stripped) = extract_vtt_speaker_and_strip_tags(&raw_text);
        let cleaned = normalize_cue_text(&decode_html_entities(&stripped));
        if cleaned.is_empty() {
            continue;
        }
        cues.push(TranscriptCue {
            start_seconds: start,
            end_seconds: end,
            speaker,
            text: cleaned,
        });
    }
    Ok(dedupe_rolling_cues(cues))
}

/// Parse SubRip (`.srt`) subtitles.
pub fn parse_srt(raw: &str) -> Result<Vec<TranscriptCue>, String> {
    let normalized = raw
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let mut cues = Vec::new();
    for block in normalized.split("\n\n") {
        let lines: Vec<&str> = block
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        let Some(ts_idx) = lines.iter().position(|l| l.contains("-->")) else {
            continue;
        };
        let Some((start, end)) = parse_cue_timing_line(lines[ts_idx]) else {
            continue;
        };
        let raw_text = lines[ts_idx + 1..].join(" ");
        let stripped = strip_simple_tags(&raw_text);
        let cleaned = normalize_cue_text(&decode_html_entities(&stripped));
        if cleaned.is_empty() {
            continue;
        }
        cues.push(TranscriptCue {
            start_seconds: start,
            end_seconds: end,
            speaker: None,
            text: cleaned,
        });
    }
    Ok(dedupe_rolling_cues(cues))
}

/// Parse Podcasting 2.0 JSON transcripts (`{ "segments": [...] }` or array).
pub fn parse_podcast_json_transcript(raw: &str) -> Result<Vec<TranscriptCue>, String> {
    let val: Value =
        serde_json::from_str(raw).map_err(|e| format!("invalid podcast JSON transcript: {e}"))?;
    let segments = val
        .get("segments")
        .and_then(Value::as_array)
        .or_else(|| val.as_array())
        .ok_or_else(|| "podcast JSON transcript missing 'segments' array".to_owned())?;

    let mut cues = Vec::new();
    for seg in segments {
        let raw_text = seg
            .get("body")
            .or_else(|| seg.get("text"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let cleaned = normalize_cue_text(&decode_html_entities(&strip_simple_tags(raw_text)));
        if cleaned.is_empty() {
            continue;
        }
        let start_seconds = seg
            .get("startTime")
            .or_else(|| seg.get("start"))
            .and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(parse_timestamp)))
            .unwrap_or(0.0);
        let end_seconds = seg
            .get("endTime")
            .or_else(|| seg.get("end"))
            .and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(parse_timestamp)));
        let speaker = seg
            .get("speaker")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        cues.push(TranscriptCue {
            start_seconds,
            end_seconds,
            speaker,
            text: cleaned,
        });
    }
    Ok(cues)
}

/// Parse YouTube XML timedtext (`<text start="..." dur="...">` or `<p t="..." d="...">`).
pub fn parse_timedtext_xml(raw: &str) -> Result<Vec<TranscriptCue>, String> {
    static TEXT_RE: OnceLock<Regex> = OnceLock::new();
    static P_RE: OnceLock<Regex> = OnceLock::new();
    let text_re = TEXT_RE.get_or_init(|| {
        Regex::new(r#"(?s)<text\b([^>]*)>(.*?)</text>"#).expect("timedtext text regex")
    });
    let p_re =
        P_RE.get_or_init(|| Regex::new(r#"(?s)<p\b([^>]*)>(.*?)</p>"#).expect("timedtext p regex"));

    let mut cues = Vec::new();
    for caps in text_re.captures_iter(raw) {
        let attrs = &caps[1];
        let body = &caps[2];
        let start = xml_attr(attrs, "start")
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);
        let dur = xml_attr(attrs, "dur").and_then(|s| s.parse::<f64>().ok());
        let cleaned = normalize_cue_text(&decode_html_entities(&strip_simple_tags(body)));
        if cleaned.is_empty() {
            continue;
        }
        cues.push(TranscriptCue {
            start_seconds: start,
            end_seconds: dur.map(|d| start + d),
            speaker: None,
            text: cleaned,
        });
    }
    if cues.is_empty() {
        for caps in p_re.captures_iter(raw) {
            let attrs = &caps[1];
            let body = &caps[2];
            let start_ms = xml_attr(attrs, "t")
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.0);
            let dur_ms = xml_attr(attrs, "d").and_then(|s| s.parse::<f64>().ok());
            let cleaned = normalize_cue_text(&decode_html_entities(&strip_simple_tags(body)));
            if cleaned.is_empty() {
                continue;
            }
            cues.push(TranscriptCue {
                start_seconds: start_ms / 1000.0,
                end_seconds: dur_ms.map(|d| (start_ms + d) / 1000.0),
                speaker: None,
                text: cleaned,
            });
        }
    }
    Ok(dedupe_rolling_cues(cues))
}

fn parse_cue_timing_line(line: &str) -> Option<(f64, Option<f64>)> {
    let mut parts = line.split("-->");
    let start_token = parts.next()?.split_whitespace().next()?;
    let end_token = parts.next()?.split_whitespace().next();
    let start = parse_timestamp(start_token)?;
    let end = end_token.and_then(parse_timestamp);
    Some((start, end))
}

fn extract_vtt_speaker_and_strip_tags(raw: &str) -> (Option<String>, String) {
    static VOICE_RE: OnceLock<Regex> = OnceLock::new();
    let voice_re = VOICE_RE.get_or_init(|| Regex::new(r#"<v(?:\.[^>\s]+)?\s+([^>]+)>"#).unwrap());
    let speaker = voice_re
        .captures(raw)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_owned())
        .filter(|s| !s.is_empty());
    let stripped = strip_simple_tags(raw);
    (speaker, stripped)
}

fn strip_simple_tags(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_tag = false;
    for ch in raw.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

fn normalize_cue_text(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn dedupe_rolling_cues(cues: Vec<TranscriptCue>) -> Vec<TranscriptCue> {
    let mut out: Vec<TranscriptCue> = Vec::with_capacity(cues.len());
    for cue in cues {
        if let Some(prev) = out.last_mut() {
            if prev.text == cue.text && prev.speaker == cue.speaker {
                if cue.end_seconds.is_some() {
                    prev.end_seconds = cue.end_seconds;
                }
                continue;
            }
        }
        out.push(cue);
    }
    out
}

/// Return true if the payload looks like a Podcast RSS feed with
/// `<podcast:transcript>` or audio/video enclosures + iTunes/Podcast tags.
pub fn is_podcast_rss(raw: &str, content_type: Option<&str>) -> bool {
    let head: String = raw.chars().take(16_384).collect();
    let lower = head.to_ascii_lowercase();
    let ct = content_type.unwrap_or_default().to_ascii_lowercase();
    let looks_xml = lower.contains("<rss")
        || lower.contains("<feed")
        || ct.contains("rss+xml")
        || ct.contains("atom+xml")
        || ct.contains("xml");
    if !looks_xml {
        return false;
    }
    lower.contains("<podcast:transcript")
        || lower.contains("podcast:chapters")
        || (lower.contains("<enclosure")
            && (lower.contains("audio/") || lower.contains("video/") || lower.contains("itunes:")))
}

/// Parse a Podcast RSS feed, extracting episodes, `<podcast:transcript>` links,
/// chapters, and show notes without fetching media enclosures.
pub fn parse_podcast_rss(xml: &str, feed_url: Option<&str>) -> Result<PodcastFeed, String> {
    let channel_body = extract_first_tag_inner(xml, "channel").unwrap_or(xml);
    let first_item_pos = find_tag_start(channel_body, "item").unwrap_or(channel_body.len());
    let channel_head = &channel_body[..first_item_pos];

    let title =
        extract_first_tag_text(channel_head, "title").unwrap_or_else(|| "Podcast Feed".to_owned());
    let link = extract_first_tag_text(channel_head, "link");
    let description = extract_first_tag_text(channel_head, "description");
    let language = extract_first_tag_text(channel_head, "language");
    let author = extract_first_tag_text(channel_head, "itunes:author")
        .or_else(|| extract_first_tag_text(channel_head, "author"));

    let mut episodes = Vec::new();
    for (idx, item_xml) in extract_all_tag_inners(channel_body, "item")
        .into_iter()
        .enumerate()
    {
        let ep_title = extract_first_tag_text(item_xml, "title")
            .unwrap_or_else(|| format!("Episode {}", idx + 1));
        let guid = extract_first_tag_text(item_xml, "guid");
        let ep_link = extract_first_tag_text(item_xml, "link");
        let pub_date = extract_first_tag_text(item_xml, "pubDate");
        let duration_seconds =
            extract_first_tag_text(item_xml, "itunes:duration").and_then(|d| parse_timestamp(&d));

        let (enclosure_url, enclosure_type) = extract_tag_attrs(item_xml, "enclosure")
            .into_iter()
            .next()
            .map(|attrs| {
                (
                    xml_attr(&attrs, "url").map(|u| resolve_url(&u, feed_url)),
                    xml_attr(&attrs, "type"),
                )
            })
            .unwrap_or((None, None));

        let raw_notes = extract_first_tag_inner(item_xml, "content:encoded")
            .or_else(|| extract_first_tag_inner(item_xml, "description"))
            .map(strip_cdata)
            .unwrap_or_default();
        let show_notes = clean_show_notes(&raw_notes);
        let links = extract_urls_from_text(&show_notes);

        let transcripts: Vec<PodcastTranscriptLink> =
            extract_tag_attrs(item_xml, "podcast:transcript")
                .into_iter()
                .filter_map(|attrs| {
                    let url = xml_attr(&attrs, "url")?;
                    Some(PodcastTranscriptLink {
                        url: resolve_url(&url, feed_url),
                        mime_type: xml_attr(&attrs, "type"),
                        language: xml_attr(&attrs, "language"),
                        rel: xml_attr(&attrs, "rel"),
                    })
                })
                .collect();

        let chapters_url = extract_tag_attrs(item_xml, "podcast:chapters")
            .into_iter()
            .find_map(|attrs| xml_attr(&attrs, "url").map(|u| resolve_url(&u, feed_url)));

        let mut chapters = extract_podlove_chapters(item_xml);
        if chapters.is_empty() {
            chapters = parse_chapters_from_text(&show_notes);
        }

        episodes.push(PodcastEpisode {
            index: idx + 1,
            title: ep_title,
            guid,
            link: ep_link,
            pub_date,
            duration_seconds,
            enclosure_url,
            enclosure_type,
            show_notes,
            links,
            transcripts,
            chapters_url,
            chapters,
        });
    }

    if episodes.is_empty() {
        return Err("Podcast RSS feed contains no <item> episodes".to_owned());
    }

    Ok(PodcastFeed {
        title,
        link,
        description,
        language,
        author,
        episodes,
    })
}

/// Select an episode from a Podcast feed by 1-based index or case-insensitive title substring.
pub fn select_podcast_episode<'a>(
    feed: &'a PodcastFeed,
    selector: Option<&str>,
) -> Option<&'a PodcastEpisode> {
    let Some(sel) = selector.map(str::trim).filter(|s| !s.is_empty()) else {
        return feed.episodes.first();
    };
    if let Ok(idx) = sel.parse::<usize>() {
        if idx >= 1 && idx <= feed.episodes.len() {
            return Some(&feed.episodes[idx - 1]);
        }
    }
    let needle = sel.to_ascii_lowercase();
    feed.episodes
        .iter()
        .find(|ep| ep.title.to_ascii_lowercase().contains(&needle))
}

/// Select the best `<podcast:transcript>` track matching preferred languages and
/// prioritizing structured formats (JSON > VTT > SRT > plain text).
pub fn select_podcast_transcript<'a>(
    tracks: &'a [PodcastTranscriptLink],
    preferred_langs: &[String],
) -> Option<&'a PodcastTranscriptLink> {
    if tracks.is_empty() {
        return None;
    }
    let score_format = |t: &PodcastTranscriptLink| -> u8 {
        let mt = t.mime_type.as_deref().unwrap_or("").to_ascii_lowercase();
        let url_lower = t.url.to_ascii_lowercase();
        if mt.contains("json") || url_lower.ends_with(".json") {
            4
        } else if mt.contains("vtt") || url_lower.ends_with(".vtt") {
            3
        } else if mt.contains("srt") || mt.contains("subrip") || url_lower.ends_with(".srt") {
            2
        } else if mt.contains("text/plain") || url_lower.ends_with(".txt") {
            1
        } else {
            0
        }
    };

    for raw_lang in preferred_langs {
        let wanted = raw_lang.trim().to_ascii_lowercase();
        if wanted.is_empty() {
            continue;
        }
        if let Some(best) = tracks
            .iter()
            .filter(|t| {
                t.language
                    .as_deref()
                    .is_some_and(|l| lang_matches_prefix(l, &wanted))
            })
            .max_by_key(|t| score_format(t))
        {
            return Some(best);
        }
    }

    tracks.iter().max_by_key(|t| score_format(t))
}

/// Parse Podcasting 2.0 JSON chapters (`application/json+chapters`).
pub fn parse_podcast_chapters_json(raw: &str) -> Result<Vec<MediaChapter>, String> {
    let val: Value =
        serde_json::from_str(raw).map_err(|e| format!("invalid podcast chapters JSON: {e}"))?;
    let items = val
        .get("chapters")
        .and_then(Value::as_array)
        .ok_or_else(|| "podcast chapters JSON missing 'chapters' array".to_owned())?;
    let mut chapters = Vec::new();
    for item in items {
        let Some(title) = item.get("title").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if title.is_empty() {
            continue;
        }
        let Some(start) = item
            .get("startTime")
            .and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(parse_timestamp)))
        else {
            continue;
        };
        chapters.push(MediaChapter {
            start_seconds: start,
            end_seconds: None,
            title: title.to_owned(),
        });
    }
    Ok(normalize_chapters(chapters))
}

fn extract_podlove_chapters(item_xml: &str) -> Vec<MediaChapter> {
    let mut chapters = Vec::new();
    for attrs in extract_tag_attrs(item_xml, "psc:chapter") {
        let Some(start) = xml_attr(&attrs, "start").and_then(|s| parse_timestamp(&s)) else {
            continue;
        };
        let Some(title) = xml_attr(&attrs, "title")
            .map(|t| decode_html_entities(&t).trim().to_owned())
            .filter(|t| !t.is_empty())
        else {
            continue;
        };
        chapters.push(MediaChapter {
            start_seconds: start,
            end_seconds: None,
            title,
        });
    }
    normalize_chapters(chapters)
}

fn clean_show_notes(raw: &str) -> String {
    let decoded = decode_html_entities(raw);
    let with_breaks = decoded
        .replace("<br/>", "\n")
        .replace("<br />", "\n")
        .replace("<br>", "\n")
        .replace("</p>", "\n\n")
        .replace("</li>", "\n");
    let stripped = strip_simple_tags(&with_breaks);
    let lines: Vec<String> = stripped
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
    let mut out = String::new();
    let mut prev_blank = false;
    for line in lines {
        if line.is_empty() {
            if !prev_blank && !out.is_empty() {
                out.push('\n');
                prev_blank = true;
            }
        } else {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&line);
            prev_blank = false;
        }
    }
    out.trim().to_owned()
}

impl MediaTranscript {
    /// Render the transcript as chapter-headed Markdown ready for `--outline`,
    /// `--section`, `--query`, and token-budget controls.
    pub fn render_markdown(&self) -> String {
        let mut md = String::new();
        md.push_str("# ");
        md.push_str(&self.title);
        md.push('\n');

        let mut meta_parts = Vec::new();
        if let Some(ch) = &self.channel {
            meta_parts.push(format!("Channel: {ch}"));
        }
        if let Some(dur) = self.duration_seconds {
            meta_parts.push(format!("Duration: {}", format_timestamp(dur)));
        }
        if let Some(lang) = &self.language {
            let kind_suffix = self
                .caption_kind
                .map(|k| format!(" ({})", k.as_str()))
                .unwrap_or_default();
            meta_parts.push(format!("Language: {lang}{kind_suffix}"));
        }
        if let Some(fmt) = self.transcript_format {
            meta_parts.push(format!("Format: {}", fmt.as_str()));
        }
        if !meta_parts.is_empty() {
            md.push('\n');
            md.push_str(&meta_parts.join(" | "));
            md.push('\n');
        }

        if !self.chapters.is_empty() {
            let first_start = self.chapters[0].start_seconds;
            if first_start > 1.0 {
                let intro_cues: Vec<&TranscriptCue> = self
                    .cues
                    .iter()
                    .filter(|c| c.start_seconds < first_start)
                    .collect();
                if !intro_cues.is_empty() {
                    md.push_str("\n## [00:00] Introduction\n\n");
                    md.push_str(&render_cue_paragraphs(&intro_cues));
                    md.push('\n');
                }
            }

            for (i, ch) in self.chapters.iter().enumerate() {
                let end_bound = self
                    .chapters
                    .get(i + 1)
                    .map(|next| next.start_seconds)
                    .unwrap_or(f64::INFINITY);
                md.push_str(&format!(
                    "\n## [{}] {}\n\n",
                    format_timestamp(ch.start_seconds),
                    ch.title
                ));
                let chapter_cues: Vec<&TranscriptCue> = self
                    .cues
                    .iter()
                    .filter(|c| c.start_seconds >= ch.start_seconds && c.start_seconds < end_bound)
                    .collect();
                if chapter_cues.is_empty() {
                    md.push_str("(No transcript cues in this chapter.)\n");
                } else {
                    md.push_str(&render_cue_paragraphs(&chapter_cues));
                    md.push('\n');
                }
            }
        } else if !self.cues.is_empty() {
            md.push_str("\n## Transcript\n\n");
            let all_cues: Vec<&TranscriptCue> = self.cues.iter().collect();
            md.push_str(&render_cue_paragraphs(&all_cues));
            md.push('\n');
        }

        if let Some(notes) = &self.show_notes {
            if !notes.trim().is_empty() {
                md.push_str("\n## Show Notes\n\n");
                md.push_str(notes.trim());
                md.push('\n');
            }
        }

        if !self.links.is_empty() {
            let heading = match self.kind {
                MediaKind::Youtube => "Description Links",
                MediaKind::Podcast => "Show Notes Links",
                MediaKind::Subtitles => "Links",
            };
            md.push_str(&format!("\n## {heading}\n\n"));
            for link in &self.links {
                if let Some(label) = &link.label {
                    md.push_str(&format!("- [{label}]({})\n", link.url));
                } else {
                    md.push_str(&format!("- {}\n", link.url));
                }
            }
        }

        md
    }

    /// Convert into the standard [`ExtractedPage`] shape used across CLI/pipeline stages.
    pub fn to_extracted_page(&self, options: ExtractOptions<'_>) -> ExtractedPage {
        let markdown = self.render_markdown();
        let sections = crate::outline::parse_markdown_sections(&markdown);
        let headings: Vec<String> = sections.into_iter().map(|s| s.title).collect();
        let raw_paragraphs: Vec<String> = markdown
            .split("\n\n")
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with('#'))
            .map(str::to_owned)
            .collect();
        let paragraphs = rank::rank_paragraphs(&raw_paragraphs, options.query.unwrap_or_default());
        let chars = markdown.chars().filter(|c| !c.is_whitespace()).count();
        let stats = build_stats(chars, chars, false);

        let metadata = Metadata {
            title: Some(self.title.clone()),
            description: self.show_notes.clone(),
            author: self.channel.clone(),
            canonical_url: Some(self.source_url.clone()),
            language: self.language.clone(),
            published_at: self.publish_date.clone(),
            ..Metadata::default()
        };

        ExtractedPage {
            metadata,
            html: String::new(),
            text: markdown.clone(),
            markdown,
            headings,
            paragraphs,
            stats,
            structured: None,
        }
    }
}

fn render_cue_paragraphs(cues: &[&TranscriptCue]) -> String {
    let mut paragraphs = Vec::new();
    let mut current = String::new();
    let mut current_speaker: Option<&str> = None;
    let mut count_in_para = 0usize;

    for cue in cues {
        let speaker_changed = cue.speaker.as_deref() != current_speaker && !current.is_empty();
        let too_long = count_in_para >= 4 || current.chars().count() >= 320;
        if speaker_changed || too_long {
            paragraphs.push(std::mem::take(&mut current));
            count_in_para = 0;
        }
        if current.is_empty() {
            current_speaker = cue.speaker.as_deref();
            current.push_str(&format!("[{}] ", format_timestamp(cue.start_seconds)));
            if let Some(sp) = current_speaker {
                current.push_str(&format!("**{sp}**: "));
            }
        } else {
            current.push(' ');
        }
        current.push_str(&cue.text);
        count_in_para += 1;
    }
    if !current.is_empty() {
        paragraphs.push(current);
    }
    paragraphs.join("\n\n")
}

// ---------------------------------------------------------------------------
// Minimal deterministic XML & HTML entity helpers (zero external deps)
// ---------------------------------------------------------------------------

fn resolve_url(raw: &str, base: Option<&str>) -> String {
    let decoded = decode_html_entities(raw).trim().to_owned();
    if let Ok(abs) = Url::parse(&decoded) {
        return abs.into();
    }
    if let Some(b) = base.and_then(|u| Url::parse(u).ok()) {
        if let Ok(joined) = b.join(&decoded) {
            return joined.into();
        }
    }
    decoded
}

fn find_tag_start(xml: &str, tag: &str) -> Option<usize> {
    let needle = format!("<{tag}");
    let mut search = 0;
    while let Some(pos) = xml[search..].find(&needle) {
        let idx = search + pos;
        let next_byte = xml.as_bytes().get(idx + needle.len()).copied();
        if matches!(
            next_byte,
            Some(b'>') | Some(b' ') | Some(b'\t') | Some(b'\r') | Some(b'\n') | Some(b'/')
        ) {
            return Some(idx);
        }
        search = idx + needle.len();
    }
    None
}

fn extract_first_tag_inner<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let start = find_tag_start(xml, tag)?;
    let open_end = xml[start..].find('>')? + start;
    if xml.as_bytes().get(open_end.saturating_sub(1)) == Some(&b'/') {
        return Some("");
    }
    let close_pat = format!("</{tag}>");
    let close_pos = xml[open_end + 1..].find(&close_pat)? + open_end + 1;
    Some(&xml[open_end + 1..close_pos])
}

fn extract_first_tag_text(xml: &str, tag: &str) -> Option<String> {
    let inner = extract_first_tag_inner(xml, tag)?;
    let cleaned = decode_html_entities(&strip_cdata(inner)).trim().to_owned();
    (!cleaned.is_empty()).then_some(cleaned)
}

fn extract_all_tag_inners<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut rest = xml;
    let close_pat = format!("</{tag}>");
    while let Some(start) = find_tag_start(rest, tag) {
        let Some(rel_open_end) = rest[start..].find('>') else {
            break;
        };
        let open_end = start + rel_open_end;
        if rest.as_bytes().get(open_end.saturating_sub(1)) == Some(&b'/') {
            rest = &rest[open_end + 1..];
            continue;
        }
        let Some(rel_close) = rest[open_end + 1..].find(&close_pat) else {
            break;
        };
        let close_pos = open_end + 1 + rel_close;
        out.push(&rest[open_end + 1..close_pos]);
        rest = &rest[close_pos + close_pat.len()..];
    }
    out
}

fn extract_tag_attrs(xml: &str, tag: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = find_tag_start(rest, tag) {
        let Some(rel_end) = rest[start..].find('>') else {
            break;
        };
        let tag_slice = &rest[start + 1 + tag.len()..start + rel_end];
        out.push(tag_slice.trim_end_matches('/').to_owned());
        rest = &rest[start + rel_end + 1..];
    }
    out
}

fn xml_attr(attrs: &str, name: &str) -> Option<String> {
    let bytes = attrs.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' {
            i += 1;
        }
        let key = &attrs[key_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            continue;
        }
        i += 1; // skip '='
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let val = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            i += 1;
            let val_start = i;
            while i < bytes.len() && bytes[i] != quote {
                i += 1;
            }
            let v = &attrs[val_start..i];
            if i < bytes.len() {
                i += 1;
            }
            v
        } else {
            let val_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            &attrs[val_start..i]
        };
        if key.eq_ignore_ascii_case(name) {
            return Some(decode_html_entities(val));
        }
    }
    None
}

fn strip_cdata(s: &str) -> String {
    let trimmed = s.trim();
    if let Some(inner) = trimmed
        .strip_prefix("<![CDATA[")
        .and_then(|r| r.strip_suffix("]]>"))
    {
        inner.to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';') {
            if semi <= 12 {
                let entity = &after[..semi];
                let decoded = match entity {
                    "amp" => Some("&".to_owned()),
                    "lt" => Some("<".to_owned()),
                    "gt" => Some(">".to_owned()),
                    "quot" => Some("\"".to_owned()),
                    "apos" | "#39" | "#x27" => Some("'".to_owned()),
                    "nbsp" => Some(" ".to_owned()),
                    _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                        u32::from_str_radix(&entity[2..], 16)
                            .ok()
                            .and_then(char::from_u32)
                            .map(|c| c.to_string())
                    }
                    _ if entity.starts_with('#') => entity[1..]
                        .parse::<u32>()
                        .ok()
                        .and_then(char::from_u32)
                        .map(|c| c.to_string()),
                    _ => None,
                };
                if let Some(ch) = decoded {
                    out.push_str(&ch);
                    rest = &after[semi + 1..];
                    continue;
                }
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_youtube_video_ids_from_all_url_shapes() {
        assert_eq!(
            extract_youtube_video_id("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=42s"),
            Some("dQw4w9WgXcQ".to_owned())
        );
        assert_eq!(
            extract_youtube_video_id("https://youtu.be/dQw4w9WgXcQ?si=abc"),
            Some("dQw4w9WgXcQ".to_owned())
        );
        assert_eq!(
            extract_youtube_video_id("https://www.youtube.com/shorts/abcDEF12345"),
            Some("abcDEF12345".to_owned())
        );
        assert_eq!(
            extract_youtube_video_id("https://m.youtube.com/live/xyz_987-654"),
            Some("xyz_987-654".to_owned())
        );
        assert_eq!(
            extract_youtube_video_id("https://example.com/watch?v=dQw4w9WgXcQ"),
            None
        );
    }

    #[test]
    fn parses_youtube_watch_html_and_prioritizes_manual_captions() {
        let html = r#"<!doctype html><html><head><title>Rust Async</title></head><body>
        <script>var ytInitialPlayerResponse = {
          "videoDetails": {
            "videoId": "abc123XYZ90",
            "title": "Tokio Internals Deep Dive",
            "author": "Systems Conf",
            "channelId": "UC123",
            "lengthSeconds": "1845",
            "shortDescription": "Talk slides and repo.\n\n0:00 Intro\n05:30 Work Stealing Queue\n18:10 Benchmarks\n\nSlides: https://example.org/slides.pdf\nRepo: https://github.com/example/tokio-talk."
          },
          "microformat": {
            "playerMicroformatRenderer": {
              "publishDate": "2026-10-12"
            }
          },
          "captions": {
            "playerCaptionsTracklistRenderer": {
              "captionTracks": [
                {
                  "baseUrl": "https://www.youtube.com/api/timedtext?v=abc123XYZ90&lang=en&kind=asr",
                  "name": {"simpleText": "English (auto-generated)"},
                  "vssId": "a.en",
                  "languageCode": "en",
                  "kind": "asr"
                },
                {
                  "baseUrl": "https://www.youtube.com/api/timedtext?v=abc123XYZ90&lang=en",
                  "name": {"simpleText": "English"},
                  "vssId": ".en",
                  "languageCode": "en"
                },
                {
                  "baseUrl": "https://www.youtube.com/api/timedtext?v=abc123XYZ90&lang=ja",
                  "name": {"runs": [{"text": "日本語"}]},
                  "vssId": ".ja",
                  "languageCode": "ja"
                }
              ]
            }
          }
        };</script></body></html>"#;

        let info =
            parse_youtube_watch_html(html, Some("https://www.youtube.com/watch?v=abc123XYZ90"))
                .expect("parse watch html");
        assert_eq!(info.video_id, "abc123XYZ90");
        assert_eq!(info.title, "Tokio Internals Deep Dive");
        assert_eq!(info.channel.as_deref(), Some("Systems Conf"));
        assert_eq!(info.duration_seconds, Some(1845.0));
        assert_eq!(info.publish_date.as_deref(), Some("2026-10-12"));
        assert_eq!(info.chapters.len(), 3);
        assert_eq!(info.chapters[1].title, "Work Stealing Queue");
        assert_eq!(info.chapters[1].start_seconds, 330.0);
        assert_eq!(info.links.len(), 2);
        assert_eq!(info.links[0].url, "https://example.org/slides.pdf");
        assert_eq!(info.links[0].label.as_deref(), Some("Slides"));
        assert_eq!(info.links[1].url, "https://github.com/example/tokio-talk");

        // Manual English must beat auto-generated English even though ASR is listed first.
        let picked_en =
            select_caption_track(&info.caption_tracks, &["en".to_owned()], false).unwrap();
        assert_eq!(picked_en.kind, CaptionKind::Manual);
        assert_eq!(picked_en.language, "en");

        // Language preference picks Japanese manual track.
        let picked_ja = select_caption_track(
            &info.caption_tracks,
            &["ja".to_owned(), "en".to_owned()],
            false,
        )
        .unwrap();
        assert_eq!(picked_ja.language, "ja");
        assert_eq!(picked_ja.kind, CaptionKind::Manual);
    }

    #[test]
    fn parses_json3_vtt_srt_and_podcast_json_transcripts() {
        let json3 = r#"{"events":[
            {"tStartMs":1000,"dDurationMs":2500,"segs":[{"utf8":"Hello "},{"utf8":"world &amp; Rust."}]},
            {"tStartMs":4000,"dDurationMs":3000,"segs":[{"utf8":"\n"}]}
        ]}"#;
        let (fmt, cues) = parse_transcript(json3, None, Some("application/json")).unwrap();
        assert_eq!(fmt, TranscriptFormat::Json3);
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].text, "Hello world & Rust.");
        assert_eq!(cues[0].start_seconds, 1.0);

        let vtt = "WEBVTT\n\nNOTE ignore me\n\n00:00:01.000 --> 00:00:04.500 align:start\n<v Alice>Welcome to the <b>talk</b>.\n\n00:05:30.000 --> 00:05:35.000\n<c>Work stealing queues scale across cores.</c>\n";
        let (fmt, cues) = parse_transcript(vtt, None, Some("text/vtt")).unwrap();
        assert_eq!(fmt, TranscriptFormat::WebVtt);
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].speaker.as_deref(), Some("Alice"));
        assert_eq!(cues[0].text, "Welcome to the talk.");
        assert_eq!(cues[1].start_seconds, 330.0);

        let srt = "1\n00:00:02,000 --> 00:00:05,000\nFirst <i>subtitle</i> line.\n\n2\n00:01:02,500 --> 00:01:06,000\nSecond line.\n";
        let (fmt, cues) = parse_transcript(srt, None, Some("application/x-subrip")).unwrap();
        assert_eq!(fmt, TranscriptFormat::Srt);
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].text, "First subtitle line.");
        assert_eq!(cues[1].start_seconds, 62.5);

        let pod_json = r#"{"version":"1.0.0","segments":[
            {"speaker":"Host","startTime":12.0,"endTime":18.5,"body":"Let us discuss zero-copy HTTP parsing."}
        ]}"#;
        let (fmt, cues) = parse_transcript(pod_json, None, Some("application/json")).unwrap();
        assert_eq!(fmt, TranscriptFormat::PodcastJson);
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].speaker.as_deref(), Some("Host"));
        assert_eq!(cues[0].text, "Let us discuss zero-copy HTTP parsing.");
    }

    #[test]
    fn parses_podcast_rss_and_renders_chaptered_markdown_for_outline_and_query() {
        let rss = r#"<?xml version="1.0" encoding="UTF-8"?>
        <rss version="2.0" xmlns:podcast="https://podcastindex.org/namespace/1.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd" xmlns:psc="http://podlove.org/simple-chapters">
          <channel>
            <title>Systems Radio</title>
            <language>en</language>
            <itunes:author>Jane Engineer</itunes:author>
            <item>
              <title>Episode 42: QUIC &amp; HTTP/3</title>
              <pubDate>Mon, 01 Dec 2026 10:00:00 GMT</pubDate>
              <itunes:duration>00:32:10</itunes:duration>
              <enclosure url="https://cdn.example/ep42.mp3" type="audio/mpeg" length="42000000" />
              <description><![CDATA[<p>Deep dive into QUIC congestion control.</p><p>RFC: https://datatracker.ietf.org/doc/html/rfc9000</p>]]></description>
              <podcast:transcript url="/transcripts/ep42.srt" type="application/srt" language="en" />
              <podcast:transcript url="/transcripts/ep42.json" type="application/json" language="en" />
              <psc:chapters>
                <psc:chapter start="00:00:00" title="Intro" />
                <psc:chapter start="00:05:00" title="QUIC Handshake" />
              </psc:chapters>
            </item>
          </channel>
        </rss>"#;

        assert!(is_podcast_rss(rss, Some("application/rss+xml")));
        let feed = parse_podcast_rss(rss, Some("https://pod.example/feed.xml")).unwrap();
        assert_eq!(feed.title, "Systems Radio");
        assert_eq!(feed.episodes.len(), 1);
        let ep = &feed.episodes[0];
        assert_eq!(ep.title, "Episode 42: QUIC & HTTP/3");
        assert_eq!(ep.chapters.len(), 2);
        assert_eq!(ep.transcripts.len(), 2);
        // JSON transcript is preferred over SRT when both match English.
        let chosen = select_podcast_transcript(&ep.transcripts, &["en".to_owned()]).unwrap();
        assert_eq!(chosen.url, "https://pod.example/transcripts/ep42.json");

        let transcript = MediaTranscript {
            kind: MediaKind::Podcast,
            source_url: "https://pod.example/feed.xml".to_owned(),
            title: ep.title.clone(),
            channel: Some(feed.title.clone()),
            video_id: None,
            episode_title: Some(ep.title.clone()),
            duration_seconds: ep.duration_seconds,
            publish_date: ep.pub_date.clone(),
            language: Some("en".to_owned()),
            caption_kind: Some(CaptionKind::Manual),
            transcript_format: Some(TranscriptFormat::PodcastJson),
            transcript_url: Some(chosen.url.clone()),
            chapters: ep.chapters.clone(),
            cues: vec![
                TranscriptCue {
                    start_seconds: 5.0,
                    end_seconds: Some(12.0),
                    speaker: Some("Host".to_owned()),
                    text: "Welcome back to Systems Radio.".to_owned(),
                },
                TranscriptCue {
                    start_seconds: 310.0,
                    end_seconds: Some(325.0),
                    speaker: Some("Guest".to_owned()),
                    text: "QUIC merges TLS 1.3 into the transport handshake for 1-RTT setup."
                        .to_owned(),
                },
            ],
            show_notes: Some(ep.show_notes.clone()),
            links: ep.links.clone(),
            available_tracks: Vec::new(),
        };

        let md = transcript.render_markdown();
        assert!(md.contains("## [00:00] Intro"));
        assert!(md.contains("## [05:00] QUIC Handshake"));
        assert!(md.contains("## Show Notes"));
        assert!(md.contains("https://datatracker.ietf.org/doc/html/rfc9000"));

        // Verify compatibility with outline & query pipeline.
        let outline = crate::outline::extract_outline(&md);
        assert!(outline
            .sections
            .iter()
            .any(|s| s.title.contains("QUIC Handshake")));
        let filtered = crate::outline::filter_markdown_by_query(&md, "QUIC handshake 1-RTT");
        assert!(filtered.markdown.contains("1-RTT setup"));
    }
}
