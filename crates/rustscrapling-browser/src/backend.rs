//! Browser backend abstraction and capability descriptors (De-Obscura Phase 2).
//!
//! Isolates engine-specific workarounds (such as Obscura's D-048 8 s content
//! wait floor, `#1721` synchronous-navigation hang probe tuning, and
//! `Emulation.setTimezoneOverride` silent-accept verification) behind an
//! explicit [`BrowserBackend`] / [`BackendCapabilities`] descriptor so direct
//! Chrome CDP sessions take the fast path without paying Obscura penalties.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::content_wait::{ACTIVE_EXTENSION_GRACE, MAX_ACTIVE_CONTENT_WAIT_MS};
use crate::nav_ready::{
    PendingNavTiming, EARLY_STOP_LOADING_TIMEOUT, PENDING_NAV_PROBE_GRACE,
    PENDING_NAV_PROBE_INTERVAL, PENDING_NAV_PROBE_TIMEOUT, STABLE_LOADING_PROBES,
    UNRESPONSIVE_PROBE_LIMIT,
};
use crate::{CONTENT_WAIT_MS, READY_LOAD_GRACE};

/// Quiet window (no in-flight data/script/stylesheet requests, no DOM/text
/// mutations, no main-frame navigation) after which a direct Chrome session can
/// exit thin-page `content_wait` early without paying Obscura's 8 s D-048 floor.
/// Stays above `CHROME_SPA_HYDRATION_GRACE` (600 ms) so late-hydrated SPAs
/// still have their full hydration window, while letting static/clean pages
/// finish in <1.5 s end-to-end.
pub const CHROME_THIN_PAGE_QUIET: Duration = Duration::from_millis(900);

/// Probe grace period for direct Chrome navigations. Chrome answers
/// `Page.navigate` as soon as the navigation commits rather than holding it
/// open until full `load`, so a slightly longer grace avoids unnecessary
/// `Runtime.evaluate` probes on slow-to-commit pages.
pub const CHROME_PENDING_NAV_PROBE_GRACE: Duration = Duration::from_secs(4);

/// Consecutive probe timeouts before declaring a direct Chrome session
/// unresponsive during `Page.navigate`. Slightly higher than Obscura's `#1721`
/// threshold (6) to avoid false positives during heavy renderer GC/WASM pauses.
pub const CHROME_UNRESPONSIVE_PROBE_LIMIT: u32 = 8;

/// Identifies the browser CDP backend driving a [`crate::BrowserClient`] or
/// [`crate::BrowserPage`].
///
/// Marked `#[non_exhaustive]` so future embedded or forked browser engines can
/// be added without breaking downstream exhaustive matches.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BrowserBackend {
    /// Direct-drive Chromium / Chrome for Testing launched by RustScrapling.
    Chrome,
    /// Obscura (`obscura serve`) CDP server.
    Obscura,
    /// Externally managed CDP endpoint attached via [`crate::BrowserClient::connect`].
    /// Uses conservative capabilities so both Chrome and Obscura remote servers
    /// work reliably without assumptions.
    External,
    /// Extensible escape hatch for custom, embedded, or forked CDP engines.
    Custom(&'static str),
}

impl BrowserBackend {
    /// Human-readable backend identifier for diagnostics and telemetry.
    #[inline]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Chrome => "chrome",
            Self::Obscura => "obscura",
            Self::External => "external",
            Self::Custom(name) => name,
        }
    }

    /// Return the static [`BackendCapabilities`] descriptor for this backend.
    #[inline]
    pub const fn capabilities(self) -> BackendCapabilities {
        match self {
            Self::Chrome => BackendCapabilities::CHROME,
            Self::Obscura => BackendCapabilities::OBSCURA,
            Self::External | Self::Custom(_) => BackendCapabilities::CONSERVATIVE,
        }
    }
}

