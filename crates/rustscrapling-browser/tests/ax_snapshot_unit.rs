//! Unit tests for CDP-native element-scoped AXTree snapshots, stable short
//! refs (`e0..eN`), incremental diff mode, and declarative WebMCP form probing.

use rustscrapling_browser::{
    build_ax_snapshot, diff_ax_snapshots, extract_webmcp_forms, parse_cdp_ax_tree,
    parse_cdp_ax_tree_str, AxDiffKind, AxSnapshotOptions,
};
use serde_json::{json, Value};

#[allow(clippy::too_many_arguments)]
fn ax_node(
    id: &str,
    ignored: bool,
    role: &str,
    name: Option<&str>,
    value: Option<&str>,
    props: Value,
    children: &[&str],
    backend_id: Option<i64>,
) -> Value {
    let mut obj = json!({
        "nodeId": id,
        "ignored": ignored,
        "role": { "type": "role", "value": role },
        "childIds": children,
    });
    if let Some(n) = name {
        obj["name"] = json!({ "type": "computedString", "value": n });
    }
    if let Some(v) = value {
        obj["value"] = json!({ "type": "string", "value": v });
    }
    if let Some(arr) = props.as_array() {
        if !arr.is_empty() {
            obj["properties"] = props;
        }
    }
    if let Some(bid) = backend_id {
        obj["backendDOMNodeId"] = json!(bid);
    }
    obj
}

fn sample_checkout_tree() -> Value {
    json!({
        "nodes": [
            ax_node("1", false, "RootWebArea", Some("Shop"), None, json!([]), &["2", "3", "4"], Some(1)),
            // Ignored decorative wrapper that still contains a visible nav landmark
            ax_node("2", true, "generic", None, None, json!([]), &["5"], Some(2)),
            ax_node("5", false, "navigation", Some("Primary"), None, json!([]), &["6", "7"], Some(10)),
            ax_node("6", false, "link", Some("Home"), None, json!([]), &["6a"], Some(11)),
            ax_node("6a", false, "StaticText", Some("Home"), None, json!([]), &[], Some(12)),
            ax_node("7", false, "link", Some("Cart"), None, json!([]), &[], Some(13)),
            // Generic wrapper around main landmark
            ax_node("3", false, "generic", None, None, json!([]), &["8"], Some(3)),
            ax_node("8", false, "main", None, None, json!([]), &["9", "10", "11", "12", "13"], Some(20)),
            ax_node("9", false, "heading", Some("Checkout"), None, json!([
                {"name": "level", "value": {"type": "integer", "value": 2}}
            ]), &[], Some(21)),
            ax_node("10", false, "textbox", Some("Email"), Some("alice@example.com"), json!([
                {"name": "required", "value": {"type": "boolean", "value": true}}
            ]), &[], Some(22)),
            ax_node("11", false, "checkbox", Some("Remember me"), None, json!([
                {"name": "checked", "value": {"type": "tristate", "value": "true"}}
            ]), &[], Some(23)),
            ax_node("12", false, "button", Some("Submit"), None, json!([]), &[], Some(24)),
            // Pure decorative presentation wrapper (should be pruned)
            ax_node("13", false, "presentation", None, None, json!([]), &[], Some(25)),
            // Completely ignored subtree
            ax_node("4", true, "generic", None, None, json!([]), &["4a"], Some(4)),
            ax_node("4a", true, "button", Some("Hidden"), None, json!([]), &[], Some(40)),
        ]
    })
}

#[test]
fn full_tree_pruning_refs_and_compact_serialization() {
    let raw = sample_checkout_tree();
    let nodes = parse_cdp_ax_tree(&raw).expect("parse CDP AXTree");
    let snap = build_ax_snapshot(&nodes, &AxSnapshotOptions::default(), None);

    assert_eq!(snap.raw_node_count, 15);
    // Decorative/generic/StaticText/ignored nodes are pruned; 8 semantic nodes remain.
    assert_eq!(snap.entries.len(), 8);
    assert_eq!(snap.refs.len(), 8);

    // Check compact PinchTab/YAML-like indented format and ref mapping.
    let expected = [
        "- navigation \"Primary\" [ref=e0]",
        "  - link \"Home\" [ref=e1]",
        "  - link \"Cart\" [ref=e2]",
        "- main [ref=e3]",
        "  - heading \"Checkout\" [level=2] [ref=e4]",
        "  - textbox \"Email\" value=\"alice@example.com\" [required] [ref=e5]",
        "  - checkbox \"Remember me\" [checked] [ref=e6]",
        "  - button \"Submit\" [ref=e7]",
    ]
    .join("\n");
    assert_eq!(snap.text, expected);

    // Verify bidirectional ref lookup.
    assert_eq!(snap.refs.get_backend_node_id("e7"), Some(24));
    assert_eq!(snap.refs.get_ref(24), Some("e7"));
    assert_eq!(snap.refs.get_backend_node_id("e0"), Some(10));
    assert_eq!(snap.refs.get_ref(40), None);
}

