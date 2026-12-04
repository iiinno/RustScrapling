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

use crate::{BrowserAction, BrowserError, BrowserPage, LoadState, MouseButton, PointerTarget};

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
/// `self._wait_for_networkidle(page, timeout=5000)` at the head of a retry.
const RETRY_NETWORK_IDLE_MS: f64 = 5_000.0;
/// `for _ in range(10)` with `wait_for_timeout(1000)` on the wait-page path.
const NON_INTERACTIVE_POLLS: u32 = 10;
const NON_INTERACTIVE_SLEEP: Duration = Duration::from_secs(1);
/// `for _ in range(20)` with `wait_for_timeout(500)` while the verify spinner
/// resolves into the widget iframe and while its box becomes visible.
const WIDGET_POLLS: u32 = 20;
const WIDGET_SLEEP: Duration = Duration::from_millis(500);
/// `while not self._challenge_cleared(...)` with `attempts >= 100`: 10 s.
const CLEAR_POLLS: u32 = 100;
const CLEAR_SLEEP: Duration = Duration::from_millis(100);
/// `page.wait_for_timeout(1000)` before a retry with no measurable widget.
const MISSING_WIDGET_PAUSE: Duration = Duration::from_secs(1);
/// Upstream waits up to 5 s for the embedded widget's iframe (50 x 100 ms).
const EMBEDDED_POLLS: u32 = 50;

