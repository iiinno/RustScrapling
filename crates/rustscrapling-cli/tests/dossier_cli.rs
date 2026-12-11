//! End-to-end integration tests for `rustscrapling dossier` (#292) against a
//! local mock HTTP server.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::Value;

struct MockServer {
    base_url: String,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockServer {
    fn start(routes: HashMap<String, (u16, String)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind localhost");
        listener
            .set_nonblocking(true)
            .expect("set nonblocking listener");
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let routes = Arc::new(routes);

        let handle = std::thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let routes = Arc::clone(&routes);
                        std::thread::spawn(move || {
                            let _ =
                                stream.set_read_timeout(Some(std::time::Duration::from_secs(3)));
                            let mut buf = [0u8; 4096];
                            let n = stream.read(&mut buf).unwrap_or(0);
                            if n == 0 {
                                return;
                            }
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let path = req
                                .lines()
                                .next()
                                .and_then(|line| line.split_whitespace().nth(1))
                                .unwrap_or("/")
                                .split('?')
                                .next()
                                .unwrap_or("/");
                            let (status, body) = routes
                                .get(path)
                                .cloned()
                                .unwrap_or_else(|| (404, "Not Found".to_string()));
                            let reason = if status == 200 { "OK" } else { "Not Found" };
                            let resp = format!(
                                "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url: format!("http://{addr}"),
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn article_html(title: &str, paragraphs: &[String]) -> String {
    let body: String = paragraphs
        .iter()
        .map(|p| format!("<p>{p}</p>"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "<!doctype html><html><head><title>{title}</title></head><body><main><article><h1>{title}</h1>{body}</article></main></body></html>"
    )
}

#[test]
fn dossier_stdin_24_urls_clusters_reprints_skips_404_and_compresses_within_budget() {
    let mut routes = HashMap::new();
    let mut stdin_urls = Vec::new();

    // 8 distinct technical topics x 3 URLs each (1 original + 2 syndicated reprints) = 24 pages.
    let topics = [
        (
            "RustAsyncRuntime",
            "Asynchronous task schedulers balance cooperative yielding with multi-core cache locality across worker threads. Event-driven reactor loops wake parked tasks when epoll notifications arrive from kernel sockets.",
            "Tokio runtime v1.42 lowered tail latency by 28% across 64-core Linux servers in November 2026.",
            "Work-stealing queue contention dropped from 14.2 ms to 4.1 ms under 25,000 req/s synthetic load.",
        ),
        (
            "QuicCongestionControl",
            "Encrypted UDP transport protocols eliminate head-of-line blocking between multiplexed browser streams. Pacing algorithms estimate bottleneck bandwidth and round-trip propagation delay continuously.",
            "IETF BBRv3 deployment on QUIC reduced packet retransmission rates by 34% in 2026 global measurements.",
            "Mobile video startup delay fell by 190 ms across 12 million sampled 5G sessions in Q3 2026.",
        ),
        (
            "SqliteWalCheckpoints",
            "Write-ahead logging decouples concurrent readers from sequential append commits in embedded databases. Background checkpointing merges dirty frames back into the primary B-tree file cleanly.",
            "SQLite 3.48 incremental WAL checkpoints cut write stalls by 61% on NVMe storage devices.",
            "Benchmarks recorded 48,000 concurrent read transactions per second with p99 latency under 1.8 ms.",
        ),
        (
            "WebAssemblyComponentModel",
            "Typed interface definitions allow polyglot modules to exchange structured records without raw pointer sharing. Sandboxed host runtimes instantiate lightweight isolates per incoming HTTP request.",
            "WASI Preview 2 component linking shrank cold-start overhead to 0.9 ms across 500 edge workers.",
            "Binary payload sizes decreased by 41% compared to legacy monolithic Wasm modules in October 2026.",
        ),
        (
            "Html5StreamingParser",
            "Tree builders reconstruct malformed markup into flat arena vectors with contiguous node indices. Tokenizers scan UTF-8 slices directly while skipping script and style subtrees cleanly.",
            "Zero-copy HTML5 arena parsing processed 420 MB/s on a single Apple M3 thread in December 2026.",
            "Peak heap allocation remained below 24 MB even on deeply nested 15,000-node DOM trees.",
        ),
        (
            "TlsPostQuantumHandshake",
            "Lattice-based key encapsulation protects long-lived ciphertext against future harvest-now decrypt-later attacks. Hybrid negotiation combines classical elliptic curves with standardized post-quantum primitives.",
            "Hybrid X25519MLKEM768 key exchange accounted for 47% of Chrome TLS 1.3 connections by late 2026.",
            "Handshake byte overhead increased by 1,184 bytes while adding less than 0.6 ms of CPU time.",
        ),
        (
            "GpuInferenceQuantization",
            "Low-bit floating-point formats reduce HBM memory bandwidth pressure during autoregressive token decoding. Calibration passes compute blockwise scaling factors to preserve activation dynamic range.",
            "FP4 weight quantization delivered a 2.7x throughput gain on 70B parameter models in 2026 trials.",
            "Perplexity degradation stayed within 0.14 points on MMLU-Pro using per-channel scaling factors.",
        ),
        (
            "LinuxIoUringNetworking",
            "Submission and completion ring buffers amortize system call transitions across high-throughput NIC queues. Multishot receive operations recycle pre-registered memory pools directly from kernel space.",
            "Linux 6.12 io_uring zero-copy send cut kernel CPU utilization by 39% at 100 Gbps line rate.",
            "Registered buffer rings eliminated 82% of per-packet page pinning overhead during burst transfers.",
        ),
    ];

    for (idx, (slug, background, fact1, fact2)) in topics.iter().enumerate() {
        let orig_path = format!("/orig/{slug}");
        routes.insert(
            orig_path.clone(),
            (
                200,
                article_html(
                    &format!("{slug} Primary Report"),
                    &[
                        background.to_string(),
                        fact1.to_string(),
                        fact2.to_string(),
                        format!("Additional engineering notes for cluster #{idx} covering deployment checklist and verification."),
                    ],
                ),
            ),
        );

        let reprint_a = format!("/reprint-a/{slug}");
        routes.insert(
            reprint_a.clone(),
            (
                200,
                article_html(
                    &format!("{slug} Syndicated Copy A"),
                    &[
                        background.to_string(),
                        fact1.to_string(),
                        fact2.to_string(),
                        "Follow our daily tech digest for more reprinted coverage.".to_string(),
                    ],
                ),
            ),
        );

        let reprint_b = format!("/reprint-b/{slug}");
        routes.insert(
            reprint_b.clone(),
            (
                200,
                article_html(
                    &format!("{slug} Mirror Copy B"),
                    &[background.to_string(), fact1.to_string(), fact2.to_string()],
                ),
            ),
        );

        stdin_urls.push(orig_path);
        stdin_urls.push(reprint_a);
        stdin_urls.push(reprint_b);
    }

    let server = MockServer::start(routes);
    let mut stdin_payload = String::from("# Comment line should be ignored\n\n");
    for path in &stdin_urls {
        stdin_payload.push_str(&format!("{}{path}\n", server.base_url));
    }
    // Add one 404 URL to verify partial failure tolerance.
    stdin_payload.push_str(&format!("{}/missing-page\n", server.base_url));

    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let mut child = Command::new(bin)
        .args([
            "dossier",
            "--stdin",
            "--json",
            "--max-tokens",
            "1200",
            "--concurrency",
            "8",
            "--tier",
            "http",
            "--direct",
            "--timeout",
            "10",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rustscrapling dossier");

    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin_payload.as_bytes())
        .expect("write stdin");

    let out = child.wait_with_output().expect("wait dossier");
    assert!(
        out.status.success(),
        "dossier failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid JSON dossier");
    assert_eq!(doc["schema_version"], 1);
    assert_eq!(doc["urls_input"], 25);
    assert_eq!(doc["urls_unique"], 25);
    assert_eq!(doc["urls_fetched"], 24);
    assert_eq!(doc["urls_skipped"], 1);
    assert_eq!(doc["stats"]["input_documents"], 24);
    assert_eq!(doc["stats"]["unique_clusters"], 8);
    assert_eq!(doc["stats"]["duplicate_documents"], 16);

    let savings = doc["stats"]["token_savings_ratio"].as_f64().unwrap();
    assert!(
        savings > 0.50,
        "expected >50% token savings over raw concatenation, got {savings}"
    );
    let dossier_tokens = doc["stats"]["dossier_tokens"].as_u64().unwrap();
    assert!(
        dossier_tokens <= 1250,
        "dossier_tokens={dossier_tokens} exceeded budget"
    );

    let sources = doc["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 8);
    for (i, src) in sources.iter().enumerate() {
        assert_eq!(src["id"], format!("S{}", i + 1));
        assert_eq!(src["cluster_size"], 3);
        assert_eq!(src["duplicates"].as_array().unwrap().len(), 2);
    }

    let facts = doc["facts"].as_array().unwrap();
    assert!(
        facts.len() >= 8,
        "expected coverage across all 8 clusters, got {} facts",
        facts.len()
    );
    // Verify stderr carries structured skipped + summary events.
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("dossier_skipped"));
    assert!(stderr.contains("dossier_summary"));
}

#[test]
fn dossier_positional_md_query_out_and_help_json_work() {
    let mut routes = HashMap::new();
    routes.insert(
        "/a".to_string(),
        (
            200,
            article_html(
                "RustScrapling Architecture",
                &[
                    "RustScrapling v0.1.4 compiles to a single 18 MB native binary with zero Python runtime dependencies.".to_string(),
                    "Parallel HTTP/2 extraction completes 40 pages in 620 ms on a standard laptop.".to_string(),
                ],
            ),
        ),
    );
    routes.insert(
        "/a-dup".to_string(),
        (
            200,
            article_html(
                "RustScrapling Architecture Reprint",
                &[
                    "RustScrapling v0.1.4 compiles to a single 18 MB native binary with zero Python runtime dependencies.".to_string(),
                    "Parallel HTTP/2 extraction completes 40 pages in 620 ms on a standard laptop.".to_string(),
                ],
            ),
        ),
    );
    routes.insert(
        "/b".to_string(),
        (
            200,
            article_html(
                "Search Stack Benchmark",
                &[
                    "RustXNG answered 1,000 metasearch queries in 2026 with a median latency of 95 ms.".to_string(),
                ],
            ),
        ),
    );

    let server = MockServer::start(routes);
    let url_a = format!("{}/a", server.base_url);
    let url_a_dup = format!("{}/a-dup", server.base_url);
    let url_b = format!("{}/b", server.base_url);
    let bin = env!("CARGO_BIN_EXE_rustscrapling");

    // 1. Positional URLs + `--md` + `--query`
    let out = Command::new(bin)
        .args([
            "dossier",
            &url_a,
            &url_a_dup,
            &url_b,
            "--md",
            "--query",
            "RustScrapling",
            "--max-tokens",
            "600",
            "--tier",
            "http",
            "--direct",
        ])
        .output()
        .expect("run dossier --md");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let md = String::from_utf8_lossy(&out.stdout);
    assert!(md.contains("# Research Dossier: RustScrapling"), "md={md}");
    assert!(md.contains("## Key Findings"), "md={md}");
    assert!(md.contains("## Sources"), "md={md}");
    assert!(md.contains("[S1]"), "md={md}");
    assert!(md.contains("[S2]"), "md={md}");
    assert!(md.contains("+1 duplicate"), "md={md}");

    // 2. `-o <file>` writes dossier and emits compact JSON receipt
    let dir = std::env::temp_dir().join(format!("rscr-dossier-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let out_file = dir.join("dossier.md");
    let saved_out = Command::new(bin)
        .args([
            "dossier",
            &url_a,
            &url_b,
            "--md",
            "-o",
            out_file.to_str().unwrap(),
            "--tier",
            "http",
            "--direct",
        ])
        .output()
        .expect("run dossier -o");
    assert!(
        saved_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&saved_out.stderr)
    );
    let receipt: Value = serde_json::from_slice(&saved_out.stdout).expect("valid receipt JSON");
    assert_eq!(receipt["schema_version"], 1);
    assert_eq!(receipt["unique_clusters"], 2);
    let disk = std::fs::read_to_string(&out_file).expect("read saved dossier");
    assert!(disk.contains("# Research Dossier"));
    let _ = std::fs::remove_dir_all(&dir);

    // 3. `dossier --help-json` exposes schema under `crawl_and_research`
    let help_json = Command::new(bin)
        .args(["dossier", "--help-json"])
        .output()
        .expect("dossier --help-json");
    assert!(help_json.status.success());
    let schema: Value = serde_json::from_slice(&help_json.stdout).expect("valid help-json");
    assert_eq!(schema["command"]["name"], "dossier");
    assert_eq!(schema["command"]["group"], "crawl_and_research");

    // 4. Conflicting `--md` and `--json` fails cleanly with exit code 2
    let conflict = Command::new(bin)
        .args(["dossier", &url_a, "--md", "--json"])
        .output()
        .expect("dossier --md --json");
    assert_eq!(conflict.status.code(), Some(2));
}
