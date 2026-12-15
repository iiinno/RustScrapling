//! Early content-readiness polling and unresponsive-CDP detection while a
//! synchronous `Page.navigate` is still pending (#85, D-048).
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
//!
//! Conversely, if the browser wedges and stops answering CDP altogether
//! (upstream `h4ckf0r0day/obscura#1721`), `UNRESPONSIVE_PROBE_LIMIT`
//! consecutive full probe timeouts without any CDP reply or session event
//! abort `Page.navigate` early instead of stalling until the full deadline.

use serde_json::{json, Value};
use std::time::Duration;
use tokio::sync::{broadcast, oneshot};

pub use crate::content_wait::{
    evaluate_content_readiness, FastExitVerdict, PageActivity, CHROME_RICH_FAST_EXIT_TEXT,
    CHROME_SPA_HYDRATION_GRACE,
};
use crate::transport::{BrowserError, CdpEvent};
#[cfg(test)]
use crate::READY_LOAD_GRACE;
use crate::{BrowserPage, THIN_PAGE_TEXT};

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

/// Number of consecutive full `Runtime.evaluate` probe timeouts (with no CDP
/// reply, CDP protocol error, or session event in between) before declaring the
/// CDP server unresponsive during `Page.navigate` (upstream
/// `h4ckf0r0day/obscura#1721`).
///
/// With the default timing constants, a silent stall aborts after
/// `2 s grace + 6 × 800 ms probe + 5 × 500 ms interval = 9.3 s` (~9.8 s upper
/// bound), staying well under a 30 s budget while avoiding premature failure on
/// brief JS freezes.
pub(crate) const UNRESPONSIVE_PROBE_LIMIT: u32 = 6;

/// Timeout detail returned when `UNRESPONSIVE_PROBE_LIMIT` consecutive probes
/// time out without any session activity.
pub(crate) const UNRESPONSIVE_TIMEOUT_REASON: &str = "Page.navigate (CDP unresponsive)";

/// Minimum non-whitespace rendered text length required to consider a pending
/// navigation's body ready (aligned with D-048 `THIN_PAGE_TEXT`).
pub(crate) const EARLY_READY_TEXT_MIN: u64 = THIN_PAGE_TEXT;

/// Minimum non-whitespace rendered text length required before a page stuck in
/// `document.readyState === "loading"` can exit early once its text length
/// stabilizes across consecutive probes (#85). Higher than `EARLY_READY_TEXT_MIN`
/// so bare navbars, skeletons, and loading spinners never trigger early exit.
pub(crate) const STABLE_LOADING_TEXT_MIN: u64 = 400;

/// Consecutive probes with stable substantial text on the same non-challenge
/// `href` required to exit early while `document.readyState === "loading"` (#85).
/// With `PENDING_NAV_PROBE_INTERVAL` (500 ms), 4 probes = 1.5 s of continuous
/// stability (1.2 s in the post-commit 400 ms poll loop).
pub(crate) const STABLE_LOADING_PROBES: u32 = 4;

/// Minimum absolute character drift allowed around the stability anchor without
/// resetting the stable-loading streak (tolerates minor live-ticker churn while
/// resetting on genuine content growth).
pub(crate) const STABLE_TEXT_MIN_TOLERANCE: u64 = 16;

/// Minimum non-whitespace rendered text length required before a live-growing
/// SPA/Reddit page stuck in `document.readyState === "loading"` can exit early
/// via monotonic-growth or substantial-loading ceiling checks (#85).
pub(crate) const GROWING_LOADING_TEXT_MIN: u64 = 1200;

/// Consecutive probes with monotonically growing substantial text
/// (`>= GROWING_LOADING_TEXT_MIN`, growing beyond the 5% stability tolerance)
/// on the same non-challenge `href` required to exit early while
/// `document.readyState === "loading"` (#85).
pub(crate) const GROWING_LOADING_PROBES: u32 = 3;

/// Maximum consecutive probes on the same non-challenge `href` with substantial
/// text (`>= GROWING_LOADING_TEXT_MIN`) while stuck in `loading` before exiting
/// early regardless of DOM churn (~6 s at 500 ms probe interval) (#85).
pub(crate) const SUBSTANTIAL_LOADING_CEILING_PROBES: u32 = 12;

/// Minimum non-whitespace rendered text length on a direct Chrome session to
/// allow fast-exit readiness once content stabilizes (avoids waiting extra
/// probe cycles on rich server-rendered or hydrated pages while keeping thin
/// SPA shells on the full stability streak).
pub const RICH_STABLE_FAST_EXIT_TEXT_MIN: u64 = 1_200;

/// Consecutive stable probes required on a direct Chrome session when
/// `text_len >= RICH_STABLE_FAST_EXIT_TEXT_MIN` and no requests are in flight.
pub const RICH_STABLE_FAST_EXIT_PROBES: u32 = 2;

/// First post-commit readiness probe grace for direct Chrome sessions (vs 750 ms
/// on Obscura/External), letting clean rich pages exit in <1 s even when slow
/// third-party subresources delay `Page.loadEventFired`.
pub const CHROME_READY_LOAD_GRACE: Duration = Duration::from_millis(250);

/// Post-commit readiness poll cadence for direct Chrome sessions (vs 400 ms on
/// Obscura/External), cutting stability confirmation on rich idle pages without
/// polling waste.
pub const CHROME_READY_POLL_INTERVAL: Duration = Duration::from_millis(150);

/// Returns the layout-free readiness probe JavaScript expression.
pub const fn probe_expression() -> &'static str {
    PROBE_EXPRESSION
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PendingNavTiming {
    pub probe_grace: Duration,
    pub commit_probe_grace: Duration,
    pub probe_interval: Duration,
    pub probe_timeout: Duration,
    pub stop_loading_timeout: Duration,
    pub unresponsive_probe_limit: u32,
    pub stable_loading_probes: u32,
    pub allow_early_ready: bool,
}

