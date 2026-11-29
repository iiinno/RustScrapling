//! Differential test against the pinned upstream `css_to_xpath`
//! (`oracle/css_to_xpath_oracle.py`).
//!
//! `fixtures/oracle/css_to_xpath/expected.json` records, for every selector in
//! the oracle's corpus, the XPath the pinned `scrapling.core.translator`
//! returns (cssselect 1.5.0 `HTMLTranslator` plus Scrapling's `::text` /
//! `::attr()`) or the exception class it raises. This test requires the exact
//! same strings and the same error category.

use rustscrapling_select::{css_to_xpath, SelectError};
use serde_json::Value;
use std::path::Path;

#[test]
fn css_to_xpath_matches_pinned_cssselect_output() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let raw = std::fs::read(root.join("fixtures/oracle/css_to_xpath/expected.json")).unwrap();
    let expected: Value = serde_json::from_slice(&raw).unwrap();

    // The fixture pins the translator it was recorded from. A regeneration
    // with another cssselect changes the output format (1.6.0 writes
    // `descendant::` instead of `descendant-or-self::*/`), so this must fail
    // loudly instead of quietly redefining the expectation.
    assert_eq!(
        expected["source"]["cssselect_version"], "1.5.0",
        "fixture was recorded from another cssselect version"
    );
    assert_eq!(
        expected["source"]["scrapling_sha"],
        "95cf9019ab5a5d6f3e9654b7ef1c6a26e29dc5c0"
    );

    let cases = expected["cases"].as_array().unwrap();
    assert!(cases.len() >= 150, "fixture corpus shrank to {}", cases.len());

    let mut failures = Vec::new();
    let mut translated = 0;
    let mut rejected = 0;
    for case in cases {
        let css = case["css"].as_str().unwrap();
        match case.get("xpath").and_then(Value::as_str) {
            Some(want) => match css_to_xpath(css) {
                Ok(got) if got == want => translated += 1,
                Ok(got) => failures.push(format!("{css:?}\n  got  {got:?}\n  want {want:?}")),
                Err(error) => failures.push(format!("{css:?}\n  got  error {error}\n  want {want:?}")),
            },
            None => {
                let want = case["error"].as_str().unwrap();
                rejected += 1;
                match css_to_xpath(css) {
                    Ok(got) => failures.push(format!(
                        "{css:?}\n  got  {got:?}\n  want {want}"
                    )),
                    Err(error) => {
                        let same_category = match want {
                            "SelectorSyntaxError" => matches!(error, SelectError::Syntax(_)),
                            "ExpressionError" => matches!(error, SelectError::Type(_)),
                            other => panic!("unknown error kind {other}"),
                        };
                        if !same_category {
                            failures.push(format!(
                                "{css:?}\n  got  {error}\n  want {want}"
                            ));
                        }
                    }
                }
            }
        }
    }

    assert!(
        translated > 100 && rejected > 20,
        "unexpected corpus shape: {translated} translated, {rejected} rejected"
    );
    assert!(
        failures.is_empty(),
        "{} of {} css_to_xpath cases differ from the pin:\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n")
    );
}
