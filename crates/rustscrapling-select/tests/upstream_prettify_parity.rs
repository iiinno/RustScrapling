//! `Selector.prettify` against the pinned upstream Scrapling v0.5.
//!
//! The expectations in `tests/fixtures/prettify.json` are generated from the
//! exact call upstream makes (`tostring(root, encoding="utf-8",
//! pretty_print=True, method="html", with_tail=False).strip()`, see
//! `scrapling/parser.py`), by `tests/prettify_oracle.py`. The fixture records
//! the lxml and libxml2 versions that produced it; `src/pretty.rs` transcribes
//! that libxml2 HTML printer.
//!
//! Regenerate with:
//!
//! ```sh
//! python3 -m venv /tmp/prettify-oracle
//! /tmp/prettify-oracle/bin/pip install lxml cssselect
//! /tmp/prettify-oracle/bin/python \
//!     crates/rustscrapling-select/tests/prettify_oracle.py \
//!     --out crates/rustscrapling-select/tests/fixtures/prettify.json
//! ```

use rustscrapling_dom::libxml_backend::{parse_html, CompatOptions};
use rustscrapling_dom::Dom;
use rustscrapling_select::Selector;
use serde_json::Value;
use std::collections::BTreeMap;

fn fixture() -> Value {
    let text = include_str!("fixtures/prettify.json");
    serde_json::from_str(text).expect("prettify fixture JSON")
}

fn document(fixture: &Value, name: &str) -> Dom {
    let entry = &fixture["documents"][name];
    let html = entry["html"].as_str().expect("document html");
    let keep_comments = entry["keep_comments"].as_bool().expect("keep_comments");
    parse_html(
        html,
        &CompatOptions {
            keep_comments,
            ..CompatOptions::default()
        },
    )
    .expect("parse fixture HTML")
}

fn page(dom: &Dom) -> Selector<'_> {
    let id = dom.document_element().expect("document element");
    Selector::new(dom, id).expect("page selector")
}

#[test]
fn prettify_matches_the_upstream_html_printer() {
    let fixture = fixture();
    assert_eq!(
        fixture["upstream_revision"].as_str(),
        Some("95cf9019ab5a5d6f3e9654b7ef1c6a26e29dc5c0"),
        "the fixture must come from the pinned Scrapling revision"
    );

    let mut documents: BTreeMap<String, Dom> = BTreeMap::new();
    let mut checked = 0;
    for case in fixture["cases"].as_array().expect("cases") {
        let name = case["document"].as_str().expect("document name");
        let selector = case["selector"].as_str().expect("selector");
        let expected: Vec<&str> = case["prettify"]
            .as_array()
            .expect("prettify list")
            .iter()
            .map(|value| value.as_str().expect("prettify string"))
            .collect();

        if !documents.contains_key(name) {
            documents.insert(name.to_owned(), document(&fixture, name));
        }
        let dom = documents.get(name).expect("parsed document");
        let matches = page(dom).css(selector).expect("css selection");
        assert_eq!(
            matches.len(),
            expected.len(),
            "{name} {selector}: match count"
        );
        for (index, item) in matches.iter().enumerate() {
            assert_eq!(
                item.prettify().expect("prettify"),
                expected[index],
                "{name} {selector}[{index}]"
            );
            checked += 1;
        }
    }
    assert_eq!(checked, 47, "every fixture element is compared");
}

#[test]
fn prettify_of_a_text_result_is_its_own_text() {
    let fixture = fixture();
    let dom = document(&fixture, "layout");
    let text = page(&dom).css("h1::text").expect("css selection");
    assert_eq!(text[0].prettify().expect("prettify"), "Heading");
}
