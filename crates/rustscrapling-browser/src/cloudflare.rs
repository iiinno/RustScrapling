//! Cloudflare interstitial and Turnstile solving, ported from upstream
//! `_cloudflare_solver` (pinned Scrapling v0.5, `_browsers/_stealth.py`).
//! Written against `BrowserPage` so both the MCP executor and the CLI
//! acquisition tier run the same solver.
//!
//! The loop shape follows the pin one-for-one: a solve pass is re-entered
//! recursively upstream and iteratively here, the cap is
//! `__CF_MAX_SOLVE_ATTEMPTS__` (3 passes), every retry starts with a 5 s
//! network-idle wait, and each wait's interval is the upstream constant.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tokio::time::{sleep, Instant};

pub use crate::actions::{
    minimum_jerk_s, minimum_jerk_velocity, plan_human_trajectory, HumanTrajectoryConfig,
    TrajectoryPoint,
};
use crate::{BrowserAction, BrowserError, BrowserPage, LoadState, MouseButton};

/// Upstream `_detect_cloudflare`: the flavour decides which solve path runs, so
/// it is read from the document rather than from the status code.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CloudflareChallenge {
    NonInteractive,
    Managed,
    Interactive,
    Embedded,
}

impl CloudflareChallenge {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NonInteractive => "non-interactive",
            Self::Managed => "managed",
            Self::Interactive => "interactive",
            Self::Embedded => "embedded",
        }
    }
}

/// `__CF_MAX_SOLVE_ATTEMPTS__`. Upstream gives up once the number of solve
/// passes already done reaches this value, so a stuck challenge is clicked
/// three times before the solver stops.
const MAX_SOLVE_ATTEMPTS: u32 = 3;
/// `deadline = monotonic() + 5` around the detection loop.
const DETECT_WINDOW: Duration = Duration::from_secs(5);
/// `for poll in range(51)`; the document is re-read every fifth poll, so a
/// challenge is inspected every 500 ms while the tick sleeps 100 ms.
const DETECT_POLLS: u32 = 51;
const DETECT_READ_EVERY: u32 = 5;
const DETECT_SLEEP: Duration = Duration::from_millis(100);
/// `self._wait_for_networkidle(page, timeout=5000)` on embedded Turnstile.
const RETRY_NETWORK_IDLE_MS: f64 = 5_000.0;
/// Total budget for a non-interactive interstitial to replace itself, and the
/// fallback poll cadence when no CDP navigation/lifecycle event arrives.
const NON_INTERACTIVE_WINDOW: Duration = Duration::from_secs(10);
const NON_INTERACTIVE_POLL: Duration = Duration::from_millis(100);
/// Budget per stage while waiting for the widget iframe to mount and become
/// visible, woken immediately on CDP frame/target events or every 50/25 ms.
const WIDGET_STAGE_WINDOW: Duration = Duration::from_secs(10);
const WIDGET_POLL: Duration = Duration::from_millis(50);
const WIDGET_VISIBLE_POLL: Duration = Duration::from_millis(25);
/// Budget for the challenge to clear after a press, woken on CDP events or
/// every 100 ms.
const CLEAR_WINDOW: Duration = Duration::from_secs(10);
const CLEAR_POLL: Duration = Duration::from_millis(100);
/// `page.wait_for_timeout(1000)` before a retry with no measurable widget.
const MISSING_WIDGET_PAUSE: Duration = Duration::from_secs(1);
/// Upstream waits up to 5 s for the embedded widget's iframe (50 x 100 ms).
const EMBEDDED_POLLS: u32 = 50;