#[test]
fn parse_cdp_ax_tree_from_json_string() {
    let json_str = sample_checkout_tree().to_string();
    let nodes = parse_cdp_ax_tree_str(&json_str).expect("parse string");
    assert_eq!(nodes.len(), 15);
}

#[test]
fn element_scoped_subtree_filtering() {
    let nodes = parse_cdp_ax_tree(&sample_checkout_tree()).unwrap();
    let opts = AxSnapshotOptions {
        root_backend_node_id: Some(20), // <main>
        ..AxSnapshotOptions::default()
    };
    let snap = build_ax_snapshot(&nodes, &opts, None);

    // Navigation and its links are excluded; only main subtree remains.
    assert_eq!(snap.entries.len(), 5);
    assert!(snap.text.contains("- main [ref=e0]"));
    assert!(snap.text.contains("  - button \"Submit\" [ref=e4]"));
    assert!(!snap.text.contains("navigation"));
    assert!(!snap.text.contains("Home"));

    // Missing root backend node id returns an empty snapshot cleanly.
    let missing_opts = AxSnapshotOptions {
        root_backend_node_id: Some(999_999),
        ..AxSnapshotOptions::default()
    };
    let empty = build_ax_snapshot(&nodes, &missing_opts, None);
    assert!(empty.entries.is_empty());
    assert!(empty.text.is_empty());
}

#[test]
fn ref_stability_across_dom_mutations() {
    let nodes_v1 = parse_cdp_ax_tree(&sample_checkout_tree()).unwrap();
    let snap_v1 = build_ax_snapshot(&nodes_v1, &AxSnapshotOptions::default(), None);
    let submit_ref_v1 = snap_v1.refs.get_ref(24).unwrap().to_owned();
    let email_ref_v1 = snap_v1.refs.get_ref(22).unwrap().to_owned();

    // Mutate tree: prepend a new alert banner BEFORE navigation, remove Cart link (backend 13),
    // and update Email textbox value (backend 22).
    let mutated = json!({
        "nodes": [
            ax_node("1", false, "RootWebArea", Some("Shop"), None, json!([]), &["99", "2", "3"], Some(1)),
            ax_node("99", false, "alert", Some("Promo applied"), None, json!([]), &[], Some(500)),
            ax_node("2", true, "generic", None, None, json!([]), &["5"], Some(2)),
            ax_node("5", false, "navigation", Some("Primary"), None, json!([]), &["6"], Some(10)),
            ax_node("6", false, "link", Some("Home"), None, json!([]), &[], Some(11)),
            ax_node("3", false, "generic", None, None, json!([]), &["8"], Some(3)),
            ax_node("8", false, "main", None, None, json!([]), &["9", "10", "11", "12"], Some(20)),
            ax_node("9", false, "heading", Some("Checkout"), None, json!([
                {"name": "level", "value": {"type": "integer", "value": 2}}
            ]), &[], Some(21)),
            ax_node("10", false, "textbox", Some("Email"), Some("bob@example.com"), json!([
                {"name": "required", "value": {"type": "boolean", "value": true}}
            ]), &[], Some(22)),
            ax_node("11", false, "checkbox", Some("Remember me"), None, json!([
                {"name": "checked", "value": {"type": "tristate", "value": "true"}}
            ]), &[], Some(23)),
            ax_node("12", false, "button", Some("Submit"), None, json!([]), &[], Some(24)),
        ]
    });

    let nodes_v2 = parse_cdp_ax_tree(&mutated).unwrap();
    let snap_v2 = build_ax_snapshot(
        &nodes_v2,
        &AxSnapshotOptions::default(),
        Some(&snap_v1.refs),
    );

    // Surviving elements retain their exact previous short refs despite prepended alert!
    assert_eq!(snap_v2.refs.get_ref(24), Some(submit_ref_v1.as_str()));
    assert_eq!(snap_v2.refs.get_ref(22), Some(email_ref_v1.as_str()));

    // Newly inserted alert receives monotonic next_id (e8), never colliding with removed e2.
    assert_eq!(snap_v2.refs.get_ref(500), Some("e8"));
    assert_eq!(snap_v2.refs.get_backend_node_id("e2"), None);

    // Incremental diff captures exact Added, Changed, and Removed entries.
    let diff = diff_ax_snapshots(&snap_v1, &snap_v2);
    assert_eq!(diff.added.len(), 1);
    assert_eq!(diff.added[0].kind, AxDiffKind::Added);
    assert_eq!(diff.added[0].ref_id, "e8");
    assert!(diff.added[0].line.contains("alert \"Promo applied\""));

    assert_eq!(diff.changed.len(), 1);
    assert_eq!(diff.changed[0].kind, AxDiffKind::Changed);
    assert_eq!(diff.changed[0].ref_id, email_ref_v1);
    assert!(diff.changed[0].line.contains("bob@example.com"));
    assert!(diff.changed[0]
        .previous_line
        .as_deref()
        .unwrap()
        .contains("alice@example.com"));

    assert_eq!(diff.removed.len(), 1);
    assert_eq!(diff.removed[0].kind, AxDiffKind::Removed);
    assert_eq!(diff.removed[0].ref_id, "e2");
    assert!(diff.removed[0].line.contains("link \"Cart\""));

    // Identical snapshots produce an empty diff.
    let empty_diff = diff_ax_snapshots(&snap_v2, &snap_v2);
    assert!(empty_diff.is_empty());
    assert_eq!(empty_diff.text, "(no changes)");
}

