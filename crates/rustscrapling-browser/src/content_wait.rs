//! Activity-aware post-load content wait (#38, #98, D-048, D-056, D-059).
//!
//! Keeps the base `CONTENT_WAIT_MS` (8 s) window so engines that report network
//! idle early (Obscura, D-048) never cut off an app's data fetch, and extends
//! past 8 s (up to `MAX_ACTIVE_CONTENT_WAIT_MS`, bounded by the caller's
//! overall navigation deadline) **only** while genuine in-flight data/script/
//! stylesheet requests, main-frame navigation, or recent DOM/text mutations are
//! observed. Deliberately does **not** wrap `globalThis.setTimeout` so
//! `setTimeout.toString()` stays `[native code]` and never introduces a bot-
//! detection fingerprint.

use crate::{BrowserBackend, BrowserPage, CONTENT_WAIT_MS, THIN_PAGE_TEXT};
use serde_json::Value;
use std::time::Duration;

/// Hard upper bound for an active thin page wait, well inside the 30 s budget (#98).
pub(crate) const MAX_ACTIVE_CONTENT_WAIT_MS: u64 = 18_000;
const MAX_ACTIVE_CONTENT_WAIT: Duration = Duration::from_millis(MAX_ACTIVE_CONTENT_WAIT_MS);
const CONTENT_WAIT_BASE: Duration = Duration::from_millis(CONTENT_WAIT_MS);
/// Grace period after the base 8 s wait while recent DOM/network activity settles.
pub(crate) const ACTIVE_EXTENSION_GRACE: Duration = Duration::from_millis(2_500);
/// Minimum non-whitespace rendered text on an embedded-Turnstile landing page
/// before allowing early exit ahead of the 8 s `CONTENT_WAIT_MS` window (#110).
/// Keeps empty SPA shells (`<div id="root"></div>`) on the full 8 s wait.
pub(crate) const EMBEDDED_TURNSTILE_MIN_TEXT: u64 = 20;
/// Quiet period (no in-flight requests, no DOM node changes, no text changes,
/// no main-frame navigation) required to finish early on a settled, non-empty
/// embedded-Turnstile page such as `nowsecure.nl` (#110).
pub(crate) const EMBEDDED_TURNSTILE_QUIET: Duration = Duration::from_millis(2_500);

/// Minimum non-whitespace text length for Chrome to treat a page as rich and
/// exit content wait immediately once stabilized (zero D-048 8 s tax).
pub const CHROME_RICH_FAST_EXIT_TEXT: u64 = 400;
/// Minimum elapsed hydration grace on Chrome before exiting an empty/very-thin
/// SPA shell (`text < THIN_PAGE_TEXT`), so late-hydrated SPAs that kick off a
/// microtask/fetch right after `load` are still caught.
pub const CHROME_SPA_HYDRATION_GRACE: Duration = Duration::from_millis(600);
/// Tighter post-load poll cadence for direct Chrome sessions so stabilized
/// pages exit within ~80 ms instead of waiting a full 300 ms Obscura tick.
pub const CHROME_CONTENT_POLL: Duration = Duration::from_millis(80);

/// Pure verdict from [`evaluate_content_readiness`] describing whether
/// post-load content wait should exit immediately or continue polling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FastExitVerdict {
    /// Rich content (`>= THIN_PAGE_TEXT` or `>= CHROME_RICH_FAST_EXIT_TEXT`) is
    /// already rendered and stable: exit immediately without paying D-048.
    ExitRich,
    /// Chrome thin/short page is idle (no in-flight requests, no DOM mutations)
    /// and has exceeded its quiet exit window.
    ExitSettled,
    /// Hard upper bound or base deadline reached with no active work.
    ExitBudget,
    /// Empty or mutating SPA shell still hydrating: keep waiting.
    WaitHydration,
    /// Data/script/stylesheet requests are still in flight: keep waiting.
    WaitInFlight,
    /// Backend requires the full D-048 base floor (Obscura / Conservative).
    WaitBaseFloor,
}