/// Detect Cloudflare interstitial challenges (`NonInteractive`, `Managed`,
/// `Interactive`) in a single pass over `html`, skipping embedded Turnstile
/// `<script src=...>` scanning.
pub(crate) fn detect_cloudflare_interstitial(html: &str) -> Option<CloudflareChallenge> {
    const NEEDLE: &str = "cType: '";
    let mut from = 0;
    let mut saw_any_ctype = false;
    let mut found_managed = false;
    let mut found_interactive = false;
    while let Some(rel) = html[from..].find(NEEDLE) {
        saw_any_ctype = true;
        let after = &html[from + rel + NEEDLE.len()..];
        if after.starts_with("non-interactive'") {
            return Some(CloudflareChallenge::NonInteractive);
        }
        if after.starts_with("managed'") {
            found_managed = true;
        } else if after.starts_with("interactive'") {
            found_interactive = true;
        }
        from += rel + NEEDLE.len();
    }
    if found_managed {
        return Some(CloudflareChallenge::Managed);
    }
    if found_interactive {
        return Some(CloudflareChallenge::Interactive);
    }
    // An interstitial whose `cType` upstream does not list (Stack Overflow
    // serves `precursor_interstitial`, 2026-12) is waited out like the
    // non-interactive page: it either clears itself or turns into one of the
    // types above, which the solver then handles. Upstream passes these only
    // because Playwright reads the page later; reading at load returned the
    // interstitial's 403 (D-041).
    if saw_any_ctype && html.contains("_cf_chl_opt") {
        return Some(CloudflareChallenge::NonInteractive);
    }
    None
}

pub fn detect_cloudflare(html: &str) -> Option<CloudflareChallenge> {
    if let Some(interstitial) = detect_cloudflare_interstitial(html) {
        return Some(interstitial);
    }
    // Upstream: `script[src*="challenges.cloudflare.com/turnstile/v"]`.
    // A Turnstile widget embedded in a form is not an interstitial; the
    // caller treats it as already cleared, exactly like `_challenge_cleared`.
    if script_src_contains(html, "challenges.cloudflare.com/turnstile/v") {
        return Some(CloudflareChallenge::Embedded);
    }
    None
}

