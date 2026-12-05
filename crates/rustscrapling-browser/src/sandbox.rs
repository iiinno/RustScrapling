//! Chrome sandbox diagnostics, failure classification, and explicit opt-in
//! helpers (Issue #148).
//!
//! `--no-sandbox` stays OFF by default (see DECISIONS D-011). Callers must
//! opt in explicitly via CLI `--chrome-no-sandbox`, env
//! `RUSTSCRAPLING_CHROME_NO_SANDBOX=1`, or MCP `no_sandbox: true`.

use serde::Serialize;

/// Environment variable that explicitly opts in to launching Chrome with
/// `--no-sandbox`.
pub const CHROME_NO_SANDBOX_ENV: &str = "RUSTSCRAPLING_CHROME_NO_SANDBOX";

/// Warning token emitted in CLI/MCP JSON `warnings` whenever `--no-sandbox`
/// was explicitly enabled.
pub const CHROME_SANDBOX_DISABLED_WARNING: &str = "chrome_sandbox_disabled";

/// Actionable hint returned with `browser_sandbox_unavailable` errors and
/// sandbox diagnostics.
pub const CHROME_SANDBOX_HINT: &str =
    "Chrome's sandbox is unavailable in this environment (running as root or without usable user namespaces). Run as a non-root user with user namespaces enabled, or explicitly opt in with --chrome-no-sandbox or RUSTSCRAPLING_CHROME_NO_SANDBOX=1 (or MCP no_sandbox: true).";

/// Returns `true` when Chrome's launch stderr indicates failure because the
/// OS/container sandbox is unavailable.
pub fn is_sandbox_launch_failure(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("running as root without --no-sandbox") || lower.contains("no usable sandbox")
}

/// Parses an explicit boolean opt-in environment value (`1`, `true`, `yes`,
/// `on`, case-insensitive). Anything else keeps the sandbox enabled.
pub fn parse_env_opt_in(value: Option<&str>) -> bool {
    value.is_some_and(|raw| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Returns `true` when `RUSTSCRAPLING_CHROME_NO_SANDBOX` is explicitly set to
/// a truthy value (`1`, `true`, `yes`, `on`).
pub fn chrome_no_sandbox_from_env() -> bool {
    parse_env_opt_in(std::env::var(CHROME_NO_SANDBOX_ENV).ok().as_deref())
}

/// Result of inspecting the host environment for Chrome sandbox readiness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SandboxCheck {
    /// Whether Chrome's default sandbox is expected to work without `--no-sandbox`.
    pub usable: bool,
    /// Whether the current process has effective UID 0 (`false` on non-Unix).
    pub running_as_root: bool,
    /// On Linux, `/proc/sys/kernel/unprivileged_userns_clone` when readable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unprivileged_userns_clone: Option<bool>,
    /// On Linux, `/proc/sys/user/max_user_namespaces` when readable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_user_namespaces: Option<u64>,
    /// Human-readable reasons why the sandbox is unavailable (empty when `usable` is `true`).
    pub issues: Vec<String>,
    /// Actionable remediation hint when `usable` is `false`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// Pure evaluation of sandbox availability from observed OS probes.
pub fn evaluate_sandbox_status(
    running_as_root: bool,
    unprivileged_userns_clone: Option<bool>,
    max_user_namespaces: Option<u64>,
) -> SandboxCheck {
    let mut issues = Vec::new();
    if running_as_root {
        issues.push(
            "running as root (euid == 0): Chrome refuses to launch its sandbox as root".to_owned(),
        );
    }
    if unprivileged_userns_clone == Some(false) {
        issues.push(
            "Linux kernel.unprivileged_userns_clone is disabled (0): unprivileged Chrome sandbox cannot start".to_owned(),
        );
    }
    if max_user_namespaces == Some(0) {
        issues.push(
            "Linux user.max_user_namespaces is 0: Chrome cannot create user namespaces for its sandbox".to_owned(),
        );
    }
    let usable = issues.is_empty();
    SandboxCheck {
        usable,
        running_as_root,
        unprivileged_userns_clone,
        max_user_namespaces,
        issues,
        hint: (!usable).then(|| CHROME_SANDBOX_HINT.to_owned()),
    }
}

/// Inspect the current process and Linux sysctls for Chrome sandbox support.
pub fn check_sandbox_availability() -> SandboxCheck {
    let running_as_root = current_euid_is_root();
    let (unprivileged_userns_clone, max_user_namespaces) = linux_userns_sysctls();
    evaluate_sandbox_status(
        running_as_root,
        unprivileged_userns_clone,
        max_user_namespaces,
    )
}

#[cfg(unix)]
fn current_euid_is_root() -> bool {
    extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: POSIX `geteuid` is thread-safe, takes no arguments, and has no
    // preconditions or error returns.
    unsafe { geteuid() == 0 }
}

#[cfg(not(unix))]
fn current_euid_is_root() -> bool {
    false
}

#[cfg(target_os = "linux")]
fn linux_userns_sysctls() -> (Option<bool>, Option<u64>) {
    let unpriv = std::fs::read_to_string("/proc/sys/kernel/unprivileged_userns_clone")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|v| v != 0);
    let max_ns = std::fs::read_to_string("/proc/sys/user/max_user_namespaces")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok());
    (unpriv, max_ns)
}

#[cfg(not(target_os = "linux"))]
fn linux_userns_sysctls() -> (Option<bool>, Option<u64>) {
    (None, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_root_and_no_usable_sandbox_stderr() {
        assert!(is_sandbox_launch_failure(
            "[0501/120000:ERROR:zygote_host_impl_linux.cc(100)] Running as root without --no-sandbox is not supported."
        ));
        assert!(is_sandbox_launch_failure(
            "[0501/120000:FATAL:zygote_host_impl_linux.cc(127)] No usable sandbox! Update your kernel"
        ));
        assert!(is_sandbox_launch_failure("no usable sandbox!"));
        assert!(!is_sandbox_launch_failure(
            "error while loading shared libraries: libnss3.so: cannot open shared object file"
        ));
    }

    #[test]
    fn env_opt_in_is_strictly_explicit() {
        for off in [
            None,
            Some(""),
            Some("0"),
            Some("false"),
            Some("no"),
            Some("off"),
        ] {
            assert!(!parse_env_opt_in(off), "{off:?}");
        }
        for on in [
            Some("1"),
            Some("true"),
            Some("TRUE"),
            Some("yes"),
            Some("on"),
            Some(" 1 "),
        ] {
            assert!(parse_env_opt_in(on), "{on:?}");
        }
    }

    #[test]
    fn sandbox_status_flags_root_and_disabled_userns() {
        let ok = evaluate_sandbox_status(false, Some(true), Some(65536));
        assert!(ok.usable);
        assert!(ok.issues.is_empty());
        assert!(ok.hint.is_none());

        let root = evaluate_sandbox_status(true, Some(true), Some(65536));
        assert!(!root.usable);
        assert!(root.running_as_root);
        assert_eq!(root.issues.len(), 1);
        let hint = root.hint.as_deref().unwrap();
        assert!(hint.contains("--chrome-no-sandbox"));
        assert!(hint.contains("RUSTSCRAPLING_CHROME_NO_SANDBOX=1"));

        let no_userns = evaluate_sandbox_status(false, Some(false), Some(0));
        assert!(!no_userns.usable);
        assert_eq!(no_userns.issues.len(), 2);
        assert!(no_userns.hint.is_some());
    }
}
