//! Throttled self-update for `rustscrapling` with `SHA256SUMS` verification,
//! atomic binary replacement, post-update `--version` self-check, automatic
//! rollback, and zero-network opt-out guarantees (Issue #379).
//!
//! Never touches daemon state, cache, `brain`, or `ledger` directories, and
//! never kills a running daemon (emits a stderr notice instead).

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::json;

use super::obscura::extract_tar_gz_file;
use super::{
    extract_file, fail, fetch, fetch_to_file, io_failure, verify_digest_and_size, Failure,
    MAX_ARCHIVE_BYTES,
};

const DEFAULT_RELEASE_BASE: &str = "https://github.com/iiinno/RustScrapling/releases";
/// Default throttle interval between update checks (24 hours).
pub(crate) const DEFAULT_UPDATE_INTERVAL_SECS: u64 = 24 * 60 * 60;
const MAX_SUMS_BYTES: usize = 1024 * 1024;
const MAX_UPDATE_EXTRACTED_BYTES: u64 = 512 * 1024 * 1024;

pub(crate) fn is_truthy(val: &str) -> bool {
    matches!(
        val.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

pub(crate) fn is_falsy(val: &str) -> bool {
    matches!(
        val.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

/// Opt-out flags and environment variables controlling auto-update.
/// Any opt-out guarantees ZERO network calls.
#[derive(Clone, Debug, Default)]
pub(crate) struct AutoUpdateOptOut {
    pub no_auto_update_flag: bool,
    pub no_input_flag: bool,
    pub ci_env: Option<String>,
    pub no_auto_update_env: Option<String>,
    pub auto_update_env: Option<String>,
}

impl AutoUpdateOptOut {
    pub(crate) fn from_env(no_input_flag: bool, no_auto_update_flag: bool) -> Self {
        Self {
            no_auto_update_flag,
            no_input_flag,
            ci_env: std::env::var("CI").ok(),
            no_auto_update_env: std::env::var("RUSTSCRAPLING_NO_AUTO_UPDATE").ok(),
            auto_update_env: std::env::var("RUSTSCRAPLING_AUTO_UPDATE").ok(),
        }
    }

    pub(crate) fn is_opted_out(&self) -> bool {
        self.no_auto_update_flag
            || self.no_input_flag
            || self.ci_env.as_deref().is_some_and(is_truthy)
            || self.no_auto_update_env.as_deref().is_some_and(is_truthy)
            || self.auto_update_env.as_deref().is_some_and(is_falsy)
    }
}

/// Full configuration for an auto-update attempt (injectable for deterministic tests).
#[derive(Clone, Debug)]
pub(crate) struct UpdateConfig {
    pub current_version: String,
    pub current_exe: PathBuf,
    pub state_dir: PathBuf,
    pub base_url: String,
    pub target: String,
    pub check_interval_secs: u64,
    pub opt_out: AutoUpdateOptOut,
    pub daemon_state_file: Option<PathBuf>,
    pub sums_timeout: Duration,
    pub download_timeout: Duration,
}

/// Outcome of an auto-update check/run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UpdateOutcome {
    SkippedOptOut,
    SkippedThrottled,
    UpToDate {
        current_version: String,
        latest_version: String,
    },
    Updated {
        previous_version: String,
        new_version: String,
        reported_version: String,
        backup_path: PathBuf,
        daemon_active: bool,
    },
}

/// Typed error returned by the updater.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UpdateError {
    pub kind: &'static str,
    pub message: String,
    pub hint: &'static str,
    pub rolled_back: bool,
}

impl UpdateError {
    #[allow(dead_code)]
    pub(crate) fn to_json_string(&self) -> String {
        json!({
            "schema_version": 1,
            "error": {
                "kind": self.kind,
                "message": self.message,
                "hint": self.hint,
                "rolled_back": self.rolled_back,
            }
        })
        .to_string()
    }
}

impl From<Failure> for UpdateError {
    fn from(f: Failure) -> Self {
        Self {
            kind: f.kind,
            message: f.message,
            hint: f.hint,
            rolled_back: false,
        }
    }
}

#[derive(Clone, Debug)]
struct LastCheckState {
    last_checked_unix: u64,
    latest_version: Option<String>,
}

pub(crate) fn host_target_triple() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("x86_64-unknown-linux-gnu"),
        ("linux", "aarch64") => Some("aarch64-unknown-linux-gnu"),
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        ("macos", "x86_64") => Some("x86_64-apple-darwin"),
        ("windows", "x86_64") => Some("x86_64-pc-windows-msvc"),
        _ => None,
    }
}

