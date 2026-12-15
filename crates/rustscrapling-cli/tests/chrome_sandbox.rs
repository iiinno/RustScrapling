//! Issue #148: Chrome sandbox failure classification, opt-in flag, and
//! `doctor` / `install --check` diagnostics.

use std::process::Command;

use serde_json::Value;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
}

#[test]
fn doctor_and_install_check_report_chrome_sandbox_diagnostics() {
    let doctor = bin()
        .arg("doctor")
        .env_remove("RUSTSCRAPLING_CHROME_NO_SANDBOX")
        .output()
        .expect("run rustscrapling doctor");
    assert!(
        doctor.status.success(),
        "doctor stderr: {}",
        String::from_utf8_lossy(&doctor.stderr)
    );
    let doc: Value = serde_json::from_slice(&doctor.stdout).expect("doctor JSON");
    assert_eq!(doc["schema_version"], 1);
    assert!(doc["chrome_sandbox"]["usable"].is_boolean());
    assert!(doc["chrome_sandbox"]["running_as_root"].is_boolean());
    assert_eq!(doc["chrome_no_sandbox_env"], false);
    assert!(doc.get("warnings").is_none());

    let check = bin()
        .args(["install", "--check"])
        .env("RUSTSCRAPLING_CHROME_NO_SANDBOX", "1")
        .output()
        .expect("run rustscrapling install --check");
    assert!(
        check.status.success(),
        "install --check stderr: {}",
        String::from_utf8_lossy(&check.stderr)
    );
    let chk: Value = serde_json::from_slice(&check.stdout).expect("install --check JSON");
    assert_eq!(chk["status"], "check");
    assert!(chk["chrome_sandbox"]["usable"].is_boolean());
    assert_eq!(chk["chrome_no_sandbox_env"], true);
    assert_eq!(
        chk["warnings"],
        serde_json::json!(["chrome_sandbox_disabled"])
    );
}

#[cfg(unix)]
#[test]
fn fake_chrome_sandbox_stderr_maps_to_browser_sandbox_unavailable() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!(
        "rs-sandbox-cli-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let fake_chrome = dir.join("fake-chrome");
    std::fs::write(
        &fake_chrome,
        "#!/bin/sh\necho 'ERROR:zygote_host_impl_linux.cc(100)] Running as root without --no-sandbox is not supported.' >&2\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake_chrome, std::fs::Permissions::from_mode(0o755)).unwrap();

    let output = bin()
        .args([
            "auto",
            "--tier",
            "browser",
            "http://127.0.0.1:9/",
            "--chrome-path",
            fake_chrome.to_str().unwrap(),
            "--timeout",
            "10",
        ])
        .env_remove("RUSTSCRAPLING_CHROME_NO_SANDBOX")
        .output()
        .expect("run rustscrapling fetch with fake chrome");

    let _ = std::fs::remove_dir_all(&dir);

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    let parsed: Value = serde_json::from_str(stderr.trim())
        .unwrap_or_else(|e| panic!("expected JSON error on stderr, got {stderr:?}: {e}"));
    assert_eq!(parsed["error"]["kind"], "browser_sandbox_unavailable");
    let hint = parsed["error"]["hint"].as_str().unwrap_or_default();
    assert!(hint.contains("--chrome-no-sandbox"), "hint: {hint}");
    assert!(
        hint.contains("RUSTSCRAPLING_CHROME_NO_SANDBOX=1"),
        "hint: {hint}"
    );
}