/// Static capability and workaround descriptor for a [`BrowserBackend`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackendCapabilities {
    /// Base post-load `content_wait` floor in milliseconds before an idle thin
    /// page may stop waiting. Obscura keeps the full 8 s D-048 floor because it
    /// can report network idle before an app's data fetch lands; Chrome sets
    /// this to `0` and uses [`Self::thin_page_quiet_exit`] instead.
    pub content_wait_base_ms: u64,
    /// Optional quiet period that allows an idle, non-mutating thin page to
    /// exit `content_wait` early without waiting out `CONTENT_WAIT_MS`.
    pub thin_page_quiet_exit: Option<Duration>,
    /// Whether `Page.navigate` may block synchronously until full document
    /// `load` (Obscura) rather than replying upon navigation commit (Chrome).
    pub synchronous_navigate: bool,
    /// Delay before the first readiness probe while `Page.navigate` is pending.
    pub pending_nav_probe_grace: Duration,
    /// Consecutive full probe timeouts before aborting `Page.navigate` as
    /// unresponsive (`h4ckf0r0day/obscura#1721`).
    pub unresponsive_probe_limit: u32,
    /// Whether `Emulation.setTimezoneOverride` must be followed by a JS
    /// readback probe (`Intl.DateTimeFormat().resolvedOptions().timeZone`) to
    /// guard against servers that return `Ok({})` while ignoring the override
    /// (Obscura v0.2.7).
    pub requires_timezone_verification: bool,
    /// Whether internal readiness and page-activity probes should run inside an
    /// anonymous isolated world (`Page.createIsolatedWorld` + `contextId`) to
    /// avoid touching main-world globals or triggering page JS traps.
    pub supports_isolated_world: bool,
    /// Whether `Browser.getWindowForTarget` / `Browser.setWindowBounds` are
    /// supported for aligning `window.outerWidth`/`outerHeight` with viewport.
    pub supports_window_bounds: bool,
    /// Whether `Target.setAutoAttach` is supported for propagating User-Agent
    /// overrides into out-of-process iframes (such as Cloudflare Turnstile).
    pub supports_child_frame_auto_attach: bool,
    /// Whether `Fetch.authRequired` proxy authentication hooks are supported.
    pub supports_proxy_auth_fetch: bool,
}

impl BackendCapabilities {
    /// Fast-path capability profile for direct-drive Chrome / Chromium.
    pub const CHROME: Self = Self {
        content_wait_base_ms: 0,
        thin_page_quiet_exit: Some(CHROME_THIN_PAGE_QUIET),
        synchronous_navigate: false,
        pending_nav_probe_grace: CHROME_PENDING_NAV_PROBE_GRACE,
        unresponsive_probe_limit: CHROME_UNRESPONSIVE_PROBE_LIMIT,
        requires_timezone_verification: false,
        supports_isolated_world: true,
        supports_window_bounds: true,
        supports_child_frame_auto_attach: true,
        supports_proxy_auth_fetch: true,
    };

    /// Capability profile for Obscura (`obscura serve`), isolating all D-048 /
    /// `#1721` / v0.2.7 timezone workarounds without penalizing Chrome.
    pub const OBSCURA: Self = Self {
        content_wait_base_ms: CONTENT_WAIT_MS,
        thin_page_quiet_exit: None,
        synchronous_navigate: true,
        pending_nav_probe_grace: PENDING_NAV_PROBE_GRACE,
        unresponsive_probe_limit: UNRESPONSIVE_PROBE_LIMIT,
        requires_timezone_verification: true,
        supports_isolated_world: false,
        supports_window_bounds: false,
        supports_child_frame_auto_attach: false,
        supports_proxy_auth_fetch: false,
    };

    /// Conservative profile for externally attached or unknown CDP endpoints.
    /// Keeps full D-048 / timezone verification / window alignment compatibility.
    pub const CONSERVATIVE: Self = Self {
        content_wait_base_ms: CONTENT_WAIT_MS,
        thin_page_quiet_exit: None,
        synchronous_navigate: true,
        pending_nav_probe_grace: PENDING_NAV_PROBE_GRACE,
        unresponsive_probe_limit: UNRESPONSIVE_PROBE_LIMIT,
        requires_timezone_verification: true,
        supports_isolated_world: false,
        supports_window_bounds: true,
        supports_child_frame_auto_attach: true,
        supports_proxy_auth_fetch: true,
    };

