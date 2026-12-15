//! Deterministic local mock-server integration tests for pure-HTTP media
//! transcript, chapter, and show-notes extraction (Issue #305).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

type Handler = Arc<dyn Fn(&str) -> (u16, Vec<(String, String)>, String) + Send + Sync>;

struct MockServer {
    addr: SocketAddr,
    paths: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
}

impl MockServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&str) -> (u16, Vec<(String, String)>, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback mock server");
        listener
            .set_nonblocking(true)
            .expect("set_nonblocking on mock listener");
        let addr = listener.local_addr().unwrap();
        let paths = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let paths_bg = Arc::clone(&paths);
        let stop_bg = Arc::clone(&stop);
        let handler: Handler = Arc::new(handler);

        std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 8192];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("/")
                            .to_owned();
                        paths_bg.lock().unwrap().push(path.clone());

                        let (status, headers, body) = handler(&path);
                        let reason = match status {
                            200 => "OK",
                            404 => "Not Found",
                            500 => "Internal Server Error",
                            _ => "Status",
                        };
                        let mut resp = format!("HTTP/1.1 {status} {reason}\r\n");
                        let mut has_ct = false;
                        for (k, v) in headers {
                            if k.eq_ignore_ascii_case("content-type") {
                                has_ct = true;
                            }
                            resp.push_str(&format!("{k}: {v}\r\n"));
                        }
                        if !has_ct {
                            resp.push_str("Content-Type: text/plain; charset=utf-8\r\n");
                        }
                        resp.push_str(&format!(
                            "Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        ));
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self { addr, paths, stop }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn recorded_paths(&self) -> Vec<String> {
        self.paths.lock().unwrap().clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn youtube_watch_html() -> String {
    r#"<!doctype html><html><head><title>Tokio Scheduler Internals</title></head><body>
    <script>var ytInitialPlayerResponse = {
      "videoDetails": {
        "videoId": "abc123XYZ90",
        "title": "Tokio Scheduler Internals",
        "author": "Rust Systems Conf",
        "channelId": "UC-systems-conf",
        "lengthSeconds": "1500",
        "shortDescription": "Deep dive into async runtime scheduling.\n\n0:00 Intro\n05:30 Work Stealing Queue\n15:00 Park & Unpark\n\nSlides: https://example.org/tokio-slides.pdf\nRepo: https://github.com/example/tokio-internals"
      },
      "microformat": {
        "playerMicroformatRenderer": {
          "publishDate": "2026-11-05"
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
    };</script></body></html>"#
        .to_owned()
}

fn youtube_en_manual_json3() -> String {
    r#"{"events":[
        {"tStartMs":5000,"dDurationMs":4000,"segs":[{"utf8":"Welcome to the Tokio scheduler deep dive."}]},
        {"tStartMs":335000,"dDurationMs":5000,"segs":[{"utf8":"Each worker owns a bounded LIFO slot and a work-stealing run queue."}]},
        {"tStartMs":342000,"dDurationMs":5000,"segs":[{"utf8":"Stealing half the queue amortizes contention across CPU cores."}]},
        {"tStartMs":910000,"dDurationMs":4000,"segs":[{"utf8":"Idle workers park on the epoll reactor until IO readiness wakes them."}]}
    ]}"#
    .to_owned()
}

fn youtube_ja_manual_vtt() -> String {
    "WEBVTT\n\n\
     00:00:05.000 --> 00:00:09.000\n\
     Tokioスケジューラの内部構造を解説します。\n\n\
     00:05:35.000 --> 00:05:42.000\n\
     ワークスティーリングキューでコア間の負荷分散を行います。\n"
        .to_owned()
}

fn youtube_en_asr_json3() -> String {
    r#"{"events":[
        {"tStartMs":5000,"dDurationMs":4000,"segs":[{"utf8":"auto generated welcome to tokio"}]}
    ]}"#
    .to_owned()
}

#[test]
fn youtube_manual_captions_chapters_links_and_query_pipeline_via_media_and_get() {
    let server = MockServer::start(|path| {
        if path.starts_with("/watch?v=abc123XYZ90") {
            return (
                200,
                vec![("Content-Type".into(), "text/html; charset=utf-8".into())],
                youtube_watch_html(),
            );
        }
        if path.starts_with("/api/timedtext")
            && path.contains("lang=en")
            && path.contains("kind=asr")
        {
            return (
                200,
                vec![("Content-Type".into(), "application/json".into())],
                youtube_en_asr_json3(),
            );
        }
        if path.starts_with("/api/timedtext")
            && path.contains("lang=en")
            && path.contains("fmt=json3")
        {
            return (
                200,
                vec![("Content-Type".into(), "application/json".into())],
                youtube_en_manual_json3(),
            );
        }
        if path.starts_with("/api/timedtext")
            && path.contains("lang=ja")
            && path.contains("fmt=vtt")
        {
            return (
                200,
                vec![("Content-Type".into(), "text/vtt; charset=utf-8".into())],
                youtube_ja_manual_vtt(),
            );
        }
        (404, vec![], "not found".into())
    });

    let bin = env!("CARGO_BIN_EXE_rustscrapling");

    // 1. `rscr media` selects manual English captions over ASR, includes chapters & links.
    let out = Command::new(bin)
        .args([
            "source",
            "media",
            "https://www.youtube.com/watch?v=abc123XYZ90",
            "--youtube-base-url",
            &server.base_url(),
            "--lang",
            "en",
            "--direct",
        ])
        .output()
        .expect("run rscr media youtube");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(doc["schema_version"], 1);
    assert_eq!(doc["media"]["kind"], "youtube");
    assert_eq!(doc["media"]["video_id"], "abc123XYZ90");
    assert_eq!(doc["media"]["language"], "en");
    assert_eq!(doc["media"]["caption_kind"], "manual");
    assert_eq!(doc["media"]["transcript_format"], "json3");
    assert_eq!(doc["media"]["chapters"].as_array().unwrap().len(), 3);
    let md = doc["content"]["markdown"].as_str().unwrap();
    assert!(md.contains("## [00:00] Intro"), "md={md}");
    assert!(md.contains("## [05:30] Work Stealing Queue"), "md={md}");
    assert!(md.contains("## [15:00] Park & Unpark"), "md={md}");
    assert!(md.contains("amortizes contention"), "md={md}");
    assert!(md.contains("## Description Links"), "md={md}");
    assert!(
        md.contains("https://example.org/tokio-slides.pdf"),
        "md={md}"
    );

    // 2. `--lang ja` falls back from JSON3 (404) to WebVTT (200) cleanly.
    let out_ja = Command::new(bin)
        .args([
            "source",
            "media",
            "https://youtu.be/abc123XYZ90",
            "--youtube-base-url",
            &server.base_url(),
            "--lang",
            "ja",
            "--md",
            "--direct",
        ])
        .output()
        .expect("run rscr media ja");
    assert!(
        out_ja.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_ja.stderr)
    );
    let ja_md = String::from_utf8_lossy(&out_ja.stdout);
    assert!(
        ja_md.contains("ワークスティーリングキュー"),
        "ja_md={ja_md}"
    );

    // 3. `rscr get` / `rscr auto` integrate with `RUSTSCRAPLING_YOUTUBE_BASE_URL` + `--outline` + `--query`.
    let out_outline = Command::new(bin)
        .env("RUSTSCRAPLING_YOUTUBE_BASE_URL", server.base_url())
        .args([
            "auto",
            "--tier",
            "http",
            "https://www.youtube.com/watch?v=abc123XYZ90",
            "--outline",
            "--direct",
        ])
        .output()
        .expect("run rscr get youtube --outline");
    assert!(
        out_outline.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_outline.stderr)
    );
    let outline_doc: Value = serde_json::from_slice(&out_outline.stdout).expect("outline json");
    let sections = outline_doc["outline"].as_array().expect("outline array");
    assert!(
        sections.iter().any(|s| s["title"]
            .as_str()
            .unwrap_or("")
            .contains("Work Stealing Queue")),
        "sections={sections:?}"
    );

    let out_query = Command::new(bin)
        .env("RUSTSCRAPLING_YOUTUBE_BASE_URL", server.base_url())
        .args([
            "auto",
            "https://www.youtube.com/watch?v=abc123XYZ90",
            "--query",
            "work-stealing contention",
            "--md",
            "--max-chars",
            "600",
            "--direct",
        ])
        .output()
        .expect("run rscr auto youtube --query");
    assert!(
        out_query.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_query.stderr)
    );
    let q_md = String::from_utf8_lossy(&out_query.stdout);
    assert!(q_md.contains("amortizes contention"), "q_md={q_md}");
    assert!(
        q_md.chars().count() <= 600,
        "max-chars exceeded: {}",
        q_md.len()
    );

    // 4. Verify zero video/audio media downloads occurred.
    let paths = server.recorded_paths();
    assert!(
        !paths
            .iter()
            .any(|p| p.contains("videoplayback") || p.ends_with(".mp4")),
        "unexpected media payload download: {paths:?}"
    );
}

