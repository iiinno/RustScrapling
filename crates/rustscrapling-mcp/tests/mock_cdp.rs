//! Full MCP-to-CDP transport contract test without depending on a Chrome binary.
//!
//! The mock models what the state path needs from Chrome (measured on Chrome
//! 159): `DOMStorage` can only address an origin that a frame is currently
//! showing, so a second origin is reached through an extra tab whose document
//! the `Fetch` domain fulfils from memory. `Target.createTarget` hands out a new
//! target per tab, and a navigation on a tab with `Fetch` enabled stays paused
//! until the client fulfils it.
use futures_util::{SinkExt, StreamExt};
use rustscrapling_mcp::RustScraplingMcp;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use tokio::{net::TcpListener, sync::Mutex};
use tokio_tungstenite::{accept_async, tungstenite::Message};

async fn call(server: &RustScraplingMcp, name: &str, args: Value) -> rmcp::model::CallToolResult {
    server
        .execute_tool(name, args.as_object().unwrap().clone())
        .await
        .unwrap()
}

/// The first tab keeps the ids other assertions in this file use.
fn session_for(target: &str) -> String {
    if target == "mock-tab" {
        "mock-session".to_owned()
    } else {
        format!("{target}-session")
    }
}

fn frame_for(session: &str) -> String {
    if session == "mock-session" {
        "mock-frame".to_owned()
    } else {
        format!("{session}-frame")
    }
}

