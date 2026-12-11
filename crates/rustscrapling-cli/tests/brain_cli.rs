//! Integration tests for the opt-in Local Research Brain (#291).

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

struct CountingServer {
    base: String,
    hits: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl CountingServer {
    fn start(routes: Vec<(&'static str, &'static str, Vec<u8>)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind localhost");
        listener.set_nonblocking(true).expect("set_nonblocking");
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);

        let worker = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !stop_clone.load(Ordering::SeqCst) && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        let _ = socket.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = socket.set_write_timeout(Some(Duration::from_secs(2)));
                        let mut req = Vec::new();
                        let mut buf = [0u8; 1024];
                        while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                            match socket.read(&mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => req.extend_from_slice(&buf[..n]),
                            }
                        }
                        let first_line = String::from_utf8_lossy(&req)
                            .lines()
                            .next()
                            .unwrap_or("")
                            .to_owned();
                        let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                        hits_clone.fetch_add(1, Ordering::SeqCst);
                        let (status, ct, body) = routes
                            .iter()
                            .find(|(p, _, _)| *p == path)
                            .map(|(_, ct, body)| ("200 OK", *ct, body.as_slice()))
                            .unwrap_or(("404 Not Found", "text/plain", b"not found"));
                        let mut resp = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        )
                        .into_bytes();
                        resp.extend_from_slice(body);
                        let _ = socket.write_all(&resp);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(err) => panic!("server accept error: {err}"),
                }
            }
        });

        Self {
            base,
            hits,
            stop,
            worker: Some(worker),
        }
    }

    fn hit_count(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

impl Drop for CountingServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn minimal_pdf_with_text(title: &str, text: &str) -> Vec<u8> {
    let stream = format!("BT /F1 12 Tf 72 720 Td ({text}) Tj ET");
    let objects: Vec<(u32, Vec<u8>)> = vec![
        (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
        (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
        (
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".to_vec(),
        ),
        (
            4,
            format!(
                "<< /Length {} >>\nstream\n{stream}\nendstream",
                stream.len()
            )
            .into_bytes(),
        ),
        (
            5,
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        ),
        (6, format!("<< /Title ({title}) >>").into_bytes()),
    ];

    let mut out = b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n".to_vec();
    let mut offsets = BTreeMap::new();
    for (id, body) in &objects {
        offsets.insert(*id, out.len());
        out.extend_from_slice(format!("{id} 0 obj\n").as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    }
    let xref_offset = out.len();
    let count = objects.len() + 1;
    out.extend_from_slice(format!("xref\n0 {count}\n0000000000 65535 f \n").as_bytes());
    for id in 1..=objects.len() as u32 {
        out.extend_from_slice(format!("{:010} 00000 n \n", offsets[&id]).as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {count} /Root 1 0 R /Info 6 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n"
        )
        .as_bytes(),
    );
    out
}

fn scratch_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rustscrapling-brain-cli-{label}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn run_cli(args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rustscrapling"));
    cmd.args(args)
        .env_remove("RUSTXNG_ENDPOINT")
        .env_remove("RUSTSCRAPLING_SEARCH_PROVIDER_URL")
        .env_remove("RUSTSCRAPLING_SEARCH_PROVIDER_CMD")
        .env_remove("RUSTSCRAPLING_BRAIN_DIR")
        .env_remove("RUSTSCRAPLING_BRAIN_TTL_SECS")
        .env_remove("RUSTSCRAPLING_BRAIN_MAX_DOCS")
        .env_remove("RUSTSCRAPLING_BRAIN_MAX_BYTES");
    let isolated_daemon = std::env::temp_dir().join(format!(
        "rustscrapling-brain-no-daemon-{}.json",
        std::process::id()
    ));
    cmd.env("RUSTSCRAPLING_DAEMON_STATE_FILE", isolated_daemon);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("spawn rustscrapling")
}

#[test]
fn default_off_creates_no_brain_files_and_adds_zero_overhead() {
    let brain_dir = scratch_dir("default-off");
    let html = b"<!doctype html><html><head><title>Zero Overhead</title></head><body><main><article><h1>Zero Overhead</h1><p>Opt-in Local Research Brain must remain completely dormant when disabled by default.</p></article></main></body></html>".to_vec();
    let server = CountingServer::start(vec![("/page", "text/html; charset=utf-8", html)]);
    let url = format!("{}/page", server.base);
    let brain_dir_str = brain_dir.to_string_lossy().into_owned();

    let auto_out = run_cli(
        &["auto", &url, "--md", "--direct"],
        &[("RUSTSCRAPLING_BRAIN_DIR", &brain_dir_str)],
    );
    assert!(
        auto_out.status.success(),
        "auto failed: {}",
        String::from_utf8_lossy(&auto_out.stderr)
    );
    assert!(
        !brain_dir.exists(),
        "brain dir must not be created when --use-brain is off"
    );

    let research_out = run_cli(
        &[
            "research", "dormant", "--url", &url, "--tier", "http", "--direct", "--md",
        ],
        &[("RUSTSCRAPLING_BRAIN_DIR", &brain_dir_str)],
    );
    assert!(
        research_out.status.success(),
        "research failed: {}",
        String::from_utf8_lossy(&research_out.stderr)
    );
    assert!(
        !brain_dir.exists(),
        "brain dir must not be created by research when --use-brain is off"
    );
    let stderr = String::from_utf8_lossy(&research_out.stderr);
    assert!(
        !stderr.contains("\"brain\""),
        "research summary must omit brain block when disabled: {stderr}"
    );
}

#[test]
fn auto_use_brain_indexes_html_and_pdf_and_brain_search_returns_ranked_hits() {
    let brain_dir = scratch_dir("auto-html-pdf");
    let html = b"<!doctype html><html><head><title>Rust BM25 Guide</title></head><body><main><article><h1>Rust BM25 Guide</h1><p>RustScrapling builds a pure Rust BM25 inverted index for sub-10ms offline knowledge retrieval.</p></article></main></body></html>".to_vec();
    let pdf = minimal_pdf_with_text(
        "Quantum Ledger PDF",
        "Quantum error correction threshold paper archived inside the local research brain.",
    );
    let server = CountingServer::start(vec![
        ("/guide", "text/html; charset=utf-8", html),
        ("/paper.pdf", "application/pdf", pdf),
    ]);
    let html_url = format!("{}/guide", server.base);
    let pdf_url = format!("{}/paper.pdf", server.base);
    let brain_dir_str = brain_dir.to_string_lossy().into_owned();

    // Auto-index HTML via `rscr auto --use-brain`
    let out_html = run_cli(
        &[
            "auto",
            &html_url,
            "--md",
            "--direct",
            "--use-brain",
            "--brain-dir",
            &brain_dir_str,
        ],
        &[],
    );
    assert!(
        out_html.status.success(),
        "auto html failed: {}",
        String::from_utf8_lossy(&out_html.stderr)
    );

    // Auto-index PDF via `rscr auto --use-brain`
    let out_pdf = run_cli(
        &[
            "auto",
            &pdf_url,
            "--md",
            "--direct",
            "--use-brain",
            "--brain-dir",
            &brain_dir_str,
        ],
        &[],
    );
    assert!(
        out_pdf.status.success(),
        "auto pdf failed: {}",
        String::from_utf8_lossy(&out_pdf.stderr)
    );

    // Search HTML entry (JSON)
    let search_html = run_cli(
        &[
            "brain",
            "search",
            "BM25 inverted index",
            "--json",
            "--brain-dir",
            &brain_dir_str,
        ],
        &[],
    );
    assert!(
        search_html.status.success(),
        "brain search failed: {}",
        String::from_utf8_lossy(&search_html.stderr)
    );
    let payload: Value = serde_json::from_slice(&search_html.stdout).expect("valid JSON");
    assert_eq!(payload["schema_version"], 1);
    assert_eq!(payload["total_indexed_docs"], 2);
    let hits = payload["hits"].as_array().expect("hits array");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["url"], html_url);
    assert_eq!(hits[0]["freshness"], "fresh");
    assert_eq!(hits[0]["source_kind"], "html");
    assert!(
        hits[0]["snippet"]
            .as_str()
            .unwrap_or("")
            .contains("**BM25**"),
        "expected highlighted snippet: {}",
        hits[0]["snippet"]
    );

    // Search PDF entry (Markdown)
    let search_pdf = run_cli(
        &[
            "brain",
            "search",
            "Quantum error correction",
            "--md",
            "--brain-dir",
            &brain_dir_str,
        ],
        &[],
    );
    assert!(
        search_pdf.status.success(),
        "brain search md failed: {}",
        String::from_utf8_lossy(&search_pdf.stderr)
    );
    let md_out = String::from_utf8_lossy(&search_pdf.stdout);
    assert!(md_out.contains(&pdf_url), "md_out={md_out}");
    assert!(md_out.contains("**Quantum**"), "md_out={md_out}");

    let _ = std::fs::remove_dir_all(&brain_dir);
}

#[test]
fn research_use_brain_serves_fresh_cache_offline_and_refreshes_expired_ttl() {
    let brain_dir = scratch_dir("research-cache");
    let html = b"<!doctype html><html><head><title>Hybrid Cache Test</title></head><body><main><article><h1>Hybrid Cache Test</h1><p>Local Research Brain serves fresh cached sources offline without making a second HTTP request to the origin server.</p></article></main></body></html>".to_vec();
    let server = CountingServer::start(vec![("/cached", "text/html; charset=utf-8", html)]);
    let url = format!("{}/cached", server.base);
    let brain_dir_str = brain_dir.to_string_lossy().into_owned();

    // 1. First run: cache miss -> fetches live (hits = 1) and auto-indexes.
    let run1 = run_cli(
        &[
            "research",
            "hybrid cache offline",
            "--url",
            &url,
            "--tier",
            "http",
            "--direct",
            "--use-brain",
            "--brain-dir",
            &brain_dir_str,
            "--md",
        ],
        &[],
    );
    assert!(
        run1.status.success(),
        "run1 failed: {}",
        String::from_utf8_lossy(&run1.stderr)
    );
    assert_eq!(server.hit_count(), 1, "first run must fetch live once");
    assert!(String::from_utf8_lossy(&run1.stdout).contains("fresh cached sources offline"));
    let summary1 = extract_research_summary(&run1.stderr);
    assert_eq!(summary1["brain"]["cache_hits"], 0);
    assert_eq!(summary1["brain"]["live_fetches"], 1);
    assert_eq!(summary1["brain"]["indexed"], 1);

    // 2. Second run (within TTL): served from brain cache -> HTTP hit count stays 1!
    let run2 = run_cli(
        &[
            "research",
            "hybrid cache offline",
            "--url",
            &url,
            "--tier",
            "http",
            "--direct",
            "--use-brain",
            "--brain-dir",
            &brain_dir_str,
            "--md",
        ],
        &[],
    );
    assert!(
        run2.status.success(),
        "run2 failed: {}",
        String::from_utf8_lossy(&run2.stderr)
    );
    assert_eq!(
        server.hit_count(),
        1,
        "second run within TTL must NOT hit HTTP server"
    );
    assert!(String::from_utf8_lossy(&run2.stdout).contains("fresh cached sources offline"));
    let summary2 = extract_research_summary(&run2.stderr);
    assert_eq!(summary2["brain"]["cache_hits"], 1);
    assert_eq!(summary2["brain"]["live_fetches"], 0);
    assert_eq!(summary2["brain"]["indexed"], 0);

    // 3. Offline query without --url or provider: brain-first lookup answers from cache!
    let run_offline = run_cli(
        &[
            "research",
            "hybrid cache offline",
            "--tier",
            "http",
            "--direct",
            "--use-brain",
            "--brain-dir",
            &brain_dir_str,
            "--md",
        ],
        &[],
    );
    assert!(
        run_offline.status.success(),
        "offline research failed: {}",
        String::from_utf8_lossy(&run_offline.stderr)
    );
    assert_eq!(
        server.hit_count(),
        1,
        "offline brain search must not hit HTTP"
    );
    assert!(String::from_utf8_lossy(&run_offline.stdout).contains("fresh cached sources offline"));

    // 4. Expired TTL (--brain-ttl 0): entry is stale -> re-fetches live (hits = 2).
    let run3 = run_cli(
        &[
            "research",
            "hybrid cache offline",
            "--url",
            &url,
            "--tier",
            "http",
            "--direct",
            "--use-brain",
            "--brain-dir",
            &brain_dir_str,
            "--brain-ttl",
            "0",
            "--md",
        ],
        &[],
    );
    assert!(
        run3.status.success(),
        "run3 failed: {}",
        String::from_utf8_lossy(&run3.stderr)
    );
    assert_eq!(
        server.hit_count(),
        2,
        "expired TTL must trigger a live refresh"
    );
    let summary3 = extract_research_summary(&run3.stderr);
    assert_eq!(summary3["brain"]["cache_hits"], 0);
    assert_eq!(summary3["brain"]["live_fetches"], 1);

    let _ = std::fs::remove_dir_all(&brain_dir);
}

#[test]
fn brain_stats_purge_and_lru_eviction_work() {
    let brain_dir = scratch_dir("stats-purge-lru");
    let files_dir = scratch_dir("stats-purge-files");
    std::fs::create_dir_all(&files_dir).unwrap();
    let f1 = files_dir.join("a.md");
    let f2 = files_dir.join("b.md");
    let f3 = files_dir.join("c.md");
    std::fs::write(&f1, "# Alpha\nRust compiler borrow checker notes.").unwrap();
    std::fs::write(&f2, "# Beta\nPython asyncio event loop notes.").unwrap();
    std::fs::write(&f3, "# Gamma\nWebAssembly component model notes.").unwrap();

    let brain_dir_str = brain_dir.to_string_lossy().into_owned();

    // Index 3 docs with --max-docs 2 -> LRU eviction keeps only 2 docs.
    for (file, url, topic) in [
        (&f1, "https://rust.example.com/a", "rust"),
        (&f2, "https://python.example.com/b", "python"),
        (&f3, "https://wasm.example.org/c", "wasm"),
    ] {
        let out = run_cli(
            &[
                "brain",
                "index",
                file.to_str().unwrap(),
                "--url",
                url,
                "--topic",
                topic,
                "--max-docs",
                "2",
                "--brain-dir",
                &brain_dir_str,
            ],
            &[],
        );
        assert!(
            out.status.success(),
            "brain index failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let stats_out = run_cli(&["brain", "stats", "--brain-dir", &brain_dir_str], &[]);
    assert!(stats_out.status.success());
    let stats: Value = serde_json::from_slice(&stats_out.stdout).expect("stats JSON");
    assert_eq!(stats["total_docs"], 2, "LRU max_docs=2 must cap at 2 docs");
    assert_eq!(stats["fresh_docs"], 2);
    assert_eq!(stats["stale_docs"], 0);

    // Purge by domain (`python.example.com`)
    let purge_dom = run_cli(
        &[
            "brain",
            "purge",
            "--domain",
            "python.example.com",
            "--brain-dir",
            &brain_dir_str,
        ],
        &[],
    );
    assert!(purge_dom.status.success());
    let purge_dom_json: Value = serde_json::from_slice(&purge_dom.stdout).unwrap();
    assert_eq!(purge_dom_json["removed"], 1);
    assert_eq!(purge_dom_json["remaining"], 1);

    // Purge all remaining
    let purge_all = run_cli(
        &["brain", "purge", "--all", "--brain-dir", &brain_dir_str],
        &[],
    );
    assert!(purge_all.status.success());
    let purge_all_json: Value = serde_json::from_slice(&purge_all.stdout).unwrap();
    assert_eq!(purge_all_json["removed"], 1);
    assert_eq!(purge_all_json["remaining"], 0);

    let _ = std::fs::remove_dir_all(&brain_dir);
    let _ = std::fs::remove_dir_all(&files_dir);
}

#[test]
fn help_json_includes_brain_and_skills_compact_stays_under_1024_bytes() {
    let root = run_cli(&["--help-json"], &[]);
    assert!(root.status.success());
    let root_doc: Value = serde_json::from_slice(&root.stdout).expect("root help JSON");
    let cmds = root_doc["commands"].as_array().expect("commands");
    assert!(
        cmds.iter().any(|c| c["name"] == "brain"),
        "root --help-json must list brain"
    );

    let sub = run_cli(&["brain", "--help-json"], &[]);
    assert!(sub.status.success());
    let sub_doc: Value = serde_json::from_slice(&sub.stdout).expect("brain help JSON");
    assert_eq!(sub_doc["command"]["name"], "brain");
    assert_eq!(sub_doc["command"]["group"], "crawl_and_research");
    let subs = sub_doc["command"]["subcommands"].as_array().unwrap();
    for expected in ["search", "stats", "purge", "index"] {
        assert!(
            subs.iter().any(|s| s == expected),
            "missing brain subcommand {expected}"
        );
    }

    let compact = run_cli(&["skills", "get", "--compact"], &[]);
    assert!(compact.status.success());
    let byte_len = compact.stdout.len();
    assert!(
        byte_len < 1024,
        "skills get --compact must be < 1024 bytes, got {byte_len}"
    );
}

fn extract_research_summary(stderr: &[u8]) -> Value {
    String::from_utf8_lossy(stderr)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|v| v["event"] == "research_summary")
        .expect("research_summary event on stderr")
}
