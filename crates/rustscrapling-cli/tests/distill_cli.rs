//! CLI integration tests for `rscr distill` and `rscr auto` Rung 0 promotion (#287).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::thread;

use serde_json::{json, Value};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_rustscrapling")
}

fn spawn_test_server() -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let handle = thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            if n == 0 {
                continue;
            }
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");
            let (status, ct, body) = match path {
                "/api/v1/items/42?lang=en" => (
                    200,
                    "application/json",
                    r#"{"item":{"id":42,"title":"Distilled CLI Article 42","body":"Replayed directly from the backing JSON API at Ladder Rung 0 without launching a browser."}}"#,
                ),
                "/api/v1/items/77?lang=en" => (
                    200,
                    "application/json",
                    r#"{"item":{"id":77,"title":"Distilled CLI Article 77","body":"Template substitution served item 77 over pure HTTP/2."}}"#,
                ),
                _ => (
                    200,
                    "text/html; charset=utf-8",
                    "<html><body><main><h1>Static Fallback Shell</h1><p>Regular HTTP page content when distill Rung 0 is bypassed via --no-distill flag.</p></main></body></html>",
                ),
            };
            let resp = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    (format!("http://{addr}"), handle)
}

#[test]
fn distill_cli_captures_replays_manages_and_promotes_auto_to_rung0() {
    let (base, _server) = spawn_test_server();
    let dir = std::env::temp_dir().join(format!("rscr_distill_cli_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store_dir = dir.join("store");
    let capture_path = dir.join("capture.json");
    let toml_out = dir.join("exported.toml");

    let capture_fixture = json!({
        "page_url": format!("{base}/items/42"),
        "rendered_text": "Distilled CLI Article 42 Replayed directly from the backing JSON API at Ladder Rung 0 without launching a browser.",
        "exchanges": [
            {
                "url": "https://www.google-analytics.com/g/collect",
                "method": "POST",
                "status": 200,
                "resource_type": "Fetch",
                "mime_type": "application/json",
                "response_body": "{\"ok\":true}"
            },
            {
                "url": format!("{base}/api/v1/items/42?lang=en&utm_campaign=launch&api_key=TOP_SECRET_KEY"),
                "method": "GET",
                "status": 200,
                "resource_type": "Fetch",
                "mime_type": "application/json",
                "request_headers": {
                    "Accept": "application/json",
                    "Authorization": "Bearer SUPER_SECRET_BEARER_TOKEN",
                    "Cookie": "cf_clearance=CLEARANCE_VAL; sid=SECRET_SID"
                },
                "response_body": "{\"item\":{\"id\":42,\"title\":\"Distilled CLI Article 42\",\"body\":\"Replayed directly from the backing JSON API at Ladder Rung 0 without launching a browser.\"}}"
            }
        ]
    });
    std::fs::write(
        &capture_path,
        serde_json::to_string_pretty(&capture_fixture).unwrap(),
    )
    .unwrap();

    // 1. Distill from capture + save + export TOML + immediate HTTP/2 replay
    let out = Command::new(bin())
        .args([
            "playbook",
            "distill",
            "--from-capture",
            capture_path.to_str().unwrap(),
            "--distill-dir",
            store_dir.to_str().unwrap(),
            "--out",
            toml_out.to_str().unwrap(),
            "--replay",
            "--direct",
        ])
        .output()
        .expect("run rscr distill");
    assert!(
        out.status.success(),
        "rscr distill failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout_str = String::from_utf8_lossy(&out.stdout);
    let doc: Value = serde_json::from_str(&stdout_str).expect("valid JSON");
    assert_eq!(doc["ok"], true);
    assert_eq!(doc["replay"]["ok"], true);
    assert_eq!(doc["replay"]["via"], "distilled_api");
    assert!(toml_out.exists());

    // Zero secret leakage in stdout and exported TOML
    let toml_str = std::fs::read_to_string(&toml_out).unwrap();
    for text in [stdout_str.as_ref(), toml_str.as_str()] {
        assert!(!text.contains("TOP_SECRET_KEY"));
        assert!(!text.contains("SUPER_SECRET_BEARER_TOKEN"));
        assert!(!text.contains("SECRET_SID"));
        assert!(!text.contains("CLEARANCE_VAL"));
    }

    let pb_id = doc["playbook"]["id"].as_str().unwrap().to_owned();

    // 2. `rscr distill list` & `show`
    let list_out = Command::new(bin())
        .args([
            "playbook",
            "distill",
            "list",
            "--distill-dir",
            store_dir.to_str().unwrap(),
        ])
        .output()
        .expect("distill list");
    assert!(list_out.status.success());
    let list_doc: Value = serde_json::from_slice(&list_out.stdout).unwrap();
    assert_eq!(list_doc["count"], 1);

    let show_out = Command::new(bin())
        .args([
            "playbook",
            "distill",
            "show",
            &pb_id,
            "--format",
            "toml",
            "--distill-dir",
            store_dir.to_str().unwrap(),
        ])
        .output()
        .expect("distill show");
    assert!(show_out.status.success());
    assert!(String::from_utf8_lossy(&show_out.stdout).contains("url_template"));

    // 3. `rscr distill replay` on a dynamic sibling URL (/items/77)
    let replay_out = Command::new(bin())
        .args([
            "playbook",
            "distill",
            "replay",
            &format!("{base}/items/77"),
            "--distill-dir",
            store_dir.to_str().unwrap(),
            "--direct",
        ])
        .output()
        .expect("distill replay");
    assert!(
        replay_out.status.success(),
        "distill replay failed: {}",
        String::from_utf8_lossy(&replay_out.stderr)
    );
    let replay_doc: Value = serde_json::from_slice(&replay_out.stdout).unwrap();
    assert_eq!(replay_doc["ok"], true);
    assert!(replay_doc["html"]
        .as_str()
        .unwrap()
        .contains("Distilled CLI Article 77"));

    // 4. `rscr auto` automatically promotes to Rung 0 (`distilled_api`)
    let auto_out = Command::new(bin())
        .args([
            "auto",
            &format!("{base}/items/77"),
            "--distill-dir",
            store_dir.to_str().unwrap(),
            "--direct",
            "--json",
        ])
        .output()
        .expect("rscr auto with distill Rung 0");
    assert!(
        auto_out.status.success(),
        "rscr auto failed: {}",
        String::from_utf8_lossy(&auto_out.stderr)
    );
    let auto_doc: Value = serde_json::from_slice(&auto_out.stdout).unwrap();
    assert_eq!(auto_doc["source"]["via"], "distilled_api");
    let auto_body = auto_doc["content"]["markdown"].as_str().unwrap_or("");
    assert!(
        auto_body.contains("Distilled CLI Article 77"),
        "unexpected auto_doc: {auto_doc}"
    );

    // 5. `rscr auto --no-distill` bypasses Rung 0 and fetches normal HTML
    let no_distill_out = Command::new(bin())
        .args([
            "auto",
            &format!("{base}/items/77"),
            "--distill-dir",
            store_dir.to_str().unwrap(),
            "--no-distill",
            "--direct",
            "--json",
        ])
        .output()
        .expect("rscr auto --no-distill");
    assert!(no_distill_out.status.success());
    let no_distill_doc: Value = serde_json::from_slice(&no_distill_out.stdout).unwrap();
    assert!(no_distill_doc.get("source").is_none() || no_distill_doc["source"].is_null());
    let fallback_body = no_distill_doc["content"]["markdown"].as_str().unwrap_or("");
    assert!(
        fallback_body.contains("Static Fallback Shell"),
        "unexpected no_distill_doc: {no_distill_doc}"
    );

    // 6. `rscr distill remove` deletes the playbook
    let rm_out = Command::new(bin())
        .args([
            "playbook",
            "distill",
            "remove",
            &pb_id,
            "--distill-dir",
            store_dir.to_str().unwrap(),
        ])
        .output()
        .expect("distill remove");
    assert!(rm_out.status.success());
    let rm_doc: Value = serde_json::from_slice(&rm_out.stdout).unwrap();
    assert_eq!(rm_doc["removed"], true);

    let _ = std::fs::remove_dir_all(&dir);
}
