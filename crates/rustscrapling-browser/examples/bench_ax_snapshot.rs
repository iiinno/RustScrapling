//! Deterministic `--release` micro-benchmark for Track L7-03:
//!   1. Parsing a 1,000-node CDP `Accessibility.getFullAXTree` JSON payload.
//!   2. Building a full pruned AXTree snapshot with stable short refs (`e0..eN`).
//!   3. Building an element-scoped subtree snapshot (`root_backend_node_id`).
//!   4. Incremental diff mode (`diff_ax_snapshots`) and measured token reduction %.
//!   5. Zero-roundtrip declarative WebMCP form probe (`extract_webmcp_forms`).
//!
//! Run with:
//!   CARGO_SAFE_JOBS=2 ./scripts/cargo-safe run --release -p rustscrapling-browser --example bench_ax_snapshot

use std::hint::black_box;
use std::time::Instant;

use rustscrapling_browser::{
    build_ax_snapshot, diff_ax_snapshots, extract_webmcp_forms, parse_cdp_ax_tree_str,
    AxSnapshotOptions,
};
use serde_json::{json, Value};

/// Build a realistic 1,000-node CDP AXTree payload:
/// - 1 RootWebArea
/// - 1 navigation landmark + 1 main landmark + 1 aside landmark
/// - 332 interactive/heading/landmark nodes interleaved with ~665 generic/ignored/StaticText nodes
fn build_1000_node_cdp_tree(mutated: bool) -> String {
    let mut nodes: Vec<Value> = Vec::with_capacity(1000);
    let mut nav_children: Vec<String> = Vec::new();
    let mut main_children: Vec<String> = Vec::new();
    let mut next_id: i64 = 10;

    // 10 nav links (each wrapped in generic + StaticText = 30 nodes)
    for i in 0..10 {
        let wrap = format!("n{next_id}");
        let link = format!("n{}", next_id + 1);
        let txt = format!("n{}", next_id + 2);
        nav_children.push(wrap.clone());
        nodes.push(json!({
            "nodeId": wrap,
            "ignored": false,
            "role": {"type": "role", "value": "generic"},
            "childIds": [link],
            "backendDOMNodeId": next_id
        }));
        nodes.push(json!({
            "nodeId": link,
            "ignored": false,
            "role": {"type": "role", "value": "link"},
            "name": {"type": "computedString", "value": format!("Section {i}")},
            "childIds": [txt],
            "backendDOMNodeId": next_id + 1
        }));
        nodes.push(json!({
            "nodeId": txt,
            "ignored": false,
            "role": {"type": "role", "value": "StaticText"},
            "name": {"type": "computedString", "value": format!("Section {i}")},
            "childIds": [],
            "backendDOMNodeId": next_id + 2
        }));
        next_id += 3;
    }

    // 322 main controls (each with a generic wrapper + StaticText child = 966 nodes; total = 1000 nodes)
    for i in 0..322 {
        let wrap = format!("n{next_id}");
        let ctrl = format!("n{}", next_id + 1);
        let txt = format!("n{}", next_id + 2);
        main_children.push(wrap.clone());

        let ignored_wrap = i % 5 == 0;
        nodes.push(json!({
            "nodeId": wrap,
            "ignored": ignored_wrap,
            "role": {"type": "role", "value": "generic"},
            "childIds": [ctrl],
            "backendDOMNodeId": next_id
        }));

        let (role, name, value, props) = if mutated && i == 10 {
            (
                "textbox",
                format!("Query Field {i}"),
                Some("rustscrapling loop 7".to_owned()),
                json!([{"name": "focused", "value": {"type": "boolean", "value": true}}]),
            )
        } else if mutated && i == 42 {
            (
                "checkbox",
                format!("Enable Option {i}"),
                None,
                json!([{"name": "checked", "value": {"type": "tristate", "value": "true"}}]),
            )
        } else if mutated && i == 99 {
            (
                "button",
                format!("Submitted Action {i}"),
                None,
                json!([{"name": "disabled", "value": {"type": "boolean", "value": true}}]),
            )
        } else {
            match i % 5 {
                0 => (
                    "heading",
                    format!("Category Heading {i}"),
                    None,
                    json!([{"name": "level", "value": {"type": "integer", "value": 3}}]),
                ),
                1 => ("button", format!("Run Action {i}"), None, json!([])),
                2 => ("textbox", format!("Query Field {i}"), None, json!([])),
                3 => ("checkbox", format!("Enable Option {i}"), None, json!([])),
                _ => ("link", format!("Open Item Record {i}"), None, json!([])),
            }
        };

        let mut ctrl_obj = json!({
            "nodeId": ctrl,
            "ignored": false,
            "role": {"type": "role", "value": role},
            "name": {"type": "computedString", "value": name},
            "childIds": [txt],
            "backendDOMNodeId": next_id + 1
        });
        if let Some(v) = value {
            ctrl_obj["value"] = json!({"type": "string", "value": v});
        }
        if !props.as_array().unwrap().is_empty() {
            ctrl_obj["properties"] = props;
        }
        nodes.push(ctrl_obj);

        nodes.push(json!({
            "nodeId": txt,
            "ignored": false,
            "role": {"type": "role", "value": "StaticText"},
            "name": {"type": "computedString", "value": format!("Label {i}")},
            "childIds": [],
            "backendDOMNodeId": next_id + 2
        }));
        next_id += 3;
    }

    // Add 1 extra decorative node to reach exactly 1,000 nodes (4 root/landmarks + 30 + 966 = 1000)
    let mut all = Vec::with_capacity(1000);
    all.push(json!({
        "nodeId": "root",
        "ignored": false,
        "role": {"type": "role", "value": "RootWebArea"},
        "name": {"type": "computedString", "value": "Benchmark App"},
        "childIds": ["nav", "main", "footer"],
        "backendDOMNodeId": 1
    }));
    all.push(json!({
        "nodeId": "nav",
        "ignored": false,
        "role": {"type": "role", "value": "navigation"},
        "name": {"type": "computedString", "value": "Top Nav"},
        "childIds": nav_children,
        "backendDOMNodeId": 2
    }));
    all.push(json!({
        "nodeId": "main",
        "ignored": false,
        "role": {"type": "role", "value": "main"},
        "name": {"type": "computedString", "value": "Main Content"},
        "childIds": main_children,
        "backendDOMNodeId": 3
    }));
    all.push(json!({
        "nodeId": "footer",
        "ignored": false,
        "role": {"type": "role", "value": "contentinfo"},
        "name": {"type": "computedString", "value": "Footer"},
        "childIds": [],
        "backendDOMNodeId": 4
    }));
    all.extend(nodes);
    assert_eq!(all.len(), 1000);

    json!({ "nodes": all }).to_string()
}