impl PendingNavTiming {
    #[cfg(test)]
    pub(crate) const DEFAULT: Self = Self {
        probe_grace: PENDING_NAV_PROBE_GRACE,
        commit_probe_grace: READY_LOAD_GRACE,
        probe_interval: PENDING_NAV_PROBE_INTERVAL,
        probe_timeout: PENDING_NAV_PROBE_TIMEOUT,
        stop_loading_timeout: EARLY_STOP_LOADING_TIMEOUT,
        unresponsive_probe_limit: UNRESPONSIVE_PROBE_LIMIT,
        stable_loading_probes: STABLE_LOADING_PROBES,
        allow_early_ready: true,
    };
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProbeAttempt {
    /// CDP server answered `Runtime.evaluate` (even with `exceptionDetails` or
    /// an unparseable value), proving the server is alive.
    Responded(Option<NavProbe>),
    /// `Runtime.evaluate` failed with `BrowserError::Timeout(_)`.
    TimedOut,
    /// `Runtime.evaluate` failed with `BrowserError::Disconnected`.
    Disconnected,
    /// Non-timeout, non-disconnect CDP error (server replied with an error),
    /// proving the server is alive.
    OtherError,
}

pub(crate) fn classify_probe_result(result: Result<Value, BrowserError>) -> ProbeAttempt {
    match result {
        Ok(value) => ProbeAttempt::Responded(parse_nav_probe(&value)),
        Err(BrowserError::Timeout(_)) => ProbeAttempt::TimedOut,
        Err(BrowserError::Disconnected) => ProbeAttempt::Disconnected,
        Err(_) => ProbeAttempt::OtherError,
    }
}

/// Layout-free readiness probe (#85): walks DOM text nodes directly instead of
/// reading `innerText`, so polling never forces synchronous CSS style
/// recalculation or layout reflow on engines like Obscura. Uses a zero-regex
/// charCode counter and stops walking once 8,192 non-whitespace chars are
/// confirmed (well above all readiness thresholds) to avoid wasted DOM scans
/// on large pages.
pub(crate) const PROBE_EXPRESSION: &str = "(() => {\
  const href = String(location.href || '');\
  const state = String(document.readyState || '');\
  const title = String(document.title || '');\
  const root = document.querySelector('main, [role=main]') || document.body;\
  let len = 0;\
  if (root) {\
    const skip = { SCRIPT: 1, STYLE: 1, NOSCRIPT: 1, TEMPLATE: 1, SVG: 1, HEAD: 1 };\
    const stack = [root];\
    let visited = 0;\
    while (stack.length && visited < 25000 && len < 8192) {\
      visited++;\
      const n = stack.pop();\
      if (!n) continue;\
      if (n.nodeType === 3) {\
        const v = n.nodeValue;\
        if (v) {\
          for (let j = 0; j < v.length; j++) {\
            const ch = v.charCodeAt(j);\
            if (ch > 32 && ch !== 160 && ch !== 12288) {\
              len++;\
              if (len >= 8192) break;\
            }\
          }\
        }\
      } else if (n.nodeType === 1) {\
        const tag = String(n.tagName || '').toUpperCase();\
        if (skip[tag] || n.hidden) continue;\
        const st = n.getAttribute && n.getAttribute('style');\
        if (st && /(?:^|;)\\s*display\\s*:\\s*none/i.test(st)) continue;\
        const c = n.childNodes;\
        if (c) for (let i = c.length - 1; i >= 0; i--) stack.push(c[i]);\
      }\
    }\
  }\
  return { href, state, title, len };\
})()";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavProbe {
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

pub fn parse_nav_probe(value: &Value) -> Option<NavProbe> {
    if value.get("exceptionDetails").is_some() {
        return None;
    }
    let obj = value.get("result")?.get("value")?.as_object()?;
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

#[inline]
fn starts_with_ascii_ci(slice: &[u8], needle_lower: &[u8]) -> bool {
    slice.len() >= needle_lower.len()
        && slice[..needle_lower.len()].eq_ignore_ascii_case(needle_lower)
}

#[inline]
fn is_challenge_probe(href: &str, title: &str) -> bool {
    // Single-pass ASCII-case-insensitive href marker scan (min marker len = 13).
    // Skip `https://` or `http://` prefix so the loop doesn't scan scheme slashes.
    let raw_hb = href.as_bytes();
    let hb = if let Some(rest) = raw_hb.strip_prefix(b"https://") {
        rest
    } else if let Some(rest) = raw_hb.strip_prefix(b"http://") {
        rest
    } else {
        raw_hb
    };
    if hb.len() >= 13 {
        let limit = hb.len() - 13;
        let mut i = 0;
        while i <= limit {
            let b = hb[i];
            match b {
                b'/' => {
                    let next = hb[i + 1];
                    if (next == b'c' || next == b'C')
                        && (starts_with_ascii_ci(&hb[i..], b"/cdn-cgi/challenge-platform/")
                            || starts_with_ascii_ci(&hb[i..], b"/cdn-cgi/l/chk_jschl"))
                    {
                        return true;
                    }
                    if next == b'_' && starts_with_ascii_ci(&hb[i..], b"/_incapsula_resource") {
                        return true;
                    }
                }
                b'j' | b'J' => {
                    if (hb[i + 1] == b's' || hb[i + 1] == b'S')
                        && starts_with_ascii_ci(&hb[i..], b"js_challenge=")
                    {
                        return true;
                    }
                }
                b'c' | b'C'
                    if (hb[i + 1] == b'a' || hb[i + 1] == b'A')
                        && starts_with_ascii_ci(&hb[i..], b"captcha-delivery.com") =>
                {
                    return true;
                }
                _ => {}
            }
            i += 1;
        }
    }

    // Single-pass ASCII-case-insensitive title marker scan (min marker len = 10).
    let tb = title.as_bytes();
    if tb.len() < 10 {
        return false;
    }
    let limit = tb.len() - 10;
    let mut i = 0;
    while i <= limit {
        match tb[i] | 0x20 {
            b'j' => {
                if (tb[i + 1] | 0x20) == b'u' && starts_with_ascii_ci(&tb[i..], b"just a moment") {
                    return true;
                }
            }
            b'a' => {
                let n = tb[i + 1] | 0x20;
                if n == b't' && starts_with_ascii_ci(&tb[i..], b"attention required") {
                    return true;
                }
                if n == b'c'
                    && starts_with_ascii_ci(&tb[i..], b"access to this page has been denied")
                {
                    return true;
                }
            }
            b'c' => {
                if (tb[i + 1] | 0x20) == b'h'
                    && starts_with_ascii_ci(&tb[i..], b"checking your browser")
                {
                    return true;
                }
            }
            b'v' => {
                if (tb[i + 1] | 0x20) == b'e'
                    && starts_with_ascii_ci(&tb[i..], b"verify you are human")
                {
                    return true;
                }
            }
            b'h' => {
                if (tb[i + 1] | 0x20) == b'u'
                    && starts_with_ascii_ci(&tb[i..], b"human verification")
                {
                    return true;
                }
            }
            b'p' => {
                if (tb[i + 1] | 0x20) == b'a'
                    && starts_with_ascii_ci(&tb[i..], b"pardon our interruption")
                {
                    return true;
                }
            }
            b'd' => {
                if (tb[i + 1] | 0x20) == b'd' && starts_with_ascii_ci(&tb[i..], b"ddos-guard") {
                    return true;
                }
            }
            b'o' if (tb[i + 1] | 0x20) == b'n'
                && starts_with_ascii_ci(&tb[i..], b"one more step") =>
            {
                return true;
            }
            _ => {}
        }
        i += 1;
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostCommitReadiness {
    NotReady,
    /// Document reached `complete` or two consecutive `interactive` probes.
    ReadyState,
    /// Document stayed in `loading`, but substantial non-challenge DOM text
    /// stabilized across consecutive probes (#85).
    StableLoading,
}

/// Small-string inline buffer for `NavReadinessTracker::loading_href` so URLs
/// up to 128 bytes compare via SIMD `memcmp` and store via `memcpy` with zero
/// heap allocation and zero hashing overhead.
#[derive(Debug, Clone, PartialEq, Eq)]
struct InlineHref {
    buf: [u8; 128],
    len: usize,
    overflow: Option<String>,
}

impl Default for InlineHref {
    #[inline]
    fn default() -> Self {
        Self {
            buf: [0u8; 128],
            len: 0,
            overflow: None,
        }
    }
}

impl InlineHref {
    #[inline]
    fn eq_str(&self, s: &str) -> bool {
        if let Some(ref ov) = self.overflow {
            ov == s
        } else {
            &self.buf[..self.len] == s.as_bytes()
        }
    }

    #[inline]
    fn set(&mut self, s: &str) {
        let bytes = s.as_bytes();
        if bytes.len() <= self.buf.len() {
            self.buf[..bytes.len()].copy_from_slice(bytes);
            self.len = bytes.len();
            self.overflow = None;
        } else {
            self.len = 0;
            match &mut self.overflow {
                Some(ov) => {
                    ov.clear();
                    ov.push_str(s);
                }
                None => self.overflow = Some(s.to_owned()),
            }
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct NavReadinessTracker {
    consecutive_interactive: bool,
    loading_href: InlineHref,
    stable_loading_anchor_len: u64,
    stable_loading_streak: u32,
    growing_loading_active: bool,
    growing_loading_last_len: u64,
    growing_loading_streak: u32,
    substantial_loading_streak: u32,
}

impl NavReadinessTracker {
    pub fn reset(&mut self) {
        self.consecutive_interactive = false;
        self.reset_stable_loading();
    }

    #[inline]
    fn reset_stable_loading(&mut self) {
        self.stable_loading_anchor_len = 0;
        self.stable_loading_streak = 0;
        self.growing_loading_active = false;
        self.growing_loading_last_len = 0;
        self.growing_loading_streak = 0;
        self.substantial_loading_streak = 0;
    }

    #[inline]
    fn is_within_stability_tolerance(anchor: u64, current: u64) -> bool {
        let tolerance = (anchor / 20).max(STABLE_TEXT_MIN_TOLERANCE);
        anchor.abs_diff(current) <= tolerance
    }

    fn check_loading_stability(&mut self, href: &str, text_len: u64, required_probes: u32) -> bool {
        if required_probes == 0 || text_len < STABLE_LOADING_TEXT_MIN {
            self.reset_stable_loading();
            return false;
        }
        let same_href = self.stable_loading_streak > 0 && self.loading_href.eq_str(href);
        if same_href
            && Self::is_within_stability_tolerance(self.stable_loading_anchor_len, text_len)
        {
            self.stable_loading_streak = self.stable_loading_streak.saturating_add(1);
        } else {
            if !same_href {
                self.loading_href.set(href);
                self.growing_loading_active = false;
            }
            self.stable_loading_anchor_len = text_len;
            self.stable_loading_streak = 1;
        }
        if self.stable_loading_streak >= required_probes {
            return true;
        }

        // Monotonic-growth & substantial-loading ceiling (#85): live-growing
        // SPA/Reddit pages keep appending DOM nodes past the 5% stability
        // tolerance while staying in `readyState === "loading"`. Once rendered
        // text reaches GROWING_LOADING_TEXT_MIN on a non-challenge href, exit
        // early after GROWING_LOADING_PROBES monotonic growths or after the
        // substantial-loading ceiling (~6 s).
        if text_len >= GROWING_LOADING_TEXT_MIN {
            if self.growing_loading_active {
                self.substantial_loading_streak = self.substantial_loading_streak.saturating_add(1);
                if text_len > self.growing_loading_last_len
                    && !Self::is_within_stability_tolerance(self.growing_loading_last_len, text_len)
                {
                    self.growing_loading_streak = self.growing_loading_streak.saturating_add(1);
                    self.growing_loading_last_len = text_len;
                } else if text_len < self.growing_loading_last_len {
                    self.growing_loading_last_len = text_len;
                    self.growing_loading_streak = 1;
                }
            } else {
                self.growing_loading_active = true;
                self.growing_loading_last_len = text_len;
                self.growing_loading_streak = 1;
                self.substantial_loading_streak = 1;
            }
            if self.growing_loading_streak >= GROWING_LOADING_PROBES
                || self.substantial_loading_streak >= SUBSTANTIAL_LOADING_CEILING_PROBES
            {
                return true;
            }
        } else {
            self.growing_loading_active = false;
            self.growing_loading_last_len = 0;
            self.growing_loading_streak = 0;
            self.substantial_loading_streak = 0;
        }

        false
    }

    /// Observe a probe while `Page.navigate` is still pending. Returns `true`
    /// once the navigated target document has rendered usable, non-challenge
    /// content (either `complete`, 2× `interactive`, or `stable_loading_probes`
    /// consecutive stable `loading` probes with substantial text).
    pub fn observe_pending(
        &mut self,
        probe: &NavProbe,
        target_url: &str,
        prior_url: Option<&str>,
        stable_loading_probes: u32,
    ) -> bool {
        let href = probe.href.trim();
        if !is_usable_target_href(href, target_url, prior_url, &probe.title)
            || probe.text_len < EARLY_READY_TEXT_MIN
        {
            self.reset();
            return false;
        }
        match probe.ready_state.as_str() {
            "complete" => true,
            "interactive" => {
                self.reset_stable_loading();
                if self.consecutive_interactive {
                    true
                } else {
                    self.consecutive_interactive = true;
                    false
                }
            }
            "loading" => {
                self.consecutive_interactive = false;
                self.check_loading_stability(href, probe.text_len, stable_loading_probes)
            }
            _ => {
                self.reset();
                false
            }
        }
    }

    /// Observe a probe after `Page.navigate` has been acknowledged and the main
    /// frame committed. Preserves standard `complete` / 2× `interactive` exit
    /// regardless of text length, and additionally exits early with
    /// [`PostCommitReadiness::StableLoading`] when a page stuck in `loading`
    /// has rendered substantial, stable, non-challenge text.
    pub fn observe_post_commit(
        &mut self,
        probe: &NavProbe,
        target_url: &str,
        prior_url: Option<&str>,
        stable_loading_probes: u32,
    ) -> PostCommitReadiness {
        match probe.ready_state.as_str() {
            "complete" => PostCommitReadiness::ReadyState,
            "interactive" => {
                self.reset_stable_loading();
                if self.consecutive_interactive {
                    PostCommitReadiness::ReadyState
                } else {
                    self.consecutive_interactive = true;
                    PostCommitReadiness::NotReady
                }
            }
            "loading" => {
                self.consecutive_interactive = false;
                let href = probe.href.trim();
                if !is_usable_target_href(href, target_url, prior_url, &probe.title) {
                    self.reset_stable_loading();
                    return PostCommitReadiness::NotReady;
                }
                if self.check_loading_stability(href, probe.text_len, stable_loading_probes) {
                    PostCommitReadiness::StableLoading
                } else {
                    PostCommitReadiness::NotReady
                }
            }
            _ => {
                self.reset();
                PostCommitReadiness::NotReady
            }
        }
    }

    /// Chrome fast-exit readiness observation: exits immediately on `complete`
    /// (for usable non-challenge targets) or on rich idle `interactive` pages
    /// (`text_len >= RICH_STABLE_FAST_EXIT_TEXT_MIN` and `!in_flight`), and
    /// shortens the `loading` stability streak to [`RICH_STABLE_FAST_EXIT_PROBES`]
    /// when rich non-challenge content has stabilized with no in-flight fetches.
    /// Thin or hydrating SPAs (`text_len < RICH_STABLE_FAST_EXIT_TEXT_MIN` or
    /// `in_flight == true`) keep the full stability requirements.
    pub fn observe_chrome_fast_exit(
        &mut self,
        probe: &NavProbe,
        target_url: &str,
        prior_url: Option<&str>,
        in_flight: bool,
    ) -> PostCommitReadiness {
        let href = probe.href.trim();
        if !is_usable_target_href(href, target_url, prior_url, &probe.title) {
            self.reset();
            return PostCommitReadiness::NotReady;
        }
        let is_rich_idle = !in_flight && probe.text_len >= RICH_STABLE_FAST_EXIT_TEXT_MIN;
        match probe.ready_state.as_str() {
            "complete" => {
                if probe.text_len >= EARLY_READY_TEXT_MIN || !in_flight {
                    PostCommitReadiness::ReadyState
                } else {
                    PostCommitReadiness::NotReady
                }
            }
            "interactive" => {
                self.reset_stable_loading();
                if is_rich_idle || self.consecutive_interactive {
                    PostCommitReadiness::ReadyState
                } else {
                    self.consecutive_interactive = true;
                    PostCommitReadiness::NotReady
                }
            }
            "loading" => {
                self.consecutive_interactive = false;
                let required = if is_rich_idle {
                    RICH_STABLE_FAST_EXIT_PROBES
                } else {
                    STABLE_LOADING_PROBES
                };
                if self.check_loading_stability(href, probe.text_len, required) {
                    PostCommitReadiness::StableLoading
                } else {
                    PostCommitReadiness::NotReady
                }
            }
            _ => {
                self.reset();
                PostCommitReadiness::NotReady
            }
        }
    }

    /// Observe a bare `document.readyState` string (for minimal CDP servers or
    /// mocks that reply with a string rather than a `NavProbe` object).
    pub(crate) fn observe_ready_state_only(&mut self, state: Option<&str>) -> PostCommitReadiness {
        self.reset_stable_loading();
        match state {
            Some("complete") => PostCommitReadiness::ReadyState,
            Some("interactive") => {
                if self.consecutive_interactive {
                    PostCommitReadiness::ReadyState
                } else {
                    self.consecutive_interactive = true;
                    PostCommitReadiness::NotReady
                }
            }
            _ => {
                self.consecutive_interactive = false;
                PostCommitReadiness::NotReady
            }
        }
    }
}

#[inline]
fn is_usable_target_href(
    href: &str,
    target_url: &str,
    prior_url: Option<&str>,
    title: &str,
) -> bool {
    let bytes = href.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let first = bytes[0];
    if (first == b'a' || first == b'A')
        && bytes.len() == 11
        && href.eq_ignore_ascii_case("about:blank")
    {
        return false;
    }
    if first == b'c' && href.starts_with("chrome-error://") {
        return false;
    }
    // On a reused tab, never mistake the previous page for the new navigation.
    if let Some(prior) = prior_url {
        if prior != target_url && href == prior {
            return false;
        }
    }
    !is_challenge_probe(href, title)
}

/// Returns `true` when `probe` confirms the navigated target document has
/// already rendered usable, non-challenge content.
#[cfg(test)]
pub(crate) fn probe_is_ready(
    probe: &NavProbe,
    target_url: &str,
    prior_url: Option<&str>,
    consecutive_interactive: &mut bool,
) -> bool {
    let mut tracker = NavReadinessTracker {
        consecutive_interactive: *consecutive_interactive,
        ..NavReadinessTracker::default()
    };
    let ready = tracker.observe_pending(probe, target_url, prior_url, 0);
    *consecutive_interactive = tracker.consecutive_interactive;
    ready
}

fn handle_session_event(
    ev: &CdpEvent,
    session_id: &str,
    commit_probe_grace: Duration,
    next_probe: &mut tokio::time::Instant,
    consecutive_probe_timeouts: &mut u32,
) -> bool {
    if ev.session_id.as_deref() != Some(session_id) {
        return false;
    }
    *consecutive_probe_timeouts = 0;
    if ev.method == "Page.frameNavigated" {
        if let Some(frame) = ev.params.get("frame") {
            if frame.get("parentId").is_none() {
                let frame_url = frame.get("url").and_then(Value::as_str).unwrap_or_default();
                if !frame_url.is_empty() && !frame_url.eq_ignore_ascii_case("about:blank") {
                    let sooner = tokio::time::Instant::now() + commit_probe_grace;
                    if sooner < *next_probe {
                        *next_probe = sooner;
                    }
                }
            }
        }
    }
    true
}

impl BrowserPage {
    async fn probe_pending_navigation(&self, timeout: Duration) -> ProbeAttempt {
        let result = if self.capabilities().supports_isolated_world {
            self.evaluate_isolated_raw_within(PROBE_EXPRESSION, false, timeout)
                .await
        } else {
            self.evaluate_main_raw_within(PROBE_EXPRESSION, false, timeout)
                .await
        };
        classify_probe_result(result)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn await_navigate_or_ready(
        &self,
        url: &str,
        params: Value,
        navigation_timeout: Duration,
        deadline: tokio::time::Instant,
        prior_url: Option<&str>,
        receiver: &mut broadcast::Receiver<CdpEvent>,
        allow_early_ready: bool,
    ) -> Result<PendingNavOutcome, BrowserError> {
        let timing = self.capabilities().pending_nav_timing(allow_early_ready);
        self.await_navigate_or_ready_with_timing(
            url,
            params,
            navigation_timeout,
            deadline,
            prior_url,
            receiver,
            timing,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn await_navigate_or_ready_with_timing(
        &self,
        url: &str,
        params: Value,
        navigation_timeout: Duration,
        deadline: tokio::time::Instant,
        prior_url: Option<&str>,
        receiver: &mut broadcast::Receiver<CdpEvent>,
        timing: PendingNavTiming,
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

        let mut next_probe = tokio::time::Instant::now() + timing.probe_grace;
        let mut tracker = NavReadinessTracker::default();
        let mut consecutive_probe_timeouts: u32 = 0;

        let outcome = tokio::time::timeout_at(deadline, async {
            loop {
                let probe_at = next_probe.min(deadline);
                tokio::select! {
                    biased;
                    response = &mut nav_rx => {
                        return match response {
                            Ok(Ok(value)) => Ok(PendingNavOutcome::Acknowledged(value)),
                            Ok(Err(err)) => Err(err),
                            Err(_) => Err(BrowserError::Disconnected),
                        };
                    }
                    event = receiver.recv() => match event {
                        Ok(ev) => {
                            handle_session_event(
                                &ev,
                                &self.session_id,
                                timing.commit_probe_grace,
                                &mut next_probe,
                                &mut consecutive_probe_timeouts,
                            );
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
                        let full_probe = remaining >= timing.probe_timeout;
                        let probe_budget = remaining.min(timing.probe_timeout);
                        match self.probe_pending_navigation(probe_budget).await {
                            ProbeAttempt::Responded(maybe_probe) => {
                                consecutive_probe_timeouts = 0;
                                // If Page.navigate already replied (including with an
                                // errorText) while the probe was in flight, honor it
                                // instead of short-circuiting via EarlyReady.
                                match nav_rx.try_recv() {
                                    Ok(Ok(value)) => {
                                        return Ok(PendingNavOutcome::Acknowledged(value));
                                    }
                                    Ok(Err(err)) => return Err(err),
                                    Err(oneshot::error::TryRecvError::Closed) => {
                                        return Err(BrowserError::Disconnected);
                                    }
                                    Err(oneshot::error::TryRecvError::Empty) => {}
                                }
                                if timing.allow_early_ready {
                                    if let Some(probe) = maybe_probe {
                                        let ready = if self.capabilities().supports_isolated_world {
                                            let in_flight = if self.network_enabled {
                                                !self.snapshot_in_flight().await.is_empty()
                                            } else {
                                                false
                                            };
                                            tracker.observe_chrome_fast_exit(
                                                &probe, url, prior_url, in_flight,
                                            ) != PostCommitReadiness::NotReady
                                        } else {
                                            tracker.observe_pending(
                                                &probe,
                                                url,
                                                prior_url,
                                                timing.stable_loading_probes,
                                            )
                                        };
                                        if ready {
                                            return Ok(PendingNavOutcome::EarlyReady);
                                        }
                                    } else {
                                        tracker.reset();
                                    }
                                }
                            }
                            ProbeAttempt::OtherError => {
                                consecutive_probe_timeouts = 0;
                                tracker.reset();
                            }
                            ProbeAttempt::Disconnected => {
                                return Err(BrowserError::Disconnected);
                            }
                            ProbeAttempt::TimedOut => {
                                tracker.reset();
                                // Check whether Page.navigate resolved while the probe was
                                // in flight before draining buffered session events so load
                                // events remain intact for the caller.
                                match nav_rx.try_recv() {
                                    Ok(Ok(value)) => {
                                        return Ok(PendingNavOutcome::Acknowledged(value));
                                    }
                                    Ok(Err(err)) => return Err(err),
                                    Err(oneshot::error::TryRecvError::Closed) => {
                                        return Err(BrowserError::Disconnected);
                                    }
                                    Err(oneshot::error::TryRecvError::Empty) => {}
                                }
                                let mut saw_session_event = false;
                                loop {
                                    match receiver.try_recv() {
                                        Ok(ev) => {
                                            if handle_session_event(
                                                &ev,
                                                &self.session_id,
                                                timing.commit_probe_grace,
                                                &mut next_probe,
                                                &mut consecutive_probe_timeouts,
                                            ) {
                                                saw_session_event = true;
                                            }
                                        }
                                        Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                                        Err(broadcast::error::TryRecvError::Empty) => break,
                                        Err(broadcast::error::TryRecvError::Closed) => {
                                            return Err(BrowserError::Disconnected);
                                        }
                                    }
                                }
                                if !saw_session_event && full_probe {
                                    consecutive_probe_timeouts =
                                        consecutive_probe_timeouts.saturating_add(1);
                                    if consecutive_probe_timeouts >= timing.unresponsive_probe_limit
                                    {
                                        return Err(BrowserError::Timeout(
                                            UNRESPONSIVE_TIMEOUT_REASON.into(),
                                        ));
                                    }
                                } else if !full_probe && tokio::time::Instant::now() >= deadline {
                                    return Err(BrowserError::Timeout("Page.navigate".into()));
                                }
                            }
                        }
                        next_probe = tokio::time::Instant::now() + timing.probe_interval;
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
                    .raw_within("Page.stopLoading", json!({}), timing.stop_loading_timeout)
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

    #[test]
    fn classify_probe_result_distinguishes_all_variants() {
        let valid = json!({
            "result": {
                "type": "object",
                "value": {
                    "href": "https://example.test/",
                    "state": "loading",
                    "title": "Test",
                    "len": 42.0
                }
            }
        });
        assert_eq!(
            classify_probe_result(Ok(valid)),
            ProbeAttempt::Responded(Some(NavProbe {
                href: "https://example.test/".into(),
                ready_state: "loading".into(),
                title: "Test".into(),
                text_len: 42,
            }))
        );

        let exception = json!({
            "exceptionDetails": {"text": "ReferenceError"}
        });
        assert_eq!(
            classify_probe_result(Ok(exception)),
            ProbeAttempt::Responded(None)
        );

        let unparseable = json!({"result": {"type": "undefined"}});
        assert_eq!(
            classify_probe_result(Ok(unparseable)),
            ProbeAttempt::Responded(None)
        );

        assert_eq!(
            classify_probe_result(Err(BrowserError::Timeout("Runtime.evaluate".into()))),
            ProbeAttempt::TimedOut
        );
        assert_eq!(
            classify_probe_result(Err(BrowserError::Disconnected)),
            ProbeAttempt::Disconnected
        );
        assert_eq!(
            classify_probe_result(Err(BrowserError::Protocol(
                "Cannot find context with specified id".into()
            ))),
            ProbeAttempt::OtherError
        );
    }

    const FAST_TIMING: PendingNavTiming = PendingNavTiming {
        probe_grace: Duration::from_millis(20),
        commit_probe_grace: Duration::from_millis(10),
        probe_interval: Duration::from_millis(20),
        probe_timeout: Duration::from_millis(50),
        stop_loading_timeout: Duration::from_millis(100),
        unresponsive_probe_limit: 3,
        stable_loading_probes: 3,
        allow_early_ready: true,
    };

    const MOCK_TARGET: &str = "unit-nav-tab";
    const MOCK_SESSION: &str = "unit-nav-session";

    enum MockProbe {
        Ignore,
        IgnoreAndEmitEvent {
            session_id: &'static str,
            delay: Duration,
        },
        Reply(Value),
        Exception,
        ProtocolError,
        AckNavigate,
        Disconnect,
    }

    async fn spawn_mock_cdp(
        probe_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        script: impl Fn(usize) -> MockProbe + Send + Sync + 'static,
    ) -> String {
        use futures_util::{SinkExt, StreamExt};
        use std::sync::atomic::Ordering;
        use std::sync::Arc;
        use tokio::net::TcpListener;
        use tokio_tungstenite::{accept_async, tungstenite::Message};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}", listener.local_addr().unwrap());
        let script = Arc::new(script);
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (mut sink, mut stream) = accept_async(socket).await.unwrap().split();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Message>();
            let writer = tokio::spawn(async move {
                while let Some(msg) = rx.recv().await {
                    if sink.send(msg).await.is_err() {
                        break;
                    }
                }
            });
            let mut nav_id: Option<Value> = None;
            while let Some(Ok(Message::Text(text))) = stream.next().await {
                let req: Value = serde_json::from_str(&text).unwrap();
                let method = req["method"].as_str().unwrap_or_default();
                match method {
                    "Page.navigate" => {
                        nav_id = Some(req["id"].clone());
                    }
                    "Runtime.evaluate" => {
                        let idx = probe_count.fetch_add(1, Ordering::SeqCst);
                        match script(idx) {
                            MockProbe::Ignore => {}
                            MockProbe::IgnoreAndEmitEvent { session_id, delay } => {
                                let tx_ev = tx.clone();
                                tokio::spawn(async move {
                                    tokio::time::sleep(delay).await;
                                    let ev = json!({
                                        "method": "Page.lifecycleEvent",
                                        "sessionId": session_id,
                                        "params": {"frameId": MOCK_TARGET, "name": "init"}
                                    });
                                    let _ = tx_ev.send(Message::Text(ev.to_string().into()));
                                });
                            }
                            MockProbe::Reply(val) => {
                                let resp = json!({
                                    "id": req["id"],
                                    "result": {"result": {"type": "object", "value": val}}
                                });
                                let _ = tx.send(Message::Text(resp.to_string().into()));
                            }
                            MockProbe::Exception => {
                                let resp = json!({
                                    "id": req["id"],
                                    "result": {"exceptionDetails": {"text": "transient"}}
                                });
                                let _ = tx.send(Message::Text(resp.to_string().into()));
                            }
                            MockProbe::ProtocolError => {
                                let resp = json!({
                                    "id": req["id"],
                                    "error": {"code": -32000, "message": "context destroyed"}
                                });
                                let _ = tx.send(Message::Text(resp.to_string().into()));
                            }
                            MockProbe::AckNavigate => {
                                if let Some(id) = nav_id.take() {
                                    let ack = json!({
                                        "id": id,
                                        "result": {"frameId": MOCK_TARGET, "loaderId": "l1"}
                                    });
                                    let _ = tx.send(Message::Text(ack.to_string().into()));
                                }
                            }
                            MockProbe::Disconnect => {
                                drop(tx);
                                writer.abort();
                                return;
                            }
                        }
                    }
                    "Target.createTarget" => {
                        let _ = tx.send(Message::Text(
                            json!({"id": req["id"], "result": {"targetId": MOCK_TARGET}})
                                .to_string()
                                .into(),
                        ));
                    }
                    "Target.attachToTarget" => {
                        let _ = tx.send(Message::Text(
                            json!({"id": req["id"], "result": {"sessionId": MOCK_SESSION}})
                                .to_string()
                                .into(),
                        ));
                    }
                    "Page.enable"
                    | "Page.setLifecycleEventsEnabled"
                    | "Emulation.setFocusEmulationEnabled"
                    | "Page.stopLoading" => {
                        let _ = tx.send(Message::Text(
                            json!({"id": req["id"], "result": {}}).to_string().into(),
                        ));
                    }
                    other => panic!("unexpected CDP command: {other}"),
                }
            }
            drop(tx);
            let _ = writer.await;
        });
        endpoint
    }

    async fn run_with_timing(
        page: &BrowserPage,
        nav_timeout: Duration,
        timing: PendingNavTiming,
    ) -> Result<PendingNavOutcome, BrowserError> {
        let mut receiver = page.events.lock().await;
        while receiver.try_recv().is_ok() {}
        let deadline = tokio::time::Instant::now() + nav_timeout;
        page.await_navigate_or_ready_with_timing(
            "https://example.test/",
            json!({"url": "https://example.test/"}),
            nav_timeout,
            deadline,
            None,
            &mut receiver,
            timing,
        )
        .await
    }

    #[tokio::test]
    async fn fast_timing_wedged_server_aborts_after_limit() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let count = Arc::new(AtomicUsize::new(0));
        let endpoint = spawn_mock_cdp(count.clone(), |_| MockProbe::Ignore).await;
        let client = crate::BrowserClient::connect(&endpoint).await.unwrap();
        let page = client.open_page(false).await.unwrap();

        let started = std::time::Instant::now();
        let err = run_with_timing(&page, Duration::from_secs(10), FAST_TIMING)
            .await
            .err()
            .expect("wedged server must fail");
        assert_eq!(
            err,
            BrowserError::Timeout(UNRESPONSIVE_TIMEOUT_REASON.into())
        );
        assert_eq!(count.load(Ordering::SeqCst), 3);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn fast_timing_loading_replies_do_not_trip_limit_and_ack_succeeds() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let count = Arc::new(AtomicUsize::new(0));
        let endpoint = spawn_mock_cdp(count.clone(), |idx| {
            if idx < 5 {
                MockProbe::Reply(json!({
                    "href": "https://example.test/",
                    "state": "loading",
                    "title": "",
                    "len": 10
                }))
            } else {
                MockProbe::AckNavigate
            }
        })
        .await;
        let client = crate::BrowserClient::connect(&endpoint).await.unwrap();
        let page = client.open_page(false).await.unwrap();

        let outcome = run_with_timing(&page, Duration::from_secs(10), FAST_TIMING)
            .await
            .expect("late Page.navigate ack after loading probes must succeed");
        assert!(matches!(outcome, PendingNavOutcome::Acknowledged(_)));
        assert_eq!(count.load(Ordering::SeqCst), 6);
    }

    #[tokio::test]
    async fn fast_timing_exception_and_protocol_error_reset_timeout_streak() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let count = Arc::new(AtomicUsize::new(0));
        let endpoint = spawn_mock_cdp(count.clone(), |idx| match idx {
            0 | 1 => MockProbe::Ignore,
            2 => MockProbe::Exception,
            3 | 4 => MockProbe::Ignore,
            5 => MockProbe::ProtocolError,
            6 | 7 => MockProbe::Ignore,
            _ => MockProbe::Reply(json!({
                "href": "https://example.test/",
                "state": "complete",
                "title": "Ready",
                "len": 1200
            })),
        })
        .await;
        let client = crate::BrowserClient::connect(&endpoint).await.unwrap();
        let page = client.open_page(false).await.unwrap();

        let outcome = run_with_timing(&page, Duration::from_secs(10), FAST_TIMING)
            .await
            .expect("exceptionDetails and protocol errors must reset consecutive timeouts");
        assert!(matches!(outcome, PendingNavOutcome::EarlyReady));
        assert_eq!(count.load(Ordering::SeqCst), 9);
    }

    #[tokio::test]
    async fn fast_timing_session_event_resets_counter_while_other_session_does_not() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        // Matching session event between probes resets the streak.
        let count_same = Arc::new(AtomicUsize::new(0));
        let ep_same = spawn_mock_cdp(count_same.clone(), |idx| match idx {
            0 => MockProbe::Ignore,
            1 => MockProbe::IgnoreAndEmitEvent {
                session_id: MOCK_SESSION,
                delay: Duration::from_millis(10),
            },
            2 | 3 => MockProbe::Ignore,
            _ => MockProbe::Reply(json!({
                "href": "https://example.test/",
                "state": "complete",
                "title": "Ready",
                "len": 1200
            })),
        })
        .await;
        let client_same = crate::BrowserClient::connect(&ep_same).await.unwrap();
        let page_same = client_same.open_page(false).await.unwrap();
        let outcome = run_with_timing(&page_same, Duration::from_secs(10), FAST_TIMING)
            .await
            .expect("matching session event must reset timeout counter");
        assert!(matches!(outcome, PendingNavOutcome::EarlyReady));
        assert_eq!(count_same.load(Ordering::SeqCst), 5);

        // Event from an unrelated session must NOT reset the streak.
        let count_other = Arc::new(AtomicUsize::new(0));
        let ep_other = spawn_mock_cdp(count_other.clone(), |idx| match idx {
            1 => MockProbe::IgnoreAndEmitEvent {
                session_id: "unrelated-session",
                delay: Duration::from_millis(10),
            },
            _ => MockProbe::Ignore,
        })
        .await;
        let client_other = crate::BrowserClient::connect(&ep_other).await.unwrap();
        let page_other = client_other.open_page(false).await.unwrap();
        let err = run_with_timing(&page_other, Duration::from_secs(10), FAST_TIMING)
            .await
            .err()
            .expect("unrelated session event must not prevent unresponsive timeout");
        assert_eq!(
            err,
            BrowserError::Timeout(UNRESPONSIVE_TIMEOUT_REASON.into())
        );
        assert_eq!(count_other.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn fast_timing_disconnect_during_probe_returns_immediately() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let count = Arc::new(AtomicUsize::new(0));
        let endpoint = spawn_mock_cdp(count.clone(), |_| MockProbe::Disconnect).await;
        let client = crate::BrowserClient::connect(&endpoint).await.unwrap();
        let page = client.open_page(false).await.unwrap();

        let started = std::time::Instant::now();
        let err = run_with_timing(&page, Duration::from_secs(10), FAST_TIMING)
            .await
            .err()
            .expect("disconnect during probe must fail immediately");
        assert_eq!(err, BrowserError::Disconnected);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn fast_timing_truncated_final_probe_reports_regular_navigate_timeout() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::Arc;

        let timing = PendingNavTiming {
            probe_grace: Duration::from_millis(20),
            commit_probe_grace: Duration::from_millis(10),
            probe_interval: Duration::from_millis(20),
            probe_timeout: Duration::from_millis(120),
            stop_loading_timeout: Duration::from_millis(100),
            unresponsive_probe_limit: 3,
            stable_loading_probes: 3,
            allow_early_ready: true,
        };
        let count = Arc::new(AtomicUsize::new(0));
        let endpoint = spawn_mock_cdp(count, |_| MockProbe::Ignore).await;
        let client = crate::BrowserClient::connect(&endpoint).await.unwrap();
        let page = client.open_page(false).await.unwrap();

        // 20ms grace + 120ms (#1) + 20ms + 120ms (#2) + 20ms = 300ms; probe #3
        // only gets ~40ms (< 120ms full probe timeout) before the 340ms deadline.
        let err = run_with_timing(&page, Duration::from_millis(340), timing)
            .await
            .err()
            .expect("deadline expiry must time out");
        assert_eq!(err, BrowserError::Timeout("Page.navigate".into()));
    }

    #[test]
    fn probe_expression_avoids_layout_forcing_apis() {
        assert!(
            !PROBE_EXPRESSION.contains("innerText"),
            "PROBE_EXPRESSION must not read innerText (forces CSS style recalc on Obscura)"
        );
        assert!(!PROBE_EXPRESSION.contains("getComputedStyle"));
        assert!(PROBE_EXPRESSION.contains("childNodes"));
    }

    #[test]
    fn stable_loading_requires_substantial_text_and_consecutive_stability() {
        let mut tracker = NavReadinessTracker::default();
        let make = |href: &str, title: &str, text_len: u64| NavProbe {
            href: href.into(),
            ready_state: "loading".into(),
            title: title.into(),
            text_len,
        };

        // Below STABLE_LOADING_TEXT_MIN never triggers even after many probes.
        for _ in 0..8 {
            assert!(!tracker.observe_pending(
                &make(
                    "https://www.reddit.com/r/rust/",
                    "r/rust",
                    STABLE_LOADING_TEXT_MIN - 1
                ),
                "https://www.reddit.com/r/rust/",
                None,
                STABLE_LOADING_PROBES,
            ));
        }

        // Challenge page with large text in loading state must be rejected.
        for _ in 0..6 {
            assert!(!tracker.observe_pending(
                &make(
                    "https://www.reddit.com/r/rust/?js_challenge=1",
                    "Reddit",
                    1500
                ),
                "https://www.reddit.com/r/rust/",
                None,
                STABLE_LOADING_PROBES,
            ));
        }

        // Reused tab showing prior_url must be rejected.
        for _ in 0..6 {
            assert!(!tracker.observe_pending(
                &make("https://old.example/", "Old", 1500),
                "https://www.reddit.com/r/rust/",
                Some("https://old.example/"),
                STABLE_LOADING_PROBES,
            ));
        }

        // Genuine content growth resets the streak until it stabilizes.
        for len in [500, 900, 1400, 1800] {
            assert!(!tracker.observe_pending(
                &make("https://www.reddit.com/r/rust/", "r/rust", len),
                "https://www.reddit.com/r/rust/",
                None,
                4,
            ));
        }
        // Anchor is now 1800 (streak = 1). Three more stable probes (including
        // minor live-ticker jitter within 5%) complete the 4-probe streak.
        assert!(!tracker.observe_pending(
            &make("https://www.reddit.com/r/rust/", "r/rust", 1806),
            "https://www.reddit.com/r/rust/",
            None,
            4,
        ));
        assert!(!tracker.observe_pending(
            &make("https://www.reddit.com/r/rust/", "r/rust", 1798),
            "https://www.reddit.com/r/rust/",
            None,
            4,
        ));
        assert!(tracker.observe_pending(
            &make("https://www.reddit.com/r/rust/", "r/rust", 1802),
            "https://www.reddit.com/r/rust/",
            None,
            4,
        ));
    }

    #[test]
    fn stable_loading_resets_on_slow_monotonic_drift_and_href_change() {
        let mut tracker = NavReadinessTracker::default();
        let make = |href: &str, text_len: u64| NavProbe {
            href: href.into(),
            ready_state: "loading".into(),
            title: "r/rust".into(),
            text_len,
        };

        // Anchor 400 has tolerance max(400/20=20, 16) = 20.
        // 400 (streak 1) -> 415 (streak 2) -> 430 (diff 30 > 20 -> resets to anchor 430, streak 1)
        // -> 445 (streak 2): must NOT trigger at 4 probes.
        for len in [400, 415, 430, 445] {
            assert!(!tracker.observe_pending(
                &make("https://www.reddit.com/r/rust/", len),
                "https://www.reddit.com/r/rust/",
                None,
                4,
            ));
        }

        // Href change resets the streak even with identical text_len.
        let mut tracker2 = NavReadinessTracker::default();
        assert!(!tracker2.observe_pending(
            &make("https://www.reddit.com/r/rust/", 1200),
            "https://www.reddit.com/r/rust/",
            None,
            3,
        ));
        assert!(!tracker2.observe_pending(
            &make("https://www.reddit.com/r/rust/", 1200),
            "https://www.reddit.com/r/rust/",
            None,
            3,
        ));
        assert!(!tracker2.observe_pending(
            &make("https://www.reddit.com/r/rust/?feed=home", 1200),
            "https://www.reddit.com/r/rust/",
            None,
            3,
        ));
        assert!(!tracker2.observe_pending(
            &make("https://www.reddit.com/r/rust/?feed=home", 1200),
            "https://www.reddit.com/r/rust/",
            None,
            3,
        ));
        assert!(tracker2.observe_pending(
            &make("https://www.reddit.com/r/rust/?feed=home", 1200),
            "https://www.reddit.com/r/rust/",
            None,
            3,
        ));
    }

    #[tokio::test]
    async fn fast_timing_stable_loading_exits_early_after_content_stabilizes() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let count = Arc::new(AtomicUsize::new(0));
        // Probes 0..=1 show growing text; probes 2..=4 stabilize around 1500
        // (FAST_TIMING.stable_loading_probes == 3) while readyState stays "loading".
        let endpoint = spawn_mock_cdp(count.clone(), |idx| {
            let len = match idx {
                0 => 600,
                1 => 1100,
                2 => 1500,
                3 => 1506,
                _ => 1500,
            };
            MockProbe::Reply(json!({
                "href": "https://example.test/",
                "state": "loading",
                "title": "Heavy SPA",
                "len": len
            }))
        })
        .await;
        let client = crate::BrowserClient::connect(&endpoint).await.unwrap();
        let page = client.open_page(false).await.unwrap();

        let started = std::time::Instant::now();
        let outcome = run_with_timing(&page, Duration::from_secs(10), FAST_TIMING)
            .await
            .expect("stable substantial loading content must return early");
        assert!(matches!(outcome, PendingNavOutcome::EarlyReady));
        assert_eq!(count.load(Ordering::SeqCst), 5);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn probe_rejects_waf_interstitial_urls_and_titles() {
        let mut tracker = NavReadinessTracker::default();
        let cases = [
            ("https://geo.captcha-delivery.com/captcha/", "Captcha"),
            (
                "https://example.test/_incapsula_resource?SWJIYLWA=1",
                "Site",
            ),
            ("https://example.test/cdn-cgi/l/chk_jschl", "Redirect"),
            ("https://example.test/", "Verify you are human"),
            ("https://example.test/", "Human Verification"),
            ("https://example.test/", "Pardon Our Interruption"),
            ("https://example.test/", "DDoS-Guard"),
            ("https://example.test/", "One more step"),
            (
                "https://example.test/",
                "Access to this page has been denied",
            ),
        ];
        for (href, title) in cases {
            let probe = NavProbe {
                href: href.into(),
                ready_state: "complete".into(),
                title: title.into(),
                text_len: 1200,
            };
            assert!(
                !tracker.observe_pending(
                    &probe,
                    "https://example.test/",
                    None,
                    STABLE_LOADING_PROBES
                ),
                "WAF interstitial ({href}, {title}) must not trigger early readiness"
            );
        }
    }

    #[tokio::test]
    async fn fast_timing_disabling_early_ready_waits_for_navigate_ack() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let count = Arc::new(AtomicUsize::new(0));
        let endpoint = spawn_mock_cdp(count.clone(), |idx| {
            if idx < 3 {
                MockProbe::Reply(json!({
                    "href": "https://example.test/",
                    "state": "complete",
                    "title": "Ready",
                    "len": 2000
                }))
            } else {
                MockProbe::AckNavigate
            }
        })
        .await;
        let client = crate::BrowserClient::connect(&endpoint).await.unwrap();
        let page = client.open_page(false).await.unwrap();

        let timing = PendingNavTiming {
            allow_early_ready: false,
            ..FAST_TIMING
        };
        let outcome = run_with_timing(&page, Duration::from_secs(10), timing)
            .await
            .expect("navigation with allow_early_ready=false must await Page.navigate ack");
        assert!(matches!(outcome, PendingNavOutcome::Acknowledged(_)));
        assert_eq!(count.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn monotonic_growth_loading_exits_early_on_growing_spa_dom() {
        let mut tracker = NavReadinessTracker::default();
        let make = |href: &str, text_len: u64| NavProbe {
            href: href.into(),
            ready_state: "loading".into(),
            title: "r/rust".into(),
            text_len,
        };

        // Live-growing Reddit/SPA DOM: each probe grows >5% so
        // stable_loading_streak resets every time, but monotonic growth >= 1200
        // triggers early readiness on probe 3.
        assert!(!tracker.observe_pending(
            &make("https://www.reddit.com/r/rust/", 1200),
            "https://www.reddit.com/r/rust/",
            None,
            STABLE_LOADING_PROBES,
        ));
        assert!(!tracker.observe_pending(
            &make("https://www.reddit.com/r/rust/", 1450),
            "https://www.reddit.com/r/rust/",
            None,
            STABLE_LOADING_PROBES,
        ));
        assert!(tracker.observe_pending(
            &make("https://www.reddit.com/r/rust/", 1750),
            "https://www.reddit.com/r/rust/",
            None,
            STABLE_LOADING_PROBES,
        ));

        // Challenge page with growing text must still be rejected.
        let mut challenge_tracker = NavReadinessTracker::default();
        for len in [1200, 1500, 1900, 2400] {
            assert!(!challenge_tracker.observe_pending(
                &make("https://www.reddit.com/r/rust/?js_challenge=1", len),
                "https://www.reddit.com/r/rust/",
                None,
                STABLE_LOADING_PROBES,
            ));
        }

        // Oscillating substantial DOM (neither stable nor strictly growing)
        // still exits at SUBSTANTIAL_LOADING_CEILING_PROBES.
        let mut osc_tracker = NavReadinessTracker::default();
        let mut triggered_at = None;
        for i in 0..SUBSTANTIAL_LOADING_CEILING_PROBES {
            let len = if i % 2 == 0 { 1600 } else { 1300 };
            if osc_tracker.observe_pending(
                &make("https://www.reddit.com/r/rust/", len),
                "https://www.reddit.com/r/rust/",
                None,
                STABLE_LOADING_PROBES,
            ) {
                triggered_at = Some(i + 1);
                break;
            }
        }
        assert_eq!(triggered_at, Some(SUBSTANTIAL_LOADING_CEILING_PROBES));
    }

    #[test]
    fn chrome_fast_exit_exits_rich_idle_pages_and_blocks_challenges_and_inflight_spas() {
        let mut tracker = NavReadinessTracker::default();
        let rich_loading = NavProbe {
            href: "https://docs.rs/tokio/latest/tokio/".into(),
            ready_state: "loading".into(),
            title: "tokio - Rust".into(),
            text_len: RICH_STABLE_FAST_EXIT_TEXT_MIN,
        };
        assert_eq!(
            tracker.observe_chrome_fast_exit(
                &rich_loading,
                "https://docs.rs/tokio/latest/tokio/",
                None,
                false,
            ),
            PostCommitReadiness::NotReady
        );
        assert_eq!(
            tracker.observe_chrome_fast_exit(
                &rich_loading,
                "https://docs.rs/tokio/latest/tokio/",
                None,
                false,
            ),
            PostCommitReadiness::StableLoading
        );

        // Mixed-case WAF title/href markers are still rejected by single-pass matcher.
        let mut waf_tracker = NavReadinessTracker::default();
        let mixed_waf = NavProbe {
            href: "https://site.test/CDN-CGI/Challenge-Platform/h/g".into(),
            ready_state: "complete".into(),
            title: "Clean Title".into(),
            text_len: 5_000,
        };
        assert_eq!(
            waf_tracker.observe_chrome_fast_exit(&mixed_waf, "https://site.test/", None, false),
            PostCommitReadiness::NotReady
        );
        let mixed_title = NavProbe {
            href: "https://site.test/".into(),
            ready_state: "complete".into(),
            title: "VERIFY YOU ARE HUMAN please".into(),
            text_len: 5_000,
        };
        assert_eq!(
            waf_tracker.observe_chrome_fast_exit(&mixed_title, "https://site.test/", None, false),
            PostCommitReadiness::NotReady
        );
    }

    /// Release micro-benchmark: 100,000 readiness evaluations (`observe_chrome_fast_exit`
    /// and `evaluate_content_readiness`).
    ///
    /// Run with:
    /// `CARGO_SAFE_JOBS=2 ./scripts/cargo-safe test --release -p rustscrapling-browser --lib bench_readiness_100k -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_readiness_100k() {
        use std::hint::black_box;
        use std::time::Instant;

        let probes = [
            NavProbe {
                href: "https://www.reddit.com/r/rust/?js_challenge=1".into(),
                ready_state: "loading".into(),
                title: "Just a moment...".into(),
                text_len: 600,
            },
            NavProbe {
                href: "https://www.reddit.com/r/rust/".into(),
                ready_state: "loading".into(),
                title: "r/rust".into(),
                text_len: 1350,
            },
            NavProbe {
                href: "https://www.reddit.com/r/rust/".into(),
                ready_state: "loading".into(),
                title: "r/rust".into(),
                text_len: 1360,
            },
            NavProbe {
                href: "https://www.reddit.com/r/rust/".into(),
                ready_state: "interactive".into(),
                title: "r/rust".into(),
                text_len: 1800,
            },
            NavProbe {
                href: "https://www.reddit.com/r/rust/".into(),
                ready_state: "complete".into(),
                title: "r/rust".into(),
                text_len: 2200,
            },
        ];

        let target = "https://www.reddit.com/r/rust/";
        let prior = Some("https://www.reddit.com/r/programming/");
        let iters = 100_000usize;

        let t0 = Instant::now();
        let mut ready = 0usize;
        for _ in 0..iters {
            let mut tracker = NavReadinessTracker::default();
            for p in &probes {
                if tracker.observe_chrome_fast_exit(black_box(p), target, prior, false)
                    != PostCommitReadiness::NotReady
                {
                    ready += 1;
                }
            }
        }
        let nav_ms = t0.elapsed().as_secs_f64() * 1e3;

        let t1 = Instant::now();
        let mut exits = 0usize;
        for i in 0..iters {
            let snap = PageActivity {
                text: Some(if i % 3 == 0 { 500 } else { 40 }),
                nodes: Some(42),
            };
            let v = evaluate_content_readiness(
                black_box(crate::BrowserBackend::Chrome),
                Duration::from_millis(950),
                black_box(snap),
                Some(42),
                false,
                Duration::from_millis(900),
            );
            if v.should_exit() {
                exits += 1;
            }
        }
        let cw_ms = t1.elapsed().as_secs_f64() * 1e3;

        println!("=== bench_readiness_100k (release) ===");
        println!(
            "observe_chrome_fast_exit (100,000 seqs = 500,000 probes): {nav_ms:.3} ms ({:.1} ns/probe, ready={ready})",
            nav_ms * 1e6 / (iters * probes.len()) as f64
        );
        println!(
            "evaluate_content_readiness (100,000 evals):               {cw_ms:.3} ms ({:.1} ns/eval, exits={exits})",
            cw_ms * 1e6 / iters as f64
        );
        assert_eq!(ready, 300_000);
        assert_eq!(exits, 100_000);
    }
}
