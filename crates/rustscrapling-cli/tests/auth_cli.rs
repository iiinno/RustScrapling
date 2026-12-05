use serde_json::Value;
use std::path::PathBuf;
use std::process::Command;

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rustscrapling"))
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rustscrapling-auth-cli-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[test]
fn auth_cli_lifecycle_and_non_cdp_login_dry_run() {
    let root = scratch("lifecycle");

    // 1. `auth login google --dry-run` plans an interactive Chrome launch with NO CDP.
    let login = Command::new(bin())
        .env("RUSTSCRAPLING_AUTH_DIR", &root)
        .env_remove("RUSTSCRAPLING_AUTH_ENABLED")
        .args(["auth", "login", "google", "--dry-run"])
        .output()
        .expect("run auth login --dry-run");
    assert!(
        login.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&login.stderr)
    );
    let login_json: Value = serde_json::from_slice(&login.stdout).unwrap();
    assert_eq!(login_json["cdp_enabled"], false);
    assert_eq!(login_json["daemon_auth_enabled"], false);
    assert_eq!(login_json["provider"], "google");
    let args = login_json["args"].as_array().unwrap();
    assert!(args.iter().all(|a| {
        let s = a.as_str().unwrap();
        !s.contains("remote-debugging") && !s.contains("headless") && !s.contains("automation")
    }));

    // 2. Refuses `--password-store=basic` without `--allow-plain-store`.
    let bad_store = Command::new(bin())
        .env("RUSTSCRAPLING_AUTH_DIR", &root)
        .args([
            "auth",
            "login",
            "google",
            "--password-store",
            "basic",
            "--dry-run",
        ])
        .output()
        .expect("run bad password store");
    assert!(!bad_store.status.success());
    assert!(String::from_utf8_lossy(&bad_store.stderr).contains("auth_store"));

    // 3. `auth add notion.so --via google --account alice@example.com`
    let add = Command::new(bin())
        .env("RUSTSCRAPLING_AUTH_DIR", &root)
        .args([
            "auth",
            "add",
            "notion.so",
            "--via",
            "google",
            "--account",
            "alice@example.com",
        ])
        .output()
        .expect("run auth add");
    assert!(
        add.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&add.stderr)
    );
    let add_json: Value = serde_json::from_slice(&add.stdout).unwrap();
    assert_eq!(add_json["grant"]["domain"], "notion.so");
    assert_eq!(add_json["grant"]["provider"], "google");
    assert_eq!(add_json["grant"]["account"], "alice@example.com");

    // 4. `auth list` and `auth status` report metadata without cookie values.
    let list = Command::new(bin())
        .env("RUSTSCRAPLING_AUTH_DIR", &root)
        .args(["auth", "list"])
        .output()
        .expect("run auth list");
    assert!(list.status.success());
    let list_json: Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(list_json["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(list_json["grants"].as_array().unwrap().len(), 1);

    let status = Command::new(bin())
        .env("RUSTSCRAPLING_AUTH_DIR", &root)
        .args(["auth", "status", "notion.so"])
        .output()
        .expect("run auth status");
    assert!(status.status.success());
    let status_out = String::from_utf8_lossy(&status.stdout);
    assert!(status_out.contains("notion.so"));
    assert!(!status_out.contains("cookie_value"));

    // 5. `auth remove` and `auth logout` clean up grants and profile dir.
    let rm = Command::new(bin())
        .env("RUSTSCRAPLING_AUTH_DIR", &root)
        .args(["auth", "remove", "notion.so"])
        .output()
        .expect("run auth remove");
    assert!(rm.status.success());
    let rm_json: Value = serde_json::from_slice(&rm.stdout).unwrap();
    assert_eq!(rm_json["removed"], true);

    let logout = Command::new(bin())
        .env("RUSTSCRAPLING_AUTH_DIR", &root)
        .args(["auth", "logout"])
        .output()
        .expect("run auth logout");
    assert!(logout.status.success());
    let logout_json: Value = serde_json::from_slice(&logout.stdout).unwrap();
    assert_eq!(logout_json["removed_profile"], true);
    assert!(!root.join("default").exists());

    let _ = std::fs::remove_dir_all(&root);
}
