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

use crate::network::{OutputFormat, RequestOptions};
use crate::output_controls::OutputControlArgs;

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
    #[command(flatten)]
    pub output_controls: OutputControlArgs,
}

fn media_error(kind: &str, message: &str, hint: &str) -> String {
    json!({
        "schema_version": 1,
        "error": {
            "kind": kind,
            "message": message,
            "hint": hint,
        }
    })
    .to_string()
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
        .or_else(|| {
            std::env::var(YOUTUBE_BASE_URL_ENV)
                .ok()
                .map(|s| s.trim().trim_end_matches('/').to_owned())
                .filter(|s| !s.is_empty())
        })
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

fn response_header<'a>(resp: &'a HttpResponse, name: &str) -> Option<&'a str> {
    resp.headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn decode_response_text(resp: &HttpResponse) -> String {
    let (decoded, _) =
        rustscrapling_http::decode_body_owned(&resp.headers, resp.body.clone(), &resp.final_url);
    decoded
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
        media_error(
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
    let prefix = String::from_utf8_lossy(&resp.body[..resp.body.len().min(16_384)]);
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
    let base_override = resolve_youtube_base_override(youtube_base_override);
    let parsed_input = Url::parse(original_url).ok();
    let video_id = extract_youtube_video_id(original_url)
        .or_else(|| parsed_input.as_ref().and_then(extract_youtube_video_id_any_host))
        .ok_or_else(|| {
            media_error(
                "invalid_request",
                &format!("Could not extract YouTube video ID from '{original_url}'"),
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
        return Err(media_error(
            "http_status",
            &format!("YouTube watch page returned HTTP {}", watch_resp.status),
            "Verify the video URL is public and reachable",
        ));
    }

    let info = parse_youtube_watch_html(&watch_html, Some(&watch_resp.final_url)).map_err(|e| {
        media_error(
            "parse",
            &e,
            "Ensure the URL points to a public YouTube watch page",
        )
    })?;

    let selected = select_caption_track(&info.caption_tracks, preferred_langs, prefer_auto);
    let mut cues = Vec::new();
    let mut transcript_format = None;
    let mut transcript_url = None;
    let mut language = None;
    let mut caption_kind = None;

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
            if let Ok((resp, body)) =
                http_get_text(client, &candidate_url, accept_lang.as_deref()).await
            {
                if (200..300).contains(&resp.status) && !body.trim().is_empty() {
                    let ct = response_header(&resp, "content-type");
                    if let Ok((fmt, parsed_cues)) = parse_transcript(&body, None, ct)
                        .or_else(|_| parse_transcript(&body, hint, ct))
                    {
                        if !parsed_cues.is_empty() {
                            cues = parsed_cues;
                            transcript_format = Some(fmt);
                            transcript_url = Some(candidate_url);
                            break;
                        }
                    }
                }
            }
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
    let ct = response_header(resp, "content-type").map(str::to_owned);
    let body = decode_response_text(resp);
    let accept_lang = if preferred_langs.is_empty() {
        None
    } else {
        Some(preferred_langs.join(","))
    };

    if is_podcast_rss(&body, ct.as_deref()) {
        let feed = parse_podcast_rss(&body, Some(&resp.final_url))
            .map_err(|e| media_error("parse", &e, "Verify the Podcast RSS XML is valid"))?;
        let ep = select_podcast_episode(&feed, episode_selector).ok_or_else(|| {
            media_error(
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

        if let Some(tr_link) = select_podcast_transcript(&ep.transcripts, preferred_langs) {
            if tr_link.language.is_some() {
                language = tr_link.language.clone();
            }
            if let Ok((tr_resp, tr_body)) =
                http_get_text(client, &tr_link.url, accept_lang.as_deref()).await
            {
                if (200..300).contains(&tr_resp.status) {
                    let tr_ct =
                        response_header(&tr_resp, "content-type").or(tr_link.mime_type.as_deref());
                    if let Ok((fmt, parsed_cues)) = parse_transcript(&tr_body, None, tr_ct) {
                        cues = parsed_cues;
                        transcript_format = Some(fmt);
                        transcript_url = Some(tr_link.url.clone());
                    }
                }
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
        media_error(
            "parse",
            &e,
            "Provide a valid WebVTT, SRT, or JSON transcript",
        )
    })?;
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
        return Err(media_error(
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
        media_error(
            err.kind.as_str(),
            &err.message,
            "Check network/proxy/TLS settings",
        )
    })?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| media_error("transport", &e.to_string(), "Check async runtime"))?;

    let (document, page) = rt.block_on(async {
        let parsed_url = Url::parse(&args.url).ok();
        let is_yt = is_youtube_target(&args.url)
            || (base_override.is_some()
                && parsed_url
                    .as_ref()
                    .and_then(extract_youtube_video_id_any_host)
                    .is_some());

        if is_yt {
            fetch_youtube_document(
                &client,
                &args.url,
                &preferred_langs,
                args.prefer_auto,
                base_override.as_deref(),
                args.query.as_deref(),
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
                return Err(media_error(
                    "http_status",
                    &format!("Media source returned HTTP {}", resp.status),
                    "Verify the URL is reachable",
                ));
            }
            // If a mock server serves a YouTube watch page at a non-youtube host.
            let body_preview = decode_response_text(&resp);
            if body_preview.contains("ytInitialPlayerResponse") {
                return fetch_youtube_document(
                    &client,
                    &args.url,
                    &preferred_langs,
                    args.prefer_auto,
                    base_override.as_deref(),
                    args.query.as_deref(),
                )
                .await;
            }
            extract_media_from_response(
                &client,
                &resp,
                args.episode.as_deref(),
                &preferred_langs,
                args.query.as_deref(),
            )
            .await
        }
    })?;

    let req_opts = RequestOptions {
        format: args.format,
        out: args.out,
        max_chars: args.max_chars,
        query: args.query,
        impersonate: None,
        proxy: args.proxy,
        retries: 0,
        timeout: args.timeout,
        http3: false,
        no_redirects: false,
        direct: args.direct,
        ca_bundle: args.ca_bundle,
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
        accept_language: args.lang,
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
        output_controls: args.output_controls,
    };

    crate::network::emit_output(document, &req_opts, Some(&page), None)
}