pub fn detect_cloudflare(html: &str) -> Option<CloudflareChallenge> {
    for (needle, challenge) in [
        (
            "cType: 'non-interactive'",
            CloudflareChallenge::NonInteractive,
        ),
        ("cType: 'managed'", CloudflareChallenge::Managed),
        ("cType: 'interactive'", CloudflareChallenge::Interactive),
    ] {
        if html.contains(needle) {
            return Some(challenge);
        }
    }
    // An interstitial whose `cType` upstream does not list (Stack Overflow
    // serves `precursor_interstitial`, 2026-12) is waited out like the
    // non-interactive page: it either clears itself or turns into one of the
    // types above, which the solver then handles. Upstream passes these only
    // because Playwright reads the page later; reading at load returned the
    // interstitial's 403 (D-041).
    if html.contains("_cf_chl_opt") && html.contains("cType: '") {
        return Some(CloudflareChallenge::NonInteractive);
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
    let mut attempts: u32 = 0;
    loop {
        // Upstream `if _attempts: self._wait_for_networkidle(page, timeout=5000)`
        // — a retry looks at a page the first pass already poked, so it settles
        // the network first. The wait is best effort, as upstream's is.
        if attempts > 0 {
            best_effort_network_idle(page, RETRY_NETWORK_IDLE_MS).await;
        }
        let Some(challenge) = detect_in_window(page, attempts).await? else {
            return Ok(());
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
                // `self._wait_for_networkidle(page)` — the page's own timeout,
                // not the 5 s retry wait.
                best_effort_network_idle(page, timeout_ms).await;
                // Upstream polls the document for up to 10 s, then waits for
                // page stability, then decides whether to solve again.
                wait_for_challenge_clear(page).await?;
                page_stability(page, timeout_ms).await?;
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
    if let Some(frame_id) = challenge_frame_id(page).await? {
        return Ok(Probe {
            frame: true,
            corner: frame_owner_corner(page, &frame_id).await,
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

/// The id of the first frame in the page's frame tree whose URL is the
/// Turnstile challenge platform, like upstream's `page.frame(url=...)`.
async fn challenge_frame_id(page: &BrowserPage) -> Result<Option<String>, BrowserError> {
    let tree = page.raw("Page.getFrameTree", json!({})).await?;
    let mut pending = vec![&tree["frameTree"]];
    while let Some(node) = pending.pop() {
        let frame = &node["frame"];
        if frame["url"].as_str().is_some_and(is_challenge_frame_url) {
            return Ok(frame["id"].as_str().map(str::to_owned));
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
        if page
            .raw("DOM.getFrameOwner", json!({ "frameId": id }))
            .await
            .is_ok()
        {
            return Ok(Some(id.to_owned()));
        }
    }
    Ok(None)
}

/// Top-left viewport corner of the `<iframe>` element that owns `frame_id`,
/// or `None` while it has no visible box (upstream `frame_element()
/// .bounding_box()`). The owner is resolved by the browser, so a closed
/// shadow root does not hide it.
async fn frame_owner_corner(page: &BrowserPage, frame_id: &str) -> Option<(f64, f64)> {
    let owner = page
        .raw("DOM.getFrameOwner", json!({ "frameId": frame_id }))
        .await
        .ok()?;
    let node = owner["backendNodeId"].as_i64()?;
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

/// Upstream's two-stage wait for the widget: up to 10 s for the iframe to
/// mount (or for the challenge to clear itself), then up to 10 s for the box to
/// become visible, then the `.main-content` fallback before retrying.
async fn locate_widget(
    page: &BrowserPage,
    challenge: CloudflareChallenge,
) -> Result<Widget, BrowserError> {
    let mut mounted = false;
    for _ in 0..WIDGET_POLLS {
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
        sleep(WIDGET_SLEEP).await;
    }
    if mounted && challenge != CloudflareChallenge::Embedded {
        for _ in 0..WIDGET_POLLS {
            let probe = probe_widget(page, challenge, false).await?;
            if let Some((x, y)) = probe.corner {
                return Ok(Widget::Box { x, y });
            }
            if challenge_cleared(page).await? {
                return Ok(Widget::Settled);
            }
            sleep(WIDGET_SLEEP).await;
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
async fn press_widget(page: &BrowserPage, x: f64, y: f64, timeout_ms: f64) {
    let point = PointerTarget::Point {
        x: x + jitter(26.0),
        y: y + jitter(25.0),
    };
    let _ = page
        .run_actions(
            &[BrowserAction::Click {
                target: point,
                timeout_ms,
                button: MouseButton::Left,
                click_count: 1,
                delay_ms: press_delay(),
            }],
            false,
        )
        .await;
}

/// The wait-page path: poll for the interstitial to become something else,
/// polling once a second and waiting for the load event in between, then decide
/// from the document whether the challenge is gone.
async fn wait_for_non_interactive(
    page: &BrowserPage,
    timeout_ms: f64,
) -> Result<bool, BrowserError> {
    for _ in 0..NON_INTERACTIVE_POLLS {
        let html = page.source_with_shadow(false).await?;
        if detect_cloudflare(&html) != Some(CloudflareChallenge::NonInteractive) {
            break;
        }
        sleep(NON_INTERACTIVE_SLEEP).await;
        wait_for_loaded(page, timeout_ms).await?;
    }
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
        sleep(CLEAR_SLEEP).await;
    }
    let Some((x, y)) = corner else {
        return Ok(());
    };
    page_stability(page, timeout_ms).await?;
    // Upstream clicks the checkbox with a 10 s timeout.
    press_widget(page, x, y, timeout_ms.min(10_000.0)).await;
    best_effort_network_idle(page, RETRY_NETWORK_IDLE_MS).await;
    page_stability(page, timeout_ms).await
}

/// Upstream `_wait_for_page_stability(page, load_dom=True, network_idle=False)`.
async fn page_stability(page: &BrowserPage, timeout_ms: f64) -> Result<(), BrowserError> {
    wait_for_loaded(page, timeout_ms).await?;
    wait_for_load(page, LoadState::DomContentLoaded, timeout_ms).await
}

/// Upstream's `wait_for_load_state("load")`, for at most [`LOAD_GRACE_MS`];
/// past that, a parsed document is enough. The page a cleared challenge lands
/// on can hold its load event much longer than the fetch is allowed to take:
/// Stack Overflow's question pages stayed `interactive` for over 25 s after
/// the solve, and the 30 s fetch timed out with the page already readable
/// (D-058). The content wait after the solve (D-056) still waits for a page
/// whose text has not rendered yet.
async fn wait_for_loaded(page: &BrowserPage, timeout_ms: f64) -> Result<(), BrowserError> {
    match wait_for_load(page, LoadState::Load, timeout_ms.min(LOAD_GRACE_MS)).await {
        Err(BrowserError::Timeout(_)) => {
            wait_for_load(page, LoadState::DomContentLoaded, timeout_ms).await
        }
        loaded => loaded,
    }
}

/// How long the solver waits for a load event before it settles for a parsed
/// document.
const LOAD_GRACE_MS: f64 = 3_000.0;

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

/// Upstream's fetch, after `_cloudflare_solver`: "make sure the page is fully
/// loaded after the captcha" with `wait_for_load_state("load")` and
/// `("domcontentloaded")`. A cleared interstitial reloads the document, and
/// reading it at once returned the empty page between the two; the network
/// idle wait (5 s at most, best effort) lets that navigation land (D-041).
pub(crate) async fn settle_after_solve(
    page: &BrowserPage,
    timeout_ms: f64,
) -> Result<(), BrowserError> {
    best_effort_network_idle(page, RETRY_NETWORK_IDLE_MS).await;
    wait_for_loaded(page, timeout_ms).await?;
    wait_for_load(page, LoadState::DomContentLoaded, timeout_ms).await?;
    // A cleared interstitial can still be on its way to the page: Stack
    // Overflow answers the retried request with a redirect to the canonical
    // URL, and the load waits above returned on the document in between (476
    // bytes, and the interstitial's 403 as the status). The page is read once
    // two reads, `SETTLE_POLL` apart, agree on the URL and the document size.
    let deadline = Instant::now() + SETTLE_WINDOW;
    let mut previous = None;
    loop {
        // The load event was given its grace above; here only a parsed
        // document is needed before the two reads are compared.
        let _ = wait_for_load(page, LoadState::DomContentLoaded, timeout_ms).await;
        let current = (page.current_url().await?, page.source().await?.len());
        if previous.as_ref() == Some(&current) || Instant::now() >= deadline {
            return Ok(());
        }
        previous = Some(current);
        sleep(SETTLE_POLL).await;
    }
}

/// How long the page may keep changing after a solve before it is read as it
/// is, and the pause between the two reads that must agree.
const SETTLE_WINDOW: Duration = Duration::from_secs(10);
const SETTLE_POLL: Duration = Duration::from_millis(300);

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

/// Ten seconds of 100 ms polls, matching upstream's clearance wait.
async fn wait_for_challenge_clear(page: &BrowserPage) -> Result<(), BrowserError> {
    for _ in 0..CLEAR_POLLS {
        if challenge_cleared(page).await? {
            return Ok(());
        }
        sleep(CLEAR_SLEEP).await;
    }
    Ok(())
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