impl FastExitVerdict {
    /// Returns `true` when content wait may stop now.
    #[inline]
    pub const fn should_exit(self) -> bool {
        matches!(self, Self::ExitRich | Self::ExitSettled | Self::ExitBudget)
    }
}

/// Evaluate whether post-load content wait can exit cleanly for `backend`.
///
/// Direct Chrome sessions exit immediately once rich content stabilizes (never
/// paying Obscura's 8 s D-048 floor), while still waiting for late-hydrated
/// SPAs whose DOM is empty/mutating or whose data/script fetches are in flight.
#[inline]
pub fn evaluate_content_readiness(
    backend: BrowserBackend,
    elapsed: Duration,
    snap: PageActivity,
    last_nodes: Option<u64>,
    in_flight: bool,
    quiet: Duration,
) -> FastExitVerdict {
    if elapsed >= MAX_ACTIVE_CONTENT_WAIT {
        return FastExitVerdict::ExitBudget;
    }

    let nodes_mutating = match (snap.nodes, last_nodes) {
        (Some(cur), Some(prev)) => cur != prev,
        _ => false,
    };
    let text = match snap.text {
        Some(len) => {
            if len >= CHROME_RICH_FAST_EXIT_TEXT || (len >= THIN_PAGE_TEXT && !nodes_mutating) {
                return FastExitVerdict::ExitRich;
            }
            len
        }
        None => 0,
    };

    let caps = backend.capabilities();
    if let Some(quiet_exit) = caps.quiet_exit(snap.text) {
        // Direct Chrome fast-exit path: never pay Obscura's 8 s D-048 floor,
        // but protect late-hydrated SPAs (empty shell, mutating DOM, or
        // in-flight requests).
        if in_flight {
            return FastExitVerdict::WaitInFlight;
        }
        if nodes_mutating || (text < THIN_PAGE_TEXT && elapsed < CHROME_SPA_HYDRATION_GRACE) {
            return FastExitVerdict::WaitHydration;
        }
        if quiet >= quiet_exit {
            return FastExitVerdict::ExitSettled;
        }
        if elapsed >= CONTENT_WAIT_BASE && quiet >= ACTIVE_EXTENSION_GRACE {
            return FastExitVerdict::ExitBudget;
        }
        return FastExitVerdict::WaitHydration;
    }

    // Obscura / Conservative: preserve the full D-048 base floor.
    if elapsed < Duration::from_millis(caps.content_wait_base_ms) {
        return FastExitVerdict::WaitBaseFloor;
    }
    if in_flight {
        return FastExitVerdict::WaitInFlight;
    }
    if nodes_mutating || quiet < ACTIVE_EXTENSION_GRACE {
        return FastExitVerdict::WaitHydration;
    }
    FastExitVerdict::ExitBudget
}

/// Pure gate for early exit on a settled, non-empty embedded-Turnstile page (#110).
/// Generic pages without an embedded Turnstile script keep the full D-048 window.
pub(crate) fn should_stop_embedded_turnstile_wait(
    embedded_turnstile: bool,
    text_len: Option<u64>,
    in_flight: bool,
    quiet: Duration,
) -> bool {
    embedded_turnstile
        && !in_flight
        && text_len.is_some_and(|len| len >= EMBEDDED_TURNSTILE_MIN_TEXT)
        && quiet >= EMBEDDED_TURNSTILE_QUIET
}

/// Rendered text length of the page's main region (`<main>` or `role=main`),
/// or of the body when it has none, paired with total element node count so
/// ongoing DOM mutations keep the wait active. Navigation and footers sit
/// outside `<main>`, so an app still loading its content reads as thin.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PageActivity {
    pub text: Option<u64>,
    pub nodes: Option<u64>,
}

