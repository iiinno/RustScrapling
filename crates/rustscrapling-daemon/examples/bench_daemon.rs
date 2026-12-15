//! Deterministic warm-request IPC & dispatch benchmark for `rustscrapling-daemon`.
//!
//! Run with:
//! `./scripts/cargo-safe run --release -p rustscrapling-daemon --example bench_daemon`

use rustscrapling_daemon::{
    DaemonClient, DaemonConfig, DaemonServer, FetchBackend, FetchFuture, FetchRequest, FetchResult,
    FetchTier,
};
use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};

struct FastBackend;

impl FetchBackend for FastBackend {
    fn fetch<'a>(&'a self, request: FetchRequest) -> FetchFuture<'a> {
        Box::pin(async move {
            Ok(FetchResult {
                status: 200,
                final_url: request.url,
                headers: vec![
                    ("content-type".into(), "text/html".into()),
                    ("etag".into(), "\"v1\"".into()),
                ],
                body: b"<html><body><main>Warm daemon response payload for IPC benchmark.</main></body></html>".to_vec(),
                tier: FetchTier::Http,
                protocol: Some("HTTP/2".into()),
                actions: Vec::new(),
                auth: None,
            })
        })
    }
}

#[tokio::main]
async fn main() {
    println!("=== rustscrapling-daemon benchmark ===");
    let dir =
        std::env::temp_dir().join(format!("rustscrapling-bench-daemon-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("chmod");
    }
    let state_file = dir.join("daemon.json");
    let cfg = DaemonConfig {
        state_file: state_file.clone(),
        site_interval: Duration::ZERO,
        ..DaemonConfig::default()
    };
    let server = DaemonServer::start(cfg, Arc::new(FastBackend))
        .await
        .expect("start daemon");
    let client = DaemonClient::from_state_file(&state_file).expect("client");

    // Warm up status & fetch route learning
    let _ = client.status().await.expect("status");
    let _ = client
        .fetch(FetchRequest::get("https://bench.example.com/warm"))
        .await
        .expect("warmup fetch");

    let status_iters = 1000usize;
    let start_status = Instant::now();
    for _ in 0..status_iters {
        let s = client.status().await.expect("status");
        black_box(s.requests);
    }
    let status_elapsed = start_status.elapsed();

    let fetch_iters = 500usize;
    let start_fetch = Instant::now();
    for i in 0..fetch_iters {
        let req = FetchRequest::get(format!("https://bench.example.com/page/{}", i % 16));
        let res = client.fetch(req).await.expect("fetch");
        black_box(res.status);
    }
    let fetch_elapsed = start_fetch.elapsed();

    println!(
        "[E] Daemon IPC status ({status_iters} calls): {:.2} ms ({:.0} req/s, {:.3} ms/req)",
        status_elapsed.as_secs_f64() * 1000.0,
        status_iters as f64 / status_elapsed.as_secs_f64(),
        status_elapsed.as_secs_f64() * 1000.0 / status_iters as f64
    );
    println!(
        "[F] Daemon IPC warm fetch ({fetch_iters} calls): {:.2} ms ({:.0} req/s, {:.3} ms/req)",
        fetch_elapsed.as_secs_f64() * 1000.0,
        fetch_iters as f64 / fetch_elapsed.as_secs_f64(),
        fetch_elapsed.as_secs_f64() * 1000.0 / fetch_iters as f64
    );

    // [G] Fast-fail auto-probe when no daemon is running (missing + stale closed port)
    let probe_iters = 1000usize;
    let missing_state = dir.join("missing.json");
    let start_missing = Instant::now();
    for _ in 0..probe_iters {
        let res = DaemonClient::discover_with_status(&missing_state)
            .await
            .expect("missing probe");
        black_box(res.is_none());
    }
    let missing_elapsed = start_missing.elapsed();

    let closed_addr = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind")
        .local_addr()
        .expect("addr")
        .to_string();
    let stale_state = dir.join("stale.json");
    std::fs::write(
        &stale_state,
        format!(
            r#"{{"version":1,"address":"{closed_addr}","token":"{}","pid":999999}}"#,
            "a".repeat(64)
        ),
    )
    .expect("write stale");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stale_state, std::fs::Permissions::from_mode(0o600))
            .expect("chmod stale");
    }
    let start_stale = Instant::now();
    for _ in 0..probe_iters {
        let res = DaemonClient::discover_with_status(&stale_state)
            .await
            .expect("stale probe");
        black_box(res.is_none());
    }
    let stale_elapsed = start_stale.elapsed();

    println!(
        "[G1] Fast-fail probe missing state ({probe_iters} calls): {:.2} ms ({:.4} ms/probe)",
        missing_elapsed.as_secs_f64() * 1000.0,
        missing_elapsed.as_secs_f64() * 1000.0 / probe_iters as f64
    );
    println!(
        "[G2] Fast-fail probe stale dead port ({probe_iters} calls): {:.2} ms ({:.4} ms/probe)",
        stale_elapsed.as_secs_f64() * 1000.0,
        stale_elapsed.as_secs_f64() * 1000.0 / probe_iters as f64
    );

    client.stop().await.expect("stop");
    server.wait().await.expect("wait");
    let _ = std::fs::remove_dir_all(&dir);
}
