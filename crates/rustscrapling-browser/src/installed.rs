//! Location of browsers installed by `rustscrapling install` (Plan C-05).
//!
//! The installer writes `<browsers_dir>/current.json` for Chrome and
//! `<browsers_dir>/obscura.json` for Obscura; every component that looks for a
//! browser (CLI fetch tiers, daemon, MCP, shell) consults them after explicit
//! configuration and before system-wide installations.

use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Record file of the active Chrome installation.
pub const CHROME_RECORD: &str = "current.json";
/// Record file of the active Obscura installation.
pub const OBSCURA_RECORD: &str = "obscura.json";

/// Record of the active installation (`current.json`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstallRecord {
    pub product: String,
    pub version: String,
    pub platform: String,
    pub url: String,
    pub sha256: String,
    /// How the checksum was established: `pinned`, `user` or `unpinned`.
    pub checksum_source: String,
    pub directory: PathBuf,
    pub executable: PathBuf,
}

/// `RUSTSCRAPLING_BROWSERS_PATH`, else the per-user data directory.
pub fn browsers_dir() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("RUSTSCRAPLING_BROWSERS_PATH").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(path));
    }
    let home = || {
        std::env::var_os("HOME")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
    };
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        home().map(|h| h.join("Library").join("Application Support"))
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .or_else(|| home().map(|h| h.join(".local").join("share")))
    }?;
    Some(base.join("rustscrapling").join("browsers"))
}

pub fn read_record(dir: &Path) -> Option<InstallRecord> {
    read_named_record(dir, CHROME_RECORD)
}

/// The record `file` ([`CHROME_RECORD`] or [`OBSCURA_RECORD`]) under `dir`.
pub fn read_named_record(dir: &Path, file: &str) -> Option<InstallRecord> {
    let text = std::fs::read_to_string(dir.join(file)).ok()?;
    serde_json::from_str(&text).ok()
}

/// Executable of the active Chrome installation, when it still exists.
pub fn installed_chrome() -> Option<PathBuf> {
    installed(&browsers_dir()?, CHROME_RECORD)
}

fn installed(dir: &Path, file: &str) -> Option<PathBuf> {
    let record = read_named_record(dir, file)?;
    record.executable.is_file().then_some(record.executable)
}

/// The Obscura used when no option names a browser: the file named by
/// `RUSTSCRAPLING_OBSCURA_PATH`, else the one `rustscrapling install obscura`
/// recorded, else `obscura` on `PATH`.
pub fn obscura_executable() -> Option<PathBuf> {
    find_obscura(
        std::env::var_os("RUSTSCRAPLING_OBSCURA_PATH"),
        browsers_dir(),
        std::env::var_os("PATH"),
    )
}

fn find_obscura(
    configured: Option<OsString>,
    browsers: Option<PathBuf>,
    search_path: Option<OsString>,
) -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "obscura.exe"
    } else {
        "obscura"
    };
    configured
        .map(PathBuf::from)
        .filter(|path| path.is_file())
        .or_else(|| installed(&browsers?, OBSCURA_RECORD))
        .or_else(|| {
            std::env::split_paths(&search_path?)
                .map(|dir| dir.join(name))
                .find(|path| path.is_file())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn obscura_is_found_in_env_then_installation_then_path() {
        let root = std::env::temp_dir().join(format!("rs-find-obscura-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let on_path = root.join("bin");
        let browsers = root.join("browsers");
        std::fs::create_dir_all(&on_path).unwrap();
        std::fs::create_dir_all(&browsers).unwrap();
        let name = if cfg!(windows) {
            "obscura.exe"
        } else {
            "obscura"
        };
        let configured = root.join("configured");
        let recorded = browsers.join("recorded");
        let listed = on_path.join(name);
        for file in [&configured, &recorded, &listed] {
            std::fs::write(file, b"x").unwrap();
        }
        let find = |configured: Option<&Path>| {
            find_obscura(
                configured.map(|p| p.as_os_str().to_owned()),
                Some(browsers.clone()),
                Some(on_path.as_os_str().to_owned()),
            )
        };
        assert_eq!(find(None), Some(listed.clone()), "nothing installed yet");

        let record = InstallRecord {
            product: "obscura".into(),
            version: "0".into(),
            platform: "test".into(),
            url: String::new(),
            sha256: String::new(),
            checksum_source: "pinned".into(),
            directory: browsers.clone(),
            executable: recorded.clone(),
        };
        std::fs::write(
            browsers.join(OBSCURA_RECORD),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        assert_eq!(find(None), Some(recorded.clone()));
        assert_eq!(find(Some(&configured)), Some(configured.clone()));
        // A variable naming no file does not hide an installed browser.
        assert_eq!(find(Some(&root.join("missing"))), Some(recorded.clone()));
        // A record whose executable was deleted falls through to `PATH`.
        std::fs::remove_file(&recorded).unwrap();
        assert_eq!(find(None), Some(listed.clone()));
        std::fs::remove_file(&listed).unwrap();
        assert_eq!(find(None), None);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
