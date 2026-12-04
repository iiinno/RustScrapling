//! Early content-readiness polling while a synchronous `Page.navigate` is
//! still pending (#85, D-048).
//!
//! Some CDP servers (such as Obscura on heavy SPA/style-recalculating pages
//! like Reddit) do not reply to `Page.navigate` until full document `load`,
//! which can stall for 22-30 s even after a JS challenge cleared and the
//! rendered body is already available. While waiting for `Page.navigate`,
//! this module listens for commit events and — after a grace window so fast
//! navigations and short timeout budgets pay zero overhead — probes the live
//! document via `Runtime.evaluate` (with `Runtime.enable` kept off, D-007).
//! Once the target document is non-interstitial and has rendered substantial
//! text, navigation cancels the pending waiter, sends a best-effort
//! `Page.stopLoading`, and returns early.

use serde_json::{json, Value};
use std::time::Duration;
use tokio::sync::broadcast;

use crate::transport::{BrowserError, CdpEvent};
use crate::{BrowserPage, READY_LOAD_GRACE, THIN_PAGE_TEXT};

/// Delay before the first probe while `Page.navigate` has not replied and no
/// main-frame commit event was observed yet. Keeps fast Chrome navigations and
/// short timeout tests completely untouched.
pub(crate) const PENDING_NAV_PROBE_GRACE: Duration = Duration::from_secs(2);

/// Interval between consecutive probes while `Page.navigate` remains pending.
pub(crate) const PENDING_NAV_PROBE_INTERVAL: Duration = Duration::from_millis(500);

/// Bound on a single `Runtime.evaluate` probe so a single-threaded or stalled
/// server cannot hold the navigation loop past its deadline.
pub(crate) const PENDING_NAV_PROBE_TIMEOUT: Duration = Duration::from_millis(800);

/// Bound on the best-effort `Page.stopLoading` sent when exiting early.
pub(crate) const EARLY_STOP_LOADING_TIMEOUT: Duration = Duration::from_millis(500);

/// Minimum non-whitespace rendered text length required to consider a pending
/// navigation's body ready (aligned with D-048 `THIN_PAGE_TEXT`).
pub(crate) const EARLY_READY_TEXT_MIN: u64 = THIN_PAGE_TEXT;

const PROBE_EXPRESSION: &str = "(() => {\
  const href = String(location.href || '');\
  const state = String(document.readyState || '');\
  const title = String(document.title || '');\
  const m = document.querySelector('main, [role=main]');\
  const t = (m || document.body || {}).innerText || '';\
  const len = t.replace(/\\s+/g, '').length;\
  return { href, state, title, len };\
})()";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NavProbe {
    pub href: String,
    pub ready_state: String,
    pub title: String,
    pub text_len: u64,
}

pub(crate) enum PendingNavOutcome {
    /// `Page.navigate` replied normally; proceed to the standard load wait.
    Acknowledged(Value),
    /// Content became ready before `Page.navigate` replied; skip the load wait.
    EarlyReady,
}

pub(crate) fn parse_nav_probe(value: &Value) -> Option<NavProbe> {
    if value.get("exceptionDetails").is_some() {
        return None;
    }
    let obj = value.pointer("/result/value")?.as_object()?;
    let href = obj.get("href")?.as_str()?.to_owned();
    let ready_state = obj.get("state")?.as_str()?.to_owned();
    let title = obj
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    // Obscura returns numbers as floats (e.g. `1505.0`), Chrome as integers.
    let text_len = obj.get("len")?.as_f64()?.max(0.0) as u64;
    Some(NavProbe {
        href,
        ready_state,
        title,
        text_len,
    })
}

fn is_challenge_probe(href: &str, title: &str) -> bool {
    let href_lower = href.to_ascii_lowercase();
    if href_lower.contains("js_challenge=") || href_lower.contains("/cdn-cgi/challenge-platform/") {
        return true;
    }
    let title_lower = title.to_ascii_lowercase();
    title_lower.contains("just a moment")
        || title_lower.contains("attention required")
        || title_lower.contains("checking your browser")
}