    /// Build the backend-tuned [`PendingNavTiming`] for `Page.navigate`.
    #[inline]
    pub(crate) const fn pending_nav_timing(self, allow_early_ready: bool) -> PendingNavTiming {
        PendingNavTiming {
            probe_grace: self.pending_nav_probe_grace,
            commit_probe_grace: READY_LOAD_GRACE,
            probe_interval: PENDING_NAV_PROBE_INTERVAL,
            probe_timeout: PENDING_NAV_PROBE_TIMEOUT,
            stop_loading_timeout: EARLY_STOP_LOADING_TIMEOUT,
            unresponsive_probe_limit: self.unresponsive_probe_limit,
            stable_loading_probes: STABLE_LOADING_PROBES,
            allow_early_ready,
        }
    }

    /// Pure decision function for whether post-load `content_wait` should keep
    /// waiting for a thin page under this backend's capability profile.
    #[inline]
    pub const fn should_extend_content_wait(
        self,
        elapsed: Duration,
        in_flight: bool,
        quiet: Duration,
    ) -> bool {
        if elapsed.as_millis() >= MAX_ACTIVE_CONTENT_WAIT_MS as u128 {
            return false;
        }
        if let Some(quiet_exit) = self.thin_page_quiet_exit {
            if !in_flight && quiet.as_nanos() >= quiet_exit.as_nanos() {
                return false;
            }
            if elapsed.as_millis() < CONTENT_WAIT_MS as u128 {
                return true;
            }
            return in_flight || quiet.as_nanos() < ACTIVE_EXTENSION_GRACE.as_nanos();
        }
        if elapsed.as_millis() < self.content_wait_base_ms as u128 {
            return true;
        }
        in_flight || quiet.as_nanos() < ACTIVE_EXTENSION_GRACE.as_nanos()
    }

    /// Reason the post-load wait is extending past the base window, or `None`
    /// when inside the base window or when stopping.
    #[inline]
    pub const fn content_wait_extension_reason(
        self,
        elapsed: Duration,
        in_flight: bool,
        quiet: Duration,
    ) -> Option<&'static str> {
        let base_ms = if self.content_wait_base_ms > 0 {
            self.content_wait_base_ms
        } else {
            CONTENT_WAIT_MS
        };
        if elapsed.as_millis() < base_ms as u128
            || elapsed.as_millis() >= MAX_ACTIVE_CONTENT_WAIT_MS as u128
        {
            return None;
        }
        let recent_dom = quiet.as_nanos() < ACTIVE_EXTENSION_GRACE.as_nanos();
        match (in_flight, recent_dom) {
            (true, true) => Some("requests+dom"),
            (true, false) => Some("requests"),
            (false, true) => Some("dom"),
            (false, false) => None,
        }
    }
}

/// Environment variable that explicitly opts in to automatic Obscura fallback
/// (`1`, `true`, `yes`, or `on`, case-insensitive). Defaults to `false` now
/// that Native Chrome has graduated over Obscura (`GRADUATED_OVER_OBSCURA`).
pub const OBSCURA_ALLOW_FALLBACK_ENV: &str = "RUSTSCRAPLING_ALLOW_OBSCURA_FALLBACK";

/// Structured event token emitted to stderr once per process when Obscura is
/// explicitly invoked.
pub const OBSCURA_DEPRECATION_EVENT: &str = "obscura_backend_deprecated";

static OBSCURA_DEPRECATION_EMITTED: AtomicBool = AtomicBool::new(false);

/// Unconditional default browser backend after Native Chrome graduation
/// (Phase A Obscura Deprecation).
#[inline]
pub const fn default_browser_backend() -> BrowserBackend {
    BrowserBackend::Chrome
}

/// Pure evaluation of whether Obscura fallback is enabled given an explicit
/// `--obscura-path` flag and the raw `RUSTSCRAPLING_ALLOW_OBSCURA_FALLBACK`
/// environment value. Defaults to `false` when neither is set.
#[inline]
pub fn is_obscura_fallback_enabled(explicit_obscura_path: bool, env_value: Option<&str>) -> bool {
    explicit_obscura_path || crate::sandbox::parse_env_opt_in(env_value)
}