#[test]
fn diff_mode_achieves_at_least_80_percent_token_reduction() {
    // Build a realistic 120-control page (typical SaaS dashboard / e-commerce listing).
    let build_page = |mutate: bool| {
        let mut nodes = Vec::with_capacity(260);
        let mut main_children = Vec::new();
        nodes.push(ax_node(
            "root",
            false,
            "RootWebArea",
            Some("Dashboard"),
            None,
            json!([]),
            &["main"],
            Some(1),
        ));
        for i in 0..120 {
            let wrap_id = format!("w{i}");
            let ctrl_id = format!("c{i}");
            main_children.push(wrap_id.clone());
            nodes.push(ax_node(
                &wrap_id,
                false,
                "generic",
                None,
                None,
                json!([]),
                &[ctrl_id.as_str()],
                Some(1000 + i as i64),
            ));
            let (role, name, value, props) = if mutate && i == 15 {
                (
                    "textbox",
                    format!("Search Filter Row {i}"),
                    Some("rustscrapling".to_owned()),
                    json!([{"name": "focused", "value": {"type": "boolean", "value": true}}]),
                )
            } else if mutate && i == 42 {
                (
                    "checkbox",
                    format!("Select Item {i}"),
                    None,
                    json!([{"name": "checked", "value": {"type": "tristate", "value": "true"}}]),
                )
            } else if i % 3 == 0 {
                ("button", format!("Action Button Item {i}"), None, json!([]))
            } else if i % 3 == 1 {
                (
                    "link",
                    format!("Navigate to Details Page {i}"),
                    None,
                    json!([]),
                )
            } else {
                ("checkbox", format!("Select Item {i}"), None, json!([]))
            };
            nodes.push(ax_node(
                &ctrl_id,
                false,
                role,
                Some(&name),
                value.as_deref(),
                props,
                &[],
                Some(2000 + i as i64),
            ));
        }
        if mutate {
            main_children.push("toast".to_owned());
            nodes.push(ax_node(
                "toast",
                false,
                "status",
                Some("Saved filter"),
                None,
                json!([]),
                &[],
                Some(9999),
            ));
        }
        let child_refs: Vec<&str> = main_children.iter().map(String::as_str).collect();
        nodes.insert(
            1,
            ax_node(
                "main",
                false,
                "main",
                Some("Workspace"),
                None,
                json!([]),
                &child_refs,
                Some(2),
            ),
        );
        json!({ "nodes": nodes })
    };

    let n1 = parse_cdp_ax_tree(&build_page(false)).unwrap();
    let n2 = parse_cdp_ax_tree(&build_page(true)).unwrap();
    let s1 = build_ax_snapshot(&n1, &AxSnapshotOptions::default(), None);
    let s2 = build_ax_snapshot(&n2, &AxSnapshotOptions::default(), Some(&s1.refs));
    let diff = diff_ax_snapshots(&s1, &s2);

    assert_eq!(diff.added.len(), 1);
    assert_eq!(diff.changed.len(), 2);
    assert_eq!(diff.removed.len(), 0);

    let reduction = diff.token_reduction_ratio(&s2);
    assert!(
        reduction >= 0.80,
        "expected >= 80% token reduction, got {:.2}% (diff={}B, full={}B)",
        reduction * 100.0,
        diff.text.len(),
        s2.text.len()
    );
}