/// Returns `true` when `probe` confirms the navigated target document has
/// already rendered usable, non-challenge content.
pub(crate) fn probe_is_ready(
    probe: &NavProbe,
    target_url: &str,
    prior_url: Option<&str>,
    consecutive_interactive: &mut bool,
) -> bool {
    let href = probe.href.trim();
    if href.is_empty()
        || href.eq_ignore_ascii_case("about:blank")
        || href.starts_with("chrome-error://")
    {
        *consecutive_interactive = false;
        return false;
    }
    // On a reused tab, never mistake the previous page for the new navigation.
    if let Some(prior) = prior_url {
        if prior != target_url && href == prior {
            *consecutive_interactive = false;
            return false;
        }
    }
    if is_challenge_probe(href, &probe.title) {
        *consecutive_interactive = false;
        return false;
    }
    if probe.text_len < EARLY_READY_TEXT_MIN {
        *consecutive_interactive = false;
        return false;
    }
    match probe.ready_state.as_str() {
        "complete" => true,
        "interactive" => {
            if *consecutive_interactive {
                true
            } else {
                *consecutive_interactive = true;
                false
            }
        }
        _ => {
            *consecutive_interactive = false;
            false
        }
    }
}

impl BrowserPage {
    async fn probe_pending_navigation(&self, timeout: Duration) -> Option<NavProbe> {
        let value = self
            .raw_within(
                "Runtime.evaluate",
                json!({
                    "expression": PROBE_EXPRESSION,
                    "returnByValue": true,
                    "awaitPromise": false,
                }),
                timeout,
            )
            .await
            .ok()?;
        parse_nav_probe(&value)
    }

