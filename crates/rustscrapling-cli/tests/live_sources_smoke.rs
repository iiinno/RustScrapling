//! Live upstream smoke tests for `sources_*` adapters (Issue #350).
//!
//! All tests are marked `#[ignore]` so offline CI is unaffected. Run on demand
//! against real upstream endpoints with:
//!
//! ```text
//! cargo test -p rustscrapling-cli --test live_sources_smoke -- --ignored --nocapture
//! ```

use std::process::{Command, Output};

use serde_json::Value;

fn rscr_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
}

fn assert_json_ok(out: &Output, label: &str) -> Value {
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "{label} failed (status={:?})\nstdout: {stdout}\nstderr: {stderr}",
        out.status.code()
    );
    serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("{label} returned invalid JSON: {e}\nstdout: {stdout}"))
}

#[test]
#[ignore = "live network smoke test against X public mirrors"]
fn live_smoke_x_read_public_status() {
    let out = rscr_bin()
        .args([
            "x",
            "read",
            "https://x.com/rustlang/status/1847000000000000000",
            "--timeout",
            "20",
        ])
        .output()
        .expect("spawn rustscrapling x read");
    // Accept either a valid schema_version=1 post payload or a structured schema_version=1 error
    // (e.g. if the sample status ID is unavailable), ensuring no panic or malformed output.
    let raw = if out.status.success() {
        String::from_utf8_lossy(&out.stdout).into_owned()
    } else {
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let doc: Value = serde_json::from_str(&raw)
        .unwrap_or_else(|e| panic!("x read emitted non-JSON output: {e}\nraw: {raw}"));
    assert_eq!(doc["schema_version"], 1);
}

#[test]
#[ignore = "live network smoke test against Reddit public RSS/Redlib ladder"]
fn live_smoke_reddit_subreddit_rust() {
    let out = rscr_bin()
        .args([
            "reddit",
            "subreddit",
            "rust",
            "--limit",
            "3",
            "--no-cache",
            "--timeout",
            "20",
        ])
        .output()
        .expect("spawn rustscrapling reddit subreddit");
    let doc = assert_json_ok(&out, "reddit subreddit rust");
    assert_eq!(doc["schema_version"], 1);
    assert!(
        doc["posts"].as_array().is_some_and(|a| !a.is_empty()),
        "expected non-empty Reddit posts: {doc}"
    );
}

#[test]
#[ignore = "live network smoke test against Bluesky public AppView"]
fn live_smoke_social_bluesky_search() {
    let out = rscr_bin()
        .args([
            "social",
            "bluesky",
            "search",
            "rustlang",
            "--limit",
            "3",
            "--timeout",
            "20",
        ])
        .output()
        .expect("spawn rustscrapling social bluesky search");
    let doc = assert_json_ok(&out, "social bluesky search");
    assert_eq!(doc["platform"], "bluesky");
    assert!(
        doc["count"].as_u64().unwrap_or(0) > 0,
        "expected items: {doc}"
    );
}

#[test]
#[ignore = "live network smoke test against Zenn public RSS"]
fn live_smoke_social_zenn_topic() {
    let out = rscr_bin()
        .args([
            "social",
            "zenn",
            "--topic",
            "rust",
            "--limit",
            "3",
            "--timeout",
            "20",
        ])
        .output()
        .expect("spawn rustscrapling social zenn");
    let doc = assert_json_ok(&out, "social zenn --topic rust");
    assert_eq!(doc["platform"], "zenn");
    assert!(
        doc["count"].as_u64().unwrap_or(0) > 0,
        "expected items: {doc}"
    );
}

#[test]
#[ignore = "live network smoke test against Hatena Bookmark JSONLite API"]
fn live_smoke_social_hatena_entry() {
    let out = rscr_bin()
        .args([
            "social",
            "hatena",
            "https://www.rust-lang.org/",
            "--limit",
            "3",
            "--timeout",
            "20",
        ])
        .output()
        .expect("spawn rustscrapling social hatena");
    let doc = assert_json_ok(&out, "social hatena");
    assert_eq!(doc["platform"], "hatena");
    assert!(
        doc["count"].as_u64().unwrap_or(0) > 0,
        "expected items: {doc}"
    );
}

#[test]
#[ignore = "live network smoke test against SEC EDGAR public API"]
fn live_smoke_official_edgar_aapl() {
    let out = rscr_bin()
        .args([
            "official",
            "edgar",
            "AAPL",
            "--limit",
            "3",
            "--timeout",
            "20",
        ])
        .output()
        .expect("spawn rustscrapling official edgar");
    let doc = assert_json_ok(&out, "official edgar AAPL");
    assert_eq!(doc["official"]["source"], "sec_edgar");
    assert!(
        doc["official"]["record_count"].as_u64().unwrap_or(0) > 0,
        "expected SEC filings: {doc}"
    );
}

#[test]
#[ignore = "live network smoke test against World Bank Open Data v2 API"]
fn live_smoke_official_worldbank_gdp() {
    let out = rscr_bin()
        .args([
            "official",
            "worldbank",
            "NY.GDP.MKTP.CD",
            "--country",
            "JPN",
            "--date",
            "2020:2024",
            "--timeout",
            "20",
        ])
        .output()
        .expect("spawn rustscrapling official worldbank");
    let doc = assert_json_ok(&out, "official worldbank GDP");
    assert_eq!(doc["official"]["source"], "world_bank");
    assert!(
        doc["official"]["record_count"].as_u64().unwrap_or(0) > 0,
        "expected GDP observations: {doc}"
    );
}

#[test]
#[ignore = "live network smoke test against Japan e-Gov Law API v2"]
fn live_smoke_official_egov_search() {
    let out = rscr_bin()
        .args([
            "official",
            "egov",
            "--search",
            "個人情報保護",
            "--limit",
            "3",
            "--timeout",
            "20",
        ])
        .output()
        .expect("spawn rustscrapling official egov");
    let doc = assert_json_ok(&out, "official egov search");
    assert_eq!(doc["official"]["source"], "egov_law");
    assert!(
        doc["official"]["record_count"].as_u64().unwrap_or(0) > 0,
        "expected e-Gov laws: {doc}"
    );
}

#[test]
#[ignore = "live network smoke test against public YouTube media transcript"]
fn live_smoke_media_youtube() {
    let out = rscr_bin()
        .args([
            "media",
            "https://www.youtube.com/watch?v=jNQXAC9IVRw",
            "--lang",
            "en",
            "--prefer-auto",
            "--allow-empty",
            "--timeout",
            "20",
        ])
        .output()
        .expect("spawn rustscrapling media");
    let doc = assert_json_ok(&out, "media youtube");
    assert_eq!(doc["schema_version"], 1);
    assert_eq!(doc["media"]["video_id"], "jNQXAC9IVRw");
}
