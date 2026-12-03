//! Navigation event ordering against a mock CDP server. No browser and no
//! external network: these reproduce the two races that made G-04 browser
//! fetches return a half-parsed document or a status of 0.
use futures_util::{SinkExt, StreamExt};
use rustscrapling_browser::{BrowserClient, BrowserGetOptions};
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::Message};

const TARGET: &str = "race-tab";
const SESSION: &str = "race-session";

/// A CDP server for one page. `events` decides what is emitted after
/// `Page.navigate`; all other commands are answered from the match below.
async fn serve<F>(events: F) -> String
where
    F: Fn() -> Vec<Value> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(socket).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let request: Value = serde_json::from_str(&text).unwrap();
            let method = request["method"].as_str().unwrap_or_default();
            let result = match method {
                "Target.createTarget" => json!({"targetId":TARGET}),
                "Target.attachToTarget" => json!({"sessionId":SESSION}),
                "Page.enable"
                | "Page.setLifecycleEventsEnabled"
                | "Emulation.setFocusEmulationEnabled"
                | "Network.enable" => json!({}),
                "Page.navigate" => json!({"frameId":TARGET,"loaderId":"nav-loader"}),
                "Page.getFrameTree" => {
                    json!({"frameTree":{"frame":{"id":TARGET,"url":"http://example.test/new"}}})
                }
                "DOM.getDocument" => json!({"root":{
                    "nodeId":1,"backendNodeId":1,"nodeType":9,"nodeName":"#document",
                    "localName":"","nodeValue":""
                }}),
                "DOM.getOuterHTML" => json!({"outerHTML":"<html><body>new document</body></html>"}),
                // The thin-page check reads the rendered text length (#38).
                "Runtime.evaluate" => json!({"result":{"type":"number","value":1000}}),
                other => panic!("unexpected CDP command: {other}"),
            };
            ws.send(Message::Text(
                json!({"id":request["id"],"result":result})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            if method != "Page.navigate" {
                continue;
            }
            for event in events() {
                if event["method"] == "__delay" {
                    tokio::time::sleep(Duration::from_millis(
                        event["milliseconds"].as_u64().unwrap_or_default(),
                    ))
                    .await;
                    continue;
                }
                ws.send(Message::Text(event.to_string().into()))
                    .await
                    .unwrap();
            }
        }
    });
    endpoint
}

fn event(method: &str, params: Value) -> Value {
    json!({"method":method,"sessionId":SESSION,"params":params})
}

#[tokio::test]
async fn a_stale_about_blank_load_does_not_complete_the_navigation() {
    let endpoint = serve(|| {
        vec![
            // A late initial about:blank commit/load for the same frame. Its
            // loader id is not the one Page.navigate reported.
            event(
                "Page.frameNavigated",
                json!({"frame":{"id":TARGET,"loaderId":"blank-loader","url":"about:blank"}}),
            ),
            event("Page.loadEventFired", json!({"timestamp":1.0})),
            json!({"method":"__delay","milliseconds":250}),
            event(
                "Page.frameNavigated",
                json!({"frame":{"id":TARGET,"loaderId":"nav-loader",
                    "url":"http://example.test/new"}}),
            ),
            event("Page.loadEventFired", json!({"timestamp":2.0})),
        ]
    })
    .await;
    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let page = client.open_page(true).await.unwrap();
    let started = Instant::now();
    page.navigate("http://example.test/new", Duration::from_secs(5))
        .await
        .unwrap();
    assert!(
        started.elapsed() >= Duration::from_millis(200),
        "the about:blank load must not satisfy this navigation (returned in {:?})",
        started.elapsed()
    );
    assert_eq!(
        page.source().await.unwrap(),
        "<html><body>new document</body></html>"
    );
}

