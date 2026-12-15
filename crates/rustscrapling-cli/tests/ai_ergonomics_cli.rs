//! Regression tests for AI-Ergonomics CLI entry features (#244):
//! - URL direct shorthand (`rustscrapling http://...` -> `auto`)
//! - `--md` and `-o` shorthands (plus conflict detection)
//! - `--help-json` and `<subcommand> --help-json` self-description
//! - `skills get --compact` (and `skills print --compact` alias)

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;

use serde_json::Value;

fn spawn_one_shot_html_server(html: String) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind localhost");
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                html.len(),
                html
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    format!("http://{addr}/article")
}

#[test]
fn url_direct_shorthand_and_md_and_short_out_flag_work() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let body = "RustScrapling delivers clean article extraction for AI agents with direct URL shorthands. "
        .repeat(5);
    let html = format!(
        "<!doctype html><html><head><title>Ergonomics</title></head><body><main><article><h1>Ergonomics</h1><p>{body}</p></article></main></body></html>"
    );

    // 1. Direct URL + `--md`
    let url_md = spawn_one_shot_html_server(html.clone());
    let out = Command::new(bin)
        .args([&url_md, "--md", "--direct"])
        .output()
        .expect("run direct url --md");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("# Ergonomics"), "stdout={stdout}");
    assert!(stdout.contains("direct URL shorthands"), "stdout={stdout}");

    // 2. Direct URL + `-o <file>` produces compact JSON receipt and saves full file
    let dir = std::env::temp_dir().join(format!("rscr-ergo-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let out_file = dir.join("saved.json");
    let url_out = spawn_one_shot_html_server(html);
    let out = Command::new(bin)
        .args([&url_out, "-o", out_file.to_str().unwrap(), "--direct"])
        .output()
        .expect("run direct url -o");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let receipt: Value = serde_json::from_slice(&out.stdout).expect("valid JSON receipt");
    assert_eq!(receipt["schema_version"], 1);
    assert_eq!(receipt["saved_to"], out_file.to_str().unwrap());
    let saved = std::fs::read_to_string(&out_file).expect("saved file readable");
    assert!(saved.contains("Ergonomics"));

    // 3. Local file with `-o=<file>` and `--md`
    let local_html = dir.join("local.html");
    let local_md = dir.join("local.md");
    std::fs::write(
        &local_html,
        "<!doctype html><html><body><article><h1>Local</h1><p>Short flag test.</p></article></body></html>",
    )
    .unwrap();
    let out = Command::new(bin)
        .args([
            "auto",
            local_html.to_str().unwrap(),
            "--md",
            &format!("-o={}", local_md.display()),
        ])
        .output()
        .expect("run auto local -o=");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(std::fs::read_to_string(&local_md)
        .unwrap()
        .contains("# Local"));

    // 4. `--md` combined with `--format json` returns typed invalid_arguments error
    let conflict = Command::new(bin)
        .args([
            "auto",
            local_html.to_str().unwrap(),
            "--md",
            "--format",
            "json",
        ])
        .output()
        .expect("run conflicting flags");
    assert!(!conflict.status.success());
    let err_json: Value =
        serde_json::from_slice(&conflict.stderr).expect("typed error JSON on stderr");
    assert_eq!(err_json["error"]["kind"], "invalid_arguments");
    assert!(err_json["error"]["message"]
        .as_str()
        .unwrap_or("")
        .contains("--md"));

    // 5. Unknown bare command still exits with clap code 2
    let bad = Command::new(bin)
        .arg("no-such-command")
        .output()
        .expect("run unknown command");
    assert_eq!(bad.status.code(), Some(2));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn help_json_outputs_valid_schema_for_root_and_subcommand() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");

    let root = Command::new(bin)
        .arg("--help-json")
        .output()
        .expect("run --help-json");
    assert!(root.status.success());
    let doc: Value = serde_json::from_slice(&root.stdout).expect("valid root help JSON");
    assert_eq!(doc["schema_version"], 1);
    assert_eq!(doc["default_command"], "auto");
    assert!(doc["aliases"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "rscr"));
    let cmds = doc["commands"].as_array().expect("commands array");
    assert_eq!(
        cmds.len(),
        14,
        "expected exactly 14 top-level commands, got {}",
        cmds.len()
    );
    for required in [
        "auto", "research", "crawl", "source", "select", "extract", "playbook", "auth", "daemon",
        "mcp", "skills", "install", "doctor", "shell",
    ] {
        assert!(
            cmds.iter().any(|c| c["name"] == required),
            "missing command {required} in --help-json"
        );
    }
    let errs = doc["error_kinds"].as_array().expect("error_kinds array");
    assert!(errs.iter().any(|e| e["kind"] == "source_refused"));
    assert!(errs
        .iter()
        .any(|e| e["kind"] == "timeout" && e["retryable"] == true));

    let sub = Command::new(bin)
        .args(["auto", "--help-json"])
        .output()
        .expect("run auto --help-json");
    assert!(sub.status.success());
    let sub_doc: Value = serde_json::from_slice(&sub.stdout).expect("valid subcommand help JSON");
    assert_eq!(sub_doc["schema_version"], 1);
    assert_eq!(sub_doc["command"]["name"], "auto");
    assert_eq!(sub_doc["command"]["group"], "fetch");
    assert!(sub_doc["command"]["args"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["long"] == "timeout"));
}

#[test]
fn skills_compact_is_shorter_than_full_and_supports_print_alias() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");

    let full = Command::new(bin)
        .args(["skills", "get"])
        .output()
        .expect("skills get");
    assert!(full.status.success());
    let full_text = String::from_utf8_lossy(&full.stdout);
    assert!(full_text.contains("rscr"));
    assert!(full_text.contains("--help-json"));

    let compact = Command::new(bin)
        .args(["skills", "get", "--compact"])
        .output()
        .expect("skills get --compact");
    assert!(compact.status.success());
    let compact_text = String::from_utf8_lossy(&compact.stdout);
    assert!(
        compact_text.len() * 2 < full_text.len(),
        "compact ({}) should be under half of full ({})",
        compact_text.len(),
        full_text.len()
    );
    assert!(compact_text.contains("rscr"));
    assert!(compact_text.contains("--md"));
    assert!(compact_text.contains("--query"));
    assert!(compact_text.contains("-o FILE"));
    assert!(compact_text.contains("--help-json"));

    let via_print = Command::new(bin)
        .args(["skills", "print", "--compact"])
        .output()
        .expect("skills print --compact");
    assert!(via_print.status.success());
    assert_eq!(via_print.stdout, compact.stdout);
}
