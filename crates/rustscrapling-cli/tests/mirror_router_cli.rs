//! Deterministic local mock-server integration tests for Mirror & Native Endpoint Router (Issue #303):
//! - X (Twitter) URL routing with automatic failover (503 on FxTwitter -> 200 on Syndication)
//! - Reddit thread URL routing to `.json` with post body + comment tree extraction
//! - Hacker News (Algolia JSON), arXiv (Atom XML), and GitHub (raw) native endpoint routing
//! - `RUSTSCRAPLING_MIRROR_CONFIG` env loading and `--no-mirror` override
//! - Invalid `--mirror-config` TOML typed error handling

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::Value;

struct MockResponse {
    status_line: &'static str,
    content_type: &'static str,
    body: String,
}

fn spawn_mock_server<F>(expected_requests: usize, handler: F) -> (String, Arc<Mutex<Vec<String>>>)
where
    F: Fn(&str) -> MockResponse + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind localhost");
    let addr = listener.local_addr().unwrap();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_clone = Arc::clone(&recorded);
    let handler = Arc::new(handler);

    thread::spawn(move || {
        for _ in 0..expected_requests {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            let raw = String::from_utf8_lossy(&buf[..n]);
            let path = raw
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/")
                .to_owned();
            recorded_clone.lock().unwrap().push(path.clone());
            let resp = handler(&path);
            let wire = format!(
                "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp.status_line,
                resp.content_type,
                resp.body.len(),
                resp.body
            );
            let _ = stream.write_all(wire.as_bytes());
        }
    });

    (format!("http://{addr}"), recorded)
}

fn write_temp_toml(name: &str, content: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rscr-mirror-router-test-{}-{}",
        std::process::id(),
        name
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("mirrors.toml");
    std::fs::write(&path, content).expect("write mirror toml");
    path
}

#[test]
fn x_url_routes_through_mirror_and_fails_over_on_503() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let (mock_base, reqs) = spawn_mock_server(2, |path| {
        if path.starts_with("/fx/") {
            MockResponse {
                status_line: "503 Service Unavailable",
                content_type: "application/json",
                body: r#"{"error":"upstream busy"}"#.to_owned(),
            }
        } else if path.starts_with("/syndication?") {
            MockResponse {
                status_line: "200 OK",
                content_type: "application/json",
                body: r#"{"text":"RustScrapling mirror router avoids login walls safely.","user":{"name":"Rust Lang","screen_name":"rustlang"},"created_at":"2026-12-10T09:00:00Z"}"#.to_owned(),
            }
        } else {
            MockResponse {
                status_line: "404 Not Found",
                content_type: "text/plain",
                body: "not found".to_owned(),
            }
        }
    });

    let toml = format!(
        r#"
replace_builtins = true
cooldown_secs = 60
failure_threshold = 1

[[mirrors]]
id = "fxtwitter"
platform = "x"
template = "{mock_base}/fx/{{user}}/status/{{id}}"
format = "fxtwitter_json"
priority = 10

[[mirrors]]
id = "twitter_syndication"
platform = "x"
template = "{mock_base}/syndication?id={{id}}"
format = "syndication_json"
priority = 20
"#
    );
    let cfg_path = write_temp_toml("x-failover", &toml);

    let out = Command::new(bin)
        .args([
            "auto",
            "https://x.com/rustlang/status/1888888888888888888",
            "--mirror-config",
            cfg_path.to_str().unwrap(),
            "--direct",
        ])
        .output()
        .expect("run auto with mirror-config");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(doc["mirror_routed"], true);
    assert_eq!(doc["mirror_id"], "twitter_syndication");
    assert_eq!(doc["mirror_platform"], "x");
    assert_eq!(doc["metadata"]["mirror_routed"], true);
    assert_eq!(doc["metadata"]["mirror_id"], "twitter_syndication");
    assert!(doc["content"]["markdown"]
        .as_str()
        .unwrap_or("")
        .contains("RustScrapling mirror router avoids login walls safely."));

    let attempts = doc["mirror_attempts"].as_array().expect("mirror_attempts");
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0]["mirror_id"], "fxtwitter");
    assert_eq!(attempts[0]["status"], 503);
    assert_eq!(attempts[0]["success"], false);
    assert_eq!(attempts[1]["mirror_id"], "twitter_syndication");
    assert_eq!(attempts[1]["status"], 200);
    assert_eq!(attempts[1]["success"], true);

    let recorded = reqs.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0], "/fx/rustlang/status/1888888888888888888");
    assert_eq!(recorded[1], "/syndication?id=1888888888888888888");
}

