//! `--max-chars` trims the `paragraphs` array with the content instead of
//! failing or dropping the metadata. A PDF yields one paragraph per line, so
//! the array alone can be several times the size of the text.

use std::process::Command;

use serde_json::Value;

#[test]
fn max_chars_trims_paragraphs_and_keeps_metadata() {
    let dir = std::env::temp_dir().join(format!("rs-max-chars-paragraphs-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let page = dir.join("lines.html");
    let body: String = (0..2000).map(|i| format!("<p>line {i}</p>")).collect();
    std::fs::write(
        &page,
        format!(
            "<html><head><title>Many lines</title></head><body><main>{body}</main></body></html>"
        ),
    )
    .expect("write page");

    let limit = 60_000usize;
    let output = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
        .args([
            "md",
            page.to_str().unwrap(),
            "--format",
            "json",
            "--max-chars",
        ])
        .arg(limit.to_string())
        .env(
            "RUSTSCRAPLING_DAEMON_STATE",
            "/nonexistent/max-chars/daemon.json",
        )
        .env_remove("RUSTSCRAPLING_CHROME_PATH")
        .env_remove("RUSTSCRAPLING_OBSCURA_PATH")
        .output()
        .expect("run rustscrapling");
    let _ = std::fs::remove_dir_all(&dir);

    let stdout = String::from_utf8(output.stdout).expect("utf-8 stdout");
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.chars().count() <= limit,
        "{} chars",
        stdout.chars().count()
    );
    let doc: Value = serde_json::from_str(&stdout).expect("valid JSON");
    assert_eq!(doc["truncated"], true);
    assert_eq!(doc["metadata"]["title"], "Many lines");
    let paragraphs = doc["paragraphs"].as_array().expect("paragraphs kept");
    assert!(
        !paragraphs.is_empty() && paragraphs.len() < 2000,
        "paragraphs: {}",
        paragraphs.len()
    );
    assert!(doc["content"]["text"]
        .as_str()
        .unwrap()
        .starts_with("line 0"));
}
