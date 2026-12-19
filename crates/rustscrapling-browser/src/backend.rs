//! Browser backend abstraction and capability descriptors (De-Obscura Phase 2).
//!
//! Isolates engine-specific workarounds (such as Obscura's D-048 8 s content
//! wait floor, `#1721` synchronous-navigation hang probe tuning, and
//! `Emulation.setTimezoneOverride` silent-accept verification) behind an
//! explicit [`BrowserBackend`] / [`BackendCapabilities`] descriptor so direct
//! Chrome CDP sessions take the fast path without paying Obscura penalties.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use crate::content_wait::{ACTIVE_EXTENSION_GRACE, MAX_ACTIVE_CONTENT_WAIT_MS};
use crate::nav_ready::{
    PendingNavTiming, CHROME_READY_LOAD_GRACE, CHROME_READY_POLL_INTERVAL,
    EARLY_STOP_LOADING_TIMEOUT, PENDING_NAV_PROBE_GRACE, PENDING_NAV_PROBE_INTERVAL,
    PENDING_NAV_PROBE_TIMEOUT, STABLE_LOADING_PROBES, UNRESPONSIVE_PROBE_LIMIT,
};
use crate::{CONTENT_WAIT_MS, READY_LOAD_GRACE, READY_POLL_INTERVAL};

/// Quiet window (no in-flight data/script/stylesheet requests, no DOM/text
/// mutations, no main-frame navigation) after which a direct Chrome session can
/// exit thin-page `content_wait` early without paying Obscura's 8 s D-048 floor.
/// Stays above `CHROME_SPA_HYDRATION_GRACE` (600 ms) so late-hydrated SPAs
/// still have their full hydration window, while letting static/clean pages
/// finish in <1.5 s end-to-end.
pub const CHROME_THIN_PAGE_QUIET: Duration = Duration::from_millis(900);

/// Quiet window for a page that shows next to nothing yet
/// (`< `[`EMPTY_PAGE_TEXT`]). Such a page is a typed failure when read, so
/// leaving early gains nothing: jma.go.jp/bosai/forecast/ stays still and blank
/// for 1.1 s between its shell and its data (#486).
pub const EMPTY_PAGE_QUIET: Duration = Duration::from_millis(2_500);

/// Non-whitespace characters below which a page counts as still empty, such as
/// a bare "Loading…".
pub const EMPTY_PAGE_TEXT: u64 = 20;

/// Probe grace period for direct Chrome navigations. Chrome answers
/// `Page.navigate` as soon as the navigation commits rather than holding it
/// open until full `load`, so a slightly longer grace avoids unnecessary
/// `Runtime.evaluate` probes on slow-to-commit pages.
pub const CHROME_PENDING_NAV_PROBE_GRACE: Duration = Duration::from_secs(4);

/// Consecutive probe timeouts before declaring a direct Chrome session
/// unresponsive during `Page.navigate`. Slightly higher than Obscura's `#1721`
/// threshold (6) to avoid false positives during heavy renderer GC/WASM pauses.
pub const CHROME_UNRESPONSIVE_PROBE_LIMIT: u32 = 8;

/// Quiet window for an external Lightpanda 1.0 CDP session before exiting
/// thin-page `content_wait` early.
pub const LIGHTPANDA_THIN_PAGE_QUIET: Duration = Duration::from_millis(600);

/// Probe grace period for external Lightpanda 1.0 CDP navigations.
pub const LIGHTPANDA_PENDING_NAV_PROBE_GRACE: Duration = Duration::from_secs(3);

/// Consecutive probe timeouts before declaring a Lightpanda 1.0 CDP session
/// unresponsive during `Page.navigate`.
pub const LIGHTPANDA_UNRESPONSIVE_PROBE_LIMIT: u32 = 6;

/// Environment variable specifying an external Lightpanda 1.0 CDP endpoint URL.
/// Defaults to [`DEFAULT_LIGHTPANDA_CDP_URL`] (`http://127.0.0.1:9222`).
pub const LIGHTPANDA_CDP_URL_ENV: &str = "RUSTSCRAPLING_LIGHTPANDA_CDP_URL";

/// Environment variable pointing to an opt-in external Lightpanda binary path.
/// Lightpanda is AGPL-3.0 and is never bundled, linked, or auto-downloaded.
pub const LIGHTPANDA_PATH_ENV: &str = "RUSTSCRAPLING_LIGHTPANDA_PATH";

