//! Deterministic CLI & extraction tests for Auto-Unfold & Tab Harvest (`--unfold`, #301).

use std::process::Command;

use rustscrapling_browser::pre_extract::{build_tab_harvest_html, HarvestedTab};
use rustscrapling_extract::{extract, ExtractOptions};
use serde_json::Value;

#[test]
fn unfold_flag_is_advertised_in_help_json_and_refused_on_http_only_get() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");

    for subcmd in ["auto", "fetch", "stealth"] {
        let out = Command::new(bin)
            .args([subcmd, "--help-json"])
            .output()
            .expect("run --help-json");
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let doc: Value = serde_json::from_slice(&out.stdout).expect("valid help JSON");
        assert!(
            doc["command"]["args"]
                .as_array()
                .expect("args array")
                .iter()
                .any(|a| a["long"] == "unfold"),
            "{subcmd} --help-json missing --unfold"
        );
    }

    // HTTP-only `get --unfold` must be refused with typed invalid_arguments.
    let refused = Command::new(bin)
        .args(["get", "https://example.test/faq", "--unfold"])
        .output()
        .expect("run get --unfold");
    assert!(!refused.status.success());
    let err: Value = serde_json::from_slice(&refused.stderr).expect("typed error JSON");
    assert_eq!(err["error"]["kind"], "invalid_arguments");
    assert!(err["error"]["message"]
        .as_str()
        .unwrap_or("")
        .contains("--unfold"));

    // Verify `skills get --compact` stays strictly under 1,024 bytes.
    let compact = Command::new(bin)
        .args(["skills", "get", "--compact"])
        .output()
        .expect("skills get --compact");
    assert!(compact.status.success());
    assert!(
        compact.stdout.len() < 1024,
        "skills get --compact grew to {} bytes (must be < 1024)",
        compact.stdout.len()
    );
}

#[test]
fn d018_excludes_closed_details_and_hidden_tabs_while_unfolded_dom_extracts_all_with_headings() {
    // 1. Default DOM without --unfold: D-018 MUST exclude closed <details> and hidden tabpanels.
    let default_html = r#"<!doctype html>
    <html><body><main><article>
      <h1>API Documentation</h1>
      <p>Use our SDK in your preferred language.</p>
      <details><summary>Hidden FAQ</summary><p>SecretClosedDetailsBody</p></details>
      <div role="tablist">
        <button role="tab" aria-selected="true">Python</button>
        <button role="tab" aria-selected="false">Rust</button>
      </div>
      <div role="tabpanel"><p>PythonTabExample</p></div>
      <div role="tabpanel" hidden><p>RustHiddenTabExample</p></div>
    </article></main></body></html>"#;

    let default_extracted = extract(default_html, ExtractOptions::default()).expect("extract");
    assert!(
        !default_extracted
            .markdown
            .contains("SecretClosedDetailsBody"),
        "D-018 violation: closed <details> leaked into default extraction:\n{}",
        default_extracted.markdown
    );
    assert!(
        !default_extracted.markdown.contains("RustHiddenTabExample"),
        "D-018 violation: hidden tabpanel leaked into default extraction:\n{}",
        default_extracted.markdown
    );
    assert!(
        default_extracted.markdown.contains("PythonTabExample"),
        "active tabpanel missing:\n{}",
        default_extracted.markdown
    );

    // 2. Unfolded DOM produced by --unfold: open <details> + harvested tab section with <h3> headings.
    let harvested_tabs = build_tab_harvest_html(&[
        HarvestedTab {
            label: "Python".into(),
            html: "<p>PythonTabExample</p>".into(),
        },
        HarvestedTab {
            label: "Rust".into(),
            html: "<p>RustUnfoldedTabExample</p>".into(),
        },
        HarvestedTab {
            label: "curl".into(),
            html: "<p>CurlUnfoldedTabExample</p>".into(),
        },
    ]);
    let unfolded_html = format!(
        r#"<!doctype html>
    <html><body><main><article>
      <h1>API Documentation</h1>
      <p>Use our SDK in your preferred language.</p>
      <details open><summary>Opened FAQ</summary><p>VisibleUnfoldedDetailsBody</p></details>
      <div role="tablist">
        <button role="tab" aria-selected="true">Python</button>
        <button role="tab" aria-selected="false">Rust</button>
        <button role="tab" aria-selected="false">curl</button>
      </div>
      {harvested_tabs}
      <div role="tabpanel" hidden><p>PythonTabExample</p></div>
    </article></main></body></html>"#
    );

    let unfolded_extracted = extract(&unfolded_html, ExtractOptions::default()).expect("extract");
    assert!(
        unfolded_extracted
            .markdown
            .contains("VisibleUnfoldedDetailsBody"),
        "unfolded <details open> missing:\n{}",
        unfolded_extracted.markdown
    );
    assert!(
        unfolded_extracted.markdown.contains("### Python"),
        "missing Python tab heading:\n{}",
        unfolded_extracted.markdown
    );
    assert!(
        unfolded_extracted.markdown.contains("### Rust"),
        "missing Rust tab heading:\n{}",
        unfolded_extracted.markdown
    );
    assert!(
        unfolded_extracted.markdown.contains("### curl"),
        "missing curl tab heading:\n{}",
        unfolded_extracted.markdown
    );
    assert!(unfolded_extracted.markdown.contains("PythonTabExample"));
    assert!(unfolded_extracted
        .markdown
        .contains("RustUnfoldedTabExample"));
    assert!(unfolded_extracted
        .markdown
        .contains("CurlUnfoldedTabExample"));
}
