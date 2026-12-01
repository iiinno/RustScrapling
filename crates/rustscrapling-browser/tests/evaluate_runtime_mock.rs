//! D-007 追記: 明示評価でも `Runtime.enable` を送らないことをモック CDP で拘束する。
//!
//! 実 Chrome 試験（`chrome_data_e2e` / `local_chrome`）は `--ignored` なので、
//! CI の通常ジョブではこのモック試験だけが送信列を見る。`evaluate()` は
//! `Runtime.evaluate` のコマンド応答だけを使い、Runtime イベントを購読しない。
use futures_util::{SinkExt, StreamExt};
use rustscrapling_browser::{BrowserClient, BrowserError};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::{net::TcpListener, sync::Mutex};
use tokio_tungstenite::{accept_async, tungstenite::Message};

#[tokio::test]
async fn explicit_evaluation_never_enables_runtime() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let recorded = Arc::new(Mutex::new(Vec::<Value>::new()));
    let sent = recorded.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(raw))) = socket.next().await {
            let cmd: Value = serde_json::from_str(&raw).unwrap();
            let method = cmd["method"].as_str().unwrap();
            let result = match method {
                "Target.createTarget" => json!({"targetId":"runtime-tab"}),
                "Target.attachToTarget" => json!({"sessionId":"runtime-page"}),
                "Page.enable"
                | "Page.setLifecycleEventsEnabled"
                | "Emulation.setFocusEmulationEnabled"
                | "Target.closeTarget" => json!({}),
                "Runtime.evaluate" => match cmd["params"]["expression"].as_str().unwrap() {
                    "2 + 3" => json!({"result":{"type":"number","value":5}}),
                    // 例外はコマンド応答の `exceptionDetails` に載る。
                    _ => json!({
                        "result":{"type":"object","subtype":"error"},
                        "exceptionDetails":{"text":"Uncaught","exception":{"description":"Error: boom"}}
                    }),
                },
                other => panic!("unexpected CDP method: {other}"),
            };
            if !method.starts_with("Target.") {
                assert_eq!(cmd["sessionId"], "runtime-page");
            }
            sent.lock().await.push(cmd.clone());
            socket
                .send(Message::Text(
                    json!({"id":cmd["id"],"result":result}).to_string().into(),
                ))
                .await
                .unwrap();
        }
    });

    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let page = client.open_page(false).await.unwrap();
    assert_eq!(page.evaluate("2 + 3").await.unwrap().as_i64(), Some(5));
    assert!(matches!(
        page.evaluate("throw new Error('boom')").await,
        Err(BrowserError::Protocol(_))
    ));

    let commands = recorded.lock().await.clone();
    let methods: Vec<&str> = commands
        .iter()
        .map(|command| command["method"].as_str().unwrap())
        .collect();
    assert!(
        methods.contains(&"Runtime.evaluate"),
        "evaluation must go through Runtime.evaluate: {methods:?}"
    );
    assert!(
        !methods.contains(&"Runtime.enable"),
        "explicit evaluation must not enable Runtime: {methods:?}"
    );
    // 記録は `commands()`（product API）とも一致する。
    let history = client.commands().await;
    assert!(!history.iter().any(|method| method == "Runtime.enable"));

    page.close().await.unwrap();
    server.abort();
}
