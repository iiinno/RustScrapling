//! Request-side network capture (`Network.requestWillBeSent`): headers, body
//! and the filter-only raw URL. No browser executable or external network.
use futures_util::{SinkExt, StreamExt};
use rustscrapling_browser::{BrowserClient, NetworkRecord};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio_tungstenite::{accept_async, tungstenite::Message};

#[tokio::test]
async fn request_headers_and_bodies_are_captured_redacted_and_never_leak_urls() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let post_data_requests = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = post_data_requests.clone();
    let mock = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let request: Value = serde_json::from_str(&text).unwrap();
            let method = request["method"].as_str().unwrap();
            let result = match method {
                "Target.createTarget" => json!({"targetId":"test-tab"}),
                "Target.attachToTarget" => json!({"sessionId":"page-a"}),
                "Page.enable"
                | "Page.setLifecycleEventsEnabled"
                | "Emulation.setFocusEmulationEnabled"
                | "Network.enable"
                | "Target.closeTarget" => json!({}),
                "Page.navigate" => json!({}),
                "Network.getResponseBody" => {
                    assert_eq!(request["sessionId"], "page-a");
                    json!({"base64Encoded":false,"body":"{\"visible\":\"response\"}"})
                }
                // Chrome omits `request.postData` for streams and large
                // uploads and flags the request with `hasPostData` instead.
                "Network.getRequestPostData" => {
                    assert_eq!(request["sessionId"], "page-a");
                    let id = request["params"]["requestId"].as_str().unwrap();
                    assert_eq!(id, "upload");
                    seen.lock().await.push(id.to_owned());
                    json!({"postData":"{\"visible\":\"fetched-body\",\"token\":\"raw-secret\"}"})
                }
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
                let sent = |id: &str, url: &str, request: Value| {
                    let mut fields = request.as_object().unwrap().clone();
                    fields.insert("url".into(), json!(url));
                    json!({"method":"Network.requestWillBeSent","sessionId":"page-a","params":{
                        "requestId":id,"type":"XHR","request":fields
                    }})
                };
                let received = |id: &str, kind: &str, url: &str, mime: &str| {
                    json!({"method":"Network.responseReceived","sessionId":"page-a","params":{
                        "requestId":id,"type":kind,"response":{
                            "url":url,"status":200,"mimeType":mime,
                            "headers":{"Content-Type":mime}
                        }
                    }})
                };
                let finished = |id: &str| {
                    json!({"method":"Network.loadingFinished","sessionId":"page-a","params":{
                        "requestId":id,"encodedDataLength":64
                    }})
                };
                let events = vec![
                    sent(
                        "document",
                        "http://example.test/home?token=raw-secret",
                        json!({"method":"GET","headers":{
                            "Accept":"text/html",
                            "Cookie":"sid=private-cookie",
                            "Authorization":"Bearer raw-secret",
                            "Referer":"http://example.test/from?token=raw-secret#frag",
                            "Sec-Fetch-Mode":"navigate",
                            "User-Agent":"upstream-agent",
                            "X-Api-Key":"private-key"
                        }}),
                    ),
                    received(
                        "document",
                        "Document",
                        "http://example.test/home?token=raw-secret",
                        "text/html",
                    ),
                    sent(
                        "api-json",
                        "http://example.test/api/1?token=raw-secret",
                        json!({"method":"POST","headers":{
                            "Content-Type":"application/json",
                            "Authorization":"Bearer raw-secret",
                            "User-Agent":"upstream-agent"
                        },
                        "postData":"{\"user\":\"safe\",\"access_token\":\"raw-secret\",\"note\":\"Bearer hidden\"}"
                        }),
                    ),
                    received(
                        "api-json",
                        "XHR",
                        "http://example.test/api/1?token=raw-secret",
                        "application/json",
                    ),
                    finished("api-json"),
                    sent(
                        "form",
                        "http://example.test/form",
                        json!({"method":"POST","headers":{
                            "Content-Type":"application/x-www-form-urlencoded"
                        },
                        "postData":"user=safe&password=private&api_key=private-key"
                        }),
                    ),
                    received("form", "XHR", "http://example.test/form", "text/plain"),
                    finished("form"),
                    sent(
                        "upload",
                        "http://example.test/upload",
                        json!({"method":"POST","headers":{
                            "Content-Type":"application/json"
                        },"hasPostData":true
                        }),
                    ),
                    received(
                        "upload",
                        "Fetch",
                        "http://example.test/upload",
                        "application/json",
                    ),
                    finished("upload"),
                    sent(
                        "binary",
                        "http://example.test/blob",
                        json!({"method":"POST","headers":{
                            "Content-Type":"image/png"
                        },"postData":"not-text"
                        }),
                    ),
                    received("binary", "Fetch", "http://example.test/blob", "image/png"),
                    finished("binary"),
                    json!({"method":"Page.frameNavigated","sessionId":"page-a","params":{
                        "frame":{"id":"main","url":"http://example.test/home?token=raw-secret"}
                    }}),
                    json!({"method":"Page.loadEventFired","sessionId":"page-a","params":{"timestamp":1}}),
                ];
                for event in events {
                    ws.send(Message::Text(event.to_string().into()))
                        .await
                        .unwrap();
                }
            }
        }
    });

    let browser = BrowserClient::connect(&endpoint).await.unwrap();
    let page = browser.open_page(true).await.unwrap();
    page.navigate("http://example.test/home", Duration::from_secs(5))
        .await
        .unwrap();
    let history = page.network_records().await;
    fn find<'a>(records: &'a [NetworkRecord], id: &str) -> &'a NetworkRecord {
        records
            .iter()
            .find(|record| record.request_id.as_deref() == Some(id))
            .unwrap_or_else(|| panic!("{id} must be recorded"))
    }

    // The document request: safe headers kept, credential headers dropped,
    // and the Referer query stripped like any recorded URL.
    let document = find(&history, "document");
    assert_eq!(
        document.request_headers.get("Accept").map(String::as_str),
        Some("text/html")
    );
    assert_eq!(
        document
            .request_headers
            .get("Sec-Fetch-Mode")
            .map(String::as_str),
        Some("navigate")
    );
    assert_eq!(
        document
            .request_headers
            .get("User-Agent")
            .map(String::as_str),
        Some("upstream-agent")
    );
    assert_eq!(
        document.request_headers.get("Referer").map(String::as_str),
        Some("http://example.test/from")
    );
    for absent in ["Authorization", "Cookie", "X-Api-Key"] {
        assert!(
            !document.request_headers.contains_key(absent),
            "{absent} must not be recorded"
        );
    }
    assert!(document.request_body.is_none());

    // A JSON POST body is captured with credential fields redacted.
    let api = find(&history, "api-json");
    assert_eq!(api.method.as_deref(), Some("POST"));
    let body = api.request_body.as_deref().unwrap();
    assert!(body.contains("safe"));
    assert!(body.contains("[REDACTED]"));
    assert!(!body.contains("raw-secret"));
    assert!(!body.contains("Bearer hidden"));

    // A form body is redacted by field name.
    let form = find(&history, "form").request_body.as_deref().unwrap();
    assert!(form.contains("user=safe"));
    assert!(form.contains("password=[REDACTED]"));
    assert!(form.contains("api_key=[REDACTED]"));
    assert!(!form.contains("private"));

    // `hasPostData` without `postData` is fetched with
    // `Network.getRequestPostData`, like upstream's request buffer.
    let fetched = post_data_requests.lock().await.clone();
    assert_eq!(fetched.len(), 1);
    assert_eq!(fetched[0], "upload");
    let upload = find(&history, "upload").request_body.as_deref().unwrap();
    assert!(upload.contains("fetched-body"));
    assert!(!upload.contains("raw-secret"));

    // A binary request body is never shown.
    assert!(find(&history, "binary").request_body.is_none());

    // Filtering uses the raw URL (upstream `NetworkRecorder.search`), while the
    // published URL and every rendering stay redacted.
    let api = find(&history, "api-json");
    assert_eq!(api.url, "http://example.test/api/1");
    assert_eq!(
        api.filter_url(),
        "http://example.test/api/1?token=raw-secret"
    );
    let rendered = serde_json::to_string(&history).unwrap();
    assert!(!rendered.contains("raw-secret"));
    assert!(!rendered.contains("private-cookie"));
    assert!(!rendered.contains("private-key"));
    assert!(!format!("{history:?}").contains("raw-secret"));
    mock.abort();
}