/// Whether a `<script src=...>` tag contains `needle`. A plain substring test
/// would also match preconnect hints and JavaScript string literals, and
/// Cloudflare's Bot Fight Mode scripts live on ordinary pages.
fn find_ascii_ci(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if needle.len() > haystack.len() {
        return None;
    }
    let first = needle[0].to_ascii_lowercase();
    let first_upper = first.to_ascii_uppercase();
    let last = needle.len() - 1;
    let last_lower = needle[last].to_ascii_lowercase();
    let mut i = 0;
    let limit = haystack.len() - needle.len();
    while i <= limit {
        let b = haystack[i];
        if (b == first || b == first_upper)
            && haystack[i + last].to_ascii_lowercase() == last_lower
            && haystack[i..i + needle.len()].eq_ignore_ascii_case(needle)
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn script_src_contains(html: &str, needle: &str) -> bool {
    let bytes = html.as_bytes();
    let needle_bytes = needle.as_bytes();
    let mut from = 0;
    while let Some(rel) = find_ascii_ci(&bytes[from..], needle_bytes) {
        let at = from + rel;
        if let Some(open) = bytes[..at].iter().rposition(|&b| b == b'<') {
            let tag = &bytes[open..at];
            if tag.len() >= 7
                && tag[..7].eq_ignore_ascii_case(b"<script")
                && !tag.contains(&b'>')
                && find_ascii_ci(tag, b"src").is_some()
            {
                return true;
            }
        }
        from = at + needle_bytes.len();
    }
    false
}

/// Solve whatever challenge the page currently shows. `Ok` means no challenge
/// remains; a challenge that survives the retries is a typed error, so a
/// challenge page can never be reported as a successful fetch.
pub async fn solve_cloudflare(page: &BrowserPage, timeout_ms: f64) -> Result<(), BrowserError> {
    solve_cloudflare_inner(page, None, timeout_ms).await
}

/// Solve a challenge that the caller already detected on the current document,
/// avoiding a duplicate DOM read on the first pass.
pub(crate) async fn solve_detected_cloudflare(
    page: &BrowserPage,
    initial: CloudflareChallenge,
    timeout_ms: f64,
) -> Result<(), BrowserError> {
    solve_cloudflare_inner(page, Some(initial), timeout_ms).await
}

async fn solve_cloudflare_inner(
    page: &BrowserPage,
    mut initial: Option<CloudflareChallenge>,
    timeout_ms: f64,
) -> Result<(), BrowserError> {
    let mut attempts: u32 = 0;
    loop {
        if attempts > 0 {
            let _ = wait_for_parsed(page, timeout_ms.min(RETRY_NETWORK_IDLE_MS)).await;
        }
        let challenge = if let Some(found) = initial.take() {
            if found == CloudflareChallenge::Embedded && !challenge_frame_present(page).await? {
                return Ok(());
            }
            found
        } else {
            let Some(found) = detect_in_window(page, attempts).await? else {
                return Ok(());
            };
            found
        };
        if attempts >= MAX_SOLVE_ATTEMPTS {
            // Upstream logs "Failed to solve ... after N attempts, returning
            // the page as is". D-021 keeps the typed refusal instead: a
            // challenge page is never handed back as a successful fetch.
            return Err(BrowserError::Blocked(format!(
                "Cloudflare {} challenge was not cleared after {attempts} attempts",
                challenge.as_str()
            )));
        }
        attempts += 1;
        if challenge == CloudflareChallenge::Embedded {
            // `_challenge_cleared` is true for "embedded" by definition: a
            // Turnstile widget inside a form is not an interstitial.
            solve_embedded(page, timeout_ms).await?;
            return Ok(());
        }
        if challenge == CloudflareChallenge::NonInteractive {
            if wait_for_non_interactive(page, timeout_ms).await? {
                return Ok(());
            }
            continue;
        }
        match locate_widget(page, challenge).await? {
            Widget::Box { x, y } => {
                press_widget(page, x, y, timeout_ms).await;
                wait_for_challenge_clear(page).await?;
                wait_for_parsed(page, timeout_ms).await?;
                if challenge_cleared(page).await? {
                    return Ok(());
                }
            }
            Widget::Settled => return Ok(()),
            // The iframe mounted but never became visible: upstream recurses
            // straight into the next pass.
            Widget::Hidden => continue,
            Widget::Absent => {
                sleep(MISSING_WIDGET_PAUSE).await;
                continue;
            }
        }
    }
}

/// Upstream's detection loop: a 5 s window during which the document is read
/// every 500 ms, but only on the first pass. A retry inspects the page once
/// (the network-idle wait above already gave it time to settle) and gives up
/// on the window immediately.
async fn detect_in_window(
    page: &BrowserPage,
    attempts: u32,
) -> Result<Option<CloudflareChallenge>, BrowserError> {
    let deadline = Instant::now() + DETECT_WINDOW;
    let mut challenge = None;
    for poll in 0..DETECT_POLLS {
        if poll % DETECT_READ_EVERY == 0 || Instant::now() >= deadline {
            challenge = detect_cloudflare(&page.source_with_shadow(false).await?);
            if let Some(found) = challenge {
                // A Turnstile script tag alone is not an interstitial: upstream
                // also requires the challenge-platform iframe.
                if found != CloudflareChallenge::Embedded || challenge_frame_present(page).await? {
                    break;
                }
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if attempts > 0 || poll + 1 == DETECT_POLLS || remaining.is_zero() {
            challenge = None;
            break;
        }
        sleep(remaining.min(DETECT_SLEEP)).await;
    }
    Ok(challenge)
}

/// A measurable Turnstile widget. `Hidden` and `Absent` are separate because
/// upstream pauses only before the second one.
enum Widget {
    /// Clickable top-left corner in viewport pixels.
    Box { x: f64, y: f64 },
    /// The challenge disappeared on its own.
    Settled,
    /// The widget iframe mounted but never became visible.
    Hidden,
    /// No widget could be measured anywhere on the page.
    Absent,
}

/// One measurement of the widget iframe. `frame` reports whether the
/// challenge-platform iframe is mounted; `corner` is its top-left viewport
/// position, or — when `fallback` is set and no iframe is mounted — the last
/// `.main-content p+div>div>div` box, which upstream uses for an interstitial
/// whose widget has no iframe.
struct Probe {
    frame: bool,
    corner: Option<(f64, f64)>,
}

async fn probe_widget(
    page: &BrowserPage,
    challenge: CloudflareChallenge,
    fallback: bool,
) -> Result<Probe, BrowserError> {
    // Upstream finds the widget with `page.frame(url=__CF_PATTERN__)`, which
    // walks the browser's frame tree. Cloudflare mounts the iframe inside a
    // closed shadow root, so `document.querySelectorAll('iframe')` never sees
    // it: a DOM-only search waited out every poll and then clicked a fallback
    // box late, three times over, and the challenge never cleared.
    if let Some((frame_id, owner_node)) = challenge_frame(page).await? {
        return Ok(Probe {
            frame: true,
            corner: frame_owner_corner(page, &frame_id, owner_node).await,
        });
    }
    if !fallback || challenge == CloudflareChallenge::Embedded {
        return Ok(Probe {
            frame: false,
            corner: None,
        });
    }
    // Upstream's box selector for an interstitial whose widget has no iframe.
    const SCRIPT: &str = r#"function() {
        const boxes = document.querySelectorAll('.main-content p+div>div>div');
        const element = boxes[boxes.length - 1];
        if (!element) return null;
        const rect = element.getBoundingClientRect();
        if (!rect.width || !rect.height) return null;
        return { x: rect.x, y: rect.y };
    }"#;
    let measured = page.evaluate_expression(SCRIPT, None, true).await?;
    let corner = measured
        .get("x")
        .and_then(Value::as_f64)
        .zip(measured.get("y").and_then(Value::as_f64));
    Ok(Probe {
        frame: false,
        corner,
    })
}

/// Upstream `__CF_PATTERN__`: `^https?://challenges\.cloudflare\.com/cdn-cgi/challenge-platform/`.
fn is_challenge_frame_url(url: &str) -> bool {
    ["https://", "http://"].iter().any(|scheme| {
        url.strip_prefix(scheme).is_some_and(|rest| {
            rest.starts_with("challenges.cloudflare.com/cdn-cgi/challenge-platform/")
        })
    })
}

/// The id (and, when already resolved, owner `backendNodeId`) of the first
/// frame in the page's frame tree whose URL is the Turnstile challenge
/// platform, like upstream's `page.frame(url=...)`.
async fn challenge_frame(
    page: &BrowserPage,
) -> Result<Option<(String, Option<i64>)>, BrowserError> {
    let tree = page.raw("Page.getFrameTree", json!({})).await?;
    let mut pending = vec![&tree["frameTree"]];
    while let Some(node) = pending.pop() {
        let frame = &node["frame"];
        if frame["url"].as_str().is_some_and(is_challenge_frame_url) {
            return Ok(frame["id"].as_str().map(|id| (id.to_owned(), None)));
        }
        if let Some(children) = node["childFrames"].as_array() {
            pending.extend(children.iter());
        }
    }
    // A cross-origin widget runs out of process: Chrome lists it as an
    // `iframe` target, not in this page's frame tree, and its frame id is its
    // target id. Only a frame this page owns is taken, so a widget open in
    // another tab of the same browser is never measured here.
    let targets = page.raw("Target.getTargets", json!({})).await?;
    for info in targets["targetInfos"].as_array().into_iter().flatten() {
        if info["type"].as_str() != Some("iframe")
            || !info["url"].as_str().is_some_and(is_challenge_frame_url)
        {
            continue;
        }
        let Some(id) = info["targetId"].as_str() else {
            continue;
        };
        if let Ok(owner) = page
            .raw("DOM.getFrameOwner", json!({ "frameId": id }))
            .await
        {
            return Ok(Some((id.to_owned(), owner["backendNodeId"].as_i64())));
        }
    }
    Ok(None)
}

/// Top-left viewport corner of the `<iframe>` element that owns `frame_id`,
/// or `None` while it has no visible box (upstream `frame_element()
/// .bounding_box()`). The owner is resolved by the browser, so a closed
/// shadow root does not hide it.
async fn frame_owner_corner(
    page: &BrowserPage,
    frame_id: &str,
    known_owner: Option<i64>,
) -> Option<(f64, f64)> {
    let node = match known_owner {
        Some(node) => node,
        None => page
            .raw("DOM.getFrameOwner", json!({ "frameId": frame_id }))
            .await
            .ok()?["backendNodeId"]
            .as_i64()?,
    };
    let model = page
        .raw("DOM.getBoxModel", json!({ "backendNodeId": node }))
        .await
        .ok()?;
    let model = &model["model"];
    if model["width"].as_f64()? <= 0.0 || model["height"].as_f64()? <= 0.0 {
        return None;
    }
    let border: Vec<f64> = model["border"]
        .as_array()?
        .iter()
        .filter_map(Value::as_f64)
        .collect();
    if border.len() != 8 {
        return None;
    }
    let x = border
        .iter()
        .step_by(2)
        .copied()
        .fold(f64::INFINITY, f64::min);
    let y = border
        .iter()
        .skip(1)
        .step_by(2)
        .copied()
        .fold(f64::INFINITY, f64::min);
    Some((x, y))
}

/// Whether upstream's `page.frame(url=__CF_PATTERN__)` would find the widget.
async fn challenge_frame_present(page: &BrowserPage) -> Result<bool, BrowserError> {
    Ok(probe_widget(page, CloudflareChallenge::Embedded, false)
        .await?
        .frame)
}

/// Two-stage event-driven wait for the widget: up to 10 s for the iframe to
/// mount (or for the challenge to clear itself), then up to 10 s for the box to
/// become visible, then the `.main-content` fallback before retrying.
async fn locate_widget(
    page: &BrowserPage,
    challenge: CloudflareChallenge,
) -> Result<Widget, BrowserError> {
    let mut mounted = false;
    let mount_deadline = Instant::now() + WIDGET_STAGE_WINDOW;
    loop {
        let notified = page.monitor_notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let probe = probe_widget(page, challenge, false).await?;
        if let Some((x, y)) = probe.corner {
            return Ok(Widget::Box { x, y });
        }
        if challenge_cleared(page).await? {
            return Ok(Widget::Settled);
        }
        if probe.frame {
            mounted = true;
            break;
        }
        let remaining = mount_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let _ = tokio::time::timeout(remaining.min(WIDGET_POLL), notified).await;
    }
    if mounted && challenge != CloudflareChallenge::Embedded {
        let visible_deadline = Instant::now() + WIDGET_STAGE_WINDOW;
        loop {
            let notified = page.monitor_notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let probe = probe_widget(page, challenge, false).await?;
            if let Some((x, y)) = probe.corner {
                return Ok(Widget::Box { x, y });
            }
            if challenge_cleared(page).await? {
                return Ok(Widget::Settled);
            }
            let remaining = visible_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let _ = tokio::time::timeout(remaining.min(WIDGET_VISIBLE_POLL), notified).await;
        }
        // `iframe.frame_element().is_visible()` never became true: upstream
        // recurses without the box-selector fallback.
        return Ok(Widget::Hidden);
    }
    let probe = probe_widget(page, challenge, true).await?;
    if let Some((x, y)) = probe.corner {
        return Ok(Widget::Box { x, y });
    }
    if challenge_cleared(page).await? {
        return Ok(Widget::Settled);
    }
    Ok(Widget::Absent)
}

/// Upstream presses 26-28 px right and 25-27 px below the box corner with a
/// 100-200 ms press delay; a failed click is not fatal there either.
/// Approaches the checkbox along a minimum-jerk human trajectory via raw CDP
/// `Input.dispatchMouseEvent` (zero `Runtime.enable`).
async fn press_widget(page: &BrowserPage, x: f64, y: f64, timeout_ms: f64) {
    let target_x = x + jitter(26.0);
    let target_y = y + jitter(25.0);
    let cfg = HumanTrajectoryConfig::turnstile();
    let click = page.human_click_point(
        target_x,
        target_y,
        MouseButton::Left,
        1,
        press_delay(),
        &cfg,
    );
    if timeout_ms > 0.0 && timeout_ms.is_finite() {
        if let Ok(budget) = Duration::try_from_secs_f64(timeout_ms / 1000.0) {
            let _ = tokio::time::timeout(budget, click).await;
            return;
        }
    }
    let _ = click.await;
}

/// The wait-page path: wake on main-frame navigation/lifecycle events until
/// the non-interactive interstitial replaces itself, wait for the landing
/// document to finish parsing (`DOMContentLoaded`), then confirm clearance.
async fn wait_for_non_interactive(
    page: &BrowserPage,
    timeout_ms: f64,
) -> Result<bool, BrowserError> {
    let deadline = Instant::now() + NON_INTERACTIVE_WINDOW;
    let mut last_read: Option<Instant> = None;
    let mut last_loader = page.main_loader_id();
    loop {
        let notified = page.monitor_notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let mut wait_cap = NON_INTERACTIVE_POLL;
        if !page.is_main_navigating() {
            let loader = page.main_loader_id();
            let elapsed_since_read = last_read.map(|at| at.elapsed());
            let should_read = loader != last_loader
                || elapsed_since_read.is_none_or(|elapsed| elapsed >= NON_INTERACTIVE_POLL);
            if should_read {
                last_loader = loader;
                last_read = Some(Instant::now());
                let html = page.source_with_shadow(false).await?;
                if detect_cloudflare(&html) != Some(CloudflareChallenge::NonInteractive) {
                    break;
                }
            } else if let Some(elapsed) = elapsed_since_read {
                wait_cap = NON_INTERACTIVE_POLL.saturating_sub(elapsed);
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let _ = tokio::time::timeout(remaining.min(wait_cap), notified).await;
    }
    wait_for_parsed(page, timeout_ms).await?;
    challenge_cleared(page).await
}

/// Press a Turnstile widget embedded in the page's own form. Upstream waits for
/// the cross-origin iframe, then for page stability, presses the checkbox and
/// settles the page again. It never reports a failure: the page is an ordinary
/// page with a widget, not an interstitial.
async fn solve_embedded(page: &BrowserPage, timeout_ms: f64) -> Result<(), BrowserError> {
    let mut corner = None;
    for _ in 0..EMBEDDED_POLLS {
        if let Some(found) = probe_widget(page, CloudflareChallenge::Embedded, false)
            .await?
            .corner
        {
            corner = Some(found);
            break;
        }
        sleep(CLEAR_POLL).await;
    }
    let Some((x, y)) = corner else {
        return Ok(());
    };
    wait_for_parsed(page, timeout_ms).await?;
    // Upstream clicks the checkbox with a 10 s timeout.
    press_widget(page, x, y, timeout_ms.min(10_000.0)).await;
    best_effort_network_idle(page, RETRY_NETWORK_IDLE_MS).await;
    wait_for_parsed(page, timeout_ms).await
}

/// Wait for any in-flight main-frame navigation to commit and for the
/// resulting document to finish parsing (`DOMContentLoaded` or
/// `document.readyState` in `interactive`/`complete`). Avoids waiting for
/// `load`, which ad-heavy landing pages (Stack Overflow) can hold for 25+ s
/// while the document is already readable (D-058, D-059).
pub(crate) async fn wait_for_parsed(
    page: &BrowserPage,
    timeout_ms: f64,
) -> Result<(), BrowserError> {
    let budget = Duration::try_from_secs_f64((timeout_ms / 1000.0).max(0.0))
        .unwrap_or(Duration::from_secs(30));
    let deadline = Instant::now() + budget;
    loop {
        while page.is_main_navigating() {
            let notified = page.monitor_notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !page.is_main_navigating() {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(BrowserError::Timeout(
                    "Cloudflare solver navigation wait timed out".into(),
                ));
            }
            let _ = tokio::time::timeout(remaining.min(CLEAR_POLL), notified).await;
        }
        let remaining_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_secs_f64()
            * 1000.0;
        wait_for_load(page, LoadState::DomContentLoaded, remaining_ms.max(1.0)).await?;
        if !page.is_main_navigating() {
            return Ok(());
        }
    }
}

/// A load-state wait that, unlike the network-idle one, is not swallowed:
/// upstream lets `wait_for_load_state` raise.
async fn wait_for_load(
    page: &BrowserPage,
    state: LoadState,
    timeout_ms: f64,
) -> Result<(), BrowserError> {
    page.run_actions(&[BrowserAction::WaitLoad { state, timeout_ms }], false)
        .await
        .map_err(|error| {
            if error.timed_out {
                BrowserError::Timeout(format!("Cloudflare solver load wait: {error}"))
            } else {
                BrowserError::Protocol(format!("Cloudflare solver load wait: {error}"))
            }
        })
}

/// Event-driven settle after [`solve_cloudflare`]: wait past any post-solve
/// navigation or redirect stub (3xx / transient 403/503, D-043) until the
/// landing document is parsed and cleared, without paying fixed `networkIdle`,
/// `load`, or duplicate-HTML polling waits (D-059).
pub(crate) async fn settle_after_solve(
    page: &BrowserPage,
    timeout_ms: f64,
) -> Result<(), BrowserError> {
    let budget = Duration::try_from_secs_f64((timeout_ms / 1000.0).max(0.0))
        .unwrap_or(SETTLE_WINDOW)
        .min(SETTLE_WINDOW);
    let started = Instant::now();
    let deadline = started + budget;
    let mut verified_loader = page.main_loader_id();
    let mut cleared_checked = true;
    loop {
        let notified = page.monitor_notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let remaining_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_secs_f64()
            * 1000.0;
        match wait_for_parsed(page, remaining_ms.max(1.0)).await {
            Ok(()) => {}
            Err(BrowserError::Timeout(_)) => return Ok(()),
            Err(error) => return Err(error),
        }
        let current_loader = page.main_loader_id();
        if current_loader != verified_loader {
            verified_loader = current_loader;
            cleared_checked = false;
        }
        if !cleared_checked {
            if !challenge_cleared(page).await? {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Ok(());
                }
                let _ = tokio::time::timeout(remaining.min(SETTLE_POLL), notified).await;
                continue;
            }
            cleared_checked = true;
        }
        if page.network_enabled {
            page.wait_network_caught_up(Duration::from_millis(50)).await;
            let current_url = match page.monitored_url() {
                Some(url) => Ok(url),
                None => page.current_url().await,
            };
            if let Ok(url) = current_url {
                let status = page.latest_document_status(&url).await;
                let transient_redirect = matches!(status, Some(300..=399))
                    || (matches!(status, Some(403 | 503)) && started.elapsed() < REDIRECT_GRACE);
                if transient_redirect {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Ok(());
                    }
                    let _ = tokio::time::timeout(remaining.min(SETTLE_POLL), notified).await;
                    continue;
                }
            }
        }
        return Ok(());
    }
}

/// How long post-solve settle may wait for a late redirect to commit, and the
/// grace window during which a transient 403/503 is treated as a redirect stub
/// rather than a final refusal.
const SETTLE_WINDOW: Duration = Duration::from_secs(10);
const SETTLE_POLL: Duration = Duration::from_millis(100);
const REDIRECT_GRACE: Duration = Duration::from_millis(1500);

/// Upstream `_wait_for_networkidle`, which logs and continues when the wait
/// fails: a page that never goes idle is not a failed solve.
async fn best_effort_network_idle(page: &BrowserPage, timeout_ms: f64) {
    let _ = page
        .run_actions(
            &[BrowserAction::WaitLoad {
                state: LoadState::NetworkIdle,
                timeout_ms,
            }],
            false,
        )
        .await;
}

/// Event-driven clearance wait (up to 10 s): wakes immediately when the main
/// frame navigates or a child challenge iframe detaches, polling every 100 ms
/// as a fallback for in-place DOM updates.
async fn wait_for_challenge_clear(page: &BrowserPage) -> Result<(), BrowserError> {
    let deadline = Instant::now() + CLEAR_WINDOW;
    loop {
        let notified = page.monitor_notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if !page.is_main_navigating() && challenge_cleared(page).await? {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        let _ = tokio::time::timeout(remaining.min(CLEAR_POLL), notified).await;
    }
}

/// Upstream `_challenge_cleared` for a non-embedded challenge. The page an
/// interstitial lands on may load Turnstile in its head (scrapingcourse.com);
/// as in [`detect_in_window`], that counts as a challenge only while the
/// challenge-platform frame is there. Reading it as a challenge made every
/// solve wait out the whole clear window.
async fn challenge_cleared(page: &BrowserPage) -> Result<bool, BrowserError> {
    Ok(
        match detect_cloudflare(&page.source_with_shadow(false).await?) {
            None => true,
            Some(CloudflareChallenge::Embedded) => !challenge_frame_present(page).await?,
            Some(_) => false,
        },
    )
}

/// Upstream jitters each click by 0-2 px so repeated solves are not identical.
fn jitter(base: f64) -> f64 {
    base + f64::from(nanos() % 3)
}

/// Upstream `randint(100, 200)`: how long the mouse button stays down.
fn press_delay() -> f64 {
    100.0 + f64::from(nanos() % 101)
}

fn nanos() -> u32 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or_default();
    let c = COUNTER.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
    // SplitMix64 mixing so consecutive jitter(x)/jitter(y)/press_delay() calls
    // within the same timer tick remain uncorrelated.
    let mut z = t ^ c;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    (z ^ (z >> 31)) as u32
}

#[cfg(test)]
mod tests {
    use super::{detect_cloudflare, CloudflareChallenge};

    #[test]
    fn upstream_ctypes_select_the_matching_solve_path() {
        assert_eq!(
            detect_cloudflare("<script>{cType: 'non-interactive'}</script>"),
            Some(CloudflareChallenge::NonInteractive)
        );
        assert_eq!(
            detect_cloudflare("<script>{cType: 'managed'}</script>"),
            Some(CloudflareChallenge::Managed)
        );
        assert_eq!(
            detect_cloudflare("<script>{cType: 'interactive'}</script>"),
            Some(CloudflareChallenge::Interactive)
        );
    }

    #[test]
    fn an_unlisted_interstitial_type_is_waited_out() {
        assert_eq!(
            detect_cloudflare(
                "<title>Just a moment...</title><script>window._cf_chl_opt = \
                 {cRay: 'a6',cType: 'precursor_interstitial'};</script>"
            ),
            Some(CloudflareChallenge::NonInteractive)
        );
        // `cType` outside the interstitial script is not a challenge.
        assert_eq!(detect_cloudflare("<p>cType: 'x'</p>"), None);
    }

    #[test]
    fn a_turnstile_script_marks_an_embedded_challenge() {
        assert_eq!(
            detect_cloudflare(
                r#"<script src="https://challenges.cloudflare.com/turnstile/v0/api.js"></script>"#
            ),
            Some(CloudflareChallenge::Embedded)
        );
        // A preconnect hint or a JavaScript literal is not a script tag.
        assert_eq!(
            detect_cloudflare(
                r#"<link rel="preconnect" href="https://challenges.cloudflare.com/turnstile/v0">"#
            ),
            None
        );
    }

    #[test]
    fn ordinary_cloudflare_scripts_are_not_a_challenge() {
        // Bot Fight Mode injects this into normal pages of protected sites.
        assert_eq!(
            detect_cloudflare(
                r#"<script src="/cdn-cgi/challenge-platform/scripts/jsd/main.js"></script>"#
            ),
            None
        );
        assert_eq!(
            detect_cloudflare(r#"<div id="cf-chl-widget-abc"></div>"#),
            None
        );
    }

    #[test]
    fn a_real_interstitial_carries_the_upstream_ctype() {
        assert_eq!(
            detect_cloudflare(
                r#"<div id="cf-chl-widget"></div><script>window._cf_chl_opt={};</script><script>{cType: 'managed'}</script>"#
            ),
            Some(CloudflareChallenge::Managed)
        );
    }

    #[test]
    fn an_ordinary_page_is_not_a_challenge() {
        assert_eq!(
            detect_cloudflare("<html><body><h1>article</h1></body></html>"),
            None
        );
    }

    #[test]
    fn the_ctypes_win_over_the_turnstile_script() {
        assert_eq!(
            detect_cloudflare(
                r#"<script>{cType: 'interactive'}</script><script src="https://challenges.cloudflare.com/turnstile/v0/api.js"></script>"#
            ),
            Some(CloudflareChallenge::Interactive)
        );
    }
}
