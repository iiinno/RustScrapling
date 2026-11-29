//! Shared runner for the G-06 random adaptive cases.
//!
//! A case payload (written by `oracle/gen_adaptive_random.py`) holds two
//! rendered pages, the CSS selector of the element saved on page A and the
//! `percentages` / `find_similar` options. The runner produces exactly the
//! observations the upstream oracle records for the same payload: the
//! element fingerprint, the similarity-score vector over page B,
//! `relocate` at each percentage and `find_similar` results.
//!
//! Both the example driver (which CI compares with the upstream dump) and
//! the fixture regression test use this module, so the two never drift.

#![allow(dead_code)]

use rustscrapling_adaptive::{calculate_similarity_score, element_to_dict, find_similar, relocate};
use rustscrapling_dom::libxml_backend::{parse_html, CompatOptions};
use rustscrapling_dom::{Dom, NodeId};
use rustscrapling_select::css::css;
use rustscrapling_select::Selection;
use serde_json::{json, Value};

fn all_elements(dom: &Dom) -> Result<Vec<NodeId>, String> {
    let root = match dom.document_element() {
        Some(root) => root,
        None => return Err("page has no root element".to_string()),
    };
    let mut out = Vec::new();
    for id in dom.descendants_or_self(root) {
        if dom.node(id).is_element() {
            out.push(id);
        }
    }
    Ok(out)
}

fn paths(dom: &Dom, ids: &[NodeId]) -> Vec<Value> {
    let mut out = Vec::with_capacity(ids.len());
    for &id in ids {
        out.push(Value::String(dom.element_path(id)));
    }
    out
}

fn value_list(value: Option<&Value>) -> &[Value] {
    match value {
        Some(Value::Array(items)) => items,
        _ => &[],
    }
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    for item in value_list(value) {
        if let Some(text) = item.as_str() {
            out.push(text.to_string());
        }
    }
    out
}

fn percentages_of(payload: &Value) -> Vec<i64> {
    let mut out = Vec::new();
    for item in value_list(payload.get("percentages")) {
        if let Some(value) = item.as_i64() {
            out.push(value);
        }
    }
    if out.is_empty() {
        out.extend([0, 40]);
    }
    out
}

fn element_node(dom: &Dom, root: NodeId, selector: &str) -> Result<NodeId, String> {
    let matched = css(dom, root, selector).map_err(|error| error.to_string())?;
    let mut found = None;
    for selection in &matched {
        if let Selection::Element(id) = selection {
            found = Some(*id);
            break;
        }
    }
    match found {
        Some(id) => Ok(id),
        None => Err(format!("selector {selector} matched no element")),
    }
}

fn bool_field(value: &Value, key: &str) -> bool {
    match value.get(key) {
        Some(Value::Bool(flag)) => *flag,
        _ => false,
    }
}

fn float_field(value: &Value, key: &str, default: f64) -> f64 {
    match value.get(key) {
        Some(Value::Number(number)) => number.as_f64().unwrap_or(default),
        _ => default,
    }
}

fn str_field<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    match value.get(key) {
        Some(Value::String(text)) => Ok(text),
        _ => Err(format!("{key} missing")),
    }
}

/// Compute the observations of one case payload.
pub fn run_case(payload: &Value) -> Result<Value, String> {
    let case_id = str_field(payload, "id")?;
    let html_a = str_field(payload, "html_a")?;
    let html_b = str_field(payload, "html_b")?;
    let options = CompatOptions {
        keep_comments: bool_field(payload, "keep_comments"),
        ..CompatOptions::default()
    };
    let dom_a = parse_html(html_a, &options)?;
    let dom_b = parse_html(html_b, &options)?;
    let a_elements = all_elements(&dom_a)?;
    let b_elements = all_elements(&dom_b)?;
    let root_a = match dom_a.document_element() {
        Some(root) => root,
        None => return Err(format!("{case_id}: page A has no root element")),
    };
    let root_b = match dom_b.document_element() {
        Some(root) => root,
        None => return Err(format!("{case_id}: page B has no root element")),
    };
    let percentages = percentages_of(payload);

    let mut targets = Vec::new();
    let mut similar = Vec::new();
    for spec in value_list(payload.get("targets")) {
        let selector = str_field(spec, "selector")?;
        let node = element_node(&dom_a, root_a, selector)
            .map_err(|error| format!("{case_id}: {error}"))?;
        let fingerprint = element_to_dict(&dom_a, node);
        let fingerprint_json: Value =
            serde_json::from_str(&fingerprint.to_json()).map_err(|error| error.to_string())?;

        let mut scores = Vec::with_capacity(b_elements.len());
        for &candidate in &b_elements {
            scores.push(json!(calculate_similarity_score(
                &dom_b,
                &fingerprint,
                candidate
            )));
        }

        let mut relocated = Vec::new();
        for &percentage in &percentages {
            let found = relocate(&dom_b, root_b, &fingerprint, percentage);
            relocated.push(json!([percentage, paths(&dom_b, &found)]));
        }

        targets.push(json!({
            "selector": selector,
            "path": dom_a.element_path(node),
            "fingerprint": fingerprint_json,
            "scores": scores,
            "relocated": relocated,
        }));

        for spec in value_list(spec.get("find_similar")) {
            let threshold = float_field(spec, "threshold", 0.2);
            let ignore_owned = string_list(spec.get("ignore"));
            let mut ignore = Vec::with_capacity(ignore_owned.len());
            for name in &ignore_owned {
                ignore.push(name.as_str());
            }
            let match_text = bool_field(spec, "match_text");
            let found = find_similar(&dom_a, node, threshold, &ignore, match_text);
            similar.push(json!({
                "selector": selector,
                "threshold": threshold,
                "ignore": ignore_owned,
                "match_text": match_text,
                "paths": paths(&dom_a, &found),
            }));
        }
    }

    Ok(json!({
        "id": case_id,
        "a_paths": paths(&dom_a, &a_elements),
        "b_paths": paths(&dom_b, &b_elements),
        "targets": targets,
        "find_similar": similar,
    }))
}
