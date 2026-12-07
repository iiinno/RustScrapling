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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PendingNavTiming {
    pub probe_grace: Duration,
    pub commit_probe_grace: Duration,
    pub probe_interval: Duration,
    pub probe_timeout: Duration,
    pub stop_loading_timeout: Duration,
    pub unresponsive_probe_limit: u32,
}

impl PendingNavTiming {
    pub(crate) const DEFAULT: Self = Self {
        probe_grace: PENDING_NAV_PROBE_GRACE,
        commit_probe_grace: READY_LOAD_GRACE,
        probe_interval: PENDING_NAV_PROBE_INTERVAL,
        probe_timeout: PENDING_NAV_PROBE_TIMEOUT,
        stop_loading_timeout: EARLY_STOP_LOADING_TIMEOUT,
        unresponsive_probe_limit: UNRESPONSIVE_PROBE_LIMIT,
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
    if ev.method == "Page.frameNavigated" && ev.params.pointer("/frame/parentId").is_none() {
        let frame_url = ev
            .params
            .pointer("/frame/url")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !frame_url.is_empty() && !frame_url.eq_ignore_ascii_case("about:blank") {
            let sooner = tokio::time::Instant::now() + commit_probe_grace;
            if sooner < *next_probe {
                *next_probe = sooner;
            }
        }
    }
    true
}

impl BrowserPage {
    async fn probe_pending_navigation(&self, timeout: Duration) -> ProbeAttempt {
        let result = self
            .raw_within(
                "Runtime.evaluate",
                json!({
                    "expression": PROBE_EXPRESSION,
                    "returnByValue": true,
                    "awaitPromise": false,
                }),
                timeout,
            )
            .await;
        classify_probe_result(result)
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
        self.await_navigate_or_ready_with_timing(
            url,
            params,
            navigation_timeout,
            deadline,
            prior_url,
            receiver,
            PendingNavTiming::DEFAULT,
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
        let mut consecutive_interactive = false;
        let mut consecutive_probe_timeouts: u32 = 0;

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
                                if let Some(probe) = maybe_probe {
                                    if probe_is_ready(
                                        &probe,
                                        url,
                                        prior_url,
                                        &mut consecutive_interactive,
                                    ) {
                                        return Ok(PendingNavOutcome::EarlyReady);
                                    }
                                }
                            }
                            ProbeAttempt::OtherError => {
                                consecutive_probe_timeouts = 0;
                            }
                            ProbeAttempt::Disconnected => {
                                return Err(BrowserError::Disconnected);
                            }
                            ProbeAttempt::TimedOut => {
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
}
