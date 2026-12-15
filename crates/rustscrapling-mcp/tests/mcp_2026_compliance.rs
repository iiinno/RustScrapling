//! MCP `2026-07-28` compliance integration tests:
//! - Deterministic canonical `tools/list` ordering & `CacheableResult` (`ttlMs`, `cacheScope`, `_meta`)
//! - Complete `ToolAnnotations` across all 16 pinned upstream tools and 3 extension tools
//! - Stateless `server/discover` RPC over Streamable HTTP (no prior `initialize`)
//! - SEP-2243 `Mcp-Method` / `Mcp-Name` header validation & stateless `tools/list` / `tools/call`
//! - MRTR `resultType: "complete"` on `2026-07-28` vs stripped on legacy sessions
//! - 100% backward compatibility with legacy `initialize` + `Mcp-Session-Id` clients

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Request, StatusCode};
use rustscrapling_mcp::{
    all_tools, discover_json, discover_result, extension_tools,
    http_transport::{
        build_http_service, extract_mcp_headers, HttpServeOptions, HEADER_MCP_METHOD,
        HEADER_MCP_NAME, HEADER_MCP_PROTOCOL_VERSION, HEADER_MCP_SESSION_ID,
    },
    list_tools_json, list_tools_result, tools, RustScraplingMcp, CATALOG_CACHE_TTL_MS,
};
use serde_json::{json, Value};

fn test_http_options() -> HttpServeOptions {
    HttpServeOptions {
        host: "127.0.0.1".into(),
        port: 8000,
        auth_token: None,
        allowed_hosts: Vec::new(),
        allow_unauthenticated: true,
    }
}

fn post_mcp(headers: &[(&str, &str)], body: &Value) -> Request<Full<Bytes>> {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("Host", "127.0.0.1:8000")
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream");
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    builder
        .body(Full::new(Bytes::from(
            serde_json::to_vec(body).expect("serialize request body"),
        )))
        .expect("build HTTP request")
}

/// Parse either a direct `application/json` body or an SSE `data: {...}` stream
/// containing a JSON-RPC message.
fn parse_jsonrpc_body(content_type: &str, bytes: &[u8]) -> Value {
    let text = std::str::from_utf8(bytes).expect("utf-8 response body");
    if content_type.starts_with("application/json") {
        return serde_json::from_str(text).expect("valid JSON-RPC JSON response");
    }
    for line in text.lines() {
        if let Some(payload) = line.strip_prefix("data:") {
            let trimmed = payload.trim();
            if trimmed.starts_with('{') {
                return serde_json::from_str(trimmed).expect("valid JSON-RPC SSE payload");
            }
        }
    }
    panic!("no JSON-RPC payload found in response (content-type={content_type}): {text}");
}

#[test]
fn deterministic_tools_list_ordering_and_cacheable_result() {
    let first_json = list_tools_json();
    let second_json = list_tools_json();
    assert_eq!(first_json, second_json);

    let parsed: Value = serde_json::from_str(first_json.as_ref()).expect("valid tools/list json");
    assert_eq!(parsed["resultType"], "complete");
    assert_eq!(parsed["ttlMs"], CATALOG_CACHE_TTL_MS);
    assert_eq!(parsed["cacheScope"], "public");
    assert_eq!(
        parsed["_meta"]["io.rustscrapling/catalogOrder"],
        "canonical"
    );
    assert_eq!(parsed["_meta"]["io.rustscrapling/toolCount"], 19);

    let catalog = parsed["tools"].as_array().expect("tools array");
    assert_eq!(catalog.len(), 19);
    let names: Vec<&str> = catalog
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name"))
        .collect();
    let mut canonical = names.clone();
    canonical.sort_unstable();
    assert_eq!(names, canonical, "tools/list must be canonically sorted");
    assert_eq!(list_tools_result().tools.len(), 19);
}