#[test]
fn podcast_rss_extracts_transcript_chapters_and_show_notes_without_downloading_enclosure() {
    let server = MockServer::start(|path| {
        match path {
            "/feed.xml" => (
                200,
                vec![("Content-Type".into(), "application/rss+xml; charset=utf-8".into())],
                r#"<?xml version="1.0" encoding="UTF-8"?>
                <rss version="2.0" xmlns:podcast="https://podcastindex.org/namespace/1.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd">
                  <channel>
                    <title>Rust Engineering Podcast</title>
                    <language>en</language>
                    <itunes:author>Host Team</itunes:author>
                    <item>
                      <title>Ep 10: HTTP/3 and QUIC</title>
                      <pubDate>Tue, 02 Dec 2026 08:00:00 GMT</pubDate>
                      <itunes:duration>00:25:00</itunes:duration>
                      <enclosure url="/audio/ep10.mp3" type="audio/mpeg" length="30000000" />
                      <description><![CDATA[<p>We discuss QUIC streams and zero-RTT handshakes.</p><p>Spec: https://datatracker.ietf.org/doc/html/rfc9000</p>]]></description>
                      <podcast:chapters url="/chapters/ep10.json" type="application/json+chapters" />
                      <podcast:transcript url="/transcripts/ep10.srt" type="application/srt" language="en" />
                      <podcast:transcript url="/transcripts/ep10.json" type="application/json" language="en" />
                    </item>
                    <item>
                      <title>Ep 9: Async IO in Linux</title>
                      <enclosure url="/audio/ep9.mp3" type="audio/mpeg" length="25000000" />
                      <description>io_uring deep dive.</description>
                      <podcast:transcript url="/transcripts/ep9.vtt" type="text/vtt" language="en" />
                    </item>
                  </channel>
                </rss>"#
                    .to_owned(),
            ),
            "/chapters/ep10.json" => (
                200,
                vec![("Content-Type".into(), "application/json+chapters".into())],
                r#"{"version":"1.2.0","chapters":[
                    {"startTime":0,"title":"Intro"},
                    {"startTime":120,"title":"Zero-RTT Handshake"}
                ]}"#
                .to_owned(),
            ),
            "/transcripts/ep10.json" => (
                200,
                vec![("Content-Type".into(), "application/json".into())],
                r#"{"version":"1.0.0","segments":[
                    {"speaker":"Host","startTime":4.0,"endTime":10.0,"body":"Welcome to episode ten."},
                    {"speaker":"Guest","startTime":125.0,"endTime":140.0,"body":"Zero-RTT replay protection requires idempotent HTTP methods."}
                ]}"#
                .to_owned(),
            ),
            "/transcripts/ep9.vtt" => (
                200,
                vec![("Content-Type".into(), "text/vtt".into())],
                "WEBVTT\n\n00:00:03.000 --> 00:00:08.000\n<v Alice>io_uring batches syscalls in a ring buffer.\n"
                    .to_owned(),
            ),
            _ => (404, vec![], "not found".into()),
        }
    });

    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let feed_url = format!("{}/feed.xml", server.base_url());

    // 1. `rscr get <feed_url>` auto-detects Podcast RSS and extracts transcript + chapters + show notes.
    let out = Command::new(bin)
        .args(["auto", "--tier", "http", &feed_url, "--direct"])
        .output()
        .expect("run rscr get podcast");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid podcast JSON");
    assert_eq!(doc["media"]["kind"], "podcast");
    assert_eq!(doc["media"]["transcript_format"], "podcast_json");
    let md = doc["content"]["markdown"].as_str().unwrap();
    assert!(md.contains("## [00:00] Intro"), "md={md}");
    assert!(md.contains("## [02:00] Zero-RTT Handshake"), "md={md}");
    assert!(md.contains("idempotent HTTP methods"), "md={md}");
    assert!(md.contains("## Show Notes"), "md={md}");
    assert!(
        md.contains("https://datatracker.ietf.org/doc/html/rfc9000"),
        "md={md}"
    );

    // 2. `rscr media --episode 2 --md` selects Episode 9 (WebVTT).
    let out_ep2 = Command::new(bin)
        .args([
            "source",
            "media",
            &feed_url,
            "--episode",
            "2",
            "--md",
            "--direct",
        ])
        .output()
        .expect("run rscr media episode 2");
    assert!(
        out_ep2.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_ep2.stderr)
    );
    let ep2_md = String::from_utf8_lossy(&out_ep2.stdout);
    assert!(
        ep2_md.contains("Ep 9: Async IO in Linux"),
        "ep2_md={ep2_md}"
    );
    assert!(
        ep2_md.contains("io_uring batches syscalls"),
        "ep2_md={ep2_md}"
    );

    // 3. Verify audio enclosures were NEVER requested.
    let paths = server.recorded_paths();
    assert!(
        !paths.iter().any(|p| p.ends_with(".mp3")),
        "enclosure audio must never be downloaded: {paths:?}"
    );
}

#[test]
fn standalone_webvtt_url_extracts_cues_with_speakers() {
    let server = MockServer::start(|path| {
        if path == "/captions/vimeo-talk.vtt" {
            return (
                200,
                vec![("Content-Type".into(), "text/vtt; charset=utf-8".into())],
                "WEBVTT\n\n00:00:01.000 --> 00:00:04.000\n<v Speaker A>Pure HTTP caption extraction.\n"
                    .to_owned(),
            );
        }
        (404, vec![], "not found".into())
    });
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let vtt_url = format!("{}/captions/vimeo-talk.vtt", server.base_url());
    let out = Command::new(bin)
        .args(["source", "media", &vtt_url, "--md", "--direct"])
        .output()
        .expect("run rscr media vtt");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let md = String::from_utf8_lossy(&out.stdout);
    assert!(
        md.contains("**Speaker A**: Pure HTTP caption extraction."),
        "md={md}"
    );
}
