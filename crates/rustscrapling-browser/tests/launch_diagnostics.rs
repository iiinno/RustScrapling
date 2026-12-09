//! A Chrome that never opens its CDP port must say why. Kept in its own test
//! binary: launching creates private temp directories, and the lib tests
//! snapshot that directory for the same process id.
#![cfg(unix)]

use rustscrapling_browser::{BrowserClient, BrowserError, LaunchOptions};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Write an executable fake-chrome script via a short-lived child shell so the
/// test process never holds a writable file descriptor on the script inode.
/// Otherwise a concurrent test thread's `fork()` can inherit that write fd and
/// trigger `ETXTBSY` (`Text file busy`) when `execve()` runs.
fn write_fake_chrome(label: &str, script: &str) -> (TempDirGuard, PathBuf) {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "rustscrapling-fake-chrome-{label}-{}-{seq}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let fake = dir.join("chrome");
    let status = Command::new("/bin/sh")
        .args([
            "-c",
            "printf '%s' \"$2\" > \"$1\" && chmod 700 \"$1\"",
            "--",
        ])
        .arg(&fake)
        .arg(script)
        .status()
        .expect("spawn /bin/sh to write fake chrome");
    assert!(status.success(), "failed to write fake chrome: {status}");
    (TempDirGuard(dir), fake)
}

#[tokio::test]
async fn a_chrome_that_dies_reports_its_stderr() {
    let (_guard, fake) = write_fake_chrome(
        "io",
        "#!/bin/sh\necho 'FATAL: error while loading shared libraries: libnss3.so' >&2\nexit 1\n",
    );
    let error = match BrowserClient::launch(LaunchOptions::new(&fake)).await {
        Ok(_) => panic!("a Chrome that exits must not launch"),
        Err(error) => error,
    };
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
    let (_guard, fake) = write_fake_chrome(
        "sandbox",
        "#!/bin/sh\necho 'FATAL: No usable sandbox!' >&2\nexit 1\n",
    );
    let error = match BrowserClient::launch(LaunchOptions::new(&fake)).await {
        Ok(_) => panic!("a Chrome that exits must not launch"),
        Err(error) => error,
    };
    let BrowserError::SandboxUnavailable(message) = error else {
        panic!("expected SandboxUnavailable, got {error:?}");
    };
    assert!(
        message.contains("Chrome exited before opening a CDP port"),
        "{message}"
    );
    assert!(message.contains("FATAL: No usable sandbox!"), "{message}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_launches_never_collide_on_profile_temp_dir() {
    let (_guard, fake) = write_fake_chrome(
        "concurrent",
        "#!/bin/sh\necho 'FATAL: synthetic startup failure' >&2\nexit 1\n",
    );
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..16 {
        let fake = fake.clone();
        set.spawn(async move { BrowserClient::launch(LaunchOptions::new(&fake)).await });
    }
    while let Some(joined) = set.join_next().await {
        let error = match joined.expect("task panicked") {
            Ok(_) => panic!("a Chrome that exits must not launch"),
            Err(error) => error,
        };
        let BrowserError::Io(message) = error else {
            panic!("expected Io, got {error:?}");
        };
        assert!(
            message.contains("Chrome exited before opening a CDP port"),
            "{message}"
        );
        assert!(
            message.contains("FATAL: synthetic startup failure"),
            "{message}"
        );
    }
}