#[test]
fn complete_tool_annotations_across_all_16_upstream_and_3_extension_tools() {
    assert_eq!(tools().len(), 16);
    assert_eq!(extension_tools().len(), 3);
    assert_eq!(all_tools().len(), 19);

    for tool in all_tools() {
        let ann = tool
            .annotations
            .as_ref()
            .unwrap_or_else(|| panic!("missing annotations on {}", tool.name));
        assert!(
            ann.read_only_hint.is_some(),
            "missing readOnlyHint on {}",
            tool.name
        );
        assert!(
            ann.destructive_hint.is_some(),
            "missing destructiveHint on {}",
            tool.name
        );
        assert!(
            ann.idempotent_hint.is_some(),
            "missing idempotentHint on {}",
            tool.name
        );
        assert!(
            ann.open_world_hint.is_some(),
            "missing openWorldHint on {}",
            tool.name
        );
    }

    let check = |name: &str, ro: bool, dest: bool, idem: bool, ow: bool| {
        let tool = all_tools()
            .iter()
            .find(|t| t.name == name)
            .unwrap_or_else(|| panic!("missing tool {name}"));
        let ann = tool.annotations.as_ref().unwrap();
        assert_eq!(
            (
                ann.read_only_hint,
                ann.destructive_hint,
                ann.idempotent_hint,
                ann.open_world_hint
            ),
            (Some(ro), Some(dest), Some(idem), Some(ow)),
            "unexpected ToolAnnotations for {name}"
        );
    };

    // Destructive browser state/action tools
    check("browser_actions", false, true, false, true);
    check("browser_evaluate", false, true, false, true);
    check("browser_save_state", false, true, false, true);
    check("browser_load_state", false, true, false, true);

    // Session lifecycle tools
    check("browser_open", false, false, false, true);
    check("open_request_session", false, false, false, true);
    check("close_session", false, false, false, true);

    // Local read-only closed-world tools
    check("list_sessions", true, false, true, false);
    check("browser_network_requests", true, false, true, false);
    check("browser_network_request", true, false, true, false);
    check("auth_status", true, false, true, false);
    check("auth_request", true, false, true, false);

    // Open-world read-only tools (idempotent vs stateful/multi-method)
    check("browser_fetch_once", true, false, true, true);
    check("browser_extract", true, false, true, true);
    check("browser_screenshot", true, false, true, true);
    check("auto_fetch", true, false, true, true);
    check("make_request", true, false, false, true);
    check("browser_fetch", true, false, false, true);
    check("session_make_request", true, false, false, true);
}

