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
            "auto",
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

#[test]
fn md_decodes_non_utf8_local_html_files() {
    // Regression for #219: Shift-JIS and malformed UTF-8 local HTML must not
    // fail with an `io` invalid UTF-8 error.
    let mut sjis = b"<html><head><meta charset=\"shift_jis\"></head><body><p>".to_vec();
    // "日本語テスト" in Shift-JIS
    sjis.extend_from_slice(&[
        0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA, 0x83, 0x65, 0x83, 0x58, 0x83, 0x67,
    ]);
    sjis.extend_from_slice(b"</p></body></html>");
    let path = std::env::temp_dir().join(format!("rs_sjis_{}.html", std::process::id()));
    std::fs::write(&path, &sjis).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
        .args(["auto", path.to_str().unwrap(), "--format", "text"])
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&path);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("日本語テスト"), "unexpected text: {text}");

    let bad = b"<html><body><p>Hello \xff\xfe world</p></body></html>";
    let bad_path = std::env::temp_dir().join(format!("rs_badutf8_{}.html", std::process::id()));
    std::fs::write(&bad_path, bad).unwrap();
    let bad_out = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
        .args(["auto", bad_path.to_str().unwrap(), "--format", "text"])
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&bad_path);
    assert!(
        bad_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&bad_out.stderr)
    );
    let bad_text = String::from_utf8_lossy(&bad_out.stdout);
    assert!(
        bad_text.contains("Hello"),
        "unexpected bad_text: {bad_text}"
    );
}

#[test]
fn md_reports_typed_pdf_encrypted_error_for_file_and_stdin() {
    // Regression for #223: local-file and stdin `md` both emit `pdf_encrypted`
    // for a password-protected PDF.
    use std::io::Write;
    use std::process::Stdio;

    let pdf = b"%PDF-1.4\n\
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n\
3 0 obj << /Type /Page /Parent 2 0 R >> endobj\n\
4 0 obj << /Filter /Standard /V 4 /R 4 /Length 128 >> endobj\n\
trailer << /Root 1 0 R /Encrypt 4 0 R >>\n%%EOF\n";

    let path = std::env::temp_dir().join(format!("rs_enc_{}.pdf", std::process::id()));
    std::fs::write(&path, pdf).unwrap();
    let file_out = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
        .args(["auto", path.to_str().unwrap()])
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&path);
    assert!(!file_out.status.success());
    let file_err: Value =
        serde_json::from_slice(&file_out.stderr).expect("json error on stderr (file)");
    assert_eq!(file_err["error"]["kind"], "pdf_encrypted");

    let mut child = Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
        .args(["auto", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.as_mut().unwrap().write_all(pdf).unwrap();
    let stdin_out = child.wait_with_output().unwrap();
    assert!(!stdin_out.status.success());
    let stdin_err: Value =
        serde_json::from_slice(&stdin_out.stderr).expect("json error on stderr (stdin)");
    assert_eq!(stdin_err["error"]["kind"], "pdf_encrypted");
}