/// Default external CDP endpoint URL for a user-managed Lightpanda 1.0 server.
pub const DEFAULT_LIGHTPANDA_CDP_URL: &str = "http://127.0.0.1:9222";

/// Estimated per-slot RSS weight (MiB) for direct-drive Chrome / Chromium.
pub const CHROME_ESTIMATED_RSS_MIB: u64 = 250;

/// Estimated per-slot RSS weight (MiB) for an external Lightpanda 1.0 CDP session.
pub const LIGHTPANDA_ESTIMATED_RSS_MIB: u64 = 40;

/// Estimated per-slot RSS weight (MiB) for an Obscura session.
pub const OBSCURA_ESTIMATED_RSS_MIB: u64 = 180;

/// Conservative estimated per-slot RSS weight (MiB) for unknown/external CDP engines.
pub const EXTERNAL_ESTIMATED_RSS_MIB: u64 = 250;

/// Convenience alias for callers referencing the backend kind enum.
pub type BrowserBackendKind = BrowserBackend;

/// Automatic fallback policy metadata describing when a lightweight backend
/// should escalate to Native Chrome (e.g., on WAF/Turnstile challenges or
/// layout/rendering gaps).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChromeFallbackPolicy {
    /// Automatically escalate to Native Chrome when a WAF or bot challenge is detected.
    pub fallback_on_waf: bool,
    /// Automatically escalate to Native Chrome when a page exhibits a render/hydration gap.
    pub fallback_on_render_gap: bool,
    /// Automatically escalate to Native Chrome when the request requires a CDP method
    /// unsupported by the lightweight backend.
    pub fallback_on_unsupported_cdp: bool,
    /// Target backend for automatic escalation, or `None` when no escalation applies.
    pub target: Option<BrowserBackend>,
}

impl ChromeFallbackPolicy {
    /// No automatic fallback (used by Native Chrome and generic external endpoints).
    pub const NONE: Self = Self {
        fallback_on_waf: false,
        fallback_on_render_gap: false,
        fallback_on_unsupported_cdp: false,
        target: None,
    };

    /// Lightpanda 1.0 policy: escalate automatically to Native Chrome on WAF
    /// challenges, rendering/hydration gaps, or unsupported Chrome-only CDP methods.
    pub const LIGHTPANDA_TO_CHROME: Self = Self {
        fallback_on_waf: true,
        fallback_on_render_gap: true,
        fallback_on_unsupported_cdp: true,
        target: Some(BrowserBackend::Chrome),
    };
}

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
    /// Obscura (`obscura serve`) CDP server (deprecated; opt-in only).
    Obscura,
    /// Opt-in external Lightpanda 1.0 CDP server connected purely over CDP.
    /// Lightpanda is AGPL-3.0 and is never bundled, linked, or auto-downloaded.
    Lightpanda,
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
            Self::Lightpanda => "lightpanda",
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
            Self::Lightpanda => BackendCapabilities::LIGHTPANDA,
            Self::External | Self::Custom(_) => BackendCapabilities::CONSERVATIVE,
        }
    }

    /// Returns `true` when this backend must only be driven over an external
    /// CDP connection (never bundled or linked in-process).
    #[inline]
    pub const fn is_external_cdp_only(self) -> bool {
        matches!(self, Self::Lightpanda | Self::External)
    }

    /// Estimated per-slot RSS weight in MiB for memory-tier pool scheduling.
    #[inline]
    pub const fn estimated_rss_mib(self) -> u64 {
        match self {
            Self::Chrome => CHROME_ESTIMATED_RSS_MIB,
            Self::Lightpanda => LIGHTPANDA_ESTIMATED_RSS_MIB,
            Self::Obscura => OBSCURA_ESTIMATED_RSS_MIB,
            Self::External | Self::Custom(_) => EXTERNAL_ESTIMATED_RSS_MIB,
        }
    }

    /// Automatic Chrome fallback policy metadata for this backend.
    #[inline]
    pub const fn fallback_policy(self) -> ChromeFallbackPolicy {
        match self {
            Self::Lightpanda => ChromeFallbackPolicy::LIGHTPANDA_TO_CHROME,
            Self::Chrome | Self::Obscura | Self::External | Self::Custom(_) => {
                ChromeFallbackPolicy::NONE
            }
        }
    }

    /// Returns `true` when this backend should automatically fall back to
    /// Native Chrome upon hitting a WAF challenge or rendering/hydration gap.
    #[inline]
    pub const fn should_fallback_to_chrome_on_waf_or_render_gap(self) -> bool {
        let policy = self.fallback_policy();
        policy.fallback_on_waf && policy.fallback_on_render_gap
    }
}

