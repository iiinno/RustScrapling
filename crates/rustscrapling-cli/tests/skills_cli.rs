//! End-to-end CLI tests for binary-bundled research Skills (#387):
//! - `rscr skills list [--json]`
//! - `rscr skills get [name] [--compact]` (including backward compat + <1,024 B budget)
//! - `rscr skills install [--dir <path>] [--name <skill>] [--force] [--json]`
//! - `rscr skills diff [--dir <path>] [--name <skill>] [--json]`

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "rscr-skills-cli-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn skills_list_and_get_progressive_disclosure_work() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");

    let list_json = Command::new(bin)
        .args(["skills", "list", "--json"])
        .output()
        .expect("run skills list --json");
    assert!(
        list_json.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&list_json.stderr)
    );
    let doc: Value = serde_json::from_slice(&list_json.stdout).expect("valid JSON");
    assert_eq!(doc["schema_version"], 1);
    assert_eq!(doc["default_skill"], "core");
    let embedded = doc["embedded_asset_bytes"]
        .as_u64()
        .expect("embedded bytes");
    assert!(
        embedded < 16 * 1024,
        "embedded_asset_bytes should be < 16 KB, got {embedded}"
    );
    let skills = doc["skills"].as_array().expect("skills array");
    let names: Vec<&str> = skills.iter().filter_map(|s| s["name"].as_str()).collect();
    assert_eq!(names, vec!["core", "research", "memory", "sources"]);
    for s in skills {
        assert_eq!(s["sha256"].as_str().unwrap().len(), 64);
        assert!(s["bytes"].as_u64().unwrap() > 0);
        assert!(!s["summary"].as_str().unwrap().is_empty());
        assert_eq!(s["version"], env!("CARGO_PKG_VERSION"));
    }

    // Human-readable list
    let list_txt = Command::new(bin)
        .args(["skills", "list"])
        .output()
        .expect("run skills list");
    assert!(list_txt.status.success());
    let txt = String::from_utf8_lossy(&list_txt.stdout);
    assert!(txt.contains("core"));
    assert!(txt.contains("research"));
    assert!(txt.contains("memory"));
    assert!(txt.contains("sources"));

    // Compact core skill stays strictly under 1,024 bytes.
    let compact = Command::new(bin)
        .args(["skills", "get", "--compact"])
        .output()
        .expect("run skills get --compact");
    assert!(compact.status.success());
    assert!(
        compact.stdout.len() < 1024,
        "skills get --compact must be < 1024 B, got {} B",
        compact.stdout.len()
    );

    // Topic disclosure by name
    for topic in ["research", "memory", "sources"] {
        let out = Command::new(bin)
            .args(["skills", "get", topic])
            .output()
            .expect("run skills get <topic>");
        assert!(out.status.success());
        let body = String::from_utf8_lossy(&out.stdout);
        assert!(body.contains(&format!("name: {topic}")));
    }

    // Unknown skill returns clean error
    let unknown = Command::new(bin)
        .args(["skills", "get", "no-such-skill"])
        .output()
        .expect("run skills get unknown");
    assert!(!unknown.status.success());
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("unknown bundled skill"));
}

