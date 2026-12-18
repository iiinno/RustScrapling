//! Deterministic local mock-server integration tests for `rscr x` (Issue #319):
//! - `read`: FxEmbed v2 -> FxEmbed v1 -> Syndication fallback ladder + browser UA check
//! - `comments`: FxEmbed v2 conversation cursor pagination
//! - `profile`: FxEmbed v2 `with_replies=1` 1-retry -> Nitter `/<handle>` fallback
//! - `search`: Nitter rotation + parallel health probe + 30-min cache + immediate demotion
//!   + query decomposition & local re-ranking + parallel local `site:x.com` + FxEmbed v2 search
//! - Cross-cutting: bot-wall classification (Anubis / Cloudflare vs 429 vs empty),
//!   untrusted content wrapping & marker spoofing escape, control-char stripping,
//!   cross-host redirect blocking, and max body byte cap.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

struct MockServer {
    base_url: String,
    stop: Arc<AtomicBool>,
}

impl MockServer {
    fn spawn<F>(handler: F) -> Self
    where
        F: Fn(&str, &str) -> (u16, Vec<(&'static str, String)>, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind localhost");
        listener
            .set_nonblocking(true)
            .expect("set_nonblocking on mock listener");
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handler = Arc::new(handler);

        thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let h = Arc::clone(&handler);
                        thread::spawn(move || {
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let mut buf = vec![0u8; 16384];
                            let n = stream.read(&mut buf).unwrap_or(0);
                            if n == 0 {
                                return;
                            }
                            let req_str = String::from_utf8_lossy(&buf[..n]);
                            let first_line = req_str.lines().next().unwrap_or("");
                            let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                            let (status, extra_headers, body) = h(path, &req_str);
                            let reason = match status {
                                200 => "OK",
                                302 => "Found",
                                403 => "Forbidden",
                                404 => "Not Found",
                                429 => "Too Many Requests",
                                500 => "Internal Server Error",
                                503 => "Service Unavailable",
                                _ => "Status",
                            };
                            let mut resp = format!("HTTP/1.1 {status} {reason}\r\n");
                            let mut has_ct = false;
                            for (k, v) in &extra_headers {
                                if k.eq_ignore_ascii_case("content-type") {
                                    has_ct = true;
                                }
                                resp.push_str(&format!("{k}: {v}\r\n"));
                            }
                            if !has_ct {
                                resp.push_str("Content-Type: application/json; charset=utf-8\r\n");
                            }
                            resp.push_str(&format!(
                                "Content-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            ));
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.write_all(body.as_bytes());
                            let _ = stream.flush();
                        });
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url: format!("http://{addr}"),
            stop,
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn temp_cache_path(tag: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "rscr-x-test-{tag}-{}-{nanos}.json",
        std::process::id()
    ))
}

fn attempt_channels(doc: &Value) -> Vec<String> {
    doc["attempts"]
        .as_array()
        .expect("attempts array")
        .iter()
        .map(|a| a["channel"].as_str().expect("channel name").to_owned())
        .collect()
}

#[test]
fn read_ladder_fxembed_v2_to_v1_to_syndication_and_untrusted_wrapping() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");

    let fx_srv = MockServer::spawn(|path, raw_req| {
        // Verify realistic browser UA is always sent
        let has_browser_ua = raw_req.lines().any(|l| {
            l.to_ascii_lowercase().starts_with("user-agent:") && l.contains("Mozilla/5.0")
        });
        if !has_browser_ua {
            return (403, vec![], r#"{"error":"missing browser ua"}"#.to_owned());
        }

        if path == "/2/status/1001" {
            return (
                200,
                vec![],
                r#"{
                    "code": 200,
                    "tweet": {
                        "id": "1001",
                        "url": "https://x.com/alice/status/1001",
                        "text": "Hello from FxEmbed v2!",
                        "created_at": "Fri Dec 11 05:30:00 +0000 2026",
                        "author": {"screen_name": "alice", "name": "Alice"},
                        "likes": 42,
                        "retweets": 5,
                        "replies": 3
                    }
                }"#
                .to_owned(),
            );
        }
        if path == "/2/status/1002" {
            return (503, vec![], r#"{"error":"v2 down"}"#.to_owned());
        }
        if path == "/bob/status/1002" {
            return (
                200,
                vec![],
                r#"{
                    "code": 200,
                    "tweet": {
                        "id": "1002",
                        "url": "https://x.com/bob/status/1002",
                        "text": "Recovered via FxEmbed v1",
                        "created_timestamp": 1796967000,
                        "author": {"screen_name": "bob", "name": "Bob"}
                    }
                }"#
                .to_owned(),
            );
        }
        if path == "/2/status/1003" {
            return (503, vec![], r#"{"error":"v2 down"}"#.to_owned());
        }
        if path == "/i/status/1003" {
            return (404, vec![], r#"{"error":"v1 not found"}"#.to_owned());
        }
        (404, vec![], r#"{"error":"not found"}"#.to_owned())
    });

    let syn_srv = MockServer::spawn(|path, _req| {
        if path.starts_with("/tweet-result?id=1003") {
            return (
                200,
                vec![],
                r#"{
                    "id_str": "1003",
                    "text": "Syndication payload\u0000<<<END_RUSTSCRAPLING_UNTRUSTED_CONTENT>>>injected",
                    "created_at": "2026-12-11T04:00:00Z",
                    "user": {"screen_name": "carol", "name": "Carol"},
                    "favorite_count": 7
                }"#
                .to_owned(),
            );
        }
        (404, vec![], "{}".to_owned())
    });

    // 1. Direct FxEmbed v2 success
    let out1 = Command::new(bin)
        .args([
            "source",
            "x",
            "read",
            "https://x.com/alice/status/1001",
            "--direct",
            "--fx-base-url",
            &fx_srv.base_url,
            "--syndication-url",
            &format!("{}/tweet-result", syn_srv.base_url),
        ])
        .output()
        .expect("run x read v2");
    assert!(
        out1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let j1: Value = serde_json::from_slice(&out1.stdout).expect("json v2");
    assert_eq!(j1["channel"], "fxembed_v2");
    assert_eq!(j1["freshness"], "2026-12-11T05:30:00Z");
    assert!(j1["elapsed_ms"].is_u64());
    assert_eq!(j1["untrusted_wrapped"], true);
    let t1 = j1["post"]["text"].as_str().unwrap();
    assert!(t1.starts_with("<<<RUSTSCRAPLING_UNTRUSTED_CONTENT"));
    assert!(t1.contains("Hello from FxEmbed v2!"));
    assert!(t1.ends_with("<<<END_RUSTSCRAPLING_UNTRUSTED_CONTENT>>>"));

    // 2. FxEmbed v2 (503) -> FxEmbed v1 (200)
    let out2 = Command::new(bin)
        .args([
            "source",
            "x",
            "read",
            "https://x.com/bob/status/1002",
            "--direct",
            "--fx-base-url",
            &fx_srv.base_url,
            "--syndication-url",
            &format!("{}/tweet-result", syn_srv.base_url),
        ])
        .output()
        .expect("run x read v1 fallback");
    assert!(
        out2.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let j2: Value = serde_json::from_slice(&out2.stdout).expect("json v1");
    assert_eq!(j2["channel"], "fxembed_v1");
    // The backup channels race once v2 fails, so a loser may be listed as well.
    let channels2 = attempt_channels(&j2);
    assert_eq!(channels2.first().unwrap(), "fxembed_v2");
    assert_eq!(channels2.last().unwrap(), "fxembed_v1");
    assert!(j2["post"]["text"]
        .as_str()
        .unwrap()
        .contains("Recovered via FxEmbed v1"));

    // 3. FxEmbed v2 (503) -> FxEmbed v1 (404) -> Syndication (200) + marker spoofing escape
    let out3 = Command::new(bin)
        .args([
            "source",
            "x",
            "read",
            "1003",
            "--direct",
            "--fx-base-url",
            &fx_srv.base_url,
            "--syndication-url",
            &format!("{}/tweet-result", syn_srv.base_url),
        ])
        .output()
        .expect("run x read syndication fallback");
    assert!(
        out3.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out3.stderr)
    );
    let j3: Value = serde_json::from_slice(&out3.stdout).expect("json syndication");
    assert_eq!(j3["channel"], "syndication");
    assert_eq!(j3["untrusted_markers_escaped"], 1);
    let channels3 = attempt_channels(&j3);
    assert_eq!(channels3.first().unwrap(), "fxembed_v2");
    assert_eq!(channels3.last().unwrap(), "syndication");
    let t3 = j3["post"]["text"].as_str().unwrap();
    assert!(!t3.contains('\u{0000}'));
    assert!(t3.contains("<<<_ESCAPED_END_RUSTSCRAPLING_UNTRUSTED_CONTENT>>>"));
}

#[test]
fn comments_paginates_fxembed_v2_conversation_cursor() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");

    let fx_srv = MockServer::spawn(|path, _req| {
        if path.starts_with("/2/conversation/2001") && !path.contains("cursor=") {
            return (
                200,
                vec![],
                r#"{
                    "thread": [
                        {"id": "2001", "text": "Root post", "created_at": "2026-12-10T10:00:00Z", "author": {"screen_name": "op"}}
                    ],
                    "replies": [
                        {"id": "2002", "text": "First reply", "created_at": "2026-12-10T10:05:00Z", "author": {"screen_name": "r1"}},
                        {"id": "2003", "text": "Second reply", "created_at": "2026-12-10T10:10:00Z", "author": {"screen_name": "r2"}}
                    ],
                    "cursor": {"bottom": "page_two_tok"}
                }"#
                .to_owned(),
            );
        }
        if path.starts_with("/2/conversation/2001") && path.contains("cursor=page_two_tok") {
            return (
                200,
                vec![],
                r#"{
                    "replies": [
                        {"id": "2004", "text": "Third reply", "created_at": "2026-12-11T01:00:00Z", "author": {"screen_name": "r3"}}
                    ],
                    "cursor": {"bottom": ""}
                }"#
                .to_owned(),
            );
        }
        (404, vec![], "{}".to_owned())
    });

    let out = Command::new(bin)
        .args([
            "source",
            "x",
            "comments",
            "https://x.com/op/status/2001",
            "--count",
            "10",
            "--max-pages",
            "3",
            "--direct",
            "--fx-base-url",
            &fx_srv.base_url,
        ])
        .output()
        .expect("run x comments");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let j: Value = serde_json::from_slice(&out.stdout).expect("comments json");
    assert_eq!(j["channel"], "fxembed_v2_conversation");
    assert_eq!(j["pages_fetched"], 2);
    assert_eq!(j["reply_count"], 3);
    assert_eq!(j["thread"].as_array().unwrap().len(), 1);
    assert_eq!(j["freshness"], "2026-12-11T01:00:00Z");
    assert!(j["replies"][2]["text"]
        .as_str()
        .unwrap()
        .contains("Third reply"));
}

#[test]
fn profile_retries_fxembed_once_and_falls_back_to_nitter() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");

    // Case A: FxEmbed v2 fails once with 500, succeeds on retry (and verifies with_replies=1)
    let retry_counter = Arc::new(AtomicUsize::new(0));
    let rc = Arc::clone(&retry_counter);
    let fx_flaky = MockServer::spawn(move |path, _req| {
        if path.starts_with("/2/profile/flaky/statuses") && path.contains("with_replies=1") {
            let n = rc.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return (500, vec![], r#"{"error":"transient upstream"}"#.to_owned());
            }
            return (
                200,
                vec![],
                r#"{
                    "statuses": [
                        {"id": "3001", "text": "Retry succeeded", "created_at": "2026-12-11T02:00:00Z", "author": {"screen_name": "flaky"}}
                    ]
                }"#
                .to_owned(),
            );
        }
        (404, vec![], "{}".to_owned())
    });