#[test]
fn reddit_hn_arxiv_github_native_endpoints_route_and_extract() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let (mock_base, _reqs) = spawn_mock_server(4, |path| {
        if path.starts_with("/reddit/") {
            MockResponse {
                status_line: "200 OK",
                content_type: "application/json",
                body: r#"[{"data":{"children":[{"data":{"title":"Zero-copy HTML parsing in Rust","subreddit_name_prefixed":"r/rust","author":"ferris","score":314,"selftext":"Arena allocation cuts memory overhead dramatically."}}]}},{"data":{"children":[{"kind":"t1","data":{"author":"crab_dev","score":42,"body":"Benchmarks look super clean!"}}]}}]"#.to_owned(),
            }
        } else if path.starts_with("/hn/items/") {
            MockResponse {
                status_line: "200 OK",
                content_type: "application/json",
                body: r#"{"id":42000001,"title":"Show HN: Login-free Mirror Router","author":"builder","points":256,"children":[{"author":"reader","text":"<p>Works without cookies.</p>","children":[]}]}"#.to_owned(),
            }
        } else if path.starts_with("/arxiv/query") {
            MockResponse {
                status_line: "200 OK",
                content_type: "application/atom+xml",
                body: r#"<feed><entry><title>Structured Web Extraction at Scale</title><summary>We evaluate deterministic mirror routing across academic and technical archives.</summary><published>2026-01-15T00:00:00Z</published><author><name>Ada Lovelace</name></author></entry></feed>"#.to_owned(),
            }
        } else if path.starts_with("/gh-raw/") {
            MockResponse {
                status_line: "200 OK",
                content_type: "text/plain; charset=utf-8",
                body: "# RustScrapling\nFast native scraping engine in Rust.\n".to_owned(),
            }
        } else {
            MockResponse {
                status_line: "404 Not Found",
                content_type: "text/plain",
                body: "not found".to_owned(),
            }
        }
    });

    let toml = format!(
        r#"
replace_builtins = true

[[mirrors]]
id = "reddit_json"
platform = "reddit"
template = "{mock_base}/reddit{{path_trimmed}}.json"
format = "reddit_json"
priority = 10

[[mirrors]]
id = "hn_algolia"
platform = "hn"
template = "{mock_base}/hn/items/{{id}}"
format = "hn_algolia_json"
priority = 10

[[mirrors]]
id = "arxiv_api"
platform = "arxiv"
template = "{mock_base}/arxiv/query?id_list={{id}}"
format = "arxiv_atom"
priority = 10

[[mirrors]]
id = "github_raw"
platform = "github"
match_kind = "blob"
template = "{mock_base}/gh-raw/{{owner}}/{{repo}}/{{ref}}/{{file_path}}"
format = "raw_text"
priority = 10
"#
    );
    let cfg_path = write_temp_toml("multi-platform", &toml);
    let cfg_arg = cfg_path.to_str().unwrap();

    // 1. Reddit thread
    let out_reddit = Command::new(bin)
        .args([
            "auto",
            "https://www.reddit.com/r/rust/comments/1xyz/zero_copy/",
            "--mirror-config",
            cfg_arg,
            "--direct",
        ])
        .output()
        .expect("run reddit");
    assert!(
        out_reddit.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_reddit.stderr)
    );
    let reddit_doc: Value = serde_json::from_slice(&out_reddit.stdout).unwrap();
    assert_eq!(reddit_doc["mirror_id"], "reddit_json");
    let reddit_md = reddit_doc["content"]["markdown"].as_str().unwrap_or("");
    assert!(reddit_md.contains("Zero-copy HTML parsing in Rust"));
    assert!(reddit_md.contains("Benchmarks look super clean!"));

    // 2. Hacker News item
    let out_hn = Command::new(bin)
        .args([
            "auto",
            "--tier",
            "http",
            "https://news.ycombinator.com/item?id=42000001",
            "--mirror-config",
            cfg_arg,
            "--direct",
        ])
        .output()
        .expect("run hn");
    assert!(
        out_hn.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_hn.stderr)
    );
    let hn_doc: Value = serde_json::from_slice(&out_hn.stdout).unwrap();
    assert_eq!(hn_doc["mirror_id"], "hn_algolia");
    let hn_md = hn_doc["content"]["markdown"].as_str().unwrap_or("");
    assert!(hn_md.contains("Show HN: Login-free Mirror Router"));
    assert!(hn_md.contains("Works without cookies."));

    // 3. arXiv paper
    let out_arxiv = Command::new(bin)
        .args([
            "auto",
            "https://arxiv.org/abs/2401.12345",
            "--mirror-config",
            cfg_arg,
            "--direct",
        ])
        .output()
        .expect("run arxiv");
    assert!(
        out_arxiv.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_arxiv.stderr)
    );
    let arxiv_doc: Value = serde_json::from_slice(&out_arxiv.stdout).unwrap();
    assert_eq!(arxiv_doc["mirror_id"], "arxiv_api");
    let arxiv_md = arxiv_doc["content"]["markdown"].as_str().unwrap_or("");
    assert!(arxiv_md.contains("Structured Web Extraction at Scale"));
    assert!(arxiv_md.contains("Ada Lovelace"));

    // 4. GitHub blob -> raw
    let out_gh = Command::new(bin)
        .args([
            "auto",
            "--tier",
            "http",
            "https://github.com/iiinno/RustScrapling/blob/main/README.md",
            "--mirror-config",
            cfg_arg,
            "--direct",
        ])
        .output()
        .expect("run github");
    assert!(
        out_gh.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_gh.stderr)
    );
    let gh_doc: Value = serde_json::from_slice(&out_gh.stdout).unwrap();
    assert_eq!(gh_doc["mirror_id"], "github_raw");
    assert!(gh_doc["content"]["text"]
        .as_str()
        .unwrap_or("")
        .contains("Fast native scraping engine in Rust."));
}

