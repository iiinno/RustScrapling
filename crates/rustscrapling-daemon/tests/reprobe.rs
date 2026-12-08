//! #42: a host learned on a browser tier is tried from HTTP again, after a
//! restart and then periodically, instead of staying on the browser for the
//! whole life of the route.
use rustscrapling_daemon::{
    DaemonClient, DaemonConfig, DaemonServer, FetchBackend, FetchFuture, FetchRequest, FetchResult,
    FetchTier,
};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A page only a browser serves: the policy's ladder ends on the browser
/// tier whatever tier it starts from.
#[derive(Default)]
struct BrowserPage {
    seen: Mutex<Vec<(FetchTier, bool, bool)>>,
}

impl FetchBackend for BrowserPage {
    fn fetch<'a>(&'a self, request: FetchRequest) -> FetchFuture<'a> {
        Box::pin(async move {
            self.seen.lock().unwrap().push((
                request.tier,
                request.learned_route,
                request.hedge_browser,
            ));
            Ok(FetchResult {
                status: 200,
                final_url: request.url,
                headers: vec![("Content-Type".into(), "text/html".into())],
                body: format!(
                    "<html><body><main><p>{}</p></main></body></html>",
                    "Rendered text of a page that needs a browser. ".repeat(10)
                )
                .into_bytes(),
                tier: FetchTier::Browser,
                protocol: Some("CDP".into()),
                actions: Vec::new(),
                auth: None,
            })
        })
    }
}

#[tokio::test]
async fn a_browser_route_is_probed_from_http_after_a_restart() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "rustscrapling-reprobe-{}-{stamp}",
        std::process::id()
    ));
    let config = DaemonConfig {
        state_file: dir.join("state.json"),
        site_interval: Duration::ZERO,
        learning_ttl: Duration::from_secs(60),
        request_timeout: Duration::from_secs(5),
        public_only: false,
        ..DaemonConfig::default()
    };
    // Distinct paths: the response cache must not answer for the backend.
    let page = |n: u32| FetchRequest::get(format!("https://spa.example/page{n}"));

    let first = Arc::new(BrowserPage::default());
    let server = DaemonServer::start(config.clone(), first.clone())
        .await
        .unwrap();
    let client = DaemonClient::from_state_file(&config.state_file).unwrap();
    client.fetch(page(1)).await.unwrap();
    client.fetch(page(2)).await.unwrap();
    assert_eq!(
        *first.seen.lock().unwrap(),
        [
            (FetchTier::Auto, false, false),
            (FetchTier::Browser, true, false)
        ],
        "a fresh route is used until its next probe"
    );
    client.stop().await.unwrap();
    server.wait().await.unwrap();

    let second = Arc::new(BrowserPage::default());
    let server = DaemonServer::start(config.clone(), second.clone())
        .await
        .unwrap();
    let client = DaemonClient::from_state_file(&config.state_file).unwrap();
    client.fetch(page(3)).await.unwrap();
    client.fetch(page(4)).await.unwrap();
    assert_eq!(
        *second.seen.lock().unwrap(),
        [
            (FetchTier::Http, true, true),
            (FetchTier::Browser, true, false)
        ],
        "a restored route is probed from HTTP once, then kept"
    );
    client.stop().await.unwrap();
    server.wait().await.unwrap();

    // `learning stats` shows the daemon's routes next to the tier statistics.
    let routes = rustscrapling_daemon::learned_routes(&dir.join("state.json.sqlite3")).unwrap();
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].0, "spa.example");
    assert_eq!(routes[0].1, FetchTier::Browser);
    assert!(routes[0].2 > 0 && routes[0].2 <= 60);
    std::fs::remove_dir_all(dir).unwrap();
}