/// Free-function helper mirroring
/// [`BrowserBackend::should_fallback_to_chrome_on_waf_or_render_gap`].
#[inline]
pub const fn should_fallback_to_chrome_on_waf_or_render_gap(backend: BrowserBackend) -> bool {
    backend.should_fallback_to_chrome_on_waf_or_render_gap()
}

/// Pure resolver for the external Lightpanda 1.0 CDP endpoint URL.
///
/// Precedence:
/// 1. Explicit caller URL (`explicit_url`, trimmed if non-empty)
/// 2. `RUSTSCRAPLING_LIGHTPANDA_CDP_URL` (`env_value`, trimmed if non-empty)
/// 3. [`DEFAULT_LIGHTPANDA_CDP_URL`] (`http://127.0.0.1:9222`)
pub fn resolve_lightpanda_cdp_url(explicit_url: Option<&str>, env_value: Option<&str>) -> String {
    if let Some(url) = explicit_url.map(str::trim).filter(|u| !u.is_empty()) {
        return url.to_owned();
    }
    if let Some(url) = env_value.map(str::trim).filter(|u| !u.is_empty()) {
        return url.to_owned();
    }
    DEFAULT_LIGHTPANDA_CDP_URL.to_owned()
}

/// Resolve the external Lightpanda 1.0 CDP endpoint URL from an optional
/// explicit override, falling back to `RUSTSCRAPLING_LIGHTPANDA_CDP_URL` and
/// then [`DEFAULT_LIGHTPANDA_CDP_URL`].
pub fn lightpanda_cdp_url(explicit_url: Option<&str>) -> String {
    let env_val = std::env::var(LIGHTPANDA_CDP_URL_ENV).ok();
    resolve_lightpanda_cdp_url(explicit_url, env_val.as_deref())
}

