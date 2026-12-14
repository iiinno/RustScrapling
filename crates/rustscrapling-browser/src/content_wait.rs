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

use crate::BrowserPage;
use serde_json::Value;
use std::time::Duration;

/// Hard upper bound for an active thin page wait, well inside the 30 s budget (#98).
pub(crate) const MAX_ACTIVE_CONTENT_WAIT_MS: u64 = 18_000;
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
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct PageActivity {
    pub(crate) text: Option<u64>,
    pub(crate) nodes: Option<u64>,
}

const ACTIVITY_SNAPSHOT_EXPRESSION: &str = "(() => {   const m = document.querySelector('main, [role=main]');   const t = (m || document.body || {}).innerText || '';   const text = t.replace(/\\s+/g, '').length;   const nodes = document.getElementsByTagName('*').length;   return [text, nodes]; })()";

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
}
