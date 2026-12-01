//! Upstream `init_script` without a Chrome or Obscura binary.
//!
//! Upstream registers the script on the browser context
//! (`_browsers/_base.py`: `ctx.add_init_script(path=config.init_script)`), so
//! every page of the session runs it before its own scripts. Playwright sends
//! that as `Page.addScriptToEvaluateOnNewDocument`, and this port sends the
//! same command once per page from `BrowserClient::open_page`, before the
//! caller can navigate it.

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::{net::TcpListener, sync::Mutex};
use tokio_tungstenite::{accept_async, tungstenite::Message};

use rustscrapling_browser::{BrowserClient, BrowserError, InitScript, INIT_SCRIPT_CDP_METHOD};

/// A CDP endpoint that answers the commands `open_page` sends and records all
/// of them. `refuse` makes it reject `Page.addScriptToEvaluateOnNewDocument`
/// the way an engine without the command would.
async fn mock_cdp(refuse: bool) -> (BrowserClient, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let recorded = Arc::new(Mutex::new(Vec::<Value>::new()));
    let sent = recorded.clone();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        let mut next_target = 0;
        while let Some(Ok(Message::Text(raw))) = socket.next().await {
            let command: Value = serde_json::from_str(&raw).unwrap();
            let method = command["method"].as_str().unwrap();
            sent.lock().await.push(command.clone());
            let reply = if method == "Target.createTarget" {
                next_target += 1;
                json!({"id": command["id"], "result": {"targetId": format!("tab-{next_target}")}})
            } else if method == "Target.attachToTarget" {
                json!({"id": command["id"], "result": {"sessionId": "init-page"}})
            } else if method == INIT_SCRIPT_CDP_METHOD && refuse {
                json!({
                    "id": command["id"],
                    "error": {"code": -32601, "message": "'Page.addScriptToEvaluateOnNewDocument' wasn't found"}
                })
            } else {
                json!({"id": command["id"], "result": {}})
            };
            socket
                .send(Message::Text(reply.to_string().into()))
                .await
                .unwrap();
        }
    });
    let client = BrowserClient::connect(&endpoint).await.unwrap();
    (client, recorded)
}

/// Every page the client opens gets the script, with the file's exact source.
#[tokio::test]
async fn the_script_is_registered_on_every_page() {
    let (client, recorded) = mock_cdp(false).await;
    let source = "window.__rustscrapling_init = 'from-file';\n";
    let client = client.with_init_script(Some(InitScript::from_source(source)));
    client.open_page(false).await.unwrap();
    client.open_page(false).await.unwrap();
    let commands = recorded.lock().await.clone();
    let registrations: Vec<&Value> = commands
        .iter()
        .filter(|command| command["method"] == INIT_SCRIPT_CDP_METHOD)
        .collect();
    assert_eq!(
        registrations.len(),
        2,
        "one registration per page: {commands:?}"
    );
    for registration in registrations {
        assert_eq!(registration["params"]["source"], json!(source));
        // Registered on the page's own session, not the browser session.
        assert_eq!(registration["sessionId"], "init-page");
    }
    // A registration that arrived after a navigation could not run before the
    // document's own scripts, so it must follow only `Page.enable`.
    let first_page_enable = commands
        .iter()
        .position(|command| command["method"] == "Page.enable")
        .expect("Page.enable");
    let first_registration = commands
        .iter()
        .position(|command| command["method"] == INIT_SCRIPT_CDP_METHOD)
        .expect("registration");
    assert!(first_page_enable < first_registration, "{commands:?}");
    assert!(
        !commands
            .iter()
            .any(|command| command["method"] == "Page.navigate"),
        "the registration must precede any navigation: {commands:?}"
    );
}

/// Upstream registers nothing when `init_script` is unset, so an untouched
/// session keeps the page's own scripts first.
#[tokio::test]
async fn a_session_without_a_script_registers_nothing() {
    let (client, recorded) = mock_cdp(false).await;
    client.open_page(false).await.unwrap();
    assert!(
        !recorded
            .lock()
            .await
            .iter()
            .any(|command| command["method"] == INIT_SCRIPT_CDP_METHOD),
        "no init script was requested"
    );
}

/// An engine that does not implement the command must fail the page open with
/// the option's name, not hand back a page that silently lacks the script.
#[tokio::test]
async fn a_refused_registration_is_reported_with_the_option_name() {
    let (client, _recorded) = mock_cdp(true).await;
    let client = client.with_init_script(Some(InitScript::from_source("1;")));
    let error = match client.open_page(false).await {
        Ok(_) => panic!("the engine refused the command, so no page may come back"),
        Err(error) => error,
    };
    assert!(matches!(error, BrowserError::Protocol(_)), "{error:?}");
    let message = error.to_string();
    assert!(message.contains("init_script"), "{message}");
    assert!(message.contains(INIT_SCRIPT_CDP_METHOD), "{message}");
}