#[tokio::test]
async fn a_data_received_burst_does_not_evict_the_document_response() {
    let endpoint = serve(|| {
        let mut events = vec![
            event(
                "Network.responseReceived",
                json!({"requestId":"doc","type":"Document","response":{
                    "url":"http://example.test/new","status":200,
                    "mimeType":"text/html","headers":{"Content-Type":"text/html"}
                }}),
            ),
            event(
                "Page.frameNavigated",
                json!({"frame":{"id":TARGET,"loaderId":"nav-loader",
                    "url":"http://example.test/new"}}),
            ),
        ];
        // More subresources than the 128-record ring holds. The transport
        // drops these chunks before they can push the Document record out.
        for number in 0..300 {
            events.push(event(
                "Network.dataReceived",
                json!({"requestId":"doc","timestamp":number as f64,
                    "dataLength":1024,"encodedDataLength":1024}),
            ));
        }
        events.push(event("Page.loadEventFired", json!({"timestamp":3.0})));
        events
    })
    .await;
    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let response = client
        .get(
            "http://example.test/new",
            BrowserGetOptions {
                navigation_timeout: Duration::from_secs(5),
                capture_network: true,
                settings: None,
                referrer: None,
                max_recorded_requests: rustscrapling_browser::UPSTREAM_MAX_RECORDED_REQUESTS,
                wait: Default::default(),
            },
        )
        .await
        .unwrap();
    assert_eq!(response.status, Some(200), "{response:?}");
    assert!(response.body.contains("new document"), "{response:?}");
    assert!(
        response
            .network
            .iter()
            .any(|record| record.resource_type.as_deref() == Some("Document")
                && record.status == Some(200)),
        "document response was lost: {:?}",
        response.network
    );
}

#[tokio::test]
async fn source_retries_after_the_document_was_replaced() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(socket).await.unwrap();
        let mut documents = 0;
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let request: Value = serde_json::from_str(&text).unwrap();
            let method = request["method"].as_str().unwrap_or_default();
            let mut error = None;
            let result = match method {
                "Target.createTarget" => json!({"targetId":TARGET}),
                "Target.attachToTarget" => json!({"sessionId":SESSION}),
                "Page.enable"
                | "Page.setLifecycleEventsEnabled"
                | "Emulation.setFocusEmulationEnabled" => json!({}),
                "Page.navigate" => json!({"frameId":TARGET,"loaderId":"nav-loader"}),
                "DOM.getDocument" => {
                    documents += 1;
                    json!({"root":{"nodeId":documents,"backendNodeId":documents,
                        "nodeType":9,"nodeName":"#document","localName":"","nodeValue":""}})
                }
                "DOM.getOuterHTML" => {
                    if documents == 1 {
                        // The site replaced its document between the two commands.
                        error = Some(json!({"code":-32000,
                            "message":"Could not find node with given id"}));
                        json!({})
                    } else {
                        json!({"outerHTML":"<html><body>replaced document</body></html>"})
                    }
                }
                // The thin-page check reads the rendered text length (#38).
                "Runtime.evaluate" => json!({"result":{"type":"number","value":1000}}),
                other => panic!("unexpected CDP command: {other}"),
            };
            let mut message = json!({"id":request["id"],"result":result});
            if let Some(error) = error {
                message["error"] = error;
            }
            ws.send(Message::Text(message.to_string().into()))
                .await
                .unwrap();
            if method == "Page.navigate" {
                for event in [
                    event(
                        "Page.frameNavigated",
                        json!({"frame":{"id":TARGET,"loaderId":"nav-loader",
                            "url":"http://example.test/new"}}),
                    ),
                    event("Page.loadEventFired", json!({"timestamp":4.0})),
                ] {
                    ws.send(Message::Text(event.to_string().into()))
                        .await
                        .unwrap();
                }
            }
        }
    });
    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let page = client.open_page(false).await.unwrap();
    page.navigate("http://example.test/new", Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(
        page.source().await.unwrap(),
        "<html><body>replaced document</body></html>"
    );
}