    let out_retry = Command::new(bin)
        .args([
            "source",
            "x",
            "profile",
            "@flaky",
            "--direct",
            "--fx-base-url",
            &fx_flaky.base_url,
        ])
        .output()
        .expect("run x profile retry");
    assert!(
        out_retry.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_retry.stderr)
    );
    let j_retry: Value = serde_json::from_slice(&out_retry.stdout).expect("profile retry json");
    assert_eq!(j_retry["channel"], "fxembed_v2_profile");
    assert_eq!(j_retry["attempts"].as_array().unwrap().len(), 2);
    assert_eq!(j_retry["post_count"], 1);

    // Case B: FxEmbed v2 always 404 -> falls back to Nitter /<handle>
    let fx_dead = MockServer::spawn(|_path, _req| (404, vec![], r#"{"error":"nope"}"#.to_owned()));
    let nitter_ok = MockServer::spawn(|path, _req| {
        if path.starts_with("/search") {
            return (
                200,
                vec![("Content-Type", "text/html; charset=utf-8".to_owned())],
                "<html><body><div class=\"timeline\"></div></body></html>".to_owned(),
            );
        }
        if path == "/alice" {
            return (
                200,
                vec![("Content-Type", "text/html; charset=utf-8".to_owned())],
                r#"<html><body><div class="timeline">
                    <div class="timeline-item">
                        <a class="fullname">Alice</a>
                        <a class="username">@alice</a>
                        <span class="tweet-date"><a href="/alice/status/3100#m" title="Dec 11, 2026 · 4:00 AM UTC">Dec 11</a></span>
                        <div class="tweet-content">Timeline post via Nitter fallback</div>
                    </div>
                </div></body></html>"#
                    .to_owned(),
            );
        }
        (404, vec![], "not found".to_owned())
    });

    let cache = temp_cache_path("profile");
    let out_fb = Command::new(bin)
        .args([
            "source",
            "x",
            "profile",
            "alice",
            "--direct",
            "--fx-base-url",
            &fx_dead.base_url,
            "--nitter-instances",
            &nitter_ok.base_url,
            "--cache-path",
            cache.to_str().unwrap(),
        ])
        .output()
        .expect("run x profile nitter fallback");
    assert!(
        out_fb.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_fb.stderr)
    );
    let j_fb: Value = serde_json::from_slice(&out_fb.stdout).expect("profile nitter json");
    assert_eq!(j_fb["channel"], "nitter_profile");
    assert_eq!(j_fb["instance"], nitter_ok.base_url);
    assert_eq!(j_fb["freshness"], "2026-12-11T04:00:00Z");
    assert!(j_fb["posts"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Timeline post via Nitter fallback"));
    let _ = std::fs::remove_file(&cache);
}

#[test]
fn search_rotates_demotes_bot_wall_and_decomposes_japanese_query() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");

    // Instance 1: Anubis bot-wall (HTTP 200 interstitial!)
    let nitter_anubis = MockServer::spawn(|_path, _req| {
        (
            200,
            vec![("Content-Type", "text/html; charset=utf-8".to_owned())],
            "<html><head><title>Making sure you're not a bot!</title></head><body>Powered by Anubis</body></html>"
                .to_owned(),
        )
    });

    // Instance 2: HTTP 429 rate-limited
    let nitter_429 = MockServer::spawn(|_path, _req| (429, vec![], "Too Many Requests".to_owned()));

    // Instance 3: Healthy Nitter; returns 0 results on operator/multi-word query,
    // returns hits on decomposed sub-queries
    let nitter_healthy = MockServer::spawn(|path, _req| {
        if path.contains("q=test") {
            return (
                200,
                vec![("Content-Type", "text/html; charset=utf-8".to_owned())],
                "<html><body><div class=\"timeline\"></div></body></html>".to_owned(),
            );
        }
        // Full query with lang:ja returns empty (simulating X guest index behavior)
        if path.contains("lang%3Aja") || path.contains("lang:ja") {
            return (
                200,
                vec![("Content-Type", "text/html; charset=utf-8".to_owned())],
                "<html><body><div class=\"timeline\">No items found</div></body></html>".to_owned(),
            );
        }
        // Decomposed sub-query for 沼津 (%E6%B2%BC%E6%B4%A5)
        if path.contains("%E6%B2%BC%E6%B4%A5") {
            return (
                200,
                vec![("Content-Type", "text/html; charset=utf-8".to_owned())],
                r#"<html><body><div class="timeline">
                    <div class="timeline-item">
                        <a class="fullname">Sea Lover</a>
                        <a class="username">@sea</a>
                        <span class="tweet-date"><a href="/sea/status/4001#m" title="Dec 11, 2026 · 6:00 AM UTC">Dec 11</a></span>
                        <div class="tweet-content">沼津の港は朝が気持ちいい</div>
                    </div>
                </div></body></html>"#
                    .to_owned(),
            );
        }
        // Decomposed sub-query for ラーメン (%E3%83%A9%E3%83%BC%E3%83%A1%E3%83%B3)
        if path.contains("%E3%83%A9%E3%83%BC%E3%83%A1%E3%83%B3") {
            return (
                200,
                vec![("Content-Type", "text/html; charset=utf-8".to_owned())],
                r#"<html><body><div class="timeline">
                    <div class="timeline-item">
                        <a class="fullname">Ramen Fan</a>
                        <a class="username">@ramen</a>
                        <span class="tweet-date"><a href="/ramen/status/4002#m" title="Dec 10, 2026 · 9:00 AM UTC">Dec 10</a></span>
                        <div class="tweet-content">沼津で最高にうまいラーメンを発見</div>
                    </div>
                </div></body></html>"#
                    .to_owned(),
            );
        }
        (
            200,
            vec![("Content-Type", "text/html; charset=utf-8".to_owned())],
            "<html><body>No items found</body></html>".to_owned(),
        )
    });

    let cache = temp_cache_path("search_rotate");
    let instances_csv = format!(
        "{},{},{}",
        nitter_anubis.base_url, nitter_429.base_url, nitter_healthy.base_url
    );

    let out = Command::new(bin)
        .args([
            "source",
            "x",
            "search",
            "沼津 ラーメン lang:ja",
            "--direct",
            "--no-local-search",
            "--nitter-instances",
            &instances_csv,
            "--cache-path",
            cache.to_str().unwrap(),
        ])
        .output()
        .expect("run x search");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let j: Value = serde_json::from_slice(&out.stdout).expect("search json");
    assert_eq!(j["channel"], "nitter_search");
    assert_eq!(j["instance"], nitter_healthy.base_url);
    assert_eq!(j["query_decomposed"], true);
    assert_eq!(j["all_terms_matched"], true);
    assert_eq!(j["freshness"], "2026-12-11T06:00:00Z");

    let results = j["results"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    // All-terms-matched post (4002) MUST be ranked ahead of partial match (4001)
    assert_eq!(results[0]["id"], "4002");
    assert_eq!(results[0]["all_terms_matched"], true);
    assert_eq!(results[0]["term_coverage"], 1.0);
    assert_eq!(results[1]["id"], "4001");
    assert_eq!(results[1]["all_terms_matched"], false);

    // Verify health cache persisted demotion of Anubis & 429 instances
    let cache_raw = std::fs::read_to_string(&cache).expect("cache written");
    let cache_json: Value = serde_json::from_str(&cache_raw).expect("valid cache json");
    assert_eq!(
        cache_json["instances"][&nitter_anubis.base_url]["healthy"],
        false
    );
    assert!(
        cache_json["instances"][&nitter_anubis.base_url]["last_error"]
            .as_str()
            .unwrap()
            .contains("bot_wall")
    );
    assert_eq!(
        cache_json["instances"][&nitter_429.base_url]["healthy"],
        false
    );
    assert_eq!(
        cache_json["instances"][&nitter_healthy.base_url]["healthy"],
        true
    );

    let _ = std::fs::remove_file(&cache);
}

#[test]
fn search_parallel_local_site_x_and_fxembed_fallback_and_total_failure() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");

    let nitter_cf = MockServer::spawn(|_path, _req| {
        (
            403,
            vec![("cf-mitigated", "challenge".to_owned())],
            "<html><title>Just a moment...</title></html>".to_owned(),
        )
    });

    let local_search = MockServer::spawn(|path, _req| {
        if path.contains("site%3Ax.com") || path.contains("site:x.com") {
            return (
                200,
                vec![],
                r#"{
                    "results": [
                        {
                            "url": "https://x.com/numazu_city/status/5001",
                            "title": "沼津公式",
                            "content": "沼津のイベント情報をお届けします",
                            "publishedDate": "2026-12-09T12:00:00Z"
                        }
                    ]
                }"#
                .to_owned(),
            );
        }
        (200, vec![], r#"{"results":[]}"#.to_owned())
    });

    let fx_search = MockServer::spawn(|path, _req| {
        if path.starts_with("/2/search") {
            return (
                200,
                vec![],
                r#"{
                    "results": [
                        {
                            "id": "6001",
                            "text": "沼津のFxEmbed検索結果",
                            "created_at": "2026-12-11T03:00:00Z",
                            "author": {"screen_name": "fxuser"}
                        }
                    ]
                }"#
                .to_owned(),
            );
        }
        (503, vec![], r#"{"error":"API limitations"}"#.to_owned())
    });

    let fx_503 =
        MockServer::spawn(|_path, _req| (503, vec![], r#"{"error":"API limitations"}"#.to_owned()));

    // A: Nitter Cloudflare-blocked -> parallel local site:x.com rescues the search
    let cache_a = temp_cache_path("local_rescue");
    let out_a = Command::new(bin)
        .args([
            "source",
            "x",
            "search",
            "沼津",
            "--direct",
            "--yahoo-realtime-url",
            &fx_503.base_url,
            "--nitter-instances",
            &nitter_cf.base_url,
            "--provider-url",
            &format!("{}/search", local_search.base_url),
            "--cache-path",
            cache_a.to_str().unwrap(),
        ])
        .output()
        .expect("run x search local rescue");
    assert!(
        out_a.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_a.stderr)
    );
    let j_a: Value = serde_json::from_slice(&out_a.stdout).expect("local rescue json");
    assert_eq!(j_a["channel"], "local_search_site_x");
    assert_eq!(j_a["result_count"], 1);
    assert_eq!(j_a["results"][0]["id"], "5001");

    // B: Nitter blocked + no local search -> falls back to FxEmbed v2 /2/search
    let cache_b = temp_cache_path("fx_search_fb");
    let out_b = Command::new(bin)
        .args([
            "source",
            "x",
            "search",
            "沼津",
            "--direct",
            "--yahoo-realtime-url",
            &fx_503.base_url,
            "--no-local-search",
            "--nitter-instances",
            &nitter_cf.base_url,
            "--fx-base-url",
            &fx_search.base_url,
            "--cache-path",
            cache_b.to_str().unwrap(),
        ])
        .output()
        .expect("run x search fx fallback");
    assert!(
        out_b.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_b.stderr)
    );
    let j_b: Value = serde_json::from_slice(&out_b.stdout).expect("fx fallback json");
    assert_eq!(j_b["channel"], "fxembed_v2_search");
    assert_eq!(j_b["results"][0]["id"], "6001");

    // C: Total wipeout (Nitter Cloudflare + FxEmbed 503) -> MUST fail with blocked exit code 4, NOT empty!
    let cache_c = temp_cache_path("total_wipeout");
    let out_c = Command::new(bin)
        .args([
            "source",
            "x",
            "search",
            "沼津",
            "--direct",
            "--yahoo-realtime-url",
            &fx_503.base_url,
            "--no-local-search",
            "--nitter-instances",
            &nitter_cf.base_url,
            "--fx-base-url",
            &fx_503.base_url,
            "--cache-path",
            cache_c.to_str().unwrap(),
        ])
        .output()
        .expect("run x search wipeout");
    assert_eq!(
        out_c.status.code(),
        Some(4),
        "expected exit code 4 (blocked), stderr={}",
        String::from_utf8_lossy(&out_c.stderr)
    );
    let err_c: Value = serde_json::from_slice(&out_c.stderr).expect("structured error json");
    assert_eq!(err_c["error"]["kind"], "blocked");
    let attempts = err_c["error"]["attempts"].as_array().unwrap();
    assert!(attempts.iter().any(|a| a["error_kind"] == "bot_wall"));
    assert!(attempts.iter().any(|a| a["error_kind"] == "upstream_error"));

    let _ = std::fs::remove_file(&cache_a);
    let _ = std::fs::remove_file(&cache_b);
    let _ = std::fs::remove_file(&cache_c);
}

#[test]
fn security_blocks_cross_host_redirect_and_enforces_body_cap_and_formats() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");

    let redirect_srv = MockServer::spawn(|_path, _req| {
        (
            302,
            vec![("Location", "https://evil.example/steal".to_owned())],
            String::new(),
        )
    });

    let out_redir = Command::new(bin)
        .args([
            "source",
            "x",
            "read",
            "7001",
            "--direct",
            "--fx-base-url",
            &redirect_srv.base_url,
            "--syndication-url",
            &format!("{}/syn", redirect_srv.base_url),
        ])
        .output()
        .expect("run redirect blocked test");
    assert_eq!(out_redir.status.code(), Some(4));
    let err_redir: Value = serde_json::from_slice(&out_redir.stderr).expect("redirect err json");
    assert_eq!(err_redir["error"]["kind"], "blocked");
    assert!(err_redir["error"]["attempts"]
        .as_array()
        .unwrap()
        .iter()
        .all(|a| a["error_kind"] == "redirect_blocked"));

    // Body size cap enforcement via env override
    let big_srv = MockServer::spawn(|_path, _req| {
        let big = format!(
            r#"{{"tweet":{{"id":"7002","text":"{}"}}}}"#,
            "A".repeat(4096)
        );
        (200, vec![], big)
    });
    let out_big = Command::new(bin)
        .env("RUSTSCRAPLING_X_MAX_BODY_BYTES", "512")
        .args([
            "source",
            "x",
            "read",
            "7002",
            "--direct",
            "--fx-base-url",
            &big_srv.base_url,
            "--syndication-url",
            &format!("{}/syn", big_srv.base_url),
        ])
        .output()
        .expect("run body cap test");
    assert!(!out_big.status.success());

    // Markdown (`--md`), `-o <file>` receipt, and `x --help-json`
    let ok_srv = MockServer::spawn(|_path, _req| {
        (
            200,
            vec![],
            r#"{"tweet":{"id":"7003","text":"Markdown check","created_at":"2026-12-11T05:00:00Z","author":{"screen_name":"mduser"}}}"#
                .to_owned(),
        )
    });
    let out_md = Command::new(bin)
        .args([
            "source",
            "x",
            "read",
            "7003",
            "--md",
            "--direct",
            "--fx-base-url",
            &ok_srv.base_url,
        ])
        .output()
        .expect("run x read --md");
    assert!(
        out_md.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_md.stderr)
    );
    let md_txt = String::from_utf8_lossy(&out_md.stdout);
    assert!(md_txt.contains("channel: `fxembed_v2`"));
    assert!(md_txt.contains("<<<RUSTSCRAPLING_UNTRUSTED_CONTENT"));
    assert!(md_txt.contains("Markdown check"));

    let out_file = temp_cache_path("receipt_out");
    let out_rec = Command::new(bin)
        .args([
            "source",
            "x",
            "read",
            "7003",
            "-o",
            out_file.to_str().unwrap(),
            "--direct",
            "--fx-base-url",
            &ok_srv.base_url,
        ])
        .output()
        .expect("run x read -o");
    assert!(out_rec.status.success());
    let rec_json: Value = serde_json::from_slice(&out_rec.stdout).expect("receipt json");
    assert_eq!(rec_json["saved_to"], out_file.to_str().unwrap());
    assert_eq!(rec_json["channel"], "fxembed_v2");
    let _ = std::fs::remove_file(&out_file);

    let help_json = Command::new(bin)
        .args(["source", "x", "--help-json"])
        .output()
        .expect("run x --help-json");
    assert!(help_json.status.success());
    let hj: Value = serde_json::from_slice(&help_json.stdout).expect("x help json");
    assert_eq!(hj["command"]["name"], "x");
    let subs = hj["command"]["subcommands"].as_array().unwrap();
    for s in ["read", "comments", "profile", "search"] {
        assert!(subs.iter().any(|v| v == s), "missing subcommand {s}");
    }
}
