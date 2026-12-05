//! A Chrome that never opens its CDP port must say why. Kept in its own test
//! binary: launching creates private temp directories, and the lib tests
//! snapshot that directory for the same process id.
#![cfg(unix)]

use rustscrapling_browser::{BrowserClient, BrowserError, LaunchOptions};
use std::os::unix::fs::PermissionsExt;

#[tokio::test]
async fn a_chrome_that_dies_reports_its_stderr() {
    let dir = std::env::temp_dir().join(format!(
        "rustscrapling-fake-chrome-io-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let fake = dir.join("chrome");
    std::fs::write(
        &fake,
        "#!/bin/sh\necho 'FATAL: error while loading shared libraries: libnss3.so' >&2\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();
    let error = match BrowserClient::launch(LaunchOptions::new(&fake)).await {
        Ok(_) => panic!("a Chrome that exits must not launch"),
        Err(error) => error,
    };
    let _ = std::fs::remove_dir_all(&dir);
    let BrowserError::Io(message) = error else {
        panic!("expected Io, got {error:?}");
    };
    assert!(
        message.contains("Chrome exited before opening a CDP port"),
        "{message}"
    );
    assert!(
        message.contains("FATAL: error while loading shared libraries: libnss3.so"),
        "{message}"
    );
}

#[tokio::test]
async fn a_chrome_that_dies_from_sandbox_refusal_reports_sandbox_unavailable() {
    let dir = std::env::temp_dir().join(format!(
        "rustscrapling-fake-chrome-sandbox-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let fake = dir.join("chrome");
    std::fs::write(
        &fake,
        "#!/bin/sh\necho 'FATAL: No usable sandbox!' >&2\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();
    let error = match BrowserClient::launch(LaunchOptions::new(&fake)).await {
        Ok(_) => panic!("a Chrome that exits must not launch"),
        Err(error) => error,
    };
    let _ = std::fs::remove_dir_all(&dir);
    let BrowserError::SandboxUnavailable(message) = error else {
        panic!("expected SandboxUnavailable, got {error:?}");
    };
    assert!(
        message.contains("Chrome exited before opening a CDP port"),
        "{message}"
    );
    assert!(message.contains("FATAL: No usable sandbox!"), "{message}");
}
