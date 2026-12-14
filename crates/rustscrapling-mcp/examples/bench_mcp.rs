//! Deterministic micro-benchmark for `rustscrapling-mcp` hot paths:
//! (a) `tools/list` schema generation & JSON serialization (10,000 calls)
//! (b) JSON-RPC request parsing + validation + dispatch overhead (10,000 calls)
//! (c) Large Markdown/JSON tool response framing & truncation (2,000 calls on 200KB payloads)

use std::hint::black_box;
use std::time::Instant;

use rustscrapling_mcp::{
    all_tools, bench_support, list_tools_json, validate_args, validate_output, RustScraplingMcp,
};
use serde_json::{json, Map, Value};

const TOOLS_LIST_ITERS: usize = 10_000;
const DISPATCH_ITERS: usize = 10_000;
const PAYLOAD_ITERS: usize = 2_000;

fn build_200kb_markdown() -> String {
    let mut md = String::with_capacity(210_000);
    for i in 1..=40 {
        md.push_str(&format!("# Section {i}: Performance Engineering\n\n"));
        for p in 0..25 {
            md.push_str(&format!(
                "Paragraph {i}.{p}: RustScrapling extracts structured Markdown from modern web \
                 pages with deterministic latency, zero-copy parsing, and predictable memory \
                 budgets for autonomous AI agents consuming large tool responses.\n\n"
            ));
        }
    }
    assert!(
        md.len() >= 200_000,
        "expected >=200KB payload, got {}",
        md.len()
    );
    md
}

fn build_200kb_chunk_with_controls() -> String {
    let mut s = build_200kb_markdown();
    // Inject a few C0 control characters to exercise the sanitizer slow path too.
    s.push('\x00');
    s.push('\x07');
    s.push_str("trailing clean text\n");
    s
}

fn print_result(label: &str, iters: usize, elapsed: std::time::Duration) {
    let secs = elapsed.as_secs_f64();
    let us_per_op = (secs * 1_000_000.0) / iters as f64;
    let ops_per_sec = iters as f64 / secs;
    println!(
        "{label:<52} | {iters:>6} ops | {ms:>9.2} ms | {us_per_op:>9.3} us/op | {ops_per_sec:>12.1} ops/s",
        ms = secs * 1000.0
    );
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let server = RustScraplingMcp::default();

    // Warm up OnceLock statics before timing steady-state hot paths.
    let _ = black_box(list_tools_json());
    let _ = black_box(all_tools());

    println!("=== rustscrapling-mcp hot-path benchmark (--release) ===");

    // (a) tools/list schema generation & JSON serialization (10,000 calls)
    let t0 = Instant::now();
    let mut list_bytes_acc: usize = 0;
    for _ in 0..TOOLS_LIST_ITERS {
        let json = list_tools_json();
        list_bytes_acc = list_bytes_acc.wrapping_add(json.len());
        black_box(&json);
    }
    let dt_list = t0.elapsed();
    black_box(list_bytes_acc);
    print_result(
        "(a) tools/list schema & JSON serialize",
        TOOLS_LIST_ITERS,
        dt_list,
    );

    // (b) JSON-RPC request parsing + validation + dispatch overhead (10,000 calls)
    let raw_requests: [&str; 4] = [
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_sessions","arguments":{}}}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"auth_request","arguments":{"domain":"https://notion.so/docs","provider":"google","session":"work","reason":"Need workspace spec"}}}"#,
        r##"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"browser_actions","arguments":{"session_id":"s1","actions":[{"type":"click","target":"#submit","button":"left","click_count":1},{"type":"wait_time","milliseconds":250},{"type":"textbox","target":"input[name=q]","value":"rustscrapling","clear":true}]}}}"##,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"browser_fetch_once","arguments":{"url":"https://example.com/article","headless":true,"network_idle":true,"timeout":30000,"extraction_type":"markdown","main_content_only":true}}}"#,
    ];

    let sample_browser_output = json!({
        "status": 200,
        "url": "https://example.com/article",
        "content": ["# Hello World\n\nBody text.", ""]
    });

    let t1 = Instant::now();
    let mut dispatch_ok: usize = 0;
    for i in 0..DISPATCH_ITERS {
        let raw = raw_requests[i & 3];
        let req: Value = serde_json::from_str(raw).expect("valid json-rpc request");
        let params = req["params"].as_object().expect("params object");
        let name = params["name"].as_str().expect("tool name");
        let args: Map<String, Value> = params["arguments"]
            .as_object()
            .expect("arguments object")
            .clone();

        match name {
            "list_sessions" | "auth_request" => {
                let res = server
                    .execute_tool(name, args)
                    .await
                    .expect("execute_tool ok");
                if res.is_error != Some(true) {
                    dispatch_ok += 1;
                }
                black_box(res);
            }
            "browser_actions" => {
                let tool = all_tools()
                    .iter()
                    .find(|t| t.name == name)
                    .expect("browser_actions tool");
                validate_args(tool, &args).expect("valid browser_actions args");
                dispatch_ok += 1;
            }
            "browser_fetch_once" => {
                let tool = all_tools()
                    .iter()
                    .find(|t| t.name == name)
                    .expect("browser_fetch_once tool");
                validate_args(tool, &args).expect("valid browser_fetch_once args");
                bench_support::validate_browser_stealth(&args).expect("valid stealth config");
                assert!(validate_output(tool, &sample_browser_output));
                dispatch_ok += 1;
            }
            _ => unreachable!(),
        }
    }
    let dt_dispatch = t1.elapsed();
    assert_eq!(dispatch_ok, DISPATCH_ITERS);
    print_result(
        "(b) JSON-RPC parse + validate + dispatch",
        DISPATCH_ITERS,
        dt_dispatch,
    );

    // (c) Large Markdown/JSON tool response framing & truncation (2,000 calls on 200KB payloads)
    let md_200kb = build_200kb_markdown();
    let dirty_200kb = build_200kb_chunk_with_controls();

    let t2 = Instant::now();
    let mut framed_bytes: usize = 0;
    for i in 0..PAYLOAD_ITERS {
        // Alternate between truncated + wrapped auto_fetch markdown framing and C0-sanitized
        // structured response framing on 200KB payloads.
        if i & 1 == 0 {
            let res = bench_support::format_auto_fetch_output(
                "https://example.com/spec",
                "https://example.com/spec",
                200,
                "http",
                Some("Spec"),
                &md_200kb,
                "markdown",
                None,
                Some(150_000),
                true,
            )
            .expect("format_auto_fetch_output ok");
            framed_bytes = framed_bytes.wrapping_add(res.content.len());
            black_box(res);
        } else {
            let clean = if i & 3 == 1 {
                bench_support::sanitize_control_chars(md_200kb.clone())
            } else {
                bench_support::sanitize_control_chars(dirty_200kb.clone())
            };
            let res = bench_support::frame_structured_response(json!({
                "status": 200,
                "url": "https://example.com/spec",
                "content": [clean, ""],
            }));
            framed_bytes = framed_bytes.wrapping_add(res.content.len());
            black_box(res);
        }
    }
    let dt_payload = t2.elapsed();
    black_box(framed_bytes);
    print_result(
        "(c) 200KB Markdown/JSON framing & truncation",
        PAYLOAD_ITERS,
        dt_payload,
    );
}