const ACTIVITY_SNAPSHOT_EXPRESSION: &str = "(() => { \
  const m = document.querySelector('main, [role=main]'); \
  const t = (m || document.body || {}).innerText || ''; \
  let text = 0; \
  for (let i = 0; i < t.length; i++) { \
    const ch = t.charCodeAt(i); \
    if (ch > 32 && ch !== 160 && ch !== 12288 && ++text >= 1024) break; \
  } \
  const nodes = document.getElementsByTagName('*').length; \
  return [text, nodes]; \
})()";

/// Snapshot main-region non-whitespace text length and DOM element count.
/// Uses an anonymous isolated world on backends that support it (Chrome) to
/// avoid touching main-world globals or triggering page JS traps.
pub(crate) async fn page_activity_snapshot(page: &BrowserPage) -> PageActivity {
    let eval_result = if page.capabilities().supports_isolated_world {
        page.evaluate_isolated_or_fallback(ACTIVITY_SNAPSHOT_EXPRESSION)
            .await
    } else {
        page.evaluate(ACTIVITY_SNAPSHOT_EXPRESSION).await
    };
    let Ok(value) = eval_result else {
        return PageActivity::default();
    };
    // Obscura answers numbers as floats (`1505.0`), Chrome as integers.
    if let Some(len) = value.as_f64() {
        return PageActivity {
            text: Some(len.max(0.0) as u64),
            nodes: None,
        };
    }
    let Some(arr) = value.as_array() else {
        return PageActivity::default();
    };
    let text = arr
        .first()
        .and_then(Value::as_f64)
        .map(|v| v.max(0.0) as u64);
    let nodes = arr
        .get(1)
        .and_then(Value::as_f64)
        .map(|v| v.max(0.0) as u64);
    PageActivity { text, nodes }
}