#[test]
fn no_mirror_flag_bypasses_env_mirror_config_and_invalid_toml_errors() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let (origin_base, origin_reqs) = spawn_mock_server(1, |_path| {
        MockResponse {
        status_line: "200 OK",
        content_type: "text/html; charset=utf-8",
        body: "<!doctype html><html><head><title>Origin Page</title></head><body><main><h1>Origin Page</h1><p>Direct origin content served without any mirror routing applied.</p></main></body></html>".to_owned(),
    }
    });
    let (mirror_base, mirror_reqs) = spawn_mock_server(1, |_path| {
        MockResponse {
        status_line: "200 OK",
        content_type: "text/html; charset=utf-8",
        body: "<!doctype html><html><head><title>Mirror Page</title></head><body><main><h1>Mirror Page</h1><p>Served via custom local mirror endpoint.</p></main></body></html>".to_owned(),
    }
    });

    let toml = format!(
        r#"
replace_builtins = true

[[mirrors]]
id = "local_custom"
platform = "custom"
match_hosts = ["127.0.0.1"]
match_path_regex = "^/post/([0-9]+)$"
template = "{mirror_base}/mirrored/{{1}}"
format = "html"
priority = 10
"#
    );
    let cfg_path = write_temp_toml("no-mirror-bypass", &toml);
    let target = format!("{origin_base}/post/99");

    // 1. With RUSTSCRAPLING_MIRROR_CONFIG and no `--no-mirror`, routes to mirror.
    let out_mirrored = Command::new(bin)
        .args(["auto", &target, "--direct"])
        .env("RUSTSCRAPLING_MIRROR_CONFIG", &cfg_path)
        .output()
        .expect("run mirrored via env");
    assert!(
        out_mirrored.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_mirrored.stderr)
    );
    let mirrored_doc: Value = serde_json::from_slice(&out_mirrored.stdout).unwrap();
    assert_eq!(mirrored_doc["mirror_routed"], true);
    assert_eq!(mirrored_doc["mirror_id"], "local_custom");
    assert_eq!(mirror_reqs.lock().unwrap().len(), 1);

    // 2. With `--no-mirror`, ignores RUSTSCRAPLING_MIRROR_CONFIG and hits origin directly.
    let out_direct = Command::new(bin)
        .args(["auto", &target, "--no-mirror", "--direct"])
        .env("RUSTSCRAPLING_MIRROR_CONFIG", &cfg_path)
        .output()
        .expect("run with --no-mirror");
    assert!(
        out_direct.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_direct.stderr)
    );
    let direct_doc: Value = serde_json::from_slice(&out_direct.stdout).unwrap();
    assert!(direct_doc.get("mirror_routed").is_none());
    assert!(direct_doc["content"]["markdown"]
        .as_str()
        .unwrap_or("")
        .contains("Origin Page"));
    assert_eq!(origin_reqs.lock().unwrap().len(), 1);

    // 3. Invalid TOML returns typed invalid_arguments error.
    let bad_path = write_temp_toml("invalid-toml", "[[mirrors]\nbroken = [");
    let out_bad = Command::new(bin)
        .args([
            "auto",
            &target,
            "--mirror-config",
            bad_path.to_str().unwrap(),
            "--direct",
        ])
        .output()
        .expect("run invalid toml");
    assert!(!out_bad.status.success());
    let err_json: Value = serde_json::from_slice(&out_bad.stderr).expect("typed error json");
    assert_eq!(err_json["error"]["kind"], "invalid_arguments");
}