/// Validate and normalize an external Lightpanda CDP endpoint URL.
/// Accepts `http://`, `https://`, `ws://`, or `wss://` with a non-empty authority.
pub fn validate_lightpanda_cdp_url(url: &str) -> Result<String, String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("Lightpanda CDP URL must not be empty".to_owned());
    }
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .or_else(|| trimmed.strip_prefix("ws://"))
        .or_else(|| trimmed.strip_prefix("wss://"))
        .ok_or_else(|| {
            format!(
                "Lightpanda CDP URL '{trimmed}' must start with http://, https://, ws://, or wss://"
            )
        })?;
    let host_port = rest.split('/').next().unwrap_or("");
    if host_port.is_empty() || host_port.starts_with(':') {
        return Err(format!(
            "Lightpanda CDP URL '{trimmed}' is missing a valid host"
        ));
    }
    Ok(trimmed.trim_end_matches('/').to_owned())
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
    /// Whether the post-commit wait uses the short probe cadence and the
    /// rich-stable exit. Needs a server that replies to `Page.navigate` at the
    /// commit and reports its requests as they happen.
    pub fast_post_commit_readiness: bool,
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
        fast_post_commit_readiness: true,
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
        fast_post_commit_readiness: false,
        supports_window_bounds: false,
        supports_child_frame_auto_attach: false,
        supports_proxy_auth_fetch: false,
    };

    /// Fast, lightweight capability profile for an opt-in external Lightpanda 1.0
    /// CDP server. Skips Chrome-only window bounds, OOPIF Turnstile auto-attach,
    /// and `Fetch.authRequired` proxy hooks; WAF challenges and render gaps
    /// automatically escalate to Native Chrome via [`ChromeFallbackPolicy`].
    pub const LIGHTPANDA: Self = Self {
        content_wait_base_ms: 0,
        thin_page_quiet_exit: Some(LIGHTPANDA_THIN_PAGE_QUIET),
        synchronous_navigate: false,
        pending_nav_probe_grace: LIGHTPANDA_PENDING_NAV_PROBE_GRACE,
        unresponsive_probe_limit: LIGHTPANDA_UNRESPONSIVE_PROBE_LIMIT,
        requires_timezone_verification: true,
        supports_isolated_world: false,
        fast_post_commit_readiness: true,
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
        fast_post_commit_readiness: false,
        supports_window_bounds: true,
        supports_child_frame_auto_attach: true,
        supports_proxy_auth_fetch: true,
    };

    /// Grace before the first post-commit readiness probe, and the interval
    /// between probes.
    #[inline]
    pub(crate) const fn post_commit_probe_timing(self) -> (Duration, Duration) {
        if self.fast_post_commit_readiness {
            (CHROME_READY_LOAD_GRACE, CHROME_READY_POLL_INTERVAL)
        } else {
            (READY_LOAD_GRACE, READY_POLL_INTERVAL)
        }
    }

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

    /// Quiet period after which an idle thin page showing `text` characters may
    /// stop waiting, or `None` when this backend keeps the base window.
    #[inline]
    pub const fn quiet_exit(self, text: Option<u64>) -> Option<Duration> {
        match (self.thin_page_quiet_exit, text) {
            (None, _) => None,
            (Some(quiet), Some(len)) if len >= EMPTY_PAGE_TEXT => Some(quiet),
            (Some(_), _) => Some(EMPTY_PAGE_QUIET),
        }
    }

    /// Pure decision function for whether post-load `content_wait` should keep
    /// waiting for a thin page under this backend's capability profile.
    #[inline]
    pub const fn should_extend_content_wait(
        self,
        text: Option<u64>,
        elapsed: Duration,
        in_flight: bool,
        quiet: Duration,
    ) -> bool {
        if elapsed.as_millis() >= MAX_ACTIVE_CONTENT_WAIT_MS as u128 {
            return false;
        }
        if let Some(quiet_exit) = self.quiet_exit(text) {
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

/// Current Obscura deprecation lifecycle phase (Phase B readiness: strictly
/// opt-in only, telemetry-tracked, ready for removal).
pub const OBSCURA_DEPRECATION_PHASE: &str = "phase_b_removal_ready";

/// Planned removal milestone surfaced in Obscura deprecation telemetry.
pub const OBSCURA_REMOVAL_TARGET: &str = "next_minor_release";

static OBSCURA_DEPRECATION_EMITTED: AtomicBool = AtomicBool::new(false);
static OBSCURA_OPT_IN_INVOCATIONS: AtomicU64 = AtomicU64::new(0);

/// Structured Phase B deprecation telemetry snapshot for Obscura opt-in usage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObscuraDeprecationTelemetry {
    pub phase: &'static str,
    pub removal_target: &'static str,
    pub event: &'static str,
    pub trigger: String,
    pub invocations: u64,
    pub fallback_env_allowed: bool,
}

/// Total number of explicit Obscura opt-in invocations observed in this process.
#[inline]
pub fn obscura_opt_in_invocations() -> u64 {
    OBSCURA_OPT_IN_INVOCATIONS.load(Ordering::Relaxed)
}

/// Build a structured Phase B deprecation telemetry snapshot for diagnostics
/// and migration tracking.
pub fn obscura_deprecation_telemetry(trigger: &str) -> ObscuraDeprecationTelemetry {
    ObscuraDeprecationTelemetry {
        phase: OBSCURA_DEPRECATION_PHASE,
        removal_target: OBSCURA_REMOVAL_TARGET,
        event: OBSCURA_DEPRECATION_EVENT,
        trigger: trigger.to_owned(),
        invocations: obscura_opt_in_invocations(),
        fallback_env_allowed: obscura_fallback_allowed(),
    }
}

/// Enforce Phase B strict opt-in gate for Obscura execution.
///
/// Succeeds only when `--obscura-path` is explicitly provided or
/// `RUSTSCRAPLING_ALLOW_OBSCURA_FALLBACK=1` is set; otherwise returns a clear
/// migration error message.
pub fn require_obscura_opt_in(explicit_obscura_path: Option<&Path>) -> Result<(), &'static str> {
    if obscura_fallback_allowed_for(explicit_obscura_path) {
        Ok(())
    } else {
        Err("Obscura is deprecated (Phase B) and disabled by default; pass --obscura-path or set RUSTSCRAPLING_ALLOW_OBSCURA_FALLBACK=1 to opt in explicitly")
    }
}

/// Unconditional default browser backend after Native Chrome graduation
/// (Phase A/B Obscura Deprecation).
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
        "rustscrapling: [DEPRECATED] event={OBSCURA_DEPRECATION_EVENT} phase={OBSCURA_DEPRECATION_PHASE} removal_target={OBSCURA_REMOVAL_TARGET} trigger={trigger} message=\"Native Chrome has graduated over Obscura as the default browser engine; automatic Obscura fallback is disabled by default. Migrate off --obscura-path and {OBSCURA_ALLOW_FALLBACK_ENV}.\""
    )
}