/// Reason the post-load wait is extending past the base `CONTENT_WAIT_MS` (8 s)
/// window, or `None` when still inside the base window or when stopping.
#[cfg(test)]
pub(crate) fn extension_reason(
    elapsed: Duration,
    in_flight: bool,
    quiet: Duration,
) -> Option<&'static str> {
    crate::BrowserBackend::Obscura
        .capabilities()
        .content_wait_extension_reason(elapsed, in_flight, quiet)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CONTENT_WAIT_MS;

    #[test]
    fn base_window_always_waits_for_obscura_d048() {
        assert!(crate::should_extend_wait(
            Duration::from_secs(7),
            false,
            Duration::from_secs(7)
        ));
        assert_eq!(
            extension_reason(Duration::from_secs(7), true, Duration::ZERO),
            None
        );
    }

    #[test]
    fn idle_page_stops_at_base_deadline() {
        assert!(!crate::should_extend_wait(
            Duration::from_millis(CONTENT_WAIT_MS),
            false,
            Duration::from_secs(5)
        ));
        assert_eq!(
            extension_reason(
                Duration::from_millis(CONTENT_WAIT_MS),
                false,
                Duration::from_secs(5)
            ),
            None
        );
    }

    #[test]
    fn embedded_turnstile_stops_only_when_non_empty_idle_and_quiet() {
        // Generic non-Turnstile pages keep the full D-048 base wait.
        assert!(!should_stop_embedded_turnstile_wait(
            false,
            Some(43),
            false,
            EMBEDDED_TURNSTILE_QUIET
        ));
        // Empty SPA shells keep waiting even with Turnstile embedded.
        assert!(!should_stop_embedded_turnstile_wait(
            true,
            Some(EMBEDDED_TURNSTILE_MIN_TEXT - 1),
            false,
            EMBEDDED_TURNSTILE_QUIET
        ));
        assert!(!should_stop_embedded_turnstile_wait(
            true,
            None,
            false,
            EMBEDDED_TURNSTILE_QUIET
        ));
        // Active requests or insufficient quiet window keep waiting.
        assert!(!should_stop_embedded_turnstile_wait(
            true,
            Some(43),
            true,
            EMBEDDED_TURNSTILE_QUIET
        ));
        assert!(!should_stop_embedded_turnstile_wait(
            true,
            Some(43),
            false,
            EMBEDDED_TURNSTILE_QUIET - Duration::from_millis(1)
        ));
        // Settled, non-empty embedded-Turnstile landing page finishes early.
        assert!(should_stop_embedded_turnstile_wait(
            true,
            Some(43),
            false,
            EMBEDDED_TURNSTILE_QUIET
        ));
    }

    #[test]
    fn cap_stops_even_while_active() {
        assert!(!crate::should_extend_wait(
            Duration::from_millis(MAX_ACTIVE_CONTENT_WAIT_MS),
            true,
            Duration::ZERO
        ));
    }

    #[test]
    fn in_flight_request_or_recent_dom_change_extends_past_base_deadline() {
        assert!(crate::should_extend_wait(
            Duration::from_secs(9),
            true,
            Duration::from_secs(5)
        ));
        assert_eq!(
            extension_reason(Duration::from_secs(9), true, Duration::from_secs(5)),
            Some("requests")
        );
        assert!(crate::should_extend_wait(
            Duration::from_secs(9),
            false,
            Duration::from_millis(500)
        ));
        assert_eq!(
            extension_reason(Duration::from_secs(9), false, Duration::from_millis(500)),
            Some("dom")
        );
        assert_eq!(
            extension_reason(Duration::from_secs(9), true, Duration::from_millis(500)),
            Some("requests+dom")
        );
    }

    #[test]
    fn chrome_fast_exit_exits_rich_immediately_and_protects_hydrating_spas() {
        let rich = PageActivity {
            text: Some(CHROME_RICH_FAST_EXIT_TEXT),
            nodes: Some(120),
        };
        assert_eq!(
            evaluate_content_readiness(
                BrowserBackend::Chrome,
                Duration::from_millis(120),
                rich,
                Some(100),
                true,
                Duration::ZERO,
            ),
            FastExitVerdict::ExitRich
        );

        // Empty SPA shell inside 600ms grace keeps waiting even if idle.
        let thin_spa = PageActivity {
            text: Some(12),
            nodes: Some(15),
        };
        assert_eq!(
            evaluate_content_readiness(
                BrowserBackend::Chrome,
                Duration::from_millis(400),
                thin_spa,
                Some(15),
                false,
                Duration::from_millis(900),
            ),
            FastExitVerdict::WaitHydration
        );

        // An empty shell stays past the 900ms quiet window (#486).
        assert_eq!(
            evaluate_content_readiness(
                BrowserBackend::Chrome,
                Duration::from_millis(950),
                thin_spa,
                Some(15),
                false,
                crate::CHROME_THIN_PAGE_QUIET,
            ),
            FastExitVerdict::WaitHydration
        );
        // A short page that does show text settles after the 900ms window.
        assert_eq!(
            evaluate_content_readiness(
                BrowserBackend::Chrome,
                Duration::from_millis(950),
                PageActivity {
                    text: Some(45),
                    nodes: Some(15),
                },
                Some(15),
                false,
                crate::CHROME_THIN_PAGE_QUIET,
            ),
            FastExitVerdict::ExitSettled
        );

        // In-flight request keeps Chrome waiting.
        assert_eq!(
            evaluate_content_readiness(
                BrowserBackend::Chrome,
                Duration::from_millis(950),
                thin_spa,
                Some(15),
                true,
                crate::CHROME_THIN_PAGE_QUIET,
            ),
            FastExitVerdict::WaitInFlight
        );

        // Obscura still honors the full 8s D-048 base floor on thin pages.
        assert_eq!(
            evaluate_content_readiness(
                BrowserBackend::Obscura,
                Duration::from_secs(2),
                thin_spa,
                Some(15),
                false,
                crate::CHROME_THIN_PAGE_QUIET,
            ),
            FastExitVerdict::WaitBaseFloor
        );
    }
}