#[test]
fn webmcp_declarative_form_extraction() {
    let html = r#"<!doctype html>
<html>
<head>
  <script>
    const fake = '<form toolname="fake_in_script"><input name="x"></form>';
  </script>
</head>
<body>
  <!-- <form toolname="commented_out"><input name="y"></form> -->

  <form action="/newsletter" method="post">
    <input type="email" name="regular_email">
  </form>

  <form toolname="search_flights"
        tooldescription="Search available flights &amp; fares"
        toolautosubmit
        action="/api/flights"
        method="post">
    <label for="origin-input">Departure Airport</label>
    <input id="origin-input" type="text" name="origin" required placeholder="IATA code (e.g. NRT)" value="NRT">
    <input type="number" name="passengers" toolparamtitle="Passengers" toolparamdescription="Adult count" value="1">
    <input type="checkbox" name="direct_only" checked>
    <input type="radio" name="cabin" value="economy" checked>
    <input type="radio" name="cabin" value="business">
    <input type="radio" name="cabin" value="first">
    <select name="currency" required toolparamdescription="Display currency">
      <option value="JPY" selected>Japanese Yen</option>
      <option value="USD">US Dollar</option>
      <option value="EUR">Euro</option>
    </select>
    <select name="airlines" multiple>
      <option value="NH">ANA</option>
      <option value="JL">JAL</option>
    </select>
    <textarea name="notes" placeholder="Special requests">Window seat</textarea>
    <input type="submit" value="Search">
  </form>

  <FORM TOOLNAME="lookup_order" TOOLDESCRIPTION="Fetch order status">
    <INPUT NAME="order_id" TYPE="text" REQUIRED>
  </FORM>
</body>
</html>"#;

    let tools = extract_webmcp_forms(html);
    assert_eq!(tools.len(), 2);

    let flights = &tools[0];
    assert_eq!(flights.name, "search_flights");
    assert_eq!(flights.description, "Search available flights & fares");
    assert!(flights.auto_submit);
    assert_eq!(flights.action.as_deref(), Some("/api/flights"));
    assert_eq!(flights.method, "POST");
    assert_eq!(flights.params.len(), 7);

    // origin (label backfilled into title)
    assert_eq!(flights.params[0].name, "origin");
    assert_eq!(flights.params[0].schema_type, "string");
    assert!(flights.params[0].required);
    assert_eq!(
        flights.params[0].title.as_deref(),
        Some("Departure Airport")
    );
    assert_eq!(
        flights.params[0].description.as_deref(),
        Some("IATA code (e.g. NRT)")
    );
    assert_eq!(flights.params[0].default_value.as_deref(), Some("NRT"));

    // passengers (number)
    assert_eq!(flights.params[1].name, "passengers");
    assert_eq!(flights.params[1].schema_type, "number");
    assert_eq!(flights.params[1].title.as_deref(), Some("Passengers"));
    assert_eq!(
        flights.params[1].description.as_deref(),
        Some("Adult count")
    );

    // direct_only (boolean checkbox)
    assert_eq!(flights.params[2].name, "direct_only");
    assert_eq!(flights.params[2].schema_type, "boolean");
    assert_eq!(flights.params[2].default_value.as_deref(), Some("true"));

    // cabin (merged radio group)
    assert_eq!(flights.params[3].name, "cabin");
    assert_eq!(flights.params[3].input_type, "radio");
    assert_eq!(flights.params[3].default_value.as_deref(), Some("economy"));
    assert_eq!(
        flights.params[3].enum_values,
        vec!["economy", "business", "first"]
    );

    // currency (select)
    assert_eq!(flights.params[4].name, "currency");
    assert_eq!(flights.params[4].schema_type, "string");
    assert!(flights.params[4].required);
    assert_eq!(flights.params[4].default_value.as_deref(), Some("JPY"));
    assert_eq!(flights.params[4].enum_values, vec!["JPY", "USD", "EUR"]);

    // airlines (select multiple -> array)
    assert_eq!(flights.params[5].name, "airlines");
    assert_eq!(flights.params[5].schema_type, "array");
    assert_eq!(flights.params[5].enum_values, vec!["NH", "JL"]);

    // notes (textarea)
    assert_eq!(flights.params[6].name, "notes");
    assert_eq!(flights.params[6].input_type, "textarea");
    assert_eq!(
        flights.params[6].default_value.as_deref(),
        Some("Window seat")
    );

    // Second form (uppercase tags/attrs, no toolautosubmit)
    let order = &tools[1];
    assert_eq!(order.name, "lookup_order");
    assert_eq!(order.description, "Fetch order status");
    assert!(!order.auto_submit);
    assert_eq!(order.method, "GET");
    assert_eq!(order.params.len(), 1);
    assert_eq!(order.params[0].name, "order_id");
    assert!(order.params[0].required);

    // Fast path when no toolname exists
    assert!(
        extract_webmcp_forms("<html><body><form><input name='q'></form></body></html>").is_empty()
    );
}