fn emit_deprecation_with_flag(
    flag: &AtomicBool,
    counter: &AtomicU64,
    trigger: &str,
    emit: impl FnOnce(&str),
) -> bool {
    counter.fetch_add(1, Ordering::Relaxed);
    if flag.swap(true, Ordering::Relaxed) {
        return false;
    }
    let notice = format_obscura_deprecation_notice(trigger);
    emit(&notice);
    true
}

/// Emit a structured one-time Obscura deprecation notice to stderr (never
/// stdout) and increment the process-wide Phase B opt-in invocation counter.
/// Returns `true` on the first emission in this process and `false` on
/// subsequent calls.
pub fn emit_obscura_deprecation_notice_once(trigger: &str) -> bool {
    emit_deprecation_with_flag(
        &OBSCURA_DEPRECATION_EMITTED,
        &OBSCURA_OPT_IN_INVOCATIONS,
        trigger,
        |notice| {
            eprintln!("{notice}");
        },
    )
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
    fn fast_post_commit_readiness_covers_chrome_and_lightpanda_only() {
        let fast = (CHROME_READY_LOAD_GRACE, CHROME_READY_POLL_INTERVAL);
        let slow = (READY_LOAD_GRACE, READY_POLL_INTERVAL);
        for (backend, enabled, timing) in [
            (BrowserBackend::Chrome, true, fast),
            (BrowserBackend::Lightpanda, true, fast),
            (BrowserBackend::Obscura, false, slow),
            (BrowserBackend::External, false, slow),
            (BrowserBackend::Custom("servo-cdp"), false, slow),
        ] {
            let capabilities = backend.capabilities();
            assert_eq!(
                capabilities.fast_post_commit_readiness, enabled,
                "{backend:?}"
            );
            assert_eq!(
                capabilities.post_commit_probe_timing(),
                timing,
                "{backend:?}"
            );
        }
    }

    #[test]
    fn chrome_exits_thin_page_wait_early_when_idle_and_quiet() {
        let chrome = BrowserBackend::Chrome.capabilities();
        let obscura = BrowserBackend::Obscura.capabilities();

        // At 2s with no in-flight requests and 1.5s quiet: Chrome exits early,
        // while Obscura keeps waiting for the full 8s D-048 base window.
        assert!(!chrome.should_extend_content_wait(
            Some(45),
            Duration::from_secs(2),
            false,
            CHROME_THIN_PAGE_QUIET,
        ));
        assert!(obscura.should_extend_content_wait(
            Some(45),
            Duration::from_secs(2),
            false,
            CHROME_THIN_PAGE_QUIET,
        ));

        // While requests are still in flight or quiet < 1.5s, Chrome keeps waiting.
        assert!(chrome.should_extend_content_wait(
            Some(45),
            Duration::from_secs(2),
            true,
            CHROME_THIN_PAGE_QUIET,
        ));
        assert!(chrome.should_extend_content_wait(
            Some(45),
            Duration::from_secs(2),
            false,
            Duration::from_millis(500),
        ));
    }

    #[test]
    fn a_still_empty_page_is_given_longer_than_a_short_one() {
        for caps in [
            BrowserBackend::Chrome.capabilities(),
            BrowserBackend::Lightpanda.capabilities(),
        ] {
            let waits = |text, quiet| {
                caps.should_extend_content_wait(text, Duration::from_secs(3), false, quiet)
            };
            for empty in [None, Some(0), Some(EMPTY_PAGE_TEXT - 1)] {
                assert!(waits(empty, EMPTY_PAGE_QUIET - Duration::from_millis(1)));
                assert!(!waits(empty, EMPTY_PAGE_QUIET));
            }
            assert!(!waits(Some(EMPTY_PAGE_TEXT), CHROME_THIN_PAGE_QUIET));
        }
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
        let counter = AtomicU64::new(0);
        let mut emitted = Vec::new();
        assert!(emit_deprecation_with_flag(
            &flag,
            &counter,
            "explicit_obscura_path",
            |msg| emitted.push(msg.to_owned()),
        ));
        assert!(!emit_deprecation_with_flag(
            &flag,
            &counter,
            "explicit_obscura_path",
            |msg| emitted.push(msg.to_owned()),
        ));
        assert_eq!(counter.load(Ordering::Relaxed), 2);
        assert_eq!(emitted.len(), 1);
        assert!(emitted[0].contains("[DEPRECATED]"));
        assert!(emitted[0].contains("event=obscura_backend_deprecated"));
        assert!(emitted[0].contains("phase=phase_b_removal_ready"));
        assert!(emitted[0].contains("removal_target=next_minor_release"));
        assert!(emitted[0].contains("trigger=explicit_obscura_path"));
        assert!(emitted[0].contains(OBSCURA_ALLOW_FALLBACK_ENV));
    }

    #[test]
    fn lightpanda_backend_is_external_cdp_only_with_chrome_fallback_policy() {
        let lp = BrowserBackend::Lightpanda;
        assert_eq!(lp.name(), "lightpanda");
        assert!(lp.is_external_cdp_only());
        assert!(!BrowserBackend::Chrome.is_external_cdp_only());
        assert!(!BrowserBackend::Obscura.is_external_cdp_only());
        assert!(BrowserBackend::External.is_external_cdp_only());

        assert_eq!(lp.estimated_rss_mib(), LIGHTPANDA_ESTIMATED_RSS_MIB);
        assert_eq!(
            BrowserBackend::Chrome.estimated_rss_mib(),
            CHROME_ESTIMATED_RSS_MIB
        );
        assert!(lp.estimated_rss_mib() < BrowserBackend::Chrome.estimated_rss_mib());

        // Fallback policy metadata
        assert!(lp.should_fallback_to_chrome_on_waf_or_render_gap());
        assert!(should_fallback_to_chrome_on_waf_or_render_gap(lp));
        assert!(!BrowserBackend::Chrome.should_fallback_to_chrome_on_waf_or_render_gap());
        assert!(!BrowserBackend::Obscura.should_fallback_to_chrome_on_waf_or_render_gap());
        assert_eq!(
            lp.fallback_policy(),
            ChromeFallbackPolicy::LIGHTPANDA_TO_CHROME
        );
        assert_eq!(lp.fallback_policy().target, Some(BrowserBackend::Chrome));

        // Capabilities: fast thin-page exit, no Chrome-only hooks
        let caps = lp.capabilities();
        assert_eq!(caps.content_wait_base_ms, 0);
        assert_eq!(caps.thin_page_quiet_exit, Some(LIGHTPANDA_THIN_PAGE_QUIET));
        assert!(!caps.synchronous_navigate);
        assert!(!caps.supports_window_bounds);
        assert!(!caps.supports_child_frame_auto_attach);
        assert!(!caps.supports_proxy_auth_fetch);
    }

    #[test]
    fn lightpanda_cdp_url_resolution_and_validation() {
        assert_eq!(
            resolve_lightpanda_cdp_url(None, None),
            DEFAULT_LIGHTPANDA_CDP_URL
        );
        assert_eq!(
            resolve_lightpanda_cdp_url(Some("   "), Some("")),
            DEFAULT_LIGHTPANDA_CDP_URL
        );
        assert_eq!(
            resolve_lightpanda_cdp_url(None, Some("http://127.0.0.1:9333")),
            "http://127.0.0.1:9333"
        );
        assert_eq!(
            resolve_lightpanda_cdp_url(
                Some("ws://127.0.0.1:9444/devtools/browser"),
                Some("http://127.0.0.1:9333")
            ),
            "ws://127.0.0.1:9444/devtools/browser"
        );

        assert_eq!(
            validate_lightpanda_cdp_url("http://127.0.0.1:9222/").unwrap(),
            "http://127.0.0.1:9222"
        );
        assert_eq!(
            validate_lightpanda_cdp_url("ws://localhost:9222").unwrap(),
            "ws://localhost:9222"
        );
        assert!(validate_lightpanda_cdp_url("").is_err());
        assert!(validate_lightpanda_cdp_url("ftp://127.0.0.1:9222").is_err());
        assert!(validate_lightpanda_cdp_url("http://:9222").is_err());
    }

    #[test]
    fn obscura_phase_b_telemetry_and_strict_opt_in_gate() {
        let telemetry = obscura_deprecation_telemetry("unit_test");
        assert_eq!(telemetry.phase, OBSCURA_DEPRECATION_PHASE);
        assert_eq!(telemetry.removal_target, OBSCURA_REMOVAL_TARGET);
        assert_eq!(telemetry.event, OBSCURA_DEPRECATION_EVENT);
        assert_eq!(telemetry.trigger, "unit_test");

        assert!(require_obscura_opt_in(Some(Path::new("/usr/local/bin/obscura"))).is_ok());
    }
}