    pub(crate) async fn await_navigate_or_ready(
        &self,
        url: &str,
        params: Value,
        navigation_timeout: Duration,
        deadline: tokio::time::Instant,
        prior_url: Option<&str>,
        receiver: &mut broadcast::Receiver<CdpEvent>,
    ) -> Result<PendingNavOutcome, BrowserError> {
        let (nav_id, mut nav_rx) = self
            .connection
            .dispatch(
                "Page.navigate",
                params,
                Some(&self.session_id),
                crate::navigation_command_budget(navigation_timeout),
            )
            .await?;

        let mut next_probe = tokio::time::Instant::now() + PENDING_NAV_PROBE_GRACE;
        let mut consecutive_interactive = false;

        let outcome = tokio::time::timeout_at(deadline, async {
            loop {
                let probe_at = next_probe.min(deadline);
                tokio::select! {
                    response = &mut nav_rx => {
                        return match response {
                            Ok(Ok(value)) => Ok(PendingNavOutcome::Acknowledged(value)),
                            Ok(Err(err)) => Err(err),
                            Err(_) => Err(BrowserError::Disconnected),
                        };
                    }
                    event = receiver.recv() => match event {
                        Ok(ev) => {
                            if ev.session_id.as_deref() == Some(&self.session_id)
                                && ev.method == "Page.frameNavigated"
                                && ev.params.pointer("/frame/parentId").is_none()
                            {
                                let frame_url = ev
                                    .params
                                    .pointer("/frame/url")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default();
                                if !frame_url.is_empty()
                                    && !frame_url.eq_ignore_ascii_case("about:blank")
                                {
                                    let sooner = tokio::time::Instant::now() + READY_LOAD_GRACE;
                                    if sooner < next_probe {
                                        next_probe = sooner;
                                    }
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(_) => return Err(BrowserError::Disconnected),
                    },
                    _ = tokio::time::sleep_until(probe_at) => {
                        let now = tokio::time::Instant::now();
                        if now >= deadline {
                            return Err(BrowserError::Timeout("Page.navigate".into()));
                        }
                        let remaining = deadline.saturating_duration_since(now);
                        let probe_budget = remaining.min(PENDING_NAV_PROBE_TIMEOUT);
                        if let Some(probe) = self.probe_pending_navigation(probe_budget).await {
                            if probe_is_ready(&probe, url, prior_url, &mut consecutive_interactive) {
                                return Ok(PendingNavOutcome::EarlyReady);
                            }
                        }
                        next_probe = tokio::time::Instant::now() + PENDING_NAV_PROBE_INTERVAL;
                    }
                }
            }
        })
        .await;

        match outcome {
            Ok(Ok(PendingNavOutcome::Acknowledged(value))) => {
                Ok(PendingNavOutcome::Acknowledged(value))
            }
            Ok(Ok(PendingNavOutcome::EarlyReady)) => {
                self.connection.cancel_pending(nav_id).await;
                let _ = self
                    .raw_within("Page.stopLoading", json!({}), EARLY_STOP_LOADING_TIMEOUT)
                    .await;
                Ok(PendingNavOutcome::EarlyReady)
            }
            Ok(Err(err)) => {
                self.connection.cancel_pending(nav_id).await;
                Err(err)
            }
            Err(_) => {
                self.connection.cancel_pending(nav_id).await;
                Err(BrowserError::Timeout("Page.navigate".into()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_rejects_blank_prior_challenge_and_thin_pages() {
        let mut interactive = false;
        let blank = NavProbe {
            href: "about:blank".into(),
            ready_state: "complete".into(),
            title: String::new(),
            text_len: 500,
        };
        assert!(!probe_is_ready(
            &blank,
            "https://reddit.com/r/rust/",
            None,
            &mut interactive
        ));

        let prior = NavProbe {
            href: "https://example.com/old".into(),
            ready_state: "complete".into(),
            title: "Old".into(),
            text_len: 500,
        };
        assert!(!probe_is_ready(
            &prior,
            "https://example.com/new",
            Some("https://example.com/old"),
            &mut interactive,
        ));

        let challenge = NavProbe {
            href: "https://www.reddit.com/r/rust/?js_challenge=1".into(),
            ready_state: "complete".into(),
            title: "Reddit".into(),
            text_len: 500,
        };
        assert!(!probe_is_ready(
            &challenge,
            "https://www.reddit.com/r/rust/",
            None,
            &mut interactive,
        ));

        let cf_title = NavProbe {
            href: "https://protected.example/".into(),
            ready_state: "complete".into(),
            title: "Just a moment...".into(),
            text_len: 500,
        };
        assert!(!probe_is_ready(
            &cf_title,
            "https://protected.example/",
            None,
            &mut interactive,
        ));

        let thin = NavProbe {
            href: "https://www.reddit.com/r/rust/".into(),
            ready_state: "complete".into(),
            title: "r/rust".into(),
            text_len: EARLY_READY_TEXT_MIN - 1,
        };
        assert!(!probe_is_ready(
            &thin,
            "https://www.reddit.com/r/rust/",
            None,
            &mut interactive,
        ));
    }

    #[test]
    fn probe_accepts_complete_immediately_and_interactive_after_two_checks() {
        let mut interactive = false;
        let inter = NavProbe {
            href: "https://www.reddit.com/r/rust/".into(),
            ready_state: "interactive".into(),
            title: "r/rust".into(),
            text_len: 1400,
        };
        assert!(!probe_is_ready(
            &inter,
            "https://www.reddit.com/r/rust/",
            None,
            &mut interactive,
        ));
        assert!(interactive);
        assert!(probe_is_ready(
            &inter,
            "https://www.reddit.com/r/rust/",
            None,
            &mut interactive,
        ));

        let mut interactive2 = false;
        let complete = NavProbe {
            ready_state: "complete".into(),
            ..inter
        };
        assert!(probe_is_ready(
            &complete,
            "https://www.reddit.com/r/rust/",
            None,
            &mut interactive2,
        ));
    }
}
