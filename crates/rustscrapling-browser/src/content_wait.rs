//! Activity-aware post-load content wait (#38, #98, D-048, D-056, D-059).
//!
//! Keeps the base `CONTENT_WAIT_MS` (8 s) window so engines that report network
//! idle early (Obscura, D-048) never cut off an app's data fetch, and extends
//! past 8 s (up to `MAX_ACTIVE_CONTENT_WAIT_MS`, well within the 30 s budget)
//! only while the page still has pending one-shot timers (`setTimeout`),
//! in-flight data/script/stylesheet requests, main-frame navigation, or recent
//! DOM/text mutations.

use crate::{BrowserPage, PageWait};
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::time::Duration;

/// Hard upper bound for an active thin page wait, well inside the 30 s budget (#98).
pub(crate) const MAX_ACTIVE_CONTENT_WAIT_MS: u64 = 18_000;
/// Grace period after the base 8 s wait while recent DOM/network activity settles.
pub(crate) const ACTIVE_EXTENSION_GRACE: Duration = Duration::from_millis(2_500);

/// Lightweight, non-enumerable `setTimeout` tracker installed best-effort before
/// navigation so delayed-JS pages (e.g. `setTimeout(..., 10000)`) are recognized
/// as still active past the 8 s base wait without inflating idle pages (#98).
const ACTIVITY_PROBE_SCRIPT: &str = r#"(() => {
  const k = Symbol.for('__rsx_activity');
  if (globalThis[k]) return;
  const timers = new Map();
  const origSet = globalThis.setTimeout;
  const origClear = globalThis.clearTimeout;
  if (typeof origSet === 'function' && typeof origClear === 'function') {
    globalThis.setTimeout = function(fn, delay, ...args) {
      const ms = Number(delay) || 0;
      const track = ms > 0 && ms <= 20000;
      let id;
      const wrapped = track ? function(...cbArgs) {
        timers.delete(id);
        return typeof fn === 'function' ? fn.apply(this, cbArgs) : (0, eval)(String(fn));
      } : fn;
      id = origSet.call(this, wrapped, delay, ...args);
      if (track) timers.set(id, Date.now() + ms);
      return id;
    };
    globalThis.clearTimeout = function(id) {
      timers.delete(id);
      return origClear.call(this, id);
    };
  }
  globalThis[k] = () => {
    const now = Date.now();
    let pending = 0;
    for (const [id, due] of timers) {
      if (due + 2000 < now) timers.delete(id);
      else pending++;
    }
    return pending;
  };
})();"#;

/// Register the timer-activity probe once per page before navigation.
/// Best-effort: engines without `Page.addScriptToEvaluateOnNewDocument` ignore it.
pub(crate) async fn ensure_activity_probe(
    page: &BrowserPage,
    is_owned_browser: bool,
    wait: &PageWait,
) {
    if !is_owned_browser || wait.is_requested() {
        return;
    }
    if page
        .activity_probe_installed
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let _ = page
        .raw(
            crate::INIT_SCRIPT_CDP_METHOD,
            json!({ "source": ACTIVITY_PROBE_SCRIPT }),
        )
        .await;
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct PageActivity {
    pub(crate) text: Option<u64>,
    pub(crate) nodes: Option<u64>,
    pub(crate) pending_timers: u64,
}

pub(crate) async fn page_activity_snapshot(page: &BrowserPage) -> PageActivity {
    let Ok(value) = page
        .evaluate(
            "(() => { \
              const m = document.querySelector('main, [role=main]'); \
              const t = (m || document.body || {}).innerText || ''; \
              const text = t.replace(/\\s+/g, '').length; \
              const nodes = document.getElementsByTagName('*').length; \
              const probe = globalThis[Symbol.for('__rsx_activity')]; \
              const timers = typeof probe === 'function' ? probe() : 0; \
              return [text, nodes, timers]; \
            })()",
        )
        .await
    else {
        return PageActivity::default();
    };
    if let Some(len) = value.as_f64() {
        return PageActivity {
            text: Some(len.max(0.0) as u64),
            nodes: None,
            pending_timers: 0,
        };
    }
    let Some(arr) = value.as_array() else {
        return PageActivity::default();
    };
    let text = arr.first().and_then(Value::as_f64).map(|v| v as u64);
    let nodes = arr.get(1).and_then(Value::as_f64).map(|v| v as u64);
    let pending_timers = arr
        .get(2)
        .and_then(Value::as_f64)
        .map(|v| v.max(0.0) as u64)
        .unwrap_or(0);
    PageActivity {
        text,
        nodes,
        pending_timers,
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
            0,
            false,
            Duration::from_secs(7)
        ));
    }

    #[test]
    fn idle_page_stops_at_base_deadline() {
        assert!(!crate::should_extend_wait(
            Duration::from_millis(CONTENT_WAIT_MS),
            0,
            false,
            Duration::from_secs(5)
        ));
    }

    #[test]
    fn pending_timer_extends_past_base_deadline_until_cap() {
        assert!(crate::should_extend_wait(
            Duration::from_secs(10),
            1,
            false,
            Duration::from_secs(5)
        ));
        assert!(!crate::should_extend_wait(
            Duration::from_millis(MAX_ACTIVE_CONTENT_WAIT_MS),
            1,
            true,
            Duration::ZERO
        ));
    }

    #[test]
    fn in_flight_request_or_recent_dom_change_extends_past_base_deadline() {
        assert!(crate::should_extend_wait(
            Duration::from_secs(9),
            0,
            true,
            Duration::from_secs(5)
        ));
        assert!(crate::should_extend_wait(
            Duration::from_secs(9),
            0,
            false,
            Duration::from_millis(500)
        ));
    }
}