#[test]
fn skills_install_and_diff_preserve_user_edits_until_force() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let dir = temp_dir("install-diff");
    let dir_str = dir.to_str().unwrap();

    // 1. Diff on empty directory -> all missing
    let diff_missing = Command::new(bin)
        .args(["skills", "diff", "--dir", dir_str, "--json"])
        .output()
        .expect("skills diff missing");
    assert!(diff_missing.status.success());
    let missing_doc: Value = serde_json::from_slice(&diff_missing.stdout).unwrap();
    assert_eq!(missing_doc["summary"]["missing"], 4);
    assert_eq!(missing_doc["summary"]["identical"], 0);
    assert_eq!(missing_doc["summary"]["modified"], 0);

    // 2. Fresh install -> all installed
    let inst1 = Command::new(bin)
        .args(["skills", "install", "--dir", dir_str, "--json"])
        .output()
        .expect("skills install fresh");
    assert!(inst1.status.success());
    let inst1_doc: Value = serde_json::from_slice(&inst1.stdout).unwrap();
    assert_eq!(inst1_doc["summary"]["installed"], 4);
    assert_eq!(inst1_doc["summary"]["unchanged"], 0);
    assert_eq!(inst1_doc["summary"]["skipped_modified"], 0);

    // 3. Re-install -> all unchanged
    let inst2 = Command::new(bin)
        .args(["skills", "install", "--dir", dir_str, "--json"])
        .output()
        .expect("skills install idempotent");
    assert!(inst2.status.success());
    let inst2_doc: Value = serde_json::from_slice(&inst2.stdout).unwrap();
    assert_eq!(inst2_doc["summary"]["installed"], 0);
    assert_eq!(inst2_doc["summary"]["unchanged"], 4);
    assert_eq!(inst2_doc["summary"]["skipped_modified"], 0);

    // 4. Diff after install -> all identical
    let diff_ident = Command::new(bin)
        .args(["skills", "diff", "--dir", dir_str, "--json"])
        .output()
        .expect("skills diff identical");
    assert!(diff_ident.status.success());
    let ident_doc: Value = serde_json::from_slice(&diff_ident.stdout).unwrap();
    assert_eq!(ident_doc["summary"]["identical"], 4);

    // 5. Modify `sources/SKILL.md` locally
    let sources_file = dir.join("sources").join("SKILL.md");
    let custom = format!(
        "{}\n## Custom Team Rule\nAlways check internal mirror first.\n",
        std::fs::read_to_string(&sources_file).unwrap()
    );
    std::fs::write(&sources_file, &custom).unwrap();

    // 6. Install without --force -> preserves user edit as `skipped_modified`
    let inst3 = Command::new(bin)
        .args(["skills", "install", "--dir", dir_str, "--json"])
        .output()
        .expect("skills install preserve");
    assert!(inst3.status.success());
    let inst3_doc: Value = serde_json::from_slice(&inst3.stdout).unwrap();
    assert_eq!(inst3_doc["summary"]["unchanged"], 3);
    assert_eq!(inst3_doc["summary"]["skipped_modified"], 1);
    assert_eq!(std::fs::read_to_string(&sources_file).unwrap(), custom);

    // 7. Diff reports `modified` with unified diff lines
    let diff_mod = Command::new(bin)
        .args([
            "skills", "diff", "--dir", dir_str, "--name", "sources", "--json",
        ])
        .output()
        .expect("skills diff modified");
    assert!(diff_mod.status.success());
    let mod_doc: Value = serde_json::from_slice(&diff_mod.stdout).unwrap();
    assert_eq!(mod_doc["summary"]["modified"], 1);
    let item = &mod_doc["results"][0];
    assert_eq!(item["status"], "modified");
    assert!(item["added_lines"].as_u64().unwrap() >= 2);
    let diff_text = item["diff"].as_str().unwrap();
    assert!(diff_text.contains("+## Custom Team Rule"));

    // 8. Install with --force overwrites the modified skill
    let inst_force = Command::new(bin)
        .args([
            "skills", "install", "--dir", dir_str, "--name", "sources", "--force", "--json",
        ])
        .output()
        .expect("skills install --force");
    assert!(inst_force.status.success());
    let force_doc: Value = serde_json::from_slice(&inst_force.stdout).unwrap();
    assert_eq!(force_doc["summary"]["installed"], 1);
    assert_eq!(force_doc["results"][0]["overwritten"], true);

    // 9. Diff is back to identical
    let diff_after = Command::new(bin)
        .args([
            "skills", "diff", "--dir", dir_str, "--name", "sources", "--json",
        ])
        .output()
        .expect("skills diff after force");
    assert!(diff_after.status.success());
    let after_doc: Value = serde_json::from_slice(&diff_after.stdout).unwrap();
    assert_eq!(after_doc["summary"]["identical"], 1);

    let _ = std::fs::remove_dir_all(&dir);
}
