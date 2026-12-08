//! The daemon stops working on a fetch when the caller's budget is spent.
use rustscrapling_daemon::{
    DaemonClient, DaemonConfig, DaemonError, DaemonServer, FetchBackend, FetchFuture, FetchRequest,
    FetchResult, FetchTier,
};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct Directory(PathBuf);
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// First call: success through the browser, so the host learns that tier.
/// Later calls: each takes 700 ms; the learned route fails with a retryable
/// error and the retry through `auto` would then succeed.
struct Slow {
    calls: Mutex<usize>,
}

impl FetchBackend for Slow {
    fn fetch<'a>(&'a self, request: FetchRequest) -> FetchFuture<'a> {
        Box::pin(async move {
            let call = {
                let mut calls = self.calls.lock().unwrap();
                *calls += 1;
                *calls
            };
            if call > 1 {
                tokio::time::sleep(Duration::from_millis(700)).await;
            }
            if call == 2 {
                return Err(DaemonError::new("transport", "learned browser failed"));
            }
            Ok(FetchResult {
                status: 200,
                final_url: request.url,
                headers: vec![],
                body: b"usable content".to_vec(),
                tier: if call == 1 {
                    FetchTier::Browser
                } else {
                    FetchTier::Http
                },
                protocol: None,
                actions: Vec::new(),
                auth: None,
            })
        })
    }
}

#[tokio::test]
async fn a_learned_route_and_its_retry_share_one_deadline() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "rustscrapling-budget-{}-{stamp}",
        std::process::id()
    ));
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
    }
    #[cfg(not(unix))]
    std::fs::create_dir(&path).unwrap();
    let directory = Directory(path);
    let config = DaemonConfig {
        state_file: directory.0.join("state.json"),
        site_interval: Duration::ZERO,
        learning_ttl: Duration::from_secs(60),
        request_timeout: Duration::from_secs(1),
        public_only: false,
        ..DaemonConfig::default()
    };
    let server = DaemonServer::start(
        config.clone(),
        Arc::new(Slow {
            calls: Mutex::new(0),
        }),
    )
    .await
    .unwrap();
    let client = DaemonClient::discover(&config.state_file)
        .await
        .unwrap()
        .unwrap();
    client
        .fetch(FetchRequest::get("http://127.0.0.1:9/learn"))
        .await
        .unwrap();

    // 700 ms on the learned route plus 700 ms on the retry is past the 1 s
    // budget, even though each attempt alone fits in it.
    let started = Instant::now();
    let error = client
        .fetch(FetchRequest::get("http://127.0.0.1:9/again"))
        .await
        .unwrap_err();
    let elapsed = started.elapsed();
    client.stop().await.unwrap();
    server.wait().await.unwrap();
    assert_eq!(error.kind, "timeout");
    assert!(
        elapsed < Duration::from_millis(1_300),
        "took {elapsed:?} for a 1 s budget"
    );
}
