//! Proxy credentials over CDP `Fetch.authRequired`, without a browser.
//!
//! The mock speaks just enough CDP for `BrowserClient::open_page` and then
//! plays the proxy's `407`: the only place a credential may appear is the
//! `Fetch.continueWithAuth` response, so the whole message log is searched for
//! the marker.

use futures_util::{SinkExt, StreamExt};
use rustscrapling_browser::{
    AddressPolicy, BrowserClient, BrowserError, LaunchOptions, NetGuard, ProxyAuth,
};
use serde_json::{json, Value};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::{accept_async, tungstenite::Message};

/// The credential marker a leak test looks for: it is not a real credential.
const MARKER: &str = "proxy-auth-marker-7f3c";
const USER: &str = "fixture-proxy-user";

/// Every command the mock received, in order.
type Log = Arc<Mutex<Vec<Value>>>;

/// Answers the CDP calls `open_page` makes, and after `Fetch.enable` is
/// acknowledged either plays a proxy authentication challenge
/// (`challenge_source`) or pauses one request (`pause`).
async fn mock_cdp(
    challenge_source: Option<&'static str>,
    pause: bool,
    log: Log,
    ready: mpsc::UnboundedSender<()>,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let message: Value = serde_json::from_str(&text).unwrap();
            let method = message["method"].as_str().unwrap().to_owned();
            let id = message["id"].clone();
            let session = message["sessionId"].clone();
            log.lock().unwrap().push(message);
            let result = match method.as_str() {
                "Target.createTarget" => json!({"targetId": "mock-tab"}),
                "Target.attachToTarget" => json!({"sessionId": "mock-session"}),
                "Fetch.enable" => {
                    // Reply first, then challenge: the page must be able to
                    // answer as soon as the domain is on.
                    let reply = json!({"id": id, "result": {}});
                    ws.send(Message::Text(reply.to_string().into()))
                        .await
                        .unwrap();
                    if let Some(source) = challenge_source {
                        let event = json!({
                            "method": "Fetch.authRequired",
                            "sessionId": session,
                            "params": {
                                "requestId": "mock-request",
                                "authChallenge": {
                                    "source": source,
                                    "origin": "http://fixture.invalid",
                                    "scheme": "basic",
                                    "realm": "fixture",
                                },
                            },
                        });
                        ws.send(Message::Text(event.to_string().into()))
                            .await
                            .unwrap();
                        let _ = ready.send(());
                    }
                    if pause {
                        let event = json!({
                            "method": "Fetch.requestPaused",
                            "sessionId": session,
                            "params": {
                                "requestId": "mock-paused",
                                "resourceType": "Script",
                                "request": {
                                    "url": "http://fixture.invalid/app.js",
                                    "method": "GET",
                                },
                            },
                        });
                        ws.send(Message::Text(event.to_string().into()))
                            .await
                            .unwrap();
                        let _ = ready.send(());
                    }
                    continue;
                }
                _ => json!({}),
            };
            let reply = json!({"id": id, "result": result});
            ws.send(Message::Text(reply.to_string().into()))
                .await
                .unwrap();
        }
    });
    endpoint
}

async fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..200 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

fn methods(log: &Log) -> Vec<String> {
    log.lock()
        .unwrap()
        .iter()
        .map(|message| message["method"].as_str().unwrap_or_default().to_owned())
        .collect()
}

fn find(log: &Log, method: &str) -> Vec<Value> {
    log.lock()
        .unwrap()
        .iter()
        .filter(|message| message["method"] == method)
        .cloned()
        .collect()
}