fn binary_name_for_target(target: &str) -> &'static str {
    if target.contains("windows") {
        "rustscrapling.exe"
    } else {
        "rustscrapling"
    }
}

fn archive_suffix_for_target(target: &str) -> String {
    if target.contains("windows") {
        format!("-{target}.zip")
    } else {
        format!("-{target}.tar.gz")
    }
}

pub(crate) fn default_state_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("RUSTSCRAPLING_UPDATE_STATE_DIR").filter(|p| !p.is_empty())
    {
        return Some(PathBuf::from(dir));
    }
    let home = || {
        std::env::var_os("HOME")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
    };
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        home().map(|h| h.join("Library").join("Caches"))
    } else {
        std::env::var_os("XDG_STATE_HOME")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("XDG_CACHE_HOME")
                    .filter(|p| !p.is_empty())
                    .map(PathBuf::from)
            })
            .or_else(|| home().map(|h| h.join(".local").join("state")))
    }?;
    Some(base.join("rustscrapling").join("update"))
}

fn resolve_base_url() -> String {
    std::env::var("RUSTSCRAPLING_UPDATE_BASE_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::env::var("RUSTSCRAPLING_RELEASE_BASE_URL")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .unwrap_or_else(|| DEFAULT_RELEASE_BASE.to_owned())
}

fn resolve_interval_secs() -> u64 {
    std::env::var("RUSTSCRAPLING_UPDATE_INTERVAL_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_UPDATE_INTERVAL_SECS)
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn read_last_check(state_dir: &Path) -> Option<LastCheckState> {
    let text = std::fs::read_to_string(state_dir.join("last_check.json")).ok()?;
    let val: serde_json::Value = serde_json::from_str(&text).ok()?;
    Some(LastCheckState {
        last_checked_unix: val.get("last_checked_unix")?.as_u64()?,
        latest_version: val
            .get("latest_version")
            .and_then(|v| v.as_str())
            .map(str::to_owned),
    })
}

fn write_last_check(state_dir: &Path, state: &LastCheckState) {
    if std::fs::create_dir_all(state_dir).is_err() {
        return;
    }
    let tmp = state_dir.join(format!(".last_check.{}.tmp", std::process::id()));
    let payload = json!({
        "last_checked_unix": state.last_checked_unix,
        "latest_version": state.latest_version,
    });
    if let Ok(bytes) = serde_json::to_vec_pretty(&payload) {
        if std::fs::write(&tmp, bytes).is_ok() {
            let _ = std::fs::rename(&tmp, state_dir.join("last_check.json"));
        }
    }
}

/// Parse a `SHA256SUMS` file and locate the entry for `target`.
/// Returns `(version, archive_name, sha256_hex)`.
pub(crate) fn parse_sha256sums(text: &str, target: &str) -> Option<(String, String, String)> {
    let suffix = archive_suffix_for_target(target);
    let prefix = "rustscrapling-v";
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let digest = parts.next()?;
        let raw_name = parts.next()?;
        let name = raw_name.strip_prefix('*').unwrap_or(raw_name);
        if name.contains('/') || name.contains('\\') || name.contains("..") {
            continue;
        }
        if !name.starts_with(prefix) || !name.ends_with(&suffix) {
            continue;
        }
        let digest_lower = digest.to_ascii_lowercase();
        if digest_lower.len() != 64 || !digest_lower.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let version = &name[prefix.len()..name.len() - suffix.len()];
        if version.is_empty() {
            continue;
        }
        return Some((version.to_owned(), name.to_owned(), digest_lower));
    }
    None
}

fn parse_semver(version: &str) -> Option<(u64, u64, u64, Option<String>)> {
    let trimmed = version.trim().strip_prefix('v').unwrap_or(version.trim());
    let (core, pre) = match trimmed.split_once('-') {
        Some((c, p)) => (c, Some(p.to_owned())),
        None => (trimmed, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch, pre))
}

/// Returns `true` when `candidate` is strictly newer than `current`.
pub(crate) fn is_newer_version(current: &str, candidate: &str) -> bool {
    let (Some(cur), Some(cand)) = (parse_semver(current), parse_semver(candidate)) else {
        return false;
    };
    match (cand.0, cand.1, cand.2).cmp(&(cur.0, cur.1, cur.2)) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => match (&cur.3, &cand.3) {
            (Some(_), None) => true,
            (None, Some(_)) | (None, None) => false,
            (Some(a), Some(b)) => b > a,
        },
    }
}

fn backup_path_for(current_exe: &Path) -> PathBuf {
    let mut os = current_exe.as_os_str().to_os_string();
    os.push(".prev");
    PathBuf::from(os)
}

#[cfg(unix)]
fn set_executable_mode(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
}

#[cfg(not(unix))]
fn set_executable_mode(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Atomically copy `src` to `dst` via a sibling temporary file in `dst`'s parent directory.
fn atomic_copy(src: &Path, dst: &Path, executable: bool) -> Result<(), Failure> {
    let parent = dst.parent().ok_or_else(|| {
        fail(
            "io",
            format!("cannot determine parent directory of {}", dst.display()),
            "Check binary installation path",
        )
    })?;
    let name = dst
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("rustscrapling");
    let tmp = parent.join(format!(".{name}.tmp.{}", std::process::id()));
    std::fs::copy(src, &tmp).map_err(io_failure)?;
    if executable {
        set_executable_mode(&tmp).map_err(io_failure)?;
    }
    if let Err(err) = std::fs::rename(&tmp, dst) {
        let _ = std::fs::remove_file(&tmp);
        return Err(io_failure(err));
    }
    Ok(())
}

/// Run `<binary> --version` and require exit 0 + non-empty stdout.
fn run_self_check(binary: &Path) -> Result<String, String> {
    let output = std::process::Command::new(binary)
        .arg("--version")
        .output()
        .map_err(|e| format!("could not execute updated binary: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let first_line = stderr.lines().next().unwrap_or("").trim();
        return Err(format!(
            "`--version` exited with {}{}",
            output.status,
            if first_line.is_empty() {
                String::new()
            } else {
                format!(": {first_line}")
            }
        ));
    }
    let version = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if version.is_empty() {
        return Err("`--version` produced empty output".to_owned());
    }
    Ok(version)
}

/// Non-destructively check whether a local daemon appears to be active.
/// Never kills, signals, or modifies daemon state.
async fn is_daemon_active(state_file: Option<&Path>) -> bool {
    let Some(path) = state_file else {
        return false;
    };
    if !path.is_file() {
        return false;
    }
    rustscrapling_daemon::DaemonClient::discover(path)
        .await
        .ok()
        .flatten()
        .is_some()
}

/// Execute the full auto-update pipeline according to `config`.
///
/// Guarantees:
/// - If opted out or throttled: **0** network requests.
/// - On SHA-256 mismatch: current binary untouched, returns typed `checksum` error.
/// - On post-update `--version` self-check failure: automatically rolls back to
///   `<current_exe>.prev` and returns typed `self_check_failed` error.
/// - Never touches `brain`, `ledger`, `cache`, or daemon state files.
pub(crate) async fn run_auto_update(config: &UpdateConfig) -> Result<UpdateOutcome, UpdateError> {
    if config.opt_out.is_opted_out() {
        return Ok(UpdateOutcome::SkippedOptOut);
    }

    let now = now_unix();
    if config.check_interval_secs > 0 {
        if let Some(last) = read_last_check(&config.state_dir) {
            if now.saturating_sub(last.last_checked_unix) < config.check_interval_secs {
                return Ok(UpdateOutcome::SkippedThrottled);
            }
        }
    }

    let base = config.base_url.trim_end_matches('/');
    let sums_url = format!("{base}/latest/download/SHA256SUMS");
    let sums_bytes = fetch(&sums_url, config.sums_timeout, MAX_SUMS_BYTES).await?;
    let sums_text = String::from_utf8(sums_bytes).map_err(|_| {
        fail(
            "parse",
            "SHA256SUMS is not valid UTF-8",
            "Check the release server response",
        )
    })?;
    let (latest_version, archive_name, expected_sha256) =
        parse_sha256sums(&sums_text, &config.target).ok_or_else(|| {
            fail(
                "not_found",
                format!(
                    "SHA256SUMS contains no release archive for {}",
                    config.target
                ),
                "Check release assets or update manually",
            )
        })?;

    if !is_newer_version(&config.current_version, &latest_version) {
        write_last_check(
            &config.state_dir,
            &LastCheckState {
                last_checked_unix: now,
                latest_version: Some(latest_version.clone()),
            },
        );
        return Ok(UpdateOutcome::UpToDate {
            current_version: config.current_version.clone(),
            latest_version,
        });
    }

    let bin_dir = config.current_exe.parent().ok_or_else(|| {
        fail(
            "io",
            format!(
                "cannot determine parent directory of {}",
                config.current_exe.display()
            ),
            "Check binary installation path",
        )
    })?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let archive_path = bin_dir.join(format!(
        ".rustscrapling-update-archive-{}-{}.tmp",
        std::process::id(),
        nanos
    ));
    let _ = std::fs::remove_file(&archive_path);

    let archive_url = format!("{base}/download/v{latest_version}/{archive_name}");
    let (streamed_digest, streamed_size) = fetch_to_file(
        &archive_url,
        &archive_path,
        config.download_timeout,
        MAX_ARCHIVE_BYTES,
    )
    .await?;

    // Strict SHA-256 verification before creating staging or extracting.
    if let Err(err) = verify_digest_and_size(
        &streamed_digest,
        streamed_size,
        Some(&expected_sha256),
        None,
    ) {
        let _ = std::fs::remove_file(&archive_path);
        return Err(err.into());
    }

    let staging = bin_dir.join(format!(
        ".rustscrapling-update-{}-{}",
        std::process::id(),
        nanos
    ));
    let _ = std::fs::remove_dir_all(&staging);
    if let Err(err) = std::fs::create_dir_all(&staging).map_err(io_failure) {
        let _ = std::fs::remove_file(&archive_path);
        return Err(err.into());
    }

    let extract_result = (|| -> Result<PathBuf, Failure> {
        if archive_name.ends_with(".zip") {
            extract_file(&archive_path, &staging, MAX_UPDATE_EXTRACTED_BYTES)?;
        } else {
            extract_tar_gz_file(&archive_path, &staging, MAX_UPDATE_EXTRACTED_BYTES)?;
        }
        let bin_name = binary_name_for_target(&config.target);
        let stem = archive_name
            .strip_suffix(".tar.gz")
            .or_else(|| archive_name.strip_suffix(".zip"))
            .unwrap_or(&archive_name);
        let nested = staging.join(stem).join(bin_name);
        let flat = staging.join(bin_name);
        if nested.is_file() {
            Ok(nested)
        } else if flat.is_file() {
            Ok(flat)
        } else {
            Err(fail(
                "archive",
                format!("release archive does not contain {bin_name}"),
                "The release archive layout is unexpected; current binary was kept",
            ))
        }
    })();
    let _ = std::fs::remove_file(&archive_path);

    let extracted_bin = match extract_result {
        Ok(path) => path,
        Err(err) => {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(err.into());
        }
    };

    // Save backup of previous binary next to the current binary.
    let backup_path = backup_path_for(&config.current_exe);
    if let Err(err) = atomic_copy(&config.current_exe, &backup_path, true) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(err.into());
    }

    // Atomically replace the current binary on disk.
    let replace_result = atomic_copy(&extracted_bin, &config.current_exe, true);
    let _ = std::fs::remove_dir_all(&staging);
    if let Err(err) = replace_result {
        // Attempt rollback in case replacement failed partially.
        let _ = atomic_copy(&backup_path, &config.current_exe, true);
        return Err(err.into());
    }

    // Post-update self-check: `<new_bin> --version`.
    match run_self_check(&config.current_exe) {
        Ok(reported_version) => {
            write_last_check(
                &config.state_dir,
                &LastCheckState {
                    last_checked_unix: now,
                    latest_version: Some(latest_version.clone()),
                },
            );
            let daemon_active = is_daemon_active(config.daemon_state_file.as_deref()).await;
            Ok(UpdateOutcome::Updated {
                previous_version: config.current_version.clone(),
                new_version: latest_version,
                reported_version,
                backup_path,
                daemon_active,
            })
        }
        Err(reason) => {
            // Self-check failed -> automatically roll back to previous binary.
            let rollback_ok = atomic_copy(&backup_path, &config.current_exe, true).is_ok();
            Err(UpdateError {
                kind: "self_check_failed",
                message: if rollback_ok {
                    format!(
                        "updated binary failed `--version` self-check ({reason}); rolled back to previous binary"
                    )
                } else {
                    format!(
                        "updated binary failed `--version` self-check ({reason}) and rollback from {} failed",
                        backup_path.display()
                    )
                },
                hint: "The previous binary was restored automatically; check the release build for your platform",
                rolled_back: rollback_ok,
            })
        }
    }
}

/// Best-effort throttled startup auto-update hook called from `main()`.
/// Never prints to stdout, never kills a running daemon, and never blocks CLI
/// commands on transient network failures.
pub(crate) fn maybe_run_startup_auto_update(no_input: bool, no_auto_update: bool) {
    let opt_out = AutoUpdateOptOut::from_env(no_input, no_auto_update);
    if opt_out.is_opted_out() {
        return;
    }
    let Some(target) = host_target_triple() else {
        return;
    };
    let Some(state_dir) = default_state_dir() else {
        return;
    };
    let Ok(current_exe) = std::env::current_exe() else {
        return;
    };
    let check_interval_secs = resolve_interval_secs();
    // Fast-path throttle check without spinning up a Tokio runtime.
    if check_interval_secs > 0 {
        if let Some(last) = read_last_check(&state_dir) {
            if now_unix().saturating_sub(last.last_checked_unix) < check_interval_secs {
                return;
            }
        }
    }
    let config = UpdateConfig {
        current_version: env!("CARGO_PKG_VERSION").to_owned(),
        current_exe,
        state_dir,
        base_url: resolve_base_url(),
        target: target.to_owned(),
        check_interval_secs,
        opt_out,
        daemon_state_file: Some(crate::daemon::state_file()),
        sums_timeout: Duration::from_secs(5),
        download_timeout: Duration::from_secs(60),
    };
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    match rt.block_on(run_auto_update(&config)) {
        Ok(UpdateOutcome::Updated {
            new_version,
            daemon_active,
            ..
        }) => {
            if daemon_active {
                eprintln!(
                    "rustscrapling updated to v{new_version} (effective on next launch). A daemon is running; restart it with `rustscrapling daemon stop && rustscrapling daemon start` to use the new version."
                );
            } else {
                eprintln!("rustscrapling updated to v{new_version} (effective on next launch).");
            }
        }
        Ok(
            UpdateOutcome::SkippedOptOut
            | UpdateOutcome::SkippedThrottled
            | UpdateOutcome::UpToDate { .. },
        ) => {}
        Err(err) if matches!(err.kind, "checksum" | "self_check_failed") => {
            eprintln!(
                "rustscrapling auto-update skipped ({}): {}",
                err.kind, err.message
            );
        }
        Err(_) => {
            // Network/offline failures on startup are silently ignored so CLI works offline.
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn scratch(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "rs-autoupdate-{name}-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn build_release_tar_gz(archive_stem: &str, binary_content: &[u8]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(binary_content.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder
            .append_data(
                &mut header,
                format!("{archive_stem}/rustscrapling"),
                binary_content,
            )
            .unwrap();
        let tar_bytes = builder.into_inner().unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&tar_bytes).unwrap();
        gz.finish().unwrap()
    }

    async fn spawn_mock_release_server(
        routes: HashMap<String, Vec<u8>>,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");
                if let Some(body) = routes.get(path) {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(header.as_bytes()).await;
                    let _ = stream.write_all(body).await;
                } else {
                    let _ = stream
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                }
            }
        });
        (format!("http://{addr}"), hits, handle)
    }

    #[cfg(unix)]
    fn write_fake_binary(path: &Path, script: &str) {
        std::fs::write(path, script).unwrap();
        set_executable_mode(path).unwrap();
    }

    #[test]
    fn semver_and_sha256sums_parsing() {
        assert!(is_newer_version("0.2.0", "0.2.1"));
        assert!(is_newer_version("0.2.0", "0.3.0"));
        assert!(is_newer_version("0.2.0-rc.1", "0.2.0"));
        assert!(!is_newer_version("0.2.1", "0.2.1"));
        assert!(!is_newer_version("0.2.1", "0.2.0"));

        let digest = "a".repeat(64);
        let sums = format!("{digest}  rustscrapling-v0.2.5-x86_64-unknown-linux-gnu.tar.gz\n");
        let parsed = parse_sha256sums(&sums, "x86_64-unknown-linux-gnu").unwrap();
        assert_eq!(parsed.0, "0.2.5");
        assert_eq!(
            parsed.1,
            "rustscrapling-v0.2.5-x86_64-unknown-linux-gnu.tar.gz"
        );
        assert_eq!(parsed.2, digest);
    }

    /// Criterion 3: Auto-update with valid SHA256SUMS replaces binary & updates `--version`.
    #[cfg(unix)]
    #[tokio::test]
    async fn auto_update_valid_sha256sums_replaces_binary_and_updates_version() {
        let root = scratch("valid");
        let bin_dir = root.join("bin");
        let state_dir = root.join("state");
        std::fs::create_dir_all(&bin_dir).unwrap();

        let current_exe = bin_dir.join("rustscrapling");
        write_fake_binary(&current_exe, "#!/bin/sh\necho 'rustscrapling 0.2.0'\n");

        let target = "x86_64-unknown-linux-gnu";
        let stem = format!("rustscrapling-v0.3.0-{target}");
        let archive_name = format!("{stem}.tar.gz");
        let archive_bytes = build_release_tar_gz(&stem, b"#!/bin/sh\necho 'rustscrapling 0.3.0'\n");
        let digest = sha256_hex(&archive_bytes);
        let sums = format!("{digest}  {archive_name}\n");

        let mut routes = HashMap::new();
        routes.insert("/latest/download/SHA256SUMS".to_owned(), sums.into_bytes());
        routes.insert(format!("/download/v0.3.0/{archive_name}"), archive_bytes);
        let (base_url, hits, server) = spawn_mock_release_server(routes).await;

        let config = UpdateConfig {
            current_version: "0.2.0".to_owned(),
            current_exe: current_exe.clone(),
            state_dir: state_dir.clone(),
            base_url,
            target: target.to_owned(),
            check_interval_secs: DEFAULT_UPDATE_INTERVAL_SECS,
            opt_out: AutoUpdateOptOut::default(),
            daemon_state_file: None,
            sums_timeout: Duration::from_secs(5),
            download_timeout: Duration::from_secs(10),
        };

        let outcome = run_auto_update(&config)
            .await
            .expect("update should succeed");
        match outcome {
            UpdateOutcome::Updated {
                previous_version,
                new_version,
                reported_version,
                backup_path,
                daemon_active,
            } => {
                assert_eq!(previous_version, "0.2.0");
                assert_eq!(new_version, "0.3.0");
                assert_eq!(reported_version, "rustscrapling 0.3.0");
                assert!(backup_path.is_file(), "backup binary must exist");
                assert!(!daemon_active);
            }
            other => panic!("expected Updated, got {other:?}"),
        }

        // Verify the replaced binary now reports 0.3.0.
        let version = run_self_check(&current_exe).unwrap();
        assert_eq!(version, "rustscrapling 0.3.0");
        assert_eq!(hits.load(Ordering::SeqCst), 2);

        // Second immediate call must be throttled and make 0 additional network calls.
        let second = run_auto_update(&config).await.unwrap();
        assert_eq!(second, UpdateOutcome::SkippedThrottled);
        assert_eq!(hits.load(Ordering::SeqCst), 2);

        server.abort();
        let _ = std::fs::remove_dir_all(root);
    }

    /// Criterion 4: Checksum mismatch rejects update and preserves current binary.
    #[cfg(unix)]
    #[tokio::test]
    async fn auto_update_checksum_mismatch_rejects_and_preserves_binary() {
        let root = scratch("mismatch");
        let bin_dir = root.join("bin");
        let state_dir = root.join("state");
        std::fs::create_dir_all(&bin_dir).unwrap();

        let current_exe = bin_dir.join("rustscrapling");
        let original_script = "#!/bin/sh\necho 'rustscrapling 0.2.0'\n";
        write_fake_binary(&current_exe, original_script);

        let target = "x86_64-unknown-linux-gnu";
        let stem = format!("rustscrapling-v0.3.0-{target}");
        let archive_name = format!("{stem}.tar.gz");
        let archive_bytes = build_release_tar_gz(&stem, b"#!/bin/sh\necho 'rustscrapling 0.3.0'\n");
        let wrong_digest = "0".repeat(64);
        let sums = format!("{wrong_digest}  {archive_name}\n");

        let mut routes = HashMap::new();
        routes.insert("/latest/download/SHA256SUMS".to_owned(), sums.into_bytes());
        routes.insert(format!("/download/v0.3.0/{archive_name}"), archive_bytes);
        let (base_url, _hits, server) = spawn_mock_release_server(routes).await;

        let config = UpdateConfig {
            current_version: "0.2.0".to_owned(),
            current_exe: current_exe.clone(),
            state_dir,
            base_url,
            target: target.to_owned(),
            check_interval_secs: 0,
            opt_out: AutoUpdateOptOut::default(),
            daemon_state_file: None,
            sums_timeout: Duration::from_secs(5),
            download_timeout: Duration::from_secs(10),
        };

        let err = run_auto_update(&config)
            .await
            .expect_err("checksum mismatch must fail");
        assert_eq!(err.kind, "checksum");
        let parsed: serde_json::Value = serde_json::from_str(&err.to_json_string()).unwrap();
        assert_eq!(parsed["error"]["kind"], "checksum");
        assert_eq!(parsed["error"]["rolled_back"], false);
        assert!(err.message.contains("SHA-256 mismatch"), "{}", err.message);

        // Current binary must remain completely intact.
        let content = std::fs::read_to_string(&current_exe).unwrap();
        assert_eq!(content, original_script);
        assert_eq!(run_self_check(&current_exe).unwrap(), "rustscrapling 0.2.0");

        server.abort();
        let _ = std::fs::remove_dir_all(root);
    }

    /// Criterion 5: Opt-out makes 0 network requests (assert mock server request counter == 0).
    #[cfg(unix)]
    #[tokio::test]
    async fn auto_update_opt_out_makes_zero_network_requests() {
        let root = scratch("optout");
        let bin_dir = root.join("bin");
        let state_dir = root.join("state");
        std::fs::create_dir_all(&bin_dir).unwrap();

        let current_exe = bin_dir.join("rustscrapling");
        write_fake_binary(&current_exe, "#!/bin/sh\necho 'rustscrapling 0.2.0'\n");

        let (base_url, hits, server) = spawn_mock_release_server(HashMap::new()).await;

        let opt_out_cases = [
            AutoUpdateOptOut {
                no_auto_update_flag: true,
                ..Default::default()
            },
            AutoUpdateOptOut {
                no_input_flag: true,
                ..Default::default()
            },
            AutoUpdateOptOut {
                ci_env: Some("true".to_owned()),
                ..Default::default()
            },
            AutoUpdateOptOut {
                ci_env: Some("1".to_owned()),
                ..Default::default()
            },
            AutoUpdateOptOut {
                no_auto_update_env: Some("1".to_owned()),
                ..Default::default()
            },
            AutoUpdateOptOut {
                auto_update_env: Some("0".to_owned()),
                ..Default::default()
            },
        ];

        for opt_out in opt_out_cases {
            let config = UpdateConfig {
                current_version: "0.2.0".to_owned(),
                current_exe: current_exe.clone(),
                state_dir: state_dir.clone(),
                base_url: base_url.clone(),
                target: "x86_64-unknown-linux-gnu".to_owned(),
                check_interval_secs: 0,
                opt_out,
                daemon_state_file: None,
                sums_timeout: Duration::from_secs(5),
                download_timeout: Duration::from_secs(10),
            };
            let outcome = run_auto_update(&config).await.unwrap();
            assert_eq!(outcome, UpdateOutcome::SkippedOptOut);
        }

        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "opted-out auto-update must make 0 network requests"
        );

        server.abort();
        let _ = std::fs::remove_dir_all(root);
    }

    /// Criterion 6: Failed post-update self-check rolls back cleanly and preserves
    /// brain/ledger/cache/daemon files.
    #[cfg(unix)]
    #[tokio::test]
    async fn auto_update_failed_self_check_rolls_back_and_preserves_state_dirs() {
        let root = scratch("rollback");
        let bin_dir = root.join("bin");
        let state_dir = root.join("state");
        let brain_dir = root.join("brain");
        let ledger_dir = root.join("ledger");
        let cache_dir = root.join("cache");
        let daemon_dir = root.join("daemon");
        for dir in [&bin_dir, &brain_dir, &ledger_dir, &cache_dir, &daemon_dir] {
            std::fs::create_dir_all(dir).unwrap();
        }

        let brain_file = brain_dir.join("index.db");
        let ledger_file = ledger_dir.join("snapshots.json");
        let cache_file = cache_dir.join("http_cache.bin");
        let daemon_file = daemon_dir.join("daemon.json");
        std::fs::write(&brain_file, b"brain-sentinel-data").unwrap();
        std::fs::write(&ledger_file, b"{\"ledger\":\"intact\"}").unwrap();
        std::fs::write(&cache_file, b"cache-sentinel-bytes").unwrap();
        std::fs::write(&daemon_file, b"{\"pid\":999999}").unwrap();

        let current_exe = bin_dir.join("rustscrapling");
        let original_script = "#!/bin/sh\necho 'rustscrapling 0.2.0'\n";
        write_fake_binary(&current_exe, original_script);

        let target = "x86_64-unknown-linux-gnu";
        let stem = format!("rustscrapling-v0.3.0-{target}");
        let archive_name = format!("{stem}.tar.gz");
        // Broken binary whose `--version` self-check exits non-zero.
        let archive_bytes =
            build_release_tar_gz(&stem, b"#!/bin/sh\necho 'glibc mismatch' >&2\nexit 127\n");
        let digest = sha256_hex(&archive_bytes);
        let sums = format!("{digest}  {archive_name}\n");

        let mut routes = HashMap::new();
        routes.insert("/latest/download/SHA256SUMS".to_owned(), sums.into_bytes());
        routes.insert(format!("/download/v0.3.0/{archive_name}"), archive_bytes);
        let (base_url, _hits, server) = spawn_mock_release_server(routes).await;

        let config = UpdateConfig {
            current_version: "0.2.0".to_owned(),
            current_exe: current_exe.clone(),
            state_dir,
            base_url,
            target: target.to_owned(),
            check_interval_secs: 0,
            opt_out: AutoUpdateOptOut::default(),
            daemon_state_file: Some(daemon_file.clone()),
            sums_timeout: Duration::from_secs(5),
            download_timeout: Duration::from_secs(10),
        };

        let err = run_auto_update(&config)
            .await
            .expect_err("failed self-check must return typed error");
        assert_eq!(err.kind, "self_check_failed");
        let parsed: serde_json::Value = serde_json::from_str(&err.to_json_string()).unwrap();
        assert_eq!(parsed["error"]["kind"], "self_check_failed");
        assert_eq!(parsed["error"]["rolled_back"], true);
        assert!(err.rolled_back, "rollback must succeed");

        // Binary must be cleanly rolled back to original 0.2.0.
        assert_eq!(
            std::fs::read_to_string(&current_exe).unwrap(),
            original_script
        );
        assert_eq!(run_self_check(&current_exe).unwrap(), "rustscrapling 0.2.0");

        // brain/ledger/cache/daemon files must be completely untouched.
        assert_eq!(std::fs::read(&brain_file).unwrap(), b"brain-sentinel-data");
        assert_eq!(
            std::fs::read(&ledger_file).unwrap(),
            b"{\"ledger\":\"intact\"}"
        );
        assert_eq!(std::fs::read(&cache_file).unwrap(), b"cache-sentinel-bytes");
        assert_eq!(std::fs::read(&daemon_file).unwrap(), b"{\"pid\":999999}");

        server.abort();
        let _ = std::fs::remove_dir_all(root);
    }
}
