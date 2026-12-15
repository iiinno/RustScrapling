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

/// Discover an installed Obscura binary unconditionally (env
/// `RUSTSCRAPLING_OBSCURA_PATH`, then `<browsers_dir>/obscura.json`, then
/// `obscura` on `PATH`).
///
/// Intended for diagnostic/installer commands (`doctor`, `install`). Hot
/// startup and fetch paths should call [`obscura_executable_if_allowed`] or
/// [`resolve_obscura_executable`] so filesystem and `PATH` probes are skipped
/// completely unless Obscura fallback is explicitly opted in.
pub fn obscura_executable() -> Option<PathBuf> {
    find_obscura(
        std::env::var_os("RUSTSCRAPLING_OBSCURA_PATH"),
        browsers_dir(),
        std::env::var_os("PATH"),
    )
}

/// Hot-path Obscura discovery gated behind [`crate::backend::obscura_fallback_allowed`].
///
/// Returns `None` immediately with **zero** filesystem reads, JSON parses, or
/// `PATH` scans unless `RUSTSCRAPLING_ALLOW_OBSCURA_FALLBACK=1` is set.
#[inline]
pub fn obscura_executable_if_allowed() -> Option<PathBuf> {
    if !crate::backend::obscura_fallback_allowed() {
        return None;
    }
    obscura_executable()
}

/// Resolve an Obscura executable path for execution while enforcing Phase A
/// deprecation gating:
/// - Explicit `--obscura-path` (`Some(path)`) always succeeds and emits the
///   one-time structured deprecation notice to stderr without probing `PATH`.
/// - Without an explicit path, returns `None` with zero filesystem probes
///   unless `RUSTSCRAPLING_ALLOW_OBSCURA_FALLBACK=1` is set.
/// - When env fallback is opted in and an Obscura binary is discovered, emits
///   the one-time structured deprecation notice to stderr.
pub fn resolve_obscura_executable(explicit_obscura_path: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit_obscura_path {
        crate::backend::emit_obscura_deprecation_notice_once("explicit_obscura_path");
        return Some(path.to_path_buf());
    }
    if !crate::backend::obscura_fallback_allowed() {
        return None;
    }
    let found = obscura_executable()?;
    crate::backend::emit_obscura_deprecation_notice_once("env_allow_obscura_fallback");
    Some(found)
}

