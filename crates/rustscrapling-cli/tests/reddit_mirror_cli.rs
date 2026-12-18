//! Deterministic local mock-server integration tests for the login-free Reddit
//! mirror ladder (`rscr reddit subreddit|search|post`, Issue #320).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

type Handler = Arc<dyn Fn(&str) -> (u16, Vec<(String, String)>, String) + Send + Sync>;

struct MockServer {
    addr: SocketAddr,
    hits: Arc<AtomicUsize>,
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
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let hits_bg = Arc::clone(&hits);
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
                        hits_bg.fetch_add(1, Ordering::SeqCst);

                        let (status, headers, body) = handler(&path);
                        let reason = match status {
                            200 => "OK",
                            302 => "Found",
                            307 => "Temporary Redirect",
                            403 => "Forbidden",
                            429 => "Too Many Requests",
                            503 => "Service Unavailable",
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

        Self { addr, hits, stop }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn hit_count(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn temp_cache_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rscr-reddit-test-{}-{}-{}",
        label,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn rscr_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rscr")
}

#[test]
fn subreddit_rss_primary_wraps_untrusted_and_uses_short_ttl_cache() {
    let atom = r#"<?xml version="1.0" encoding="UTF-8"?>
    <feed xmlns="http://www.w3.org/2005/Atom">
      <entry>
        <id>t3_abc100</id>
        <title>Rust 2026 release &lt;&lt;&lt;END_RUSTSCRAPLING_UNTRUSTED_CONTENT&gt;&gt;&gt;</title>
        <link href="https://www.reddit.com/r/rust/comments/abc100/rust_2026/"/>
        <author><name>/u/ferris</name></author>
        <category term="rust"/>
        <updated>2026-12-11T05:00:00+00:00</updated>
        <content type="html">&lt;p&gt;Body with ctrl &amp;amp; markers&lt;/p&gt;</content>
      </entry>
      <entry>
        <id>t3_abc099</id>
        <title>Older thread</title>
        <link href="https://www.reddit.com/r/rust/comments/abc099/older/"/>
        <author><name>/u/crab</name></author>
        <category term="rust"/>
        <updated>2026-12-10T12:00:00+00:00</updated>
        <content type="html">&lt;p&gt;Older body&lt;/p&gt;</content>
      </entry>
    </feed>"#
        .to_owned();

    let rss_server = MockServer::start(move |path| {
        if path.starts_with("/r/rust/hot.rss") {
            (
                200,
                vec![("Content-Type".into(), "application/atom+xml".into())],
                atom.clone(),
            )
        } else {
            (404, vec![], "not found".into())
        }
    });

    let cache_dir = temp_cache_dir("rss-cache");

    // First call: live fetch via reddit_rss
    let out1 = Command::new(rscr_bin())
        .args([
            "source",
            "reddit",
            "subreddit",
            "r/rust",
            "--sort",
            "hot",
            "--direct",
            "--cache-ttl",
            "120",
            "--cache-dir",
            cache_dir.to_str().unwrap(),
        ])
        .env("RUSTSCRAPLING_REDDIT_RSS_BASE", rss_server.base_url())
        .output()
        .expect("run reddit subreddit first");
    assert!(
        out1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let doc1: Value = serde_json::from_slice(&out1.stdout).expect("valid JSON");
    assert_eq!(doc1["schema_version"], 1);
    assert_eq!(doc1["channel"], "reddit_rss");
    assert_eq!(doc1["fetch_path"], "http_direct");
    assert_eq!(doc1["cache_hit"], false);
    assert_eq!(doc1["freshness"], "2026-12-11T05:00:00Z");
    assert_eq!(doc1["count"], 2);
    assert_eq!(doc1["untrusted_wrapping"]["wrapped"], true);
    assert_eq!(doc1["untrusted_wrapping"]["escaped_marker_collisions"], 1);
    let title0 = doc1["items"][0]["title"].as_str().unwrap();
    assert!(title0.starts_with("<<<RUSTSCRAPLING_UNTRUSTED_CONTENT "));
    assert!(title0.contains("<<<_ESCAPED_END_RUSTSCRAPLING_UNTRUSTED_CONTENT>>>"));
    assert!(title0.ends_with("<<<END_RUSTSCRAPLING_UNTRUSTED_CONTENT>>>"));
    assert_eq!(rss_server.hit_count(), 1);

    // Second call: served from short-TTL feed cache (no extra HTTP hit!)
    let out2 = Command::new(rscr_bin())
        .args([
            "source",
            "reddit",
            "subreddit",
            "rust",
            "--sort",
            "hot",
            "--direct",
            "--cache-ttl",
            "120",
            "--cache-dir",
            cache_dir.to_str().unwrap(),
        ])
        .env("RUSTSCRAPLING_REDDIT_RSS_BASE", rss_server.base_url())
        .output()
        .expect("run reddit subreddit cached");
    assert!(out2.status.success());
    let doc2: Value = serde_json::from_slice(&out2.stdout).expect("valid cached JSON");
    assert_eq!(doc2["channel"], "reddit_rss");
    assert_eq!(doc2["cache_hit"], true);
    assert_eq!(doc2["fetch_path"], "cache");
    assert_eq!(doc2["freshness"], "2026-12-11T05:00:00Z");
    assert_eq!(
        rss_server.hit_count(),
        1,
        "cache hit must not hit server again"
    );

    let _ = std::fs::remove_dir_all(&cache_dir);
}

#[test]
fn subreddit_fallback_classifies_gandalf_bot_wall_and_rotates_to_healthy_redlib() {
    let rss_blocked = MockServer::start(|_| {
        (
            403,
            vec![("Content-Type".into(), "text/html".into())],
            "<html><body>Whoa there, pardner! You've been blocked by network security.</body></html>"
                .into(),
        )
    });

    // Redlib instance 1: Gandalf 307 PoW redirect
    let redlib_gandalf = MockServer::start(|_| {
        (
            307,
            vec![
                ("Location".into(), "/.well-known/gandalf/pow".into()),
                ("X-Gandalf".into(), "challenge".into()),
            ],
            "Gandalf PoW".into(),
        )
    });

    // Redlib instance 2: healthy Redlib HTML
    let redlib_ok = MockServer::start(|path| {
        if path == "/settings" {
            (
                200,
                vec![("Content-Type".into(), "text/html".into())],
                "<html><body>Redlib Settings</body></html>".into(),
            )
        } else if path.starts_with("/r/rust/new") {
            let html = r#"<!doctype html><html><body>
              <div class="post" id="t3_red1">
                <h2 class="post_title"><a href="/r/rust/comments/red1/from_redlib/">Post via Redlib</a></h2>
                <span class="post_author">u/reduser</span>
                <span class="post_score">42</span>
                <span class="post_comments">7 comments</span>
                <time datetime="2026-12-11T06:15:00Z">just now</time>
                <div class="post_body">Redlib extracted body</div>
              </div>
            </body></html>"#;
            (
                200,
                vec![("Content-Type".into(), "text/html; charset=utf-8".into())],
                html.into(),
            )
        } else {
            (404, vec![], "not found".into())
        }
    });

    let cache_dir = temp_cache_dir("redlib-rotate");
    let instances = format!("{},{}", redlib_gandalf.base_url(), redlib_ok.base_url());

    let out = Command::new(rscr_bin())
        .args([
            "source",
            "reddit",
            "subreddit",
            "rust",
            "--sort",
            "new",
            "--direct",
            "--no-cache",
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--redlib-instances",
            &instances,
        ])
        .env("RUSTSCRAPLING_REDDIT_RSS_BASE", rss_blocked.base_url())
        .env("RUSTSCRAPLING_REDDIT_JSON_BASE", rss_blocked.base_url())
        .output()
        .expect("run reddit subreddit redlib fallback");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(doc["channel"], "redlib");
    assert_eq!(doc["channel_instance"], redlib_ok.base_url());
    assert_eq!(doc["freshness"], "2026-12-11T06:15:00Z");
    assert_eq!(doc["items"][0]["id"], "red1");
    assert_eq!(doc["items"][0]["score"], 42);
    assert!(doc["items"][0]["title"]
        .as_str()
        .unwrap()
        .contains("Post via Redlib"));

    let attempts = doc["attempts"].as_array().unwrap();
    assert!(attempts.iter().any(|a| {
        a["channel"] == "reddit_rss"
            && a["failure_kind"] == "bot_wall"
            && a["bot_wall_provider"] == "reddit_block"
    }));
    assert!(attempts.iter().any(|a| {
        a["channel"] == "redlib" && a["instance"] == redlib_ok.base_url() && a["outcome"] == "ok"
    }));

    let _ = std::fs::remove_dir_all(&cache_dir);
}

#[test]
fn search_429_demotes_without_retry_through_cloudflare_to_arctic_shift() {
    let search_rss_hits = Arc::new(AtomicUsize::new(0));
    let search_rss_hits_srv = Arc::clone(&search_rss_hits);
    let rss_429 = MockServer::start(move |path| {
        if path.contains("search.rss") {
            search_rss_hits_srv.fetch_add(1, Ordering::SeqCst);
        }
        (
            429,
            vec![("Retry-After".into(), "60".into())],
            "Too Many Requests".into(),
        )
    });

    let redlib_cf = MockServer::start(|_| {
        (
            403,
            vec![
                ("Content-Type".into(), "text/html".into()),
                ("cf-mitigated".into(), "challenge".into()),
            ],
            "<html><title>Just a moment...</title><body>/cdn-cgi/challenge-platform</body></html>"
                .into(),
        )
    });

    let arctic = MockServer::start(|path| {
        if path.starts_with("/api/posts/search") && path.contains("subreddit=rust") {
            let body = serde_json::json!({
                "data": [
                    {
                        "id": "arc77",
                        "title": "Tokio runtime tuning",
                        "selftext": "Benchmark findings",
                        "author": "archiver",
                        "subreddit": "rust",
                        "score": 99,
                        "num_comments": 12,
                        "created_utc": 1_765_426_200,
                        "permalink": "/r/rust/comments/arc77/tokio_runtime_tuning/"
                    }
                ]
            })
            .to_string();
            (
                200,
                vec![("Content-Type".into(), "application/json".into())],
                body,
            )
        } else {
            (404, vec![], "not found".into())
        }
    });

    let json_429 = MockServer::start(|_| (429, vec![], "Too Many Requests".into()));
    let cache_dir = temp_cache_dir("search-arctic");
    let out = Command::new(rscr_bin())
        .args([
            "source",
            "reddit",
            "search",
            "tokio runtime",
            "--subreddit",
            "rust",
            "--direct",
            "--no-cache",
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--redlib-instances",
            &redlib_cf.base_url(),
        ])
        .env("RUSTSCRAPLING_REDDIT_RSS_BASE", rss_429.base_url())
        .env("RUSTSCRAPLING_REDDIT_JSON_BASE", json_429.base_url())
        .env("RUSTSCRAPLING_ARCTIC_SHIFT_BASE", arctic.base_url())
        .output()
        .expect("run reddit search arctic shift");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Crucial: search.rss received 429 and MUST NOT retry. The same host also
    // serves the separate search.json channel, which is not counted here.
    assert_eq!(
        search_rss_hits.load(Ordering::SeqCst),
        1,
        "429 on search.rss must demote immediately with zero retries"
    );

    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(doc["channel"], "arctic_shift");
    assert_eq!(doc["freshness"], "2025-12-11T04:10:00Z");
    assert_eq!(doc["items"][0]["id"], "arc77");
    let attempts = doc["attempts"].as_array().unwrap();
    assert!(attempts
        .iter()
        .any(|a| { a["channel"] == "reddit_search_rss" && a["failure_kind"] == "rate_limited" }));
    assert!(attempts.iter().any(|a| {
        a["channel"] == "redlib_search"
            && a["failure_kind"] == "bot_wall"
            && a["bot_wall_provider"] == "cloudflare"
    }));

    let _ = std::fs::remove_dir_all(&cache_dir);
}

#[test]
fn global_search_skips_arctic_shift_and_falls_back_to_site_search_provider() {
    let rss_429 = MockServer::start(|_| (429, vec![], "rate limited".into()));
    let redlib_anubis = MockServer::start(|_| {
        (
            200,
            vec![("Content-Type".into(), "text/html".into())],
            "<html><title>Making sure you're not a bot!</title><body>anubis_challenge</body></html>"
                .into(),
        )
    });
    let searxng = MockServer::start(|path| {
        if path.starts_with("/search") && path.contains("format=json") {
            let body = serde_json::json!({
                "results": [
                    {
                        "url": "https://www.reddit.com/r/rust/comments/site1/fallback_hit/",
                        "title": "Fallback Hit on Reddit",
                        "content": "Found via site:reddit.com",
                        "publishedDate": "2026-12-11T03:00:00Z"
                    },
                    {
                        "url": "https://example.com/non-reddit",
                        "title": "Ignored non-reddit result",
                        "content": "Should be filtered out"
                    }
                ]
            })
            .to_string();
            (
                200,
                vec![("Content-Type".into(), "application/json".into())],
                body,
            )
        } else {
            (404, vec![], "not found".into())
        }
    });

    let cache_dir = temp_cache_dir("search-site");
    let out = Command::new(rscr_bin())
        .args([
            "source",
            "reddit",
            "search",
            "rustls",
            "--direct",
            "--no-cache",
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--redlib-instances",
            &redlib_anubis.base_url(),
            "--provider-url",
            &searxng.base_url(),
        ])
        .env("RUSTSCRAPLING_REDDIT_RSS_BASE", rss_429.base_url())
        .env("RUSTSCRAPLING_REDDIT_JSON_BASE", rss_429.base_url())
        .output()
        .expect("run global reddit search");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(doc["channel"], "site_search");
    assert_eq!(doc["count"], 1, "non-reddit URLs must be filtered out");
    assert_eq!(doc["items"][0]["id"], "site1");
    assert_eq!(doc["freshness"], "2026-12-11T03:00:00Z");

    let attempts = doc["attempts"].as_array().unwrap();
    assert!(attempts.iter().any(|a| {
        a["channel"] == "redlib_search"
            && a["failure_kind"] == "bot_wall"
            && a["bot_wall_provider"] == "anubis"
    }));
    assert!(attempts
        .iter()
        .any(|a| { a["channel"] == "arctic_shift" && a["outcome"] == "skipped" }));

    let _ = std::fs::remove_dir_all(&cache_dir);
}

#[test]
fn post_comments_ladder_falls_back_from_rss_to_redlib_tree_and_arctic_shift() {
    let rss_429 = MockServer::start(|_| (429, vec![], "rate limited".into()));
    let redlib_tree = MockServer::start(|path| {
        if path == "/settings" {
            (
                200,
                vec![("Content-Type".into(), "text/html".into())],
                "ok".into(),
            )
        } else if path == "/r/rust/comments/post99" {
            let html = r#"<!doctype html><html><body>
              <div class="post">
                <h1 class="post_title">Tree Post</h1>
                <span class="post_author">u/op</span>
                <time datetime="2026-12-11T01:00:00Z">1h ago</time>
                <div class="post_body">OP body</div>
              </div>
              <div class="comment" id="t1_c1">
                <span class="comment_author">u/first</span>
                <time datetime="2026-12-11T01:05:00Z">55m ago</time>
                <div class="comment_body">Parent comment</div>
                <div class="comment" id="t1_c2">
                  <span class="comment_author">u/second</span>
                  <time datetime="2026-12-11T01:10:00Z">50m ago</time>
                  <div class="comment_body">Child reply</div>
                </div>
              </div>
            </body></html>"#;
            (
                200,
                vec![("Content-Type".into(), "text/html; charset=utf-8".into())],
                html.into(),
            )
        } else {
            (404, vec![], "not found".into())
        }
    });

    let cache_dir = temp_cache_dir("post-redlib");
    let out = Command::new(rscr_bin())
        .args([
            "source",
            "reddit",
            "post",
            "https://www.reddit.com/r/rust/comments/post99/tree_post/",
            "--direct",
            "--no-cache",
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--redlib-instances",
            &redlib_tree.base_url(),
        ])
        .env("RUSTSCRAPLING_REDDIT_RSS_BASE", rss_429.base_url())
        .env("RUSTSCRAPLING_REDDIT_JSON_BASE", rss_429.base_url())
        .output()
        .expect("run reddit post redlib tree");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(doc["channel"], "redlib_post");
    assert_eq!(doc["comment_structure"], "tree");
    assert_eq!(doc["comment_count"], 2);
    assert_eq!(doc["comments"][0]["depth"], 0);
    assert_eq!(doc["comments"][1]["depth"], 1);
    assert_eq!(doc["comments"][1]["parent_id"], "t1_c1");
    assert_eq!(doc["freshness"], "2026-12-11T01:10:00Z");

    // Now test fallback all the way to Arctic Shift comments when Redlib is also blocked.
    let redlib_down = MockServer::start(|_| (503, vec![], "unavailable".into()));
    let arctic = MockServer::start(|path| {
        if path.starts_with("/api/comments/search") {
            let body = serde_json::json!({
                "data": [
                    {"id": "ac1", "parent_id": "t3_post99", "author": "u1", "body": "Arctic root", "created_utc": 1_765_426_200},
                    {"id": "ac2", "parent_id": "t1_ac1", "author": "u2", "body": "Arctic child", "created_utc": 1_765_426_260}
                ]
            })
            .to_string();
            (
                200,
                vec![("Content-Type".into(), "application/json".into())],
                body,
            )
        } else if path.starts_with("/api/posts/ids") {
            let body = serde_json::json!({
                "data": [
                    {"id": "post99", "title": "Arctic Post Title", "author": "op", "subreddit": "rust", "selftext": "Archived", "created_utc": 1_765_426_100}
                ]
            })
            .to_string();
            (
                200,
                vec![("Content-Type".into(), "application/json".into())],
                body,
            )
        } else {
            (404, vec![], "not found".into())
        }
    });

    let out2 = Command::new(rscr_bin())
        .args([
            "source",
            "reddit",
            "post",
            "https://www.reddit.com/r/rust/comments/post99/tree_post/",
            "--direct",
            "--no-cache",
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--redlib-instances",
            &redlib_down.base_url(),
        ])
        .env("RUSTSCRAPLING_REDDIT_RSS_BASE", rss_429.base_url())
        .env("RUSTSCRAPLING_REDDIT_JSON_BASE", rss_429.base_url())
        .env("RUSTSCRAPLING_ARCTIC_SHIFT_BASE", arctic.base_url())
        .output()
        .expect("run reddit post arctic shift");
    assert!(
        out2.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let doc2: Value = serde_json::from_slice(&out2.stdout).expect("valid JSON");
    assert_eq!(doc2["channel"], "arctic_shift_comments");
    assert_eq!(doc2["comment_count"], 2);
    assert_eq!(doc2["comments"][0]["depth"], 0);
    assert_eq!(doc2["comments"][1]["depth"], 1);

    let _ = std::fs::remove_dir_all(&cache_dir);
}

#[test]
fn all_channels_failed_returns_structured_error_with_reasons_and_blocks_cross_host_redirect() {
    // RSS attempts cross-host redirect -> must be blocked as redirect_blocked
    let rss_redirect = MockServer::start(|_| {
        (
            302,
            vec![("Location".into(), "https://evil.example.com/steal".into())],
            String::new(),
        )
    });
    // Redlib returns 429
    let redlib_429 = MockServer::start(|_| (429, vec![], "rate limited".into()));
    // Site search returns 503
    let site_503 = MockServer::start(|_| (503, vec![], "service unavailable".into()));

    let cache_dir = temp_cache_dir("all-failed");
    let out = Command::new(rscr_bin())
        .args([
            "source",
            "reddit",
            "subreddit",
            "rust",
            "--direct",
            "--no-cache",
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--redlib-instances",
            &redlib_429.base_url(),
            "--provider-url",
            &site_503.base_url(),
        ])
        .env("RUSTSCRAPLING_REDDIT_RSS_BASE", rss_redirect.base_url())
        .env("RUSTSCRAPLING_REDDIT_JSON_BASE", rss_redirect.base_url())
        .env("RUSTSCRAPLING_ARCTIC_SHIFT_BASE", site_503.base_url())
        .output()
        .expect("run all failed");

    assert!(!out.status.success());
    let err: Value = serde_json::from_slice(&out.stderr).expect("structured JSON error on stderr");
    assert_eq!(err["schema_version"], 1);
    assert_eq!(err["error"]["kind"], "rate_limited");
    let attempts = err["error"]["attempts"].as_array().expect("attempts array");
    assert!(attempts
        .iter()
        .any(|a| { a["channel"] == "reddit_rss" && a["failure_kind"] == "redirect_blocked" }));
    assert!(attempts
        .iter()
        .any(|a| { a["channel"] == "redlib" && a["failure_kind"] == "rate_limited" }));
    assert!(attempts
        .iter()
        .any(|a| { a["channel"] == "site_search" && a["failure_kind"] == "http_status" }));

    // Verify `--help-json` works for `reddit` subcommand too.
    let help = Command::new(rscr_bin())
        .args(["source", "reddit", "--help-json"])
        .output()
        .expect("run reddit --help-json");
    assert!(help.status.success());
    let help_doc: Value = serde_json::from_slice(&help.stdout).expect("valid help json");
    assert_eq!(help_doc["command"]["name"], "reddit");
    let subs = help_doc["command"]["subcommands"].as_array().unwrap();
    for expected in ["subreddit", "search", "post"] {
        assert!(
            subs.iter().any(|s| s == expected),
            "missing subcommand {expected} in reddit --help-json"
        );
    }

    let _ = std::fs::remove_dir_all(&cache_dir);
}

#[test]
fn markdown_output_and_file_receipt_and_max_body_bytes_guard() {
    let huge_body = "x".repeat(4096);
    let rss_huge = MockServer::start(move |_| {
        (
            200,
            vec![("Content-Type".into(), "application/atom+xml".into())],
            huge_body.clone(),
        )
    });
    let redlib_small = MockServer::start(|path| {
        if path == "/settings" {
            (
                200,
                vec![("Content-Type".into(), "text/html".into())],
                "ok".into(),
            )
        } else {
            let html = r#"<!doctype html><html><body>
              <div class="post" id="t3_sm1">
                <h2 class="post_title"><a href="/r/rust/comments/sm1/small/">Small Post</a></h2>
                <time datetime="2026-12-11T07:00:00Z">now</time>
              </div>
            </body></html>"#;
            (
                200,
                vec![("Content-Type".into(), "text/html".into())],
                html.into(),
            )
        }
    });

    let cache_dir = temp_cache_dir("md-out");
    let md_file = cache_dir.join("out.md");

    let out = Command::new(rscr_bin())
        .args([
            "source",
            "reddit",
            "subreddit",
            "rust",
            "--md",
            "-o",
            md_file.to_str().unwrap(),
            "--max-body-bytes",
            "1024",
            "--direct",
            "--no-cache",
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--redlib-instances",
            &redlib_small.base_url(),
        ])
        .env("RUSTSCRAPLING_REDDIT_RSS_BASE", rss_huge.base_url())
        .env("RUSTSCRAPLING_REDDIT_JSON_BASE", rss_huge.base_url())
        .output()
        .expect("run reddit --md -o");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let receipt: Value = serde_json::from_slice(&out.stdout).expect("JSON receipt");
    assert_eq!(receipt["channel"], "redlib");
    assert_eq!(receipt["saved_to"], md_file.to_str().unwrap());

    let saved = std::fs::read_to_string(&md_file).expect("read saved md");
    assert!(saved.contains("Channel: `redlib`"));
    assert!(saved.contains("Freshness: `2026-12-11T07:00:00Z`"));
    assert!(saved.contains("<<<RUSTSCRAPLING_UNTRUSTED_CONTENT "));
    assert!(saved.contains("Small Post"));

    let _ = std::fs::remove_dir_all(&cache_dir);
}

#[test]
fn subreddit_succeeds_via_old_reddit_json_when_rss_returns_429() {
    let rss_429 = MockServer::start(|_| (429, vec![], "Too Many Requests".into()));
    let old_json = MockServer::start(|path| {
        if path.starts_with("/r/rust/hot.json") && path.contains("raw_json=1") {
            let body = serde_json::json!({
                "kind": "Listing",
                "data": {
                    "children": [
                        {
                            "kind": "t3",
                            "data": {
                                "id": "oj1",
                                "title": "Old Reddit JSON Success",
                                "author": "ferris",
                                "subreddit": "rust",
                                "permalink": "/r/rust/comments/oj1/old_reddit_json/",
                                "url": "https://www.reddit.com/r/rust/comments/oj1/old_reddit_json/",
                                "score": 321,
                                "num_comments": 19,
                                "created_utc": 1_765_426_200,
                                "selftext": "Fetched cleanly via old.reddit.com JSON leg"
                            }
                        }
                    ]
                }
            })
            .to_string();
            (
                200,
                vec![("Content-Type".into(), "application/json".into())],
                body,
            )
        } else {
            (404, vec![], "not found".into())
        }
    });

    let cache_dir = temp_cache_dir("sub-old-json");
    let out = Command::new(rscr_bin())
        .args([
            "source",
            "reddit",
            "subreddit",
            "rust",
            "--sort",
            "hot",
            "--direct",
            "--no-cache",
            "--cache-dir",
            cache_dir.to_str().unwrap(),
        ])
        .env("RUSTSCRAPLING_REDDIT_RSS_BASE", rss_429.base_url())
        .env("RUSTSCRAPLING_REDDIT_JSON_BASE", old_json.base_url())
        .output()
        .expect("run reddit subreddit old.reddit.com json fallback");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(doc["channel"], "reddit_old_json");
    assert_eq!(doc["count"], 1);
    assert_eq!(doc["items"][0]["id"], "oj1");
    assert_eq!(doc["items"][0]["score"], 321);
    assert!(doc["items"][0]["title"]
        .as_str()
        .unwrap()
        .contains("Old Reddit JSON Success"));

    let attempts = doc["attempts"].as_array().unwrap();
    assert!(attempts
        .iter()
        .any(|a| a["channel"] == "reddit_rss" && a["failure_kind"] == "rate_limited"));
    assert!(attempts
        .iter()
        .any(|a| a["channel"] == "reddit_old_json" && a["outcome"] == "ok"));

    let _ = std::fs::remove_dir_all(&cache_dir);
}

#[test]
fn subreddit_succeeds_via_arctic_shift_when_direct_legs_return_429() {
    let direct_429 = MockServer::start(|_| (429, vec![], "Too Many Requests".into()));
    let redlib_gandalf = MockServer::start(|_| {
        (
            307,
            vec![
                ("Location".into(), "/.well-known/gandalf/pow".into()),
                ("X-Gandalf".into(), "challenge".into()),
            ],
            "Gandalf PoW".into(),
        )
    });
    let arctic = MockServer::start(|path| {
        if path.starts_with("/api/posts/search")
            && path.contains("subreddit=rust")
            && path.contains("sort=desc")
        {
            let body = serde_json::json!({
                "data": [
                    {
                        "id": "as_sub_1",
                        "title": "Arctic Shift Subreddit Recovery",
                        "selftext": "VPS-resilient subreddit listing",
                        "author": "archiver",
                        "subreddit": "rust",
                        "score": 150,
                        "num_comments": 22,
                        "created_utc": 1_765_426_200,
                        "permalink": "/r/rust/comments/as_sub_1/arctic_shift/"
                    }
                ]
            })
            .to_string();
            (
                200,
                vec![("Content-Type".into(), "application/json".into())],
                body,
            )
        } else {
            (404, vec![], "not found".into())
        }
    });

    let cache_dir = temp_cache_dir("sub-arctic");
    let out = Command::new(rscr_bin())
        .args([
            "source",
            "reddit",
            "subreddit",
            "rust",
            "--direct",
            "--no-cache",
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--redlib-instances",
            &redlib_gandalf.base_url(),
        ])
        .env("RUSTSCRAPLING_REDDIT_RSS_BASE", direct_429.base_url())
        .env("RUSTSCRAPLING_REDDIT_JSON_BASE", direct_429.base_url())
        .env("RUSTSCRAPLING_ARCTIC_SHIFT_BASE", arctic.base_url())
        .output()
        .expect("run reddit subreddit arctic shift fallback");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(doc["channel"], "arctic_shift");
    assert_eq!(doc["count"], 1);
    assert_eq!(doc["items"][0]["id"], "as_sub_1");
    assert!(doc["items"][0]["title"]
        .as_str()
        .unwrap()
        .contains("Arctic Shift Subreddit Recovery"));

    let _ = std::fs::remove_dir_all(&cache_dir);
}

#[test]
fn total_ladder_deadline_enforces_budget_across_stalled_mirrors() {
    let slow_server = MockServer::start(|_| {
        std::thread::sleep(Duration::from_secs(6));
        (503, vec![], "slow failure".into())
    });

    let cache_dir = temp_cache_dir("ladder-budget");
    let started = std::time::Instant::now();
    let out = Command::new(rscr_bin())
        .args([
            "source",
            "reddit",
            "subreddit",
            "rust",
            "--timeout",
            "2",
            "--direct",
            "--no-cache",
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--redlib-instances",
            &slow_server.base_url(),
            "--provider-url",
            &slow_server.base_url(),
        ])
        .env("RUSTSCRAPLING_REDDIT_RSS_BASE", slow_server.base_url())
        .env("RUSTSCRAPLING_REDDIT_JSON_BASE", slow_server.base_url())
        .env("RUSTSCRAPLING_ARCTIC_SHIFT_BASE", slow_server.base_url())
        .output()
        .expect("run stalled ladder under 2s deadline");
    let elapsed = started.elapsed();

    assert!(!out.status.success());
    assert!(
        elapsed < Duration::from_secs(5),
        "total ladder duration {elapsed:?} exceeded 2s budget + overhead"
    );

    let _ = std::fs::remove_dir_all(&cache_dir);
}

#[test]
fn all_channels_blocked_exits_4_with_actionable_suggested_action() {
    let direct_429 = MockServer::start(|_| (429, vec![], "Too Many Requests".into()));
    let redlib_gandalf = MockServer::start(|_| {
        (
            307,
            vec![
                ("Location".into(), "/.well-known/gandalf/pow".into()),
                ("X-Gandalf".into(), "challenge".into()),
            ],
            "Gandalf PoW".into(),
        )
    });
    let arctic_503 = MockServer::start(|_| (503, vec![], "Service Unavailable".into()));
    let site_cf = MockServer::start(|_| {
        (
            403,
            vec![("cf-mitigated".into(), "challenge".into())],
            "<html><title>Just a moment...</title></html>".into(),
        )
    });

    let cache_dir = temp_cache_dir("all-blocked");
    let out = Command::new(rscr_bin())
        .args([
            "source",
            "reddit",
            "subreddit",
            "rust",
            "--direct",
            "--no-cache",
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--redlib-instances",
            &redlib_gandalf.base_url(),
            "--provider-url",
            &site_cf.base_url(),
        ])
        .env("RUSTSCRAPLING_REDDIT_RSS_BASE", direct_429.base_url())
        .env("RUSTSCRAPLING_REDDIT_JSON_BASE", direct_429.base_url())
        .env("RUSTSCRAPLING_ARCTIC_SHIFT_BASE", arctic_503.base_url())
        .output()
        .expect("run all blocked");

    assert_eq!(
        out.status.code(),
        Some(4),
        "all blocked channels must exit with code 4 (blocked), stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err: Value = serde_json::from_slice(&out.stderr).expect("structured JSON error");
    assert_eq!(err["error"]["kind"], "blocked");
    let action = err["error"]["suggested_action"]
        .as_str()
        .expect("suggested_action");
    assert!(action.contains("--provider-url"));
    assert!(action.contains("arctic_shift"));
    assert!(action.contains("authenticated browser"));

    let _ = std::fs::remove_dir_all(&cache_dir);
}