/// Credentials without a proxy server have nothing to answer for: the launch
/// is refused instead of holding a secret that is never used.
#[tokio::test(flavor = "multi_thread")]
async fn credentials_without_a_proxy_server_are_refused() {
    let mut launch = LaunchOptions::new(std::env::current_exe().unwrap());
    launch.proxy_auth = Some(ProxyAuth::new(USER, MARKER));
    // `BrowserClient` is not `Debug`, so the refusal is matched, not unwrapped.
    let error = match BrowserClient::launch(launch).await {
        Ok(_) => panic!("credentials without a proxy server were accepted"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("proxy"), "{error}");
    assert!(!error.to_string().contains(MARKER), "{error}");
}

/// The credentials reach Chrome only as the answer to a challenge the proxy
/// sent, and nothing else on the wire carries them.
#[tokio::test(flavor = "multi_thread")]
async fn proxy_credentials_are_supplied_only_in_the_auth_response() {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let (ready_tx, mut ready_rx) = mpsc::unbounded_channel();
    let endpoint = mock_cdp(Some("Proxy"), false, log.clone(), ready_tx).await;

    let client = BrowserClient::connect(&endpoint)
        .await
        .unwrap()
        .with_proxy_auth(Some(ProxyAuth::new(USER, MARKER)));
    let page = client.open_page(false).await.unwrap();
    ready_rx.recv().await.expect("the mock challenged the page");
    // The counter moves before the answer is sent from a spawned task, so wait
    // for the mock to have received the answer itself.
    wait_for("the auth answer", || {
        page.interception_counts().credentials_provided == 1
            && !find(&log, "Fetch.continueWithAuth").is_empty()
    })
    .await;

    let counts = page.interception_counts();
    assert_eq!(counts.auth_challenges, 1, "{counts:?}");
    assert_eq!(counts.credentials_provided, 1, "{counts:?}");
    // The mock sent no paused request, so the counter stays at zero here.
    assert_eq!(counts.requests_paused, 0, "{counts:?}");

    let enable = find(&log, "Fetch.enable");
    assert_eq!(enable.len(), 1, "{enable:?}");
    assert_eq!(enable[0]["params"]["handleAuthRequests"], json!(true));
    // Chrome refuses `handleAuthRequests` with an empty pattern list
    // ("Can't specify empty patterns with handleAuth set"), so every request
    // is paused and continued while the hook is on.
    assert_eq!(
        enable[0]["params"]["patterns"],
        json!([{"urlPattern": "*", "requestStage": "Request"}])
    );

    let answers = find(&log, "Fetch.continueWithAuth");
    assert_eq!(answers.len(), 1, "{answers:?}");
    assert_eq!(answers[0]["params"]["requestId"], json!("mock-request"));
    assert_eq!(
        answers[0]["params"]["authChallengeResponse"],
        json!({
            "response": "ProvideCredentials",
            "username": USER,
            "password": MARKER,
        })
    );

    // The whole log: exactly one message carries the credential, and it is
    // the auth answer. A `--proxy-server` command line, an event or a
    // diagnostic command would show up here.
    let carrying: Vec<String> = log
        .lock()
        .unwrap()
        .iter()
        .filter(|message| {
            serde_json::to_string(message)
                .unwrap_or_default()
                .contains(MARKER)
        })
        .map(|message| message["method"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(carrying, vec!["Fetch.continueWithAuth".to_owned()]);

    // The transport history names commands only.
    let history = client.commands().await.join("\n");
    assert!(!history.contains(MARKER), "{history}");
    assert!(!history.contains(USER), "{history}");
    let _ = page.close().await;
}

/// A challenge from the site itself is not the proxy's: it is cancelled, which
/// is what a browser without stored credentials does, and no credential is
/// sent. Without an answer the request would hang.
#[tokio::test(flavor = "multi_thread")]
async fn a_site_challenge_is_cancelled_and_sends_no_credential() {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let (ready_tx, mut ready_rx) = mpsc::unbounded_channel();
    let endpoint = mock_cdp(Some("Server"), false, log.clone(), ready_tx).await;

    let client = BrowserClient::connect(&endpoint)
        .await
        .unwrap()
        .with_proxy_auth(Some(ProxyAuth::new(USER, MARKER)));
    let page = client.open_page(false).await.unwrap();
    ready_rx.recv().await.expect("the mock challenged the page");
    wait_for("the cancel answer", || {
        page.interception_counts().auth_challenges == 1
            && !find(&log, "Fetch.continueWithAuth").is_empty()
    })
    .await;

    let answers = find(&log, "Fetch.continueWithAuth");
    assert_eq!(answers.len(), 1, "{answers:?}");
    assert_eq!(
        answers[0]["params"]["authChallengeResponse"],
        json!({ "response": "CancelAuth" })
    );
    let counts = page.interception_counts();
    assert_eq!(counts.credentials_provided, 0, "{counts:?}");
    let _ = page.close().await;
}

/// A paused request is continued while the auth hook is on: the pattern list
/// Chrome requires for `handleAuthRequests` must not stall the page.
#[tokio::test(flavor = "multi_thread")]
async fn a_paused_request_is_continued_while_the_auth_hook_is_on() {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let (ready_tx, mut ready_rx) = mpsc::unbounded_channel();
    let endpoint = mock_cdp(None, true, log.clone(), ready_tx).await;

    let client = BrowserClient::connect(&endpoint)
        .await
        .unwrap()
        .with_proxy_auth(Some(ProxyAuth::new(USER, MARKER)));
    let page = client.open_page(false).await.unwrap();
    ready_rx.recv().await.expect("the mock paused a request");
    wait_for("the request to be continued", || {
        !find(&log, "Fetch.continueRequest").is_empty()
    })
    .await;

    let continued = find(&log, "Fetch.continueRequest");
    assert_eq!(continued.len(), 1, "{continued:?}");
    assert_eq!(continued[0]["params"]["requestId"], json!("mock-paused"));
    assert_eq!(page.interception_counts().requests_paused, 1);
    // Continuing a request never carries the credential.
    assert!(!serde_json::to_string(&continued).unwrap().contains(MARKER));
    let _ = page.close().await;
}

/// An ordinary proxy (no credentials) never enables the `Fetch` domain.
#[tokio::test(flavor = "multi_thread")]
async fn a_proxy_without_credentials_leaves_the_fetch_domain_off() {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let (ready_tx, _ready_rx) = mpsc::unbounded_channel();
    let endpoint = mock_cdp(None, false, log.clone(), ready_tx).await;

    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let page = client.open_page(false).await.unwrap();
    assert_eq!(page.interception_counts().auth_challenges, 0);
    let methods = methods(&log);
    assert!(
        !methods.iter().any(|method| method.starts_with("Fetch.")),
        "{methods:?}"
    );
    let _ = page.close().await;
}

/// The resource block and the auth hook share one `Fetch.enable`: a second
/// call replaces both the pattern list and the flag, so switching resources
/// back off must keep the credentials working.
#[tokio::test(flavor = "multi_thread")]
async fn resource_blocking_and_proxy_auth_share_one_fetch_enable() {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let (ready_tx, _ready_rx) = mpsc::unbounded_channel();
    let endpoint = mock_cdp(None, false, log.clone(), ready_tx).await;

    let client = BrowserClient::connect(&endpoint)
        .await
        .unwrap()
        .with_proxy_auth(Some(ProxyAuth::new(USER, MARKER)));
    let page = client.open_page(false).await.unwrap();

    page.set_resources_disabled(true).await.unwrap();
    page.set_resources_disabled(false).await.unwrap();

    let enables = find(&log, "Fetch.enable");
    assert_eq!(enables.len(), 3, "{enables:?}");
    // 1: auth only, 2: block, 3: auth again after the block was switched off.
    // The pattern list is the same everywhere: Chrome rejects an empty one
    // together with `handleAuthRequests`.
    assert_eq!(
        enables[0]["params"]["patterns"],
        json!([{"urlPattern": "*", "requestStage": "Request"}])
    );
    assert_eq!(enables[0]["params"]["handleAuthRequests"], json!(true));
    assert_eq!(
        enables[1]["params"]["patterns"],
        json!([{"urlPattern": "*", "requestStage": "Request"}])
    );
    assert_eq!(enables[1]["params"]["handleAuthRequests"], json!(true));
    assert_eq!(
        enables[2]["params"]["patterns"],
        json!([{"urlPattern": "*", "requestStage": "Request"}])
    );
    assert_eq!(enables[2]["params"]["handleAuthRequests"], json!(true));
    // The credentials are never touched by either switch.
    assert!(find(&log, "Fetch.continueWithAuth").is_empty());
    let _ = page.close().await;
}

fn loopback_policy() -> Arc<dyn AddressPolicy> {
    Arc::new(|address: IpAddr| address.is_loopback())
}

/// D-027: the guard is the browser's only egress and needs no credential. A
/// launch that carries both is refused with a typed error instead of holding a
/// credential that would open a second egress the guard cannot police.
#[tokio::test(flavor = "multi_thread")]
async fn a_destination_guard_refuses_proxy_credentials() {
    let mut launch = LaunchOptions::new(std::env::current_exe().unwrap());
    launch.proxy = Some("http://127.0.0.1:3128".to_owned());
    launch.proxy_auth = Some(ProxyAuth::new(USER, MARKER));
    launch.net_guard = Some(NetGuard::new(loopback_policy()));
    // `BrowserClient` is not `Debug`, so the refusal is matched, not unwrapped.
    let error = match BrowserClient::launch(launch).await {
        Ok(_) => panic!("a destination guard was launched with proxy credentials"),
        Err(error) => error,
    };
    match &error {
        BrowserError::InvalidArgument(message) => assert_eq!(
            message,
            "a destination guard cannot be combined with a proxy credential"
        ),
        other => panic!("expected a typed refusal, got {other:?}"),
    }
    // The refusal must not echo the credential it refused.
    assert!(!error.to_string().contains(MARKER), "{error}");
}

/// D-027: a guarded launch never turns the `Fetch` domain on. Credentials are
/// refused with the guard, resource blocking is off and no local-document page
/// is opened, so the CDP log may not contain a single `Fetch.` command. The
/// launch runs against a stand-in binary that only publishes the CDP endpoint,
/// so the guard path is exercised without a browser.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_guarded_launch_never_enables_the_fetch_domain() {
    use std::os::unix::fs::PermissionsExt;

    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let (ready_tx, _ready_rx) = mpsc::unbounded_channel();
    let endpoint = mock_cdp(None, false, log.clone(), ready_tx).await;
    let port = endpoint
        .rsplit(':')
        .next()
        .expect("the mock endpoint ends with its port")
        .to_owned();

    let dir =
        std::env::temp_dir().join(format!("rustscrapling-guard-launch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let argv_log = dir.join("argv");
    let fake_chrome = dir.join("fake-chrome.sh");
    std::fs::write(
        &fake_chrome,
        format!(
            "#!/bin/sh\n\
             profile=\n\
             for arg in \"$@\"; do\n\
               case \"$arg\" in --user-data-dir=*) profile=\"${{arg#--user-data-dir=}}\" ;; esac\n\
             done\n\
             printf '%s\\n' \"$@\" > '{argv}'\n\
             printf '{port}\\n/devtools/browser/fake\\n' > \"$profile/DevToolsActivePort\"\n\
             exec sleep 60\n",
            argv = argv_log.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake_chrome, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut launch = LaunchOptions::new(&fake_chrome);
    launch.headless = true;
    launch.net_guard = Some(NetGuard::new(loopback_policy()));
    let client = BrowserClient::launch(launch).await.expect("guarded launch");
    let guard = client
        .net_guard_address()
        .expect("the guard proxy is running");
    let page = client.open_page(false).await.unwrap();

    // The guard's switches come last, so its loopback proxy is the browser's
    // only egress.
    let argv = std::fs::read_to_string(&argv_log).unwrap();
    assert!(argv.contains(&format!("--proxy-server={guard}")), "{argv}");
    assert!(argv.contains("--proxy-bypass-list=<-loopback>"), "{argv}");
    assert!(argv.contains("--disable-quic"), "{argv}");

    // And no command asked the browser to intercept anything.
    let methods = methods(&log);
    assert!(
        !methods.iter().any(|method| method.starts_with("Fetch.")),
        "{methods:?}"
    );
    let history = client.commands().await.join("\n");
    assert!(!history.contains("Fetch."), "{history}");

    let _ = page.close().await;
    let _ = client.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