/// Pure gated discovery helper so unit tests and benchmarks can evaluate
/// gated vs ungated discovery without mutating process-wide environment state.
#[cfg(test)]
#[inline]
fn find_obscura_gated(
    allow_fallback: bool,
    configured: Option<OsString>,
    browsers: Option<PathBuf>,
    search_path: Option<OsString>,
) -> Option<PathBuf> {
    if !allow_fallback {
        return None;
    }
    find_obscura(configured, browsers, search_path)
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

/// Opt-in discovery for an external Lightpanda 1.0 binary.
///
/// Lightpanda is AGPL-3.0 and is **never** bundled, linked, or downloaded by
/// `rustscrapling install`. Discovery is strictly opt-in:
/// 1. Explicit `--lightpanda-path` (`explicit_path`), if provided and pointing to a file.
/// 2. `RUSTSCRAPLING_LIGHTPANDA_PATH` environment variable, if set and pointing to a file.
/// 3. `lightpanda` on `PATH` **only** when `allow_path_lookup` is `true`
///    (i.e. when the caller explicitly requested the Lightpanda backend).
pub fn discover_lightpanda_binary(
    explicit_path: Option<&Path>,
    allow_path_lookup: bool,
) -> Option<PathBuf> {
    let env_path = std::env::var_os(crate::backend::LIGHTPANDA_PATH_ENV);
    let search_path = allow_path_lookup
        .then(|| std::env::var_os("PATH"))
        .flatten();
    find_lightpanda_binary(explicit_path, env_path, allow_path_lookup, search_path)
}

/// Pure opt-in Lightpanda binary resolver (testable without mutating process env).
pub fn find_lightpanda_binary(
    explicit_path: Option<&Path>,
    env_path: Option<OsString>,
    allow_path_lookup: bool,
    search_path: Option<OsString>,
) -> Option<PathBuf> {
    if let Some(path) = explicit_path {
        if path.is_file() {
            return Some(path.to_path_buf());
        }
    }
    if let Some(path) = env_path
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_file())
    {
        return Some(path);
    }
    if !allow_path_lookup {
        return None;
    }
    let name = if cfg!(windows) {
        "lightpanda.exe"
    } else {
        "lightpanda"
    };
    std::env::split_paths(&search_path?)
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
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

    #[test]
    fn gated_discovery_skips_obscura_by_default_and_honors_opt_in() {
        let root = std::env::temp_dir().join(format!("rs-gated-obscura-{}", std::process::id()));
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
        let listed = on_path.join(name);
        std::fs::write(&configured, b"x").unwrap();
        std::fs::write(&listed, b"x").unwrap();

        // Default (allow_fallback = false): never selects or probes Obscura even when present.
        assert_eq!(
            find_obscura_gated(
                false,
                Some(configured.as_os_str().to_owned()),
                Some(browsers.clone()),
                Some(on_path.as_os_str().to_owned()),
            ),
            None
        );

        // Explicit opt-in (allow_fallback = true): discovers cleanly.
        assert_eq!(
            find_obscura_gated(
                true,
                Some(configured.as_os_str().to_owned()),
                Some(browsers.clone()),
                Some(on_path.as_os_str().to_owned()),
            ),
            Some(configured.clone())
        );
        assert_eq!(
            find_obscura_gated(
                true,
                None,
                Some(browsers.clone()),
                Some(on_path.as_os_str().to_owned()),
            ),
            Some(listed.clone())
        );

        // Explicit --obscura-path always resolves cleanly regardless of env gate.
        assert_eq!(
            resolve_obscura_executable(Some(&configured)),
            Some(configured.clone())
        );

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn lightpanda_discovery_is_strictly_opt_in_and_respects_precedence() {
        let root = std::env::temp_dir().join(format!("rs-find-lightpanda-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let on_path = root.join("bin");
        std::fs::create_dir_all(&on_path).unwrap();
        let name = if cfg!(windows) {
            "lightpanda.exe"
        } else {
            "lightpanda"
        };
        let explicit = root.join("explicit-lp");
        let env_bin = root.join("env-lp");
        let listed = on_path.join(name);
        for file in [&explicit, &env_bin, &listed] {
            std::fs::write(file, b"x").unwrap();
        }

        // Without explicit path, env var, or allow_path_lookup: never scans PATH.
        assert_eq!(
            find_lightpanda_binary(None, None, false, Some(on_path.as_os_str().to_owned())),
            None
        );

        // With allow_path_lookup = true: discovers binary on PATH.
        assert_eq!(
            find_lightpanda_binary(None, None, true, Some(on_path.as_os_str().to_owned())),
            Some(listed.clone())
        );

        // RUSTSCRAPLING_LIGHTPANDA_PATH wins over PATH even when allow_path_lookup = false.
        assert_eq!(
            find_lightpanda_binary(
                None,
                Some(env_bin.as_os_str().to_owned()),
                false,
                Some(on_path.as_os_str().to_owned()),
            ),
            Some(env_bin.clone())
        );

        // Explicit --lightpanda-path wins over env var and PATH.
        assert_eq!(
            find_lightpanda_binary(
                Some(&explicit),
                Some(env_bin.as_os_str().to_owned()),
                true,
                Some(on_path.as_os_str().to_owned()),
            ),
            Some(explicit.clone())
        );

        // Missing explicit path falls through to env var, then PATH (only if opted in).
        assert_eq!(
            find_lightpanda_binary(
                Some(&root.join("missing")),
                Some(env_bin.as_os_str().to_owned()),
                false,
                Some(on_path.as_os_str().to_owned()),
            ),
            Some(env_bin.clone())
        );
        assert_eq!(
            find_lightpanda_binary(
                Some(&root.join("missing")),
                None,
                false,
                Some(on_path.as_os_str().to_owned()),
            ),
            None
        );

        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Release micro-benchmark measuring hot-startup Obscura discovery savings:
    /// Before (unconditional `obscura_executable()` / `find_obscura`) vs
    /// After (default-gated `obscura_executable_if_allowed()` / `find_obscura_gated(false, ...)`).
    ///
    /// Run with:
    /// `./scripts/cargo-safe test --release -p rustscrapling-browser installed::tests::bench_obscura_discovery_startup_gate -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_obscura_discovery_startup_gate() {
        use std::hint::black_box;
        use std::time::Instant;

        const N: usize = 10_000;
        let browsers = browsers_dir();
        let search_path = std::env::var_os("PATH");
        let path_dirs = search_path
            .as_ref()
            .map(|p| std::env::split_paths(p).count())
            .unwrap_or(0);

        // Warm up caches slightly.
        for _ in 0..100 {
            black_box(find_obscura(None, browsers.clone(), search_path.clone()));
            black_box(obscura_executable_if_allowed());
        }

        // BEFORE: unconditional Obscura discovery on every startup/escalation.
        let t_before_full = Instant::now();
        let mut before_hits = 0usize;
        for _ in 0..N {
            if black_box(obscura_executable()).is_some() {
                before_hits += 1;
            }
        }
        let before_full_elapsed = t_before_full.elapsed();

        // AFTER: default-gated Obscura discovery (env var unset -> zero FS/PATH probes).
        let t_after_full = Instant::now();
        let mut after_hits = 0usize;
        for _ in 0..N {
            if black_box(obscura_executable_if_allowed()).is_some() {
                after_hits += 1;
            }
        }
        let after_full_elapsed = t_after_full.elapsed();

        // Pure `find_obscura` vs `find_obscura_gated(false, ...)` (isolates FS/PATH probe cost).
        let t_before_probe = Instant::now();
        for _ in 0..N {
            black_box(find_obscura(
                black_box(None),
                black_box(browsers.clone()),
                black_box(search_path.clone()),
            ));
        }
        let before_probe_elapsed = t_before_probe.elapsed();

        let t_after_probe = Instant::now();
        for _ in 0..N {
            black_box(find_obscura_gated(
                black_box(false),
                black_box(None),
                black_box(browsers.clone()),
                black_box(search_path.clone()),
            ));
        }
        let after_probe_elapsed = t_after_probe.elapsed();

        let before_ns = before_full_elapsed.as_nanos() as f64 / N as f64;
        let after_ns = after_full_elapsed.as_nanos() as f64 / N as f64;
        let speedup = before_ns / after_ns.max(0.01);

        let before_probe_ns = before_probe_elapsed.as_nanos() as f64 / N as f64;
        let after_probe_ns = after_probe_elapsed.as_nanos() as f64 / N as f64;
        let probe_speedup = before_probe_ns / after_probe_ns.max(0.01);

        println!(
            "
Obscura Startup Discovery Benchmark (N = {N}, PATH dirs = {path_dirs}, before_hits = {before_hits}, after_hits = {after_hits})"
        );
        println!("| Path | Total (ms) | ns / call | µs / call | Speedup |");
        println!("|---|---:|---:|---:|---:|");
        println!(
            "| BEFORE `obscura_executable()` (ungated FS + PATH) | {:.3} | {:.1} | {:.3} | 1.0x |",
            before_full_elapsed.as_secs_f64() * 1_000.0,
            before_ns,
            before_ns / 1_000.0,
        );
        println!(
            "| AFTER  `obscura_executable_if_allowed()` (default gated) | {:.3} | {:.1} | {:.3} | {:.1}x |",
            after_full_elapsed.as_secs_f64() * 1_000.0,
            after_ns,
            after_ns / 1_000.0,
            speedup,
        );
        println!(
            "| BEFORE `find_obscura(...)` (probe only) | {:.3} | {:.1} | {:.3} | 1.0x |",
            before_probe_elapsed.as_secs_f64() * 1_000.0,
            before_probe_ns,
            before_probe_ns / 1_000.0,
        );
        println!(
            "| AFTER  `find_obscura_gated(false, ...)` (skipped) | {:.3} | {:.1} | {:.3} | {:.1}x |",
            after_probe_elapsed.as_secs_f64() * 1_000.0,
            after_probe_ns,
            after_probe_ns / 1_000.0,
            probe_speedup,
        );
    }
}
