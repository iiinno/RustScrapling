//! MCP `browser_network_request` parts through a real CDP WebSocket transport:
//! request headers, request body and `url_pattern` matching on the raw URL.
use futures_util::{SinkExt, StreamExt};
use rmcp::model::CallToolResult;
use rustscrapling_mcp::RustScraplingMcp;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::Message};

async fn call(server: &RustScraplingMcp, name: &str, args: Value) -> CallToolResult {
    server
        .execute_tool(name, args.as_object().unwrap().clone())
        .await
        .unwrap()
}

fn content(result: &CallToolResult) -> &Value {
    result
        .structured_content
        .as_ref()
        .expect("structured MCP result")
}

#[tokio::test]
async fn request_parts_are_returned_and_url_pattern_matches_the_raw_url() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let mock = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let command: Value = serde_json::from_str(&text).unwrap();
            let method = command["method"].as_str().unwrap();
            let result = match method {
                "Target.createTarget" => json!({"targetId":"mock-tab"}),
                "Target.attachToTarget" => json!({"sessionId":"mock-request-session"}),
                "Page.enable"
                | "Page.setLifecycleEventsEnabled"
                | "Emulation.setFocusEmulationEnabled"
                | "Network.enable"
                | "Target.closeTarget" => json!({}),
                "Page.navigate" => json!({}),
                "Page.getFrameTree" => json!({"frameTree":{"frame":{
                    "url":"http://example.test/page/1?token=raw-secret"}}}),
                "DOM.getDocument" => json!({"root":{
                    "nodeId":1,"backendNodeId":1,"nodeType":9,"nodeName":"#document",
                    "localName":"","nodeValue":""
                }}),
                "DOM.getOuterHTML" => {
                    json!({"outerHTML":"<html><body><main>Request mock</main></body></html>"})
                }
                "Network.getResponseBody" => {
                    json!({"base64Encoded":false,"body":"{\"visible\":\"response\"}"})
                }
                other => panic!("unexpected CDP method {other}"),
            };
            ws.send(Message::Text(
                json!({"id":command["id"],"result":result})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            if method == "Page.navigate" {
                let events = [
                    json!({"method":"Network.requestWillBeSent","sessionId":"mock-request-session","params":{
                        "requestId":"doc","type":"Document",
                        "request":{"method":"GET","url":"http://example.test/page/1?token=raw-secret",
                            "headers":{"Accept":"text/html","Cookie":"sid=private-cookie",
                                "Referer":"http://example.test/from?token=raw-secret"}}}}),
                    json!({"method":"Network.requestWillBeSent","sessionId":"mock-request-session","params":{
                        "requestId":"xhr-1","type":"XHR",
                        "request":{"method":"POST","url":"http://example.test/api/1?token=raw-secret",
                            "headers":{"Content-Type":"application/json",
                                "Authorization":"Bearer raw-secret","User-Agent":"mock-agent",
                                "Cookie":"sid=private-cookie"},
                            "postData":"{\"user\":\"safe\",\"access_token\":\"raw-secret\"}"}}}),
                    json!({"method":"Network.responseReceived","sessionId":"mock-request-session","params":{
                        "requestId":"doc","type":"Document","response":{
                            "url":"http://example.test/page/1?token=raw-secret","status":200,
                            "mimeType":"text/html","headers":{"Content-Type":"text/html"}}}}),
                    json!({"method":"Network.responseReceived","sessionId":"mock-request-session","params":{
                        "requestId":"xhr-1","type":"XHR","response":{
                            "url":"http://example.test/api/1?token=raw-secret","status":200,
                            "mimeType":"application/json",
                            "headers":{"Content-Type":"application/json"}}}}),
                    json!({"method":"Network.loadingFinished","sessionId":"mock-request-session","params":{
                        "requestId":"xhr-1","encodedDataLength":64}}),
                    json!({"method":"Page.frameNavigated","sessionId":"mock-request-session","params":{
                        "frame":{"id":"main","url":"http://example.test/page/1?token=raw-secret"}}}),
                    json!({"method":"Page.loadEventFired","sessionId":"mock-request-session","params":{
                        "timestamp":1}}),
                ];
                for event in events {
                    ws.send(Message::Text(event.to_string().into()))
                        .await
                        .unwrap();
                }
            }
        }
    });

    let mcp = RustScraplingMcp::default();
    let opened = call(
        &mcp,
        "browser_open",
        json!({"session_id":"request","cdp_url":endpoint}),
    )
    .await;
    assert_eq!(opened.is_error, Some(false), "{opened:?}");
    let fetched = call(
        &mcp,
        "browser_fetch",
        json!({"session_id":"request","url":"http://example.test/page/1?token=raw-secret"}),
    )
    .await;
    assert_eq!(fetched.is_error, Some(false), "{fetched:?}");

    // Upstream `NetworkRecorder.search` runs `url_pattern` over `record.url`,
    // which still has the query string. Rust's published URL is redacted, so
    // the filter must use the private raw URL instead.
    let by_query = call(
        &mcp,
        "browser_network_requests",
        json!({"session_id":"request","url_pattern":"token=raw-secret"}),
    )
    .await;
    assert_eq!(by_query.is_error, Some(false), "{by_query:?}");
    let requests = content(&by_query)["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 1, "{by_query:?}");
    let xhr_id = requests[0]["id"].as_u64().unwrap();
    assert_eq!(requests[0]["url"], "http://example.test/api/1");
    // A pattern anchored at the redacted path no longer matches: upstream
    // matches the raw URL, not the stripped one.
    let by_path = call(
        &mcp,
        "browser_network_requests",
        json!({"session_id":"request","url_pattern":"/api/1$"}),
    )
    .await;
    assert_eq!(
        content(&by_path)["requests"].as_array().unwrap().len(),
        0,
        "{by_path:?}"
    );
    let listed = serde_json::to_string(content(&by_query)).unwrap();
    assert!(!listed.contains("raw-secret"));
    assert!(!listed.contains("private-cookie"));

    // Request-side headers: allow-listed names only, always marked partial.
    let request_headers = call(
        &mcp,
        "browser_network_request",
        json!({"session_id":"request","request_id":xhr_id,"part":"request_headers"}),
    )
    .await;
    assert_eq!(request_headers.is_error, Some(false), "{request_headers:?}");
    assert_eq!(content(&request_headers)["part"], "request_headers");
    assert_eq!(
        content(&request_headers)["data"]["User-Agent"],
        "mock-agent"
    );
    assert_eq!(
        content(&request_headers)["data"]["Content-Type"],
        "application/json"
    );
    assert!(content(&request_headers)["data"]["Authorization"].is_null());
    assert!(content(&request_headers)["data"]["Cookie"].is_null());
    assert_eq!(
        content(&request_headers)["note"],
        "Headers are partial; full headers unavailable."
    );
    let headers_json = serde_json::to_string(content(&request_headers)).unwrap();
    assert!(!headers_json.contains("raw-secret"));
    assert!(!headers_json.contains("private-cookie"));

    // Request body: the JSON is returned with credential fields redacted.
    let request_body = call(
        &mcp,
        "browser_network_request",
        json!({"session_id":"request","request_id":xhr_id,"part":"request_body"}),
    )
    .await;
    assert_eq!(request_body.is_error, Some(false), "{request_body:?}");
    let body = content(&request_body)["data"].as_str().unwrap();
    assert!(body.contains("safe"));
    assert!(body.contains("[REDACTED]"));
    assert!(!body.contains("raw-secret"));
    assert!(content(&request_body)["note"].is_null());

    // The navigation is a GET: its body is absent, like upstream's note.
    let documents = call(
        &mcp,
        "browser_network_requests",
        json!({"session_id":"request","include_static":true,"limit":1}),
    )
    .await;
    let document_id = content(&documents)["requests"][0]["id"].as_u64().unwrap();
    let document_body = call(
        &mcp,
        "browser_network_request",
        json!({"session_id":"request","request_id":document_id,"part":"request_body"}),
    )
    .await;
    assert_eq!(document_body.is_error, Some(false), "{document_body:?}");
    assert!(content(&document_body)["data"].is_null());
    assert_eq!(content(&document_body)["note"], "Body is absent.");
    // The document's Referer is filtered exactly like a recorded URL.
    let document_headers = call(
        &mcp,
        "browser_network_request",
        json!({"session_id":"request","request_id":document_id,"part":"request_headers"}),
    )
    .await;
    assert_eq!(
        content(&document_headers)["data"]["Referer"],
        "http://example.test/from"
    );
    assert!(content(&document_headers)["data"]["Cookie"].is_null());

    // The advertised `part` enum is enforced before the backend, so an unknown
    // part is a typed argument error rather than a silent empty part.
    let unknown = call(
        &mcp,
        "browser_network_request",
        json!({"session_id":"request","request_id":xhr_id,"part":"request_footer"}),
    )
    .await;
    assert_eq!(unknown.is_error, Some(true), "{unknown:?}");
    let message = serde_json::to_string(&unknown).unwrap();
    assert!(message.contains("invalid_arguments"), "{message}");
    assert!(message.contains("part"), "{message}");
    assert!(!message.contains("raw-secret"), "{message}");
    mock.abort();
}
