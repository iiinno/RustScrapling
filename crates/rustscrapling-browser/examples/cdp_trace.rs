//! Diagnostic: print the CDP messages one navigation produces.
//! cargo run -p rustscrapling-browser --example cdp_trace -- ws://127.0.0.1:9222/devtools/browser URL
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::Instant;
use tokio_tungstenite::tungstenite::Message;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (mut ws, _) = tokio_tungstenite::connect_async(&args[1]).await.unwrap();
    let start = Instant::now();
    let mut id = 0;
    let mut session: Option<String> = None;
    let mut send = |method: &str, params: Value, session: &Option<String>| {
        id += 1;
        let mut msg = json!({"id": id, "method": method, "params": params});
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        println!("{:>7.3} -> {id} {method}", start.elapsed().as_secs_f64());
        Message::Text(msg.to_string().into())
    };
    ws.send(send(
        "Target.createTarget",
        json!({"url":"about:blank"}),
        &None,
    ))
    .await
    .unwrap();
    let mut stage = 0;
    // Optional third argument: seconds after Page.navigate to probe whether
    // the server answers DOM.getDocument while the navigation is pending.
    let probe: Option<f64> = args.get(3).and_then(|a| a.parse().ok());
    let mut probed = false;
    loop {
        let next = tokio::time::timeout(std::time::Duration::from_millis(200), ws.next()).await;
        if let (Some(after), false) = (probe, probed) {
            if stage >= 4 && start.elapsed().as_secs_f64() > after {
                probed = true;
                ws.send(send("DOM.getDocument", json!({"depth":1}), &session))
                    .await
                    .unwrap();
            }
        }
        let text = match next {
            Ok(Some(Ok(Message::Text(text)))) => text,
            Ok(_) => break,
            Err(_) => {
                if start.elapsed().as_secs_f64() > 30.0 {
                    break;
                }
                continue;
            }
        };
        let v: Value = serde_json::from_str(&text).unwrap();
        let t = start.elapsed().as_secs_f64();
        if let Some(m) = v.get("method").and_then(Value::as_str) {
            let p = &v["params"];
            let extra = match m {
                "Network.responseReceived" => format!(
                    "{} {} {}",
                    p["type"],
                    p["response"]["status"],
                    p["response"]["url"]
                        .as_str()
                        .unwrap_or("")
                        .chars()
                        .take(90)
                        .collect::<String>()
                ),
                "Network.requestWillBeSent" => format!(
                    "{} {}",
                    p["type"],
                    p["request"]["url"]
                        .as_str()
                        .unwrap_or("")
                        .chars()
                        .take(90)
                        .collect::<String>()
                ),
                "Page.frameNavigated" => format!(
                    "parent={} url={}",
                    p["frame"]["parentId"], p["frame"]["url"]
                ),
                _ => String::new(),
            };
            println!("{t:>7.3} ev {m} {extra}");
            continue;
        }
        println!(
            "{t:>7.3} <- {} {}",
            v["id"],
            text.chars().take(160).collect::<String>()
        );
        match stage {
            0 => {
                let tid = v["result"]["targetId"].as_str().unwrap().to_owned();
                ws.send(send(
                    "Target.attachToTarget",
                    json!({"targetId":tid,"flatten":true}),
                    &None,
                ))
                .await
                .unwrap();
            }
            1 => {
                session = v["result"]["sessionId"].as_str().map(str::to_owned);
                ws.send(send("Page.enable", json!({}), &session))
                    .await
                    .unwrap();
            }
            2 => {
                ws.send(send("Network.enable", json!({}), &session))
                    .await
                    .unwrap();
            }
            3 => {
                ws.send(send("Page.navigate", json!({"url": args[2]}), &session))
                    .await
                    .unwrap();
            }
            _ => {}
        }
        stage += 1;
        if t > 30.0 {
            break;
        }
    }
}