/// Returns `true` ONLY when `RUSTSCRAPLING_ALLOW_OBSCURA_FALLBACK` is
/// explicitly set to a truthy value (`1`, `true`, `yes`, `on`, case-insensitive).
///
/// Defaults to `false` so Native Chrome is unconditionally the default browser
/// engine and automatic Obscura fallback/probing is skipped on the hot path.
#[inline]
pub fn obscura_fallback_allowed() -> bool {
    crate::sandbox::parse_env_opt_in(std::env::var(OBSCURA_ALLOW_FALLBACK_ENV).ok().as_deref())
}

/// Returns `true` when Obscura is explicitly opted in either via an explicit
/// `--obscura-path` argument or `RUSTSCRAPLING_ALLOW_OBSCURA_FALLBACK=1`.
#[inline]
pub fn obscura_fallback_allowed_for(explicit_obscura_path: Option<&Path>) -> bool {
    explicit_obscura_path.is_some() || obscura_fallback_allowed()
}

/// Format the structured deprecation notice emitted to stderr when Obscura is
/// explicitly invoked. Never written to stdout so JSON/Markdown output stays clean.
pub fn format_obscura_deprecation_notice(trigger: &str) -> String {
    format!(
        "rustscrapling: [DEPRECATED] event={OBSCURA_DEPRECATION_EVENT} trigger={trigger} message=\"Native Chrome has graduated over Obscura as the default browser engine; automatic Obscura fallback is disabled by default. Migrate off --obscura-path and {OBSCURA_ALLOW_FALLBACK_ENV}.\""
    )
}

fn emit_deprecation_with_flag(flag: &AtomicBool, trigger: &str, emit: impl FnOnce(&str)) -> bool {
    if flag.swap(true, Ordering::Relaxed) {
        return false;
    }
    let notice = format_obscura_deprecation_notice(trigger);
    emit(&notice);
    true
}