#[test]
fn discover_result_exposes_2026_07_28_and_deterministic_tool_metadata() {
    let discover = discover_result();
    let json_text = discover_json();
    let parsed: Value = serde_json::from_str(json_text.as_ref()).expect("valid discover json");

    assert_eq!(parsed["resultType"], "complete");
    assert_eq!(parsed["ttlMs"], CATALOG_CACHE_TTL_MS);
    assert_eq!(parsed["cacheScope"], "public");

    let versions: Vec<&str> = parsed["supportedVersions"]
        .as_array()
        .expect("supportedVersions")
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(versions.contains(&"2026-07-28"));
    assert!(versions.contains(&"2025-11-25"));
    assert!(versions.contains(&"2025-03-26"));

    assert_eq!(
        parsed["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "rustscrapling-mcp"
    );
    let tools_meta = &parsed["_meta"]["io.rustscrapling/tools"];
    assert_eq!(tools_meta["count"], 19);
    assert_eq!(tools_meta["upstreamCount"], 16);
    assert_eq!(tools_meta["extensionCount"], 3);
    assert_eq!(tools_meta["order"], "canonical");
    let names: Vec<&str> = tools_meta["names"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(names.len(), 19);
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(names, sorted);
    assert!(discover.capabilities.tools.is_some());
}

#[test]
fn extract_mcp_headers_parses_standard_and_legacy_headers() {
    let mut headers = hyper::HeaderMap::new();
    headers.insert(HEADER_MCP_PROTOCOL_VERSION, "2026-07-28".parse().unwrap());
    headers.insert(HEADER_MCP_METHOD, "tools/call".parse().unwrap());
    headers.insert(HEADER_MCP_NAME, "list_sessions".parse().unwrap());
    headers.insert(HEADER_MCP_SESSION_ID, "legacy-sid-1".parse().unwrap());

    let parsed = extract_mcp_headers(&headers);
    assert_eq!(parsed.protocol_version.as_deref(), Some("2026-07-28"));
    assert_eq!(parsed.method.as_deref(), Some("tools/call"));
    assert_eq!(parsed.name.as_deref(), Some("list_sessions"));
    assert_eq!(parsed.session_id.as_deref(), Some("legacy-sid-1"));
}

#[tokio::test]
async fn stateless_server_discover_and_mcp_headers_over_streamable_http() {
    let service = build_http_service(RustScraplingMcp::default(), &test_http_options());

    // 1. Stateless `server/discover` without any prior `initialize` handshake.
    let discover_req = post_mcp(
        &[
            (HEADER_MCP_PROTOCOL_VERSION, "2026-07-28"),
            (HEADER_MCP_METHOD, "server/discover"),
        ],
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "server/discover",
            "params": {
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }
        }),
    );
    let resp = service.handle(discover_req).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    assert!(
        ct.starts_with("application/json"),
        "expected direct JSON response for stateless 2026-07-28 discover, got {ct}"
    );
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let msg = parse_jsonrpc_body(&ct, &body);
    assert_eq!(msg["id"], 1);
    assert_eq!(msg["result"]["resultType"], "complete");
    assert_eq!(msg["result"]["ttlMs"], CATALOG_CACHE_TTL_MS);
    assert_eq!(msg["result"]["cacheScope"], "public");
    assert!(msg["result"]["supportedVersions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "2026-07-28"));
    assert_eq!(
        msg["result"]["_meta"]["io.rustscrapling/tools"]["count"],
        19
    );

    // 2. Stateless `tools/list` with `Mcp-Method: tools/list` (no `initialize`, no session).
    let list_req = post_mcp(
        &[
            (HEADER_MCP_PROTOCOL_VERSION, "2026-07-28"),
            (HEADER_MCP_METHOD, "tools/list"),
        ],
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }
        }),
    );
    let resp = service.handle(list_req).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let msg = parse_jsonrpc_body(&ct, &body);
    assert_eq!(msg["result"]["resultType"], "complete");
    assert_eq!(msg["result"]["ttlMs"], CATALOG_CACHE_TTL_MS);
    assert_eq!(msg["result"]["cacheScope"], "public");
    let tools_arr = msg["result"]["tools"].as_array().unwrap();
    assert_eq!(tools_arr.len(), 19);
    let names: Vec<&str> = tools_arr
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(names, sorted);

    // 3. Stateless `tools/call` with `Mcp-Method: tools/call` and `Mcp-Name: list_sessions`.
    let call_req = post_mcp(
        &[
            (HEADER_MCP_PROTOCOL_VERSION, "2026-07-28"),
            (HEADER_MCP_METHOD, "tools/call"),
            (HEADER_MCP_NAME, "list_sessions"),
        ],
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "list_sessions",
                "arguments": {},
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }
        }),
    );
    let resp = service.handle(call_req).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let msg = parse_jsonrpc_body(&ct, &body);
    assert_eq!(msg["result"]["resultType"], "complete");
    assert_eq!(msg["result"]["isError"], false);
    assert_eq!(msg["result"]["structuredContent"], json!({"result": []}));

    // 4. Mismatched `Mcp-Name` header is rejected on `2026-07-28`.
    let bad_name_req = post_mcp(
        &[
            (HEADER_MCP_PROTOCOL_VERSION, "2026-07-28"),
            (HEADER_MCP_METHOD, "tools/call"),
            (HEADER_MCP_NAME, "make_request"),
        ],
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "list_sessions",
                "arguments": {},
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }
        }),
    );
    let resp = service.handle(bad_name_req).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // 5. Mismatched `Mcp-Method` header is rejected on `2026-07-28`.
    let bad_method_req = post_mcp(
        &[
            (HEADER_MCP_PROTOCOL_VERSION, "2026-07-28"),
            (HEADER_MCP_METHOD, "tools/list"),
        ],
        &json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "list_sessions",
                "arguments": {},
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }
        }),
    );
    let resp = service.handle(bad_method_req).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn legacy_initialize_and_mcp_session_id_remains_backward_compatible() {
    let service = build_http_service(RustScraplingMcp::default(), &test_http_options());

    // 1. Legacy `initialize` without `Mcp-Method` / `Mcp-Name` headers.
    let init_req = post_mcp(
        &[],
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "legacy-client", "version": "1.0"}
            }
        }),
    );
    let resp = service.handle(init_req).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let session_id = resp
        .headers()
        .get(HEADER_MCP_SESSION_ID)
        .and_then(|v| v.to_str().ok())
        .expect("legacy initialize must return Mcp-Session-Id")
        .to_owned();
    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let init_msg = parse_jsonrpc_body(&ct, &body);
    assert_eq!(init_msg["result"]["protocolVersion"], "2025-11-25");

    // 2. Legacy `notifications/initialized`.
    let notif_req = post_mcp(
        &[
            (HEADER_MCP_SESSION_ID, session_id.as_str()),
            (HEADER_MCP_PROTOCOL_VERSION, "2025-11-25"),
        ],
        &json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        }),
    );
    let resp = service.handle(notif_req).await;
    assert_eq!(resp.status(), StatusCode::ACCEPTED);

    // 3. Legacy `tools/list` via `Mcp-Session-Id` — `resultType` is stripped for legacy peers.
    let list_req = post_mcp(
        &[
            (HEADER_MCP_SESSION_ID, session_id.as_str()),
            (HEADER_MCP_PROTOCOL_VERSION, "2025-11-25"),
        ],
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        }),
    );
    let resp = service.handle(list_req).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let list_msg = parse_jsonrpc_body(&ct, &body);
    assert!(
        list_msg["result"].get("resultType").is_none(),
        "legacy peer should not receive MRTR resultType"
    );
    assert_eq!(list_msg["result"]["tools"].as_array().unwrap().len(), 19);

    // 4. Legacy `tools/call` via `Mcp-Session-Id`.
    let call_req = post_mcp(
        &[
            (HEADER_MCP_SESSION_ID, session_id.as_str()),
            (HEADER_MCP_PROTOCOL_VERSION, "2025-11-25"),
        ],
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "list_sessions",
                "arguments": {}
            }
        }),
    );
    let resp = service.handle(call_req).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let call_msg = parse_jsonrpc_body(&ct, &body);
    assert!(call_msg["result"].get("resultType").is_none());
    assert_eq!(call_msg["result"]["isError"], false);
    assert_eq!(
        call_msg["result"]["structuredContent"],
        json!({"result": []})
    );
}