fn build_webmcp_html_fixture() -> String {
    let mut html = String::with_capacity(64 * 1024);
    html.push_str("<!doctype html><html><body>");
    for i in 0..400 {
        html.push_str(&format!(
            "<div class=\"card\"><h3>Article {i}</h3><p>Benchmark prose block for scanner throughput.</p></div>"
        ));
    }
    html.push_str(
        r#"<form toolname="book_hotel" tooldescription="Book a hotel room" toolautosubmit action="/book" method="post">
            <label for="city">City</label>
            <input id="city" type="text" name="city" required placeholder="Tokyo">
            <input type="number" name="nights" value="2" required>
            <select name="room_type"><option value="single">Single</option><option value="double" selected>Double</option></select>
            <textarea name="notes"></textarea>
        </form>"#,
    );
    html.push_str("</body></html>");
    html
}

fn main() {
    let raw_v1 = build_1000_node_cdp_tree(false);
    let raw_v2 = build_1000_node_cdp_tree(true);
    let nodes_v1 = parse_cdp_ax_tree_str(&raw_v1).expect("parse v1");
    let nodes_v2 = parse_cdp_ax_tree_str(&raw_v2).expect("parse v2");

    let full_opts = AxSnapshotOptions::default();
    let scoped_opts = AxSnapshotOptions {
        root_backend_node_id: Some(2), // <navigation> (10 links)
        ..AxSnapshotOptions::default()
    };

    let snap_v1 = build_ax_snapshot(&nodes_v1, &full_opts, None);
    let snap_v2 = build_ax_snapshot(&nodes_v2, &full_opts, Some(&snap_v1.refs));
    let scoped = build_ax_snapshot(&nodes_v1, &scoped_opts, None);
    let diff = diff_ax_snapshots(&snap_v1, &snap_v2);

    let iters = 200u32;

    let t0 = Instant::now();
    for _ in 0..iters {
        black_box(parse_cdp_ax_tree_str(black_box(&raw_v1)).unwrap());
    }
    let parse_us = t0.elapsed().as_secs_f64() * 1e6 / f64::from(iters);

    let t1 = Instant::now();
    for _ in 0..iters {
        black_box(build_ax_snapshot(black_box(&nodes_v1), &full_opts, None));
    }
    let full_build_us = t1.elapsed().as_secs_f64() * 1e6 / f64::from(iters);

    let t2 = Instant::now();
    for _ in 0..iters {
        black_box(build_ax_snapshot(black_box(&nodes_v1), &scoped_opts, None));
    }
    let scoped_build_us = t2.elapsed().as_secs_f64() * 1e6 / f64::from(iters);

    let t3 = Instant::now();
    for _ in 0..iters {
        let next = build_ax_snapshot(black_box(&nodes_v2), &full_opts, Some(&snap_v1.refs));
        black_box(diff_ax_snapshots(&snap_v1, &next));
    }
    let diff_step_us = t3.elapsed().as_secs_f64() * 1e6 / f64::from(iters);

    let html_fixture = build_webmcp_html_fixture();
    let t4 = Instant::now();
    for _ in 0..iters {
        black_box(extract_webmcp_forms(black_box(&html_fixture)));
    }
    let webmcp_us = t4.elapsed().as_secs_f64() * 1e6 / f64::from(iters);

    let prune_reduction = (1.0 - (snap_v1.text.len() as f64 / raw_v1.len() as f64)) * 100.0;
    let scoped_reduction = (1.0 - (scoped.text.len() as f64 / snap_v1.text.len() as f64)) * 100.0;
    let diff_reduction = diff.token_reduction_ratio(&snap_v2) * 100.0;

    println!("=== L7-03 CDP AXTree Snapshot & WebMCP Benchmark (1,000 nodes, {iters} iters) ===");
    println!("raw_cdp_json_bytes        : {} B", raw_v1.len());
    println!(
        "pruned_snapshot_bytes     : {} B ({} entries, {:.2}% reduction vs raw CDP JSON)",
        snap_v1.text.len(),
        snap_v1.entries.len(),
        prune_reduction
    );
    println!(
        "scoped_nav_snapshot_bytes : {} B ({} entries, {:.2}% reduction vs full snapshot)",
        scoped.text.len(),
        scoped.entries.len(),
        scoped_reduction
    );
    println!(
        "incremental_diff_bytes    : {} B ({} changes, {:.2}% token reduction vs full snapshot)",
        diff.text.len(),
        diff.total_changes(),
        diff_reduction
    );
    println!("parse_cdp_ax_tree_str     : {:.1} us/op", parse_us);
    println!("build_ax_snapshot (full)  : {:.1} us/op", full_build_us);
    println!("build_ax_snapshot (scoped): {:.1} us/op", scoped_build_us);
    println!("build + diff_ax_snapshots : {:.1} us/op", diff_step_us);
    println!(
        "extract_webmcp_forms      : {:.1} us/op ({} B HTML, {} tool(s))",
        webmcp_us,
        html_fixture.len(),
        extract_webmcp_forms(&html_fixture).len()
    );
}
