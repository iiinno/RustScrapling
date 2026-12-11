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

use std::path::PathBuf;
use std::time::Duration;

use clap::Args;
use rustscrapling_extract::media::{
    build_timedtext_url, extract_youtube_video_id, extract_youtube_video_id_any_host,
    is_podcast_rss, is_youtube_host, parse_podcast_chapters_json, parse_podcast_rss,
    parse_transcript, parse_youtube_watch_html, select_caption_track, select_podcast_episode,
    select_podcast_transcript, CaptionKind, MediaKind, MediaTranscript, TranscriptFormat,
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
    )
    .await
}

async fn fetch_youtube_document_inner(
    client: &HttpClient,
    original_url: &str,
    preferred_langs: &[String],
    prefer_auto: bool,
    youtube_base_override: Option<&str>,
    query: Option<&str>,
    allow_empty: bool,
) -> Result<(Value, ExtractedPage), String> {
    let base_override = resolve_youtube_base_override(youtube_base_override);
    let parsed_input = Url::parse(original_url).ok();
    let video_id = extract_youtube_video_id(original_url)
        .or_else(|| parsed_input.as_ref().and_then(extract_youtube_video_id_any_host))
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

    let accept_lang = if preferred_langs.is_empty() {
        None
    } else {
        Some(preferred_langs.join(","))
    };
    let (watch_resp, watch_html) =
        http_get_text(client, &watch_url, accept_lang.as_deref()).await?;
    if !(200..300).contains(&watch_resp.status) {
        return Err(media_http_status_error(
            watch_resp.status,
            "YouTube watch page",
            "Verify the video URL is public and reachable",
        ));
    }

    let info = parse_youtube_watch_html(&watch_html, Some(&watch_resp.final_url)).map_err(|e| {
        typed_error(
            "parse",
            e,
            "Ensure the URL points to a public YouTube watch page",
        )
    })?;

    let selected = select_caption_track(&info.caption_tracks, preferred_langs, prefer_auto);
    let mut cues = Vec::new();
    let mut transcript_format = None;
    let mut transcript_url = None;
    let mut language = None;
    let mut caption_kind = None;
    let mut last_track_error: Option<String> = None;

    if let Some(track) = selected {
        language = Some(track.language.clone());
        caption_kind = Some(track.kind);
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
            (rewritten_base.clone(), None),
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
                            last_track_error = None;
                            break;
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
        watch_resp.status,
        original_url,
        query,
    ))
}

/// Upgrade a fetched Podcast RSS or WebVTT/SRT HTTP response into a structured
/// media transcript document (fetching `<podcast:transcript>` and optional
/// `<podcast:chapters>` over HTTP without touching audio/video enclosures).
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
) -> Result<(Value, ExtractedPage), String> {
    let ct = response_header(resp, "content-type").map(str::to_owned);
    let body = decode_response_text(resp);
    let accept_lang = if preferred_langs.is_empty() {
        None
    } else {
        Some(preferred_langs.join(","))
    };

    if is_podcast_rss(&body, ct.as_deref()) {
        let feed = parse_podcast_rss(&body, Some(&resp.final_url))
            .map_err(|e| typed_error("parse", e, "Verify the Podcast RSS XML is valid"))?;
        let ep = select_podcast_episode(&feed, episode_selector).ok_or_else(|| {
            typed_error(
                "invalid_request",
                "Requested podcast episode was not found in feed",
                "Use a 1-based episode index or matching title substring with --episode",
            )
        })?;

        let mut chapters = ep.chapters.clone();
        if chapters.is_empty() {
            if let Some(ch_url) = &ep.chapters_url {
                if let Ok((ch_resp, ch_body)) =
                    http_get_text(client, ch_url, accept_lang.as_deref()).await
                {
                    if (200..300).contains(&ch_resp.status) {
                        if let Ok(parsed_ch) = parse_podcast_chapters_json(&ch_body) {
                            chapters = parsed_ch;
                        }
                    }
                }
            }
        }

        let mut cues = Vec::new();
        let mut transcript_format = None;
        let mut transcript_url = None;
        let mut language = feed.language.clone();
        let mut last_transcript_error: Option<String> = None;

        if let Some(tr_link) = select_podcast_transcript(&ep.transcripts, preferred_langs) {
            if tr_link.language.is_some() {
                language = tr_link.language.clone();
            }
            match http_get_text(client, &tr_link.url, accept_lang.as_deref()).await {
                Ok((tr_resp, tr_body)) => {
                    if !(200..300).contains(&tr_resp.status) {
                        last_transcript_error = Some(media_http_status_error(
                            tr_resp.status,
                            "Podcast transcript URL",
                            "Verify the <podcast:transcript> URL is reachable",
                        ));
                    } else {
                        let tr_ct = response_header(&tr_resp, "content-type")
                            .or(tr_link.mime_type.as_deref());
                        match parse_transcript(&tr_body, None, tr_ct) {
                            Ok((fmt, parsed_cues)) => {
                                cues = parsed_cues;
                                transcript_format = Some(fmt);
                                transcript_url = Some(tr_link.url.clone());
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

    let (fmt, cues) = parse_transcript(&body, None, ct.as_deref()).map_err(|e| {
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
            )
            .await
        } else {
            let accept_lang = if preferred_langs.is_empty() {
                None
            } else {
                Some(preferred_langs.join(","))
            };
            let (resp, _text) = http_get_text(&client, &args.url, accept_lang.as_deref()).await?;
            if !(200..300).contains(&resp.status) {
                return Err(media_http_status_error(
                    resp.status,
                    "Media source",
                    "Verify the URL is reachable",
                ));
            }
            // If a mock server serves a YouTube watch page at a non-youtube host.
            let body_preview = decode_response_text(&resp);
            if body_preview.contains("ytInitialPlayerResponse") {
                return fetch_youtube_document_inner(
                    &client,
                    &args.url,
                    &preferred_langs,
                    args.prefer_auto,
                    base_override.as_deref(),
                    args.query.as_deref(),
                    args.allow_empty,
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