/// Emit a structured one-time Obscura deprecation notice to stderr (never
/// stdout). Returns `true` on the first emission in this process and `false`
/// on subsequent calls.
pub fn emit_obscura_deprecation_notice_once(trigger: &str) -> bool {
    emit_deprecation_with_flag(&OBSCURA_DEPRECATION_EMITTED, trigger, |notice| {
        eprintln!("{notice}");
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chrome_capabilities_isolate_obscura_workarounds() {
        let chrome = BrowserBackend::Chrome.capabilities();
        let obscura = BrowserBackend::Obscura.capabilities();

        assert_eq!(chrome.content_wait_base_ms, 0);
        assert_eq!(chrome.thin_page_quiet_exit, Some(CHROME_THIN_PAGE_QUIET));
        assert!(!chrome.synchronous_navigate);
        assert!(!chrome.requires_timezone_verification);
        assert!(chrome.supports_isolated_world);
        assert!(chrome.supports_window_bounds);
        assert!(chrome.supports_child_frame_auto_attach);
        assert!(chrome.supports_proxy_auth_fetch);

        assert_eq!(obscura.content_wait_base_ms, CONTENT_WAIT_MS);
        assert_eq!(obscura.thin_page_quiet_exit, None);
        assert!(obscura.synchronous_navigate);
        assert!(obscura.requires_timezone_verification);
        assert!(!obscura.supports_isolated_world);
        assert!(!obscura.supports_window_bounds);
        assert!(!obscura.supports_child_frame_auto_attach);
        assert!(!obscura.supports_proxy_auth_fetch);
    }

    #[test]
    fn chrome_exits_thin_page_wait_early_when_idle_and_quiet() {
        let chrome = BrowserBackend::Chrome.capabilities();
        let obscura = BrowserBackend::Obscura.capabilities();

        // At 2s with no in-flight requests and 1.5s quiet: Chrome exits early,
        // while Obscura keeps waiting for the full 8s D-048 base window.
        assert!(!chrome.should_extend_content_wait(
            Duration::from_secs(2),
            false,
            CHROME_THIN_PAGE_QUIET,
        ));
        assert!(obscura.should_extend_content_wait(
            Duration::from_secs(2),
            false,
            CHROME_THIN_PAGE_QUIET,
        ));

        // While requests are still in flight or quiet < 1.5s, Chrome keeps waiting.
        assert!(chrome.should_extend_content_wait(
            Duration::from_secs(2),
            true,
            CHROME_THIN_PAGE_QUIET,
        ));
        assert!(chrome.should_extend_content_wait(
            Duration::from_secs(2),
            false,
            Duration::from_millis(500),
        ));
    }

    #[test]
    fn pending_nav_timing_differs_between_chrome_and_obscura() {
        let chrome_timing = BrowserBackend::Chrome
            .capabilities()
            .pending_nav_timing(true);
        let obscura_timing = BrowserBackend::Obscura
            .capabilities()
            .pending_nav_timing(true);

        assert_eq!(chrome_timing.probe_grace, CHROME_PENDING_NAV_PROBE_GRACE);
        assert_eq!(
            chrome_timing.unresponsive_probe_limit,
            CHROME_UNRESPONSIVE_PROBE_LIMIT
        );
        assert_eq!(obscura_timing.probe_grace, PENDING_NAV_PROBE_GRACE);
        assert_eq!(
            obscura_timing.unresponsive_probe_limit,
            UNRESPONSIVE_PROBE_LIMIT
        );
        assert_eq!(obscura_timing, PendingNavTiming::DEFAULT);
    }

    #[test]
    fn custom_backend_is_extensible_and_conservative() {
        let custom = BrowserBackend::Custom("servo-cdp");
        assert_eq!(custom.name(), "servo-cdp");
        assert_eq!(custom.capabilities(), BackendCapabilities::CONSERVATIVE);
    }

    #[test]
    fn default_backend_is_unconditionally_chrome() {
        assert_eq!(default_browser_backend(), BrowserBackend::Chrome);
    }

    #[test]
    fn obscura_fallback_gate_defaults_false_and_honors_explicit_opt_in() {
        // Default path never auto-selects Obscura.
        assert!(!is_obscura_fallback_enabled(false, None));
        assert!(!is_obscura_fallback_enabled(false, Some("")));
        assert!(!is_obscura_fallback_enabled(false, Some("0")));
        assert!(!is_obscura_fallback_enabled(false, Some("false")));
        assert!(!is_obscura_fallback_enabled(false, Some("no")));
        assert!(!is_obscura_fallback_enabled(false, Some("off")));

        // Explicit env opt-in works cleanly.
        assert!(is_obscura_fallback_enabled(false, Some("1")));
        assert!(is_obscura_fallback_enabled(false, Some("true")));
        assert!(is_obscura_fallback_enabled(false, Some("YES")));
        assert!(is_obscura_fallback_enabled(false, Some(" on ")));

        // Explicit --obscura-path always works cleanly regardless of env var.
        assert!(is_obscura_fallback_enabled(true, None));
        assert!(is_obscura_fallback_enabled(true, Some("0")));
        assert!(obscura_fallback_allowed_for(Some(Path::new(
            "/tmp/obscura"
        ))));
    }

    #[test]
    fn obscura_deprecation_notice_is_structured_and_emits_once() {
        let flag = AtomicBool::new(false);
        let mut emitted = Vec::new();
        assert!(emit_deprecation_with_flag(
            &flag,
            "explicit_obscura_path",
            |msg| emitted.push(msg.to_owned()),
        ));
        assert!(!emit_deprecation_with_flag(
            &flag,
            "explicit_obscura_path",
            |msg| emitted.push(msg.to_owned()),
        ));
        assert_eq!(emitted.len(), 1);
        assert!(emitted[0].contains("[DEPRECATED]"));
        assert!(emitted[0].contains("event=obscura_backend_deprecated"));
        assert!(emitted[0].contains("trigger=explicit_obscura_path"));
        assert!(emitted[0].contains(OBSCURA_ALLOW_FALLBACK_ENV));
    }
}