#[tokio::test]
async fn state_roundtrip_and_screenshots_via_mock_cdp() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let cookies = Arc::new(Mutex::new(vec![
        json!({"name":"sid","value":"initial","domain":"example.test","path":"/","expires":-1,"size":12,"session":true,"priority":"Medium"}),
    ]));
    let local_storage = Arc::new(Mutex::new(vec![
        ("token".to_owned(), "sensitive-initial".to_owned()),
        ("name".to_owned(), "test".to_owned()),
    ]));
    // Storage of every origin but the first tab's `http://example.test/`,
    // keyed by CDP storage key.
    let other_storage = Arc::new(Mutex::new(BTreeMap::<String, Vec<(String, String)>>::new()));
    let captures = Arc::new(Mutex::new(Vec::<Value>::new()));
    let input_actions = Arc::new(Mutex::new(Vec::<Value>::new()));
    let indexed_db_calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    // A local-document tab must answer everything itself: the matching
    // top-level document is fulfilled and every other request is aborted.
    // Record all three answers so the abort branch is observable, not just
    // assumed (M-2: without a paused non-document request it never runs).
    let aborted = Arc::new(Mutex::new(Vec::<Value>::new()));
    let continued = Arc::new(Mutex::new(Vec::<Value>::new()));
    let fulfilled_unknown = Arc::new(Mutex::new(Vec::<Value>::new()));
    let server_cookies = cookies.clone();
    let server_captures = captures.clone();
    let server_input_actions = input_actions.clone();
    let server_local_storage = local_storage.clone();
    let server_other_storage = other_storage.clone();
    let server_indexed_db_calls = indexed_db_calls.clone();
    let server_aborted = aborted.clone();
    let server_continued = continued.clone();
    let server_fulfilled_unknown = fulfilled_unknown.clone();
    let mock = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        let mut targets: Vec<String> = Vec::new();
        let mut origins: BTreeMap<String, String> = BTreeMap::new();
        let mut fetch_enabled: BTreeSet<String> = BTreeSet::new();
        let mut paused: BTreeMap<String, (String, String, String)> = BTreeMap::new();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let message: Value = serde_json::from_str(&text).unwrap();
            let method = message["method"].as_str().unwrap();
            let params = &message["params"];
            let session = message["sessionId"].as_str().unwrap_or_default().to_owned();
            let frame_id = frame_for(&session);
            let origin = origins
                .get(&session)
                .cloned()
                .unwrap_or_else(|| "about:blank".to_owned());
            let storage_key = format!("{origin}/");
            let mut events: Vec<Value> = Vec::new();
            let result = match method {
                "Target.createTarget" => {
                    let target = if targets.is_empty() {
                        "mock-tab".to_owned()
                    } else {
                        format!("mock-tab-{}", targets.len() + 1)
                    };
                    targets.push(target.clone());
                    json!({"targetId": target})
                }
                "Target.attachToTarget" => {
                    let session = session_for(params["targetId"].as_str().unwrap());
                    origins.insert(session.clone(), "about:blank".to_owned());
                    json!({"sessionId": session})
                }
                "Page.navigate" => {
                    let url = params["url"].as_str().unwrap();
                    let parsed = url::Url::parse(url).unwrap();
                    let origin = parsed.origin().ascii_serialization();
                    origins.insert(session.clone(), origin.clone());
                    let document = json!({
                        "method": "Page.frameNavigated",
                        "sessionId": session,
                        "params": {"frame": {"id": frame_id, "url": format!("{origin}/")}},
                    });
                    if fetch_enabled.contains(&session) {
                        // The document is not committed until the client
                        // fulfils the paused request from memory.
                        let request_id = format!("request-{session}");
                        paused.insert(
                            request_id.clone(),
                            (session.clone(), origin.clone(), frame_id.clone()),
                        );
                        events.push(json!({
                            "method": "Fetch.requestPaused",
                            "sessionId": session,
                            "params": {
                                "requestId": request_id,
                                "resourceType": "Document",
                                "request": {"url": format!("{origin}/"), "method": "GET"},
                            },
                        }));
                        // A real page also asks for subresources of its own
                        // origin, for third-party ones, and can be navigated to
                        // a different document. None of those may leave the
                        // machine, so the mock pauses them as well and the
                        // client has to abort each one.
                        for (suffix, resource_type, url) in [
                            ("subresource", "Stylesheet", format!("{origin}/app.css")),
                            (
                                "third-party",
                                "Image",
                                "http://third-party.test/pixel.png".to_owned(),
                            ),
                            (
                                "other-document",
                                "Document",
                                "http://other-origin.test/".to_owned(),
                            ),
                        ] {
                            events.push(json!({
                                "method": "Fetch.requestPaused",
                                "sessionId": session,
                                "params": {
                                    "requestId": format!("{request_id}-{suffix}"),
                                    "resourceType": resource_type,
                                    "request": {"url": url, "method": "GET"},
                                },
                            }));
                        }
                    } else {
                        events.push(document);
                        events.push(json!({
                            "method": "Page.loadEventFired",
                            "sessionId": session,
                            "params": {"timestamp": 0},
                        }));
                    }
                    json!({})
                }
                "Fetch.enable" => {
                    fetch_enabled.insert(session.clone());
                    json!({})
                }
                "Fetch.fulfillRequest" => {
                    assert_eq!(params["responseCode"], 200);
                    assert!(params["body"].as_str().is_some_and(|body| !body.is_empty()));
                    assert!(params["responseHeaders"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|header| header["name"] == "Content-Type"));
                    let request_id = params["requestId"].as_str().unwrap();
                    match paused.remove(request_id) {
                        Some((session, origin, frame_id)) => {
                            events.push(json!({
                                "method": "Page.frameNavigated",
                                "sessionId": session,
                                "params": {"frame": {"id": frame_id, "url": format!("{origin}/")}},
                            }));
                            events.push(json!({
                                "method": "Page.loadEventFired",
                                "sessionId": session,
                                "params": {"timestamp": 0},
                            }));
                        }
                        // A subresource served from memory would be a breach:
                        // record it so the test fails instead of hanging on a
                        // navigation that is never committed.
                        None => server_fulfilled_unknown.lock().await.push(params.clone()),
                    }
                    json!({})
                }
                "Fetch.failRequest" => {
                    // Nothing else may leave a local-document tab.
                    server_aborted.lock().await.push(params.clone());
                    json!({})
                }
                "Fetch.continueRequest" => {
                    // Continuing would let a paused request reach a server.
                    server_continued.lock().await.push(params.clone());
                    json!({})
                }
                "DOM.getDocument" => json!({"root":{
                    "nodeId":1,"backendNodeId":1,"nodeType":9,"nodeName":"#document", "localName":"", "nodeValue":""
                }}),
                "DOM.getOuterHTML" => {
                    json!({"outerHTML":"<html><body><h1>Mock CDP page</h1></body></html>"})
                }
                "DOM.querySelector" => {
                    assert_eq!(message["sessionId"], "mock-session");
                    assert_eq!(params["selector"], "#test");
                    json!({"nodeId":7})
                }
                "DOM.describeNode" => {
                    assert_eq!(params["nodeId"], 7);
                    json!({"node":{"nodeName":"INPUT","attributes":["type","text"]}})
                }
                "DOM.getBoxModel" => {
                    assert_eq!(params["nodeId"], 7);
                    json!({"model":{"content":[10,20,90,20,90,60,10,60]}})
                }
                "DOM.scrollIntoViewIfNeeded"
                | "DOM.focus"
                | "Input.dispatchMouseEvent"
                | "Input.insertText"
                | "Input.dispatchKeyEvent" => {
                    assert_eq!(message["sessionId"], "mock-session");
                    server_input_actions.lock().await.push(message.clone());
                    json!({})
                }
                "Page.getFrameTree" => {
                    let url = if origin == "about:blank" {
                        "about:blank".to_owned()
                    } else {
                        format!("{origin}/")
                    };
                    json!({"frameTree":{"frame":{"id":frame_id,"url":url,"securityOrigin":origin}}})
                }
                "Storage.getStorageKeyForFrame" => {
                    assert_eq!(params["frameId"], frame_id);
                    if origin == "about:blank" {
                        json!({})
                    } else {
                        json!({"storageKey": storage_key})
                    }
                }
                "DOMStorage.getDOMStorageItems" => {
                    let key = params["storageId"]["storageKey"].as_str().unwrap();
                    assert_eq!(params["storageId"]["isLocalStorage"].as_bool(), Some(true));
                    if key == "http://example.test/" {
                        json!({"entries":*server_local_storage.lock().await})
                    } else {
                        json!({"entries": server_other_storage
                            .lock()
                            .await
                            .get(key)
                            .cloned()
                            .unwrap_or_default()})
                    }
                }
                "DOMStorage.clear" => {
                    let key = params["storageId"]["storageKey"]
                        .as_str()
                        .unwrap()
                        .to_owned();
                    if key == "http://example.test/" {
                        server_local_storage.lock().await.clear();
                    } else {
                        server_other_storage.lock().await.insert(key, Vec::new());
                    }
                    json!({})
                }
                "DOMStorage.setDOMStorageItem" => {
                    let key = params["storageId"]["storageKey"]
                        .as_str()
                        .unwrap()
                        .to_owned();
                    let item = (
                        params["key"].as_str().unwrap().to_owned(),
                        params["value"].as_str().unwrap().to_owned(),
                    );
                    if key == "http://example.test/" {
                        server_local_storage.lock().await.push(item);
                    } else {
                        server_other_storage
                            .lock()
                            .await
                            .entry(key)
                            .or_default()
                            .push(item);
                    }
                    json!({})
                }
                "Page.createIsolatedWorld" => json!({"executionContextId": 1}),
                "Runtime.evaluate" => json!({"result":{"value":"complete"}}),
                "Runtime.callFunctionOn" => {
                    // `evaluate_expression` passes the script as its first
                    // argument; the IndexedDB scripts are the only ones this
                    // test runs.
                    let script = params["arguments"][0]["value"].as_str().unwrap();
                    // The restore script also lists `indexedDB.databases()`
                    // before deleting them, so `deleteDatabase` identifies it.
                    if script.contains("deleteDatabase") {
                        server_indexed_db_calls
                            .lock()
                            .await
                            .push(params["arguments"][1]["value"].clone());
                        json!({"result":{"value":Value::Null}})
                    } else if script.contains("indexedDB.databases") {
                        server_indexed_db_calls.lock().await.push(message.clone());
                        json!({"result":{"value":{"databases":[]}}})
                    } else {
                        json!({"result":{"value":Value::Null}})
                    }
                }
                "Page.getLayoutMetrics" => json!({"cssContentSize":{"width":300,"height":450}}),
                "Page.captureScreenshot" => {
                    server_captures.lock().await.push(params.clone());
                    if params["format"] == "jpeg" {
                        json!({"data":"/9j/"})
                    } else {
                        json!({"data":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAusB9Y9zliMAAAAASUVORK5CYII="})
                    }
                }
                "Storage.getCookies" => json!({"cookies":*server_cookies.lock().await}),
                "Storage.clearCookies" => {
                    server_cookies.lock().await.clear();
                    json!({})
                }
                "Storage.setCookies" => {
                    *server_cookies.lock().await = params["cookies"].as_array().unwrap().clone();
                    json!({})
                }
                "Page.enable"
                | "Page.setLifecycleEventsEnabled"
                | "Page.stopLoading"
                | "Emulation.setFocusEmulationEnabled"
                | "Network.enable"
                | "Target.closeTarget" => json!({}),
                other => panic!("unexpected CDP command: {other}"),
            };
            ws.send(Message::Text(
                json!({"id":message["id"],"result":result})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            for event in events {
                ws.send(Message::Text(event.to_string().into()))
                    .await
                    .unwrap();
            }
        }
    });
    let handler = RustScraplingMcp::default();
    let opened = call(
        &handler,
        "browser_open",
        json!({"session_id":"mock","cdp_url":endpoint}),
    )
    .await;
    assert_eq!(opened.is_error, Some(false), "{opened:?}");
    let fetched = call(
        &handler,
        "browser_fetch",
        json!({"session_id":"mock","url":"http://example.test/"}),
    )
    .await;
    assert_eq!(fetched.is_error, Some(false), "{fetched:?}");
    let interacted = call(
        &handler,
        "browser_actions",
        // Element actions run in an isolated JS world (covered by the real
        // Chrome E2E tests). The mock covers coordinate and keyboard input.
        json!({"session_id":"mock","actions":[
            {"type":"click","x":40,"y":30,"click_count":2},
            {"type":"move","x":10,"y":10,"steps":2},
            {"type":"wheel","delta_y":120},
            {"type":"press_key","key":"Shift+A"},
            {"type":"dialog","accept":true},
            {"type":"wait_time","milliseconds":0}
        ]}),
    )
    .await;
    assert_eq!(interacted.is_error, Some(false), "{interacted:?}");
    let commands = input_actions.lock().await;
    let mouse: Vec<&Value> = commands
        .iter()
        .filter(|command| command["method"] == "Input.dispatchMouseEvent")
        .map(|command| &command["params"])
        .collect();
    // move-to-point, two press/release pairs, two move steps, one wheel.
    assert_eq!(mouse.len(), 1 + 4 + 2 + 1, "{mouse:?}");
    assert_eq!(mouse[3]["clickCount"], 2);
    assert_eq!(mouse[3]["type"], "mousePressed");
    assert_eq!(mouse[7]["type"], "mouseWheel");
    assert_eq!(mouse[7]["deltaY"], 120.0);
    let keys: Vec<&Value> = commands
        .iter()
        .filter(|command| command["method"] == "Input.dispatchKeyEvent")
        .map(|command| &command["params"])
        .collect();
    assert_eq!(keys.len(), 4);
    assert_eq!(keys[1]["key"], "A");
    assert_eq!(keys[1]["text"], "A");
    assert_eq!(keys[1]["modifiers"], 8);
    drop(commands);
    for invalid in [
        json!({"type":"textbox","target":"#test","value":"bad-clear","clear":"unknown"}),
        json!({"type":"click","target":"#test","x":22}),
        json!({"type":"press_key","key":"Ctrl+L"}),
        json!({"type":"wait_time","milliseconds":-1}),
        json!({"type":"dialog"}),
    ] {
        let result = call(
            &handler,
            "browser_actions",
            json!({"session_id":"mock","actions":[invalid]}),
        )
        .await;
        assert_eq!(result.is_error, Some(true), "{result:?}");
    }
    let png = call(&handler, "browser_screenshot", json!({"session_id":"mock"})).await;
    assert_eq!(png.is_error, Some(false), "{png:?}");
    let png_value = serde_json::to_value(&png.content[0]).unwrap();
    assert_eq!(png_value["mimeType"], "image/png");
    assert!(png_value["data"]
        .as_str()
        .unwrap()
        .starts_with("iVBORw0KGgo"));
    let jpeg = call(
        &handler,
        "browser_screenshot",
        json!({"session_id":"mock","image_type":"jpeg","quality":70,"full_page":true}),
    )
    .await;
    assert_eq!(jpeg.is_error, Some(false), "{jpeg:?}");
    assert_eq!(
        serde_json::to_value(&jpeg.content[0]).unwrap()["mimeType"],
        "image/jpeg"
    );
    assert_eq!(
        captures.lock().await[1]["clip"]["height"].as_f64(),
        Some(450.0)
    );
    assert_eq!(captures.lock().await[1]["quality"], 70);

    let dir = std::env::temp_dir().join(format!("rustscrapling-mock-state-{}", std::process::id()));
    std::env::set_var("RUSTSCRAPLING_STATE_DIR", &dir);
    let saved = call(
        &handler,
        "browser_save_state",
        json!({"session_id":"mock","path":"first.json"}),
    )
    .await;
    assert_eq!(saved.is_error, Some(false), "{saved:?}");
    let saved_state = saved.structured_content.as_ref().unwrap();
    assert_eq!(saved_state["contents"], "playwright_storage_state");
    assert_eq!(saved_state["origins"], 1);
    assert_eq!(saved_state["local_storage_via"], "cdp");
    let first: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("first.json")).unwrap()).unwrap();
    // Playwright's shape: cookies + origins[].localStorage, no Rust-only field.
    assert!(first.get("version").is_none(), "{first}");
    assert_eq!(first["cookies"][0]["name"], "sid");
    assert_eq!(first["cookies"][0]["expires"], -1);
    // Playwright's cookie shape: CDP-only fields are not carried over.
    for field in ["size", "session", "priority", "sourceScheme"] {
        assert!(first["cookies"][0].get(field).is_none(), "{field}: {first}");
    }
    assert_eq!(first["origins"][0]["origin"], "http://example.test");
    let items = first["origins"][0]["localStorage"].as_array().unwrap();
    assert!(
        items
            .iter()
            .any(|item| item["name"] == "token" && item["value"] == "sensitive-initial"),
        "{first}"
    );
    assert!(
        first["origins"][0].get("indexedDB").is_none(),
        "an empty snapshot is omitted, never written as []"
    );

    *local_storage.lock().await = vec![("token".into(), "changed".into())];
    let restored_v2 = call(
        &handler,
        "browser_load_state",
        json!({"session_id":"mock","path":"first.json"}),
    )
    .await;
    assert_eq!(restored_v2.is_error, Some(false), "{restored_v2:?}");
    assert_eq!(local_storage.lock().await.len(), 2);
    assert!(local_storage
        .lock()
        .await
        .iter()
        .any(|(key, value)| key == "token" && value == "sensitive-initial"));

    // A second origin is written through a local-document tab: `DOMStorage`
    // cannot address an origin no frame shows, and the `Fetch` hook keeps the
    // navigation from leaving the machine.
    std::fs::write(
        dir.join("multi.json"),
        json!({
            "cookies": [{"name":"sid","value":"multi","domain":"example.test","path":"/"}],
            "origins": [
                {
                    "origin": "http://example.test",
                    "localStorage": [{"name":"token","value":"active-token"}],
                    "indexedDB": [{
                        "name": "auth", "version": 1, "stores": [{
                            "name": "tokens",
                            "records": [{"value": {"id": 1, "value": "token"}}],
                            "indexes": [],
                            "autoIncrement": false,
                            "keyPath": "id"
                        }]
                    }]
                },
                {
                    "origin": "https://second.test",
                    "localStorage": [{"name":"token","value":"second-token"}]
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let multi = call(
        &handler,
        "browser_load_state",
        json!({"session_id":"mock","path":"multi.json"}),
    )
    .await;
    assert_eq!(multi.is_error, Some(false), "{multi:?}");
    assert_eq!(multi.structured_content.unwrap()["origins"], 2);
    assert!(local_storage
        .lock()
        .await
        .iter()
        .any(|(key, value)| key == "token" && value == "active-token"));
    assert_eq!(
        other_storage
            .lock()
            .await
            .get("https://second.test/")
            .cloned()
            .unwrap_or_default(),
        vec![("token".to_owned(), "second-token".to_owned())],
        "the second origin's localStorage is written through the local document"
    );
    assert!(
        indexed_db_calls.lock().await.iter().any(|call| call
            .as_array()
            .is_some_and(|databases| databases.iter().any(|database| database["name"] == "auth"))),
        "the IndexedDB snapshot reaches the page script"
    );

    // A legacy Rust file without origins keeps localStorage untouched.
    std::fs::write(
        dir.join("restore.json"),
        json!({"version":1,"cookies":[{
            "name":"sid","value":"restored","domain":"example.test","path":"/"
        }]})
        .to_string(),
    )
    .unwrap();
    let loaded = call(
        &handler,
        "browser_load_state",
        json!({"session_id":"mock","path":"restore.json"}),
    )
    .await;
    assert_eq!(loaded.is_error, Some(false), "{loaded:?}");
    assert_eq!(cookies.lock().await[0]["value"], "restored");
    assert_eq!(
        local_storage.lock().await.len(),
        1,
        "a file without origins must not clear localStorage"
    );

    // Saving now records both visited origins, in Playwright's shape.
    let resaved = call(
        &handler,
        "browser_save_state",
        json!({"session_id":"mock","path":"second.json"}),
    )
    .await;
    assert_eq!(resaved.is_error, Some(false), "{resaved:?}");
    assert_eq!(resaved.structured_content.unwrap()["origins"], 2);
    let second: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("second.json")).unwrap()).unwrap();
    let origins: Vec<&str> = second["origins"]
        .as_array()
        .unwrap()
        .iter()
        .map(|origin| origin["origin"].as_str().unwrap())
        .collect();
    assert_eq!(origins, vec!["https://second.test", "http://example.test"]);

    // A URL is not an origin: refused before any cookie or storage change.
    std::fs::write(
        dir.join("bad.json"),
        json!({
            "cookies": [{"name":"sid","value":"foreign","domain":"example.test","path":"/"}],
            "origins": [{"origin": "https://bad.test/path",
                "localStorage": [{"name":"token","value":"bad"}]}]
        })
        .to_string(),
    )
    .unwrap();
    let denied = call(
        &handler,
        "browser_load_state",
        json!({"session_id":"mock","path":"bad.json"}),
    )
    .await;
    assert_eq!(denied.is_error, Some(true));
    assert!(serde_json::to_string(&denied.content)
        .unwrap()
        .contains("invalid_arguments"));
    assert_eq!(
        cookies.lock().await[0]["value"],
        "restored",
        "a refused file must change nothing"
    );
    assert!(local_storage
        .lock()
        .await
        .iter()
        .any(|(_, value)| value == "active-token"));

    // An unknown field must not be silently ignored.
    std::fs::write(
        dir.join("indexed.json"),
        json!({"version":2,"cookies":[],"indexedDB":[]}).to_string(),
    )
    .unwrap();
    let denied_indexed = call(
        &handler,
        "browser_load_state",
        json!({"session_id":"mock","path":"indexed.json"}),
    )
    .await;
    assert_eq!(
        denied_indexed.is_error,
        Some(true),
        "unknown IndexedDB must not be silently ignored"
    );
    // M-2: the local-document tabs above paused three requests besides each
    // document (same-origin subresource, third-party subresource, a document
    // for another origin). Two tabs were used — one by `load_state` and one by
    // the later `save_state` — so six requests must have been aborted and none
    // continued or fulfilled. An abort branch that returned `continueRequest`
    // or served the request would fail here.
    let aborted_log = aborted.lock().await;
    let continued_log = continued.lock().await;
    let fulfilled_unknown_log = fulfilled_unknown.lock().await;
    assert_eq!(aborted_log.len(), 6, "{aborted_log:?}");
    let reasons: Vec<&str> = aborted_log
        .iter()
        .map(|params| params["errorReason"].as_str().unwrap_or_default())
        .collect();
    assert!(
        reasons.iter().all(|reason| *reason == "Aborted"),
        "{reasons:?}"
    );
    let aborted_ids: Vec<String> = aborted_log
        .iter()
        .map(|params| params["requestId"].as_str().unwrap_or_default().to_owned())
        .collect();
    for suffix in ["-subresource", "-third-party", "-other-document"] {
        assert_eq!(
            aborted_ids.iter().filter(|id| id.ends_with(suffix)).count(),
            2,
            "{suffix}: {aborted_ids:?}"
        );
    }
    assert!(continued_log.is_empty(), "{continued_log:?}");
    assert!(
        fulfilled_unknown_log.is_empty(),
        "{fulfilled_unknown_log:?}"
    );
    drop(aborted_log);
    drop(continued_log);
    drop(fulfilled_unknown_log);

    let closed = call(&handler, "close_session", json!({"session_id":"mock"})).await;
    assert_eq!(closed.is_error, Some(false), "{closed:?}");
    std::env::remove_var("RUSTSCRAPLING_STATE_DIR");
    std::fs::remove_dir_all(dir).unwrap();
    mock.abort();
}
