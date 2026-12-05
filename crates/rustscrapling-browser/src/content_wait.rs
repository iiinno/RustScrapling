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

/// Rendered text length of the page's main region (`<main>` or `role=main`),
/// or of the body when it has none, paired with total element node count so
/// ongoing DOM mutations keep the wait active. Navigation and footers sit
/// outside `<main>`, so an app still loading its content reads as thin.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct PageActivity {
    pub(crate) text: Option<u64>,
    pub(crate) nodes: Option<u64>,
}

/// Snapshot main-region non-whitespace text length and DOM element count.
pub(crate) async fn page_activity_snapshot(page: &BrowserPage) -> PageActivity {
    let Ok(value) = page
        .evaluate(
            "(() => { \
              const m = document.querySelector('main, [role=main]'); \
              const t = (m || document.body || {}).innerText || ''; \
              const text = t.replace(/\\s+/g, '').length; \
              const nodes = document.getElementsByTagName('*').length; \
              return [text, nodes]; \
            })()",
        )
        .await
    else {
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
pub(crate) fn extension_reason(
    elapsed: Duration,
    in_flight: bool,
    quiet: Duration,
) -> Option<&'static str> {
    if elapsed < Duration::from_millis(crate::CONTENT_WAIT_MS)
        || elapsed >= Duration::from_millis(MAX_ACTIVE_CONTENT_WAIT_MS)
    {
        return None;
    }
    let recent_dom = quiet < ACTIVE_EXTENSION_GRACE;
    match (in_flight, recent_dom) {
        (true, true) => Some("requests+dom"),
        (true, false) => Some("requests"),
        (false, true) => Some("dom"),
        (false, false) => None,
    }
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
