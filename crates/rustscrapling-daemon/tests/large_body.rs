//! A fetched body near the HTTP body limit (32 MiB) reaches the client intact.
//! Before the body travelled as base64, a PDF of about 5 MB failed with
//! `size: IPC reply exceeds 16MiB`.

use rustscrapling_daemon::{
    DaemonClient, DaemonConfig, DaemonServer, FetchBackend, FetchFuture, FetchRequest, FetchResult,
    FetchTier,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct FixtureDirectory(PathBuf);
impl Drop for FixtureDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const BODY_BYTES: usize = 32 * 1024 * 1024;

fn body() -> Vec<u8> {
    let mut body = b"%PDF-1.7\n".to_vec();
    body.extend((0..BODY_BYTES - body.len()).map(|i| (i * 31 % 251) as u8));
    body
}

struct LargePdf;

impl FetchBackend for LargePdf {
    fn fetch<'a>(&'a self, request: FetchRequest) -> FetchFuture<'a> {
        Box::pin(async move {
            Ok(FetchResult {
                status: 200,
                final_url: request.url,
                headers: vec![("content-type".into(), "application/pdf".into())],
                body: body(),
                tier: FetchTier::Http,
                protocol: None,
                actions: Vec::new(),
                auth: None,
            })
        })
    }
}

#[tokio::test]
async fn body_at_the_http_limit_crosses_ipc() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "rustscrapling-large-body-{}-{stamp}",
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
    let directory = FixtureDirectory(path);
    let config = DaemonConfig {
        state_file: directory.0.join("state.json"),
        site_interval: Duration::ZERO,
        request_timeout: Duration::from_secs(30),
        public_only: false,
        ..DaemonConfig::default()
    };
    let server = DaemonServer::start(config.clone(), Arc::new(LargePdf))
        .await
        .unwrap();
    let client = DaemonClient::discover(&config.state_file)
        .await
        .unwrap()
        .unwrap();

    let result = client
        .fetch(FetchRequest {
            tier: FetchTier::Http,
            ..FetchRequest::get("http://127.0.0.1:9/large.pdf")
        })
        .await;
    client.stop().await.unwrap();
    server.wait().await.unwrap();

    let result = result.unwrap();
    assert_eq!(result.body.len(), BODY_BYTES);
    assert!(result.body == body());
}
