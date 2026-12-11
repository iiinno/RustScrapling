//! Integration tests for `rscr ledger` Semantic Web-Git tracker (#288):
//! - `watch` -> `sync` (initial commit, noise-only no-op, semantic change commit)
//! - `diff --md` and `diff --json` (noise-free heading/block/table semantic diff)
//! - `adaptive` self-healing continuity when minor DOM layout/class changes break a selector
//! - `log` and `verify` (valid chain passes; tampered object or commit log fails)
//! - `ledger --help-json` and `skills get --compact` < 1,024 B

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};

use serde_json::Value;

struct MutableHtmlServer {
    url: String,
    body: Arc<Mutex<String>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl MutableHtmlServer {
    fn start(initial_html: impl Into<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind localhost");
        listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");
        let addr = listener.local_addr().unwrap();
        let body = Arc::new(Mutex::new(initial_html.into()));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let body_clone = Arc::clone(&body);
        let stop_clone = Arc::clone(&stop);

        std::thread::spawn(move || {
            while !stop_clone.load(std::sync::atomic::Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                        let mut buf = [0u8; 2048];
                        let _ = stream.read(&mut buf);
                        let html = body_clone.lock().unwrap().clone();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            html.len(),
                            html
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            url: format!("http://{addr}/pricing"),
            body,
            stop,
        }
    }

    fn set_html(&self, html: impl Into<String>) {
        *self.body.lock().unwrap() = html.into();
    }
}

impl Drop for MutableHtmlServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

fn temp_store_dir(tag: &str) -> PathBuf {
    let uniq = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "rscr-ledger-test-{tag}-{}-{uniq}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn watch_sync_noop_semantic_diff_log_and_verify_tamper() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let store = temp_store_dir("lifecycle");

    let html_v1 = r#"<!doctype html>
<html>
<head><title>Acme Cloud Pricing</title></head>
<body>
  <div class="ad-banner">Buy Widgets Now! Promo #111</div>
  <div class="live-clock" data-timestamp="1700000001">2026-12-11T09:00:01Z</div>
  <main class="v1-shell">
    <h1>Acme Cloud Pricing</h1>
    <p>Last updated: 2026-12-11T09:00:01Z</p>
    <h2>Plans</h2>
    <p>Starter plan includes 10,000 monthly API requests and community support.</p>
    <table>
      <thead><tr><th>Plan</th><th>Price</th><th>Quota</th></tr></thead>
      <tbody>
        <tr><td>Starter</td><td>$19/mo</td><td>10k</td></tr>
        <tr><td>Pro</td><td>$49/mo</td><td>100k</td></tr>
      </tbody>
    </table>
  </main>
</body>
</html>"#;

    // Only dynamic noise changes (ad copy, timestamp, ephemeral CSS class, Last updated line).
    let html_v1_noisy = r#"<!doctype html>
<html>
<head><title>Acme Cloud Pricing</title></head>
<body>
  <div class="ad-banner">Flash Sale #999!</div>
  <div class="live-clock" data-timestamp="1700009999">2026-12-11T10:45:00Z</div>
  <main class="v1-shell css-ephemeral-9a8b7c">
    <h1>Acme Cloud Pricing</h1>
    <p>Last updated: 2026-12-11T10:45:00Z</p>
    <h2>Plans</h2>
    <p>Starter plan includes 10,000 monthly API requests and community support.</p>
    <table>
      <thead><tr><th>Plan</th><th>Price</th><th>Quota</th></tr></thead>
      <tbody>
        <tr><td>Starter</td><td>$19/mo</td><td>10k</td></tr>
        <tr><td>Pro</td><td>$49/mo</td><td>100k</td></tr>
      </tbody>
    </table>
  </main>
</body>
</html>"#;

    // Real semantic changes: modified block, new heading + block, updated table cell + added row.
    let html_v2 = r#"<!doctype html>
<html>
<head><title>Acme Cloud Pricing</title></head>
<body>
  <div class="ad-banner">Another Ad #777</div>
  <main>
    <h1>Acme Cloud Pricing</h1>
    <p>Last updated: 2026-12-11T12:00:00Z</p>
    <h2>Plans</h2>
    <p>Starter plan includes 25,000 monthly API requests and email support.</p>
    <table>
      <thead><tr><th>Plan</th><th>Price</th><th>Quota</th></tr></thead>
      <tbody>
        <tr><td>Starter</td><td>$19/mo</td><td>25k</td></tr>
        <tr><td>Pro</td><td>$59/mo</td><td>250k</td></tr>
        <tr><td>Enterprise</td><td>Custom</td><td>Unlimited</td></tr>
      </tbody>
    </table>
    <h2>Compliance</h2>
    <p>SOC 2 Type II and ISO 27001 reports are available on request.</p>
  </main>
</body>
</html>"#;

    let server = MutableHtmlServer::start(html_v1);

    // 1. Watch
    let watch_out = Command::new(bin)
        .args([
            "ledger",
            "watch",
            &server.url,
            "--name",
            "acme-pricing",
            "--store",
            store.to_str().unwrap(),
        ])
        .output()
        .expect("run ledger watch");
    assert!(
        watch_out.status.success(),
        "watch failed: {}",
        String::from_utf8_lossy(&watch_out.stderr)
    );
    let watch_json: Value = serde_json::from_slice(&watch_out.stdout).expect("watch JSON");
    assert_eq!(watch_json["schema_version"], 1);
    assert_eq!(watch_json["created"], true);
    assert_eq!(watch_json["target"]["name"], "acme-pricing");

    // 2. Initial sync -> commits r1
    let sync1 = Command::new(bin)
        .args([
            "ledger",
            "sync",
            "--target",
            "acme-pricing",
            "--store",
            store.to_str().unwrap(),
            "--direct",
            "--timeout",
            "10",
        ])
        .output()
        .expect("run ledger sync 1");
    assert!(
        sync1.status.success(),
        "sync1 failed: {}",
        String::from_utf8_lossy(&sync1.stderr)
    );
    let sync1_json: Value = serde_json::from_slice(&sync1.stdout).expect("sync1 JSON");
    assert_eq!(sync1_json["committed"], 1);
    assert_eq!(sync1_json["results"][0]["rev"], 1);
    assert_eq!(sync1_json["results"][0]["committed"], true);
    assert!(sync1_json["results"][0]["parent_hash"].is_null());
    let rev1_commit_hash = sync1_json["results"][0]["commit_hash"]
        .as_str()
        .expect("rev1 commit_hash")
        .to_string();
    assert!(rev1_commit_hash.starts_with("sha256:"));

    // 3. Noisy-only update -> sync is a no-op (no new commit)
    server.set_html(html_v1_noisy);
    let sync_noop = Command::new(bin)
        .args([
            "ledger",
            "sync",
            "--target",
            "acme-pricing",
            "--store",
            store.to_str().unwrap(),
            "--direct",
        ])
        .output()
        .expect("run ledger sync noop");
    assert!(
        sync_noop.status.success(),
        "sync noop failed: {}",
        String::from_utf8_lossy(&sync_noop.stderr)
    );
    let sync_noop_json: Value = serde_json::from_slice(&sync_noop.stdout).expect("sync noop JSON");
    assert_eq!(sync_noop_json["committed"], 0);
    assert_eq!(sync_noop_json["unchanged"], 1);
    assert_eq!(sync_noop_json["results"][0]["committed"], false);
    assert_eq!(sync_noop_json["results"][0]["rev"], 1);

    // 4. Semantic update -> commits r2 chained to r1
    server.set_html(html_v2);
    let sync2 = Command::new(bin)
        .args([
            "ledger",
            "sync",
            "--target",
            "acme-pricing",
            "--store",
            store.to_str().unwrap(),
            "--direct",
        ])
        .output()
        .expect("run ledger sync 2");
    assert!(
        sync2.status.success(),
        "sync2 failed: {}",
        String::from_utf8_lossy(&sync2.stderr)
    );
    let sync2_json: Value = serde_json::from_slice(&sync2.stdout).expect("sync2 JSON");
    assert_eq!(sync2_json["committed"], 1);
    assert_eq!(sync2_json["results"][0]["rev"], 2);
    assert_eq!(sync2_json["results"][0]["parent_hash"], rev1_commit_hash);
    let rev2_content_hash = sync2_json["results"][0]["content_hash"]
        .as_str()
        .expect("rev2 content_hash")
        .to_string();

    // 5. diff --md (noise-free Markdown)
    let diff_md = Command::new(bin)
        .args([
            "ledger",
            "diff",
            "acme-pricing",
            "--since",
            "r1",
            "--md",
            "--store",
            store.to_str().unwrap(),
        ])
        .output()
        .expect("run ledger diff --md");
    assert!(
        diff_md.status.success(),
        "diff --md failed: {}",
        String::from_utf8_lossy(&diff_md.stderr)
    );
    let md_text = String::from_utf8_lossy(&diff_md.stdout);
    assert!(
        md_text.contains("# Ledger Diff: acme-pricing (r1 -> r2)"),
        "md={md_text}"
    );
    assert!(md_text.contains("## Headings"), "md={md_text}");
    assert!(md_text.contains("Compliance"), "md={md_text}");
    assert!(md_text.contains("## Blocks"), "md={md_text}");
    assert!(md_text.contains("25,000"), "md={md_text}");
    assert!(md_text.contains("## Tables"), "md={md_text}");
    assert!(md_text.contains("$59/mo"), "md={md_text}");
    assert!(md_text.contains("Enterprise"), "md={md_text}");
    // Noise must be stripped
    assert!(
        !md_text.contains("Buy Widgets"),
        "md leaked ad noise: {md_text}"
    );
    assert!(
        !md_text.contains("Another Ad"),
        "md leaked ad noise: {md_text}"
    );
    assert!(
        !md_text.contains("Last updated:"),
        "md leaked timestamp noise: {md_text}"
    );

    // 6. diff --json (structured JSON)
    let diff_json_out = Command::new(bin)
        .args([
            "ledger",
            "diff",
            "acme-pricing",
            "--json",
            "--store",
            store.to_str().unwrap(),
        ])
        .output()
        .expect("run ledger diff --json");
    assert!(
        diff_json_out.status.success(),
        "diff --json failed: {}",
        String::from_utf8_lossy(&diff_json_out.stderr)
    );
    let diff_doc: Value = serde_json::from_slice(&diff_json_out.stdout).expect("valid diff JSON");
    assert_eq!(diff_doc["schema_version"], 1);
    assert_eq!(diff_doc["has_changes"], true);
    assert_eq!(diff_doc["from"]["rev"], 1);
    assert_eq!(diff_doc["to"]["rev"], 2);
    assert!(
        diff_doc["headings"]["added"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["title"] == "Compliance"),
        "diff_doc={diff_doc}"
    );
    assert!(
        !diff_doc["blocks"]["changed"].as_array().unwrap().is_empty(),
        "expected changed block: {diff_doc}"
    );
    let changed_tables = diff_doc["tables"]["changed"].as_array().unwrap();
    assert_eq!(changed_tables.len(), 1, "diff_doc={diff_doc}");
    assert!(
        changed_tables[0]["changed_rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["key"] == "Pro"),
        "expected Pro row changed: {diff_doc}"
    );
    assert!(
        changed_tables[0]["added_rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r[0] == "Enterprise"),
        "expected Enterprise row added: {diff_doc}"
    );

    // 7. log
    let log_out = Command::new(bin)
        .args([
            "ledger",
            "log",
            "acme-pricing",
            "--store",
            store.to_str().unwrap(),
        ])
        .output()
        .expect("run ledger log");
    assert!(log_out.status.success());
    let log_json: Value = serde_json::from_slice(&log_out.stdout).expect("valid log JSON");
    assert_eq!(log_json["total_commits"], 2);
    assert_eq!(log_json["commits"][0]["rev"], 2);
    assert_eq!(log_json["commits"][1]["rev"], 1);
    assert_eq!(log_json["commits"][0]["http_status"], 200);

    // 8. verify passes on intact chain
    let verify_ok = Command::new(bin)
        .args([
            "ledger",
            "verify",
            "acme-pricing",
            "--store",
            store.to_str().unwrap(),
        ])
        .output()
        .expect("run ledger verify ok");
    assert!(
        verify_ok.status.success(),
        "verify ok failed: {}",
        String::from_utf8_lossy(&verify_ok.stderr)
    );
    let verify_ok_json: Value = serde_json::from_slice(&verify_ok.stdout).expect("verify ok JSON");
    assert_eq!(verify_ok_json["verified"], true);
    assert_eq!(verify_ok_json["checked_commits"], 2);
    assert!(verify_ok_json["issues"].as_array().unwrap().is_empty());

    // 9. Tamper with stored content object -> verify must fail!
    let hex = rev2_content_hash.strip_prefix("sha256:").unwrap();
    let obj_path = store.join("objects").join(format!("{hex}.json"));
    let original_obj = std::fs::read_to_string(&obj_path).expect("read object");
    let tampered = original_obj.replace("$59/mo", "$999/mo");
    assert_ne!(tampered, original_obj);
    std::fs::write(&obj_path, tampered).expect("write tampered object");

    let verify_bad = Command::new(bin)
        .args([
            "ledger",
            "verify",
            "acme-pricing",
            "--store",
            store.to_str().unwrap(),
        ])
        .output()
        .expect("run ledger verify tampered");
    assert!(
        !verify_bad.status.success(),
        "verify MUST fail on tampered snapshot"
    );
    let verify_bad_json: Value =
        serde_json::from_slice(&verify_bad.stdout).expect("verify bad JSON");
    assert_eq!(verify_bad_json["verified"], false);
    assert!(
        !verify_bad_json["issues"].as_array().unwrap().is_empty(),
        "expected verification issues: {verify_bad_json}"
    );

    let _ = std::fs::remove_dir_all(&store);
}

#[test]
fn adaptive_self_healing_preserves_continuity_when_selector_breaks() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let store = temp_store_dir("adaptive");

    let html_v1 = r#"<!doctype html>
<html>
<head><title>Pricing Page</title></head>
<body>
  <header><nav><a href="/">Home</a></nav></header>
  <main id="content">
    <section class="hero"><h1>Cloud Plans</h1></section>
    <div id="pricing-card" class="pricing-box-v1" data-section="plans">
      <h2>Pro Tier</h2>
      <p>Pro tier costs $39/month with 100GB storage and priority support.</p>
    </div>
    <footer><p>Acme Inc.</p></footer>
  </main>
</body>
</html>"#;

    // Layout refactor: `.pricing-box-v1` is gone (renamed to `.plan-card-v2` and id changed),
    // while semantic content updates ($39/month -> $49/month).
    let html_v2_refactored = r#"<!doctype html>
<html>
<head><title>Pricing Page</title></head>
<body>
  <header><nav><a href="/">Home</a></nav></header>
  <main id="content">
    <section class="hero"><h1>Cloud Plans</h1></section>
    <div id="tier-panel-new" class="plan-card-v2" data-section="plans">
      <h2>Pro Tier</h2>
      <p>Pro tier costs $49/month with 250GB storage and priority support.</p>
    </div>
    <footer><p>Acme Inc.</p></footer>
  </main>
</body>
</html>"#;

    let server = MutableHtmlServer::start(html_v1);

    let watch_out = Command::new(bin)
        .args([
            "ledger",
            "watch",
            &server.url,
            "--selector",
            "div.pricing-box-v1",
            "--name",
            "pro-tier",
            "--store",
            store.to_str().unwrap(),
        ])
        .output()
        .expect("watch with selector");
    assert!(watch_out.status.success());

    // Initial sync: CSS selector matches normally and saves adaptive ElementDict fingerprint.
    let sync1 = Command::new(bin)
        .args([
            "ledger",
            "sync",
            "--target",
            "pro-tier",
            "--store",
            store.to_str().unwrap(),
            "--direct",
        ])
        .output()
        .expect("sync1");
    assert!(
        sync1.status.success(),
        "sync1 failed: {}",
        String::from_utf8_lossy(&sync1.stderr)
    );
    let sync1_json: Value = serde_json::from_slice(&sync1.stdout).expect("sync1 JSON");
    assert_eq!(sync1_json["results"][0]["selector_status"], "matched");
    assert_eq!(sync1_json["results"][0]["healed"], false);
    assert_eq!(sync1_json["results"][0]["rev"], 1);

    // Refactor DOM so `.pricing-box-v1` breaks -> adaptive self-healing relocates it!
    server.set_html(html_v2_refactored);
    let sync2 = Command::new(bin)
        .args([
            "ledger",
            "sync",
            "--target",
            "pro-tier",
            "--store",
            store.to_str().unwrap(),
            "--direct",
        ])
        .output()
        .expect("sync2 healed");
    assert!(
        sync2.status.success(),
        "sync2 failed: {}",
        String::from_utf8_lossy(&sync2.stderr)
    );
    let sync2_json: Value = serde_json::from_slice(&sync2.stdout).expect("sync2 JSON");
    assert_eq!(sync2_json["results"][0]["selector_status"], "healed");
    assert_eq!(sync2_json["results"][0]["healed"], true);
    assert_eq!(sync2_json["results"][0]["committed"], true);
    assert_eq!(sync2_json["results"][0]["rev"], 2);

    // Diff captures the price change across the self-healed revision boundary.
    let diff_out = Command::new(bin)
        .args([
            "ledger",
            "diff",
            "pro-tier",
            "--md",
            "--store",
            store.to_str().unwrap(),
        ])
        .output()
        .expect("diff healed");
    assert!(diff_out.status.success());
    let diff_md = String::from_utf8_lossy(&diff_out.stdout);
    assert!(diff_md.contains("selector: healed"), "diff_md={diff_md}");
    assert!(diff_md.contains("$49/month"), "diff_md={diff_md}");

    // Chain still verifies cleanly.
    let verify_out = Command::new(bin)
        .args([
            "ledger",
            "verify",
            "pro-tier",
            "--store",
            store.to_str().unwrap(),
        ])
        .output()
        .expect("verify healed");
    assert!(verify_out.status.success());

    let _ = std::fs::remove_dir_all(&store);
}

#[test]
fn ledger_help_json_and_skills_compact_under_1024_bytes() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");

    let help_out = Command::new(bin)
        .args(["ledger", "--help-json"])
        .output()
        .expect("ledger --help-json");
    assert!(
        help_out.status.success(),
        "ledger --help-json failed: {}",
        String::from_utf8_lossy(&help_out.stderr)
    );
    let doc: Value = serde_json::from_slice(&help_out.stdout).expect("valid help JSON");
    assert_eq!(doc["schema_version"], 1);
    assert_eq!(doc["command"]["name"], "ledger");
    assert_eq!(doc["command"]["group"], "crawl_and_research");
    let subs: Vec<&str> = doc["command"]["subcommands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for expected in ["watch", "sync", "diff", "log", "verify"] {
        assert!(
            subs.contains(&expected),
            "missing ledger subcommand {expected} in {subs:?}"
        );
    }

    let compact_out = Command::new(bin)
        .args(["skills", "get", "--compact"])
        .output()
        .expect("skills get --compact");
    assert!(compact_out.status.success());
    assert!(
        compact_out.stdout.len() < 1024,
        "skills get --compact must stay under 1,024 bytes, got {}",
        compact_out.stdout.len()
    );
}