#[tokio::test]
async fn a_top_level_response_with_an_unexpected_type_keeps_its_status() {
    // Some navigations (service-worker or early-hints paths) report the
    // top-level response under a type other than "Document". The URL still
    // identifies it as the navigation's response, so its status is kept.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(socket).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let request: Value = serde_json::from_str(&text).unwrap();
            let method = request["method"].as_str().unwrap_or_default();
            let result = match method {
                "Target.createTarget" => json!({"targetId":TARGET}),
                "Target.attachToTarget" => json!({"sessionId":SESSION}),
                "Page.enable"
                | "Page.setLifecycleEventsEnabled"
                | "Emulation.setFocusEmulationEnabled"
                | "Network.enable" => json!({}),
                "Page.navigate" => json!({"frameId":TARGET,"loaderId":"nav-loader"}),
                "Page.getFrameTree" => {
                    json!({"frameTree":{"frame":{"id":TARGET,"url":"http://example.test/new"}}})
                }
                "DOM.getDocument" => json!({"root":{
                    "nodeId":1,"backendNodeId":1,"nodeType":9,"nodeName":"#document",
                    "localName":"","nodeValue":""
                }}),
                "DOM.getOuterHTML" => {
                    json!({"outerHTML":"<html><body>typed document</body></html>"})
                }
                // The thin-page check reads the rendered text length (#38).
                "Runtime.evaluate" => json!({"result":{"type":"number","value":1000}}),
                other => panic!("unexpected CDP command: {other}"),
            };
            ws.send(Message::Text(
                json!({"id":request["id"],"result":result})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            if method == "Page.navigate" {
                for event in [
                    event(
                        "Network.responseReceived",
                        json!({"requestId":"doc","type":"Fetch","response":{
                            "url":"http://example.test/new","status":200,
                            "mimeType":"text/html","headers":{"Content-Type":"text/html"}
                        }}),
                    ),
                    event(
                        "Page.frameNavigated",
                        json!({"frame":{"id":TARGET,"loaderId":"nav-loader",
                            "url":"http://example.test/new"}}),
                    ),
                    event("Page.loadEventFired", json!({"timestamp":5.0})),
                ] {
                    ws.send(Message::Text(event.to_string().into()))
                        .await
                        .unwrap();
                }
            }
        }
    });
    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let response = client
        .get(
            "http://example.test/new",
            BrowserGetOptions {
                navigation_timeout: Duration::from_secs(5),
                capture_network: true,
                settings: None,
                referrer: None,
                max_recorded_requests: rustscrapling_browser::UPSTREAM_MAX_RECORDED_REQUESTS,
                wait: Default::default(),
            },
        )
        .await
        .unwrap();
    assert_eq!(response.status, Some(200), "{response:?}");
    assert!(response.body.contains("typed document"), "{response:?}");
    // The ring keeps the type CDP reported; only the navigation copy is
    // labelled Document so the status lookup can find it.
    assert!(response
        .network
        .iter()
        .any(|record| record.resource_type.as_deref() == Some("Fetch")));
}

#[tokio::test]
async fn the_document_response_survives_more_than_the_record_ring() {
    // 200 subresources are more than the bounded record ring holds; the MCP
    // status lookup consumes take_network(), so the navigation's Document
    // response must still be in that list.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(socket).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let request: Value = serde_json::from_str(&text).unwrap();
            let method = request["method"].as_str().unwrap_or_default();
            let result = match method {
                "Target.createTarget" => json!({"targetId":TARGET}),
                "Target.attachToTarget" => json!({"sessionId":SESSION}),
                "Page.enable"
                | "Page.setLifecycleEventsEnabled"
                | "Emulation.setFocusEmulationEnabled"
                | "Network.enable" => json!({}),
                "Page.navigate" => json!({"frameId":TARGET,"loaderId":"nav-loader"}),
                // The thin-page check reads the rendered text length (#38).
                "Runtime.evaluate" => json!({"result":{"type":"number","value":1000}}),
                other => panic!("unexpected CDP command: {other}"),
            };
            ws.send(Message::Text(
                json!({"id":request["id"],"result":result})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            if method != "Page.navigate" {
                continue;
            }
            let mut events = vec![event(
                "Network.responseReceived",
                json!({"requestId":"doc","type":"Document","response":{
                    "url":"http://example.test/new","status":200,
                    "mimeType":"text/html","headers":{"Content-Type":"text/html"}
                }}),
            )];
            for number in 0..200 {
                events.push(event(
                    "Network.responseReceived",
                    json!({"requestId":format!("asset-{number}"),"type":"Image",
                        "response":{"url":format!("http://example.test/{number}.png"),
                            "status":200,"mimeType":"image/png"}}),
                ));
            }
            events.push(event(
                "Page.frameNavigated",
                json!({"frame":{"id":TARGET,"loaderId":"nav-loader",
                    "url":"http://example.test/new"}}),
            ));
            events.push(event("Page.loadEventFired", json!({"timestamp":6.0})));
            for event in events {
                ws.send(Message::Text(event.to_string().into()))
                    .await
                    .unwrap();
            }
        }
    });
    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let page = client.open_page(true).await.unwrap();
    page.navigate("http://example.test/new", Duration::from_secs(5))
        .await
        .unwrap();
    let records = page.take_network().await;
    assert!(
        records
            .iter()
            .any(|record| record.resource_type.as_deref() == Some("Document")
                && record.status == Some(200)
                && record.url == "http://example.test/new"),
        "document response was evicted: {} records",
        records.len()
    );
}
