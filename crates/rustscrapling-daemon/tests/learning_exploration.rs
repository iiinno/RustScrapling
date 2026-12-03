//! Verifies #42: a host learned as Browser periodically probes cheaper tiers
//! (`auto` -> HTTP) and automatically downgrades back to HTTP when it succeeds.

use rustscrapling_daemon::{
    DaemonClient, DaemonConfig, DaemonServer, FetchBackend, FetchFuture, FetchRequest, FetchResult,
    FetchTier,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct SwitchingBackend {
    http_now_works: AtomicBool,
    seen_tiers: Mutex<Vec<FetchTier>>,
    calls: AtomicUsize,
}

impl FetchBackend for SwitchingBackend {
    fn fetch<'a>(&'a self, request: FetchRequest) -> FetchFuture<'a> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.seen_tiers.lock().unwrap().push(request.tier);
            let actual_tier = match request.tier {
                FetchTier::Auto => {
                    if self.http_now_works.load(Ordering::SeqCst) {
                        FetchTier::Http
                    } else {
                        FetchTier::Browser
                    }
                }
                other => other,
            };
            Ok(FetchResult {
                status: 200,
                final_url: request.url,
                headers: vec![("content-type".into(), "text/html; charset=utf-8".into())],
                body: b"<html><body><main><h1>Article</h1><p>Substantial visible text content for daemon learning test.</p></main></body></html>".to_vec(),
                tier: actual_tier,
                protocol: Some(
                    if actual_tier == FetchTier::Http {
                        "HTTP/2.0"
                    } else {
                        "CDP"
                    }
                    .into(),
                ),
            })
        })
    }
}

#[tokio::test]
async fn learned_browser_host_probes_auto_and_downgrades_to_http() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "rustscrapling-probe-{}-{nanos}",
        std::process::id()
    ));
    let state_file = dir.join("daemon.json");

    let backend = Arc::new(SwitchingBackend {
        http_now_works: AtomicBool::new(false),
        seen_tiers: Mutex::new(Vec::new()),
        calls: AtomicUsize::new(0),
    });

    std::env::set_var("RUSTSCRAPLING_DAEMON_PROBE_INTERVAL_SECS", "3600");
    std::env::set_var("RUSTSCRAPLING_DAEMON_PROBE_EVERY", "3");
    let cfg = DaemonConfig {
        state_file: state_file.clone(),
        site_interval: Duration::from_millis(1),
        learning_ttl: Duration::from_secs(3600),
        request_timeout: Duration::from_secs(5),
    };

    let server = DaemonServer::start(cfg, backend.clone()).await.unwrap();
    let client = DaemonClient::discover(&state_file)
        .await
        .unwrap()
        .expect("daemon running");

    // 1st request: Auto -> escalates to Browser, learns Browser
    let r1 = client
        .fetch(FetchRequest::get("http://probe.example/p1"))
        .await
        .unwrap();
    assert_eq!(r1.tier, FetchTier::Browser);

    // Now HTTP starts working again (e.g. bug fixed or transient block lifted)
    backend.http_now_works.store(true, Ordering::SeqCst);

    // 2nd & 3rd requests: use learned Browser (hits_since_probe = 1, 2)
    let r2 = client
        .fetch(FetchRequest::get("http://probe.example/p2"))
        .await
        .unwrap();
    assert_eq!(r2.tier, FetchTier::Browser);
    let r3 = client
        .fetch(FetchRequest::get("http://probe.example/p3"))
        .await
        .unwrap();
    assert_eq!(r3.tier, FetchTier::Browser);

    // 4th request (3rd hit since probe): triggers cheaper-tier probe (Auto -> Http)!
    let r4 = client
        .fetch(FetchRequest::get("http://probe.example/p4"))
        .await
        .unwrap();
    assert_eq!(r4.tier, FetchTier::Http);

    // 5th request: now learned as Http directly!
    let r5 = client
        .fetch(FetchRequest::get("http://probe.example/p5"))
        .await
        .unwrap();
    assert_eq!(r5.tier, FetchTier::Http);

    let tiers = backend.seen_tiers.lock().unwrap().clone();
    assert_eq!(
        tiers,
        vec![
            FetchTier::Auto,
            FetchTier::Browser,
            FetchTier::Browser,
            FetchTier::Auto,
            FetchTier::Http,
        ]
    );

    client.stop().await.unwrap();
    let _ = server.wait().await;
    let _ = std::fs::remove_dir_all(dir);
}
