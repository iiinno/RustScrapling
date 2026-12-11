//! CLI integration tests for `select` element text/html/truncation output (Issue #297).

use std::path::PathBuf;
use std::process::Command;

use serde_json::Value;

fn temp_html(name: &str, html: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rustscrapling_select_297_{}_{}",
        std::process::id(),
        name
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("page.html");
    std::fs::write(&path, html).unwrap();
    path
}

fn run_select(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_rscr"))
        .args(args)
        .output()
        .expect("spawn rscr")
}

#[test]
fn select_json_includes_path_text_truncated_and_html_by_default() {
    let html_path = temp_html(
        "json_default",
        r#"<!doctype html><html><body><main><h1 class="headline">  RustScrapling   Select  </h1><p>Short body.</p></main></body></html>"#,
    );
    let target = html_path.to_str().unwrap();

    let out = run_select(&["select", target, "--css", "h1"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid json");
    assert_eq!(doc["schema_version"], 1);
    assert_eq!(doc["command"], "select");
    assert_eq!(doc["truncated"], false);

    let results = doc["results"].as_array().expect("results array");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["kind"], "element");
    assert_eq!(results[0]["path"], "/html/body/main/h1");
    assert_eq!(results[0]["text"], "RustScrapling Select");
    assert_eq!(results[0]["truncated"], false);
    assert_eq!(
        results[0]["html"],
        "<h1 class=\"headline\">  RustScrapling   Select  </h1>"
    );

    let _ = std::fs::remove_dir_all(html_path.parent().unwrap());
}

#[test]
fn select_truncates_long_text_and_html_and_supports_no_html_and_unlimited() {
    let long_jp = "あいうえお".repeat(120); // 600 Unicode chars (> default 500)
    let html = format!(
        "<!doctype html><html><body><article><p class=\"long\">{long_jp}</p></article></body></html>"
    );
    let html_path = temp_html("truncation", &html);
    let target = html_path.to_str().unwrap();

    // Default truncation: text capped at 500 chars, truncated = true, html present.
    let out = run_select(&["select", target, "--css", "p.long"]);
    assert!(out.status.success());
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    let item = &doc["results"][0];
    assert_eq!(item["path"], "/html/body/article/p");
    assert_eq!(item["text"].as_str().unwrap().chars().count(), 500);
    assert_eq!(item["truncated"], true);
    assert!(item["html"]
        .as_str()
        .unwrap()
        .starts_with("<p class=\"long\">"));

    // --no-html omits html field and custom --text-max-chars works.
    let no_html_out = run_select(&[
        "select",
        target,
        "--css",
        "p.long",
        "--no-html",
        "--text-max-chars",
        "10",
    ]);
    assert!(no_html_out.status.success());
    let no_html_doc: Value = serde_json::from_slice(&no_html_out.stdout).unwrap();
    let no_html_item = &no_html_doc["results"][0];
    assert_eq!(no_html_item["text"], "あいうえおあいうえお");
    assert_eq!(no_html_item["truncated"], true);
    assert!(no_html_item.get("html").is_none());

    // --text-max-chars 0 --html-max-chars 0 disables truncation.
    let full_out = run_select(&[
        "select",
        target,
        "--css",
        "p.long",
        "--text-max-chars",
        "0",
        "--html-max-chars",
        "0",
    ]);
    assert!(full_out.status.success());
    let full_doc: Value = serde_json::from_slice(&full_out.stdout).unwrap();
    let full_item = &full_doc["results"][0];
    assert_eq!(full_item["text"].as_str().unwrap().chars().count(), 600);
    assert_eq!(full_item["truncated"], false);
    assert!(full_item["html"].as_str().unwrap().ends_with("</p>"));

    // --format text shows path, text, and truncation marker.
    let text_out = run_select(&[
        "select",
        target,
        "--css",
        "p.long",
        "--format",
        "text",
        "--text-max-chars",
        "5",
    ]);
    assert!(text_out.status.success());
    let stdout = String::from_utf8_lossy(&text_out.stdout);
    assert_eq!(stdout, "/html/body/article/p\tあいうえお... [truncated]\n");

    // --format ndjson includes path, text, truncated, and html.
    let ndjson_out = run_select(&[
        "select",
        target,
        "--css",
        "p.long",
        "--format",
        "ndjson",
        "--text-max-chars",
        "5",
    ]);
    assert!(ndjson_out.status.success());
    let nd_item: Value = serde_json::from_slice(&ndjson_out.stdout).unwrap();
    assert_eq!(nd_item["schema_version"], 1);
    assert_eq!(nd_item["path"], "/html/body/article/p");
    assert_eq!(nd_item["text"], "あいうえお");
    assert_eq!(nd_item["truncated"], true);
    assert!(nd_item["html"].is_string());

    let _ = std::fs::remove_dir_all(html_path.parent().unwrap());
}

#[test]
fn select_text_format_handles_empty_elements_and_text_pseudo_elements() {
    let html_path = temp_html(
        "empty_and_pseudo",
        r#"<!doctype html><html><body><img src="a.png" alt="logo"><h1>Title</h1></body></html>"#,
    );
    let target = html_path.to_str().unwrap();

    // Empty element (img) renders path only in text format, but still has outer html in JSON.
    let img_text = run_select(&["select", target, "--css", "img", "--format", "text"]);
    assert!(img_text.status.success());
    assert_eq!(
        String::from_utf8_lossy(&img_text.stdout),
        "/html/body/img\n"
    );

    let img_json = run_select(&["select", target, "--css", "img"]);
    assert!(img_json.status.success());
    let doc: Value = serde_json::from_slice(&img_json.stdout).unwrap();
    assert_eq!(doc["results"][0]["path"], "/html/body/img");
    assert_eq!(doc["results"][0]["text"], "");
    assert_eq!(doc["results"][0]["truncated"], false);
    assert!(doc["results"][0]["html"]
        .as_str()
        .unwrap()
        .contains("src=\"a.png\""));

    // ::text pseudo-element keeps raw text output unchanged.
    let pseudo_text = run_select(&["select", target, "--css", "h1::text", "--format", "text"]);
    assert!(pseudo_text.status.success());
    assert_eq!(String::from_utf8_lossy(&pseudo_text.stdout), "Title\n");

    let _ = std::fs::remove_dir_all(html_path.parent().unwrap());
}
