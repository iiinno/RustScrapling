//! Deterministic localhost tests for Issue #126 (`<frameset>` extraction):
//! - Shift_JIS `<frameset>` + 2 Shift_JIS `<frame>` pages decode without
//!   mojibake and record `frames: [{url, chars}]`.
//! - Cross-origin `<frame>` (different port) is never fetched.
//! - D-042 `block_private_ips` refuses internal/loopback frame fetches.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rustscrapling_fetch::{ContentInput, FetchOptions, FetchTier, Fetcher};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};

fn sjis_bytes(text: &str) -> Vec<u8> {
    let (bytes, _, had_errors) = encoding_rs::SHIFT_JIS.encode(text);
    assert!(!had_errors, "Shift_JIS encode failed for {text}");
    bytes.into_owned()
}

fn spawn_other_origin() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind other origin");
    let addr = listener.local_addr().expect("addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);
    std::thread::spawn(move || {
        for _ in 0..4 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            hits_clone.fetch_add(1, Ordering::SeqCst);
            let body = "<html><body><p>Cross origin secret</p></body></html>";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    (format!("http://{addr}/evil.html"), hits)
}

#[tokio::test]
async fn shift_jis_frameset_extracts_both_same_origin_frames_and_rejects_cross_origin() {
    let (other_url, other_hits) = spawn_other_origin();
    let other_url_for_server = other_url.clone();

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        for _ in 0..16 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req.split_whitespace().nth(1).unwrap_or("/");
            let (content_type, body) = match path {
                "/" => {
                    let html = format!(
                        "<html><head><meta http-equiv=\"Content-Type\" content=\"text/html; charset=Shift_JIS\"><title>テスト公式サイト</title></head>\
                        <frameset cols=\"20%,80%\">\
                        <frame src=\"menu.html\" name=\"left\">\
                        <frame src=\"top.html\" name=\"right\">\
                        <frame src=\"{other_url_for_server}\" name=\"external\">\
                        </frameset></html>"
                    );
                    ("text/html; charset=Shift_JIS", sjis_bytes(&html))
                }
                "/menu.html" => {
                    let html = "<html><head><meta http-equiv=\"Content-Type\" content=\"text/html; charset=Shift_JIS\"></head>\
                        <body><p>メニュー項目：プロフィールと映画出演一覧</p></body></html>";
                    ("text/html; charset=Shift_JIS", sjis_bytes(html))
                }
                "/top.html" => {
                    let html = "<html><head><meta charset=\"Shift_JIS\"></head>\
                        <body><h1>最新情報のお知らせ</h1><p>新作ドラマと舞台の予定を公開しました。</p></body></html>";
                    ("text/html", sjis_bytes(html))
                }
                _ => ("text/plain", b"not found".to_vec()),
            };
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&body);
        }
    });

    let client = HttpClient::new(HttpOptions {
        direct: true,
        retries: 0,
        timeout: Duration::from_secs(5),
        ..HttpOptions::default()
    })
    .expect("http client");
    let fetcher = Fetcher::new(client, FetchOptions::default());

    let resp = fetcher
        .fetch(HttpRequest::get(format!("http://{addr}/")), FetchTier::Auto)
        .await
        .expect("Shift_JIS frameset must succeed");

    assert_eq!(
        other_hits.load(Ordering::SeqCst),
        0,
        "cross-origin frame must never be fetched"
    );
    assert_eq!(resp.frames.len(), 2, "frames={:?}", resp.frames);
    assert_eq!(resp.frames[0].url, format!("http://{addr}/menu.html"));
    assert_eq!(resp.frames[1].url, format!("http://{addr}/top.html"));
    assert!(resp.frames[0].chars > 0);
    assert!(resp.frames[1].chars > 0);

    let extracted = ContentInput::from(&resp)
        .extract(None)
        .expect("extract combined frameset")
        .extracted
        .expect("HTML extracted page");
    assert!(
        extracted.text.contains("プロフィールと映画出演一覧"),
        "menu frame text missing or mojibake: {}",
        extracted.text
    );
    assert!(
        extracted
            .text
            .contains("新作ドラマと舞台の予定を公開しました"),
        "top frame text missing or mojibake: {}",
        extracted.text
    );
    assert!(
        !extracted.text.contains("Cross origin secret"),
        "cross-origin content leaked"
    );
}

#[tokio::test]
async fn public_only_d042_blocks_internal_frame_fetches() {
    let html = "<html><frameset><frame src=\"http://127.0.0.1:1/inner.html\"></frameset></html>";
    let client = HttpClient::new(HttpOptions {
        direct: true,
        retries: 0,
        block_internal_destinations: true,
        timeout: Duration::from_secs(2),
        ..HttpOptions::default()
    })
    .expect("http client");
    let result =
        rustscrapling_fetch::fetch_frameset_html(&client, html, "http://127.0.0.1:1/").await;
    assert!(
        result.is_none(),
        "D-042 block_private_ips must block loopback frame fetches"
    );
}
